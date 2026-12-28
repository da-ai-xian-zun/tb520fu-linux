// SPDX-License-Identifier: MIT
//! Freedesktop Secret Service (`gnome-keyring` / `org.freedesktop.secrets`) credential store
//! with hardened `0700` + `0600` + `O_NOFOLLOW` + UID-verified vault fallback.
//!
//! Never reads unverified world-readable or symlinked plaintext token files (`read_to_string`).

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use zbus::zvariant::{ObjectPath, OwnedObjectPath, Value};

const SECRET_SCHEMA_SERVICE: &str = "fyi.tb520fu";
const MAX_SECRET_BYTES: usize = 64 * 1024;

fn sanitize_account_key(account: &str) -> Result<String, String> {
    let clean: String = account
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(*c, '-' | '_' | '.'))
        .collect();
    if clean.is_empty() || clean != account || clean.starts_with('.') || clean.contains("..") {
        return Err(format!("invalid secret account identifier: {account:?}"));
    }
    Ok(clean)
}

pub fn default_vault_dir() -> PathBuf {
    if let Ok(custom) = std::env::var("TB520FU_SECRET_DIR") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
        let trimmed = xdg.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed).join("tb520fu/secrets");
        }
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
    PathBuf::from(home).join(".local/share/tb520fu/secrets")
}

/// Hardened `O_NOFOLLOW` + `0600` + owner-UID secret reader.
pub fn read_hardened_secret_file(path: &Path) -> Result<Vec<u8>, String> {
    let euid = unsafe { libc::geteuid() };
    let lmeta = fs::symlink_metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if lmeta.file_type().is_symlink() {
        return Err(format!("refusing symlinked secret file {}", path.display()));
    }
    if !lmeta.file_type().is_file() {
        return Err(format!("refusing non-regular secret file {}", path.display()));
    }
    if lmeta.uid() != euid {
        return Err(format!(
            "secret file {} owner uid {} != current euid {}",
            path.display(),
            lmeta.uid(),
            euid
        ));
    }
    let mode = lmeta.permissions().mode() & 0o777;
    if (mode & 0o077) != 0 {
        return Err(format!(
            "refusing group/world-accessible secret file {} (mode {:04o})",
            path.display(),
            mode
        ));
    }

    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .map_err(|e| format!("open {}: {e}", path.display()))?;
    let fmeta = file.metadata().map_err(|e| e.to_string())?;
    if fmeta.uid() != euid || (fmeta.permissions().mode() & 0o077) != 0 || !fmeta.is_file() {
        return Err(format!(
            "TOCTOU ownership/mode mismatch on secret file {}",
            path.display()
        ));
    }
    if fmeta.len() as usize > MAX_SECRET_BYTES {
        return Err(format!("secret file {} exceeds 64 KiB cap", path.display()));
    }
    let mut buf = Vec::with_capacity(fmeta.len() as usize);
    file.read_to_end(&mut buf).map_err(|e| e.to_string())?;
    Ok(buf)
}

/// Hardened atomic `0700` dir + `0600` `O_NOFOLLOW` secret writer.
pub fn write_hardened_secret_file(path: &Path, secret: &[u8]) -> Result<(), String> {
    if secret.len() > MAX_SECRET_BYTES {
        return Err("secret payload exceeds 64 KiB cap".into());
    }
    let dir = path
        .parent()
        .ok_or_else(|| "invalid secret parent dir".to_string())?;
    let euid = unsafe { libc::geteuid() };
    if let Ok(dmeta) = fs::symlink_metadata(dir) {
        if dmeta.file_type().is_symlink() {
            return Err(format!("refusing symlinked secret dir {}", dir.display()));
        }
        if dmeta.uid() != euid {
            return Err(format!("secret dir {} not owned by euid {euid}", dir.display()));
        }
    } else {
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())?;

    if let Ok(existing) = fs::symlink_metadata(path) {
        if existing.file_type().is_symlink() {
            return Err(format!("refusing symlinked target {}", path.display()));
        }
    }

    let pid = unsafe { libc::getpid() };
    let fname = path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| "invalid secret filename".to_string())?;
    let tmp = dir.join(format!(".{fname}.tmp.{pid}"));
    let _ = fs::remove_file(&tmp);
    {
        let mut f: File = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&tmp)
            .map_err(|e| format!("create_new {}: {e}", tmp.display()))?;
        f.write_all(secret).map_err(|e| e.to_string())?;
        f.sync_all().map_err(|e| e.to_string())?;
    }
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        e.to_string()
    })
}

fn run_zbus_sync<T: Send + 'static>(
    fut_fn: impl FnOnce() -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<T, String>> + Send>>
        + Send
        + 'static,
) -> Result<T, String> {
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        rt.block_on(fut_fn())
    })
    .join()
    .map_err(|_| "zbus worker panicked".to_string())?
}

fn try_dbus_load_secret(account: &str) -> Result<Option<Vec<u8>>, String> {
    if std::env::var_os("TB520FU_DISABLE_DBUS_SECRETS").is_some()
        || std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none()
    {
        return Err("session bus unavailable".into());
    }
    let account_owned = account.to_string();
    run_zbus_sync(move || {
        Box::pin(async move {
            let conn = zbus::Connection::session().await.map_err(|e| e.to_string())?;
            let open_reply = conn
                .call_method(
                    Some("org.freedesktop.secrets"),
                    "/org/freedesktop/secrets",
                    Some("org.freedesktop.Secret.Service"),
                    "OpenSession",
                    &("plain", Value::from("")),
                )
                .await
                .map_err(|e| e.to_string())?;
            let (_out, session_path): (zbus::zvariant::OwnedValue, OwnedObjectPath) =
                open_reply.body().deserialize().map_err(|e| e.to_string())?;

            let mut attrs = HashMap::<&str, &str>::new();
            attrs.insert("service", SECRET_SCHEMA_SERVICE);
            attrs.insert("account", account_owned.as_str());
            let search_reply = conn
                .call_method(
                    Some("org.freedesktop.secrets"),
                    "/org/freedesktop/secrets",
                    Some("org.freedesktop.Secret.Service"),
                    "SearchItems",
                    &(attrs,),
                )
                .await
                .map_err(|e| e.to_string())?;
            let (mut unlocked, locked): (Vec<OwnedObjectPath>, Vec<OwnedObjectPath>) = search_reply
                .body()
                .deserialize()
                .map_err(|e| e.to_string())?;

            if unlocked.is_empty() && !locked.is_empty() {
                let unlock_reply = conn
                    .call_method(
                        Some("org.freedesktop.secrets"),
                        "/org/freedesktop/secrets",
                        Some("org.freedesktop.Secret.Service"),
                        "Unlock",
                        &(locked,),
                    )
                    .await
                    .map_err(|e| e.to_string())?;
                let (newly_unlocked, _prompt): (Vec<OwnedObjectPath>, OwnedObjectPath) =
                    unlock_reply
                        .body()
                        .deserialize()
                        .map_err(|e| e.to_string())?;
                unlocked = newly_unlocked;
            }

            let Some(item_path) = unlocked.into_iter().next() else {
                let _ = conn
                    .call_method(
                        Some("org.freedesktop.secrets"),
                        session_path.as_str(),
                        Some("org.freedesktop.Secret.Session"),
                        "Close",
                        &(),
                    )
                    .await;
                return Ok(None);
            };

            let secrets_reply = conn
                .call_method(
                    Some("org.freedesktop.secrets"),
                    "/org/freedesktop/secrets",
                    Some("org.freedesktop.Secret.Service"),
                    "GetSecrets",
                    &(vec![item_path.clone()], session_path.clone()),
                )
                .await
                .map_err(|e| e.to_string())?;
            type SecretTuple = (OwnedObjectPath, Vec<u8>, Vec<u8>, String);
            let map: HashMap<OwnedObjectPath, SecretTuple> = secrets_reply
                .body()
                .deserialize()
                .map_err(|e| e.to_string())?;

            let _ = conn
                .call_method(
                    Some("org.freedesktop.secrets"),
                    session_path.as_str(),
                    Some("org.freedesktop.Secret.Session"),
                    "Close",
                    &(),
                )
                .await;

            Ok(map.into_values().next().map(|(_, _, bytes, _)| bytes))
        })
    })
}

fn try_dbus_store_secret(account: &str, label: &str, secret: &[u8]) -> Result<(), String> {
    if std::env::var_os("TB520FU_DISABLE_DBUS_SECRETS").is_some()
        || std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none()
    {
        return Err("session bus unavailable".into());
    }
    let account_owned = account.to_string();
    let label_owned = label.to_string();
    let secret_owned = secret.to_vec();
    run_zbus_sync(move || {
        Box::pin(async move {
            let conn = zbus::Connection::session().await.map_err(|e| e.to_string())?;
            let open_reply = conn
                .call_method(
                    Some("org.freedesktop.secrets"),
                    "/org/freedesktop/secrets",
                    Some("org.freedesktop.Secret.Service"),
                    "OpenSession",
                    &("plain", Value::from("")),
                )
                .await
                .map_err(|e| e.to_string())?;
            let (_out, session_path): (zbus::zvariant::OwnedValue, OwnedObjectPath) =
                open_reply.body().deserialize().map_err(|e| e.to_string())?;

            let mut attrs = HashMap::<&str, &str>::new();
            attrs.insert("service", SECRET_SCHEMA_SERVICE);
            attrs.insert("account", account_owned.as_str());

            let mut props = HashMap::<&str, Value<'_>>::new();
            props.insert(
                "org.freedesktop.Secret.Item.Label",
                Value::from(label_owned.as_str()),
            );
            props.insert("org.freedesktop.Secret.Item.Attributes", Value::from(attrs));

            let secret_struct: (ObjectPath<'_>, Vec<u8>, Vec<u8>, &str) = (
                session_path.as_ref(),
                Vec::new(),
                secret_owned,
                "application/octet-stream",
            );

            let res = conn
                .call_method(
                    Some("org.freedesktop.secrets"),
                    "/org/freedesktop/secrets/aliases/default",
                    Some("org.freedesktop.Secret.Collection"),
                    "CreateItem",
                    &(props, secret_struct, true),
                )
                .await;

            let _ = conn
                .call_method(
                    Some("org.freedesktop.secrets"),
                    session_path.as_str(),
                    Some("org.freedesktop.Secret.Session"),
                    "Close",
                    &(),
                )
                .await;

            res.map(|_| ()).map_err(|e| e.to_string())
        })
    })
}

/// Store a secret in `gnome-keyring` (`org.freedesktop.secrets`), mirroring/falling back to
/// a `0700`-dir + `0600` + `O_NOFOLLOW` vault file when D-Bus Secret Service is unreachable.
pub fn store_secret(account: &str, label: &str, secret: &[u8]) -> Result<(), String> {
    let key = sanitize_account_key(account)?;
    if try_dbus_store_secret(&key, label, secret).is_ok() {
        return Ok(());
    }
    let path = default_vault_dir().join(&key);
    write_hardened_secret_file(&path, secret)
}

/// Load a secret from `gnome-keyring` (`org.freedesktop.secrets`), falling back to the
/// hardened `0600` + `O_NOFOLLOW` + UID-verified vault file.
pub fn load_secret(account: &str) -> Result<Option<Vec<u8>>, String> {
    let key = sanitize_account_key(account)?;
    if let Ok(Some(bytes)) = try_dbus_load_secret(&key) {
        return Ok(Some(bytes));
    }
    let path = default_vault_dir().join(&key);
    if !path.exists() && fs::symlink_metadata(&path).is_err() {
        return Ok(None);
    }
    read_hardened_secret_file(&path).map(Some)
}

pub fn delete_secret(account: &str) -> Result<bool, String> {
    let key = sanitize_account_key(account)?;
    let path = default_vault_dir().join(&key);
    if fs::symlink_metadata(&path).is_ok() {
        fs::remove_file(&path).map_err(|e| e.to_string())?;
        return Ok(true);
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hardened_secret_vault_roundtrips_and_blocks_symlinks_and_0644_files() {
        let dir = std::env::temp_dir().join(format!("tb520fu-sec-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);

        let p = dir.join("mesh-tls-key");
        write_hardened_secret_file(&p, b"top-secret-key-material").unwrap();
        assert_eq!(
            read_hardened_secret_file(&p).unwrap(),
            b"top-secret-key-material"
        );

        // 0644 file MUST be rejected
        fs::set_permissions(&p, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read_hardened_secret_file(&p).is_err());
        fs::set_permissions(&p, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(read_hardened_secret_file(&p).is_ok());

        // Symlink MUST be rejected
        let sym = dir.join("symlink-secret");
        std::os::unix::fs::symlink(&p, &sym).unwrap();
        assert!(read_hardened_secret_file(&sym).is_err());
        assert!(write_hardened_secret_file(&sym, b"overwrite").is_err());

        // Traversal account key MUST be rejected
        assert!(sanitize_account_key("../evil").is_err());
        assert!(sanitize_account_key("mesh.key_1").is_ok());

        let _ = fs::remove_dir_all(&dir);
    }
}
