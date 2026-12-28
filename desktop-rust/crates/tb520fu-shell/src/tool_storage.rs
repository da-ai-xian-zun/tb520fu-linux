// SPDX-License-Identifier: MIT
//! Private tool data (notes and history), independent of user preferences.
use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::mpsc;

pub(crate) const TEXT_LIMIT: usize = 256 * 1024;

pub(crate) fn safe_user_home() -> Option<PathBuf> {
    let home = PathBuf::from(std::env::var("HOME").ok()?.trim());
    (home.is_absolute() && !home.starts_with("/tmp")).then_some(home)
}

pub(crate) fn read_private(path: &Path, limit: usize) -> Option<String> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut text = String::new();
    file.take(limit as u64 + 1).read_to_string(&mut text).ok()?;
    (text.len() <= limit).then_some(text)
}

pub(crate) fn write_private(path: &Path, data: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
    }
    if path.is_symlink() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    // Never truncate or inherit the mode of a pre-existing temporary file.
    let tmp = path.with_added_extension(format!("{}.tmp", std::process::id()));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o600)
        .open(&tmp)?;
    let result = file
        .write_all(data)
        .and_then(|_| file.sync_all())
        .and_then(|_| fs::rename(&tmp, path));
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

type Job<T> = Box<dyn FnOnce() -> T + Send>;

/// Owners keep at most one outstanding job per operation, coalescing edits
/// until the corresponding completion. An idle worker sleeps on recv().
pub(crate) struct Worker<T> {
    tx: mpsc::Sender<Job<T>>,
    pub events: mpsc::Receiver<T>,
}

impl<T: Send + 'static> Worker<T> {
    pub fn spawn(name: &str, wakeup: Option<i32>) -> Self {
        let wake = wakeup.and_then(|fd| {
            // The shell owns the original nonblocking eventfd.
            let fd = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
            (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd) })
        });
        let (tx, jobs) = mpsc::channel::<Job<T>>();
        let (done, events) = mpsc::channel();
        std::thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                for job in jobs {
                    if done.send(job()).is_err() {
                        break;
                    }
                    if let Some(fd) = &wake {
                        let one = 1u64.to_ne_bytes();
                        unsafe {
                            libc::write(fd.as_raw_fd(), one.as_ptr().cast(), one.len());
                        }
                    }
                }
            })
            .expect("start tool worker");
        Self { tx, events }
    }

    pub fn submit(&self, job: impl FnOnce() -> T + Send + 'static) {
        let _ = self.tx.send(Box::new(job));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    #[test]
    fn bounded_private_files_refuse_symlinks_and_existing_temporary_files() {
        let dir = std::env::temp_dir().join(format!("tool-storage-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let file = dir.join("history.json");
        let link = dir.join("alias");
        write_private(&file, b"abc").unwrap();
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(read_private(&file, 3).as_deref(), Some("abc"));
        assert!(read_private(&file, 2).is_none());
        symlink(&file, &link).unwrap();
        assert!(read_private(&link, 3).is_none());
        assert!(write_private(&link, b"other").is_err());
        let tmp = file.with_added_extension(format!("{}.tmp", std::process::id()));
        symlink(&file, &tmp).unwrap();
        assert!(write_private(&file, b"other").is_err());
        fs::remove_file(&tmp).unwrap();
        fs::write(&tmp, b"stale").unwrap();
        assert!(write_private(&file, b"other").is_err());
        assert_eq!(fs::read(&tmp).unwrap(), b"stale");
        assert_eq!(fs::read(&file).unwrap(), b"abc");
        fs::remove_dir_all(dir).unwrap();
    }
}
