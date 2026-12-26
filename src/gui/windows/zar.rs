use crate::library::{
    title::Title,
    zar::{self, Action, Cancellation, Converted},
};
use eframe::egui;
use std::{
    sync::Arc,
    sync::mpsc::{self, Receiver, TryRecvError},
    time::{Duration, Instant},
};

enum Event {
    Progress(String, f32),
    Converted(Vec<Converted>, Duration),
    Cancelled,
    Deleted,
    Error(String),
}

#[derive(Default)]
pub struct ZarWindow {
    worker: Option<Receiver<Event>>,
    serial: String,
    cancel: Option<Arc<Cancellation>>,
    started: Option<Instant>,
    elapsed: Duration,
    message: String,
    fraction: Option<f32>,
    converted: Vec<Converted>,
    error: Option<String>,
}

impl ZarWindow {
    pub fn deleting(&self, serial: &str) -> bool {
        self.worker.is_some() && self.cancel.is_none() && self.serial == serial
    }

    fn visible(&self) -> bool {
        self.worker.is_some() || !self.converted.is_empty() || self.error.is_some()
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
                self.message = format!("Preparing {}…", title.name);
                let title = title.clone();
                let start = Instant::now();
                self.started = Some(start);
                self.serial.clone_from(&title.serial);
                let cancel = Arc::new(Cancellation::default());
                self.cancel = Some(cancel.clone());
                self.start(ui.ctx(), move |sender| {
                    let mut last = None;
                    let result = zar::convert(&title, action, &cancel, |path, stage, fraction| {
                        if last.is_none_or(|t: Instant| t.elapsed() >= Duration::from_millis(100)) {
                            let name = path.file_name().unwrap_or_default().to_string_lossy();
                            let _ = sender.send(Event::Progress(format!("{stage} {name}"), fraction));
                            last = Some(Instant::now());
                        }
                    });
                    if cancel.cancelled() {
                        return Ok(Event::Cancelled);
                    }
                    Ok(Event::Converted(result?, start.elapsed()))
                });
            }
        });
    }

    fn start(
        &mut self,
        ctx: &egui::Context,
        task: impl FnOnce(&mpsc::Sender<Event>) -> Result<Event, Box<dyn std::error::Error>> + Send + 'static,
    ) {
        self.fraction = None;
        let (sender, receiver) = mpsc::channel();
        let ctx = ctx.clone();
        match std::thread::Builder::new().name("zar".into()).spawn(move || {
            let event = task(&sender).unwrap_or_else(|e| Event::Error(e.to_string()));
            let _ = sender.send(event);
            ctx.request_repaint();
        }) {
            Ok(_) => self.worker = Some(receiver),
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    // Return true once the final on-disk paths are known so the library can rescan.
    pub fn show(&mut self, ctx: &egui::Context, active_serial: Option<&str>) -> bool {
        while let Some(worker) = &self.worker {
            match worker.try_recv() {
                Ok(Event::Progress(message, fraction)) => {
                    self.message = message;
                    self.fraction = Some(fraction);
                }
                Ok(Event::Converted(files, elapsed)) => {
                    self.worker = None;
                    self.started = None;
                    self.cancel = None;
                    self.elapsed = elapsed;
                    self.converted = files;
                }
                Ok(Event::Cancelled) => {
                    *self = Self::default();
                    return false;
                }
                Ok(Event::Deleted) => {
                    self.worker = None;
                    return true;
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
        if !self.visible() {
            return false;
        }
        if self.worker.is_some() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
        let mut refresh = false;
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
                        self.error = None;
                        refresh = true;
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
                } else {
                    let folders = self.converted[0].source_is_folder();
                    let operation = if folders {
                        "Compression and verification"
                    } else {
                        "Extraction"
                    };
                    ui.label(format!("{operation} finished in {}.", super::format_elapsed(self.elapsed)));
                    for file in &self.converted {
                        ui.monospace(file.destination.display().to_string());
                    }
                    ui.separator();
                    ui.label(if folders {
                        "Delete the original folders?"
                    } else {
                        "Delete the original ZAR archives?"
                    });
                    for file in &self.converted {
                        ui.monospace(file.source.display().to_string());
                    }
                    ui.horizontal(|ui| {
                        if ui.button("Keep originals").clicked() {
                            self.converted.clear();
                            refresh = true;
                        } else if ui
                            .add_enabled(
                                active_serial != Some(self.serial.as_str()),
                                egui::Button::new(if folders {
                                    "Delete folders"
                                } else {
                                    "Delete archives"
                                }),
                            )
                            .on_disabled_hover_text("Stop this game before deleting its files.")
                            .clicked()
                        {
                            let files = std::mem::take(&mut self.converted);
                            self.message = "Checking and deleting originals…".into();
                            self.start(ctx, move |_| {
                                zar::delete_originals(&files)?;
                                Ok(Event::Deleted)
                            });
                        }
                    });
                }
            });
        refresh
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Event as Input, PointerButton, Pos2, RawInput};

    #[test]
    fn progress_window_leaves_other_controls_clickable_and_accepts_cancel() {
        let ctx = egui::Context::default();
        let (_sender, worker) = mpsc::channel();
        let cancel = Arc::new(Cancellation::default());
        let mut window = ZarWindow {
            worker: Some(worker),
            started: Some(Instant::now()),
            cancel: Some(cancel.clone()),
            fraction: Some(0.5),
            ..Default::default()
        };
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
        assert!(labels.contains_key("Elapsed"));
        for label in ["Settings", "Cancel"] {
            let pos = labels[label];
            frame(pos, None);
            frame(pos, Some(true));
            frame(pos, Some(false));
        }
        assert!(settings_clicked);
        assert!(cancel.cancelled());
    }
}
