// FPKG and compressed PFS layout based on shadLauncher4's GPL-2.0-or-later extractor.
mod pfs;

use crate::{
    config::keys::{Keys, Keyset},
    sfo::reader::parse_sfo,
};
use aes::{
    Aes128Dec, Aes128Enc,
    cipher::{Block, BlockCipherDecrypt, KeyInit},
};
use ring::{digest, hmac};
use rsa::{BoxedUint, Pkcs1v15Encrypt, PrivateKey, traits::PublicKeyParts};
use std::{
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};

pub struct InstallKeys {
    derived: PrivateKey,
    fake: PrivateKey,
}

impl InstallKeys {
    pub fn from_config(keys: &Keys) -> Result<Self, String> {
        Ok(Self {
            derived: rsa_key(&keys.pkg_derived_key3_keyset, "PKG Derived Key 3")?,
            fake: rsa_key(&keys.fake_keyset, "Fake Keyset")?,
        })
    }
}

fn rsa_key(key: &Keyset, name: &str) -> Result<PrivateKey, String> {
    let parse = |value: &str| {
        let value = value.trim();
        let value = value
            .strip_prefix("0x")
            .or_else(|| value.strip_prefix("0X"))
            .unwrap_or(value);
        BoxedUint::from_str_radix_vartime(value, 16)
            .map_err(|_| format!("{name} has missing or invalid RSA values."))
    };
    let key = PrivateKey::from_components(
        parse(&key.modulus)?,
        parse(&key.public_exponent)?,
        parse(&key.private_exponent)?,
        vec![parse(&key.prime1)?, parse(&key.prime2)?],
    )
    .map_err(|_| format!("{name} is not a valid RSA key."))?;
    if key.size() != 256 {
        return Err(format!("{name} must be a 2048-bit RSA key."));
    }
    Ok(key)
}

#[derive(Clone)]
pub struct Package {
    pub path: PathBuf,
    pub name: String,
    pub serial: String,
    pub version: String,
    content_id: String,
    kind: PackageKind,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PackageKind {
    Application,
    Patch,
    AddOn,
}

struct Entry {
    raw: [u8; 32],
    id: u32,
    offset: u64,
    size: u64,
}

impl Entry {
    fn encrypted_metadata(&self) -> bool {
        matches!(self.id, 0x400..=0x403) && self.size > 0
    }
}

struct PkgFile {
    file: File,
    entries: Vec<Entry>,
    image_start: u64,
    image_len: u64,
    content_id: String,
    flags: u32,
}

impl PkgFile {
    fn open(path: &Path) -> io::Result<Self> {
        let mut file = File::open(path)?;
        let len = file.metadata()?.len();
        let mut header = [0; 0x440];
        file.read_exact(&mut header)?;
        if &header[..4] != b"\x7fCNT" {
            return Err(invalid("Expected a PS4 PKG file."));
        }
        let content_id = std::str::from_utf8(&header[0x40..0x64])
            .map_err(|_| invalid("Invalid PKG content ID."))?
            .trim_end_matches('\0');
        if content_id.len() < 20
            || !content_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(invalid("Invalid PKG content ID."));
        }
        let count = u64::from(be32(&header, 0x10));
        let table = u64::from(be32(&header, 0x18));
        if count > 100_000 || table + count * 32 > len {
            return Err(invalid("Invalid PKG entry table."));
        }
        file.seek(SeekFrom::Start(table))?;
        let mut entries = Vec::with_capacity(count as usize);
        for _ in 0..count {
            let mut raw = [0; 32];
            file.read_exact(&mut raw)?;
            let offset = u64::from(be32(&raw, 16));
            let size = u64::from(be32(&raw, 20));
            if offset + size > len {
                return Err(invalid("A PKG entry extends past the end of the file."));
            }
            entries.push(Entry {
                id: be32(&raw, 0),
                raw,
                offset,
                size,
            });
        }
        let image_start = u64::from_be_bytes(header[0x410..0x418].try_into().unwrap());
        let image_len = u64::from_be_bytes(header[0x418..0x420].try_into().unwrap());
        if image_start.checked_add(image_len).is_none_or(|end| end > len) {
            return Err(invalid("The PFS image extends past the end of the package."));
        }
        Ok(Self {
            file,
            entries,
            image_start,
            image_len,
            content_id: content_id.to_owned(),
            flags: be32(&header, 0x78),
        })
    }

    fn identity(&mut self, path: &Path) -> io::Result<Package> {
        let param = self
            .entries
            .iter()
            .find(|entry| entry.id == 0x1000)
            .ok_or_else(|| invalid("The PKG is missing param.sfo."))?;
        let sfo = parse_sfo(&read_range(&mut self.file, param.offset, param.size, 1024 * 1024)?)?;
        let serial = &self.content_id[7..16];
        if !serial.starts_with("CUSA") || !serial[4..].bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(invalid("Invalid PS4 title serial."));
        }
        let category = sfo.data_table.find_string("CATEGORY").unwrap_or_default();
        let kind = if category == "ac" {
            PackageKind::AddOn
        } else if category == "gp" || self.flags & 0x6010_0000 != 0 {
            PackageKind::Patch
        } else {
            PackageKind::Application
        };
        Ok(Package {
            path: path.to_owned(),
            name: sfo
                .data_table
                .find_string("TITLE")
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| {
                    path.file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned()
                }),
            serial: serial.to_owned(),
            version: sfo
                .data_table
                .find_string("APP_VER")
                .filter(|value| !value.trim().is_empty())
                .or_else(|| sfo.data_table.find_string("VERSION"))
                .unwrap_or_default(),
            content_id: self.content_id.clone(),
            kind,
        })
    }
}

impl Package {
    pub fn inspect(path: &Path) -> io::Result<Self> {
        PkgFile::open(path)?.identity(path)
    }

    pub fn install(&self, root: &Path, keys: &InstallKeys, progress: impl FnMut(u64, u64)) -> io::Result<()> {
        let mut pkg = PkgFile::open(&self.path)?;
        let current = pkg.identity(&self.path)?;
        if current.content_id != self.content_id
            || current.kind != self.kind
            || current.version != self.version
        {
            return Err(invalid("The package changed after it was queued. Add it again."));
        }
        let target = match self.kind {
            PackageKind::Application => root.join(&self.serial),
            PackageKind::Patch => root.join(format!("{}-patch", self.serial)),
            PackageKind::AddOn => root.join(&self.serial).join(&self.content_id[20..]),
        };
        if self.kind == PackageKind::AddOn
            && (self.content_id.len() <= 20 || self.content_id.as_bytes()[19] != b'-')
        {
            return Err(invalid("Invalid add-on content ID."));
        }
        if target.symlink_metadata().is_ok() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{} already exists.", target.display()),
            ));
        }
        let parent = target
            .parent()
            .ok_or_else(|| invalid("Invalid install destination."))?;
        fs::create_dir_all(parent)?;
        let staging = tempfile::tempdir_in(parent)?;
        let needs_key = pkg.image_len != 0 || pkg.entries.iter().any(Entry::encrypted_metadata);
        let derived = needs_key.then(|| derived_key(&mut pkg, keys)).transpose()?;
        extract_metadata(&mut pkg, staging.path(), derived.as_ref())?;
        if let Some(derived) = derived.as_ref().filter(|_| pkg.image_len != 0) {
            let (data, tweak) = image_keys(&mut pkg, keys, derived)?;
            pfs::extract(
                &mut pkg.file,
                (pkg.image_start, pkg.image_len),
                (data, tweak),
                staging.path(),
                progress,
            )?;
        } else if self.kind != PackageKind::AddOn {
            return Err(invalid("The package is missing its PFS image."));
        }
        if target.symlink_metadata().is_ok() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{} already exists.", target.display()),
            ));
        }
        fs::rename(staging.path(), &target)?;
        Ok(())
    }
}

fn derived_key(pkg: &mut PkgFile, keys: &InstallKeys) -> io::Result<[u8; 32]> {
    const KEY_OFFSET: u64 = 32 + 7 * 32 + 3 * 256;
    let entry = pkg
        .entries
        .iter()
        .find(|entry| entry.id == 0x10 && entry.size >= KEY_OFFSET + 256)
        .ok_or_else(|| invalid("The package is missing entry key 3."))?;
    let encrypted = read_range(&mut pkg.file, entry.offset + KEY_OFFSET, 256, 256)?;
    unwrap_rsa(&keys.derived, &encrypted)
}

fn image_keys(
    pkg: &mut PkgFile,
    keys: &InstallKeys,
    derived: &[u8; 32],
) -> io::Result<(Aes128Dec, Aes128Enc)> {
    let entry = pkg
        .entries
        .iter()
        .find(|entry| entry.id == 0x20 && entry.size >= 256)
        .ok_or_else(|| invalid("The package is missing its image key."))?;
    let mut image_key = read_range(&mut pkg.file, entry.offset, 256, 256)?;
    decrypt_entry(entry, derived, &mut image_key)?;
    let key = unwrap_rsa(&keys.fake, &image_key)?;
    if pkg.image_len < 0x380 {
        return Err(invalid("The package PFS header is truncated."));
    }
    let seed = read_range(&mut pkg.file, pkg.image_start + 0x370, 16, 16)?;
    let mut message = [0; 20];
    message[0] = 1;
    message[4..].copy_from_slice(&seed);
    let tag = hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, &key), &message);
    let (tweak, data) = tag.as_ref().split_at(16);
    Ok((Aes128Dec::new_from_slice(data).unwrap(), Aes128Enc::new_from_slice(tweak).unwrap()))
}

fn unwrap_rsa(key: &PrivateKey, encrypted: &[u8]) -> io::Result<[u8; 32]> {
    let decoded = key
        .decrypt(Pkcs1v15Encrypt, encrypted)
        .map_err(|_| invalid("Could not decrypt a PKG key. Verify the FPKG keys in Crypto Key Manager."))?;
    decoded
        .get(..32)
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or_else(|| invalid("The decrypted PKG key is too short."))
}

fn decrypt_entry(entry: &Entry, derived: &[u8; 32], data: &mut [u8]) -> io::Result<()> {
    let (blocks, remainder) = data.as_chunks_mut::<16>();
    if !remainder.is_empty() {
        return Err(invalid("An encrypted PKG entry is not AES block aligned."));
    }
    let mut material = [0; 64];
    material[..32].copy_from_slice(&entry.raw);
    material[32..].copy_from_slice(derived);
    let digest = digest::digest(&digest::SHA256, &material);
    let (iv, key) = digest.as_ref().split_at(16);
    let cipher = Aes128Dec::new_from_slice(key).unwrap();
    let mut previous = <[u8; 16]>::try_from(iv).unwrap();
    for bytes in blocks {
        let ciphertext = *bytes;
        let mut block = Block::<Aes128Dec>::from(ciphertext);
        cipher.decrypt_block(&mut block);
        for ((byte, decrypted), iv) in bytes.iter_mut().zip(block).zip(previous) {
            *byte = decrypted ^ iv;
        }
        previous = ciphertext;
    }
    Ok(())
}

fn read_encrypted_metadata(file: &mut File, entry: &Entry, derived: &[u8; 32]) -> io::Result<Vec<u8>> {
    // The table records the plaintext length. The stored ciphertext includes
    // the rest of the final AES block, which is not part of the output file.
    let stored_size = entry.size.next_multiple_of(16);
    let mut data = read_range(file, entry.offset, stored_size, 16 * 1024 * 1024)?;
    decrypt_entry(entry, derived, &mut data)?;
    data.truncate(entry.size as usize);
    Ok(data)
}

fn extract_metadata(pkg: &mut PkgFile, root: &Path, derived: Option<&[u8; 32]>) -> io::Result<()> {
    let sce_sys = root.join("sce_sys");
    fs::create_dir(&sce_sys)?;
    for entry in &pkg.entries {
        let name = entry_name(entry.id);
        let path = sce_sys.join(name);
        fs::create_dir_all(path.parent().unwrap())?;
        let mut output = File::create(path)?;
        if let Some(derived) = derived
            && entry.encrypted_metadata()
        {
            use std::io::Write;
            let data = read_encrypted_metadata(&mut pkg.file, entry, derived)?;
            output.write_all(&data)?;
        } else {
            pkg.file.seek(SeekFrom::Start(entry.offset))?;
            if io::copy(&mut (&mut pkg.file).take(entry.size), &mut output)? != entry.size {
                return Err(invalid("A PKG entry is truncated."));
            }
        }
    }
    Ok(())
}

fn entry_name(id: u32) -> String {
    match id {
        1 => "digests",
        0x10 => "entry_keys",
        0x20 => "image_key",
        0x80 => "general_digests",
        0x100 => "metas",
        0x200 => "entry_names",
        0x400 => "license.dat",
        0x401 => "license.info",
        0x402 => "nptitle.dat",
        0x403 => "npbind.dat",
        0x404 => "selfinfo.dat",
        0x406 => "imageinfo.dat",
        0x407 => "target-deltainfo.dat",
        0x408 => "origin-deltainfo.dat",
        0x409 => "psreserved.dat",
        0x1000 => "param.sfo",
        0x1001 => "playgo-chunk.dat",
        0x1002 => "playgo-chunk.sha",
        0x1003 => "playgo-manifest.xml",
        0x1004 => "pronunciation.xml",
        0x1005 => "pronunciation.sig",
        0x1006 => "pic1.png",
        0x1007 => "pubtoolinfo.dat",
        0x1008 => "app/playgo-chunk.dat",
        0x1009 => "app/playgo-chunk.sha",
        0x100a => "app/playgo-manifest.xml",
        0x100b => "shareparam.json",
        0x100c => "shareoverlayimage.png",
        0x100d => "save_data.png",
        0x100e => "shareprivacyguardimage.png",
        0x1200 => "icon0.png",
        0x1201..=0x121f => return format!("icon0_{:02}.png", id - 0x1201),
        0x1220 => "pic0.png",
        0x1240 => "snd0.at9",
        0x1241..=0x125f => return format!("pic1_{:02}.png", id - 0x1241),
        0x1260 => "changeinfo/changeinfo.xml",
        0x1261..=0x127f => return format!("changeinfo/changeinfo_{:02}.xml", id - 0x1261),
        0x1280 => "icon0.dds",
        0x1281..=0x129f => return format!("icon0_{:02}.dds", id - 0x1281),
        0x12a0 => "pic0.dds",
        0x12c0 => "pic1.dds",
        0x12c1..=0x12df => return format!("pic1_{:02}.dds", id - 0x12c1),
        0x1400..=0x1463 => return format!("trophy/trophy{:02}.trp", id - 0x1400),
        0x1600..=0x1609 => return format!("keymap_rp/{:03}.png", id - 0x1600 + 1),
        0x1610..=0x17f9 if id & 15 <= 9 => {
            return format!("keymap_rp/{:02}/{:03}.png", (id - 0x1610) >> 4, (id & 15) + 1);
        }
        _ => return id.to_string(),
    }
    .to_owned()
}

fn read_range(file: &mut File, offset: u64, size: u64, limit: u64) -> io::Result<Vec<u8>> {
    if size > limit {
        return Err(invalid("A package metadata field exceeds the supported size."));
    }
    let mut data = vec![0; usize::try_from(size).map_err(|_| invalid("Package field is too large."))?];
    file.seek(SeekFrom::Start(offset))?;
    file.read_exact(&mut data)?;
    Ok(data)
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn be32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encrypted_metadata_reads_complete_blocks_and_keeps_logical_size() -> io::Result<()> {
        let mut file = tempfile::tempfile()?;
        let mut entry = Entry {
            raw: [0; 32],
            id: 0x403,
            offset: 32,
            size: 0x214,
        };
        let derived = [0; 32];

        // A partial final block must come from the file, never invented padding.
        file.set_len(entry.offset + entry.size)?;
        assert_eq!(
            read_encrypted_metadata(&mut file, &entry, &derived)
                .unwrap_err()
                .kind(),
            io::ErrorKind::UnexpectedEof
        );

        file.set_len(entry.offset + 0x220)?;
        let data = read_encrypted_metadata(&mut file, &entry, &derived)?;
        assert_eq!(data.len(), 0x214);
        // OpenSSL AES-128-CBC reference for the zero-filled fixture.
        assert_eq!(&data[0x210..], &[0xf1, 0x68, 0x46, 0x17]);

        entry.size = 0x220;
        assert_eq!(read_encrypted_metadata(&mut file, &entry, &derived)?.len(), 0x220);
        Ok(())
    }
}
