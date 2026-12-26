use super::{invalid, read_range};
use aes::{
    Aes128Dec, Aes128Enc,
    cipher::{Block, BlockCipherDecrypt, BlockCipherEncrypt},
};
use flate2::read::ZlibDecoder;
use std::{
    collections::{HashSet, VecDeque},
    fs::{self, File},
    io::{self, BufWriter, Read, Write},
    path::{Path, PathBuf},
};

const SECTOR: u64 = 0x1000;
const BLOCK: usize = 0x10000;
const INODE_SIZE: usize = 0xa8;

struct Image<'a> {
    file: &'a mut File,
    start: u64,
    length: u64,
    data: Aes128Dec,
    tweak: Aes128Enc,
}

impl Image<'_> {
    fn read(&mut self, offset: u64, length: u64) -> io::Result<Vec<u8>> {
        let start = offset / SECTOR * SECTOR;
        let end = offset
            .checked_add(length)
            .ok_or_else(|| invalid("Invalid PFS offset."))?;
        if end > self.length || end.div_ceil(SECTOR) * SECTOR > self.length {
            return Err(invalid("A PFSC block extends past its PFS image."));
        }
        let mut bytes = read_range(
            self.file,
            self.start + start,
            end.div_ceil(SECTOR) * SECTOR - start,
            32 * 1024 * 1024,
        )?;
        let (sectors, _) = bytes.as_chunks_mut::<{ SECTOR as usize }>();
        for (index, sector) in sectors.iter_mut().enumerate() {
            decrypt_sector(sector, start / SECTOR + index as u64, &self.data, &self.tweak);
        }
        let skip = (offset - start) as usize;
        bytes.copy_within(skip..skip + length as usize, 0);
        bytes.truncate(length as usize);
        Ok(bytes)
    }
}

fn decrypt_sector(sector: &mut [u8; SECTOR as usize], index: u64, data: &Aes128Dec, tweak_key: &Aes128Enc) {
    let mut tweak = Block::<Aes128Enc>::default();
    tweak[..8].copy_from_slice(&index.to_le_bytes());
    tweak_key.encrypt_block(&mut tweak);
    let mut tweak = u128::from_le_bytes(tweak.into());

    // Batch independent blocks so the AES backend can process them in parallel.
    const BATCH: usize = 16;
    const { assert!((SECTOR as usize).is_multiple_of(16 * BATCH)) };
    let (blocks, _) = Block::<Aes128Dec>::slice_as_chunks_mut(sector);
    for batch in blocks.as_chunks_mut::<BATCH>().0 {
        let mut masks = [0u128; BATCH];
        for (block, mask) in batch.iter_mut().zip(&mut masks) {
            *mask = tweak;
            block.0 = (u128::from_le_bytes(block.0) ^ tweak).to_le_bytes();
            tweak = (tweak << 1) ^ ((tweak >> 127) * 0x87);
        }
        data.decrypt_blocks(batch);
        for (block, mask) in batch.iter_mut().zip(&masks) {
            block.0 = (u128::from_le_bytes(block.0) ^ mask).to_le_bytes();
        }
    }
}

struct Pfsc<'a> {
    image: Image<'a>,
    start: u64,
    offsets: Vec<u64>,
}

impl Pfsc<'_> {
    fn block(&mut self, index: usize) -> io::Result<Vec<u8>> {
        let [start, end] = self
            .offsets
            .get(index..index + 2)
            .ok_or_else(|| invalid("An inode points outside the PFSC block table."))?
        else {
            unreachable!()
        };
        let size = end - start;
        let data = self.image.read(self.start + start, size)?;
        if size == BLOCK as u64 {
            return Ok(data);
        }
        let mut decoded = Vec::with_capacity(BLOCK);
        ZlibDecoder::new(data.as_slice())
            .take(BLOCK as u64 + 1)
            .read_to_end(&mut decoded)?;
        if decoded.len() != BLOCK {
            return Err(invalid("Invalid decompressed PFSC block size."));
        }
        Ok(decoded)
    }
}

#[derive(Clone, Copy)]
struct Inode {
    mode: u16,
    size: u64,
    blocks: usize,
    location: usize,
}

struct Dirent<'a> {
    inode: usize,
    kind: u32,
    name: &'a str,
}

fn dirents(mut bytes: &[u8]) -> io::Result<Vec<Dirent<'_>>> {
    let mut entries = Vec::new();
    while bytes.len() >= 16 && le32(bytes, 0) != 0 {
        let size = le32(bytes, 12) as usize;
        let name_len = le32(bytes, 8) as usize;
        if size < 16 || size > bytes.len() || name_len > size - 16 || name_len > 512 {
            return Err(invalid("Invalid PFS directory entry."));
        }
        let name = std::str::from_utf8(&bytes[16..16 + name_len])
            .map_err(|_| invalid("A PFS filename is not valid UTF-8."))?;
        entries.push(Dirent {
            inode: le32(bytes, 0) as usize,
            kind: le32(bytes, 4),
            name,
        });
        bytes = &bytes[size..];
    }
    Ok(entries)
}

pub(super) fn extract(
    file: &mut File,
    image_range: (u64, u64),
    keys: (Aes128Dec, Aes128Enc),
    root: &Path,
    mut progress: impl FnMut(u64, u64),
) -> io::Result<()> {
    let (start, length) = image_range;
    let (data, tweak) = keys;
    let mut image = Image {
        file,
        start,
        length,
        data,
        tweak,
    };
    // The compressed inner image begins on a 64 KiB boundary after the outer headers.
    let mut pfsc_start = None;
    for offset in (0x20000..length.min(64 * 1024 * 1024)).step_by(BLOCK) {
        let header = image.read(offset, 48)?;
        if header.starts_with(b"PFSC") {
            pfsc_start = Some((offset, header));
            break;
        }
    }
    let (start, header) =
        pfsc_start.ok_or_else(|| invalid("PFSC image not found. Verify the FPKG and its keys."))?;
    let block_size = le64(&header, 16);
    let table_start = le64(&header, 24);
    let data_start = le64(&header, 32);
    let data_size = le64(&header, 40);
    if block_size != BLOCK as u64 || data_size == 0 || !data_size.is_multiple_of(block_size) {
        return Err(invalid("Unsupported PFSC block layout."));
    }
    let table_size = (data_size / block_size + 1) * 8;
    let table_end = table_start
        .checked_add(table_size)
        .filter(|end| *end <= length - start);
    if table_start < 48 || table_end.is_none() {
        return Err(invalid("Invalid PFSC block table."));
    }
    let table = image.read(start + table_start, table_size)?;
    let offsets: Vec<_> = table.chunks_exact(8).map(|offset| le64(offset, 0)).collect();
    if offsets[0] < data_start
        || offsets.last().copied().unwrap() > length - start
        || offsets
            .windows(2)
            .any(|pair| pair[1] <= pair[0] || pair[1] - pair[0] > BLOCK as u64)
    {
        return Err(invalid("Invalid PFSC data offsets."));
    }
    let mut pfsc = Pfsc {
        image,
        start,
        offsets,
    };
    let header = pfsc.block(0)?;
    let count = usize::try_from(le64(&header, 0x30))
        .ok()
        .filter(|count| (1..=1_000_000).contains(count))
        .ok_or_else(|| invalid("Invalid PFS inode count."))?;
    let per_block = BLOCK / INODE_SIZE;
    let mut inodes = Vec::with_capacity(count);
    for index in 1..=count.div_ceil(per_block) {
        let block = pfsc.block(index)?;
        for node in block.chunks_exact(INODE_SIZE).take(count - inodes.len()) {
            inodes.push(Inode {
                mode: u16::from_le_bytes(node[..2].try_into().unwrap()),
                size: le64(node, 8),
                blocks: le32(node, 0x60) as usize,
                location: le32(node, 0x64) as usize,
            });
        }
    }
    let first_metadata = count.div_ceil(per_block) + 1;
    let root_inode = find_root(&mut pfsc, &inodes, first_metadata)?;
    let files = plan_files(&mut pfsc, &inodes, root_inode, root)?;
    let total = files
        .iter()
        .try_fold(0u64, |sum, (_, inode)| sum.checked_add(inode.size))
        .ok_or_else(|| invalid("PFS extracted size overflow."))?;
    let mut written = 0;
    progress(0, total);
    for (path, inode) in files {
        let mut output = BufWriter::new(File::create(path)?);
        let mut remaining = inode.size;
        for index in 0..blocks_for(inode)? {
            let block = pfsc.block(inode.location + index)?;
            let size = remaining.min(BLOCK as u64);
            output.write_all(&block[..size as usize])?;
            remaining -= size;
            written += size;
            progress(written, total);
        }
        output.flush()?;
    }
    Ok(())
}

fn find_root(pfsc: &mut Pfsc<'_>, inodes: &[Inode], start: usize) -> io::Result<usize> {
    let superroot = pfsc.block(start)?;
    if let Some(entry) = dirents(&superroot)?
        .into_iter()
        .find(|entry| entry.name == "uroot" && entry.kind == 3)
    {
        return Ok(entry.inode);
    }
    // Some packages put other metadata between the flat path table and the root directory.
    let first_file = inodes
        .iter()
        .filter(|inode| inode.mode & 0xf000 == 0x8000 && inode.location > start)
        .map(|inode| inode.location)
        .min()
        .unwrap_or(pfsc.offsets.len() - 1);
    for index in start + 1..first_file {
        let block = pfsc.block(index)?;
        if block.get(16) == Some(&b'.') {
            if let Some(entry) = dirents(&block)?
                .first()
                .filter(|entry| entry.kind == 4 && entry.name == ".")
            {
                return Ok(entry.inode);
            }
        }
    }
    Err(invalid("The PFS root directory could not be located."))
}

fn plan_files(
    pfsc: &mut Pfsc<'_>,
    inodes: &[Inode],
    root_inode: usize,
    root: &Path,
) -> io::Result<Vec<(PathBuf, Inode)>> {
    let mut directories = VecDeque::from([(root_inode, root.to_owned())]);
    let mut seen_dirs = HashSet::from([root_inode]);
    let mut paths = HashSet::new();
    let mut files = Vec::new();
    while let Some((index, path)) = directories.pop_front() {
        let directory = *inodes
            .get(index)
            .filter(|inode| inode.mode & 0xf000 == 0x4000)
            .ok_or_else(|| invalid("Invalid PFS directory inode."))?;
        fs::create_dir_all(&path)?;
        for index in 0..directory.blocks.max(1) {
            let block = pfsc.block(directory.location + index)?;
            for entry in dirents(&block)? {
                if matches!(entry.kind, 4 | 5) {
                    continue;
                }
                if !safe_component(entry.name) {
                    return Err(invalid("A PFS entry contains an unsafe filename."));
                }
                let child = path.join(entry.name);
                if !paths.insert(child.clone()) {
                    return Err(invalid("Duplicate PFS output path."));
                }
                let inode = *inodes
                    .get(entry.inode)
                    .ok_or_else(|| invalid("Invalid PFS inode reference."))?;
                match (entry.kind, inode.mode & 0xf000) {
                    (2, 0x8000) => {
                        let end = inode.location.checked_add(blocks_for(inode)?);
                        if end.is_none_or(|end| end >= pfsc.offsets.len()) {
                            return Err(invalid("A PFS file extends past the block table."));
                        }
                        files.push((child, inode));
                    }
                    (3, 0x4000) if seen_dirs.insert(entry.inode) => {
                        directories.push_back((entry.inode, child))
                    }
                    _ => return Err(invalid("Unsupported or cyclic PFS directory entry.")),
                }
            }
        }
    }
    Ok(files)
}

fn blocks_for(inode: Inode) -> io::Result<usize> {
    usize::try_from(inode.size.div_ceil(BLOCK as u64))
        .ok()
        .filter(|blocks| *blocks <= inode.blocks)
        .ok_or_else(|| invalid("Invalid PFS file size."))
}

fn safe_component(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.ends_with(['.', ' '])
        && !name
            .chars()
            .any(|c| c.is_control() || matches!(c, '/' | '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*'))
        && !matches!(
            name.split('.')
                .next()
                .unwrap_or_default()
                .to_ascii_uppercase()
                .as_str(),
            "CON"
                | "PRN"
                | "AUX"
                | "NUL"
                | "COM1"
                | "COM2"
                | "COM3"
                | "COM4"
                | "COM5"
                | "COM6"
                | "COM7"
                | "COM8"
                | "COM9"
                | "LPT1"
                | "LPT2"
                | "LPT3"
                | "LPT4"
                | "LPT5"
                | "LPT6"
                | "LPT7"
                | "LPT8"
                | "LPT9"
        )
}

fn le32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn le64(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;
    use aes::cipher::KeyInit;
    use ring::digest;

    #[test]
    fn sector_matches_openssl_xts_across_batches() {
        let data = Aes128Dec::new(&[1; 16].into());
        let tweak = Aes128Enc::new(&[2; 16].into());
        let mut sector = std::array::from_fn(|i| i as u8);
        decrypt_sector(&mut sector, 0x1_0000_0007, &data, &tweak);

        // SHA-256 of the entire sector decrypted independently with OpenSSL AES-128-XTS.
        assert_eq!(
            digest::digest(&digest::SHA256, &sector).as_ref(),
            &[
                0xbe, 0x23, 0xe8, 0xf0, 0x0c, 0x72, 0x10, 0xa4, 0x7e, 0x1b, 0x61, 0x73, 0x3d, 0xd8, 0x48,
                0x67, 0xde, 0x2b, 0xd7, 0xf6, 0xa7, 0x61, 0x52, 0xf1, 0xde, 0x49, 0x47, 0x6e, 0x61, 0x99,
                0x9d, 0xdc,
            ]
        );
    }
}
