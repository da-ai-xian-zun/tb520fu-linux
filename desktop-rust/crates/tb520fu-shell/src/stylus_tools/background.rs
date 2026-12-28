// SPDX-License-Identifier: MIT
use super::*;
use crate::tool_storage::{read_private, safe_user_home, write_private, Worker, TEXT_LIMIT};
use std::fs;
use std::process::Command;

enum ToolEvent {
    Loaded(String),
    Written(bool),
    Captured(u64, Option<BitmapIcon>),
    Exported(u64, Result<Option<Vec<u8>>, ()>),
}

pub(super) struct ToolIo {
    worker: Worker<ToolEvent>,
    note_changed: bool,
    writing: bool,
    dirty: bool,
    pub(super) generation: u64,
}

impl ToolIo {
    pub(super) fn start(wakeup: Option<i32>) -> Self {
        let worker = Worker::spawn("stylus-tools", wakeup);
        worker.submit(|| {
            ToolEvent::Loaded(
                note_path()
                    .and_then(|p| load_note_bounded(&p))
                    .unwrap_or_default(),
            )
        });
        Self {
            worker,
            note_changed: false,
            writing: false,
            dirty: false,
            generation: 0,
        }
    }
}

impl CompanionTools {
    pub fn save_note(&mut self) {
        let Some(io) = &mut self.io else { return };
        io.note_changed = true;
        if io.writing {
            io.dirty = true;
            return;
        }
        io.dirty = false;
        io.writing = true;
        let text = self.note_text.clone();
        io.worker.submit(move || {
            ToolEvent::Written(note_path().is_none_or(|p| save_note_atomic(&p, &text)))
        });
    }

    pub fn start_screenshot_annotation(&mut self) {
        if self.capture_pending || self.exporting {
            return;
        }
        self.close_annotation();
        self.island_open = false;
        self.win_menu = None;
        self.clip_popup.close();
        if let Some(io) = &self.io {
            let generation = io.generation;
            self.capture_pending = true;
            io.worker
                .submit(move || ToolEvent::Captured(generation, capture()));
        } else {
            self.annot_open = true;
        }
    }

    pub fn annotation_active(&self) -> bool {
        self.annot_open || self.capture_pending
    }

    pub(super) fn submit_export(&mut self, canvas: &Canvas) {
        let op = std::mem::replace(&mut self.pending_annot_export, PendingAnnotExport::None);
        let Some(io) = &self.io else { return };
        let generation = io.generation;
        let mut artwork = Canvas::new(canvas.phys_w, canvas.phys_h, canvas.scale);
        artwork.clear_color = canvas.clear_color;
        artwork.surf_origin = canvas.surf_origin;
        artwork.screen_phys_size = canvas.screen_phys_size;
        artwork.instances.clone_from(&canvas.instances);
        self.exporting = true;
        io.worker.submit(move || {
            let result = artwork
                .encode_png_bytes()
                .map_err(|_| ())
                .and_then(|bytes| {
                    if op == PendingAnnotExport::SaveFile {
                        save_annotation(&bytes).map(|()| None)
                    } else {
                        Ok(Some(bytes))
                    }
                });
            ToolEvent::Exported(generation, result)
        });
    }

    pub fn poll_background(&mut self) -> bool {
        let mut changed = self.clip_popup.poll();
        while let Some(event) = self
            .io
            .as_ref()
            .and_then(|io| io.worker.events.try_recv().ok())
        {
            let io = self.io.as_mut().unwrap();
            match event {
                ToolEvent::Loaded(text) => {
                    if !io.note_changed {
                        self.note_text = text;
                        changed |= self.note_open;
                    }
                }
                ToolEvent::Written(ok) => {
                    if !ok {
                        eprintln!("quick note write failed");
                    }
                    io.writing = false;
                    if io.dirty {
                        self.save_note();
                    }
                }
                ToolEvent::Captured(id, bg) if io.generation == id => {
                    self.on_touch_cancel();
                    self.clip_popup.close();
                    self.capture_pending = false;
                    self.annot_bg = bg;
                    self.annot_open = true;
                    self.hits.clear();
                    changed = true;
                }
                ToolEvent::Exported(id, result) if io.generation == id => {
                    self.exporting = false;
                    if result.is_ok() {
                        self.close_annotation();
                    }
                    self.export_result = Some(result);
                    changed = true;
                }
                _ => {} // The user left the annotation session.
            }
        }
        changed
    }
}

fn note_path() -> Option<PathBuf> {
    safe_user_home().map(|p| p.join(".config/tb520fu/quick_note.txt"))
}

pub(super) fn load_note_bounded(path: &std::path::Path) -> Option<String> {
    read_private(path, TEXT_LIMIT)
}

pub(super) fn save_note_atomic(path: &std::path::Path, content: &str) -> bool {
    content.len() <= TEXT_LIMIT && write_private(path, content.as_bytes()).is_ok()
}

fn safe_runtime_dir() -> Option<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    let uid = unsafe { libc::getuid() };
    let cand = std::env::var("XDG_RUNTIME_DIR")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(format!("/run/user/{uid}")));
    if !cand.is_absolute() {
        return None;
    }
    let meta = fs::symlink_metadata(&cand).ok()?;
    if !meta.is_dir() || meta.uid() != uid || (meta.mode() & 0o077) != 0 {
        return None;
    }
    Some(cand)
}

fn capture() -> Option<BitmapIcon> {
    use std::io::{Read, Seek};
    use std::os::unix::fs::OpenOptionsExt;
    let tmp = safe_runtime_dir()?.join(format!("tb520fu_annot_capture_{}.png", std::process::id()));
    // Unlink before capture so a cancelled or failed request leaves no screenshot.
    let mut file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o600)
        .open(&tmp)
        .ok()?;
    fs::remove_file(&tmp).ok()?;
    if !Command::new("grim")
        .arg("-")
        .stdout(file.try_clone().ok()?)
        .status()
        .ok()?
        .success()
    {
        return None;
    }
    file.rewind().ok()?;
    let mut bytes = Vec::new();
    file.take(64 * 1024 * 1024).read_to_end(&mut bytes).ok()?;
    BitmapIcon::from_png_bytes_max(&bytes, 2944)
}

fn save_annotation(bytes: &[u8]) -> Result<(), ()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let home = safe_user_home().ok_or(())?;
    let dir = home.join("Pictures");
    let _ = fs::create_dir_all(&dir);
    let mut now: libc::time_t = 0;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::time(&mut now);
        libc::localtime_r(&now, &mut tm);
    }
    let stem = format!(
        "Annot_{:04}{:02}{:02}_{:02}{:02}{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    );
    for suffix in 0..100u32 {
        let name = if suffix == 0 {
            format!("{stem}.png")
        } else {
            format!("{stem}_{suffix}.png")
        };
        if let Ok(mut f) = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(dir.join(&name))
        {
            if f.write_all(bytes).and_then(|_| f.sync_all()).is_ok() {
                return Ok(());
            }
            let _ = fs::remove_file(dir.join(name));
            return Err(());
        }
    }
    Err(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_exports_only_artwork_and_ignores_closed_sessions() {
        let mut tools = CompanionTools::in_memory();
        tools.io = Some(ToolIo {
            worker: Worker::spawn("test-annotation", None),
            note_changed: false,
            dirty: false,
            writing: false,
            generation: 0,
        });
        tools.annot_open = true;
        let mut canvas = Canvas::new(420, 320, 1.0);
        let icons = IconSet::new();
        let mut text = TextEngine::new();
        let pal = Palette::for_skin(tb520fu_ui::color::Skin::GlassLight);
        let mut background = tiny_skia::Pixmap::new(420, 320).unwrap();
        background.fill(tiny_skia::Color::WHITE);
        tools.annot_bg = Some(BitmapIcon::from_pixmap(background));
        tools.annot_items.push(AnnotItem::Rect {
            rect: RectF::new(40.0, 40.0, 110.0, 70.0),
            width: 5.0,
            color: Rgba::BLACK,
        });
        tools.pending_annot_export = PendingAnnotExport::CopyClipboard;
        tools.render(
            &mut canvas,
            &icons,
            &mut text,
            &pal,
            &SysSnapshot::default(),
            &NiriSnapshot::default(),
            &ShellPrefs::default(),
        );
        assert!(tools.exporting);
        let toolbar = tools.annot_bar_rect;
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        while tools.export_result.is_none() && Instant::now() < deadline {
            tools.poll_background();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let png = tools.export_result.take().unwrap().unwrap().unwrap();
        let image = tiny_skia::Pixmap::decode_png(&png).unwrap();
        assert!(image.pixel(80, 40).unwrap().red() < 32);
        assert_eq!(
            image
                .pixel(toolbar.center().0 as u32, toolbar.center().1 as u32)
                .unwrap()
                .red(),
            255
        );
        assert!(!tools.annotation_active());
        let io = tools.io.as_ref().unwrap();
        let stale = io.generation;
        io.worker.submit(move || ToolEvent::Captured(stale, None));
        io.worker
            .submit(move || ToolEvent::Exported(stale, Ok(Some(vec![1]))));
        let (tx, rx) = std::sync::mpsc::channel();
        io.worker.submit(move || {
            tx.send(()).unwrap();
            ToolEvent::Written(true)
        });
        tools.close_annotation();
        rx.recv_timeout(std::time::Duration::from_secs(1)).unwrap();
        tools.poll_background();
        assert!(!tools.annotation_active() && tools.export_result.is_none());
    }
}
