// SPDX-License-Identifier: MIT
use super::*;
impl ClipboardHistoryState {
    pub(super) fn sort_entries(&mut self) {
        self.entries
            .sort_by_key(|e| std::cmp::Reverse((e.pinned, e.ts_epoch, e.id)));
    }

    pub(super) fn trim_limits(&mut self) {
        // Pinned entries are always at the front of the sorted history.
        let mut images = 0;
        self.entries.retain(|e| {
            if matches!(e.kind, ClipKind::Image { .. }) {
                images += 1;
                return images <= MAX_IMAGE_ITEMS;
            }
            true
        });
        self.entries.truncate(MAX_HISTORY_ITEMS);
    }
    pub fn push_text(&mut self, text: String) {
        self.push_text_with_origin(text, false)
    }

    pub fn push_text_with_origin(&mut self, text: String, from_clipd: bool) {
        if text.len() > TEXT_LIMIT {
            return;
        }
        let trimmed = text.trim().to_string();
        if trimmed.is_empty() {
            return;
        }
        let mut was_pinned = false;
        self.entries.retain(|e| {
            if matches!(&e.kind, ClipKind::Text(t) if t == &trimmed) {
                was_pinned |= e.pinned;
                false
            } else {
                true
            }
        });
        let id = self.next_id;
        self.next_id += 1;
        self.entries.push(ClipEntry {
            id,
            kind: ClipKind::Text(trimmed),
            pinned: was_pinned,
            from_clipd,
            ts_epoch: now_epoch(),
        });
        self.sort_entries();
        self.trim_limits();
        self.save_persisted();
    }

    pub fn entries(&self) -> &[ClipEntry] {
        &self.entries
    }

    pub(super) fn activate(&mut self, hit: ClipHit) -> ClipPopupAction {
        match hit {
            ClipHit::Close => {
                self.close();
                ClipPopupAction::Dismiss
            }
            ClipHit::ClearUnpinned => {
                self.entries.retain(|e| e.pinned);
                self.scroll.on_wheel(-self.scroll.offset());
                self.save_persisted();
                ClipPopupAction::Changed
            }
            ClipHit::TogglePin(id) => {
                if let Some(e) = self.entries.iter_mut().find(|e| e.id == id) {
                    e.pinned = !e.pinned;
                }
                self.sort_entries();
                self.save_persisted();
                ClipPopupAction::Changed
            }
            ClipHit::Delete(id) => {
                self.entries.retain(|e| e.id != id);
                self.save_persisted();
                ClipPopupAction::Changed
            }
            ClipHit::Select(id) => {
                let res = self
                    .entries
                    .iter()
                    .find(|e| e.id == id)
                    .map(|e| match &e.kind {
                        ClipKind::Text(t) => ClipPopupAction::SelectText(t.clone()),
                        ClipKind::Image { png, .. } => {
                            ClipPopupAction::SelectPng(png.as_ref().clone())
                        }
                    });
                self.close();
                res.unwrap_or(ClipPopupAction::Dismiss)
            }
        }
    }
}
