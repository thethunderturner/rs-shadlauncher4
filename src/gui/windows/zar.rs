use crate::library::{
    cache::Db,
    title::Title,
    zar::{self, Action, Cancellation},
};
use eframe::egui;
use std::{
    path::PathBuf,
    sync::Arc,
    sync::mpsc::{self, Receiver, TryRecvError},
    time::{Duration, Instant},
};

enum Event {
    Progress(String, f32),
    Converted(Box<Title>),
    Finished,
    Error(String),
}

struct Conversion {
    title: Box<Title>,
    action: Action,
    sources: Vec<PathBuf>,
}

impl Conversion {
    fn new(title: &Title, action: Action) -> Self {
        Self {
            title: Box::new(title.clone()),
            action,
            sources: action.sources(title),
        }
    }

    fn run(
        mut self,
        cancel: &Cancellation,
        sender: &mpsc::Sender<Event>,
        save_paths: impl FnOnce(&Title) -> std::io::Result<()>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut last = None;
        let result = zar::convert(&self.sources, self.action, cancel, |path, stage, fraction| {
            if last.is_none_or(|t: Instant| t.elapsed() >= Duration::from_millis(100)) {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                let _ = sender.send(Event::Progress(format!("{stage} {name}"), fraction));
                last = Some(Instant::now());
            }
        });
        if cancel.cancelled() {
            return Ok(());
        }
        let files = result?;
        zar::apply_paths(&mut self.title, &files);
        save_paths(&self.title).map_err(|error| {
            format!("Conversion finished, but the cache update failed. Kept the originals. {error}")
        })?;
        // Keep the table in sync with the cache even if cleanup fails.
        let _ = sender.send(Event::Converted(self.title));
        zar::delete_originals(&files)
            .map_err(|error| format!("Conversion finished, but cleanup failed. {error}").into())
    }
}

#[derive(Default)]
pub struct ZarWindow {
    confirmation: Option<Conversion>,
    worker: Option<Receiver<Event>>,
    serial: String,
    cancel: Option<Arc<Cancellation>>,
    started: Option<Instant>,
    message: String,
    fraction: Option<f32>,
    error: Option<String>,
}

impl ZarWindow {
    pub fn converting(&self, serial: &str) -> bool {
        self.worker.is_some() && self.serial == serial
    }

    pub fn visible(&self) -> bool {
        self.confirmation.is_some() || self.worker.is_some() || self.error.is_some()
    }

    pub fn menu(&mut self, ui: &mut egui::Ui, title: &Title, enabled: bool) {
        let Some(action) = Action::for_title(title) else {
            return;
        };
        ui.menu_button("ZAR Compression", |ui| {
            if ui
                .add_enabled(enabled && !self.visible(), egui::Button::new(action.label()))
                .on_disabled_hover_text("Finish the current operation first.")
                .clicked()
            {
                ui.close();
                self.confirmation = Some(Conversion::new(title, action));
            }
        });
    }

    fn confirm(&mut self, ctx: &egui::Context, active_serial: Option<&str>) {
        let Some(job) = &self.confirmation else {
            return;
        };
        let running = active_serial == Some(job.title.serial.as_str());
        let dialog = egui::Modal::new(egui::Id::unique("confirm_zar_conversion")).show(ctx, |ui| {
            ui.set_width(440.0);
            ui.heading(format!("{}?", job.action.label()));
            ui.strong(&job.title.name);
            let warning = match job.action {
                Action::Compress => {
                    "After compression and verification, the launcher will permanently \
                                     delete these original folders and their contents."
                }
                Action::Uncompress => {
                    "After successful extraction, the launcher will permanently \
                                       delete these original ZAR archives."
                }
            };
            ui.label(warning);
            for source in &job.sources {
                ui.monospace(source.display().to_string());
            }
            if running {
                ui.label("Stop this game before converting it.");
            }
            ui.add_space(8.0);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let confirm = ui
                    .add_enabled(!running, egui::Button::new(job.action.label()))
                    .clicked();
                let cancel = ui.button("Cancel").clicked();
                (confirm, cancel)
            })
            .inner
        });
        let (confirm, cancel) = dialog.inner;
        if cancel || dialog.should_close() {
            self.confirmation = None;
        } else if confirm && let Some(job) = self.confirmation.take() {
            self.start(ctx, job);
        }
    }

    fn start(&mut self, ctx: &egui::Context, job: Conversion) {
        self.message = format!("Preparing {}…", job.title.name);
        self.serial.clone_from(&job.title.serial);
        self.started = Some(Instant::now());
        let cancel = Arc::new(Cancellation::default());
        self.cancel = Some(cancel.clone());
        let (sender, receiver) = mpsc::channel();
        let ctx = ctx.clone();
        match std::thread::Builder::new().name("zar".into()).spawn(move || {
            let result = job.run(&cancel, &sender, |title| Db::connect()?.update_title_paths(title));
            let event = match result {
                Ok(()) => Event::Finished,
                Err(error) => Event::Error(error.to_string()),
            };
            let _ = sender.send(event);
            ctx.request_repaint();
        }) {
            Ok(_) => self.worker = Some(receiver),
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    pub fn show(&mut self, ctx: &egui::Context, active_serial: Option<&str>) -> Option<Title> {
        self.confirm(ctx, active_serial);
        let mut updated = None;
        while let Some(worker) = &self.worker {
            match worker.try_recv() {
                Ok(Event::Progress(message, fraction)) => {
                    self.message = message;
                    self.fraction = Some(fraction);
                }
                Ok(Event::Converted(title)) => {
                    updated = Some(*title);
                    self.message = "Checking and deleting originals…".into();
                    self.fraction = None;
                }
                Ok(Event::Finished) => {
                    *self = Self::default();
                    ctx.request_repaint();
                    return updated;
                }
                Err(TryRecvError::Empty) => break,
                Ok(Event::Error(error)) => {
                    self.worker = None;
                    self.error = Some(error);
                }
                Err(TryRecvError::Disconnected) => {
                    self.worker = None;
                    self.error = Some("The ZArchive worker stopped unexpectedly.".into());
                }
            }
        }
        if self.worker.is_some() {
            ctx.request_repaint_after(Duration::from_millis(100));
        } else if self.error.is_none() {
            return updated;
        }
        egui::Window::new("ZAR Compression")
            .id(egui::Id::unique("zar_conversion"))
            .default_pos(ctx.content_rect().right_bottom() - egui::vec2(20.0, 40.0))
            .pivot(egui::Align2::RIGHT_BOTTOM)
            .default_width(420.0)
            .resizable(false)
            .show(ctx, |ui| {
                ui.set_width(420.0);
                if let Some(error) = &self.error {
                    ui.colored_label(ui.visuals().error_fg_color, error);
                    if ui.button("Close").clicked() {
                        *self = Self::default();
                    }
                } else if self.worker.is_some() {
                    let cancelling = self.cancel.as_ref().is_some_and(|c| c.cancelled());
                    ui.label(if cancelling {
                        "Cancelling…"
                    } else {
                        &self.message
                    });
                    let bar = match self.fraction {
                        Some(value) => egui::ProgressBar::new(value).show_percentage(),
                        None => egui::ProgressBar::new(0.0).animate(true).text("Please wait"),
                    };
                    ui.add(bar.desired_width(ui.available_width()));
                    if let (Some(start), Some(cancel)) = (self.started, &self.cancel) {
                        ui.horizontal(|ui| {
                            ui.label("Elapsed");
                            ui.monospace(super::format_elapsed(start.elapsed()));
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui
                                    .add_enabled(cancel.can_cancel(), egui::Button::new("Cancel"))
                                    .clicked()
                                {
                                    cancel.request();
                                }
                            });
                        });
                    }
                }
            });
        updated
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Event as Input, PointerButton, Pos2, RawInput};
    use std::fs;

    #[test]
    fn confirmed_conversion_deletes_sources_after_cache_update() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let folder = temp.path().join("Game");
        let archive = temp.path().join("Game.zar");
        fs::create_dir(&folder)?;
        fs::write(folder.join("eboot.bin"), b"game")?;
        let mut title = Title {
            app_path: Some(folder.clone()),
            ..Default::default()
        };
        for (action, source, destination) in [
            (Action::Compress, &folder, &archive),
            (Action::Uncompress, &archive, &folder),
        ] {
            let (sender, receiver) = mpsc::channel();
            let job = Conversion::new(&title, action);
            job.run(&Cancellation::default(), &sender, |updated| {
                assert!(source.exists());
                assert_eq!(updated.app_path.as_ref(), Some(destination));
                assert_eq!(zar::read(&destination.join("eboot.bin"))?, b"game");
                Ok(())
            })?;
            assert!(!source.exists());
            let Some(Event::Converted(updated)) = receiver.try_iter().last() else {
                panic!("Missing table update");
            };
            title = *updated;
            assert_eq!(title.app_path.as_ref(), Some(destination));
        }
        assert_eq!(fs::read(folder.join("eboot.bin"))?, b"game");
        Ok(())
    }

    #[test]
    fn failed_cache_update_keeps_originals() -> std::io::Result<()> {
        let temp = tempfile::tempdir()?;
        let folder = temp.path().join("Game");
        fs::create_dir(&folder)?;
        fs::write(folder.join("eboot.bin"), b"game")?;
        let title = Title {
            app_path: Some(folder.clone()),
            ..Default::default()
        };
        let (sender, receiver) = mpsc::channel();
        let result = Conversion::new(&title, Action::Compress)
            .run(&Cancellation::default(), &sender, |_| Err(std::io::Error::other("cache unavailable")));
        assert!(result.unwrap_err().to_string().contains("cache unavailable"));
        assert!(!receiver.try_iter().any(|e| matches!(e, Event::Converted(_))));
        assert_eq!(fs::read(folder.join("eboot.bin"))?, b"game");
        Ok(())
    }

    #[test]
    fn cancelling_confirmation_never_starts_conversion() -> std::io::Result<()> {
        let temp = tempfile::tempdir()?;
        let mut title = Title {
            name: "Example".into(),
            app_path: Some(temp.path().join("Game")),
            patch_path: Some(temp.path().join("Game-patch")),
            ..Default::default()
        };
        for (action, warning) in [
            (Action::Compress, "original folders"),
            (Action::Uncompress, "original ZAR archives"),
        ] {
            if action == Action::Uncompress {
                for path in title.app_path.iter_mut().chain(&mut title.patch_path) {
                    path.set_extension("zar");
                    fs::write(path, b"archive")?;
                }
            }
            let mut window = ZarWindow {
                confirmation: Some(Conversion::new(&title, action)),
                ..Default::default()
            };
            let (labels, _) = click_buttons(&mut window, &["Cancel"]);
            assert!(labels.contains_key(action.label()));
            assert!(labels.keys().any(|text| text.contains(warning)));
            for path in title.app_path.iter().chain(&title.patch_path) {
                assert!(labels.contains_key(&path.display().to_string()));
            }
            assert!(!window.visible());
            assert!(window.started.is_none());
        }
        Ok(())
    }

    #[test]
    fn progress_window_leaves_other_controls_clickable_and_accepts_cancel() {
        let (_sender, worker) = mpsc::channel();
        let cancel = Arc::new(Cancellation::default());
        let mut window = ZarWindow {
            worker: Some(worker),
            serial: "GAME".into(),
            started: Some(Instant::now()),
            cancel: Some(cancel.clone()),
            fraction: Some(0.5),
            ..Default::default()
        };
        assert!(window.converting("GAME"));
        assert!(!window.converting("OTHER"));
        let (labels, settings_clicked) = click_buttons(&mut window, &["Settings", "Cancel"]);
        assert!(labels.contains_key("Elapsed"));
        assert!(settings_clicked);
        assert!(cancel.cancelled());
    }

    fn click_buttons(
        window: &mut ZarWindow,
        buttons: &[&str],
    ) -> (std::collections::HashMap<String, Pos2>, bool) {
        let ctx = egui::Context::default();
        let mut settings_clicked = false;
        let mut frame = |pos: Pos2, pressed: Option<bool>| {
            let mut raw = RawInput {
                screen_rect: Some(egui::Rect::from_min_size(Pos2::ZERO, egui::vec2(900., 620.))),
                ..Default::default()
            };
            raw.events.push(Input::PointerMoved(pos));
            if let Some(pressed) = pressed {
                raw.events.push(Input::PointerButton {
                    pos,
                    button: PointerButton::Primary,
                    pressed,
                    modifiers: Default::default(),
                });
            }
            let mut out = ctx.run_ui(raw, |ui| {
                settings_clicked |= ui.button("Settings").clicked();
                window.show(ui.ctx(), None);
            });
            out.textures_delta.clear();
            out.shapes
                .into_iter()
                .filter_map(|s| match s.shape {
                    egui::Shape::Text(t) => Some((t.galley.text().to_owned(), t.pos + t.galley.size() / 2.)),
                    _ => None,
                })
                .collect::<std::collections::HashMap<_, _>>()
        };
        for _ in 0..3 {
            frame(Pos2::ZERO, None);
        }
        let labels = frame(Pos2::ZERO, None);
        for &label in buttons {
            let pos = labels[label];
            frame(pos, None);
            frame(pos, Some(true));
            frame(pos, Some(false));
        }
        (labels, settings_clicked)
    }
}
