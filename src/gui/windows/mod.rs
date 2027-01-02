pub mod about;
mod changelog;
pub mod compatibility_report;
pub mod controllers;
pub mod crypto_key_manager;
pub mod file;
pub mod manage;
pub mod progress;
pub mod settings;
pub mod sfo_viewer;
pub mod title_updates;
pub mod update;
pub mod version_manager;
pub mod zar;

pub(super) fn format_elapsed(duration: std::time::Duration) -> String {
    let seconds = duration.as_secs();
    format!(
        "{:02}:{:02}:{:02}.{}",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60,
        duration.subsec_millis() / 100
    )
}
