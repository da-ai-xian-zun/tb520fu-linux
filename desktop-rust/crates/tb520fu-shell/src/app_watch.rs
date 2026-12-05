// SPDX-License-Identifier: MIT
//! Application-menu hot refresh: directory-level `inotify` on the XDG applications
//! dirs so newly installed / removed / edited `.desktop` entries appear in the
//! control-center app menu without restarting `tb520fu-shell`.
//!
//! Same zero-polling discipline as `tb520fu_sys::config::ConfigWatcher`:
//! `poll(-1)` while idle, a 250 ms debounce coalesces apt/dpkg write bursts into a
//! single rescan, and directory-level watches survive atomic rename (`IN_MOVED_TO`).
//! Missing dirs (e.g. a fresh `~/.local/share/applications`) fall back to a parent
//! watch that upgrades itself once the directory appears.

use std::collections::HashMap;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::notifications::ShellBusEvent;
use crate::sys_state::{desktop_app_dirs, scan_desktop_apps, DesktopApp};

/// Quiet window after the last relevant inotify event before rescanning.
const DEBOUNCE: Duration = Duration::from_millis(250);

const DIR_MASK: u32 = libc::IN_CLOSE_WRITE
    | libc::IN_CREATE
    | libc::IN_DELETE
    | libc::IN_MOVED_FROM
    | libc::IN_MOVED_TO
    | libc::IN_DELETE_SELF
    | libc::IN_MOVE_SELF;

const PARENT_MASK: u32 =
    libc::IN_CREATE | libc::IN_MOVED_TO | libc::IN_DELETE_SELF | libc::IN_MOVE_SELF;

/// Identity of a scanned app list, ignoring the resolved icon bitmap (pixmaps are
/// not comparable and a theme icon swap alone must not churn the menu).
pub(crate) fn app_list_key(
    apps: &[DesktopApp],
) -> Vec<(String, String, Vec<String>, String, Vec<String>)> {
    apps.iter()
        .map(|a| {
            (
                a.id.clone(),
                a.name.clone(),
                a.exec_argv.clone(),
                a.icon_name.clone(),
                a.categories.clone(),
            )
        })
        .collect()
}

#[derive(Clone)]
enum Watched {
    /// Watching the applications directory itself.
    Dir(PathBuf),
    /// Directory does not exist yet: watch its parent for its creation.
    ParentFor(PathBuf),
}

pub struct AppDirWatcher {
    fd: i32,
    dirs: Vec<PathBuf>,
    watches: HashMap<i32, Watched>,
}

impl AppDirWatcher {
    pub fn new(dirs: &[PathBuf]) -> Option<Self> {
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if fd < 0 {
            return None;
        }
        let mut w = Self {
            fd,
            dirs: dirs.to_vec(),
            watches: HashMap::new(),
        };
        for d in dirs {
            w.add_dir(d);
        }
        Some(w)
    }

    fn add_watch(&mut self, path: &Path, mask: u32) -> Option<i32> {
        let c = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
        let wd = unsafe { libc::inotify_add_watch(self.fd, c.as_ptr(), mask) };
        if wd < 0 {
            None
        } else {
            Some(wd)
        }
    }

    fn drop_watch(&mut self, wd: i32) {
        self.watches.remove(&wd);
        unsafe { libc::inotify_rm_watch(self.fd, wd) };
    }

    fn add_dir(&mut self, dir: &Path) {
        if dir.is_dir() {
            if let Some(wd) = self.add_watch(dir, DIR_MASK) {
                self.watches.insert(wd, Watched::Dir(dir.to_path_buf()));
            }
        } else if let Some(parent) = dir.parent() {
            if parent.is_dir() {
                if let Some(wd) = self.add_watch(parent, PARENT_MASK) {
                    self.watches
                        .insert(wd, Watched::ParentFor(dir.to_path_buf()));
                }
            }
        }
    }

    /// `readd` collects directories whose watch must be (re)armed only AFTER the
    /// whole event batch is drained: the kernel reuses freed watch descriptors
    /// immediately, so arming a new watch before the old wd's `IN_IGNORED` is
    /// read would let that stale `IN_IGNORED` drop the fresh watch.
    fn on_event(
        &mut self,
        wd: i32,
        mask: u32,
        name: &str,
        deadline: &mut Option<Instant>,
        readd: &mut Vec<PathBuf>,
    ) {
        if mask & libc::IN_Q_OVERFLOW != 0 {
            *deadline = Some(Instant::now() + DEBOUNCE);
            return;
        }
        if mask & libc::IN_IGNORED != 0 {
            self.watches.remove(&wd);
            return;
        }
        let Some(kind) = self.watches.get(&wd).cloned() else {
            return;
        };
        match kind {
            Watched::Dir(dir) => {
                if mask & (libc::IN_DELETE_SELF | libc::IN_MOVE_SELF) != 0 {
                    // The directory itself vanished/moved (kernel already dropped
                    // the watch): fall back to its parent once the batch drains.
                    self.watches.remove(&wd);
                    readd.push(dir);
                    *deadline = Some(Instant::now() + DEBOUNCE);
                } else if mask
                    & (libc::IN_CLOSE_WRITE
                        | libc::IN_CREATE
                        | libc::IN_DELETE
                        | libc::IN_MOVED_FROM
                        | libc::IN_MOVED_TO)
                    != 0
                    && (name.is_empty() || name.ends_with(".desktop"))
                {
                    *deadline = Some(Instant::now() + DEBOUNCE);
                }
            }
            Watched::ParentFor(dir) => {
                let named = dir
                    .file_name()
                    .map(|f| f.to_string_lossy() == name)
                    .unwrap_or(false);
                if mask & (libc::IN_CREATE | libc::IN_MOVED_TO) != 0 && named && dir.is_dir() {
                    self.drop_watch(wd);
                    readd.push(dir);
                    *deadline = Some(Instant::now() + DEBOUNCE);
                } else if mask & (libc::IN_DELETE_SELF | libc::IN_MOVE_SELF) != 0 {
                    self.watches.remove(&wd);
                }
            }
        }
    }

    /// Block until the watched directories' `.desktop` contents changed (debounced).
    /// Returns `false` only on a fatal poll error (watcher should exit).
    pub fn wait_change(&mut self) -> bool {
        let mut deadline: Option<Instant> = None;
        let mut buf = [0u8; 4096];
        let hdr_sz = std::mem::size_of::<libc::inotify_event>();
        loop {
            if self.watches.is_empty() {
                // Degraded state (every watched dir and parent gone): retry slowly.
                for d in self.dirs.clone() {
                    self.add_dir(&d);
                }
                if self.watches.is_empty() {
                    std::thread::sleep(Duration::from_secs(2));
                    continue;
                }
            }
            let timeout_ms = match deadline {
                Some(d) => d
                    .saturating_duration_since(Instant::now())
                    .as_millis()
                    .min(i32::MAX as u128) as i32,
                None => -1,
            };
            let mut pfd = libc::pollfd {
                fd: self.fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let n = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
            if n < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return false;
            }
            if pfd.revents & libc::POLLIN != 0 {
                let mut readd: Vec<PathBuf> = Vec::new();
                loop {
                    let n = unsafe {
                        libc::read(
                            self.fd,
                            buf.as_mut_ptr() as *mut libc::c_void,
                            buf.len(),
                        )
                    };
                    if n <= 0 {
                        break;
                    }
                    let n = n as usize;
                    let mut off = 0usize;
                    while off + hdr_sz <= n {
                        let ev = unsafe {
                            std::ptr::read_unaligned(
                                buf.as_ptr().add(off) as *const libc::inotify_event,
                            )
                        };
                        let len = ev.len as usize;
                        let name = if len > 0 && off + hdr_sz + len <= n {
                            let raw = &buf[off + hdr_sz..off + hdr_sz + len];
                            let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
                            String::from_utf8_lossy(&raw[..end]).into_owned()
                        } else {
                            String::new()
                        };
                        off += hdr_sz + len;
                        self.on_event(ev.wd, ev.mask, &name, &mut deadline, &mut readd);
                    }
                }
                // Batch fully drained (stale IN_IGNORED included): safe to arm
                // replacement watches now, even if the kernel reuses old wds.
                for d in readd {
                    self.add_dir(&d);
                }
            }
            if let Some(d) = deadline {
                if Instant::now() >= d {
                    return true;
                }
            }
        }
    }
}

impl Drop for AppDirWatcher {
    fn drop(&mut self) {
        unsafe { libc::close(self.fd) };
    }
}

/// Dedicated watcher thread: debounced rescan -> `ShellBusEvent::AppsChanged` +
/// eventfd wakeup, mirroring the `tb520fu-cfg-watch` thread pattern (zero fork).
pub fn spawn_app_menu_watcher(bus_tx: mpsc::Sender<ShellBusEvent>, wakeup_fd: Option<i32>) {
    let _ = std::thread::Builder::new()
        .name("tb520fu-app-watch".into())
        .spawn(move || {
            let dirs = desktop_app_dirs();
            let Some(mut watcher) = AppDirWatcher::new(&dirs) else {
                return;
            };
            let mut prev = app_list_key(&scan_desktop_apps());
            loop {
                if !watcher.wait_change() {
                    return;
                }
                let apps = scan_desktop_apps();
                let key = app_list_key(&apps);
                if key != prev {
                    prev = key;
                    if bus_tx.send(ShellBusEvent::AppsChanged(apps)).is_err() {
                        return;
                    }
                    if let Some(fd) = wakeup_fd {
                        let one: u64 = 1;
                        unsafe {
                            libc::write(fd, &one as *const u64 as *const libc::c_void, 8);
                        }
                    }
                }
            }
        });
}

#[cfg(test)]
mod g25_fix_06_watch_tests {
    use super::*;

    #[test]
    fn inotify_queue_overflow_schedules_debounced_rescan() {
        let dir = std::env::temp_dir().join(format!("tb520fu_watch_ovf_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let mut w = AppDirWatcher::new(std::slice::from_ref(&dir)).expect("watcher");
        let mut deadline = None;
        let mut readd = Vec::new();
        w.on_event(-1, libc::IN_Q_OVERFLOW, "", &mut deadline, &mut readd);
        assert!(deadline.is_some(), "IN_Q_OVERFLOW must schedule fallback rescan");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(id: &str, name: &str) -> DesktopApp {
        DesktopApp {
            id: id.into(),
            name: name.into(),
            exec_argv: vec![id.into()],
            icon_name: String::new(),
            categories: vec![],
            icon: None,
        }
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "tb520fu-appwatch-{}-{}-{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// Run `wait_change` in a loop on a thread so tests can bound each wait and
    /// observe whether further changes arrive (debounce / filter assertions).
    fn change_rx(mut w: AppDirWatcher) -> mpsc::Receiver<bool> {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || loop {
            if !w.wait_change() || tx.send(true).is_err() {
                break;
            }
        });
        rx
    }

    #[test]
    fn key_detects_add_remove_rename_exec_change() {
        let a = vec![app("foo", "Foo"), app("bar", "Bar")];
        let mut b = a.clone();
        assert_eq!(app_list_key(&a), app_list_key(&b));
        b.push(app("baz", "Baz"));
        assert_ne!(app_list_key(&a), app_list_key(&b));
        b.pop();
        b[0].name = "Foo2".into();
        assert_ne!(app_list_key(&a), app_list_key(&b));
        b[0].name = "Foo".into();
        b[0].exec_argv = vec!["foo".into(), "--flag".into()];
        assert_ne!(app_list_key(&a), app_list_key(&b));
        b[0].exec_argv = vec!["foo".into()];
        b.remove(1);
        assert_ne!(app_list_key(&a), app_list_key(&b));
    }

    #[test]
    fn watcher_fires_on_create_modify_delete() {
        let dir = temp_dir("crud");
        let rx = change_rx(AppDirWatcher::new(&[dir.clone()]).unwrap());
        std::fs::write(dir.join("a.desktop"), "[Desktop Entry]\nName=A\nExec=a\n").unwrap();
        assert!(rx.recv_timeout(Duration::from_secs(3)).unwrap());
        std::fs::write(dir.join("a.desktop"), "[Desktop Entry]\nName=A2\nExec=a\n").unwrap();
        assert!(rx.recv_timeout(Duration::from_secs(3)).unwrap());
        std::fs::remove_file(dir.join("a.desktop")).unwrap();
        assert!(rx.recv_timeout(Duration::from_secs(3)).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn watcher_coalesces_burst_and_ignores_non_desktop() {
        let dir = temp_dir("burst");
        let rx = change_rx(AppDirWatcher::new(&[dir.clone()]).unwrap());
        for i in 0..5 {
            std::fs::write(
                dir.join(format!("app{i}.desktop")),
                "[Desktop Entry]\nName=X\nExec=x\n",
            )
            .unwrap();
        }
        assert!(rx.recv_timeout(Duration::from_secs(3)).unwrap());
        // One debounced rescan for the whole burst, not five.
        assert!(rx.recv_timeout(Duration::from_millis(600)).is_err());
        // Non-.desktop churn (mimeinfo.cache etc.) must not wake the menu.
        std::fs::write(dir.join("mimeinfo.cache"), "x").unwrap();
        assert!(rx.recv_timeout(Duration::from_millis(600)).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn watcher_parent_fallback_upgrades_on_dir_creation() {
        let base = temp_dir("parent");
        let dir = base.join("applications");
        let rx = change_rx(AppDirWatcher::new(&[dir.clone()]).unwrap());
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("x.desktop"), "[Desktop Entry]\nName=X\nExec=x\n").unwrap();
        assert!(rx.recv_timeout(Duration::from_secs(3)).unwrap());
        // Upgraded to a real dir watch: further edits still fire.
        let rx2 = change_rx(AppDirWatcher::new(&[dir.clone()]).unwrap());
        std::fs::write(dir.join("y.desktop"), "[Desktop Entry]\nName=Y\nExec=y\n").unwrap();
        assert!(rx2.recv_timeout(Duration::from_secs(3)).unwrap());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn on_event_handles_delete_self_and_stale_in_ignored_without_dropping_readd() {
        let dir = temp_dir("delself");
        let mut w = AppDirWatcher::new(std::slice::from_ref(&dir)).expect("watcher");
        let (&wd0, _) = w.watches.iter().next().expect("initial watch");
        let mut deadline = None;
        let mut readd = Vec::new();
        w.on_event(wd0, libc::IN_DELETE_SELF, "", &mut deadline, &mut readd);
        assert!(w.watches.is_empty() && readd == vec![dir.clone()] && deadline.is_some());
        w.on_event(wd0, libc::IN_IGNORED, "", &mut deadline, &mut readd);
        assert!(w.watches.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn app_list_key_tracks_categories_and_icon_name_while_ignoring_bitmap() {
        let mut a = app("org.foo.Bar", "Bar");
        let mut b = a.clone();
        let pm = tiny_skia::Pixmap::new(4, 4).expect("pixmap");
        b.icon = Some(tb520fu_ui::widgets::BitmapIcon::from_pixmap(pm));
        assert_eq!(app_list_key(&[a.clone()]), app_list_key(&[b.clone()]));
        b.icon_name = "bar-symbolic".into();
        assert_ne!(app_list_key(&[a.clone()]), app_list_key(&[b.clone()]));
        a.icon_name = "bar-symbolic".into();
        b.categories = vec!["Development".into()];
        assert_ne!(app_list_key(&[a]), app_list_key(&[b]));
    }

    #[test]
    fn watcher_handles_atomic_rename_into_watched_dir() {
        let base = temp_dir("atomic");
        let staging = base.join("staging");
        let apps_dir = base.join("applications");
        std::fs::create_dir_all(&staging).expect("staging");
        std::fs::create_dir_all(&apps_dir).expect("apps");
        let rx = change_rx(AppDirWatcher::new(std::slice::from_ref(&apps_dir)).expect("watcher"));
        let tmp_file = staging.join("new.desktop.tmp");
        std::fs::write(&tmp_file, "[Desktop Entry]\nType=Application\nName=New\nExec=new\n").expect("write");
        std::fs::rename(&tmp_file, apps_dir.join("new.desktop")).expect("rename");
        assert!(rx.recv_timeout(Duration::from_secs(3)).expect("atomic rename event"));
        let _ = std::fs::remove_dir_all(&base);
    }

}
