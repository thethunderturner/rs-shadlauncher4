use crate::app::State;
use crate::config::launcher::Launcher;
use crate::gui::windows::changelog;
use crate::gui::windows::progress::{self, Progress};
use crate::versions::{
    Download, InstallProgress, InstalledVersion, PreparedInstall, SHADPS4, VersionType, Versions, canary,
    pre_release, removable_directory, version_label,
};
use eframe::egui;
use egui_extras::{Column, Size, StripBuilder, TableBuilder};
use octocrab::models::commits::GithubCommitStatus;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};

#[derive(Default)]
pub struct VersionManager {
    pub open: bool,
    refresh: Option<Receiver<Result<Vec<String>, String>>>,
    refresh_error: Option<String>,
    selected_download: Option<Download>,
    selected_installed: Option<InstalledVersion>,
    custom_build: Option<CustomBuildDialog>,
    delete_confirmation: Option<(InstalledVersion, bool)>,
    delete_cleanup: Option<Receiver<Result<(), String>>>,
    delete_error: Option<String>,
    install: Option<InstallJob>,
    install_error: Option<String>,
    default_error: Option<String>,
    update_check: Option<(UpdateChannel, Receiver<Result<UpdateComparison, String>>)>,
    update_result: Option<(UpdateChannel, Result<UpdateComparison, String>)>,
    canary_codename_lookup: Option<Receiver<(String, String)>>,
    canary_codename_requested: Option<String>,
}

#[derive(Default)]
struct CustomBuildDialog {
    name: String,
    path: String,
    error: Option<String>,
}

struct InstallJob {
    download: Download,
    receiver: Receiver<InstallEvent>,
    progress: Progress,
}

enum InstallEvent {
    Progress(InstallProgress),
    Finished(Result<PreparedInstall, String>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum UpdateChannel {
    PreRelease,
    Canary,
}

impl UpdateChannel {
    fn title(self) -> &'static str {
        match self {
            Self::PreRelease => "Pre-release Updates",
            Self::Canary => "Canary Updates",
        }
    }
}

enum UpdateComparison {
    PreRelease(pre_release::Comparison),
    Canary(canary::Comparison),
}

impl UpdateComparison {
    fn download(&self) -> Option<Download> {
        match self {
            Self::PreRelease(comparison)
                if matches!(comparison.status, GithubCommitStatus::Ahead | GithubCommitStatus::Diverged) =>
            {
                Some(Download::Tagged(comparison.latest_tag.clone()))
            }
            Self::Canary(comparison) if comparison.update_available() => {
                Some(Download::Canary(Some(comparison.latest.clone())))
            }
            _ => None,
        }
    }
}

impl VersionManager {
    pub fn show(&mut self, ui: &mut egui::Ui, state: &mut State, active_version: Option<&Path>) {
        self.finish_refresh(&mut state.launcher);
        self.finish_install(ui.ctx(), &mut state.launcher);
        self.finish_delete();
        self.finish_update_check();
        self.refresh_canary_codename(ui.ctx(), &mut state.launcher);
        if self.open {
            self.show_manager(ui, state, active_version);
            self.show_custom_build(ui.ctx(), &mut state.launcher);
        }
        if let Some(job) = &self.install {
            progress::show(ui.ctx(), &job.progress);
        }
        self.show_update_result(ui.ctx(), &state.launcher.version_path);
        self.confirm_delete(ui.ctx(), &mut state.launcher, active_version);
    }

    fn show_custom_build(&mut self, ctx: &egui::Context, launcher: &mut Launcher) {
        let Some(form) = &mut self.custom_build else {
            return;
        };
        let dialog = egui::Modal::new(egui::Id::unique("add_custom_build")).show(ctx, |ui| {
            ui.set_width(420.0);
            ui.heading("Add Custom Build");
            ui.add_space(8.0);
            let name = ui.label("Name");
            let input = ui
                .add(egui::TextEdit::singleline(&mut form.name).desired_width(f32::INFINITY))
                .labelled_by(name.id);
            if input.changed() {
                form.error = None;
            }
            let path = ui.label("Path");
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Browse").clicked()
                        && let Some(file) = rfd::FileDialog::new()
                            .set_title("Select shadPS4 executable")
                            .pick_file()
                    {
                        form.path = file.to_string_lossy().into_owned();
                        form.error = None;
                    }
                    if ui
                        .add(
                            egui::TextEdit::singleline(&mut form.path)
                                .hint_text("Path to the shadPS4 executable")
                                .desired_width(f32::INFINITY),
                        )
                        .labelled_by(path.id)
                        .changed()
                    {
                        form.error = None;
                    }
                });
            });
            if let Some(error) = &form.error {
                ui.colored_label(ui.visuals().error_fg_color, error);
            }
            ui.add_space(8.0);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let ready = !form.name.trim().is_empty() && !form.path.trim().is_empty();
                let add = ui.add_enabled(ready, egui::Button::new("Add Build")).clicked();
                (add, ui.button("Cancel").clicked())
            })
            .inner
        });
        let (add, cancel) = dialog.inner;
        if add {
            match launcher.add_custom_build(&form.name, &form.path) {
                Ok(()) => {
                    self.selected_installed = launcher.versions.default_installation().cloned();
                    self.custom_build = None;
                    self.default_error = None;
                }
                Err(error) => form.error = Some(error),
            }
        } else if cancel || dialog.should_close() {
            self.custom_build = None;
        }
    }

    fn confirm_delete(
        &mut self,
        ctx: &egui::Context,
        launcher: &mut Launcher,
        active_version: Option<&Path>,
    ) {
        let Some((target, remove_files)) = &self.delete_confirmation else {
            return;
        };
        let remove_files = *remove_files;
        let index = launcher
            .versions
            .installed_version
            .iter()
            .position(|version| version.same_installation(target));
        let in_use = active_version == Some(target.path.as_path());
        let dialog = egui::Modal::new(egui::Id::unique("delete_installed_version")).show(ctx, |ui| {
            ui.set_width(400.0);
            ui.heading("Delete installed version?");
            ui.strong(&target.name);
            if remove_files {
                ui.label("This deletes the installation folder and its contents.");
            } else {
                ui.label("This removes the version from the launcher and keeps its files on disk.");
            }
            if in_use {
                ui.label("Stop the running game before deleting this version.");
            }
            ui.add_space(8.0);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let delete = ui
                    .add_enabled(index.is_some() && !in_use, egui::Button::new("Delete version"))
                    .clicked();
                let cancel = ui.button("Cancel").clicked();
                (delete, cancel)
            })
            .inner
        });
        let (delete, cancel) = dialog.inner;
        if delete && let Some(index) = index {
            self.delete_confirmation = None;
            match launcher.remove_version(index, remove_files) {
                Ok(folder) => {
                    self.selected_installed = None;
                    self.update_result = None;
                    if let Some(folder) = folder {
                        self.clean_deleted_files(ctx, folder);
                    }
                }
                Err(error) => self.delete_error = Some(error),
            }
            ctx.request_repaint();
        } else if cancel || dialog.should_close() {
            self.delete_confirmation = None;
        }
    }

    fn clean_deleted_files(&mut self, ctx: &egui::Context, folder: PathBuf) {
        let (sender, receiver) = mpsc::channel();
        let worker_ctx = ctx.clone();
        let staged = folder.clone();
        match std::thread::Builder::new()
            .name("remove-shadps4-version".into())
            .spawn(move || {
                let result = std::fs::remove_dir_all(&staged).map_err(|error| {
                    format!("Could not delete the remaining files at {}: {error}", staged.display())
                });
                let _ = sender.send(result);
                worker_ctx.request_repaint();
            }) {
            Ok(_) => self.delete_cleanup = Some(receiver),
            Err(error) => {
                self.delete_error =
                    Some(format!("Could not delete the remaining files at {}: {error}", folder.display()))
            }
        }
    }

    fn finish_delete(&mut self) {
        let Some(receiver) = &self.delete_cleanup else {
            return;
        };
        self.delete_error = match receiver.try_recv() {
            Ok(result) => result.err(),
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => {
                Some("Deleting the installation files was interrupted.".into())
            }
        };
        self.delete_cleanup = None;
    }

    fn refresh_canary_codename(&mut self, ctx: &egui::Context, launcher: &mut Launcher) {
        if let Some(receiver) = &self.canary_codename_lookup {
            match receiver.try_recv() {
                Ok((tag, codename)) => {
                    if let Err(error) = launcher.fill_canary_codename(&tag, codename) {
                        eprintln!("Could not save the Canary commit: {error}");
                    }
                }
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => {}
            }
            self.canary_codename_lookup = None;
        }
        if !self.open {
            self.canary_codename_requested = None;
            return;
        }
        let Some(version) = launcher
            .versions
            .installed_version
            .iter()
            .find(|version| version.is_canary() && version.codename.is_empty())
        else {
            return;
        };
        if self.canary_codename_requested.as_deref() == Some(version.name.as_str()) {
            return;
        }
        let tag = version.name.clone();
        self.canary_codename_requested = Some(tag.clone());
        let (sender, receiver) = mpsc::channel();
        let ctx = ctx.clone();
        match std::thread::Builder::new()
            .name("canary-codename".into())
            .spawn(move || {
                if let Some(codename) = canary::installed_codename(&tag) {
                    let _ = sender.send((tag, codename));
                }
                drop(sender);
                ctx.request_repaint();
            }) {
            Ok(_) => self.canary_codename_lookup = Some(receiver),
            Err(error) => eprintln!("Could not start the Canary commit lookup: {error}"),
        }
    }

    fn show_manager(&mut self, ui: &mut egui::Ui, state: &mut State, active_version: Option<&Path>) {
        let mut refresh_clicked = false;
        let refreshing = self.refresh.is_some();
        let mut install_clicked = None;
        let mut default_clicked = None;
        let installing = self.install.is_some();
        let mut check_clicked = None;
        let checking_channel = self.update_check.as_ref().map(|(channel, _)| *channel);
        let checking = checking_channel.is_some();
        let mut delete_clicked = false;
        egui::Window::new("Version Manager")
            .id(egui::Id::unique("version_manager"))
            .open(&mut self.open)
            .default_size(egui::vec2(884.0, 540.0))
            .collapsible(false)
            .show(ui.ctx(), |ui| {
                ui.label(egui::RichText::new("Installed Versions directory").strong());
                ui.group(|ui| {
                    ui.horizontal(|ui| {
                        let mut path = state.launcher.version_path.to_string_lossy().into_owned();
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.add_enabled(!installing, egui::Button::new("Browse")).clicked() {
                                if let Some(folder) = rfd::FileDialog::new().pick_folder() {
                                    path = folder.to_string_lossy().into_owned();
                                    state.launcher.version_path = folder;

                                    if let Err(error) = state.launcher.save() {
                                        eprintln!("Failed to save launcher settings: {error}");
                                    }
                                }
                            }
                            ui.add(
                                egui::TextEdit::singleline(&mut path)
                                    .interactive(false)
                                    .desired_width(f32::INFINITY)
                                    .background_color(ui.visuals().extreme_bg_color),
                            );
                        });
                    });
                });
                ui.add_space(8.0);

                StripBuilder::new(ui)
                    .size(Size::remainder().at_least(150.0))
                    .size(Size::exact(324.0))
                    .clip(true)
                    .horizontal(|mut strip| {
                        strip.cell(|ui| {
                            StripBuilder::new(ui)
                                .size(Size::exact(22.0)) // label
                                .size(Size::remainder()) // list
                                .size(Size::exact(32.0)) // buttons
                                .clip(true)
                                .vertical(|mut strip| {
                                    strip.cell(|ui| {
                                        ui.label(egui::RichText::new("Installed Versions").strong());
                                    });
                                    strip.cell(|ui| {
                                        list_frame(ui, |ui| {
                                            if let Some(error) = &self.default_error {
                                                ui.colored_label(ui.visuals().error_fg_color, error);
                                            }
                                            if let Some(error) = &self.delete_error {
                                                ui.colored_label(ui.visuals().error_fg_color, error);
                                            }
                                            default_clicked = installed_versions(
                                                ui,
                                                &state.launcher.versions.installed_version,
                                                &mut self.selected_installed,
                                            );
                                        })
                                    });
                                    strip.cell(|ui| {
                                        ui.add_space(6.0);
                                        ui.columns(3, |columns| {
                                            if full_width_button(&mut columns[0], "Add Custom").clicked() {
                                                self.custom_build = Some(CustomBuildDialog::default());
                                            }
                                            let selected =
                                                self.selected_installed.as_ref().filter(|selected| {
                                                    state
                                                        .launcher
                                                        .versions
                                                        .installed_version
                                                        .iter()
                                                        .any(|version| version.same_installation(selected))
                                                });
                                            let reason = match selected {
                                                _ if self.delete_cleanup.is_some() => {
                                                    Some("Deleting installation files")
                                                }
                                                _ if installing || checking => {
                                                    Some("Wait for the current operation to finish.")
                                                }
                                                None => Some("Select an installed version first."),
                                                Some(version)
                                                    if active_version == Some(version.path.as_path()) =>
                                                {
                                                    Some(
                                                        "Stop the running game before deleting this version.",
                                                    )
                                                }
                                                Some(_) => None,
                                            };
                                            delete_clicked = columns[1]
                                                .add_enabled_ui(reason.is_none(), |ui| {
                                                    full_width_button(ui, "Delete")
                                                })
                                                .inner
                                                .on_disabled_hover_text(reason.unwrap_or_default())
                                                .clicked();
                                            full_width_button(&mut columns[2], "Refresh List");
                                        });
                                    });
                                });
                        });
                        strip.cell(|ui| {
                            StripBuilder::new(ui)
                                .size(Size::exact(22.0)) // label
                                .size(Size::exact(30.0)) // refresh button
                                .size(Size::remainder()) // list
                                .size(Size::exact(56.0)) // checkboxes
                                .size(Size::exact(60.0)) // update buttons
                                .clip(true)
                                .vertical(|mut strip| {
                                    strip.cell(|ui| {
                                        ui.label(egui::RichText::new("Download").strong());
                                    });
                                    strip.cell(|ui| {
                                        refresh_clicked = ui
                                            .add_enabled_ui(!refreshing, |ui| {
                                                full_width_button(
                                                    ui,
                                                    if refreshing { "Refreshing" } else { "Refresh List" },
                                                )
                                            })
                                            .inner
                                            .clicked();
                                    });
                                    strip.cell(|ui| {
                                        list_frame(ui, |ui| {
                                            if let Some(error) = &self.install_error {
                                                ui.colored_label(ui.visuals().error_fg_color, error);
                                            }
                                            if let Some(error) = &self.refresh_error {
                                                ui.colored_label(ui.visuals().error_fg_color, error);
                                            }
                                            install_clicked = download_versions(
                                                ui,
                                                &state.launcher.versions.cache,
                                                &mut self.selected_download,
                                                !installing && !checking,
                                            );
                                        });
                                    });
                                    strip.cell(|ui| {
                                        ui.add_space(6.0);
                                        ui.checkbox(
                                            &mut state.launcher.check_for_updates,
                                            "Check for Pre-release updates at startup",
                                        );
                                        ui.checkbox(
                                            &mut state.launcher.show_change_log,
                                            "Always Show Changelog",
                                        );
                                    });
                                    strip.cell(|ui| {
                                        ui.add_space(6.0);
                                        ui.add_enabled_ui(!checking && !installing, |ui| {
                                            for (channel, label) in [
                                                (UpdateChannel::PreRelease, "Check for Pre-release Updates"),
                                                (UpdateChannel::Canary, "Check for Canary Updates"),
                                            ] {
                                                let label = if checking_channel == Some(channel) {
                                                    "Checking"
                                                } else {
                                                    label
                                                };
                                                if full_width_button(ui, label).clicked() {
                                                    check_clicked = Some(channel);
                                                }
                                            }
                                        });
                                    });
                                });
                        });
                    });
            });
        if refresh_clicked {
            self.start_refresh(ui.ctx());
        }
        if let Some(index) = default_clicked {
            self.default_error = state
                .launcher
                .set_default_version(index)
                .err()
                .map(|error| format!("Could not save the default version: {error}"));
            ui.ctx().request_repaint();
        }
        if delete_clicked && let Some(target) = &self.selected_installed {
            self.delete_error = None;
            let installed = &state.launcher.versions.installed_version;
            if let Some(index) = installed
                .iter()
                .position(|version| version.same_installation(target))
            {
                match removable_directory(installed, index) {
                    Ok(directory) => self.delete_confirmation = Some((target.clone(), directory.is_some())),
                    Err(error) => {
                        self.delete_error =
                            Some(format!("Could not inspect the installation folder: {error}"))
                    }
                }
            }
        }
        if let Some(download) = install_clicked {
            self.start_install(ui.ctx(), download, state.launcher.version_path.clone());
        } else if let Some(channel) = check_clicked {
            self.start_update_check(ui.ctx(), channel, &state.launcher.versions);
        }
    }

    fn start_update_check(&mut self, ctx: &egui::Context, channel: UpdateChannel, versions: &Versions) {
        let installed = match channel {
            UpdateChannel::PreRelease => versions
                .installed_version
                .iter()
                .find(|version| version.version_type == VersionType::Prerelease.label()),
            UpdateChannel::Canary => versions
                .installed_version
                .iter()
                .find(|version| version.is_canary()),
        }
        .map(|version| version.name.clone());
        self.update_result = None;
        let (sender, receiver) = mpsc::channel();
        let worker_ctx = ctx.clone();
        match std::thread::Builder::new()
            .name("emulator-update-check".into())
            .spawn(move || {
                let result = match channel {
                    UpdateChannel::PreRelease => installed
                        .as_deref()
                        .ok_or_else(|| {
                            "No Pre-release build is installed. Download Pre-release from the version list."
                                .to_owned()
                        })
                        .and_then(pre_release::check)
                        .map(UpdateComparison::PreRelease),
                    UpdateChannel::Canary => canary::check(installed).map(UpdateComparison::Canary),
                };
                let _ = sender.send(result);
                worker_ctx.request_repaint();
            }) {
            Ok(_) => self.update_check = Some((channel, receiver)),
            Err(error) => {
                self.update_result =
                    Some((channel, Err(format!("Could not start the update check: {error}"))));
            }
        }
        ctx.request_repaint();
    }

    fn finish_update_check(&mut self) {
        let Some((channel, receiver)) = &self.update_check else {
            return;
        };
        let result = match receiver.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err("The update check stopped before completing.".into()),
        };
        self.update_result = Some((*channel, result));
        self.update_check = None;
    }

    fn show_update_result(&mut self, ctx: &egui::Context, directory: &std::path::Path) {
        let Some((channel, result)) = &self.update_result else {
            return;
        };
        let download = result.as_ref().ok().and_then(UpdateComparison::download);
        let action = match result {
            Ok(UpdateComparison::Canary(comparison)) if comparison.installed.is_none() => "Install",
            _ => "Update",
        };
        let mut open = true;
        let mut cancel = false;
        let mut update = false;
        egui::Window::new(channel.title())
            .open(&mut open)
            .default_pos(ctx.content_rect().center())
            .pivot(egui::Align2::CENTER_CENTER)
            .auto_sized()
            .default_size(egui::vec2(430.0, 0.0))
            .max_width(430.0)
            .collapsible(false)
            .show(ctx, |ui| {
                match result {
                    Ok(UpdateComparison::PreRelease(comparison)) => {
                        show_pre_release_comparison(ui, comparison)
                    }
                    Ok(UpdateComparison::Canary(comparison)) => show_canary_comparison(ui, comparison),
                    Err(error) => {
                        ui.colored_label(ui.visuals().error_fg_color, error);
                    }
                }
                ui.add_space(8.0);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                    cancel = ui.button("Cancel").clicked();
                    update = ui
                        .add_enabled(download.is_some() && self.install.is_none(), egui::Button::new(action))
                        .clicked();
                });
            });
        if update && let Some(download) = download {
            self.open = true;
            self.start_install(ctx, download, directory.to_owned());
        } else if !open || cancel {
            self.update_result = None;
        }
    }

    fn start_install(&mut self, ctx: &egui::Context, download: Download, directory: std::path::PathBuf) {
        self.install_error = None;
        self.update_result = None;
        let (sender, receiver) = mpsc::channel();
        let worker_ctx = ctx.clone();
        let worker_download = download.clone();
        match std::thread::Builder::new()
            .name("shadps4-install".into())
            .spawn(move || {
                let result = PreparedInstall::download(worker_download, &directory, |progress| {
                    let _ = sender.send(InstallEvent::Progress(progress));
                    worker_ctx.request_repaint();
                });
                let _ = sender.send(InstallEvent::Finished(result));
                worker_ctx.request_repaint();
            }) {
            Ok(_) => {
                self.install = Some(InstallJob {
                    progress: Progress {
                        title: "Installing shadPS4".into(),
                        fraction: None,
                        message: format!("Preparing {}", download.label()),
                    },
                    download,
                    receiver,
                });
            }
            Err(error) => self.install_error = Some(format!("Could not start the installation: {error}")),
        }
        ctx.request_repaint();
    }

    fn finish_install(&mut self, ctx: &egui::Context, launcher: &mut Launcher) {
        let Some(job) = &mut self.install else { return };
        let result = loop {
            match job.receiver.try_recv() {
                Ok(InstallEvent::Progress(progress)) => job.update_progress(progress),
                Ok(InstallEvent::Finished(result)) => break result,
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => {
                    break Err("The installation stopped before completing. Try again.".into());
                }
            }
        };
        self.install = None;
        self.install_error = result.and_then(|install| launcher.finish_install(install)).err();
        ctx.request_repaint();
    }

    fn start_refresh(&mut self, ctx: &egui::Context) {
        self.refresh_error = None;
        let (sender, receiver) = mpsc::channel();
        let worker_ctx = ctx.clone();
        match std::thread::Builder::new()
            .name("version-list-refresh".into())
            .spawn(move || {
                let _ = sender.send(Versions::fetch());
                worker_ctx.request_repaint();
            }) {
            Ok(_) => self.refresh = Some(receiver),
            Err(error) => self.refresh_error = Some(format!("Could not start the refresh: {error}")),
        }
        ctx.request_repaint();
    }

    fn finish_refresh(&mut self, launcher: &mut Launcher) {
        let Some(receiver) = &self.refresh else { return };
        let result = match receiver.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => {
                Err("The refresh stopped before completing. Try again.".into())
            }
        };
        self.refresh = None;
        self.refresh_error = result
            .and_then(|tags| {
                let original = std::mem::replace(&mut launcher.versions.cache, tags);
                if let Err(error) = launcher.save() {
                    launcher.versions.cache = original;
                    return Err(format!("Could not save the release list: {error}"));
                }
                Ok(())
            })
            .err();
    }
}

fn show_pre_release_comparison(ui: &mut egui::Ui, comparison: &pre_release::Comparison) {
    let message = match comparison.status {
        GithubCommitStatus::Identical => "You’re on the latest pre-release commit.",
        GithubCommitStatus::Ahead => "A newer shadPS4 pre-release is available.",
        GithubCommitStatus::Behind => "Your installed build is ahead of the latest pre-release.",
        GithubCommitStatus::Diverged => "The installed build and pre-release have diverged.",
        _ => "GitHub returned an unknown comparison status.",
    };
    ui.label(message);
    if matches!(comparison.status, GithubCommitStatus::Identical) {
        return;
    }

    egui::Grid::new("pre_release_commits").show(ui, |ui| {
        for (label, sha) in [
            ("Installed build", &comparison.installed),
            ("Latest pre-release", &comparison.latest),
        ] {
            ui.label(label);
            changelog::commit_link(ui, SHADPS4, sha);
            ui.end_row();
        }
    });
    if !matches!(comparison.status, GithubCommitStatus::Ahead | GithubCommitStatus::Diverged) {
        return;
    }

    ui.separator();
    ui.strong("Merged pull requests");
    changelog::show_table(ui, SHADPS4, comparison.pull_requests.as_deref());
}

fn show_canary_comparison(ui: &mut egui::Ui, comparison: &canary::Comparison) {
    let message = match comparison.installed.as_deref() {
        None => "Canary is available to install.",
        Some(_) if comparison.update_available() => "A newer shadPS4 Canary build is available.",
        Some(installed) if installed == comparison.latest => "You already have the latest Canary build.",
        Some(_) => "Your installed build is ahead of the latest published Canary.",
    };
    ui.label(message);

    egui::Grid::new("canary_builds").show(ui, |ui| {
        ui.label("Installed build");
        ui.label(comparison.installed.as_deref().unwrap_or("None"));
        ui.end_row();
        ui.label("Latest Canary");
        ui.hyperlink_to(&comparison.latest, comparison.release_url());
        ui.end_row();
    });
}

impl InstallJob {
    fn update_progress(&mut self, progress: InstallProgress) {
        let version = self.download.label();
        match progress {
            InstallProgress::Downloading { received, total } => {
                const MIB: f64 = 1024.0 * 1024.0;
                self.progress.fraction = Some(received as f32 / total as f32);
                self.progress.message = format!(
                    "Downloading {version} · {:.1} / {:.1} MiB",
                    received as f64 / MIB,
                    total as f64 / MIB
                );
            }
            InstallProgress::Extracting => {
                self.progress.fraction = None;
                self.progress.message = format!("Extracting {version}");
            }
        }
    }
}

fn list_frame(ui: &mut egui::Ui, contents: impl FnOnce(&mut egui::Ui)) {
    let frame = egui::Frame::group(ui.style()).fill(ui.visuals().extreme_bg_color);
    let inner_size = (ui.available_size() - frame.total_margin().sum()).max(egui::Vec2::ZERO);
    frame.show(ui, |ui| {
        ui.set_min_size(inner_size);
        ui.set_max_size(inner_size);
        contents(ui);
    });
}

fn installed_versions(
    ui: &mut egui::Ui,
    versions: &[InstalledVersion],
    selected: &mut Option<InstalledVersion>,
) -> Option<usize> {
    let default_width = 48.0;
    let width = (ui.available_width() - default_width).max(0.0);
    let mut choice = None;
    version_table(ui, "installed_versions_list")
        .sense(egui::Sense::click())
        .column(Column::exact(default_width).clip(true))
        .column(Column::exact(width * 0.17).clip(true))
        .column(Column::exact(width * 0.27).clip(true))
        .column(Column::exact(width * 0.17).clip(true))
        .column(Column::exact(width * 0.15).clip(true))
        .column(Column::remainder().clip(true))
        .header(22.0, |mut row| {
            for label in ["Default", "Name", "Codename", "Version Type", "Date", "Path"] {
                row.col(|ui| {
                    ui.add(
                        egui::Label::new(egui::RichText::new(label).strong())
                            .truncate()
                            .selectable(false),
                    );
                });
            }
        })
        .body(|body| {
            body.rows(22.0, versions.len(), |mut row| {
                let index = row.index();
                let version = &versions[index];
                row.set_selected(
                    selected
                        .as_ref()
                        .is_some_and(|selected| version.same_installation(selected)),
                );
                row.col(|ui| {
                    let mut checked = version.default;
                    let response =
                        ui.add_enabled(!version.default, egui::Checkbox::without_text(&mut checked));
                    response.widget_info(|| {
                        egui::WidgetInfo::selected(
                            egui::Role::CheckBox,
                            !version.default,
                            version.default,
                            format!("Set {} as default", version.name),
                        )
                    });
                    if response.changed() {
                        choice = Some(index);
                    }
                });
                row.col(|ui| version_cell(ui, version.display_name(), &version.name));
                for value in [&version.codename, &version.version_type, &version.date] {
                    row.col(|ui| version_cell(ui, value, value));
                }
                let path = version.path.to_string_lossy();
                row.col(|ui| version_cell(ui, &path, &path));
                if row.response().clicked() {
                    *selected = Some(version.clone());
                }
            });
        });
    choice
}

fn download_versions(
    ui: &mut egui::Ui,
    tags: &[String],
    selected: &mut Option<Download>,
    can_install: bool,
) -> Option<Download> {
    let canary_row = tags
        .iter()
        .position(|tag| version_label(tag) == VersionType::Prerelease.label())
        .map_or(0, |row| row + 1);
    let enter_pressed = ui.input(|input| input.key_pressed(egui::Key::Enter));
    let mut install = None;
    version_table(ui, "download_versions_list")
        .sense(egui::Sense::click())
        .column(Column::remainder().clip(true))
        .header(22.0, |mut row| {
            row.col(|ui| {
                ui.strong("Version");
            });
        })
        .body(|body| {
            body.rows(22.0, tags.len() + 1, |mut row| {
                let index = row.index();
                let tag = if index == canary_row {
                    None
                } else {
                    Some(&tags[index - usize::from(index > canary_row)])
                };
                row.set_selected(match selected.as_ref() {
                    Some(Download::Tagged(selected)) => tag == Some(selected),
                    Some(Download::Canary(_)) => tag.is_none(),
                    None => false,
                });
                row.col(|ui| match tag {
                    Some(tag) => version_cell(ui, version_label(tag), tag),
                    None => {
                        version_cell(ui, VersionType::Canary.label(), "Latest official shadPS4 Canary build")
                    }
                });
                let response = row.response();
                let activate =
                    can_install && (response.double_clicked() || (response.has_focus() && enter_pressed));
                if activate || response.clicked() {
                    let download = tag.cloned().map_or(Download::Canary(None), Download::Tagged);
                    if activate {
                        install = Some(download.clone());
                    }
                    selected.replace(download);
                }
            });
        });
    install
}

fn version_table<'a>(ui: &'a mut egui::Ui, id: &str) -> TableBuilder<'a> {
    TableBuilder::new(ui)
        .id_salt(id)
        .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
        .auto_shrink(false)
}

fn version_cell(ui: &mut egui::Ui, label: &str, hover: &str) {
    ui.add(egui::Label::new(label).truncate().selectable(false))
        .on_hover_text(hover);
}

fn full_width_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    ui.add_sized([ui.available_width(), 24.0], egui::Button::new(text))
}
