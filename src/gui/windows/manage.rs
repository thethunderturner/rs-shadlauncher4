use crate::app::State;
use crate::config::users::{UNASSIGNED_PORT, User, Users};
use eframe::egui;
use egui_extras::{Column, TableBuilder};

const COLORS: [(u8, &str, egui::Color32); 4] = [
    (1, "Blue", egui::Color32::from_rgb(55, 120, 235)),
    (2, "Red", egui::Color32::from_rgb(225, 65, 65)),
    (3, "Green", egui::Color32::from_rgb(55, 180, 95)),
    (4, "Pink", egui::Color32::from_rgb(240, 110, 175)),
];

#[derive(Default)]
pub struct ManageWindow {
    pub open: bool,
    selected_user: Option<u32>,
    editor: Option<Editor>,
    error: Option<String>,
}

enum Editor {
    Create {
        name: String,
        is_shadnet_account: bool,
        shadnet: Shadnet,
    },
    Delete {
        index: usize,
    },
    Rename {
        index: usize,
        name: String,
    },
    Shadnet {
        index: usize,
        settings: Shadnet,
    },
}

#[derive(Default)]
struct Shadnet {
    npid: String,
    password: String,
    show_password: bool,
    enabled: bool,
}

impl Shadnet {
    fn show(&mut self, ui: &mut egui::Ui) {
        egui::Grid::new("shadnet_fields").show(ui, |ui| {
            ui.label("Account ID (NpID):");
            ui.text_edit_singleline(&mut self.npid);
            ui.end_row();
            ui.label("Password:");
            ui.horizontal(|ui| {
                ui.add(egui::TextEdit::singleline(&mut self.password).password(!self.show_password));
                if ui
                    .button(if self.show_password { "Hide" } else { "Show" })
                    .clicked()
                {
                    self.show_password = !self.show_password;
                }
            });
            ui.end_row();
        });
        ui.checkbox(&mut self.enabled, "Enable shadNet for this user");
    }

    fn valid(&self) -> bool {
        !self.enabled || (!self.npid.trim().is_empty() && !self.password.is_empty())
    }

    fn apply(&self, user: &mut User) {
        user.set_shadnet(self.enabled, self.npid.trim(), &self.password);
    }
}

impl ManageWindow {
    pub fn show(&mut self, ui: &mut egui::Ui, state: &mut State) {
        let mut open = self.open;
        egui::Window::new("Manage Users")
            .open(&mut open)
            .default_width(530.0)
            .collapsible(false)
            .show(ui.ctx(), |ui| {
                if let Some(users) = &mut state.users {
                    ui.add_enabled_ui(self.editor.is_none(), |ui| {
                        self.show_table(ui, users);
                        ui.separator();
                        ui.horizontal(|ui| {
                            if ui.button("Create User").clicked() {
                                self.error = None;
                                self.editor = Some(Editor::Create {
                                    name: String::new(),
                                    is_shadnet_account: false,
                                    shadnet: Shadnet::default(),
                                });
                            }
                            if ui.button("Close").clicked() {
                                ui.close_kind(egui::UiKind::Window);
                            }
                        });
                    });
                } else {
                    if let Some(error) = &state.users_error {
                        ui.colored_label(ui.visuals().error_fg_color, error);
                    }
                    if ui.button("Close").clicked() {
                        ui.close_kind(egui::UiKind::Window);
                    }
                }
                if self.editor.is_none()
                    && let Some(error) = &self.error
                {
                    ui.colored_label(ui.visuals().error_fg_color, error);
                }
            });
        self.open = open;
        if !open {
            self.selected_user = None;
            self.editor = None;
            self.error = None;
        } else if let Some(users) = &mut state.users {
            self.show_editor(ui.ctx(), users);
        }
    }

    fn show_table(&mut self, ui: &mut egui::Ui, users: &mut Users) {
        let mut change = None;
        ui.scope(|ui| {
            *ui.visuals_mut() = egui::Visuals::dark();
            ui.style_mut().interaction.selectable_labels = false;
            egui::Frame::group(ui.style())
                .fill(ui.visuals().extreme_bg_color)
                .show(ui, |ui| {
                    let height = ui.spacing().interact_size.y;
                    TableBuilder::new(ui)
                        .id_salt("manage_users")
                        .sense(egui::Sense::click())
                        .max_scroll_height(340.0)
                        .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
                        .column(Column::exact(62.0))
                        .column(Column::remainder().at_least(100.0).clip(true))
                        .column(Column::exact(50.0))
                        .column(Column::exact(100.0))
                        .column(Column::initial(130.0).clip(true))
                        .header(height, |mut header| {
                            for label in ["User ID", "Username", "Color", "Controller Port", "ShadNet"] {
                                header.col(|ui| {
                                    ui.strong(label);
                                });
                            }
                        })
                        .body(|body| {
                            body.rows(height, users.user.len(), |mut row| {
                                let index = row.index();
                                let user = &users.user[index];
                                row.set_selected(self.selected_user == Some(user.user_id));
                                row.col(|ui| {
                                    ui.label(user.user_id.to_string());
                                });
                                row.col(|ui| {
                                    ui.add(egui::Label::new(&user.user_name).truncate());
                                });
                                row.col(|ui| {
                                    if let Some((_, name, color)) =
                                        COLORS.iter().find(|(id, ..)| *id == user.user_color)
                                    {
                                        let (rect, response) = ui.allocate_exact_size(
                                            egui::vec2(18.0, 14.0),
                                            egui::Sense::hover(),
                                        );
                                        ui.painter().rect_filled(rect, 2.0, *color);
                                        response.on_hover_text(*name);
                                    } else {
                                        ui.label("—");
                                    }
                                });
                                row.col(|ui| {
                                    ui.label(port_label(user.player_index));
                                });
                                row.col(|ui| {
                                    if user.shadnet_enabled {
                                        let label = format!("On ({})", user.shadnet_npid);
                                        ui.add(
                                            egui::Label::new(egui::RichText::new(&label).strong()).truncate(),
                                        )
                                        .on_hover_text(label);
                                    } else {
                                        ui.label("Off");
                                    }
                                });
                                let response = row.response();
                                if response.clicked() || response.secondary_clicked() {
                                    self.selected_user = Some(user.user_id);
                                    response.ctx.request_repaint();
                                }
                                response.context_menu(|ui| {
                                    ui.menu_button("Copy", |ui| {
                                        if ui.button("Username").clicked() {
                                            ui.ctx().copy_text(user.user_name.clone());
                                            ui.close();
                                        }
                                        if user.shadnet_enabled && ui.button("NP ID").clicked() {
                                            ui.ctx().copy_text(user.shadnet_npid.clone());
                                            ui.close();
                                        }
                                    });
                                    if ui.button("Delete User").clicked() {
                                        self.error = None;
                                        self.editor = Some(Editor::Delete { index });
                                        ui.close();
                                    }
                                    if ui
                                        .add_enabled(!user.shadnet_enabled, egui::Button::new("Rename User"))
                                        .clicked()
                                    {
                                        self.error = None;
                                        self.editor = Some(Editor::Rename {
                                            index,
                                            name: user.user_name.clone(),
                                        });
                                        ui.close();
                                    }
                                    ui.menu_button("Set Color", |ui| {
                                        for (id, name, _) in COLORS {
                                            if ui.selectable_label(user.user_color == id, name).clicked() {
                                                let mut updated = users.clone();
                                                updated.user[index].user_color = id;
                                                change = Some(updated);
                                                ui.close();
                                            }
                                        }
                                    });
                                    ui.menu_button("Set Controller Port", |ui| {
                                        for port in UNASSIGNED_PORT..=4 {
                                            if ui
                                                .selectable_label(user.player_index == port, port_label(port))
                                                .clicked()
                                            {
                                                let mut updated = users.clone();
                                                updated.assign_port(index, port);
                                                change = Some(updated);
                                                ui.close();
                                            }
                                        }
                                    });
                                    if ui.button("ShadNet").clicked() {
                                        self.error = None;
                                        self.editor = Some(Editor::Shadnet {
                                            index,
                                            settings: Shadnet {
                                                npid: user.shadnet_npid.clone(),
                                                password: user.shadnet_password.clone(),
                                                enabled: user.shadnet_enabled,
                                                ..Shadnet::default()
                                            },
                                        });
                                        ui.close();
                                    }
                                });
                            });
                        });
                });
        });
        if let Some(updated) = change {
            self.save(users, updated);
        }
    }

    fn show_editor(&mut self, ctx: &egui::Context, users: &mut Users) {
        let Some(mut editor) = self.editor.take() else {
            return;
        };
        let id = (1000..=u32::MAX).find(|id| users.user.iter().all(|user| user.user_id != *id));
        let title = match &editor {
            Editor::Create { .. } => "Create User",
            Editor::Delete { .. } => "Delete User",
            Editor::Rename { .. } => "Rename User",
            Editor::Shadnet { .. } => "ShadNet",
        };
        let mut open = true;
        let mut apply = false;
        egui::Window::new(title)
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .show(ctx, |ui| {
                let valid = match &mut editor {
                    Editor::Create {
                        name,
                        is_shadnet_account,
                        shadnet,
                    } => {
                        show_name(ui, name);
                        ui.checkbox(is_shadnet_account, "This is a shadnet account");
                        ui.group(|ui| {
                            ui.add_enabled_ui(*is_shadnet_account, |ui| shadnet.show(ui));
                        });
                        !name.trim().is_empty() && (!*is_shadnet_account || shadnet.valid()) && id.is_some()
                    }
                    Editor::Delete { index } => {
                        let user = &users.user[*index];
                        ui.label(format!("Delete {} (user {})?", user.user_name, user.user_id));
                        true
                    }
                    Editor::Rename { name, .. } => {
                        show_name(ui, name);
                        !name.trim().is_empty()
                    }
                    Editor::Shadnet { settings, .. } => {
                        settings.show(ui);
                        settings.valid()
                    }
                };
                if let Some(error) = &self.error {
                    ui.colored_label(ui.visuals().error_fg_color, error);
                }
                ui.horizontal(|ui| {
                    let action = if matches!(editor, Editor::Delete { .. }) {
                        "Delete"
                    } else {
                        "Save"
                    };
                    apply = ui.add_enabled(valid, egui::Button::new(action)).clicked();
                    if ui.button("Cancel").clicked() {
                        ui.close_kind(egui::UiKind::Window);
                    }
                });
            });
        if apply {
            let mut updated = users.clone();
            match &editor {
                Editor::Create {
                    name,
                    is_shadnet_account,
                    shadnet,
                } => {
                    let mut user = User::default();
                    user.user_id = id.unwrap();
                    user.player_index = users.first_free_port();
                    if user.player_index != UNASSIGNED_PORT {
                        user.user_color = user.player_index;
                    }
                    user.user_name = name.trim().to_owned();
                    if *is_shadnet_account {
                        shadnet.apply(&mut user);
                    }
                    updated.user.push(user);
                }
                Editor::Delete { index } => {
                    updated.user.remove(*index);
                }
                Editor::Rename { index, name } => {
                    updated.user[*index].user_name = name.trim().to_owned();
                }
                Editor::Shadnet { index, settings } => settings.apply(&mut updated.user[*index]),
            }
            open = !self.save(users, updated);
        }
        if open {
            self.editor = Some(editor);
        } else {
            self.error = None;
        }
    }

    fn save(&mut self, users: &mut Users, updated: Users) -> bool {
        match updated.save() {
            Ok(()) => {
                self.selected_user = self
                    .selected_user
                    .filter(|id| updated.user.iter().any(|user| user.user_id == *id));
                *users = updated;
                self.error = None;
                true
            }
            Err(error) => {
                self.error = Some(format!("Could not save users.json: {error}"));
                false
            }
        }
    }
}

fn port_label(port: u8) -> String {
    if port == UNASSIGNED_PORT {
        "-".to_owned()
    } else {
        port.to_string()
    }
}

fn show_name(ui: &mut egui::Ui, name: &mut String) {
    ui.horizontal(|ui| {
        ui.label("Username:");
        ui.text_edit_singleline(name);
    });
}
