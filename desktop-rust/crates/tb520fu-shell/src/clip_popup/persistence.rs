// SPDX-License-Identifier: MIT
use super::*;
use crate::tool_storage::{read_private, safe_user_home, write_private};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::path::Path;

const FILE_LIMIT: usize = 4 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
pub(super) struct SavedTextEntry {
    pub text: String,
    pub pinned: bool,
    pub ts_epoch: i64,
    #[serde(default)]
    pub from_clipd: bool,
}

pub(super) enum HistoryEvent {
    Loaded(Vec<SavedTextEntry>),
    Written(bool),
    Thumbnail(u64, Option<BitmapIcon>),
}

pub(super) struct HistoryIo {
    pub worker: Worker<HistoryEvent>,
    pub thumbnails: VecDeque<u64>,
    pub decoding: bool,
    loaded: bool,
    dirty: bool,
    writing: bool,
}

fn history_path() -> Option<std::path::PathBuf> {
    safe_user_home().map(|p| p.join(".config/tb520fu/clipboard_history.json"))
}

pub(super) fn load(path: &Path) -> Vec<SavedTextEntry> {
    read_private(path, FILE_LIMIT)
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

pub(super) fn save(path: &Path, mut rows: Vec<SavedTextEntry>) -> bool {
    // Escaped text may exceed the read budget. Keep the highest-priority prefix.
    while let Ok(bytes) = serde_json::to_vec(&rows) {
        if bytes.len() <= FILE_LIMIT {
            return write_private(path, &bytes).is_ok();
        }
        rows.pop();
    }
    false
}

impl HistoryIo {
    pub fn start(wakeup: Option<i32>) -> Self {
        let worker = Worker::spawn("clipboard-history", wakeup);
        worker
            .submit(|| HistoryEvent::Loaded(history_path().map(|p| load(&p)).unwrap_or_default()));
        Self {
            worker,
            thumbnails: VecDeque::new(),
            decoding: false,
            loaded: false,
            dirty: false,
            writing: false,
        }
    }
}

impl ClipboardHistoryState {
    pub(super) fn merge_saved(&mut self, saved: Vec<SavedTextEntry>) {
        for (idx, item) in saved.into_iter().take(MAX_HISTORY_ITEMS).enumerate() {
            if item.text.len() > TEXT_LIMIT || item.text.trim().is_empty() {
                continue;
            }
            if let Some(current) = self
                .entries
                .iter_mut()
                .find(|e| matches!(&e.kind,ClipKind::Text(t) if t==&item.text))
            {
                current.pinned |= item.pinned;
                continue;
            }
            self.entries.push(ClipEntry {
                id: (MAX_HISTORY_ITEMS - idx) as u64,
                kind: ClipKind::Text(item.text),
                pinned: item.pinned,
                ts_epoch: item.ts_epoch,
                from_clipd: item.from_clipd,
            });
        }
        self.sort_entries();
        self.trim_limits();
    }

    pub(super) fn snapshot(&self) -> Vec<SavedTextEntry> {
        self.entries
            .iter()
            .filter_map(|e| match &e.kind {
                ClipKind::Text(t) => Some(SavedTextEntry {
                    text: t.clone(),
                    pinned: e.pinned,
                    ts_epoch: e.ts_epoch,
                    from_clipd: e.from_clipd,
                }),
                ClipKind::Image { .. } => None,
            })
            .collect()
    }

    pub(super) fn save_persisted(&mut self) {
        let Some(io) = &mut self.io else { return };
        io.dirty = true;
        self.flush();
    }

    fn flush(&mut self) {
        let Some(io) = &mut self.io else { return };
        if !io.loaded || io.writing || !io.dirty {
            return;
        }
        io.dirty = false;
        io.writing = true;
        let rows = self.snapshot();
        self.io
            .as_ref()
            .unwrap()
            .worker
            .submit(move || HistoryEvent::Written(history_path().is_none_or(|p| save(&p, rows))));
    }

    pub fn poll(&mut self) -> bool {
        let mut changed = false;
        while let Some(event) = self
            .io
            .as_ref()
            .and_then(|io| io.worker.events.try_recv().ok())
        {
            let io = self.io.as_mut().unwrap();
            match event {
                HistoryEvent::Loaded(rows) => {
                    io.loaded = true;
                    self.merge_saved(rows);
                    changed = true;
                }
                HistoryEvent::Written(ok) => {
                    io.writing = false;
                    if !ok {
                        eprintln!("clipboard history write failed");
                    }
                }
                HistoryEvent::Thumbnail(id, bmp) => {
                    io.decoding = false;
                    if let Some(ClipEntry {
                        kind: ClipKind::Image { thumb, .. },
                        ..
                    }) = self.entries.iter_mut().find(|e| e.id == id)
                    {
                        *thumb = bmp;
                        changed = true;
                    }
                    self.decode_next();
                }
            }
            self.flush();
        }
        self.open && changed
    }
}
