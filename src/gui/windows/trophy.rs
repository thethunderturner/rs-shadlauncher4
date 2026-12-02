use crate::library::title::Title;
use aes::Aes128;
use aes::cipher::{
    BlockCipherEncrypt, BlockModeDecrypt, KeyInit, KeyIvInit, array::Array, block_padding::NoPadding,
};
use eframe::egui;
use egui_extras::{Column, TableBuilder};
use std::collections::BTreeMap;
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, Read};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, TryRecvError};

const TRP_MAGIC: u32 = 0xDCA2_4D00;
const HEADER_SIZE: usize = 96;
const ENTRY_SIZE: usize = 64;
const ENCRYPTED_XML: u32 = 3;

// Read: <https://www.psdevwiki.com/ps4/Trophy00.trp>.
#[derive(Debug)]
pub struct Trophy {
    pub magic: u32,
    pub version: u32,
    pub file_size: u64,
    pub entry_count: u32,
    pub entry_size: u32,
    pub dev_flag: u32,
    pub digest: [u8; 20],
    pub key_index: u32,
    pub padding: [u8; 44],
}

#[derive(Debug)]
pub struct TrophyEntry {
    pub name: [u8; 32],
    pub offset: u64,
    pub length: u64,
    pub flags: u32,
    pub padding: [u8; 12],
}

pub struct TrophyArchive<'a> {
    pub header: Trophy,
    pub entries: Vec<TrophyEntry>,
    bytes: &'a [u8],
}

impl<'a> TrophyArchive<'a> {
    pub fn read(bytes: &'a [u8]) -> io::Result<Self> {
        let mut reader = bytes;
        let header = Trophy {
            magic: read_u32(&mut reader)?,
            version: read_u32(&mut reader)?,
            file_size: read_u64(&mut reader)?,
            entry_count: read_u32(&mut reader)?,
            entry_size: read_u32(&mut reader)?,
            dev_flag: read_u32(&mut reader)?,
            digest: read_bytes(&mut reader)?,
            key_index: read_u32(&mut reader)?,
            padding: read_bytes(&mut reader)?,
        };
        if header.magic != TRP_MAGIC {
            return Err(invalid_data("Invalid trophy archive signature"));
        }
        let file_size =
            usize::try_from(header.file_size).map_err(|_| invalid_data("Invalid trophy archive size"))?;
        let bytes = bytes
            .get(..file_size)
            .ok_or_else(|| invalid_data("Truncated trophy archive"))?;
        let entry_size = header.entry_size as usize;
        let entry_count = header.entry_count as usize;
        if entry_size < ENTRY_SIZE
            || file_size < HEADER_SIZE
            || entry_count > (file_size - HEADER_SIZE) / entry_size
        {
            return Err(invalid_data("Invalid trophy archive entry table"));
        }

        let table_end = HEADER_SIZE + entry_count * entry_size;
        let mut entries = Vec::with_capacity(entry_count);
        for mut reader in bytes[HEADER_SIZE..table_end].chunks_exact(entry_size) {
            let entry = TrophyEntry {
                name: read_bytes(&mut reader)?,
                offset: read_u64(&mut reader)?,
                length: read_u64(&mut reader)?,
                flags: read_u32(&mut reader)?,
                padding: read_bytes(&mut reader)?,
            };
            if entry.offset < table_end as u64
                || entry.offset > header.file_size
                || entry.length > header.file_size - entry.offset
            {
                return Err(invalid_data("Trophy entry is outside the archive data"));
            }
            entries.push(entry);
        }

        Ok(Self {
            header,
            entries,
            bytes,
        })
    }

    pub fn entry_data(&self, index: usize) -> Option<&'a [u8]> {
        let entry = self.entries.get(index)?;
        let start = usize::try_from(entry.offset).ok()?;
        let length = usize::try_from(entry.length).ok()?;
        self.bytes.get(start..start.checked_add(length)?)
    }

    pub fn decrypt_xml(&self, index: usize, np_comm_id: &str, trophy_key: &str) -> io::Result<String> {
        if !self
            .entries
            .get(index)
            .is_some_and(|entry| entry.flags == ENCRYPTED_XML)
        {
            return Err(invalid_data("Trophy entry is not encrypted XML"));
        }
        let bytes = self
            .entry_data(index)
            .ok_or_else(|| invalid_data("Invalid encrypted trophy entry"))?;
        let (iv, ciphertext) = bytes
            .split_first_chunk::<16>()
            .ok_or_else(|| invalid_data("Missing trophy XML IV"))?;
        if ciphertext.is_empty() || !ciphertext.len().is_multiple_of(16) {
            return Err(invalid_data("Invalid trophy XML ciphertext length"));
        }

        let id = np_comm_id.as_bytes();
        if id.is_empty() || id.len() > 16 || !id.is_ascii() {
            return Err(invalid_data("Invalid NP communication ID"));
        }
        let mut block = Array::from([0u8; 16]);
        block[..id.len()].copy_from_slice(id);
        // CBC encryption of one block with a zero IV is just AES block encryption.
        Aes128::new(&parse_trophy_key(trophy_key)?.into()).encrypt_block(&mut block);

        let mut xml = ciphertext.to_vec();
        cbc::Decryptor::<Aes128>::new(&block, &(*iv).into())
            .decrypt_padded::<NoPadding>(&mut xml)
            .map_err(|_| invalid_data("Could not decrypt trophy XML"))?;
        // ESFM padding follows the closing XML tag rather than relying on PKCS#7.
        let end = xml
            .iter()
            .rposition(|&byte| byte == b'>')
            .ok_or_else(|| invalid_data("Decrypted trophy XML has no closing tag"))?;
        xml.truncate(end + 1);
        let xml = String::from_utf8(xml).map_err(|_| invalid_data("Decrypted trophy XML is not UTF-8"))?;
        roxmltree::Document::parse(&xml).map_err(|_| invalid_data("Invalid decrypted trophy XML"))?;
        Ok(xml)
    }
}

fn parse_trophy_key(key: &str) -> io::Result<[u8; 16]> {
    let key = key.trim();
    if key.len() != 32 || !key.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(invalid_data("The trophy key must contain 32 hexadecimal digits"));
    }
    let mut bytes = [0; 16];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&key[index * 2..index * 2 + 2], 16)
            .map_err(|_| invalid_data("Invalid trophy key"))?;
    }
    Ok(bytes)
}

fn read_bytes<const N: usize>(reader: &mut &[u8]) -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    reader.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn read_u32(reader: &mut &[u8]) -> io::Result<u32> {
    read_bytes(reader).map(u32::from_be_bytes)
}

fn read_u64(reader: &mut &[u8]) -> io::Result<u64> {
    read_bytes(reader).map(u64::from_be_bytes)
}

fn invalid_data(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[derive(Default)]
pub struct TrophyWindow {
    pub open: bool,
    title: String,
    state: Option<ViewerState>,
}

enum ViewerState {
    MissingKey,
    Loading(Receiver<io::Result<Vec<TrophyRow>>>),
    Ready(Vec<TrophyRow>),
    Error(String),
}

struct TrophyRow {
    icon: Option<TrophyIcon>,
    name: String,
    grade: &'static str,
    description: String,
}

struct TrophyIcon {
    uri: String,
    bytes: Arc<[u8]>,
}

impl TrophyWindow {
    pub fn open(&mut self, ctx: &egui::Context, title: &Title, key: &str, language: u32) {
        self.open = true;
        self.title.clone_from(&title.name);
        if key.trim().is_empty() {
            self.state = Some(ViewerState::MissingKey);
            return;
        }
        if let Err(error) = parse_trophy_key(key) {
            self.state = Some(ViewerState::Error(error.to_string()));
            return;
        }

        let ctx = ctx.clone();
        let title = title.clone();
        let key = key.to_owned();
        let (sender, receiver) = mpsc::channel();
        self.state = Some(
            match std::thread::Builder::new()
                .name("trophy-viewer".into())
                .spawn(move || {
                    let _ = sender.send(load_trophies(&title, &key, language));
                    ctx.request_repaint();
                }) {
                Ok(_) => ViewerState::Loading(receiver),
                Err(error) => ViewerState::Error(format!("Could not start trophy loading: {error}")),
            },
        );
    }

    pub fn show(&mut self, ctx: &egui::Context) {
        if !self.open {
            return;
        }
        if let Some(ViewerState::Loading(receiver)) = &self.state {
            let finished = match receiver.try_recv() {
                Ok(Ok(trophies)) => Some(ViewerState::Ready(trophies)),
                Ok(Err(error)) => Some(ViewerState::Error(error.to_string())),
                Err(TryRecvError::Disconnected) => {
                    Some(ViewerState::Error("Trophy loading stopped unexpectedly.".into()))
                }
                Err(TryRecvError::Empty) => None,
            };
            if finished.is_some() {
                self.state = finished;
            }
        }

        egui::Window::new("Trophy Viewer")
            .open(&mut self.open)
            .default_size(egui::vec2(620.0, 360.0))
            .collapsible(false)
            .show(ctx, |ui| {
                ui.strong(&self.title);
                ui.separator();
                match &self.state {
                    Some(ViewerState::MissingKey) => {
                        ui.label("Add your Trophy Key in Utilities -> Crypto Key Manager -> Trophy Key.");
                    }
                    Some(ViewerState::Loading(_)) => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label("Loading trophies");
                        });
                    }
                    Some(ViewerState::Error(error)) => {
                        ui.colored_label(ui.visuals().error_fg_color, error);
                    }
                    Some(ViewerState::Ready(trophies)) if !trophies.is_empty() => {
                        ui.scope(|ui| {
                            *ui.visuals_mut() = egui::Visuals::dark();
                            egui::Frame::group(ui.style())
                                .fill(ui.visuals().extreme_bg_color)
                                .show(ui, |ui| show_trophies(ui, trophies));
                        });
                    }
                    _ => {
                        ui.label("No trophies were found for this title.");
                    }
                }
            });
        if !self.open {
            self.state = None;
        }
    }
}

fn show_trophies(ui: &mut egui::Ui, trophies: &[TrophyRow]) {
    let header_height = ui.spacing().interact_size.y;
    TableBuilder::new(ui)
        .id_salt("trophy_list")
        .striped(true)
        .auto_shrink([false, true])
        .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
        .column(Column::exact(52.0))
        .column(Column::initial(180.0).at_least(90.0).clip(true))
        .column(Column::exact(70.0))
        .column(Column::remainder().clip(true))
        .header(header_height, |mut header| {
            for label in ["Icon", "Trophy", "Grade", "Description"] {
                header.col(|ui| {
                    ui.strong(label);
                });
            }
        })
        .body(|body| {
            body.rows(48.0, trophies.len(), |mut row| {
                let trophy = &trophies[row.index()];
                row.col(|ui| {
                    if let Some(icon) = &trophy.icon {
                        ui.add(
                            egui::Image::from_bytes(icon.uri.clone(), Arc::clone(&icon.bytes))
                                .fit_to_exact_size(egui::Vec2::splat(40.0)),
                        );
                    }
                });
                row.col(|ui| {
                    ui.add(egui::Label::new(&trophy.name).truncate());
                });
                row.col(|ui| {
                    let image = match trophy.grade {
                        "Platinum" => egui::include_image!("../../assets/trophy/platinum.png"),
                        "Gold" => egui::include_image!("../../assets/trophy/gold.png"),
                        "Silver" => egui::include_image!("../../assets/trophy/silver.png"),
                        "Bronze" => egui::include_image!("../../assets/trophy/bronze.png"),
                        _ => {
                            ui.label("Unknown");
                            return;
                        }
                    };
                    ui.add(
                        egui::Image::new(image)
                            .fit_to_exact_size(egui::Vec2::splat(26.0))
                            .alt_text(trophy.grade),
                    )
                    .on_hover_text(trophy.grade);
                });
                row.col(|ui| {
                    ui.add(egui::Label::new(&trophy.description).truncate());
                });
            });
        });
}

fn load_trophies(title: &Title, key: &str, language: u32) -> io::Result<Vec<TrophyRow>> {
    let mut archives = BTreeMap::new();
    let mut bindings = None;
    for path in [title.app_path.as_deref(), title.patch_path.as_deref()]
        .into_iter()
        .flatten()
    {
        let sce_sys = path.join("sce_sys");
        let binding = sce_sys.join("npbind.dat");
        if binding.is_file() {
            bindings = Some(binding);
        }
        let directory = match fs::read_dir(sce_sys.join("trophy")) {
            Ok(directory) => directory,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        for entry in directory {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            if let Some(index) = name
                .strip_prefix("trophy")
                .and_then(|name| name.strip_suffix(".trp"))
                .and_then(|index| index.parse::<usize>().ok())
                && entry.path().is_file()
            {
                archives.insert(index, entry.path());
            }
        }
    }
    if archives.is_empty() {
        return Ok(Vec::new());
    }

    let bindings = bindings.ok_or_else(|| invalid_data("The game is missing sce_sys/npbind.dat"))?;
    let data = fs::read(bindings)?;
    let ids = np_comm_ids(&data)?;
    let mut trophies = Vec::new();
    for (index, path) in archives {
        let id = ids
            .get(index)
            .ok_or_else(|| invalid_data("A trophy archive has no corresponding NP communication ID"))?;
        let data = fs::read(&path)?;
        let archive = TrophyArchive::read(&data)?;
        let localized_name = format!("TROP_{language:02}.ESFM");
        let xml_index = [localized_name.as_str(), "TROP.ESFM"]
            .into_iter()
            .find_map(|name| {
                archive.entries.iter().position(|entry| {
                    entry.flags == ENCRYPTED_XML
                        && trim_nulls(&entry.name).eq_ignore_ascii_case(name.as_bytes())
                })
            })
            .ok_or_else(|| invalid_data("Trophy archive has no trophy list"))?;
        let xml = archive.decrypt_xml(xml_index, id, key).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("Could not read {}: {error}. Check the Trophy Key.", path.display()),
            )
        })?;
        trophies.extend(parse_trophy_rows(&xml, &archive)?);
    }
    Ok(trophies)
}

fn np_comm_ids(mut bytes: &[u8]) -> io::Result<Vec<&str>> {
    const NPBIND_MAGIC: u32 = 0xD294_A018;
    if read_u32(&mut bytes)? != NPBIND_MAGIC {
        return Err(invalid_data("Invalid npbind.dat signature"));
    }
    let _ = read_bytes::<20>(&mut bytes)?;
    let entry_count = read_u64(&mut bytes)?;
    let _ = read_bytes::<96>(&mut bytes)?;

    let mut ids = Vec::new();
    for index in 0..entry_count {
        // Each binding consists of four type-length-value records followed by padding.
        for field in 0..4 {
            let kind = u16::from_be_bytes(read_bytes(&mut bytes)?);
            let size = usize::from(u16::from_be_bytes(read_bytes(&mut bytes)?));
            let (value, rest) = bytes
                .split_at_checked(size)
                .ok_or_else(|| invalid_data("Truncated npbind.dat entry"))?;
            if field == 0 {
                let id = std::str::from_utf8(trim_nulls(value))
                    .map_err(|_| invalid_data("Invalid NP communication ID"))?;
                if kind != 0x10 || !id.starts_with("NP") || id.len() > 16 || !id.is_ascii() {
                    return Err(invalid_data("Invalid NP communication ID"));
                }
                ids.push(id);
            }
            bytes = rest;
        }
        if index + 1 < entry_count {
            let _ = read_bytes::<0x98>(&mut bytes)?;
        }
    }
    Ok(ids)
}

fn trim_nulls(bytes: &[u8]) -> &[u8] {
    bytes.split(|&byte| byte == 0).next().unwrap_or_default()
}

fn parse_trophy_rows(xml: &str, archive: &TrophyArchive<'_>) -> io::Result<Vec<TrophyRow>> {
    let document = roxmltree::Document::parse(xml).map_err(|_| invalid_data("Invalid trophy list XML"))?;
    Ok(document
        .descendants()
        .filter(|node| node.has_tag_name("trophy"))
        .map(|node| {
            let text = |tag| {
                node.children()
                    .find(|child| child.has_tag_name(tag))
                    .and_then(|child| child.text())
                    .unwrap_or_default()
                    .trim()
                    .to_owned()
            };
            TrophyRow {
                icon: node
                    .attribute("id")
                    .and_then(|id| id.parse().ok())
                    .and_then(|id| trophy_icon(archive, id)),
                name: text("name"),
                grade: match node.attribute("ttype") {
                    Some("P") => "Platinum",
                    Some("G") => "Gold",
                    Some("S") => "Silver",
                    Some("B") => "Bronze",
                    _ => "Unknown",
                },
                description: text("detail"),
            }
        })
        .collect())
}

fn trophy_icon(archive: &TrophyArchive<'_>, id: u32) -> Option<TrophyIcon> {
    let filename = format!("TROP{id:03}.PNG");
    let index = archive.entries.iter().position(|entry| {
        entry.flags == 0 && trim_nulls(&entry.name).eq_ignore_ascii_case(filename.as_bytes())
    })?;
    let bytes = archive.entry_data(index)?;
    // Trophy IDs can repeat across archives, so cache images by their contents.
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    Some(TrophyIcon {
        uri: format!("bytes://trophy/{:016x}.png", hasher.finish()),
        bytes: Arc::from(bytes),
    })
}
