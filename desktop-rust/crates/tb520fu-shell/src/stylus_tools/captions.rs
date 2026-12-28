// SPDX-License-Identifier: MIT
use super::*;
impl CompanionTools {
    pub fn set_wakeup_fd(&mut self, wakeup_fd: Option<i32>) {
        self.asr.set_wakeup_fd(wakeup_fd);
    }

    pub fn set_asr_socket_path(&mut self, path: Option<PathBuf>) {
        self.asr.set_socket_path(path);
    }

    /// Synchronize `prefs.live_captions` state transitions and drain non-blocking ASR events.
    /// When `live_captions == false`, maintains zero connections, zero threads, and zero redraws.
    pub fn poll_asr(&mut self, prefs: &ShellPrefs) -> bool {
        let mut changed = false;
        if !prefs.live_captions {
            if self.captions_enabled_prev || self.asr.is_active() {
                self.asr.stop();
                self.captions_enabled_prev = false;
                self.captions_paused = false;
                self.caption_history.clear();
                self.caption_partial.clear();
                self.caption_status = None;
                return true;
            }
            return false;
        }

        if !self.captions_enabled_prev {
            self.captions_enabled_prev = true;
            self.captions_paused = false;
            self.caption_history.clear();
            self.caption_partial.clear();
            self.caption_status = None;
            self.asr.start("system");
            changed = true;
        }

        for msg in self.asr.drain_messages() {
            match msg {
                AsrClientMsg::Partial { text, .. } => {
                    if !self.captions_paused && self.caption_partial != text {
                        self.caption_partial = text;
                        self.caption_status = None;
                        changed = true;
                    }
                }
                AsrClientMsg::Final { text, .. } => {
                    if !self.captions_paused {
                        self.caption_partial.clear();
                        let trimmed = text.trim();
                        if !trimmed.is_empty() {
                            if self.caption_history.len() >= 2 {
                                self.caption_history.pop_front();
                            }
                            self.caption_history.push_back(trimmed.to_string());
                        }
                        self.caption_status = None;
                        changed = true;
                    }
                }
                AsrClientMsg::State { .. } => {}
                AsrClientMsg::ConnectFailed(_) => {
                    self.caption_partial.clear();
                    self.caption_status = Some("字幕不可用".into());
                    changed = true;
                }
                AsrClientMsg::Error(_) => {
                    self.caption_partial.clear();
                    self.caption_status = Some("识别失败".into());
                    changed = true;
                }
                AsrClientMsg::Disconnected => {
                    if !self.captions_paused && self.caption_status.is_none() {
                        self.caption_status = Some("已断开".into());
                        changed = true;
                    }
                }
            }
        }
        changed
    }

    pub(super) fn render_captions(&self, ui: &mut UiScope<ToolHit>) -> RectF {
        let (sw, sh) = (self.last_screen_w, self.last_screen_h);
        let pal = ui.pal;
        let cw = 740.0_f32.min(sw - 64.0);
        let mut lines: Vec<(&str, bool)> = self
            .caption_history
            .iter()
            .map(|s| (s.as_str(), false))
            .collect();
        if !self.caption_partial.is_empty() {
            lines.push((self.caption_partial.as_str(), true));
        }
        let ch = match lines.len() {
            0 | 1 => 50.0_f32,
            2 => 68.0_f32,
            _ => 86.0_f32,
        };
        let cr = RectF::new((sw - cw) * 0.5, sh - ch - 18.0, cw, ch);
        let rad = (ch * 0.5).min(24.0);
        ui.canvas.draw_glass_shadow(cr, rad, 12.0, 4.0, 0.30);
        ui.canvas.fill_glass_panel(cr, rad, pal, 0.96);
        ui.icons.draw(
            ui.canvas,
            "captions",
            RectF::new(cr.x + 16.0, cr.y + (ch - 20.0) * 0.5, 20.0, 20.0),
            if self.captions_paused {
                pal.ink3
            } else {
                pal.active_drawer_ink
            },
            2.0,
        );

        let pause_r = RectF::new(cr.x + cw - 78.0, cr.y + (ch - 32.0) * 0.5, 32.0, 32.0);
        icon_button(
            ui,
            pause_r,
            if self.captions_paused {
                "play"
            } else {
                "pause"
            },
            false,
            ToolHit::CaptionsTogglePause,
        );
        let close_r = RectF::new(pause_r.x + 38.0, pause_r.y, 32.0, 32.0);
        icon_button(ui, close_r, "close", false, ToolHit::CaptionsClose);

        let txt_w = (cw - 130.0).max(0.0);
        if lines.is_empty() {
            let placeholder = if self.captions_paused {
                "已暂停"
            } else if let Some(ref st_msg) = self.caption_status {
                st_msg.as_str()
            } else {
                "聆听中"
            };
            ui.text.draw_in_rect(
                ui.canvas,
                placeholder,
                RectF::new(cr.x + 44.0, cr.y, txt_w, ch),
                14.2,
                FontWeight::Medium,
                pal.ink2,
                Align::Left,
            );
        } else {
            let line_h = 22.0_f32;
            let total_h = (lines.len() as f32) * line_h;
            let start_y = cr.y + (ch - total_h) * 0.5;
            let sc = ui.canvas.scale;
            for (i, (ln, is_partial)) in lines.iter().enumerate() {
                let is_latest = i + 1 == lines.len();
                let wt = if is_latest {
                    FontWeight::Medium
                } else {
                    FontWeight::Normal
                };
                // Auto-scroll long streaming lines to the right tail so newly spoken words
                // never clip off the right edge of the capsule (inspired by abb128/LiveCaptions).
                let fitted = tail_fit_caption_line(ui.text, ln, 14.2, wt, sc, txt_w);
                let fg = if *is_partial {
                    pal.acc_ink.with_alpha(0.84)
                } else if is_latest {
                    pal.ink
                } else {
                    pal.ink2
                };
                ui.text.draw_in_rect(
                    ui.canvas,
                    &fitted,
                    RectF::new(cr.x + 44.0, start_y + (i as f32) * line_h, txt_w, line_h),
                    14.2,
                    wt,
                    fg,
                    Align::Left,
                );
            }
        }

        RectF::new(pause_r.x - 4.0, cr.y, cw - (pause_r.x - cr.x) + 4.0, ch)
    }
}
/// Keep the trailing (newest) portion of a streaming caption line visible within `max_w`
/// (with a leading `"…"` indicator when scrolled), so long continuous monologues never clip
/// new words off the right edge of the Live Captions capsule.
pub(super) fn tail_fit_caption_line(
    text: &mut TextEngine,
    s: &str,
    px: f32,
    weight: FontWeight,
    scale: f32,
    max_w: f32,
) -> String {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let (w, _) = text.measure(trimmed, px, weight, scale);
    if w <= max_w {
        return trimmed.to_string();
    }
    let chars: Vec<char> = trimmed.chars().collect();
    let mut lo = 1usize;
    let mut hi = chars.len();
    while lo < hi {
        let mid = (lo + hi) / 2;
        let cand = format!("…{}", chars[mid..].iter().collect::<String>());
        let (cw, _) = text.measure(&cand, px, weight, scale);
        if cw <= max_w {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    if lo >= chars.len() {
        chars
            .last()
            .map(|c| format!("…{c}"))
            .unwrap_or_else(|| "…".into())
    } else {
        format!("…{}", chars[lo..].iter().collect::<String>())
    }
}
