// SPDX-License-Identifier: MIT
//! Native polkit `AuthenticationAgent`: registers on the **system**
//! bus for our logind session, renders a liquid-glass password dialog on the
//! tools layer, and verifies passwords through polkit's setuid
//! `polkit-agent-helper-1` (the standard agent protocol; the one intentional
//! fork, only on explicit user submit — steady state stays zero-fork).
//!
//! `BeginAuthentication` stays pending until the dialog resolves. Password
//! verification goes through polkit's setuid `polkit-agent-helper-1`, which
//! itself calls `AuthenticationAgentResponse2` as uid 0 (the public method
//! rejects non-root callers); on helper SUCCESS our Begin reply just closes
//! the challenge. User cancel replies an error so polkit records a failure.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use tb520fu_ui::canvas::{Canvas, RectF};
use tb520fu_ui::color::{Palette, Rgba};
use tb520fu_ui::svg_icons::IconSet;
use tb520fu_ui::text::{FontWeight, TextEngine};
use zbus::zvariant::{OwnedValue, Value};

const HELPER: &str = "/usr/lib/polkit-1/polkit-agent-helper-1";
const AGENT_PATH: &str = "/org/freedesktop/PolicyKit1/AuthenticationAgent";

// ---------------- UI-facing events / cmds ----------------

#[derive(Clone)]
pub struct PolkitRequest {
    pub cookie: String,
    pub message: String,
    pub action_id: String,
    /// Display name of the first offered identity (admin user).
    pub user_label: String,
    /// Wire identity `(kind, details)` echoed back in Response2.
    pub identity: (String, HashMap<String, OwnedValue>),
    /// uid of the identity to authenticate as (helper argument).
    pub identity_uid: u32,
}

pub enum PolkitEvent {
    Begin(PolkitRequest),
    /// Helper rejected the password; dialog stays open for a retry.
    Failure { cookie: String },
    /// Authenticated (or authority-cancelled): close the dialog.
    Done { cookie: String },
}

pub enum PolkitCmd {
    Submit { cookie: String, password: String },
    Cancel { cookie: String },
}

// ---------------- agent internals ----------------

enum Resolve {
    Authenticated,
    Cancelled,
}

#[derive(Default)]
struct Pending {
    resolvers: HashMap<String, tokio::sync::oneshot::Sender<Resolve>>,
    requests: HashMap<String, PolkitRequest>,
    active_cookie: Option<String>,
    queue: std::collections::VecDeque<String>,
}

impl Pending {
    /// Atomically remove `cookie` from resolvers/requests/queue and, if it was the active dialog,
    /// promote the next still-live queued request so sequential/concurrent Polkit prompts never stall.
    fn remove_cookie(
        &mut self,
        cookie: &str,
    ) -> (
        Option<tokio::sync::oneshot::Sender<Resolve>>,
        Option<PolkitRequest>,
    ) {
        self.requests.remove(cookie);
        let resolver = self.resolvers.remove(cookie);
        self.queue.retain(|c| c != cookie);
        let next = if self.active_cookie.as_deref() == Some(cookie) {
            self.active_cookie = None;
            let mut promoted = None;
            while let Some(next_cookie) = self.queue.pop_front() {
                if self.resolvers.contains_key(&next_cookie) {
                    if let Some(req) = self.requests.get(&next_cookie).cloned() {
                        self.active_cookie = Some(next_cookie);
                        promoted = Some(req);
                        break;
                    }
                }
            }
            promoted
        } else {
            None
        };
        (resolver, next)
    }
}

fn zeroize_string_in_place(s: &mut String) {
    // SAFETY: writing zeroes via raw pointer over full allocation capacity (0..cap)
    // without creating a `&mut [u8]` over uninitialized spare capacity.
    unsafe {
        let v = s.as_mut_vec();
        let ptr = v.as_mut_ptr();
        let cap = v.capacity();
        for i in 0..cap {
            std::ptr::write_volatile(ptr.add(i), 0);
        }
        std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
        v.set_len(0);
    }
}

fn zeroize_string(mut s: String) {
    zeroize_string_in_place(&mut s);
    drop(s);
}

struct UiNotifier {
    tx: std::sync::mpsc::Sender<PolkitEvent>,
    wakeup_fd: Option<i32>,
}

impl UiNotifier {
    fn send(&self, ev: PolkitEvent) {
        if self.tx.send(ev).is_ok() {
            if let Some(fd) = self.wakeup_fd {
                let one: u64 = 1;
                unsafe {
                    libc::write(fd, &one as *const u64 as *const libc::c_void, 8);
                }
            }
        }
    }
}

struct AgentIface {
    pending: Arc<Mutex<Pending>>,
    ui: UiNotifier,
}

#[zbus::interface(name = "org.freedesktop.PolicyKit1.AuthenticationAgent")]
impl AgentIface {
    /// polkit 126 wire order: `sssa{ss}sa(sa{sv})` — cookie BEFORE identities
    /// (older docs list identities first; strace of the real call settled it).
    async fn begin_authentication(
        &self,
        action_id: &str,
        message: &str,
        icon_name: &str,
        details: HashMap<String, String>,
        cookie: &str,
        identities: Vec<(String, HashMap<String, OwnedValue>)>,
    ) -> zbus::fdo::Result<()> {
        let _ = (icon_name, details);
        eprintln!("tb520fu-polkit: begin cookie={cookie} action={action_id}");
        let Some((kind, props)) = identities.first().cloned() else {
            return Err(zbus::fdo::Error::Failed("no identity offered".into()));
        };
        let uid = match props.get("uid").map(|v| unwrap(v)) {
            Some(Value::U32(u)) => *u,
            Some(Value::I32(i)) if *i >= 0 => *i as u32,
            Some(Value::I32(_)) => {
                return Err(zbus::fdo::Error::InvalidArgs("negative identity uid".into()));
            }
            _ => 0,
        };
        let user_label = username_for_uid(uid).unwrap_or_else(|| format!("uid {uid}"));
        let req = PolkitRequest {
            cookie: cookie.to_string(),
            message: message.to_string(),
            action_id: action_id.to_string(),
            user_label,
            identity: (kind, props),
            identity_uid: uid,
        };
        let (tx, rx) = tokio::sync::oneshot::channel::<Resolve>();
        let notify_now = {
            let mut p = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            if p.resolvers.contains_key(cookie) {
                return Err(zbus::fdo::Error::Failed("duplicate authentication cookie".into()));
            }
            p.resolvers.insert(cookie.to_string(), tx);
            p.requests.insert(cookie.to_string(), req.clone());
            if p.active_cookie.is_none() {
                p.active_cookie = Some(cookie.to_string());
                true
            } else {
                p.queue.push_back(cookie.to_string());
                false
            }
        };
        if notify_now {
            self.ui.send(PolkitEvent::Begin(req));
        }
        match tokio::time::timeout(std::time::Duration::from_secs(120), rx).await {
            Ok(Ok(Resolve::Authenticated)) => {
                let (_, next) = self
                    .pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove_cookie(cookie);
                if let Some(next_req) = next {
                    self.ui.send(PolkitEvent::Begin(next_req));
                }
                Ok(())
            }
            _ => {
                let (_, next) = self
                    .pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove_cookie(cookie);
                self.ui.send(PolkitEvent::Done {
                    cookie: cookie.to_string(),
                });
                if let Some(next_req) = next {
                    self.ui.send(PolkitEvent::Begin(next_req));
                }
                Err(zbus::fdo::Error::Failed("authentication cancelled".into()))
            }
        }
    }

    async fn cancel_authentication(&self, cookie: &str) -> zbus::fdo::Result<()> {
        let (tx, next) = self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove_cookie(cookie);
        if let Some(tx) = tx {
            let _ = tx.send(Resolve::Cancelled);
        }
        self.ui.send(PolkitEvent::Done {
            cookie: cookie.to_string(),
        });
        if let Some(next_req) = next {
            self.ui.send(PolkitEvent::Begin(next_req));
        }
        Ok(())
    }
}

fn unwrap(v: &OwnedValue) -> &Value<'_> {
    unwrap_value(&**v)
}

fn unwrap_value<'a, 'b>(mut v: &'a Value<'b>) -> &'a Value<'b> {
    while let Value::Value(inner) = v {
        v = inner;
    }
    v
}

fn username_for_uid(uid: u32) -> Option<String> {
    let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
    let mut res: *mut libc::passwd = std::ptr::null_mut();
    let mut buf = vec![0u8; 1024];
    loop {
        let rc = unsafe {
            libc::getpwuid_r(
                uid as libc::uid_t,
                &mut pwd,
                buf.as_mut_ptr() as *mut libc::c_char,
                buf.len(),
                &mut res,
            )
        };
        if rc == libc::ERANGE && buf.len() < 65536 {
            buf.resize(buf.len() * 2, 0);
            continue;
        }
        if rc != 0 || res.is_null() || pwd.pw_name.is_null() {
            return None;
        }
        let name = unsafe { std::ffi::CStr::from_ptr(pwd.pw_name) };
        return Some(name.to_string_lossy().into_owned());
    }
}

async fn run_helper(user: &str, cookie: &str, password: &str) -> bool {
    use tokio::io::AsyncWriteExt;
    let Ok(mut child) = tokio::process::Command::new(HELPER)
        .arg(user)
        .arg(cookie)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
    else {
        return false;
    };
    if let Some(mut stdin) = child.stdin.take() {
        let line = format!("{password}\n");
        let _ = stdin.write_all(line.as_bytes()).await;
        zeroize_string(line);
        let _ = stdin.shutdown().await;
    }
    let Ok(Ok(out)) =
        tokio::time::timeout(std::time::Duration::from_secs(15), child.wait_with_output()).await
    else {
        return false;
    };
    String::from_utf8_lossy(&out.stdout).contains("SUCCESS")
}

pub fn spawn_polkit_agent(
    wakeup_fd: Option<i32>,
) -> (
    tokio::sync::mpsc::UnboundedSender<PolkitCmd>,
    std::sync::mpsc::Receiver<PolkitEvent>,
) {
    let (ev_tx, ev_rx) = std::sync::mpsc::channel::<PolkitEvent>();
    let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel::<PolkitCmd>();
    let ui = UiNotifier {
        tx: ev_tx,
        wakeup_fd,
    };
    let _ = std::thread::Builder::new()
        .name("tb520fu-polkit".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio runtime");
            rt.block_on(async move {
                let Ok(conn) = zbus::Connection::system().await else {
                    return;
                };
                let pending = Arc::new(Mutex::new(Pending::default()));
                let _ = conn
                    .object_server()
                    .at(
                        AGENT_PATH,
                        AgentIface {
                            pending: pending.clone(),
                            ui: UiNotifier {
                                tx: ui.tx.clone(),
                                wakeup_fd: ui.wakeup_fd,
                            },
                        },
                    )
                    .await;
                // Register for the seat0 graphical logind session: the shell user
                // service lives in the user@ *manager* session, whose audit
                // sessionid would never match pkexec running on seat0.
                let uid = unsafe { libc::getuid() };
                // Cover both the seat0 graphical session and the user@ manager
                // session: niri/systemd-run spawned apps land in the latter, so
                // a seat0-only registration would never see their pkexec checks.
                let mut session_ids: Vec<String> = Vec::new();
                let own = std::fs::read_to_string("/proc/self/sessionid")
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                if !own.is_empty() {
                    session_ids.push(own);
                }
                if let Ok(mgr) = zbus::Proxy::new(
                    &conn,
                    "org.freedesktop.login1",
                    "/org/freedesktop/login1",
                    "org.freedesktop.login1.Manager",
                )
                .await
                {
                    if let Ok(reply) = mgr.call_method("ListSessions", &()).await {
                        if let Ok(sessions) = reply.body().deserialize::<Vec<(
                            String,
                            u32,
                            String,
                            String,
                            zbus::zvariant::OwnedObjectPath,
                        )>>() {
                            for (id, u, _, seat, _) in &sessions {
                                if *u == uid && seat == "seat0" && !session_ids.contains(id) {
                                    session_ids.push(id.clone());
                                }
                            }
                        }
                    }
                }
                let locale = std::env::var("LANG").unwrap_or_else(|_| "en_US.UTF-8".into());
                let Ok(authority) = zbus::Proxy::new(
                    &conn,
                    "org.freedesktop.PolicyKit1",
                    "/org/freedesktop/PolicyKit1/Authority",
                    "org.freedesktop.PolicyKit1.Authority",
                )
                .await
                else {
                    return;
                };
                let mut registered = register_all(&authority, &session_ids, &locale).await;
                if registered == 0 {
                    return;
                }
                // polkitd restarts wipe registrations: re-register when it returns.
                let owner_rule = zbus::MatchRule::builder()
                    .msg_type(zbus::message::Type::Signal)
                    .sender("org.freedesktop.DBus")
                    .ok()
                    .and_then(|b| b.member("NameOwnerChanged").ok())
                    .map(|b| b.build());
                let mut owner_stream = match owner_rule {
                    Some(rule) => {
                        zbus::MessageStream::for_match_rule(rule, &conn, Some(16))
                            .await
                            .ok()
                    }
                    None => None,
                };
                loop {
                    tokio::select! {
                        c = cmd_rx.recv() => {
                            let Some(c) = c else { break; };
                            handle_cmd(c, &pending, &ui).await;
                        }
                        m = next_bus_msg_opt(&mut owner_stream) => {
                            let Some(m) = m else { continue; };
                            if let Ok((name, _old, new)) = m.body().deserialize::<(String, String, String)>() {
                                if name == "org.freedesktop.PolicyKit1" && !new.is_empty() {
                                    registered = register_all(&authority, &session_ids, &locale).await;
                                    let _ = registered;
                                }
                            }
                        }
                    }
                }
            });
        });
    (cmd_tx, ev_rx)
}

/// Drain a `zbus::MessageStream` without a `futures-util` dependency.
async fn next_bus_msg(stream: &mut zbus::MessageStream) -> Option<zbus::Message> {
    loop {
        let item = std::future::poll_fn(|cx| {
            zbus::export::futures_core::Stream::poll_next(std::pin::Pin::new(&mut *stream), cx)
        })
        .await?;
        if let Ok(msg) = item {
            return Some(msg);
        }
    }
}

async fn next_bus_msg_opt(stream: &mut Option<zbus::MessageStream>) -> Option<zbus::Message> {
    match stream {
        Some(s) => next_bus_msg(s).await,
        None => std::future::pending().await,
    }
}

async fn register_all(
    authority: &zbus::Proxy<'_>,
    session_ids: &[String],
    locale: &str,
) -> usize {
    let mut registered = 0usize;
    for session_id in session_ids {
                    let mut subject_details: HashMap<String, Value<'static>> = HashMap::new();
                    subject_details
                        .insert("session-id".into(), Value::Str(session_id.clone().into()));
                    // `(sa{sv})` subject: raw struct fields (Dict alone lacks `Type`).
                    let mut sb = zbus::zvariant::StructureBuilder::new();
                    sb.push_value(Value::Str("unix-session".into()));
                    sb.push_value(Value::Dict(zbus::zvariant::Dict::from(subject_details)));
                    let subject = sb.build().expect("subject struct");
                    // Whole body as one Structure: containers only impl DynamicType.
                    let mut reg_body = zbus::zvariant::StructureBuilder::new();
                    reg_body.push_value(Value::Structure(subject));
                    reg_body.push_value(Value::Str(locale.into()));
                    reg_body.push_value(Value::Str(AGENT_PATH.into()));
                    let reg_body = reg_body.build().expect("register body");
                    match authority
                        .call_method("RegisterAuthenticationAgent", &reg_body)
                        .await
                    {
                        Ok(_) => {
                            registered += 1;
                            eprintln!("tb520fu-polkit: agent registered for session {session_id}");
                        }
                        Err(e) => {
                            eprintln!("tb520fu-polkit: register session {session_id} failed: {e}");
                        }
                    }
    }
    registered
}

fn apply_submit_outcome(
    pending: &Arc<Mutex<Pending>>,
    cookie: String,
    helper_ok: bool,
    ui: &UiNotifier,
) {
    if helper_ok {
        // The setuid helper already called AuthenticationAgentResponse2 as uid 0
        // (the public method rejects non-root callers); our Begin reply just closes
        // the challenge and frees both maps.
        let (tx, next) = pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove_cookie(&cookie);
        if let Some(tx) = tx {
            let _ = tx.send(Resolve::Authenticated);
        }
        ui.send(PolkitEvent::Done { cookie });
        if let Some(next_req) = next {
            ui.send(PolkitEvent::Begin(next_req));
        }
    } else {
        // Wrong password: keep `resolvers` and `requests` alive so the user can retry
        // on the same valid polkitd cookie until they succeed, cancel, or time out.
        let still_active = pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .resolvers
            .contains_key(&cookie);
        if still_active {
            ui.send(PolkitEvent::Failure { cookie });
        } else {
            let (_, next) = pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove_cookie(&cookie);
            ui.send(PolkitEvent::Done { cookie });
            if let Some(next_req) = next {
                ui.send(PolkitEvent::Begin(next_req));
            }
        }
    }
}

async fn handle_cmd(cmd: PolkitCmd, pending: &Arc<Mutex<Pending>>, ui: &UiNotifier) {
    match cmd {
        PolkitCmd::Cancel { cookie } => {
            eprintln!("tb520fu-polkit: cancel cookie={cookie}");
            let (tx, next) = pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove_cookie(&cookie);
            if let Some(tx) = tx {
                let _ = tx.send(Resolve::Cancelled);
            }
            ui.send(PolkitEvent::Done { cookie });
            if let Some(next_req) = next {
                ui.send(PolkitEvent::Begin(next_req));
            }
        }
        PolkitCmd::Submit { cookie, password } => {
            eprintln!("tb520fu-polkit: submit cookie={cookie}");
            let req = {
                let p = pending.lock().unwrap_or_else(|e| e.into_inner());
                if p.resolvers.contains_key(&cookie) {
                    p.requests.get(&cookie).cloned()
                } else {
                    None
                }
            };
            let Some(req) = req else {
                zeroize_string(password);
                eprintln!("tb520fu-polkit: submit for unknown cookie");
                ui.send(PolkitEvent::Done { cookie });
                return;
            };
            let user = username_for_uid(req.identity_uid)
                .unwrap_or_else(|| req.identity_uid.to_string());
            let helper_ok = run_helper(&user, &cookie, &password).await;
            zeroize_string(password);
            eprintln!("tb520fu-polkit: helper user={user} ok={helper_ok}");
            apply_submit_outcome(pending, cookie, helper_ok, ui);
        }
    }
}

// ---------------- liquid-glass password dialog (tools layer) ----------------

pub enum PolkitTouch {
    None,
    FocusField,
    Cancel,
    Submit,
}

pub struct PolkitDialog {
    pub cookie: String,
    pub message: String,
    pub action_id: String,
    pub user_label: String,
    pub buf: String,
    pub error: Option<String>,
    pub verifying: bool,
    rect: RectF,
    field: RectF,
    btn_cancel: RectF,
    btn_ok: RectF,
    press: Option<(i32, f32, f32)>,
}

impl Drop for PolkitDialog {
    fn drop(&mut self) {
        zeroize_string_in_place(&mut self.buf);
    }
}

impl PolkitDialog {
    pub fn new(req: PolkitRequest) -> Self {
        Self {
            cookie: req.cookie,
            message: req.message,
            action_id: req.action_id,
            user_label: req.user_label,
            buf: String::with_capacity(128),
            error: None,
            verifying: false,
            rect: RectF::default(),
            field: RectF::default(),
            btn_cancel: RectF::default(),
            btn_ok: RectF::default(),
            press: None,
        }
    }

    pub fn caret_rect(&self) -> Option<(i32, i32, i32, i32)> {
        if self.rect.w <= 0.0 {
            return None;
        }
        let dots = self.buf.chars().count() as f32 * 9.0;
        Some((
            (self.field.x + 14.0 + dots) as i32,
            (self.field.y + 8.0) as i32,
            2,
            (self.field.h - 16.0) as i32,
        ))
    }

    pub fn render(
        &mut self,
        canvas: &mut Canvas,
        icons: &IconSet,
        text: &mut TextEngine,
        pal: &Palette,
        sw: f32,
        sh: f32,
    ) -> Vec<RectF> {
        let mw = 430.0_f32.min(sw - 32.0);
        let mh = 232.0_f32;
        let mx = ((sw - mw) * 0.5).max(16.0);
        let my = ((sh - mh) * 0.42).max(48.0);
        let card = RectF::new(mx, my, mw, mh);
        self.rect = card;
        let rad = 22.0_f32;

        let monet = tb520fu_ui::vk_renderer::active_wallpaper_monet();
        canvas.draw_glass_shadow(card, rad, 18.0, 6.0, if pal.light { 0.20 } else { 0.34 });
        if pal.glass {
            let (tint, rim, sheen) = if pal.light {
                (
                    Rgba::rgb(244, 247, 255).lerp(monet.accent, 0.14).with_alpha(0.62),
                    Rgba::rgba_f(255, 255, 255, 0.82),
                    0.065,
                )
            } else {
                (
                    Rgba::rgb(64, 72, 92).lerp(monet.accent, 0.18).with_alpha(0.55),
                    Rgba::WHITE.lerp(monet.accent, 0.22).with_alpha(0.38),
                    0.085,
                )
            };
            canvas.fill_glass_corners_styled(card, [rad; 4], pal, tint, rim, sheen, 1.0);
        } else {
            canvas.fill_round_rect(card, rad, pal.card);
            canvas.stroke_round_rect(card, rad, 1.0, pal.hair);
        }

        let ink = pal.ink;
        icons.draw(
            canvas,
            "lock",
            RectF::new(mx + 20.0, my + 18.0, 20.0, 20.0),
            pal.acc,
            2.2,
        );
        text.draw_in_rect(
            canvas,
            "需要认证",
            RectF::new(mx + 48.0, my + 14.0, mw - 68.0, 28.0),
            15.5,
            FontWeight::Bold,
            ink,
            tb520fu_ui::text::Align::Left,
        );
        text.draw_in_rect(
            canvas,
            &self.message,
            RectF::new(mx + 20.0, my + 44.0, mw - 40.0, 34.0),
            12.6,
            FontWeight::Normal,
            pal.ink2,
            tb520fu_ui::text::Align::Left,
        );
        text.draw_in_rect(
            canvas,
            &format!("{} · {}", self.user_label, self.action_id),
            RectF::new(mx + 20.0, my + 76.0, mw - 40.0, 18.0),
            10.5,
            FontWeight::Normal,
            pal.ink3,
            tb520fu_ui::text::Align::Left,
        );

        let field = RectF::new(mx + 20.0, my + 100.0, mw - 40.0, 40.0);
        self.field = field;
        let well = if pal.light {
            Rgba::rgba_f(255, 255, 255, 0.55)
        } else {
            Rgba::rgba_f(18, 24, 38, 0.40)
        };
        canvas.fill_round_rect(field, 12.0, well);
        canvas.stroke_round_rect(field, 12.0, 1.2, pal.acc.with_alpha(0.65));
        let dots = "•".repeat(self.buf.chars().count());
        text.draw_in_rect(
            canvas,
            &dots,
            RectF::new(field.x + 14.0, field.y, field.w - 28.0, field.h),
            15.0,
            FontWeight::SemiBold,
            ink,
            tb520fu_ui::text::Align::Left,
        );
        if let Some(err) = &self.error {
            text.draw_in_rect(
                canvas,
                err,
                RectF::new(mx + 22.0, my + 144.0, mw - 44.0, 18.0),
                11.0,
                FontWeight::SemiBold,
                Rgba::hex(0xf87171),
                tb520fu_ui::text::Align::Left,
            );
        } else if self.verifying {
            text.draw_in_rect(
                canvas,
                "正在验证…",
                RectF::new(mx + 22.0, my + 144.0, mw - 44.0, 18.0),
                11.0,
                FontWeight::Normal,
                pal.ink3,
                tb520fu_ui::text::Align::Left,
            );
        }

        let bw = (mw - 52.0) * 0.5;
        let bc = RectF::new(mx + 20.0, my + mh - 52.0, bw, 36.0);
        let bo = RectF::new(mx + 32.0 + bw, my + mh - 52.0, bw, 36.0);
        self.btn_cancel = bc;
        self.btn_ok = bo;
        canvas.fill_round_rect(bc, 12.0, well);
        canvas.stroke_round_rect(bc, 12.0, 1.0, pal.sep);
        text.draw_in_rect(
            canvas,
            "取消",
            bc,
            13.0,
            FontWeight::SemiBold,
            ink,
            tb520fu_ui::text::Align::Center,
        );
        let ok_alpha = if self.buf.is_empty() || self.verifying { 0.45 } else { 0.95 };
        canvas.fill_round_rect(bo, 12.0, pal.acc.with_alpha(ok_alpha));
        text.draw_in_rect(
            canvas,
            "认证",
            bo,
            13.0,
            FontWeight::SemiBold,
            Rgba::WHITE,
            tb520fu_ui::text::Align::Center,
        );
        vec![card]
    }

    pub fn on_touch_down(&mut self, slot: i32, x: f32, y: f32) -> bool {
        if !self.rect.contains(x, y) {
            // Modal: swallow outside taps without dismissing.
            return true;
        }
        self.press = Some((slot, x, y));
        true
    }

    pub fn on_touch_up(&mut self, slot: i32, x: f32, y: f32) -> PolkitTouch {
        let Some((s, x0, y0)) = self.press.take() else {
            return PolkitTouch::None;
        };
        if s != slot || (x - x0).hypot(y - y0) > 14.0 {
            return PolkitTouch::None;
        }
        if self.field.contains(x, y) {
            return PolkitTouch::FocusField;
        }
        if self.btn_cancel.contains(x, y) {
            return PolkitTouch::Cancel;
        }
        if self.btn_ok.contains(x, y) && !self.buf.is_empty() && !self.verifying {
            return PolkitTouch::Submit;
        }
        PolkitTouch::None
    }

    pub fn on_touch_cancel(&mut self) {
        self.press = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req() -> PolkitRequest {
        PolkitRequest {
            cookie: "c1".into(),
            message: "需要认证才能运行 /bin/true".into(),
            action_id: "org.freedesktop.policykit.exec".into(),
            user_label: "root".into(),
            identity: ("unix-user".into(), HashMap::new()),
            identity_uid: 0,
        }
    }

    #[test]
    fn dialog_buttons_and_field_hit() {
        let mut d = PolkitDialog::new(req());
        let mut canvas = Canvas::new(64, 64, 2.0);
        let icons = IconSet::new();
        let mut text = TextEngine::new();
        let pal = Palette::for_skin_and_accent(
            tb520fu_ui::color::Skin::GlassDark,
            tb520fu_ui::color::AccentColor::Blue,
        );
        d.render(&mut canvas, &icons, &mut text, &pal, 1472.0, 920.0);
        // field tap focuses
        assert!(d.on_touch_down(0, d.field.x + 30.0, d.field.y + 20.0));
        assert!(matches!(
            d.on_touch_up(0, d.field.x + 30.0, d.field.y + 20.0),
            PolkitTouch::FocusField
        ));
        // submit disabled while empty
        assert!(d.on_touch_down(0, d.btn_ok.x + 10.0, d.btn_ok.y + 10.0));
        assert!(matches!(
            d.on_touch_up(0, d.btn_ok.x + 10.0, d.btn_ok.y + 10.0),
            PolkitTouch::None
        ));
        d.buf = "secret".into();
        assert!(d.on_touch_down(0, d.btn_ok.x + 10.0, d.btn_ok.y + 10.0));
        assert!(matches!(
            d.on_touch_up(0, d.btn_ok.x + 10.0, d.btn_ok.y + 10.0),
            PolkitTouch::Submit
        ));
        // cancel always live
        assert!(d.on_touch_down(0, d.btn_cancel.x + 10.0, d.btn_cancel.y + 10.0));
        assert!(matches!(
            d.on_touch_up(0, d.btn_cancel.x + 10.0, d.btn_cancel.y + 10.0),
            PolkitTouch::Cancel
        ));
        // outside tap swallowed, not dismiss
        assert!(d.on_touch_down(0, 5.0, 5.0));
        assert!(matches!(d.on_touch_up(0, 5.0, 5.0), PolkitTouch::None));
        assert!(d.caret_rect().is_some());
    }

    #[test]
    fn failed_attempt_keeps_cookie_alive_for_retry_and_cleans_requests_on_done_or_cancel() {
        let pending = Arc::new(Mutex::new(Pending::default()));
        let (ev_tx, ev_rx) = std::sync::mpsc::channel();
        let ui = UiNotifier {
            tx: ev_tx,
            wakeup_fd: None,
        };
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        {
            let mut p = pending.lock().unwrap();
            p.resolvers.insert("c-1".into(), tx);
            p.requests.insert("c-1".into(), req());
        }

        // First attempt fails -> dialog gets Failure, cookie & request remain live for retry!
        apply_submit_outcome(&pending, "c-1".into(), false, &ui);
        assert!(matches!(
            ev_rx.try_recv(),
            Ok(PolkitEvent::Failure { ref cookie }) if cookie == "c-1"
        ));
        assert!(rx.try_recv().is_err(), "resolver must not be cancelled on retry");
        {
            let p = pending.lock().unwrap();
            assert!(p.resolvers.contains_key("c-1"));
            assert!(p.requests.contains_key("c-1"));
        }

        // Second attempt succeeds -> resolves Authenticated, sends Done, clears both maps.
        apply_submit_outcome(&pending, "c-1".into(), true, &ui);
        assert!(matches!(
            ev_rx.try_recv(),
            Ok(PolkitEvent::Done { ref cookie }) if cookie == "c-1"
        ));
        assert!(matches!(rx.try_recv(), Ok(Resolve::Authenticated)));
        {
            let p = pending.lock().unwrap();
            assert!(p.resolvers.is_empty());
            assert!(p.requests.is_empty());
        }

        // Cancel path also clears both maps and promotes any queued request.
        let (tx2, mut rx2) = tokio::sync::oneshot::channel();
        let (tx3, mut rx3) = tokio::sync::oneshot::channel();
        let mut req3 = req();
        req3.cookie = "c-3".into();
        {
            let mut p = pending.lock().unwrap();
            p.resolvers.insert("c-2".into(), tx2);
            p.requests.insert("c-2".into(), req());
            p.active_cookie = Some("c-2".into());
            p.resolvers.insert("c-3".into(), tx3);
            p.requests.insert("c-3".into(), req3);
            p.queue.push_back("c-3".into());
            let (removed, next) = p.remove_cookie("c-2");
            let _ = removed.expect("resolver").send(Resolve::Cancelled);
            assert_eq!(next.as_ref().map(|r| r.cookie.as_str()), Some("c-3"));
            assert_eq!(p.active_cookie.as_deref(), Some("c-3"));
            let (removed3, next3) = p.remove_cookie("c-3");
            let _ = removed3.expect("resolver3").send(Resolve::Authenticated);
            assert!(next3.is_none());
            assert!(p.active_cookie.is_none());
        }
        assert!(matches!(rx2.try_recv(), Ok(Resolve::Cancelled)));
        assert!(matches!(rx3.try_recv(), Ok(Resolve::Authenticated)));
        let p = pending.lock().unwrap();
        assert!(p.resolvers.is_empty());
        assert!(p.requests.is_empty());
        assert!(p.queue.is_empty());
    }
}
