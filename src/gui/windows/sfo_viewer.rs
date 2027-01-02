use crate::library::cache::{Db, LoadedTitles};
use crate::library::title::Title;
use crate::library::zar;
use crate::sfo::internal::data_table::{SfoDataParam, SfoDataTable, SfoValue};
use crate::sfo::parse_param::{app_type, attribute, attribute2, category};
use crate::sfo::reader::parse_sfo;
use crate::sfo::writer::write_sfo;
use eframe::egui;
use egui_extras::{Column, TableBuilder};
use std::io;
use std::path::{Path, PathBuf};

#[derive(Default)]
pub struct SfoViewer {
    serial: String,
    current: Option<Page>,
}

struct Page {
    patch: bool,
    path: PathBuf,
    document: io::Result<Document>,
    error: Option<String>,
}

struct Document {
    original: SfoDataTable,
    values: Vec<String>,
    read_only: Option<&'static str>,
}

impl SfoViewer {
    pub fn open(&mut self, title: &Title) {
        self.serial.clone_from(&title.serial);
        self.current = title
            .app_path
            .as_deref()
            .map(|root| Page::load(root, false))
            .or_else(|| title.patch_path.as_deref().map(|root| Page::load(root, true)));
    }

    pub fn show(&mut self, ctx: &egui::Context, titles: &mut LoadedTitles) -> bool {
        let Some(page) = &mut self.current else {
            return false;
        };
        let Some(loaded) = titles
            .loaded_titles
            .iter_mut()
            .find(|t| t.title.serial == self.serial)
        else {
            self.current = None;
            return false;
        };
        let title = &mut loaded.title;
        let mut changed = false;
        let dialog = egui::Modal::new(egui::Id::unique("sfo_viewer")).show(ctx, |ui| {
            ui.set_width((ctx.content_rect().width() - 48.0).clamp(320.0, 1000.0));
            ui.horizontal(|ui| {
                ui.heading("SFO Viewer");
                ui.add(egui::Label::new(format!("{} - {}", title.serial, title.name)).truncate());
            });
            ui.horizontal(|ui| {
                let dirty = page.dirty();
                for (label, patch, path) in [
                    ("App", false, &title.app_path),
                    ("Patch", true, &title.patch_path),
                ] {
                    if let Some(root) = path {
                        let tab = egui::Button::selectable(page.patch == patch, label);
                        if ui
                            .add_enabled(!dirty, tab)
                            .on_disabled_hover_text("Save or discard changes before switching files.")
                            .clicked()
                            && page.patch != patch
                        {
                            *page = Page::load(root, patch);
                        }
                    }
                }
                let path = page.path.display().to_string();
                ui.add(egui::Label::new(&path).truncate()).on_hover_text(path);
            });

            match &mut page.document {
                Ok(document) => {
                    let edited = ui
                        .scope(|ui| {
                            *ui.visuals_mut() = egui::Visuals::dark();
                            egui::Frame::group(ui.style())
                                .fill(ui.visuals().extreme_bg_color)
                                .show(ui, |ui| document.table(ui, &page.path))
                                .inner
                        })
                        .inner;
                    if edited {
                        page.error = None;
                    }
                    if let Some(reason) = document.read_only {
                        ui.label(reason);
                    }
                }
                Err(error) => {
                    ui.colored_label(ui.visuals().error_fg_color, format!("Could not open SFO. {error}"));
                }
            }
            if let Some(error) = &page.error {
                ui.colored_label(ui.visuals().error_fg_color, error);
            }
            let dirty = page.dirty();
            ui.horizontal(|ui| {
                if dirty {
                    ui.strong("Unsaved changes");
                } else if !page.patch && title.patch_path.is_some() {
                    ui.weak("The library displays patch metadata.");
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add_enabled(!dirty, egui::Button::new("Close"))
                        .on_disabled_hover_text("Save or discard changes before closing.")
                        .clicked()
                    {
                        ui.close();
                    }
                    if ui.add_enabled(dirty, egui::Button::new("Discard")).clicked()
                        && let Ok(document) = &mut page.document
                    {
                        document.discard();
                        page.error = None;
                    }
                    if ui.add_enabled(dirty, egui::Button::new("Save")).clicked() {
                        changed = page.save(title);
                    }
                });
            });
        });
        if dialog.should_close() && !page.dirty() {
            self.current = None;
        }
        changed
    }
}

impl Page {
    fn load(root: &Path, patch: bool) -> Self {
        let path = root.join("sce_sys").join("param.sfo");
        let document = Document::load(&path, zar::is_archive(root));
        Self {
            patch,
            path,
            document,
            error: None,
        }
    }

    fn dirty(&self) -> bool {
        self.document.as_ref().is_ok_and(Document::dirty)
    }

    fn save(&mut self, title: &mut Title) -> bool {
        let Ok(document) = &mut self.document else {
            return false;
        };
        if let Err(error) = document.save(&self.path) {
            self.error = Some(error.to_string());
            return false;
        }
        self.error = None;
        let changed = title.apply_sfo(&document.original, self.patch);
        if changed && let Err(error) = Db::connect().and_then(|db| db.update_title_metadata(title)) {
            self.error = Some(format!("SFO saved. Refresh titles to repair the cache. {error}"));
        }
        changed
    }
}

impl Document {
    fn load(path: &Path, archived: bool) -> io::Result<Self> {
        let original = parse_sfo(&zar::read(path)?)?.data_table;
        let read_only = if archived {
            Some("Read-only. Uncompress the ZAR archive to edit this SFO.")
        } else if path.metadata()?.permissions().readonly() {
            Some("This SFO file is read-only.")
        } else {
            None
        };
        let values = original.params.iter().map(display_value).collect();
        Ok(Self {
            original,
            values,
            read_only,
        })
    }

    fn dirty(&self) -> bool {
        self.original
            .params
            .iter()
            .zip(&self.values)
            .any(|(param, text)| modified(param, text))
    }

    fn discard(&mut self) {
        self.values = self.original.params.iter().map(display_value).collect();
    }

    fn save(&mut self, path: &Path) -> io::Result<()> {
        if let Some(reason) = self.read_only {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, reason));
        }
        let mut edited = self.original.clone();
        for (param, text) in edited.params.iter_mut().zip(&self.values) {
            if !modified(param, text) {
                continue;
            }
            match &mut param.data {
                SfoValue::Utf8(value) => value.clone_from(text),
                SfoValue::Integer(value) => {
                    *value = integer(text).ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::InvalidInput,
                            format!(
                                "{} requires an unsigned 32-bit integer in decimal or 0x hexadecimal.",
                                param.key
                            ),
                        )
                    })?;
                }
                SfoValue::Raw(_) => continue,
            }
        }
        write_sfo(path, &self.original, &edited)?;
        self.original = edited;
        self.discard();
        Ok(())
    }

    fn table(&mut self, ui: &mut egui::Ui, path: &Path) -> bool {
        let mut changed = false;
        let ctx = ui.ctx().clone();
        let font = egui::TextStyle::Body.resolve(ui.style());
        let color = ui.visuals().text_color();
        let height = (ctx.content_rect().height() - 220.0).clamp(100.0, 540.0);
        let width = ui.available_width();
        TableBuilder::new(ui)
            .id_salt(path)
            .striped(true)
            .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
            .min_scrolled_height(height)
            .max_scroll_height(height)
            .column(Column::exact(width * 0.21))
            .column(Column::exact(62.0))
            .column(Column::exact(width * 0.32))
            .column(Column::remainder().clip(true))
            .header(24.0, |mut header| {
                for label in ["Key", "Type", "Value", "Description"] {
                    header.col(|ui| {
                        ui.strong(label);
                    });
                }
            })
            .body(|mut body| {
                let wrap = body.widths()[3].max(1.0);
                for (index, (param, text)) in self.original.params.iter().zip(&mut self.values).enumerate() {
                    let description = description(&param.key, text);
                    let galley = (!description.is_empty())
                        .then(|| ctx.fonts_mut(|f| f.layout(description, font.clone(), color, wrap)));
                    let height = galley.as_ref().map_or(24.0, |g| g.size().y.max(24.0));
                    body.row(height, |mut row| {
                        row.set_selected(modified(param, text));
                        row.col(|ui| {
                            ui.add(egui::Label::new(egui::RichText::new(&param.key).monospace()).truncate())
                                .on_hover_text(&param.key);
                        });
                        row.col(|ui| {
                            let kind = match param.data {
                                SfoValue::Utf8(_) => "UTF-8",
                                SfoValue::Integer(_) => "UInt32",
                                SfoValue::Raw(_) => "Raw",
                            };
                            ui.label(kind).on_hover_text(format!("0x{:04X}", param.param_fmt));
                        });
                        row.col(|ui| {
                            if self.read_only.is_none() && editable(param) {
                                let response = ui.add(
                                    egui::TextEdit::singleline(text)
                                        .id_salt((path, index))
                                        .desired_width(f32::INFINITY),
                                );
                                changed |= response.changed();
                                if matches!(param.data, SfoValue::Integer(_)) {
                                    response.on_hover_text(
                                        "Enter a decimal number or hexadecimal with a 0x prefix.",
                                    );
                                } else {
                                    response.on_hover_text(text.as_str());
                                }
                            } else {
                                ui.add(egui::Label::new(text.as_str()).truncate())
                                    .on_hover_text(text.as_str());
                            }
                        });
                        row.col(|ui| {
                            if let Some(galley) = galley {
                                ui.label(galley);
                            }
                        });
                    });
                }
            });
        changed
    }
}

fn editable(param: &SfoDataParam) -> bool {
    !matches!(param.key.as_str(), "TITLE_ID" | "CONTENT_ID") && matches!(param.param_fmt, 0x0204 | 0x0404)
}

fn modified(param: &SfoDataParam, text: &str) -> bool {
    editable(param)
        && match &param.data {
            SfoValue::Utf8(value) => value != text,
            SfoValue::Integer(_) => display_value(param) != text,
            SfoValue::Raw(_) => false,
        }
}

fn display_value(param: &SfoDataParam) -> String {
    match &param.data {
        SfoValue::Utf8(value) => value.clone(),
        SfoValue::Integer(value)
            if matches!(param.key.as_str(), "ATTRIBUTE" | "ATTRIBUTE2" | "SYSTEM_VER") =>
        {
            format!("0x{value:08X}")
        }
        value => format!("{value:?}"),
    }
}

fn integer(text: &str) -> Option<u32> {
    let text = text.trim();
    match text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        Some(hex) => u32::from_str_radix(hex, 16).ok(),
        None => text.parse().ok(),
    }
}

fn description(key: &str, text: &str) -> String {
    let bytes = || integer(text).map(u32::to_le_bytes);
    let lines = match key {
        "CATEGORY" => category::description(text),
        "APP_TYPE" => bytes().map(app_type::description).unwrap_or_default(),
        "ATTRIBUTE" => bytes().map(attribute::description).unwrap_or_default(),
        "ATTRIBUTE2" => bytes().map(attribute2::description).unwrap_or_default(),
        _ => Vec::new(),
    };
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn fixture(root: &Path) -> io::Result<PathBuf> {
        let mut bytes = b"\0PSF\x01\x01\0\0".to_vec();
        let entries = [
            (0u16, 0x0204u16, 5u32, 12u32, 0u32),
            (6, 0x0404, 4, 4, 12),
            (16, 0x0204, 5, 8, 16),
            (25, 0x0004, 4, 4, 24),
            (33, 0x9999, 2, 4, 28),
        ];
        for value in [100u32, 140, 5] {
            bytes.extend(value.to_le_bytes());
        }
        for (key, format, len, max, offset) in entries {
            bytes.extend(key.to_le_bytes());
            bytes.extend(format.to_le_bytes());
            for value in [len, max, offset] {
                bytes.extend(value.to_le_bytes());
            }
        }
        bytes.extend(b"TITLE\0ATTRIBUTE\0TITLE_ID\0SPECIAL\0RAW\0\0\0\0");
        bytes.extend(b"Game\0.......\0\x40\0\0TEST\0...full\xff\xfe..");
        fs::create_dir_all(root.join("sce_sys"))?;
        let path = root.join("sce_sys/param.sfo");
        fs::write(&path, bytes)?;
        Ok(path)
    }

    #[test]
    fn saves_only_the_selected_file_and_preserves_unedited_bytes() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let app = temp.path().join("Game");
        let patch = temp.path().join("Game-patch");
        let app_path = fixture(&app)?;
        let patch_path = fixture(&patch)?;
        let before = fs::read(&app_path)?;
        let mut title = Title {
            app_path: Some(app.clone()),
            patch_path: Some(patch.clone()),
            ..Title::default()
        };
        let mut viewer = SfoViewer::default();
        viewer.open(&title);
        let page = viewer.current.as_mut().unwrap();
        assert_eq!(page.path, app_path);
        let doc = page.document.as_mut().unwrap();
        doc.values[0] = "New name".into();
        doc.values[1] = "0X00804000".into();
        assert!(doc.dirty());
        doc.save(&page.path)?;
        assert!(!doc.dirty());
        let saved = fs::read(&app_path)?;
        let data = parse_sfo(&saved)?.data_table;
        assert_eq!(data.find_string("TITLE").as_deref(), Some("New name"));
        assert_eq!(data.find_integer("ATTRIBUTE"), Some(0x0080_4000));
        assert_eq!(saved[156..], before[156..]);
        assert_eq!(fs::read(&patch_path)?, before);
        assert!(!title.apply_sfo(&data, false));
        title.app_path = None;
        viewer.open(&title);
        let page = viewer.current.unwrap();
        assert!(page.patch);
        assert_eq!(page.path, patch_path);
        let mut doc = page.document?;
        doc.values[0] = "Patch".into();
        doc.values[1] = "8388608".into();
        doc.save(&page.path)?;
        let data = parse_sfo(&fs::read(patch_path)?)?.data_table;
        assert!(title.apply_sfo(&data, true));
        assert_eq!(title.name, "Patch");
        assert!(title.supports_neo && !title.supports_vr);
        assert_eq!(fs::read(app_path)?, saved);
        Ok(())
    }

    #[test]
    fn invalid_or_stale_edits_never_overwrite_the_file() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let path = fixture(temp.path())?;
        let mut doc = Document::load(&path, false)?;
        let before = fs::read(&path)?;
        assert!(doc.original.params[2..].iter().all(|p| !editable(p)));
        for (index, value) in [(0, "123456789012"), (0, "a\0b"), (1, "4294967296"), (1, "0xGG")] {
            doc.values[index] = value.into();
            assert!(doc.save(&path).is_err());
            assert!(doc.dirty());
            doc.discard();
            assert!(!doc.dirty());
            assert_eq!(fs::read(&path)?, before);
        }
        let mut external = before;
        external[140] = b'N';
        fs::write(&path, &external)?;
        doc.values[1] = "1".into();
        assert!(doc.save(&path).is_err());
        assert_eq!(fs::read(path)?, external);
        Ok(())
    }

    #[test]
    fn archived_sfo_is_viewable_but_read_only() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("Game");
        fixture(&root)?;
        let files =
            zar::convert(&[root], zar::Action::Compress, &zar::Cancellation::default(), |_, _, _| {})?;
        let page = Page::load(&files[0].destination, false);
        let mut document = page.document?;
        assert_eq!(document.values[0], "Game");
        assert!(document.read_only.is_some());
        document.values[0] = "Edited".into();
        assert_eq!(document.save(&page.path).unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        Ok(())
    }

    #[test]
    fn descriptions_follow_the_edited_values() {
        assert_eq!(description("APP_TYPE", "3"), "Demo App");
        assert_eq!(description("CATEGORY", "gp"), "Game Application Patch");
        assert_eq!(description("ATTRIBUTE", "0x00804000").lines().count(), 2);
        assert!(description("ATTRIBUTE2", "2").contains("Video Recording"));
        assert!(description("ATTRIBUTE", "0x").is_empty());
    }

    #[test]
    fn viewer_switches_tabs_and_protects_unsaved_edits() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let app = temp.path().join("Game");
        let patch = temp.path().join("Game-patch");
        fixture(&app)?;
        fixture(&patch)?;
        let mut titles = LoadedTitles::default();
        titles.loaded_titles.push(crate::library::cache::LoadedTitle {
            title: Title {
                serial: "TEST".into(),
                app_path: Some(app),
                patch_path: Some(patch),
                ..Default::default()
            },
            ..Default::default()
        });
        let mut viewer = SfoViewer::default();
        viewer.open(&titles.loaded_titles[0].title);
        let ctx = egui::Context::default();
        ctx.set_visuals(egui::Visuals::light());
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(640.0, 400.0));
        let mut frame = |viewer: &mut SfoViewer, events| {
            let input = egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            };
            let output = ctx.run_pass(input, |ctx| {
                viewer.show(ctx, &mut titles);
            });
            let labels = output
                .shapes
                .iter()
                .filter_map(|s| match &s.shape {
                    egui::Shape::Text(t) => Some((t.galley.text().to_owned(), t.pos + t.galley.size() / 2.0)),
                    _ => None,
                })
                .collect::<std::collections::HashMap<_, _>>();
            output.drop_without_applying_deltas();
            labels
        };
        for _ in 0..3 {
            frame(&mut viewer, vec![]);
        }
        let labels = frame(&mut viewer, vec![]);
        assert!(labels.contains_key("This Application supports PlayStation VR"));
        let mut click = |viewer: &mut SfoViewer, label: &str, input: Option<&str>| {
            let pos = labels[label];
            assert!(screen.contains(pos));
            frame(viewer, vec![egui::Event::PointerMoved(pos)]);
            for pressed in [true, false] {
                frame(
                    viewer,
                    vec![
                        egui::Event::PointerMoved(pos),
                        egui::Event::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                );
            }
            if let Some(text) = input {
                frame(viewer, vec![egui::Event::Text(text.into())]);
            }
        };
        click(&mut viewer, "Patch", None);
        assert!(viewer.current.as_ref().unwrap().patch);
        click(&mut viewer, "Game", Some("Draft"));
        assert!(viewer.current.as_ref().unwrap().dirty());
        click(&mut viewer, "App", None);
        click(&mut viewer, "Close", None);
        assert!(viewer.current.as_ref().unwrap().patch);
        click(&mut viewer, "Discard", None);
        assert!(!viewer.current.as_ref().unwrap().dirty());
        click(&mut viewer, "Close", None);
        assert!(viewer.current.is_none());
        Ok(())
    }
}
