use crate::{
    app::State,
    pkg::{InstallKeys, Package},
};
use eframe::egui;
use egui_extras::{Column, TableBuilder};
use std::{
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, TryRecvError},
    time::{Duration, Instant},
};

struct Job {
    package: Package,
    status: Status,
}

enum Status {
    Waiting,
    InProgress(Instant),
    Done(Duration),
    Failed(String),
}

impl Status {
    fn elapsed(&self) -> Option<Duration> {
        match self {
            Self::Waiting | Self::Failed(_) => None,
            Self::InProgress(start) => Some(start.elapsed()),
            Self::Done(duration) => Some(*duration),
        }
    }
}

fn format_elapsed(duration: Duration) -> String {
    let seconds = duration.as_secs();
    format!(
        "{:02}:{:02}:{:02}.{}",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60,
        duration.subsec_millis() / 100
    )
}

enum Event {
    Started(usize, Instant),
    Progress(u64, u64),
    Finished(usize, Duration, std::io::Result<()>),
}

#[derive(Default)]
pub struct FileWindow {
    open: bool,
    destination: String,
    queue: Vec<Job>,
    worker: Option<Receiver<Event>>,
    progress: Option<(u64, u64)>,
    error: Option<String>,
}

impl FileWindow {
    pub fn open(&mut self, state: &State) {
        if self.destination.is_empty() {
            if let Some(dir) = state
                .config
                .general
                .install_dirs
                .iter()
                .find(|dir| dir.enabled && !dir.path.as_os_str().is_empty())
            {
                self.destination = dir.path.to_string_lossy().into_owned();
            }
        }
        self.open = true;
    }

    pub fn show(&mut self, ui: &mut egui::Ui, state: &State) {
        self.poll();
        if !self.open {
            return;
        }
        let running = self.worker.is_some();
        let missing: Vec<_> = [
            ("PKG Derived Key 3", &state.keys.pkg_derived_key3_keyset),
            ("Fake Keyset", &state.keys.fake_keyset),
        ]
        .into_iter()
        .filter_map(|(name, key)| {
            [
                &key.modulus,
                &key.public_exponent,
                &key.private_exponent,
                &key.prime1,
                &key.prime2,
            ]
            .into_iter()
            .any(|field| field.trim().is_empty())
            .then_some(name)
        })
        .collect();
        let mut open = self.open;
        egui::Window::new("Install PKGs")
            .open(&mut open)
            .default_width(810.0)
            .collapsible(false)
            .show(ui.ctx(), |ui| {
                if !missing.is_empty() && !running {
                    ui.label(format!(
                        "Add {} in Crypto Key Manager to install FPKGs.",
                        missing.join(" and ")
                    ));
                    return;
                }
                ui.add_enabled_ui(!running, |ui| {
                    ui.horizontal(|ui| {
                        ui.label("PKG install directory");
                        ui.add(egui::TextEdit::singleline(&mut self.destination).desired_width(345.0));
                        if ui.button("Browse").clicked() {
                            let mut dialog = rfd::FileDialog::new();
                            if !self.destination.is_empty() {
                                dialog = dialog.set_directory(&self.destination);
                            }
                            if let Some(path) = dialog.pick_folder() {
                                self.destination = path.to_string_lossy().into_owned();
                            }
                        }
                    });
                });
                if running {
                    let (written, total) = self.progress.unwrap_or((0, 0));
                    if total == 0 {
                        ui.add(
                            egui::ProgressBar::new(0.0)
                                .animate(true)
                                .text("Reading package and decrypting metadata…"),
                        );
                    } else {
                        ui.add(
                            egui::ProgressBar::new((written as f64 / total as f64) as f32).show_percentage(),
                        );
                    }
                }
                self.show_queue(ui, running);
                if let Some(error) = &self.error {
                    ui.colored_label(ui.visuals().error_fg_color, error);
                }
                ui.horizontal(|ui| {
                    if ui.add_enabled(!running, egui::Button::new("Add")).clicked() {
                        self.add_packages();
                    }
                    let can_install = !running
                        && !self.destination.trim().is_empty()
                        && self
                            .queue
                            .iter()
                            .any(|job| matches!(job.status, Status::Waiting | Status::Failed(_)));
                    if ui
                        .add_enabled(can_install, egui::Button::new("Install"))
                        .clicked()
                    {
                        match InstallKeys::from_config(&state.keys) {
                            Ok(keys) => self.install(ui.ctx(), keys),
                            Err(error) => self.error = Some(format!("{error} Check Crypto Key Manager.")),
                        }
                    }
                    if ui.button("Close").clicked() {
                        ui.close_kind(egui::UiKind::Window);
                    }
                });
            });
        self.open = open;
    }

    fn show_queue(&mut self, ui: &mut egui::Ui, running: bool) {
        let mut remove = None;
        ui.scope(|ui| {
            *ui.visuals_mut() = egui::Visuals::dark();
            egui::Frame::group(ui.style())
                .fill(ui.visuals().extreme_bg_color)
                .show(ui, |ui| {
                    let height = ui.spacing().interact_size.y;
                    TableBuilder::new(ui)
                        .id_salt("pkg_queue")
                        .max_scroll_height(320.0)
                        .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
                        .column(Column::remainder().at_least(170.0).clip(true))
                        .column(Column::exact(105.0))
                        .column(Column::exact(75.0).clip(true))
                        .column(Column::exact(100.0))
                        .column(Column::exact(100.0))
                        .column(Column::exact(75.0))
                        .header(height, |mut header| {
                            for label in ["Package", "Serial", "Version", "Status", "Time", "Action"] {
                                header.col(|ui| {
                                    ui.strong(label);
                                });
                            }
                        })
                        .body(|body| {
                            body.rows(height, self.queue.len(), |mut row| {
                                let index = row.index();
                                let job = &self.queue[index];
                                row.col(|ui| {
                                    ui.add(egui::Label::new(&job.package.name).truncate())
                                        .on_hover_text(job.package.path.display().to_string());
                                });
                                row.col(|ui| {
                                    ui.monospace(&job.package.serial);
                                });
                                row.col(|ui| {
                                    ui.add(egui::Label::new(&job.package.version).truncate());
                                });
                                row.col(|ui| match &job.status {
                                    Status::Waiting => {
                                        ui.label("Waiting");
                                    }
                                    Status::InProgress(_) => {
                                        ui.label("In progress");
                                    }
                                    Status::Done(_) => {
                                        ui.label("Done");
                                    }
                                    Status::Failed(error) => {
                                        ui.colored_label(ui.visuals().error_fg_color, "Failed")
                                            .on_hover_text(error);
                                    }
                                });
                                row.col(|ui| {
                                    if let Some(duration) = job.status.elapsed() {
                                        ui.monospace(format_elapsed(duration));
                                        if matches!(job.status, Status::InProgress(_)) {
                                            ui.ctx().request_repaint_after(Duration::from_millis(100));
                                        }
                                    }
                                });
                                row.col(|ui| {
                                    if ui
                                        .add_enabled(!running, egui::Button::new("Remove"))
                                        .on_hover_text("Remove from the queue and keep the file on disk")
                                        .on_disabled_hover_text("Wait for installation to finish")
                                        .clicked()
                                    {
                                        remove = Some(index);
                                    }
                                });
                            });
                        });
                });
        });
        if let Some(index) = remove {
            self.queue.remove(index);
        }
    }

    fn add_packages(&mut self) {
        let Some(paths) = rfd::FileDialog::new()
            .add_filter("PlayStation 4 packages", &["pkg"])
            .pick_files()
        else {
            return;
        };
        let mut errors = Vec::new();
        for path in paths {
            if self.queue.iter().any(|job| job.package.path == path) {
                continue;
            }
            match Package::inspect(&path) {
                Ok(package) => self.queue.push(Job {
                    package,
                    status: Status::Waiting,
                }),
                Err(error) => errors.push(format!("{}: {error}", path.display())),
            }
        }
        self.error = (!errors.is_empty()).then(|| errors.join("\n"));
    }

    fn install(&mut self, ctx: &egui::Context, keys: InstallKeys) {
        let destination = PathBuf::from(self.destination.trim());
        if !Path::new(&destination).is_dir() {
            self.error = Some("Choose an existing PKG install directory.".into());
            return;
        }
        let jobs: Vec<_> = self
            .queue
            .iter()
            .enumerate()
            .filter(|(_, job)| matches!(job.status, Status::Waiting | Status::Failed(_)))
            .map(|(index, job)| (index, job.package.clone()))
            .collect();
        let (sender, receiver) = mpsc::channel();
        let ctx = ctx.clone();
        let worker = std::thread::Builder::new()
            .name("pkg-install".into())
            .spawn(move || {
                let send = |event| {
                    let _ = sender.send(event);
                    ctx.request_repaint();
                };
                for (index, package) in jobs {
                    let start = Instant::now();
                    send(Event::Started(index, start));
                    let mut last = None;
                    let result = package.install(&destination, &keys, |written, total| {
                        if written == total
                            || last.is_none_or(|instant: Instant| {
                                instant.elapsed() >= Duration::from_millis(100)
                            })
                        {
                            send(Event::Progress(written, total));
                            last = Some(Instant::now());
                        }
                    });
                    send(Event::Finished(index, start.elapsed(), result));
                }
                drop(sender);
                ctx.request_repaint();
            });
        match worker {
            Ok(_) => {
                for job in &mut self.queue {
                    if matches!(job.status, Status::Failed(_)) {
                        job.status = Status::Waiting;
                    }
                }
                self.error = None;
                self.worker = Some(receiver);
            }
            Err(error) => self.error = Some(format!("Could not start PKG installation: {error}")),
        }
    }

    fn poll(&mut self) {
        let Some(worker) = &self.worker else { return };
        loop {
            match worker.try_recv() {
                Ok(Event::Started(index, start)) => {
                    self.progress = None;
                    self.queue[index].status = Status::InProgress(start);
                }
                Ok(Event::Progress(written, total)) => self.progress = Some((written, total)),
                Ok(Event::Finished(index, elapsed, result)) => {
                    let job = &mut self.queue[index];
                    job.status = match result {
                        Ok(()) => Status::Done(elapsed),
                        Err(error) => {
                            let error = error.to_string();
                            self.error = Some(format!("{}: {error}", job.package.name));
                            Status::Failed(error)
                        }
                    };
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.worker = None;
                    self.progress = None;
                    for job in &mut self.queue {
                        if matches!(job.status, Status::InProgress(_)) {
                            job.status = Status::Failed("The install worker stopped unexpectedly.".into());
                        }
                    }
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_time_tracks_only_active_and_completed_installs() {
        assert_eq!(Status::Waiting.elapsed(), None);
        assert_eq!(Status::Failed("error".into()).elapsed(), None);
        let duration = Duration::from_millis(3_723_499);
        let running = Status::InProgress(Instant::now() - Duration::from_secs(1));
        assert!(running.elapsed().unwrap() >= Duration::from_secs(1));
        assert_eq!(Status::Done(duration).elapsed(), Some(duration));
        assert_eq!(format_elapsed(duration), "01:02:03.4");
        assert_eq!(format_elapsed(Duration::ZERO), "00:00:00.0");
    }
}
