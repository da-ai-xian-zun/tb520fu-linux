// SPDX-License-Identifier: MIT
use super::*;
use std::hash::{Hash, Hasher};

fn hash_bytes(b: &[u8]) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    b.len().hash(&mut h);
    b.hash(&mut h);
    h.finish()
}

fn png_dimensions(png: &[u8]) -> (u32, u32) {
    // PNG IHDR chunk starts at byte 16: width (4B BE), height (4B BE)
    if png.len() >= 24 && png.starts_with(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR") {
        let w = u32::from_be_bytes([png[16], png[17], png[18], png[19]]);
        let h = u32::from_be_bytes([png[20], png[21], png[22], png[23]]);
        return (w, h);
    }
    (0, 0)
}

impl ClipboardHistoryState {
    pub fn push_png(&mut self, png: Vec<u8>) {
        self.push_png_with_origin(png, false)
    }

    pub fn push_png_with_origin(&mut self, png: Vec<u8>, from_clipd: bool) {
        let (width, height) = png_dimensions(&png);
        if png.len() > 8 * 1024 * 1024 || width == 0 || height == 0 || width > 4096 || height > 4096
        {
            return;
        }
        let hash = hash_bytes(&png);
        let mut was_pinned = false;
        self.entries.retain(|e| {
            if matches!(&e.kind, ClipKind::Image { hash: h, png: existing, .. } if *h == hash && existing.as_ref() == &png) {
                was_pinned |= e.pinned;
                false
            } else {
                true
            }
        });
        let thumb = if self.io.is_none() {
            BitmapIcon::from_png_bytes_max(&png, 256)
        } else {
            None
        };
        let id = self.next_id;
        self.next_id += 1;
        self.entries.push(ClipEntry {
            id,
            kind: ClipKind::Image {
                png: std::sync::Arc::new(png),
                thumb,
                width,
                height,
                hash,
            },
            pinned: was_pinned,
            from_clipd,
            ts_epoch: now_epoch(),
        });
        self.sort_entries();
        let old_text_count = self
            .entries
            .iter()
            .filter(|e| matches!(e.kind, ClipKind::Text(_)))
            .count();
        self.trim_limits();
        if self
            .entries
            .iter()
            .filter(|e| matches!(e.kind, ClipKind::Text(_)))
            .count()
            < old_text_count
        {
            self.save_persisted();
        }
        if let Some(io) = &mut self.io {
            io.thumbnails
                .retain(|id| self.entries.iter().any(|e| e.id == *id));
            io.thumbnails.push_back(id);
            self.decode_next();
        }
    }

    pub(super) fn decode_next(&mut self) {
        let Some(io) = &mut self.io else { return };
        if io.decoding {
            return;
        }
        while let Some(id) = io.thumbnails.pop_front() {
            if let Some(ClipEntry {
                kind: ClipKind::Image { png, .. },
                ..
            }) = self.entries.iter().find(|e| e.id == id)
            {
                let png = png.clone();
                io.decoding = true;
                io.worker.submit(move || {
                    HistoryEvent::Thumbnail(id, BitmapIcon::from_png_bytes_max(&png, 256))
                });
                break;
            }
        }
    }
}
