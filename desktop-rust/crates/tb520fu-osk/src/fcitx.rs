// SPDX-License-Identifier: MIT
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{mpsc, Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use zbus::Connection;

use crate::diag::{classify_key_category, OskDiag};
use crate::kbd_watch::KbdState;
use crate::layouts::Lang;

const IC_FOCUS_UNKNOWN: u8 = 0;
const IC_FOCUS_FOCUSED: u8 = 1;
const IC_FOCUS_UNFOCUSED: u8 = 2;
const UNFOCUSED_CACHE_TTL_MS: u64 = 450;

fn mono_ms64() -> u64 {
    static T0: OnceLock<Instant> = OnceLock::new();
    T0.get_or_init(Instant::now).elapsed().as_millis() as u64
}

const MAX_CANDIDATES: usize = 240;

/// Events arriving from `fcitx5`'s `kimpanel` UI addon (physical keyboard Chinese Pinyin / IME).
#[derive(Debug, Clone)]
pub enum KimpanelEvent {
    ShowPreedit(bool),
    ShowAux(bool),
    ShowLookupTable(bool),
    Preedit {
        text: String,
        attr: String,
    },
    PreeditCaret(i32),
    Aux {
        text: String,
        attr: String,
    },
    LookupTable {
        labels: Vec<String>,
        candidates: Vec<String>,
        has_prev: bool,
        has_next: bool,
        cursor: i32,
        layout: i32,
    },
    LookupCursor(i32),
    SpotRect {
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    },
    Enable(bool),
}

/// Events arriving from `fcitx5` or D-Bus callers -> Main Wayland UI loop.
#[derive(Debug, Clone)]
pub enum FcitxEvent {
    ShowRequested { forced: bool },
    HideRequested { forced: bool },
    ToggleRequested,
    PreeditChanged(String),
    CandidatesChanged {
        list: Vec<String>,
        has_prev: bool,
        has_next: bool,
        cursor: i32,
    },
    LangChanged(Lang),
    /// Short top-bar IME indicator label (e.g. `"拼"`, `"EN"`, `"あ"`) from `kimpanel`
    /// `RegisterProperties`/`UpdateProperty` or `CurrentInputMethod`.
    ImeBadgeChanged(String),
    /// Physical-keyboard IME candidate/preedit updates delivered via `org.kde.impanel2` / `kimpanel`.
    Kimpanel(KimpanelEvent),
    /// D-Bus `fyi.tb520fu.Osk.prime` caller asks to (re-)prime fcitx5 on-screen mode.
    PrimeRequested,
    /// D-Bus `fyi.tb520fu.Osk.reload_prefs` caller asks OSK to reload `~/.config/tb520fu/osk.json`.
    ReloadPrefs,
    /// Whether `fcitx5` currently holds an active focused `InputContext` (`/y700osk` `HasFocus`).
    IcFocusChanged(bool),
    /// Direct Wayland `zwp_virtual_keyboard_v1` fallback when `fcitx5` has no focused IC or is offline.
    FallbackDirectKey(String),
    /// Direct Wayland `zwp_virtual_keyboard_v1` UTF-8 text fallback when `/y700osk` `CommitString` returns `false`.
    FallbackDirectText(String),
}

/// Commands sent from Main Wayland UI loop -> Async `zbus` Fcitx5 actor.
#[derive(Debug, Clone)]
pub enum FcitxCmd {
    TypeKey(String),
    /// Deterministically forward an edit/control key (`BackSpace`, `Return`, arrows) via
    /// `/y700osk` `fyi.y700.OskCommit1.ForwardKey` when `fcitx5` holds an active `InputContext`
    /// (preventing raw `zwp_virtual_keyboard_v1` injection from kicking `fcitx5` back to
    /// `PhysicalKeyboard` mode), falling back to `FallbackDirectKey` when unfocused.
    ForwardKey(String),
    CommitString(String),
    SelectCandidate(i32),
    Page { next: bool },
    /// Touch/pointer selection on the floating physical-keyboard `kimpanel` candidate bar.
    KimpanelSelect(i32),
    /// Touch/pointer pagination on the floating physical-keyboard `kimpanel` candidate bar.
    KimpanelPage { next: bool },
    SetLang(Lang),
    /// Toggle active input method (`org.fcitx.Fcitx.Controller1.Toggle`, same as Ctrl+Space).
    ToggleIm,
    EnterOnScreenMode,
    /// Re-assert `fcitx5` `OnScreenKeyboard` mode silently after injecting a raw `zwp_virtual_keyboard_v1` key.
    ReassertOnScreenMode,
    RequestHide,
    ClearComposition,
    /// Make fcitx5 enter `OnScreenKeyboard` mode without leaving the OSK visible.
    /// Triggered at startup, on keyboard detach / tablet-mode fold, and on fcitx5
    /// restart (settings-app DESIGN.md step 0).
    PrimeOnScreenMode,
    /// Internal signal-triggered re-announce when `org.fcitx.Fcitx5` restarts on session D-Bus.
    ReannounceAfterRestart,
}

#[derive(Clone)]
struct UiNotifier {
    tx: mpsc::Sender<FcitxEvent>,
    wakeup_fd: Option<i32>,
}

impl UiNotifier {
    fn send(&self, ev: FcitxEvent) {
        let _ = self.tx.send(ev);
        if let Some(fd) = self.wakeup_fd {
            let one: u64 = 1;
            unsafe {
                let _ = libc::write(fd, &one as *const u64 as *const libc::c_void, 8);
            }
        }
    }
}

fn now_ms32() -> u32 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| (d.as_millis() & 0xFFFF_FFFF) as u32)
        .unwrap_or(0)
}

/// Map key name -> `(X11 keysym, X11 keycode = evdev + 8)`.
/// Return X11 `ShiftMask (1)` for 7-bit ASCII uppercase `'A'..='Z'` AND US-QWERTY shifted
/// punctuation keysyms (`! @ # $ % ^ & * ( ) _ + { } | : " < > ? ~`), preventing `type_text("@")`
/// and shifted symbols from being swallowed by `fcitx5` (`VirtualKeyboardBackend1`).
pub(crate) fn keysym_shift_mask(sym: u32) -> u32 {
    if sym > 0x7f {
        return 0;
    }
    let b = sym as u8;
    if b.is_ascii_uppercase()
        || matches!(
            b,
            b'~' | b'!'
                | b'@'
                | b'#'
                | b'$'
                | b'%'
                | b'^'
                | b'&'
                | b'*'
                | b'('
                | b')'
                | b'_'
                | b'+'
                | b'{'
                | b'}'
                | b'|'
                | b':'
                | b'"'
                | b'<'
                | b'>'
                | b'?'
        )
    {
        1
    } else {
        0
    }
}

pub fn lookup_x11_key(name: &str) -> Option<(u32, u32)> {
    if name.len() == 1 {
        let b = name.as_bytes()[0];
        const LETTERS: &[u8; 26] = b"qwertyuiopasdfghjklzxcvbnm";
        const CODES: [u32; 26] = [
            24, 25, 26, 27, 28, 29, 30, 31, 32, 33, 38, 39, 40, 41, 42, 43, 44, 45, 46, 52, 53, 54,
            55, 56, 57, 58,
        ];
        let lower = b.to_ascii_lowercase();
        if let Some(pos) = LETTERS.iter().position(|&c| c == lower) {
            return Some((b as u32, CODES[pos]));
        }
        if b.is_ascii_digit() {
            let code = if b == b'0' { 19 } else { 9 + (b - b'0') as u32 };
            return Some((b as u32, code));
        }
        // Unshifted US-QWERTY punctuation carries physical X11 keycode (`evdev + 8`, `ShiftMask = 0`).
        // Shifted US-QWERTY punctuation (`! @ # ...`) uses `keycode = 0` (`keysym_shift_mask = 1`)
        // so `lookup_evdev_code` returns `None` (preventing unfocused evdev fallback from pressing
        // unshifted `'2'` for `'@'`), while `fcitx5` receives `(keysym, 0, ShiftMask)`.
        let punct_code = match b {
            b' ' => Some(65),
            b'`' => Some(49),
            b'-' => Some(20),
            b'=' => Some(21),
            b'[' => Some(34),
            b']' => Some(35),
            b'\\' => Some(51),
            b';' => Some(47),
            b'\'' => Some(48),
            b',' => Some(59),
            b'.' => Some(60),
            b'/' => Some(61),
            b'~' | b'!' | b'@' | b'#' | b'$' | b'%' | b'^' | b'&' | b'*' | b'(' | b')'
            | b'_' | b'+' | b'{' | b'}' | b'|' | b':' | b'"' | b'<' | b'>' | b'?' => Some(0),
            _ => None,
        };
        if let Some(code) = punct_code {
            return Some((b as u32, code));
        }
    }
    match name {
        "space" => Some((0x20, 65)),
        "comma" => Some((0x2c, 59)),
        "period" => Some((0x2e, 60)),
        "apostrophe" => Some((0x27, 48)),
        "slash" => Some((0x2f, 61)),
        "minus" => Some((0x2d, 20)),
        "equal" => Some((0x3d, 21)),
        "semicolon" => Some((0x3b, 47)),
        "at" => Some((0x40, 0)),
        "BackSpace" => Some((0xff08, 22)),
        "Tab" => Some((0xff09, 23)),
        "Return" => Some((0xff0d, 36)),
        "Escape" => Some((0xff1b, 9)),
        "Home" => Some((0xff50, 110)),
        "Left" => Some((0xff51, 113)),
        "Up" => Some((0xff52, 111)),
        "Right" => Some((0xff53, 114)),
        "Down" => Some((0xff54, 116)),
        "Page_Up" => Some((0xff55, 112)),
        "Page_Down" => Some((0xff56, 117)),
        "End" => Some((0xff57, 115)),
        "Delete" => Some((0xffff, 119)),
        _ => None,
    }
}

/// Map edit/combo key name -> Wayland evdev keycode (`x11_keycode - 8`).
pub fn lookup_evdev_code(name: &str) -> Option<u32> {
    lookup_x11_key(name).and_then(|(_, x11)| x11.checked_sub(8).filter(|&c| c > 0))
}

struct ImPanelIface {
    ui: UiNotifier,
    /// While set, fcitx5's show/hide echoes are our own mode-priming round trip
    /// and must not pop (or hide) the keyboard UI.
    priming: Arc<AtomicBool>,
    ic_focus_hint: Arc<AtomicU8>,
}

#[zbus::interface(name = "org.fcitx.Fcitx5.VirtualKeyboard1")]
impl ImPanelIface {
    #[zbus(name = "ShowVirtualKeyboard")]
    fn show_virtual_keyboard(&self) {
        if self.priming.load(Ordering::Relaxed) {
            return;
        }
        self.ic_focus_hint.store(IC_FOCUS_FOCUSED, Ordering::Relaxed);
        self.ui.send(FcitxEvent::ShowRequested { forced: false });
    }

    #[zbus(name = "HideVirtualKeyboard")]
    fn hide_virtual_keyboard(&self) {
        if self.priming.load(Ordering::Relaxed) {
            return;
        }
        self.ic_focus_hint
            .store(IC_FOCUS_UNFOCUSED, Ordering::Relaxed);
        self.ui.send(FcitxEvent::HideRequested { forced: false });
    }

    #[zbus(name = "UpdateCandidateArea")]
    fn update_candidate_area(
        &self,
        mut candidates: Vec<String>,
        has_prev: bool,
        has_next: bool,
        _page_index: i32,
        global_cursor_index: i32,
    ) {
        self.ic_focus_hint.store(IC_FOCUS_FOCUSED, Ordering::Relaxed);
        if candidates.len() > MAX_CANDIDATES {
            candidates.truncate(MAX_CANDIDATES);
        }
        self.ui.send(FcitxEvent::CandidatesChanged {
            list: candidates,
            has_prev,
            has_next,
            cursor: global_cursor_index,
        });
    }

    #[zbus(name = "UpdatePreeditArea")]
    fn update_preedit_area(&self, preedit: String) {
        self.ic_focus_hint.store(IC_FOCUS_FOCUSED, Ordering::Relaxed);
        self.ui.send(FcitxEvent::PreeditChanged(preedit));
    }

    #[zbus(name = "UpdatePreeditCaret")]
    fn update_preedit_caret(&self, _caret: i32) {}

    #[zbus(name = "NotifyIMActivated")]
    fn notify_im_activated(&self, unique_name: String) {
        let lang = im_to_lang(&unique_name);
        self.ui.send(FcitxEvent::LangChanged(lang));
        self.ui.send(FcitxEvent::ImeBadgeChanged(im_to_badge(&unique_name)));
    }

    #[zbus(name = "NotifyIMDeactivated")]
    fn notify_im_deactivated(&self, _unique_name: String) {}

    #[zbus(name = "NotifyIMListChanged")]
    fn notify_im_list_changed(&self) {}
}

/// KDE Kimpanel v2 D-Bus receiver (`org.kde.impanel2` at `/org/kde/impanel`).
/// Captures physical-keyboard Pinyin candidate tables & spot rects from `fcitx5`'s `kimpanel`
/// addon so `tb520fu-shell` can render its OriginOS frosted-glass candidate bar at the caret
/// (and automatically suppresses `fcitx5`'s unthemed `classicui` popup).
struct Kimpanel2Iface {
    ui: UiNotifier,
}

#[zbus::interface(name = "org.kde.impanel2")]
impl Kimpanel2Iface {
    #[zbus(name = "SetSpotRect")]
    fn set_spot_rect(&self, x: i32, y: i32, w: i32, h: i32) {
        self.ui.send(FcitxEvent::Kimpanel(KimpanelEvent::SpotRect { x, y, w, h }));
    }

    #[zbus(name = "SetRelativeSpotRect")]
    fn set_relative_spot_rect(&self, x: i32, y: i32, w: i32, h: i32) {
        let _ = (x, y, w, h);
    }

    #[zbus(name = "SetRelativeSpotRectV2")]
    fn set_relative_spot_rect_v2(&self, x: i32, y: i32, w: i32, h: i32, scale: f64) {
        let _ = (x, y, w, h, scale);
    }

    #[zbus(name = "SetLookupTable")]
    fn set_lookup_table(
        &self,
        mut labels: Vec<String>,
        mut texts: Vec<String>,
        _attrs: Vec<String>,
        has_prev: bool,
        has_next: bool,
        cursor: i32,
        layout: i32,
    ) {
        if texts.len() > MAX_CANDIDATES {
            texts.truncate(MAX_CANDIDATES);
        }
        if labels.len() > texts.len() {
            labels.truncate(texts.len());
        }
        while labels.len() < texts.len() {
            labels.push(format!("{}.", labels.len() + 1));
        }
        self.ui.send(FcitxEvent::Kimpanel(KimpanelEvent::LookupTable {
            labels,
            candidates: texts,
            has_prev,
            has_next,
            cursor,
            layout,
        }));
    }
}

struct OskCtrlIface {
    ui: UiNotifier,
}

#[zbus::interface(name = "fyi.tb520fu.Osk")]
impl OskCtrlIface {
    #[zbus(name = "show")]
    fn show(&self) {
        self.ui.send(FcitxEvent::ShowRequested { forced: true });
    }

    #[zbus(name = "hide")]
    fn hide(&self) {
        self.ui.send(FcitxEvent::HideRequested { forced: true });
    }

    #[zbus(name = "toggle")]
    fn toggle(&self) {
        self.ui.send(FcitxEvent::ToggleRequested);
    }

    /// Re-prime fcitx5 on-screen keyboard mode (no-op when a physical keyboard is
    /// attached and not folded). Exposed for testing and for the control center.
    #[zbus(name = "prime")]
    fn prime(&self) {
        self.ui.send(FcitxEvent::PrimeRequested);
    }

    #[zbus(name = "reload_prefs")]
    fn reload_prefs(&self) {
        self.ui.send(FcitxEvent::ReloadPrefs);
    }
}

struct PuriOskIface {
    ui: UiNotifier,
}

#[zbus::interface(name = "sm.puri.OSK0")]
impl PuriOskIface {
    #[zbus(name = "SetVisible")]
    fn set_visible(&self, visible: bool) {
        if visible {
            self.ui.send(FcitxEvent::ShowRequested { forced: true });
        } else {
            self.ui.send(FcitxEvent::HideRequested { forced: true });
        }
    }
}

fn im_to_lang(im: &str) -> Lang {
    if im.starts_with("keyboard-") {
        Lang::En
    } else if im == "mozc" || im == "anthy" {
        Lang::Ja
    } else {
        Lang::Zh
    }
}

fn normalize_badge_text(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if s.is_ascii() {
        let up: String = s
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .take(2)
            .collect::<String>()
            .to_ascii_uppercase();
        if up.is_empty() { None } else { Some(up) }
    } else {
        let ch: String = s.chars().take(1).collect();
        if ch.is_empty() { None } else { Some(ch) }
    }
}

/// Derive a concise status-bar IME badge from an fcitx5 IM unique name (`pinyin`, `keyboard-us`, ...).
pub fn im_to_badge(im: &str) -> String {
    let lower = im.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("keyboard-") {
        let code = rest.split('-').next().unwrap_or("en");
        if code == "us" || code == "gb" || code.is_empty() {
            return "EN".into();
        }
        return normalize_badge_text(code).unwrap_or_else(|| "EN".into());
    }
    if lower.contains("pinyin") || lower.contains("shuangpin") {
        "拼".into()
    } else if lower.contains("rime") {
        "中".into()
    } else if lower.contains("wubi") {
        "五".into()
    } else if lower.contains("mozc") || lower.contains("anthy") || lower.contains("kkc") {
        "あ".into()
    } else {
        "中".into()
    }
}

/// Parse an fcitx5 kimpanel property descriptor (`"/Fcitx/im:Pinyin:fcitx-pinyin::menu,label=拼"`).
/// Returns `Some((badge, inferred_lang))` only for the primary `/Fcitx/im` status item.
pub fn parse_kimpanel_im_badge(prop: &str) -> Option<(String, Option<Lang>)> {
    let mut parts = prop.splitn(5, ':');
    let key = parts.next()?;
    if key != "/Fcitx/im" {
        return None;
    }
    let title = parts.next().unwrap_or("");
    let icon = parts.next().unwrap_or("");
    let _tip = parts.next().unwrap_or("");
    let hints = parts.next().unwrap_or("");

    let mut label: Option<&str> = None;
    for tok in hints.split(',') {
        if let Some(v) = tok.strip_prefix("label=") {
            if !v.trim().is_empty() {
                label = Some(v.trim());
                break;
            }
        }
    }

    let badge = label.and_then(normalize_badge_text).unwrap_or_else(|| {
        let icon_l = icon.to_ascii_lowercase();
        let title_l = title.to_ascii_lowercase();
        if icon_l.contains("keyboard") || title_l.starts_with("keyboard") {
            "EN".into()
        } else if icon_l.contains("pinyin") || title_l.contains("pinyin") || title.contains("拼音") {
            "拼".into()
        } else if icon_l.contains("rime") || title_l.contains("rime") {
            "中".into()
        } else if icon_l.contains("mozc") || icon_l.contains("anthy") || title_l.contains("mozc") {
            "あ".into()
        } else {
            normalize_badge_text(title).unwrap_or_else(|| "中".into())
        }
    });

    let icon_l = icon.to_ascii_lowercase();
    let title_l = title.to_ascii_lowercase();
    let lang = if icon_l.contains("keyboard") || title_l.starts_with("keyboard") || badge == "EN" {
        Some(Lang::En)
    } else if badge == "あ" || icon_l.contains("mozc") || icon_l.contains("anthy") {
        Some(Lang::Ja)
    } else {
        Some(Lang::Zh)
    };
    Some((badge, lang))
}

pub fn spawn_fcitx_bridge(
    preview_mode: bool,
    wakeup_fd: Option<i32>,
    kbd: KbdState,
) -> (tokio::sync::mpsc::UnboundedSender<FcitxCmd>, mpsc::Receiver<FcitxEvent>) {
    let (ev_tx_raw, ev_rx) = mpsc::channel::<FcitxEvent>();
    let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel::<FcitxCmd>();

    if preview_mode {
        return (cmd_tx, ev_rx);
    }

    // Shared with ImPanelIface: drop fcitx5's show/hide echoes while we prime the
    // on-screen mode, so priming never pops or hides the keyboard UI.
    let priming = Arc::new(AtomicBool::new(false));
    let osk_visible = Arc::new(AtomicBool::new(false));
    let ic_focus_hint = Arc::new(AtomicU8::new(IC_FOCUS_UNKNOWN));
    let unfocused_checked_ms = Arc::new(AtomicU64::new(0));
    let watcher_tx = cmd_tx.clone();
    let initial_prime_tx = cmd_tx.clone();

    let ui = UiNotifier {
        tx: ev_tx_raw,
        wakeup_fd,
    };
    std::thread::Builder::new()
        .name("tb520fu-ime-dbus".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio runtime");
            rt.block_on(async move {
                let Ok(conn) = (match zbus::connection::Builder::session() {
                    Ok(b) => b.build().await,
                    Err(e) => Err(e),
                }) else {
                    eprintln!("tb520fu-osk: session D-Bus unavailable");
                    ui.send(FcitxEvent::IcFocusChanged(false));
                    return;
                };
                // Dedicated signal-only D-Bus connection so bounded `MessageStream`s never
                // stall `conn`'s `SocketReader` during outgoing RPC `.await`s.
                let sig_conn = match zbus::connection::Builder::session() {
                    Ok(b) => b.build().await.ok(),
                    Err(_) => None,
                };

                // Export VirtualKeyboard, Kimpanel2 (physical keyboard Pinyin), OSK control, and sm.puri.OSK0
                let _ = conn
                    .object_server()
                    .at(
                        "/org/fcitx/virtualkeyboard/impanel",
                        ImPanelIface {
                            ui: ui.clone(),
                            priming: priming.clone(),
                            ic_focus_hint: ic_focus_hint.clone(),
                        },
                    )
                    .await;
                let _ = conn
                    .object_server()
                    .at("/org/kde/impanel", Kimpanel2Iface { ui: ui.clone() })
                    .await;
                let _ = conn
                    .object_server()
                    .at("/Osk", OskCtrlIface { ui: ui.clone() })
                    .await;
                let _ = conn
                    .object_server()
                    .at("/sm/puri/OSK0", PuriOskIface { ui: ui.clone() })
                    .await;

                let _ = conn.request_name("org.fcitx.Fcitx5.VirtualKeyboard").await;
                let _ = conn.request_name("org.kde.impanel").await;
                let _ = conn.request_name("fyi.tb520fu.Osk").await;
                let _ = conn.request_name("sm.puri.OSK0").await;

                // Announce Kimpanel v1 + v2 readiness so fcitx5 switches active UI to kimpanel!
                announce_kimpanel_created(&conn).await;

                // Subscribe to `org.kde.kimpanel.inputmethod` signals emitted by fcitx5
                {
                    let conn_k = sig_conn.as_ref().unwrap_or(&conn).clone();
                    let ui_k = ui.clone();
                    tokio::spawn(async move {
                        let Ok(rule) = zbus::MatchRule::builder()
                            .msg_type(zbus::message::Type::Signal)
                            .interface("org.kde.kimpanel.inputmethod")
                            .map(|b| b.build())
                        else {
                            return;
                        };
                        let Ok(mut stream) =
                            zbus::MessageStream::for_match_rule(rule, &conn_k, Some(64)).await
                        else {
                            return;
                        };
                        while let Some(msg) = next_bus_msg(&mut stream).await {
                            let hdr = msg.header();
                            let Some(member) = hdr.member() else {
                                continue;
                            };
                            match member.as_str() {
                                "ShowPreedit" => {
                                    if let Ok(v) = msg.body().deserialize::<bool>() {
                                        ui_k.send(FcitxEvent::Kimpanel(KimpanelEvent::ShowPreedit(v)));
                                    }
                                }
                                "ShowAux" => {
                                    if let Ok(v) = msg.body().deserialize::<bool>() {
                                        ui_k.send(FcitxEvent::Kimpanel(KimpanelEvent::ShowAux(v)));
                                    }
                                }
                                "ShowLookupTable" => {
                                    if let Ok(v) = msg.body().deserialize::<bool>() {
                                        ui_k.send(FcitxEvent::Kimpanel(
                                            KimpanelEvent::ShowLookupTable(v),
                                        ));
                                    }
                                }
                                "UpdatePreeditText" => {
                                    if let Ok((text, attr)) =
                                        msg.body().deserialize::<(String, String)>()
                                    {
                                        ui_k.send(FcitxEvent::Kimpanel(KimpanelEvent::Preedit {
                                            text,
                                            attr,
                                        }));
                                    }
                                }
                                "UpdatePreeditCaret" => {
                                    if let Ok(pos) = msg.body().deserialize::<i32>() {
                                        ui_k.send(FcitxEvent::Kimpanel(
                                            KimpanelEvent::PreeditCaret(pos),
                                        ));
                                    }
                                }
                                "UpdateAux" => {
                                    if let Ok((text, attr)) =
                                        msg.body().deserialize::<(String, String)>()
                                    {
                                        ui_k.send(FcitxEvent::Kimpanel(KimpanelEvent::Aux {
                                            text,
                                            attr,
                                        }));
                                    }
                                }
                                "UpdateLookupTableCursor" => {
                                    if let Ok(pos) = msg.body().deserialize::<i32>() {
                                        ui_k.send(FcitxEvent::Kimpanel(
                                            KimpanelEvent::LookupCursor(pos),
                                        ));
                                    }
                                }
                                "UpdateSpotLocation" => {
                                    if let Ok((x, y)) = msg.body().deserialize::<(i32, i32)>() {
                                        ui_k.send(FcitxEvent::Kimpanel(KimpanelEvent::SpotRect {
                                            x,
                                            y,
                                            w: 1,
                                            h: 22,
                                        }));
                                    }
                                }
                                "Enable" => {
                                    if let Ok(v) = msg.body().deserialize::<bool>() {
                                        ui_k.send(FcitxEvent::Kimpanel(KimpanelEvent::Enable(v)));
                                    }
                                }
                                "UpdateProperty" => {
                                    if let Ok(prop) = msg.body().deserialize::<String>() {
                                        if let Some((badge, lang)) = parse_kimpanel_im_badge(&prop) {
                                            ui_k.send(FcitxEvent::ImeBadgeChanged(badge));
                                            if let Some(l) = lang {
                                                ui_k.send(FcitxEvent::LangChanged(l));
                                            }
                                        }
                                    }
                                }
                                "RegisterProperties" => {
                                    if let Ok(props) = msg.body().deserialize::<Vec<String>>() {
                                        for prop in &props {
                                            if let Some((badge, lang)) =
                                                parse_kimpanel_im_badge(prop)
                                            {
                                                ui_k.send(FcitxEvent::ImeBadgeChanged(badge));
                                                if let Some(l) = lang {
                                                    ui_k.send(FcitxEvent::LangChanged(l));
                                                }
                                                break;
                                            }
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                    });
                }

                // Detect preferred Chinese IM ("rime" vs "pinyin") and current IM
                let mut zh_im = detect_chinese_im(&conn).await;
                if let Ok(reply) = conn
                    .call_method(
                        Some("org.fcitx.Fcitx5"),
                        "/controller",
                        Some("org.fcitx.Fcitx.Controller1"),
                        "CurrentInputMethod",
                        &(),
                    )
                    .await
                {
                    if let Ok(cur) = reply.body().deserialize::<String>() {
                        if !cur.is_empty() {
                            if !cur.starts_with("keyboard-") && cur != "mozc" {
                                zh_im = cur.clone();
                            }
                            ui.send(FcitxEvent::LangChanged(im_to_lang(&cur)));
                            ui.send(FcitxEvent::ImeBadgeChanged(im_to_badge(&cur)));
                        }
                    }
                }

                // fcitx5 resets InputMethodMode to PhysicalKeyboard on every (re)start.
                // Watch its bus name on `sig_conn` without performing sleeps/RPCs inside the stream loop!
                {
                    let conn_w = sig_conn.as_ref().unwrap_or(&conn).clone();
                    tokio::spawn(async move {
                        let Ok(rule) = zbus::MatchRule::builder()
                            .msg_type(zbus::message::Type::Signal)
                            .interface("org.freedesktop.DBus")
                            .and_then(|b| b.member("NameOwnerChanged"))
                            .and_then(|b| b.arg(0, "org.fcitx.Fcitx5"))
                            .map(|b| b.build())
                        else {
                            return;
                        };
                        loop {
                            let Ok(mut stream) =
                                zbus::MessageStream::for_match_rule(rule.clone(), &conn_w, Some(16))
                                    .await
                            else {
                                tokio::time::sleep(Duration::from_millis(750)).await;
                                continue;
                            };
                            while let Some(msg) = next_bus_msg(&mut stream).await {
                                if let Ok((name, _old, new)) =
                                    msg.body().deserialize::<(String, String, String)>()
                                {
                                    if name == "org.fcitx.Fcitx5" && !new.is_empty() {
                                        let _ = watcher_tx.send(FcitxCmd::ReannounceAfterRestart);
                                    }
                                }
                            }
                            tokio::time::sleep(Duration::from_millis(500)).await;
                        }
                    });
                }
                let _ = initial_prime_tx.send(FcitxCmd::PrimeOnScreenMode);

                // Stamp ingress arrival time immediately so any actor backlog is measured to the µs.
                let (stamped_tx, mut stamped_rx) =
                    tokio::sync::mpsc::unbounded_channel::<(u64, Instant, FcitxCmd)>();
                tokio::spawn(async move {
                    while let Some(c) = cmd_rx.recv().await {
                        let seq = OskDiag::global().next_seq();
                        if stamped_tx.send((seq, Instant::now(), c)).is_err() {
                            break;
                        }
                    }
                });

                while let Some((seq, enqueued_at, cmd)) = stamped_rx.recv().await {
                    let queue_us = enqueued_at.elapsed().as_micros() as u64;
                    let t_rpc0 = Instant::now();
                    match cmd {
                        FcitxCmd::ReannounceAfterRestart => {
                            let conn_bg = conn.clone();
                            let ui_bg = ui.clone();
                            let priming_bg = priming.clone();
                            let vis_bg = osk_visible.clone();
                            let kbd_bg = kbd.clone();
                            // Run 800ms restart settle off the main keystroke queue so `cmd_rx` never stalls!
                            tokio::spawn(async move {
                                tokio::time::sleep(Duration::from_millis(800)).await;
                                announce_kimpanel_created(&conn_bg).await;
                                if let Ok(reply) = conn_bg
                                    .call_method(
                                        Some("org.fcitx.Fcitx5"),
                                        "/controller",
                                        Some("org.fcitx.Fcitx.Controller1"),
                                        "CurrentInputMethod",
                                        &(),
                                    )
                                    .await
                                {
                                    if let Ok(cur) = reply.body().deserialize::<String>() {
                                        if !cur.is_empty() {
                                            ui_bg.send(FcitxEvent::LangChanged(im_to_lang(&cur)));
                                            ui_bg.send(FcitxEvent::ImeBadgeChanged(im_to_badge(
                                                &cur,
                                            )));
                                        }
                                    }
                                }
                                prime_on_screen_mode(&conn_bg, &priming_bg, &vis_bg, &kbd_bg)
                                    .await;
                            });
                        }
                        FcitxCmd::PrimeOnScreenMode => {
                            if osk_visible.load(Ordering::Relaxed) {
                                OskDiag::global()
                                    .record_prime("prime_skip_visible", queue_us, 0, true);
                                continue;
                            }
                            let conn_bg = conn.clone();
                            let priming_bg = priming.clone();
                            let vis_bg = osk_visible.clone();
                            let kbd_bg = kbd.clone();
                            // Detached background prime with bounded cold-boot backoff so
                            // `tb520fu-shell.service` starting ahead of `fcitx5` achieves 100% prime_bg!
                            tokio::spawn(async move {
                                let t0 = Instant::now();
                                let mut ok = false;
                                for &delay_ms in &[0u64, 250, 600, 1400, 3000] {
                                    if delay_ms > 0 {
                                        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                                    }
                                    if vis_bg.load(Ordering::Relaxed) {
                                        ok = true;
                                        break;
                                    }
                                    if !kbd_bg.should_prime() {
                                        OskDiag::global().record_prime(
                                            "prime_skip_docked",
                                            queue_us,
                                            t0.elapsed().as_micros() as u64,
                                            true,
                                        );
                                        return;
                                    }
                                    if prime_on_screen_mode(&conn_bg, &priming_bg, &vis_bg, &kbd_bg)
                                        .await
                                    {
                                        ok = true;
                                        break;
                                    }
                                }
                                OskDiag::global().record_prime(
                                    "prime_bg",
                                    queue_us,
                                    t0.elapsed().as_micros() as u64,
                                    ok,
                                );
                            });
                        }
                        FcitxCmd::EnterOnScreenMode => {
                            osk_visible.store(true, Ordering::Relaxed);
                            let ok = ensure_fcitx_osk_mode(&conn).await;
                            let focused = if ok {
                                query_fcitx_has_focus(&conn).await.unwrap_or(false)
                            } else {
                                false
                            };
                            ic_focus_hint.store(
                                if focused {
                                    IC_FOCUS_FOCUSED
                                } else {
                                    IC_FOCUS_UNFOCUSED
                                },
                                Ordering::Relaxed,
                            );
                            if !focused {
                                unfocused_checked_ms.store(mono_ms64(), Ordering::Relaxed);
                            }
                            ui.send(FcitxEvent::IcFocusChanged(focused));
                            OskDiag::global().record_prime(
                                "enter_osk",
                                queue_us,
                                t_rpc0.elapsed().as_micros() as u64,
                                ok,
                            );
                        }
                        FcitxCmd::ReassertOnScreenMode => {
                            priming.store(true, Ordering::Relaxed);
                            let ok = ensure_fcitx_osk_mode(&conn).await;
                            priming.store(false, Ordering::Relaxed);
                            OskDiag::global().record_prime(
                                "reassert_osk",
                                queue_us,
                                t_rpc0.elapsed().as_micros() as u64,
                                ok,
                            );
                        }
                        FcitxCmd::RequestHide => {
                            osk_visible.store(false, Ordering::Relaxed);
                            let _ = conn
                                .call_method(
                                    Some("org.fcitx.Fcitx5"),
                                    "/virtualkeyboard",
                                    Some("org.fcitx.Fcitx.VirtualKeyboard1"),
                                    "HideVirtualKeyboard",
                                    &(),
                                )
                                .await;
                        }
                        FcitxCmd::ClearComposition => {
                            let _ = process_key_with_retry(&conn, 0xff1b, 9, 0, false).await;
                            let _ = process_key_with_retry(&conn, 0xff1b, 9, 0, true).await;
                        }
                        FcitxCmd::TypeKey(name) => {
                            let cat = classify_key_category(&name, false);
                            let hint = ic_focus_hint.load(Ordering::Relaxed);
                            let now_ms = mono_ms64();
                            // Fast-path 1: recently verified unfocused (e.g. Android/non-fcitx window)
                            // -> bypass all 3 D-Bus round-trips (0.00 ms!) and inject directly via Wayland VK.
                            if hint == IC_FOCUS_UNFOCUSED
                                && now_ms.saturating_sub(
                                    unfocused_checked_ms.load(Ordering::Relaxed),
                                ) < UNFOCUSED_CACHE_TTL_MS
                            {
                                ui.send(FcitxEvent::FallbackDirectKey(name));
                                OskDiag::global().record_key_rpc(
                                    seq,
                                    "type_key_fast_fb",
                                    cat,
                                    queue_us,
                                    t_rpc0.elapsed().as_micros() as u64,
                                    true,
                                );
                                continue;
                            }
                            // Fast-path 2: only probe `/y700osk` `HasFocus` when focus is NOT already
                            // known-focused (eliminates 1 synchronous D-Bus round-trip on every letter!).
                            if hint != IC_FOCUS_FOCUSED {
                                match query_fcitx_has_focus(&conn).await {
                                    Some(true) => {
                                        ic_focus_hint.store(IC_FOCUS_FOCUSED, Ordering::Relaxed);
                                        ui.send(FcitxEvent::IcFocusChanged(true));
                                    }
                                    Some(false) | None => {
                                        ic_focus_hint
                                            .store(IC_FOCUS_UNFOCUSED, Ordering::Relaxed);
                                        unfocused_checked_ms.store(mono_ms64(), Ordering::Relaxed);
                                        ui.send(FcitxEvent::IcFocusChanged(false));
                                        ui.send(FcitxEvent::FallbackDirectKey(name));
                                        OskDiag::global().record_key_rpc(
                                            seq,
                                            "type_key",
                                            cat,
                                            queue_us,
                                            t_rpc0.elapsed().as_micros() as u64,
                                            true,
                                        );
                                        continue;
                                    }
                                }
                            }
                            if let Some((sym, code)) = lookup_x11_key(&name) {
                                let state = keysym_shift_mask(sym);
                                let down_ok =
                                    process_key_with_retry(&conn, sym, code, state, false).await;
                                let up_ok =
                                    process_key_with_retry(&conn, sym, code, state, true).await;
                                let fb = !down_ok && !up_ok;
                                if fb {
                                    ic_focus_hint.store(IC_FOCUS_UNFOCUSED, Ordering::Relaxed);
                                    unfocused_checked_ms.store(mono_ms64(), Ordering::Relaxed);
                                    ui.send(FcitxEvent::IcFocusChanged(false));
                                    ui.send(FcitxEvent::FallbackDirectKey(name));
                                }
                                OskDiag::global().record_key_rpc(
                                    seq,
                                    "type_key",
                                    cat,
                                    queue_us,
                                    t_rpc0.elapsed().as_micros() as u64,
                                    fb,
                                );
                            } else {
                                ui.send(FcitxEvent::FallbackDirectText(name));
                                OskDiag::global().record_key_rpc(
                                    seq,
                                    "type_key_text",
                                    cat,
                                    queue_us,
                                    t_rpc0.elapsed().as_micros() as u64,
                                    true,
                                );
                            }
                        }
                        FcitxCmd::ForwardKey(name) => {
                            let cat = classify_key_category(&name, false);
                            let hint = ic_focus_hint.load(Ordering::Relaxed);
                            let now_ms = mono_ms64();
                            if hint == IC_FOCUS_UNFOCUSED
                                && now_ms.saturating_sub(
                                    unfocused_checked_ms.load(Ordering::Relaxed),
                                ) < UNFOCUSED_CACHE_TTL_MS
                            {
                                ui.send(FcitxEvent::FallbackDirectKey(name));
                                OskDiag::global().record_key_rpc(
                                    seq,
                                    "fwd_key_fast_fb",
                                    cat,
                                    queue_us,
                                    t_rpc0.elapsed().as_micros() as u64,
                                    true,
                                );
                                continue;
                            }
                            let code = lookup_x11_key(&name).map(|(_, c)| c).unwrap_or(0);
                            let down_res = tokio::time::timeout(
                                Duration::from_millis(350),
                                conn.call_method(
                                    Some("org.fcitx.Fcitx5"),
                                    "/y700osk",
                                    Some("fyi.y700.OskCommit1"),
                                    "ForwardKey",
                                    &(name.as_str(), code, false),
                                ),
                            )
                            .await;
                            let forwarded = match down_res {
                                Ok(Ok(reply)) => reply.body().deserialize::<bool>().unwrap_or(false),
                                _ => false,
                            };
                            if forwarded {
                                let _ = tokio::time::timeout(
                                    Duration::from_millis(350),
                                    conn.call_method(
                                        Some("org.fcitx.Fcitx5"),
                                        "/y700osk",
                                        Some("fyi.y700.OskCommit1"),
                                        "ForwardKey",
                                        &(name.as_str(), code, true),
                                    ),
                                )
                                .await;
                                ic_focus_hint.store(IC_FOCUS_FOCUSED, Ordering::Relaxed);
                                ui.send(FcitxEvent::IcFocusChanged(true));
                                OskDiag::global().record_key_rpc(
                                    seq,
                                    "fwd_key",
                                    cat,
                                    queue_us,
                                    t_rpc0.elapsed().as_micros() as u64,
                                    false,
                                );
                            } else {
                                ic_focus_hint.store(IC_FOCUS_UNFOCUSED, Ordering::Relaxed);
                                unfocused_checked_ms.store(mono_ms64(), Ordering::Relaxed);
                                ui.send(FcitxEvent::IcFocusChanged(false));
                                ui.send(FcitxEvent::FallbackDirectKey(name));
                                OskDiag::global().record_key_rpc(
                                    seq,
                                    "fwd_key",
                                    cat,
                                    queue_us,
                                    t_rpc0.elapsed().as_micros() as u64,
                                    true,
                                );
                            }
                        }
                        FcitxCmd::CommitString(s) => {
                            if s.is_empty() {
                                continue;
                            }
                            let cat = classify_key_category(&s, true);
                            // Fast-path ONLY for pure 7-bit ASCII when verified unfocused within TTL.
                            // Non-ASCII CJK text MUST ALWAYS probe `/y700osk` (`zwp_text_input_v3 -> zui-wm -> BridgeIME`)
                            // so `KbMode::Side` never drops Chinese characters into dynamic XKB keymap fallback!
                            if s.is_ascii()
                                && ic_focus_hint.load(Ordering::Relaxed) == IC_FOCUS_UNFOCUSED
                                && mono_ms64().saturating_sub(
                                    unfocused_checked_ms.load(Ordering::Relaxed),
                                ) < UNFOCUSED_CACHE_TTL_MS
                            {
                                ui.send(FcitxEvent::FallbackDirectText(s));
                                OskDiag::global().record_key_rpc(
                                    seq,
                                    "commit_fast_fb",
                                    cat,
                                    queue_us,
                                    t_rpc0.elapsed().as_micros() as u64,
                                    true,
                                );
                                continue;
                            }
                            // 1. Direct fcitx5 OskCommit1 addon (/y700osk) — check the returned `bool`!
                            //    `y700osk.cpp` returns `Ok(false)` whenever no `fcitx5` InputContext has focus.
                            let addon_res = tokio::time::timeout(
                                Duration::from_millis(400),
                                conn.call_method(
                                    Some("org.fcitx.Fcitx5"),
                                    "/y700osk",
                                    Some("fyi.y700.OskCommit1"),
                                    "CommitString",
                                    &(s.as_str(),),
                                ),
                            )
                            .await;
                            match addon_res {
                                Ok(Ok(reply)) => {
                                    if reply.body().deserialize::<bool>().unwrap_or(false) {
                                        ic_focus_hint.store(IC_FOCUS_FOCUSED, Ordering::Relaxed);
                                        ui.send(FcitxEvent::IcFocusChanged(true));
                                        OskDiag::global().record_key_rpc(
                                            seq,
                                            "commit_str",
                                            cat,
                                            queue_us,
                                            t_rpc0.elapsed().as_micros() as u64,
                                            false,
                                        );
                                        continue;
                                    }
                                    // `fcitx5` is running, `/y700osk` answered, and NO InputContext is focused:
                                    // fall back directly to Wayland `zwp_virtual_keyboard_v1` (`send_vk_text`)!
                                    ic_focus_hint.store(IC_FOCUS_UNFOCUSED, Ordering::Relaxed);
                                    unfocused_checked_ms.store(mono_ms64(), Ordering::Relaxed);
                                    ui.send(FcitxEvent::IcFocusChanged(false));
                                    ui.send(FcitxEvent::FallbackDirectText(s));
                                    OskDiag::global().record_key_rpc(
                                        seq,
                                        "commit_str",
                                        cat,
                                        queue_us,
                                        t_rpc0.elapsed().as_micros() as u64,
                                        true,
                                    );
                                    continue;
                                }
                                _ => {}
                            }
                            // 2. `/y700osk` addon unavailable: try VirtualKeyboardBackend1 for ASCII if focused,
                            //    otherwise fall back to Wayland `zwp_virtual_keyboard_v1` (`FallbackDirectText`).
                            if s.bytes().all(|b| (0x20..0x7f).contains(&b))
                                && query_fcitx_has_focus(&conn).await == Some(true)
                            {
                                let mut all_ok = true;
                                for b in s.bytes() {
                                    let single = [b];
                                    let ch_str = std::str::from_utf8(&single).unwrap_or("");
                                    let (sym, code) = lookup_x11_key(ch_str).unwrap_or((b as u32, 0));
                                    let mask = keysym_shift_mask(sym);
                                    let ok1 =
                                        process_key_with_retry(&conn, sym, code, mask, false).await;
                                    let ok2 =
                                        process_key_with_retry(&conn, sym, code, mask, true).await;
                                    if !ok1 && !ok2 {
                                        all_ok = false;
                                        break;
                                    }
                                }
                                if all_ok {
                                    OskDiag::global().record_key_rpc(
                                        seq,
                                        "commit_ascii",
                                        cat,
                                        queue_us,
                                        t_rpc0.elapsed().as_micros() as u64,
                                        false,
                                    );
                                    continue;
                                }
                            }
                            ui.send(FcitxEvent::FallbackDirectText(s));
                            OskDiag::global().record_key_rpc(
                                seq,
                                "commit_fb",
                                cat,
                                queue_us,
                                t_rpc0.elapsed().as_micros() as u64,
                                true,
                            );
                        }
                        FcitxCmd::SelectCandidate(idx) => {
                            let res = conn
                                .call_method(
                                    Some("org.fcitx.Fcitx5"),
                                    "/virtualkeyboard",
                                    Some("org.fcitx.Fcitx5.VirtualKeyboardBackend1"),
                                    "SelectCandidate",
                                    &(idx,),
                                )
                                .await;
                            if res.is_err() {
                                let _ = conn
                                    .call_method(
                                        Some("org.fcitx.Fcitx5"),
                                        "/virtualkeyboard",
                                        Some("org.fcitx.Fcitx.VirtualKeyboard1"),
                                        "ShowVirtualKeyboard",
                                        &(),
                                    )
                                    .await;
                                let _ = conn
                                    .call_method(
                                        Some("org.fcitx.Fcitx5"),
                                        "/virtualkeyboard",
                                        Some("org.fcitx.Fcitx5.VirtualKeyboardBackend1"),
                                        "SelectCandidate",
                                        &(idx,),
                                    )
                                    .await;
                            }
                            OskDiag::global().record_key_rpc(
                                seq,
                                "select_cand",
                                "cand",
                                queue_us,
                                t_rpc0.elapsed().as_micros() as u64,
                                false,
                            );
                        }
                        FcitxCmd::Page { next } => {
                            let member = if next { "NextPage" } else { "PrevPage" };
                            let _ = conn
                                .call_method(
                                    Some("org.fcitx.Fcitx5"),
                                    "/virtualkeyboard",
                                    Some("org.fcitx.Fcitx5.VirtualKeyboardBackend1"),
                                    member,
                                    &(),
                                )
                                .await;
                        }
                        FcitxCmd::KimpanelSelect(idx) => {
                            let _ = conn
                                .emit_signal(
                                    None::<&str>,
                                    "/org/kde/impanel",
                                    "org.kde.impanel",
                                    "SelectCandidate",
                                    &(idx,),
                                )
                                .await;
                        }
                        FcitxCmd::KimpanelPage { next } => {
                            let member = if next {
                                "LookupTablePageDown"
                            } else {
                                "LookupTablePageUp"
                            };
                            let _ = conn
                                .emit_signal(
                                    None::<&str>,
                                    "/org/kde/impanel",
                                    "org.kde.impanel",
                                    member,
                                    &(),
                                )
                                .await;
                        }
                        FcitxCmd::ToggleIm => {
                            let _ = conn
                                .call_method(
                                    Some("org.fcitx.Fcitx5"),
                                    "/controller",
                                    Some("org.fcitx.Fcitx.Controller1"),
                                    "Toggle",
                                    &(),
                                )
                                .await;
                        }
                        FcitxCmd::SetLang(lang) => {
                            if lang == Lang::Zh {
                                zh_im = detect_chinese_im(&conn).await;
                            }
                            let target = match lang {
                                Lang::En => "keyboard-us",
                                Lang::Ja => "mozc",
                                Lang::Zh => zh_im.as_str(),
                            };
                            let _ = conn
                                .call_method(
                                    Some("org.fcitx.Fcitx5"),
                                    "/controller",
                                    Some("org.fcitx.Fcitx.Controller1"),
                                    "SetCurrentIM",
                                    &(target,),
                                )
                                .await;
                        }
                    }
                }
            });
        })
        .ok();

    (cmd_tx, ev_rx)
}

async fn announce_kimpanel_created(conn: &Connection) {
    let _ = conn
        .emit_signal(
            None::<&str>,
            "/org/kde/impanel",
            "org.kde.impanel",
            "PanelCreated",
            &(),
        )
        .await;
    let _ = conn
        .emit_signal(
            None::<&str>,
            "/org/kde/impanel",
            "org.kde.impanel2",
            "PanelCreated2",
            &(),
        )
        .await;
}

/// Drive fcitx5 into `InputMethodMode::OnScreenKeyboard` without changing the OSK
/// UI state. fcitx5 only auto-pops the OSK on input focus while in that mode
/// (fcitx5 5.1.12 `src/ui/virtualkeyboard/virtualkeyboard.cpp`); a physical key
/// press drops it back to `PhysicalKeyboard`. The only way in is a
/// `ShowVirtualKeyboard` round trip, so we show then immediately hide, suppressing
/// both echoes via the `priming` flag. `HideVirtualKeyboard` keeps the mode because
/// fcitx5's `virtualKeyboardAutoShow` defaults to true.
async fn prime_on_screen_mode(
    conn: &Connection,
    priming: &Arc<AtomicBool>,
    osk_visible: &Arc<AtomicBool>,
    kbd: &KbdState,
) -> bool {
    if !kbd.should_prime() {
        eprintln!("tb520fu-osk: prime skipped (pogo keyboard attached, not in tablet mode)");
        return false;
    }
    if osk_visible.load(Ordering::Relaxed) {
        return true;
    }
    if priming
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
        .is_err()
    {
        return true;
    }
    let Ok(dbus) = zbus::fdo::DBusProxy::new(conn).await else {
        priming.store(false, Ordering::Release);
        return false;
    };
    let Ok(name) = zbus::names::BusName::try_from("org.fcitx.Fcitx5") else {
        priming.store(false, Ordering::Release);
        return false;
    };
    if !matches!(dbus.name_has_owner(name).await, Ok(true)) {
        priming.store(false, Ordering::Release);
        eprintln!("tb520fu-osk: prime skipped (fcitx5 not on the bus yet)");
        return false;
    }

    eprintln!("tb520fu-osk: priming fcitx5 on-screen keyboard mode");
    let call = |member: &'static str| {
        conn.call_method(
            Some("org.fcitx.Fcitx5"),
            "/virtualkeyboard",
            Some("org.fcitx.Fcitx.VirtualKeyboard1"),
            member,
            &(),
        )
    };
    let mut ok = matches!(
        tokio::time::timeout(Duration::from_secs(2), call("ShowVirtualKeyboard")).await,
        Ok(Ok(_))
    );
    if !ok && !osk_visible.load(Ordering::Relaxed) {
        // fcitx5 may still be initializing its virtualkeyboard addon; retry once.
        tokio::time::sleep(Duration::from_millis(350)).await;
        ok = matches!(
            tokio::time::timeout(Duration::from_secs(2), call("ShowVirtualKeyboard")).await,
            Ok(Ok(_))
        );
    }
    tokio::time::sleep(Duration::from_millis(40)).await;
    // Never hide if the user opened the OSK while background priming was in flight!
    if !osk_visible.load(Ordering::Relaxed) {
        let _ = tokio::time::timeout(Duration::from_secs(1), call("HideVirtualKeyboard")).await;
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    priming.store(false, Ordering::Release);
    if ok {
        eprintln!("tb520fu-osk: fcitx5 on-screen keyboard mode primed");
    } else {
        eprintln!("tb520fu-osk: prime failed (ShowVirtualKeyboard error)");
    }
    ok
}

/// Drain a `zbus::MessageStream` without a `futures-util` dependency (same pattern
/// as the shell's `sys_state.rs`).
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

async fn ensure_fcitx_osk_mode(conn: &Connection) -> bool {
    let show_ok = matches!(
        tokio::time::timeout(
            Duration::from_millis(400),
            conn.call_method(
                Some("org.fcitx.Fcitx5"),
                "/virtualkeyboard",
                Some("org.fcitx.Fcitx.VirtualKeyboard1"),
                "ShowVirtualKeyboard",
                &(),
            ),
        )
        .await,
        Ok(Ok(_))
    );
    let _ = tokio::time::timeout(
        Duration::from_millis(250),
        conn.call_method(
            Some("org.fcitx.Fcitx5"),
            "/virtualkeyboard",
            Some("org.fcitx.Fcitx5.VirtualKeyboardBackend1"),
            "ProcessVisibilityEvent",
            &(true,),
        ),
    )
    .await;
    show_ok
}

async fn query_fcitx_has_focus(conn: &Connection) -> Option<bool> {
    let reply = tokio::time::timeout(
        Duration::from_millis(250),
        conn.call_method(
            Some("org.fcitx.Fcitx5"),
            "/y700osk",
            Some("fyi.y700.OskCommit1"),
            "HasFocus",
            &(),
        ),
    )
    .await
    .ok()?
    .ok()?;
    reply.body().deserialize::<bool>().ok()
}

async fn process_key_with_retry(
    conn: &Connection,
    sym: u32,
    code: u32,
    state: u32,
    release: bool,
) -> bool {
    if sym == 0 && code == 0 {
        return false;
    }
    let res = tokio::time::timeout(
        Duration::from_millis(400),
        conn.call_method(
            Some("org.fcitx.Fcitx5"),
            "/virtualkeyboard",
            Some("org.fcitx.Fcitx5.VirtualKeyboardBackend1"),
            "ProcessKeyEvent",
            &(sym, code, state, release, now_ms32()),
        ),
    )
    .await;
    if matches!(res, Ok(Ok(_))) {
        return true;
    }
    let _ = ensure_fcitx_osk_mode(conn).await;
    matches!(
        tokio::time::timeout(
            Duration::from_millis(400),
            conn.call_method(
                Some("org.fcitx.Fcitx5"),
                "/virtualkeyboard",
                Some("org.fcitx.Fcitx5.VirtualKeyboardBackend1"),
                "ProcessKeyEvent",
                &(sym, code, state, release, now_ms32()),
            ),
        )
        .await,
        Ok(Ok(_))
    )
}

/// Automatically prefer whichever Chinese engine (`rime`, `pinyin`, `shuangpin`) is configured in fcitx5!
async fn detect_chinese_im(conn: &Connection) -> String {
    // Check CurrentInputMethod group entries via AvailableInputMethods or try rime/pinyin
    if let Ok(reply) = conn
        .call_method(
            Some("org.fcitx.Fcitx5"),
            "/controller",
            Some("org.fcitx.Fcitx.Controller1"),
            "AvailableInputMethods",
            &(),
        )
        .await
    {
        type AvailRow = (String, String, String, String, String, bool);
        if let Ok(rows) = reply.body().deserialize::<Vec<AvailRow>>() {
            for pref in ["rime", "pinyin", "shuangpin"] {
                if rows.iter().any(|r| r.0 == pref) {
                    return pref.to_string();
                }
            }
        }
    }
    "pinyin".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_kimpanel_im_property_badges() {
        assert_eq!(
            parse_kimpanel_im_badge("/Fcitx/im:Pinyin:fcitx-pinyin::menu,label=拼"),
            Some(("拼".into(), Some(Lang::Zh)))
        );
        assert_eq!(
            parse_kimpanel_im_badge(
                "/Fcitx/im:Keyboard - English (US):input-keyboard-symbolic::menu,label=en"
            ),
            Some(("EN".into(), Some(Lang::En)))
        );
        assert_eq!(
            parse_kimpanel_im_badge("/Fcitx/punctuation:Full width punctuation:fcitx-punc::"),
            None
        );
        assert_eq!(im_to_badge("pinyin"), "拼");
        assert_eq!(im_to_badge("keyboard-us"), "EN");
        assert_eq!(im_to_badge("mozc"), "あ");
    }

    #[test]
    fn lookup_x11_key_and_evdev_code_cover_letters_digits_and_navigation() {
        for ch in b'a'..=b'z' {
            let lb = [ch];
            let ub = [ch.to_ascii_uppercase()];
            let lower = std::str::from_utf8(&lb).unwrap();
            let upper = std::str::from_utf8(&ub).unwrap();
            let (lsym, lcode) = lookup_x11_key(lower).expect(lower);
            let (usym, ucode) = lookup_x11_key(upper).expect(upper);
            assert_eq!(lsym, ch as u32);
            assert_eq!(usym, ch.to_ascii_uppercase() as u32);
            assert_eq!(lcode, ucode, "case shares physical X11 keycode");
            assert_eq!(lookup_evdev_code(lower), Some(lcode - 8));
        }
        assert_eq!(lookup_x11_key("1"), Some((b'1' as u32, 10)));
        assert_eq!(lookup_x11_key("0"), Some((b'0' as u32, 19)));
        assert_eq!(lookup_evdev_code("BackSpace"), Some(14));
        assert_eq!(lookup_evdev_code("Return"), Some(28));
        assert_eq!(lookup_evdev_code("Escape"), Some(1));
        assert_eq!(lookup_evdev_code("Left"), Some(105));
        assert_eq!(lookup_evdev_code("Right"), Some(106));
        assert_eq!(lookup_x11_key("at"), Some((0x40, 0)));
        assert_eq!(lookup_evdev_code("at"), None);
        assert_eq!(lookup_x11_key(""), None);
        assert_eq!(lookup_x11_key("中"), None);
        assert_eq!(lookup_x11_key("NoSuchKey"), None);
    }

    #[test]
    fn navigation_keysym_low_byte_does_not_set_shift_mask() {
        for nav in ["Home", "Left", "Up", "Right", "Down", "Page_Up", "Page_Down", "End"] {
            let (sym, _) = lookup_x11_key(nav).unwrap();
            assert!(sym > 0xff00);
            assert_eq!(keysym_shift_mask(sym), 0, "{nav} ({sym:#x}) must not set ShiftMask");
        }
        assert_eq!(keysym_shift_mask(b'A' as u32), 1);
        assert_eq!(keysym_shift_mask(b'Z' as u32), 1);
        assert_eq!(keysym_shift_mask(b'a' as u32), 0);
    }

    #[test]
    fn im_to_lang_and_im_to_badge_cover_cjk_latin_and_regional_keyboards() {
        assert_eq!(im_to_lang("keyboard-us"), Lang::En);
        assert_eq!(im_to_lang("keyboard-fr-azerty"), Lang::En);
        assert_eq!(im_to_lang("mozc"), Lang::Ja);
        assert_eq!(im_to_lang("anthy"), Lang::Ja);
        assert_eq!(im_to_lang("pinyin"), Lang::Zh);
        assert_eq!(im_to_lang("rime"), Lang::Zh);

        assert_eq!(im_to_badge("keyboard-us"), "EN");
        assert_eq!(im_to_badge("keyboard-gb"), "EN");
        assert_eq!(im_to_badge("keyboard-"), "EN");
        assert_eq!(im_to_badge("keyboard-de-nodeadkeys"), "DE");
        assert_eq!(im_to_badge("shuangpin"), "拼");
        assert_eq!(im_to_badge("rime"), "中");
        assert_eq!(im_to_badge("wubi86"), "五");
        assert_eq!(im_to_badge("anthy"), "あ");
        assert_eq!(im_to_badge("unknown-im"), "中");
    }

    #[test]
    fn parse_kimpanel_im_badge_handles_cjk_boundaries_missing_fields_and_fallbacks() {
        // Multi-char non-ASCII label takes exactly 1 Unicode scalar without splitting UTF-8 bytes
        assert_eq!(
            parse_kimpanel_im_badge("/Fcitx/im:Mozc:fcitx-mozc::menu,label=あいう"),
            Some(("あ".into(), Some(Lang::Ja)))
        );
        assert_eq!(
            parse_kimpanel_im_badge("/Fcitx/im:Rime:fcitx-rime::menu,label=ㄓ"),
            Some(("ㄓ".into(), Some(Lang::Zh)))
        );
        // Punctuation-only ASCII label falls back cleanly to icon/title heuristics
        assert_eq!(
            parse_kimpanel_im_badge("/Fcitx/im:Keyboard - German:input-keyboard::menu,label=---"),
            Some(("EN".into(), Some(Lang::En)))
        );
        // Chinese title fallback when label and icon are empty
        assert_eq!(
            parse_kimpanel_im_badge("/Fcitx/im:智能拼音:::"),
            Some(("拼".into(), Some(Lang::Zh)))
        );
        // Bare key with no colons still defaults safely without panic
        assert_eq!(
            parse_kimpanel_im_badge("/Fcitx/im"),
            Some(("中".into(), Some(Lang::Zh)))
        );
        assert_eq!(parse_kimpanel_im_badge(""), None);
        assert_eq!(parse_kimpanel_im_badge("/Fcitx/chttrans:Trad:::"), None);
    }

    #[test]
    fn impanel_candidate_area_truncates_at_max_candidates_and_handles_priming() {
        let (tx, rx) = mpsc::channel();
        let priming = Arc::new(AtomicBool::new(true));
        let iface = ImPanelIface {
            ui: UiNotifier { tx, wakeup_fd: None },
            priming: priming.clone(),
            ic_focus_hint: Arc::new(AtomicU8::new(IC_FOCUS_UNKNOWN)),
        };

        // Priming suppresses show/hide echoes
        iface.show_virtual_keyboard();
        iface.hide_virtual_keyboard();
        assert!(rx.try_recv().is_err());

        priming.store(false, Ordering::Relaxed);
        iface.show_virtual_keyboard();
        assert!(matches!(
            rx.try_recv(),
            Ok(FcitxEvent::ShowRequested { forced: false })
        ));

        // Empty candidate list + preedit CJK string
        iface.update_preedit_area("ni'hao 你好".into());
        assert!(matches!(
            rx.try_recv(),
            Ok(FcitxEvent::PreeditChanged(ref s)) if s == "ni'hao 你好"
        ));
        iface.update_candidate_area(Vec::new(), false, false, 0, -1);
        assert!(matches!(
            rx.try_recv(),
            Ok(FcitxEvent::CandidatesChanged { ref list, has_prev: false, has_next: false, cursor: -1 })
                if list.is_empty()
        ));

        // 300 CJK candidates truncate to MAX_CANDIDATES (240)
        let huge: Vec<String> = (0..300).map(|i| format!("候选词{i}")).collect();
        iface.update_candidate_area(huge, true, true, 2, 5);
        match rx.try_recv().expect("CandidatesChanged") {
            FcitxEvent::CandidatesChanged {
                list,
                has_prev,
                has_next,
                cursor,
            } => {
                assert_eq!(list.len(), MAX_CANDIDATES);
                assert_eq!(list[0], "候选词0");
                assert_eq!(list[MAX_CANDIDATES - 1], "候选词239");
                assert!(has_prev && has_next && cursor == 5);
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn kimpanel2_lookup_table_truncates_candidates_and_suspect_short_labels() {
        let (tx, rx) = mpsc::channel();
        let iface = Kimpanel2Iface {
            ui: UiNotifier { tx, wakeup_fd: None },
        };

        let labels: Vec<String> = (0..310).map(|i| format!("{}.", i + 1)).collect();
        let texts: Vec<String> = (0..300).map(|i| format!("词条{i}")).collect();
        iface.set_lookup_table(labels, texts, Vec::new(), false, true, 0, 1);
        match rx.try_recv().expect("LookupTable") {
            FcitxEvent::Kimpanel(KimpanelEvent::LookupTable {
                labels,
                candidates,
                has_prev,
                has_next,
                cursor,
                layout,
            }) => {
                assert_eq!(candidates.len(), MAX_CANDIDATES);
                assert_eq!(labels.len(), MAX_CANDIDATES);
                assert!(!has_prev && has_next && cursor == 0 && layout == 1);
            }
            other => panic!("unexpected event: {other:?}"),
        }

        // Short `labels` vector is padded with default numeric indices up to `candidates.len()`.
        iface.set_lookup_table(
            vec!["1.".into()],
            vec!["甲".into(), "乙".into(), "丙".into()],
            Vec::new(),
            false,
            false,
            0,
            0,
        );
        match rx.try_recv().expect("LookupTable short labels") {
            FcitxEvent::Kimpanel(KimpanelEvent::LookupTable { labels, candidates, .. }) => {
                assert_eq!(labels, vec!["1.", "2.", "3."]);
                assert_eq!(candidates.len(), 3);
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn v2_regression_shifted_ascii_symbols_and_at_sign_carry_shift_mask_and_safe_evdev_none() {
        // Bug #2: `type_text("@")` ("at" / "@") and all US-QWERTY shifted symbols must carry ShiftMask (1)
        // while keeping `keycode = 0` (`lookup_evdev_code == None`) so unfocused fallback never types `'2'`.
        assert_eq!(lookup_x11_key("at"), Some((0x40, 0)));
        assert_eq!(lookup_x11_key("@"), Some((0x40, 0)));
        assert_eq!(lookup_evdev_code("at"), None);
        for ch in [
            '~', '!', '@', '#', '$', '%', '^', '&', '*', '(', ')', '_', '+', '{', '}', '|', ':',
            '"', '<', '>', '?',
        ] {
            let s = ch.to_string();
            let (sym, code) = lookup_x11_key(&s).unwrap_or_else(|| panic!("missing key {ch}"));
            assert_eq!(sym, ch as u32);
            assert_eq!(code, 0, "shifted symbol {ch} must keep keycode=0 for safe evdev fallback");
            assert_eq!(lookup_evdev_code(&s), None);
            assert_eq!(keysym_shift_mask(sym), 1, "{ch} must set ShiftMask = 1");
        }
        for unshifted in ['`', '-', '=', '[', ']', '\\', ';', '\'', ',', '.', '/'] {
            let s = unshifted.to_string();
            let (sym, code) = lookup_x11_key(&s).unwrap();
            assert!(code > 8);
            assert!(lookup_evdev_code(&s).is_some());
            assert_eq!(keysym_shift_mask(sym), 0, "{unshifted} must have ShiftMask = 0");
        }
    }
}
