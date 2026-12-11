use crate::sfo::internal::data_table::{SfoDataTable, read_data_table};
use crate::sfo::internal::header::read_header;
use crate::sfo::internal::index_table::read_index;
use crate::sfo::internal::key_table::read_key_table;
use std::io::{Cursor, Error, ErrorKind};
use std::path::Path;

#[derive(Debug)]
pub struct Sfo {
    // pub header: SfoHeader,
    // pub index_table: SfoIndexTable,
    // pub key_table: SfoKeyTable,
    pub data_table: SfoDataTable,
}
// Read: https://www.psdevwiki.com/ps4/Param.sfo
/*
   Short description
   External Structure: An outer container, that may surround the SFO data in some contexts, like on a disc.
   The wiki itself labels this section as speculation and shows the actual SFO beginning later inside that wrapper, at offset 0x800.

   Internal Structure: The actual contents of param.sfo.
       Header: Header metadata
       Index table: Tells you where everything is
       Key table: Stores the names like TITLE, APP_VER
       Data table Stores the actual values like "Bloodborne", "01.09"
*/
pub fn read_sfo(path: &Path) -> std::io::Result<Sfo> {
    parse_sfo(&std::fs::read(path)?)
}

pub fn parse_sfo(bytes: &[u8]) -> std::io::Result<Sfo> {
    let mut f = Cursor::new(bytes);
    // Read header
    let header = read_header(&mut f)?;
    let key_start = header.key_table_offset as usize;
    let data_start = header.data_table_offset as usize;
    if header.magic != *b"\0PSF"
        || 20 + u64::from(header.index_table_entries) * 16 > key_start as u64
        || key_start > data_start
        || data_start > bytes.len()
    {
        return Err(Error::new(ErrorKind::InvalidData, "Invalid SFO table offsets"));
    }

    // Read index table
    let index_table = read_index(&mut f, header.index_table_entries)?;
    if index_table.entries.iter().any(|entry| {
        entry.param_len > entry.param_max_len
            || u64::from(entry.data_offset) + u64::from(entry.param_max_len)
                > (bytes.len() - data_start) as u64
    }) {
        return Err(Error::new(ErrorKind::InvalidData, "Invalid SFO data entry"));
    }

    // Read key table
    f.set_position(key_start as u64);
    let key_table = read_key_table(&mut f, header.key_table_offset, header.data_table_offset)?;

    // Read data table
    let data_table = read_data_table(&mut f, &index_table, &key_table)?;

    Ok(Sfo {
        // header,
        // index_table,
        // key_table,
        data_table,
    })
}
