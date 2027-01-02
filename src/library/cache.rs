use crate::config::storage::user_directory;
use crate::library::compatibility::{self, Compatibility};
use crate::library::title::Title;
use rusqlite::{Connection, params};
use std::collections::HashSet;
use std::io::Cursor;
use std::path::Path;

pub struct Db {
    conn: Connection,
}

#[derive(Default, Debug)]
pub struct LoadedTitle {
    pub title: Title,
    pub icon: Option<std::sync::Arc<[u8]>>, // Only used when loading the icon at the launcher
    pub background: Option<std::sync::Arc<[u8]>>, // Only used when you click on a row
    pub compatibility: Compatibility,
    pub playtime: Option<String>,
    pub has_custom_config: bool,
}

#[derive(Default, Debug)]
pub struct LoadedTitles {
    pub loaded_titles: Vec<LoadedTitle>,
    pub load_ms: u128,
}

impl LoadedTitles {
    pub fn load() -> Self {
        Self::try_load().unwrap_or_else(|error| {
            eprintln!("Failed to load cached titles: {error}");
            Self::default()
        })
    }

    pub fn try_load() -> std::io::Result<Self> {
        let start = std::time::Instant::now();
        let db = Db::connect()?;
        db.create_tables().map_err(std::io::Error::other)?;
        let mut titles = db.load_titles().map_err(std::io::Error::other)?;
        let reports = compatibility::load_local().unwrap_or_else(|error| {
            eprintln!("Failed to load local compatibility: {error}");
            compatibility::Reports::new()
        });
        compatibility::apply(&mut titles, &reports);

        Ok(Self {
            loaded_titles: titles,
            load_ms: start.elapsed().as_millis(),
        })
    }
}

impl Db {
    pub fn connect() -> std::io::Result<Self> {
        let path = user_directory()?.join("cache.db");
        let connection = Connection::open(path).map_err(std::io::Error::other)?;

        Ok(Self { conn: connection })
    }

    pub fn load_titles(&self) -> rusqlite::Result<Vec<LoadedTitle>> {
        let mut statement = self.conn.prepare(
            "SELECT serial, parent_dir, name, publisher_id, version, fw, app_type, category,
                    app_path, patch_path, icon, supports_vr, supports_neo, playtime
                 FROM titles
                 ORDER BY name COLLATE NOCASE, serial",
        )?;
        statement
            .query_map([], |row| {
                let custom_config_dir = user_directory()
                    .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?
                    .join("custom_configs");
                Ok(LoadedTitle {
                    title: Title {
                        serial: row.get(0)?,
                        parent_dir: row.get::<_, String>(1)?.into(),
                        name: row.get(2)?,
                        publisher_id: row.get(3)?,
                        version: row.get(4)?,
                        fw: row.get(5)?,
                        app_type: row.get(6)?,
                        category: row.get(7)?,
                        app_path: row.get::<_, Option<String>>(8)?.map(Into::into),
                        patch_path: row.get::<_, Option<String>>(9)?.map(Into::into),
                        supports_vr: row.get(11)?,
                        supports_neo: row.get(12)?,
                        ..Title::default()
                    },
                    icon: row.get::<_, Option<Vec<u8>>>(10)?.map(Into::into),
                    playtime: row.get(13)?,
                    has_custom_config: custom_config_dir
                        .join(format!("{}.json", row.get::<_, String>(0)?))
                        .is_file(),
                    ..LoadedTitle::default()
                })
            })?
            .collect()
    }

    pub fn update_title_paths(&self, title: &Title) -> std::io::Result<()> {
        let updated = self
            .conn
            .execute(
                "UPDATE titles SET app_path = ?1, patch_path = ?2 WHERE serial = ?3",
                params![
                    title.app_path.as_deref().map(Path::to_string_lossy),
                    title.patch_path.as_deref().map(Path::to_string_lossy),
                    title.serial,
                ],
            )
            .map_err(std::io::Error::other)?;
        if updated == 0 {
            return Err(std::io::Error::other(format!("{} is missing from the cache.", title.serial)));
        }
        Ok(())
    }

    pub fn update_title_metadata(&self, title: &Title) -> std::io::Result<()> {
        let updated = self
            .conn
            .execute(
                "UPDATE titles SET name = ?1, publisher_id = ?2, version = ?3, fw = ?4,
                app_type = ?5, category = ?6, supports_vr = ?7, supports_neo = ?8 WHERE serial = ?9",
                params![
                    title.name,
                    title.publisher_id,
                    title.version,
                    title.fw,
                    title.app_type,
                    title.category,
                    title.supports_vr,
                    title.supports_neo,
                    title.serial,
                ],
            )
            .map_err(std::io::Error::other)?;
        if updated == 0 {
            return Err(std::io::Error::other(format!("{} is missing from the cache.", title.serial)));
        }
        Ok(())
    }

    pub fn save_titles(&mut self, titles: &[Title]) -> rusqlite::Result<()> {
        self.save_titles_with_progress(titles, |_, _| {})
    }

    pub fn save_titles_with_progress(
        &mut self,
        titles: &[Title],
        mut progress: impl FnMut(usize, usize),
    ) -> rusqlite::Result<()> {
        progress(0, titles.len());
        let transaction = self.conn.transaction()?;
        {
            let mut statement = transaction.prepare(
                "INSERT INTO Titles(serial, parent_dir, NAME, publisher_id, VERSION, fw, app_type, category, app_path, patch_path, icon, background, supports_vr, supports_neo)
                     VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
                     ON Conflict(serial) do UPDATE SET
                      parent_dir = excluded.parent_dir,
                      NAME = excluded.NAME,
                      publisher_id = excluded.publisher_id,
                      VERSION = excluded.VERSION,
                      fw = excluded.fw,
                      app_type = excluded.app_type,
                      category = excluded.category,
                      app_path = excluded.app_path,
                      patch_path = excluded.patch_path,
                      icon = excluded.icon,
                      background = excluded.background,
                      supports_vr = excluded.supports_vr,
                      supports_neo = excluded.supports_neo",
            )?;

            for (index, title) in titles.iter().enumerate() {
                let icon = read_artwork(title.icon_path.as_deref(), 128, 128);
                let background = read_artwork(title.background_path.as_deref(), 1280, 720);
                statement.execute(params![
                    title.serial,
                    title.parent_dir.to_string_lossy(),
                    title.name,
                    title.publisher_id,
                    title.version,
                    title.fw,
                    title.app_type,
                    title.category,
                    title.app_path.as_deref().map(|path| path.to_string_lossy()),
                    title.patch_path.as_deref().map(|path| path.to_string_lossy()),
                    icon,
                    background,
                    title.supports_vr,
                    title.supports_neo,
                ])?;
                progress(index + 1, titles.len());
            }
        }

        let scanned_serials: HashSet<_> = titles.iter().map(|title| title.serial.as_str()).collect();
        let cached_serials = {
            let mut statement = transaction.prepare("SELECT serial FROM titles")?;
            statement
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        {
            let mut delete = transaction.prepare("DELETE FROM titles WHERE serial = ?1")?;
            for serial in cached_serials {
                if !scanned_serials.contains(serial.as_str()) {
                    delete.execute([serial])?;
                }
            }
        }

        transaction.commit()
    }

    pub fn create_tables(&self) -> rusqlite::Result<()> {
        self.conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS titles
                  (
                     serial          TEXT PRIMARY KEY,
                     parent_dir      TEXT NOT NULL,
                     name            TEXT NOT NULL,
                     publisher_id    TEXT NOT NULL,
                     version         TEXT NOT NULL,
                     fw              INTEGER NOT NULL,
                     app_type        INTEGER,
                     category        TEXT NOT NULL,
                     app_path        TEXT,
                     patch_path      TEXT,
                     icon            BLOB,
                     background      BLOB,
                     supports_vr     INTEGER NOT NULL,
                     supports_neo    INTEGER NOT NULL,
                     playtime        TEXT DEFAULT ''
                  );",
        )
    }

    // We load the background dynamically from the cache. Backgrounds are quite large, so loading everything in memory would take around 300MB of RAM
    // Furtehrmore, backgrounds are loaded once at a time, when you click on a row. Icons in contrast are loaded all at once in the table
    pub fn load_background(&self, serial: &str) -> rusqlite::Result<Option<Vec<u8>>> {
        self.conn
            .query_row("SELECT background FROM titles WHERE serial = ?1", params![serial], |row| row.get(0))
    }
}

fn read_artwork(path: Option<&Path>, width: u32, height: u32) -> Option<Vec<u8>> {
    let path = path?;

    let result = (|| -> Result<Vec<u8>, Box<dyn std::error::Error>> {
        let bytes = super::zar::read(path)?;
        let image = image::load_from_memory(&bytes)?;
        let resized = image.thumbnail(width, height);

        let mut output = Cursor::new(Vec::new());
        resized.write_to(&mut output, image::ImageFormat::Png)?;
        Ok(output.into_inner())
    })();

    match result {
        Ok(bytes) => Some(bytes),
        Err(error) => {
            eprintln!("Failed to cache artwork {}: {error}", path.display());
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_and_metadata_updates_preserve_artwork_playtime_and_other_titles()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut db = Db {
            conn: Connection::open_in_memory()?,
        };
        db.create_tables()?;
        let mut game = Title {
            serial: "GAME".into(),
            app_path: Some("Game".into()),
            patch_path: Some("Game-patch".into()),
            ..Default::default()
        };
        let other = Title {
            serial: "OTHER".into(),
            app_path: Some("Other".into()),
            ..Default::default()
        };
        assert!(db.update_title_paths(&game).is_err());
        db.save_titles(&[game.clone(), other.clone()])?;
        db.conn.execute(
            "UPDATE titles SET icon = X'01', background = X'02', playtime = '42' WHERE serial = 'GAME'",
            [],
        )?;

        game.app_path = Some("Game.zar".into());
        game.patch_path = Some("Game-patch.zar".into());
        db.update_title_paths(&game)?;
        game.name = "Edited".into();
        game.supports_vr = true;
        game.version = "02.00".into();
        db.update_title_metadata(&game)?;

        let mut loaded = db.load_titles()?;
        loaded.sort_by(|a, b| a.title.serial.cmp(&b.title.serial));
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].title.name, "Edited");
        assert_eq!(loaded[0].title.version, "02.00");
        assert!(loaded[0].title.supports_vr);
        assert!(loaded[1].title.name.is_empty());
        assert_eq!(loaded[0].title.app_path, game.app_path);
        assert_eq!(loaded[0].title.patch_path, game.patch_path);
        assert_eq!(loaded[0].icon.as_deref(), Some([1].as_slice()));
        assert_eq!(db.load_background("GAME")?, Some(vec![2]));
        assert_eq!(loaded[0].playtime.as_deref(), Some("42"));
        assert_eq!(loaded[1].title.app_path, other.app_path);
        assert_eq!(loaded[1].title.patch_path, None);
        Ok(())
    }
}
