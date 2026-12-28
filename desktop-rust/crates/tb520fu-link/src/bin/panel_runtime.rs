// SPDX-License-Identifier: MIT
//! The worker owns daemon state and the write queue. The window only receives snapshots.
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::process::{Command, Stdio};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use tb520fu_link::audio::{
    estimate_initial_sink_trim_ms, pick_recommended_speaker_sink, sink_calibration_key, AudioMode,
    SinkCalibration, SpeakerMember, DEFAULT_GROUP_LATENCY_MS, DEFAULT_MASTER_VOLUME_PCT,
    MAX_TRIM_MS,
};
use tb520fu_link::ipc::{
    ipc_call, ipc_call_timeout, ClusterNodeStatus, ClusterSnapshot, IpcReq, SetPrefsPatch,
};
use tb520fu_sys::config::{ConfigStore, ConfigWatcher, UnifiedConfig};

const REFRESH: Duration = Duration::from_millis(250);
const WRITE_INTERVAL: Duration = Duration::from_millis(35);
pub const LATENCIES: [u16; 3] = [68, 84, 105];

#[derive(Clone, Copy, Debug)]
pub enum Amount {
    Set(i16),
    Step(i16),
}

impl Amount {
    fn apply(self, current: i16, min: i16, max: i16) -> i16 {
        match self {
            Self::Set(value) => value,
            Self::Step(delta) => current.saturating_add(delta),
        }
        .clamp(min, max)
    }
}

pub enum MemberEdit {
    Toggle,
    Sink,
    Volume(Amount),
    Trim(Amount),
}

pub enum AudioEdit {
    Off,
    Route(String),
    Matrix,
    Source(String),
    Spatial(bool),
    Latency(u16),
    Master(Amount),
    Member(String, MemberEdit),
}

pub enum Intent {
    Request(IpcReq),
    Audio(AudioEdit),
    Resistance(i16),
    Speed(i16),
    Copy(String),
    Close,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Job {
    Align,
    Deploy,
    Display,
    Copy,
}

pub enum Event {
    Theme(Arc<UnifiedConfig>),
    Snapshot(Arc<ClusterSnapshot>),
    Offline,
    Result(Option<Job>, &'static str, bool),
    Closed,
}

pub fn calibrated_member(
    snap: &ClusterSnapshot,
    n: &ClusterNodeStatus,
    requested: &str,
) -> SpeakerMember {
    let sink_name = pick_recommended_speaker_sink(&n.audio_sinks, requested).unwrap_or_default();
    let saved = &snap.sink_calibrations;
    let cal = saved
        .get(&sink_calibration_key(&n.node_id, &sink_name))
        .or_else(|| saved.get(&sink_calibration_key(&n.node_id, "")))
        .copied()
        .unwrap_or_else(|| {
            let desc = n
                .audio_sinks
                .iter()
                .find(|s| s.name == sink_name)
                .map_or("", |s| s.description.as_str());
            SinkCalibration {
                volume_pct: 100,
                trim_ms: estimate_initial_sink_trim_ms(&sink_name, desc),
            }
        });
    SpeakerMember {
        node_id: n.node_id.clone(),
        sink_name,
        volume_pct: cal.volume_pct.min(150),
        trim_ms: cal.trim_ms.clamp(-MAX_TRIM_MS, MAX_TRIM_MS),
    }
}

fn matrix(snap: &ClusterSnapshot) -> AudioMode {
    let mut mode = snap
        .saved_speaker_matrix
        .clone()
        .filter(|m| matches!(m, AudioMode::SpeakerMatrix { .. }))
        .unwrap_or_else(|| AudioMode::SpeakerMatrix {
            source_node_id: "*".into(),
            master_volume_pct: DEFAULT_MASTER_VOLUME_PCT,
            members: Vec::new(),
            spatial_2d: true,
            group_latency_ms: DEFAULT_GROUP_LATENCY_MS,
        });
    if let AudioMode::SpeakerMatrix {
        members,
        group_latency_ms,
        ..
    } = &mut mode
    {
        *group_latency_ms = (*group_latency_ms).max(64);
        for node in &snap.nodes {
            if !members.iter().any(|m| m.node_id == node.node_id) {
                members.push(calibrated_member(snap, node, ""));
            }
        }
    }
    mode
}

// Merge edits against the last pending mode, including steps on different nodes.
// Only entering matrix mode restores membership. Slider edits must not re-add muted nodes.
fn edit_audio(snap: &ClusterSnapshot, mode: &mut AudioMode, edit: AudioEdit) {
    match edit {
        AudioEdit::Off => *mode = AudioMode::Off,
        AudioEdit::Matrix => {
            if !matches!(mode, AudioMode::SpeakerMatrix { .. }) {
                *mode = matrix(snap);
            }
        }
        AudioEdit::Route(target_node_id) => {
            if snap.nodes.iter().any(|n| n.node_id == target_node_id) {
                *mode = AudioMode::SinkRoute {
                    source_nodes: vec![],
                    target_node_id,
                    target_sink: String::new(),
                };
            }
        }
        edit => {
            let AudioMode::SpeakerMatrix {
                source_node_id,
                master_volume_pct,
                members,
                spatial_2d,
                group_latency_ms,
            } = mode
            else {
                return;
            };
            match edit {
                AudioEdit::Source(id) => *source_node_id = id,
                AudioEdit::Spatial(on) => *spatial_2d = on,
                AudioEdit::Latency(lat) => *group_latency_ms = lat,
                AudioEdit::Master(amount) => {
                    *master_volume_pct = amount.apply(*master_volume_pct as i16, 0, 100) as u16
                }
                AudioEdit::Member(id, change) => {
                    let Some(node) = snap.nodes.iter().find(|n| n.node_id == id) else {
                        return;
                    };
                    let index = members.iter().position(|m| m.node_id == id);
                    if let (MemberEdit::Toggle, Some(i)) = (&change, index) {
                        if members.len() > 1 {
                            members.remove(i);
                        }
                        return;
                    }
                    let i = index.unwrap_or_else(|| {
                        members.push(calibrated_member(snap, node, ""));
                        members.len() - 1
                    });
                    let member = &mut members[i];
                    match change {
                        MemberEdit::Toggle => (),
                        MemberEdit::Volume(amount) => {
                            member.volume_pct =
                                amount.apply(member.volume_pct as i16, 0, 150) as u16
                        }
                        MemberEdit::Trim(amount) => {
                            member.trim_ms = amount.apply(member.trim_ms, -MAX_TRIM_MS, MAX_TRIM_MS)
                        }
                        MemberEdit::Sink => {
                            let sinks = &node.audio_sinks;
                            if sinks.len() > 1 {
                                let current =
                                    pick_recommended_speaker_sink(sinks, &member.sink_name);
                                let pos = sinks
                                    .iter()
                                    .position(|s| Some(&s.name) == current.as_ref())
                                    .unwrap_or(0);
                                *member = calibrated_member(
                                    snap,
                                    node,
                                    &sinks[(pos + 1) % sinks.len()].name,
                                );
                            }
                        }
                    }
                }
                _ => unreachable!(),
            }
        }
    }
}

#[derive(Default)]
struct Pending {
    audio: Option<AudioMode>,
    prefs: Option<SetPrefsPatch>,
}

impl Pending {
    fn edit(&mut self, snap: &ClusterSnapshot, intent: Intent) {
        match intent {
            Intent::Audio(edit) => {
                let mode = self.audio.get_or_insert_with(|| snap.audio.mode.clone());
                edit_audio(snap, mode, edit);
            }
            Intent::Resistance(px) => {
                self.prefs.get_or_insert_default().resistance_px = Some(px.clamp(0, 36) as f32)
            }
            Intent::Speed(tick) => {
                self.prefs.get_or_insert_default().pointer_speed =
                    Some(tick.clamp(10, 40) as f32 / 20.0)
            }
            _ => unreachable!(),
        }
    }

    fn take(&mut self) -> impl Iterator<Item = IpcReq> {
        self.audio
            .take()
            .map(|mode| IpcReq::SetAudioMode { mode })
            .into_iter()
            .chain(self.prefs.take().map(|patch| IpcReq::SetPrefs { patch }))
    }
}

fn copy(text: &str) -> bool {
    let Ok(mut child) = Command::new("wl-copy")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let written = child
        .stdin
        .take()
        .is_some_and(|mut input| input.write_all(text.as_bytes()).is_ok());
    child.wait().is_ok_and(|status| status.success()) && written
}

pub fn valid_target(target: &str) -> bool {
    !target.is_empty()
        && target.len() <= 96
        && !target.starts_with('-')
        && target
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"@.-_:".contains(&b))
}

fn join_command(hint: &str, target: &str) -> String {
    let base = if hint.is_empty() {
        "./link/deploy-cluster.sh --add-peer user@ip"
    } else {
        hint
    };
    if target.is_empty() {
        return base.to_owned();
    }
    base.replace("user@10.42.0.x", target)
        .replace("user@ip", target)
}

#[derive(Clone)]
struct Publisher {
    wake: Arc<OwnedFd>,
    tx: mpsc::Sender<Event>,
}

impl Publisher {
    fn send(&self, event: Event) {
        if self.tx.send(event).is_ok() {
            // EAGAIN already implies a pending wakeup. The channel carries all payloads.
            while unsafe { libc::eventfd_write(self.wake.as_raw_fd(), 1) } < 0 {
                if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                    break;
                }
            }
        }
    }

    fn job(
        &self,
        id: Job,
        ok: &'static str,
        failed: &'static str,
        run: impl FnOnce() -> bool + Send + 'static,
    ) {
        let events = self.clone();
        if thread::Builder::new()
            .name("panel-operation".into())
            .spawn(move || {
                let success = run();
                events.send(Event::Result(
                    Some(id),
                    if success { ok } else { failed },
                    success,
                ));
            })
            .is_err()
        {
            self.send(Event::Result(Some(id), failed, false));
        }
    }
}

pub struct Runtime {
    commands: mpsc::Sender<Intent>,
    wake: Arc<OwnedFd>,
    pub events: mpsc::Receiver<Event>,
}

impl Runtime {
    pub fn start() -> io::Result<Self> {
        let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let wake = Arc::new(unsafe { OwnedFd::from_raw_fd(fd) });
        let (commands, rx) = mpsc::channel();
        let (tx, events) = mpsc::channel();
        let publisher = Publisher {
            tx,
            wake: wake.clone(),
        };
        thread::Builder::new()
            .name("panel-state".into())
            .spawn(move || worker(rx, publisher))?;
        Ok(Self {
            commands,
            wake,
            events,
        })
    }

    pub fn submit(&self, intent: Intent) -> Result<(), String> {
        self.commands
            .send(intent)
            .map_err(|_| "panel worker closed".to_string())
    }

    pub fn wait(&self, wayland: RawFd, timeout: i32) -> Result<(), String> {
        let mut fds = [self.wake.as_raw_fd(), wayland].map(|fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        });
        if unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout) } < 0 {
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(err.to_string());
            }
        }
        if fds
            .iter()
            .any(|p| p.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0)
        {
            return Err("event source closed".into());
        }
        if fds[0].revents & libc::POLLIN != 0 {
            let mut count = 0;
            unsafe {
                libc::eventfd_read(self.wake.as_raw_fd(), &mut count);
            }
        }
        Ok(())
    }
}

fn call(req: &IpcReq) -> bool {
    ipc_call(req).is_ok_and(|resp| resp.ok)
}

fn worker(rx: mpsc::Receiver<Intent>, events: Publisher) {
    let mut watcher = ConfigWatcher::new(false);
    let store = ConfigStore::global();
    events.send(Event::Theme(store.snapshot()));
    let mut snap = Arc::new(ClusterSnapshot::default());
    let mut last_payload = None;
    let mut pending = Pending::default();
    let mut next_read = Instant::now();
    let mut flush_at = None;
    loop {
        let now = Instant::now();
        // A read must never replace a partly merged slider batch.
        let deadline = flush_at.unwrap_or(next_read);
        let intent = if now >= deadline {
            None
        } else {
            match rx.recv_timeout(deadline - now) {
                Ok(cmd) => Some(cmd),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => Some(Intent::Close),
            }
        };
        match intent {
            Some(edit @ (Intent::Audio(_) | Intent::Speed(_) | Intent::Resistance(_))) => {
                pending.edit(&snap, edit);
                flush_at.get_or_insert_with(|| Instant::now() + WRITE_INTERVAL);
                continue;
            }
            Some(Intent::Copy(target)) => {
                let text = join_command(&snap.join_command_hint, &target);
                events.job(Job::Copy, "已复制", "复制失败", move || copy(&text));
                continue;
            }
            Some(Intent::Request(req @ IpcReq::DeployPeerSsh { .. })) => {
                events.job(Job::Deploy, "已添加", "添加失败", move || {
                    ipc_call_timeout(&req, Duration::from_secs(25)).is_ok_and(|r| r.ok)
                });
                continue;
            }
            Some(Intent::Request(req @ IpcReq::SetExtDisplay { .. })) => {
                events.job(Job::Display, "已切换", "切换失败", move || {
                    call(&req)
                });
                continue;
            }
            _ => {}
        }
        let force = intent.is_some() || flush_at.is_some();
        for req in pending.take() {
            if !call(&req) {
                events.send(Event::Result(None, "保存失败", false));
            }
        }
        flush_at = None;
        match intent {
            Some(Intent::Close) => break,
            Some(Intent::Request(req @ IpcReq::AutoAlignAudio { .. })) => {
                events.job(Job::Align, "已校准", "校准失败", move || call(&req));
            }
            Some(Intent::Request(IpcReq::GetSnapshot)) | None => {}
            Some(Intent::Request(req)) => {
                if !call(&req) {
                    events.send(Event::Result(None, "操作失败", false));
                } else if matches!(req, IpcReq::PlayAudioTestClap) {
                    events.send(Event::Result(None, "已播放", true));
                }
            }
            _ => unreachable!(),
        }
        if let Some(config) = watcher.as_mut().and_then(ConfigWatcher::read_next_change) {
            events.send(Event::Theme(store.accept_external_reload(config)));
        }
        match ipc_call(&IpcReq::GetSnapshot)
            .ok()
            .filter(|r| r.ok)
            .and_then(|r| r.snapshot)
        {
            Some(state) => {
                // Keep the existing refresh cadence without waking the window for
                // identical frames. An explicit write or refresh always reconciles.
                let payload = serde_json::to_vec(&state).ok();
                if force || payload.is_none() || payload != last_payload {
                    last_payload = payload;
                    snap = Arc::new(state);
                    events.send(Event::Snapshot(snap.clone()));
                }
            }
            None => {
                if last_payload.take().is_some() || force {
                    snap = Arc::default();
                    events.send(Event::Offline);
                }
            }
        }
        next_read = Instant::now() + REFRESH;
    }
    events.send(Event::Closed);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{panel_headless::demo, Tab};

    #[test]
    fn coalescing_preserves_independent_fields_steps_and_member_removals() {
        let snap = demo(Tab::Audio, false).snap;
        let mut pending = Pending::default();
        for a in [
            Intent::Resistance(35),
            Intent::Speed(32),
            Intent::Resistance(14),
            Intent::Audio(AudioEdit::Member("book".into(), MemberEdit::Toggle)),
            Intent::Audio(AudioEdit::Master(Amount::Set(64))),
            Intent::Audio(AudioEdit::Master(Amount::Step(5))),
            Intent::Audio(AudioEdit::Member(
                "desk".into(),
                MemberEdit::Trim(Amount::Step(-10)),
            )),
            Intent::Audio(AudioEdit::Member(
                "pad".into(),
                MemberEdit::Volume(Amount::Set(171)),
            )),
            Intent::Audio(AudioEdit::Latency(105)),
            Intent::Audio(AudioEdit::Spatial(false)),
            Intent::Audio(AudioEdit::Source("*".into())),
        ] {
            pending.edit(&snap, a);
        }
        let batch: Vec<_> = pending.take().collect();
        let [IpcReq::SetAudioMode {
            mode:
                AudioMode::SpeakerMatrix {
                    source_node_id,
                    master_volume_pct,
                    members,
                    spatial_2d,
                    group_latency_ms,
                },
        }, IpcReq::SetPrefs { patch }] = batch.as_slice()
        else {
            panic!("expected one audio mode and one preferences patch")
        };
        assert_eq!(source_node_id, "*");
        assert_eq!(
            (*master_volume_pct, *group_latency_ms, *spatial_2d),
            (69, 105, false)
        );
        assert_eq!(members.len(), 2);
        assert_eq!(members[0].volume_pct, 150);
        assert_eq!(members[1].trim_ms, -10);
        assert_eq!(patch.resistance_px, Some(14.0));
        assert_eq!(patch.pointer_speed, Some(1.6));
        assert!(pending.take().next().is_none());
    }

    #[test]
    fn restore_saved_matrix_adds_online_outputs_and_remembers_sink_offsets() {
        let mut snap = (*demo(Tab::Audio, true).snap).clone();
        let mut saved = snap.audio.mode.clone();
        let AudioMode::SpeakerMatrix { members, .. } = &mut saved else {
            unreachable!()
        };
        members.truncate(1);
        snap.saved_speaker_matrix = Some(saved);
        snap.sink_calibrations.insert(
            sink_calibration_key("desk", "phones"),
            SinkCalibration {
                volume_pct: 74,
                trim_ms: -62,
            },
        );
        let mut mode = AudioMode::Off;
        edit_audio(&snap, &mut mode, AudioEdit::Route("desk".into()));
        assert!(matches!(&mode,AudioMode::SinkRoute{target_node_id,..} if target_node_id=="desk"));
        edit_audio(&snap, &mut mode, AudioEdit::Matrix);
        edit_audio(
            &snap,
            &mut mode,
            AudioEdit::Member("desk".into(), MemberEdit::Sink),
        );
        let AudioMode::SpeakerMatrix { members, .. } = &mode else {
            panic!()
        };
        assert_eq!(members.len(), 3);
        assert_eq!(members[1].sink_name, "phones");
        assert_eq!((members[1].volume_pct, members[1].trim_ms), (74, -62));
        for n in &snap.nodes {
            edit_audio(
                &snap,
                &mut mode,
                AudioEdit::Member(n.node_id.clone(), MemberEdit::Toggle),
            );
        }
        assert!(matches!(mode,AudioMode::SpeakerMatrix{members,..} if members.len()==1));
    }

    #[test]
    fn copy_uses_daemon_hint_or_fallback_without_executing_it() {
        let hint = "join --add-peer user@10.42.0.x";
        assert_eq!(join_command(hint, ""), hint);
        assert_eq!(
            join_command(hint, "pad@192.0.2.5"),
            "join --add-peer pad@192.0.2.5"
        );
        assert!(join_command("", "pad@192.0.2.5").ends_with(" --add-peer pad@192.0.2.5"));
        assert!(valid_target("pad_1@2001:db8::2"));
        for invalid in ["", "-a", "two words", "a\nb", &"x".repeat(97)] {
            assert!(!valid_target(invalid));
        }
    }
}
