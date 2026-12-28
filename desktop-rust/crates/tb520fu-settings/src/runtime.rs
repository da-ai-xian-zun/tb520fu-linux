// SPDX-License-Identifier: MIT
use std::io;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::Duration;
use tb520fu_link::ipc::{ipc_call_timeout, IpcReq};
use tb520fu_sys::bluetooth::{BluezCache, BtPenTracker};
use tb520fu_sys::config::{reconcile_downstream, ConfigStore, ConfigWatcher};
use tb520fu_sys::{bluetooth, posture, wifi};

use crate::model::{Devices, Edit, Event, Page};

pub(crate) enum BackendIntent {
    Apply(Edit),
    Close,
}

/// Side effects which belong to the system worker. The UI only queues these
/// intents and receives a state snapshot or an error event afterwards.
pub(crate) enum SystemIntent {
    Refresh(Page),
    WifiScan,
    WifiToggle(bool),
    WifiConnect(String),
    BluetoothToggle {
        mac: String,
        connected: bool,
        paired: bool,
    },
    BluetoothToggleRadio(bool),
    LinkRefresh,
    Close,
}

// An eventfd is a wakeup only. Values and their ordering belong to the channel.
struct Wake(OwnedFd);

impl Wake {
    fn new() -> io::Result<Arc<Self>> {
        let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Arc::new(Self(unsafe { OwnedFd::from_raw_fd(fd) })))
    }

    fn signal(&self) {
        while unsafe { libc::eventfd_write(self.0.as_raw_fd(), 1) } < 0 {
            if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                break; // EAGAIN means a wakeup is already pending.
            }
        }
    }

    fn wait(&self, other: RawFd, timeout_ms: i32) -> io::Result<bool> {
        let mut fds = [self.0.as_raw_fd(), other].map(|fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        });
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout_ms) };
        if rc < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                return Ok(false);
            }
            return Err(e);
        }
        if fds
            .iter()
            .any(|p| p.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0)
        {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "event source closed",
            ));
        }
        if fds[0].revents & libc::POLLIN != 0 {
            let mut count = 0;
            unsafe { libc::eventfd_read(fds[0].fd, &mut count) };
        }
        Ok(fds[1].revents & libc::POLLIN != 0)
    }
}

#[derive(Clone)]
struct Publisher {
    tx: mpsc::Sender<Event>,
    wake: Arc<Wake>,
}

impl Publisher {
    fn send(&self, event: Event) {
        if self.tx.send(event).is_ok() {
            self.wake.signal();
        }
    }
}

pub(crate) struct Runtime {
    commands: mpsc::Sender<BackendIntent>,
    command_wake: Arc<Wake>,
    inspect: mpsc::Sender<SystemIntent>,
    pub events: mpsc::Receiver<Event>,
    wake: Arc<Wake>,
}

// Only adjacent page reads may collapse. Never drain a write or Close when
// navigation races with an in-flight system operation.
fn system_intents(rx: mpsc::Receiver<SystemIntent>) -> impl Iterator<Item = SystemIntent> {
    let mut pending = None;
    std::iter::from_fn(move || {
        let mut intent = pending.take().or_else(|| rx.recv().ok())?;
        while matches!(intent, SystemIntent::Refresh(_)) {
            match rx.try_recv() {
                Ok(newer @ SystemIntent::Refresh(_)) => intent = newer,
                Ok(action) => {
                    pending = Some(action);
                    break;
                }
                Err(_) => break,
            }
        }
        Some(intent)
    })
}

impl Runtime {
    pub fn start() -> io::Result<Self> {
        let (tx, events) = mpsc::channel();
        let wake = Wake::new()?;
        let publish = Publisher {
            tx,
            wake: wake.clone(),
        };
        let (commands, rx) = mpsc::channel();
        let command_wake = Wake::new()?;
        let worker_wake = command_wake.clone();
        let worker_events = publish.clone();
        thread::Builder::new()
            .name("settings-config".into())
            .spawn(move || {
                // Start watching before loading, so an atomic replacement cannot fall in a gap.
                let watcher = ConfigWatcher::new(false);
                config_loop(
                    ConfigStore::global(),
                    watcher,
                    rx,
                    &worker_wake,
                    &worker_events,
                    true,
                );
                worker_events.send(Event::Closed);
            })?;

        let (inspect, queries) = mpsc::channel();
        thread::Builder::new()
            .name("settings-devices".into())
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .ok();
                for intent in system_intents(queries) {
                    match intent {
                        SystemIntent::Refresh(page) => {
                            publish_snapshot(&publish, rt.as_ref(), page)
                        }
                        SystemIntent::Close => break,
                        action => {
                            let Some(rt) = rt.as_ref() else {
                                publish.send(Event::SystemResult {
                                    page: action.page(),
                                    message: Some("后台不可用".into()),
                                });
                                continue;
                            };
                            let (page, message) = execute_system_action(rt, action);
                            publish.send(Event::SystemResult { page, message });
                            publish_snapshot(&publish, Some(rt), page);
                        }
                    }
                }
            })?;
        Ok(Self {
            commands,
            command_wake,
            inspect,
            events,
            wake,
        })
    }

    pub fn submit(&self, command: BackendIntent) -> Result<(), String> {
        self.commands
            .send(command)
            .map_err(|_| "settings worker closed")?;
        self.command_wake.signal();
        Ok(())
    }

    pub fn refresh(&self, page: Page) {
        if matches!(page, Page::Network | Page::Devices) {
            let _ = self.inspect.send(SystemIntent::Refresh(page));
        }
    }

    pub fn system(&self, intent: SystemIntent) -> Result<(), String> {
        self.inspect
            .send(intent)
            .map_err(|_| "system worker closed".to_string())
    }

    pub fn wait(&self, wayland_fd: RawFd, timeout_ms: i32) -> Result<(), String> {
        self.wake
            .wait(wayland_fd, timeout_ms)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        let _ = self.submit(BackendIntent::Close);
        let _ = self.system(SystemIntent::Close);
    }
}

fn read_network(rt: Option<&tokio::runtime::Runtime>) -> Option<wifi::WifiState> {
    rt.and_then(|rt| {
        rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(4), async {
                let bus = zbus::Connection::system().await.ok()?;
                Some(wifi::get_wifi_state(&bus).await)
            })
            .await
            .ok()
            .flatten()
        })
    })
}

fn publish_snapshot(publish: &Publisher, rt: Option<&tokio::runtime::Runtime>, page: Page) {
    match page {
        Page::Network => publish.send(Event::Network(read_network(rt))),
        Page::Devices => publish.send(Event::Devices(read_devices(rt))),
        _ => {}
    }
}

impl SystemIntent {
    fn page(&self) -> Page {
        match self {
            Self::WifiScan | Self::WifiToggle(_) | Self::WifiConnect(_) => Page::Network,
            Self::BluetoothToggle { .. } | Self::BluetoothToggleRadio(_) | Self::LinkRefresh => {
                Page::Devices
            }
            Self::Refresh(page) => *page,
            Self::Close => Page::Appearance,
        }
    }
}

fn execute_system_action(
    rt: &tokio::runtime::Runtime,
    intent: SystemIntent,
) -> (Page, Option<String>) {
    let page = intent.page();
    if matches!(
        &intent,
        SystemIntent::LinkRefresh | SystemIntent::Refresh(_) | SystemIntent::Close
    ) {
        return (page, None);
    }
    let result = rt.block_on(async move {
        let bus =
            match tokio::time::timeout(Duration::from_secs(4), zbus::Connection::system()).await {
                Ok(Ok(bus)) => bus,
                _ => return Some("系统服务不可用".to_string()),
            };
        let ok = match intent {
            SystemIntent::WifiScan => wifi::trigger_wifi_scan_dbus(&bus).await,
            SystemIntent::WifiToggle(enabled) => wifi::set_wifi_enabled_dbus(&bus, enabled).await,
            SystemIntent::WifiConnect(ssid) => wifi::connect_wifi_dbus(&bus, &ssid, None).await,
            SystemIntent::BluetoothToggle {
                mac,
                connected,
                paired,
            } => bluetooth::toggle_bt_device_by_mac(&bus, &mac, connected, paired).await,
            SystemIntent::BluetoothToggleRadio(enabled) => {
                bluetooth::set_bt_enabled(&bus, enabled).await
            }
            SystemIntent::LinkRefresh | SystemIntent::Refresh(_) | SystemIntent::Close => true,
        };
        (!ok).then(|| "操作失败".to_string())
    });
    (page, result)
}

fn read_devices(rt: Option<&tokio::runtime::Runtime>) -> Devices {
    let posture = Some(posture::probe_physical_posture());
    let peers = ipc_call_timeout(&IpcReq::GetSnapshot, Duration::from_millis(600))
        .ok()
        .filter(|res| res.ok)
        .and_then(|res| res.snapshot)
        .map(|s| s.nodes.iter().filter(|node| !node.is_local).count());
    let bluetooth = rt.and_then(|rt| {
        rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(4), async {
                let bus = zbus::Connection::system().await.ok()?;
                let mut cache = BluezCache::new();
                cache.seed(&bus).await;
                cache.snapshot(false, &mut BtPenTracker::new())
            })
            .await
            .ok()
            .flatten()
        })
    });
    Devices {
        bluetooth,
        posture,
        peers,
    }
}

fn save(store: &ConfigStore, edit: Edit) -> Event {
    // Reject a bad field/type before taking the disk lock or creating a backup.
    if !edit.apply(&mut store.snapshot().as_ref().clone()) {
        return Event::Failed(edit);
    }
    match store.update(|cfg| {
        let applied = edit.apply(cfg);
        debug_assert!(applied);
    }) {
        Ok(cfg) => Event::Saved(cfg, edit),
        Err(_) => Event::Failed(edit),
    }
}

fn config_loop(
    store: &ConfigStore,
    mut watcher: Option<ConfigWatcher>,
    rx: mpsc::Receiver<BackendIntent>,
    wake: &Wake,
    publish: &Publisher,
    reconcile: bool,
) {
    publish.send(Event::Config(store.snapshot()));
    if watcher.is_none() {
        publish.send(Event::WatchUnavailable);
    }
    let fd = watcher.as_ref().map_or(-1, |w| w.as_fd().as_raw_fd());
    while let Ok(changed) = wake.wait(fd, -1) {
        if changed {
            if let Some(next) = watcher.as_mut().and_then(ConfigWatcher::read_next_change) {
                let old = store.snapshot();
                if *old != next {
                    let current = store.accept_external_reload(next);
                    publish.send(Event::Config(current.clone()));
                    if reconcile {
                        reconcile_downstream(Some(&old), &current);
                    }
                }
            }
        }
        for intent in rx.try_iter() {
            let BackendIntent::Apply(edit) = intent else {
                return;
            };
            let old = store.snapshot();
            let event = save(store, edit);
            let saved = matches!(event, Event::Saved(_, _));
            publish.send(event);
            if saved && reconcile {
                reconcile_downstream(Some(&old), &store.snapshot());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Change, Field};
    use std::fs;

    #[test]
    fn worker_serializes_edits_reloads_and_failures_and_closes_while_idle() {
        let dir = std::env::temp_dir().join(format!(
            "settings-{}-{:?}",
            std::process::id(),
            thread::current().id()
        ));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("config.toml");
        let store = ConfigStore::new_at(path.clone());
        let watcher = ConfigWatcher::new_for_path(&path, false).unwrap();
        let (tx, events) = mpsc::channel();
        let publish = Publisher {
            tx,
            wake: Wake::new().unwrap(),
        };
        let (commands, rx) = mpsc::channel();
        let command_wake = Wake::new().unwrap();
        let recv = || events.recv_timeout(Duration::from_secs(3)).unwrap();
        let submit = |cmd| {
            commands.send(cmd).unwrap();
            command_wake.signal();
        };
        thread::scope(|scope| {
            let worker = scope
                .spawn(|| config_loop(&store, Some(watcher), rx, &command_wake, &publish, false));
            assert!(matches!(recv(), Event::Config(_)));
            let before = fs::read(&path).ok();
            submit(BackendIntent::Apply(Edit(
                Field("display", "unknown"),
                Change::Toggle,
            )));
            assert!(matches!(recv(), Event::Failed(_)));
            assert_eq!(fs::read(&path).ok(), before);

            let toggle = Edit(Field("topbar", "show_seconds"), Change::Toggle);
            submit(BackendIntent::Apply(toggle));
            submit(BackendIntent::Apply(toggle));
            assert!(matches!(recv(), Event::Saved(c, _) if c.topbar.show_seconds));
            assert!(matches!(recv(), Event::Saved(c, _) if !c.topbar.show_seconds));
            let other = ConfigStore::new_at(path.clone());
            other.update(|c| c.display.high_refresh = false).unwrap();
            assert!(matches!(recv(), Event::Config(c) if !c.display.high_refresh));
            submit(BackendIntent::Apply(Edit(
                Field("window", "gaps"),
                Change::Number(100),
            )));
            assert!(
                matches!(recv(), Event::Saved(c, _) if c.window.gaps == 64 && !c.display.high_refresh)
            );
            assert_eq!(*other.reload_from_disk(), *store.snapshot());

            let previous = store.snapshot();
            fs::remove_file(&path).unwrap();
            fs::create_dir(&path).unwrap();
            submit(BackendIntent::Apply(toggle));
            assert!(matches!(recv(), Event::Failed(_)));
            assert!(Arc::ptr_eq(&previous, &store.snapshot()));
            submit(BackendIntent::Close);
            worker.join().unwrap();
        });
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn navigation_never_discards_actions_or_reorders_close() {
        use SystemIntent::*;
        let (tx, rx) = mpsc::channel();
        for intent in [
            Refresh(Page::Network),
            Refresh(Page::Devices),
            WifiToggle(true),
            WifiConnect("saved".into()),
            Refresh(Page::Network),
            BluetoothToggleRadio(false),
            Close,
        ] {
            tx.send(intent).unwrap();
        }
        drop(tx);
        let mut intents = system_intents(rx);
        assert!(matches!(intents.next(), Some(Refresh(Page::Devices))));
        assert!(matches!(intents.next(), Some(WifiToggle(true))));
        assert!(matches!(intents.next(), Some(WifiConnect(s)) if s == "saved"));
        assert!(matches!(intents.next(), Some(Refresh(Page::Network))));
        assert!(matches!(intents.next(), Some(BluetoothToggleRadio(false))));
        assert!(matches!(intents.next(), Some(Close)));
        assert!(intents.next().is_none());
    }

    #[test]
    fn system_intents_are_routed_to_the_matching_snapshot_page() {
        assert_eq!(SystemIntent::WifiScan.page(), Page::Network);
        assert_eq!(SystemIntent::WifiToggle(true).page(), Page::Network);
        assert_eq!(
            SystemIntent::WifiConnect("saved".into()).page(),
            Page::Network
        );
        assert_eq!(
            SystemIntent::BluetoothToggleRadio(true).page(),
            Page::Devices
        );
        assert_eq!(SystemIntent::LinkRefresh.page(), Page::Devices);
    }
}
