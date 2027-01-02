use crate::sfo::internal::data_table::SfoDataTable;
use crate::sfo::parse_param::attribute::{supports_neo, supports_vr};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Default)]
pub struct Title {
    pub parent_dir: PathBuf,
    pub icon_path: Option<PathBuf>,
    pub background_path: Option<PathBuf>,
    pub name: String,
    pub serial: String,
    pub publisher_id: String,
    pub version: String,
    pub fw: u32,
    pub app_type: Option<u32>,
    pub category: String,
    pub app_path: Option<PathBuf>,
    pub patch_path: Option<PathBuf>,
    pub supports_vr: bool,
    pub supports_neo: bool,
}

impl Title {
    // Both scanning and editing use patch metadata when a patch is installed.
    pub fn apply_sfo(&mut self, data: &SfoDataTable, is_patch: bool) -> bool {
        if !is_patch && self.patch_path.is_some() {
            return false;
        }
        let attribute = data.find_integer("ATTRIBUTE").unwrap_or_default().to_le_bytes();
        self.name = data.find_string("TITLE").unwrap_or_default();
        self.publisher_id = data.find_string("CONTENT_ID").unwrap_or_default();
        self.version = data.find_string("APP_VER").unwrap_or_default();
        self.fw = data.find_integer("SYSTEM_VER").unwrap_or_default();
        self.app_type = data.find_integer("APP_TYPE");
        self.category = data.find_string("CATEGORY").unwrap_or_default();
        self.supports_vr = supports_vr(attribute);
        self.supports_neo = supports_neo(attribute);
        true
    }
}

pub fn existing_file(path: PathBuf) -> Option<PathBuf> {
    super::zar::exists(&path).then_some(path)
}

pub fn find_icon(game_dir: &Path) -> Option<PathBuf> {
    ["icon0.png", "icon1.png"]
        .into_iter()
        .find_map(|name| existing_file(game_dir.join("sce_sys").join(name)))
}

pub fn find_background(game_dir: &Path) -> Option<PathBuf> {
    ["pic0.png", "pic1.png"]
        .into_iter()
        .find_map(|name| existing_file(game_dir.join("sce_sys").join(name)))
}
