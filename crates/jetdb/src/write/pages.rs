//! A page cache over [`PageReader`] and the strict view of a data page.
//!
//! Nothing here trusts the lenient read path: a data page is parsed into the
//! slots it really has, and every irregularity is kept as a defect.

use std::collections::HashMap;
use std::rc::Rc;

use super::WriteError;
use crate::file::{FileError, PageReader};

/// Page size of Jet4 and every ACE version.
pub(super) const PAGE_SIZE: usize = 4096;
/// Where the row offset table of a data page starts.
const ROW_TABLE: usize = 14;
/// The type byte of a data page.
pub(super) const TYPE_DATA: u8 = 0x01;

/// Row flag: the row is a 4-byte stub pointing at the moved row.
pub(super) const FLAG_STUB: u16 = 0x4000;
/// Row flag alone: the moved (overflow target) row; with `FLAG_STUB`, a
/// deleted row.
pub(super) const FLAG_TARGET: u16 = 0x8000;
/// Both flags: a deleted row.
pub(super) const FLAG_DELETED: u16 = 0xC000;

/// One entry of the row offset table of a data page.
#[derive(Debug, Clone, Copy)]
pub(super) struct Slot {
    /// The top bits of the offset entry, `0x4000` and `0x8000`.
    pub flags: u16,
    /// First byte of the row, and the byte past its last one: the start of
    /// the previous row, or the end of the page for row 0.
    pub start: usize,
    pub end: usize,
    /// `false` when the offset breaks the layout, so the row can't be read.
    pub ok: bool,
}

/// The strict parse of a type-1 page.
#[derive(Debug, Default)]
pub(super) struct DataPage {
    pub free: u16,
    pub owner: u32,
    pub slots: Vec<Slot>,
    /// What is wrong with the offset table; empty when it is sound.
    pub defects: Vec<String>,
    /// The free space the offset table implies, `None` when it is unsound.
    pub computed_free: Option<usize>,
}

fn u16_at(b: &[u8], pos: usize) -> u16 {
    u16::from_le_bytes([b[pos], b[pos + 1]])
}

fn u32_at(b: &[u8], pos: usize) -> u32 {
    u32::from_le_bytes([b[pos], b[pos + 1], b[pos + 2], b[pos + 3]])
}

/// Parse the header and row offset table of the data page `bytes`.
pub(super) fn parse_data_page(bytes: &[u8]) -> DataPage {
    let mut page = DataPage {
        free: u16_at(bytes, 2),
        owner: u32_at(bytes, 4),
        ..DataPage::default()
    };
    let rows = u16_at(bytes, 12) as usize;
    let table_end = ROW_TABLE + 2 * rows;
    if table_end > PAGE_SIZE {
        page.defects
            .push(format!("row count {rows} does not fit in the page"));
        return page;
    }
    let mut prev_start = PAGE_SIZE;
    for i in 0..rows {
        let raw = u16_at(bytes, ROW_TABLE + 2 * i);
        let start = (raw & 0x1FFF) as usize;
        let mut ok = true;
        if raw & 0x2000 != 0 {
            page.defects
                .push(format!("row {i} has the reserved offset bit 0x2000 set"));
            ok = false;
        }
        // A deleted slot may be empty: it then starts where the row before it
        // starts (or at the page end), so equality is only sound for those.
        let empty_ok = raw & FLAG_DELETED == FLAG_DELETED && start == prev_start;
        if start >= prev_start && !empty_ok {
            page.defects.push(format!(
                "row {i} starts at {start}, not below the {prev_start} before it"
            ));
            ok = false;
        }
        if start < table_end {
            page.defects.push(format!(
                "row {i} starts at {start}, inside the offset table that ends at {table_end}"
            ));
            ok = false;
        }
        page.slots.push(Slot {
            flags: raw & FLAG_DELETED,
            start,
            end: prev_start,
            ok,
        });
        // A start past the page end must not become the end of the next row.
        prev_start = prev_start.min(start);
    }
    if page.defects.is_empty() {
        page.computed_free = Some(prev_start - table_end);
    }
    page
}

/// Most rows a data page takes: the row number of a pointer is one byte, and
/// a page with 255 rows gets no further row.
const MAX_ROWS: usize = 255;

/// An empty data page of `size` bytes owned by `owner` (the tdef page of a
/// table, or the tag "LVAL" of a long-value page): `[01 01 free owner 0u32
/// 0u16]`, as Jackcess writes it (`writeDataPageHeader`,
/// `writeLongValueHeader`).
pub(super) fn empty_data_page(size: usize, owner: u32) -> Vec<u8> {
    let mut page = vec![0u8; size];
    page[0] = TYPE_DATA;
    page[1] = 0x01;
    page[2..4].copy_from_slice(&((size - ROW_TABLE) as u16).to_le_bytes());
    page[4..8].copy_from_slice(&owner.to_le_bytes());
    page
}

fn unsound(why: &str) -> WriteError {
    WriteError::Unsupported(format!("data page: {why}"))
}

/// The strict parse of `page` when it is a data page whose offset table is
/// sound and whose free-space field matches its slots.
fn sound_page(page: &[u8]) -> Result<(DataPage, usize), WriteError> {
    if page.len() != PAGE_SIZE || page[0] != TYPE_DATA {
        return Err(unsound("not a data page"));
    }
    let parsed = parse_data_page(page);
    match parsed.computed_free {
        Some(f) if usize::from(parsed.free) == f => Ok((parsed, f)),
        Some(_) => Err(unsound("its free-space field disagrees with its rows")),
        None => Err(unsound("its row offset table is unsound")),
    }
}

/// Put `row` on the data page `page` as a new row with the offset-entry
/// `flags`, and give its row number.
///
/// The row goes below the lowest row start and gets a new slot at the end of
/// the offset table: the number is the current row count, and a deleted slot
/// is never reused (Jackcess `addDataPageRow`). The free-space field and the
/// row count are updated, so `free = lowest start - (14 + 2 * rows)` holds.
///
/// Refused, with `page` unchanged: an empty row; a page that is unsound; one
/// that already has 255 rows; one with fewer than `row.len() + 2` free bytes.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "its first caller is the long-value writer")
)]
pub(super) fn add_row(page: &mut [u8], row: &[u8], flags: u16) -> Result<u8, WriteError> {
    let (parsed, free) = sound_page(page)?;
    let rows = parsed.slots.len();
    if row.is_empty() {
        return Err(unsound("an empty row has no start of its own"));
    }
    if flags & !FLAG_DELETED != 0 {
        return Err(unsound("a row flag outside 0x4000 and 0x8000"));
    }
    if rows >= MAX_ROWS {
        return Err(unsound("it already has 255 rows"));
    }
    if free < row.len() + 2 {
        return Err(unsound(&format!(
            "{free} free bytes, a row of {} needs {}",
            row.len(),
            row.len() + 2
        )));
    }
    let lowest = free + ROW_TABLE + 2 * rows;
    let start = lowest - row.len();
    page[start..lowest].copy_from_slice(row);
    let at = ROW_TABLE + 2 * rows;
    // `start` is under 4096 and the flags are the two top bits.
    page[at..at + 2].copy_from_slice(&(start as u16 | flags).to_le_bytes());
    page[12..14].copy_from_slice(&((rows + 1) as u16).to_le_bytes());
    page[2..4].copy_from_slice(&((start - (ROW_TABLE + 2 * (rows + 1))) as u16).to_le_bytes());
    Ok(rows as u8)
}

/// Replace the flag bits of the offset entry of row `row`, keeping its offset.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "its first caller is the row edit of phase P2")
)]
pub(super) fn set_flags(page: &mut [u8], row: usize, flags: u16) -> Result<(), WriteError> {
    let (parsed, _) = sound_page(page)?;
    let Some(slot) = parsed.slots.get(row) else {
        return Err(unsound(&format!("it has no row {row}")));
    };
    if flags & !FLAG_DELETED != 0 {
        return Err(unsound("a row flag outside 0x4000 and 0x8000"));
    }
    let at = ROW_TABLE + 2 * row;
    page[at..at + 2].copy_from_slice(&(slot.start as u16 | flags).to_le_bytes());
    Ok(())
}

/// Replace the bytes of row `row` in place. `bytes` must be as long as the
/// row (the caller pads it); a row cannot grow or shrink here, because every
/// row below it would have to move.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "its first caller is the row edit of phase P2")
)]
pub(super) fn overwrite_row(page: &mut [u8], row: usize, bytes: &[u8]) -> Result<(), WriteError> {
    let (parsed, _) = sound_page(page)?;
    let Some(slot) = parsed.slots.get(row) else {
        return Err(unsound(&format!("it has no row {row}")));
    };
    if bytes.len() != slot.end - slot.start {
        return Err(unsound(&format!(
            "row {row} is {} bytes, not {}",
            slot.end - slot.start,
            bytes.len()
        )));
    }
    page[slot.start..slot.end].copy_from_slice(bytes);
    Ok(())
}

/// A page and, for a type-1 page, its strict parse.
pub(super) struct Page {
    pub bytes: Vec<u8>,
    pub data: Option<DataPage>,
}

impl Page {
    pub fn page_type(&self) -> u8 {
        self.bytes[0]
    }
}

/// A row of a data page.
pub(super) struct RowRef {
    pub page: Rc<Page>,
    pub slot: Slot,
}

impl RowRef {
    pub fn bytes(&self) -> &[u8] {
        &self.page.bytes[self.slot.start..self.slot.end]
    }
}

/// How many parsed pages [`Pages`] keeps; the cache is dropped as a whole
/// when it is full, so memory stays flat whatever the file size.
const CACHE_PAGES: usize = 512;

/// The pages of the file, read on demand through a small cache.
pub(super) struct Pages<'a> {
    reader: &'a mut PageReader,
    cache: HashMap<u32, Rc<Page>>,
    pub count: u32,
}

impl<'a> Pages<'a> {
    pub fn new(reader: &'a mut PageReader) -> Self {
        let count = reader.page_count();
        Self {
            reader,
            cache: HashMap::new(),
            count,
        }
    }

    pub fn reader(&mut self) -> &mut PageReader {
        self.reader
    }

    /// The type byte of `page`, without caching the page.
    pub fn page_type(&mut self, page: u32) -> Result<u8, FileError> {
        Ok(self.reader.read_page(page)?[0])
    }

    pub fn get(&mut self, page: u32) -> Result<Rc<Page>, FileError> {
        if let Some(p) = self.cache.get(&page) {
            return Ok(Rc::clone(p));
        }
        let bytes = self.reader.read_page_copy(page)?;
        let data =
            (bytes.len() == PAGE_SIZE && bytes[0] == TYPE_DATA).then(|| parse_data_page(&bytes));
        let p = Rc::new(Page { bytes, data });
        if self.cache.len() >= CACHE_PAGES {
            self.cache.clear();
        }
        self.cache.insert(page, Rc::clone(&p));
        Ok(p)
    }

    /// The row a `pg_row` pointer names: page in the upper three bytes, row
    /// in the low byte. The page must be a data page and the slot sound.
    pub fn row(&mut self, pg_row: u32) -> Result<RowRef, String> {
        let (page_no, row) = (pg_row >> 8, (pg_row & 0xFF) as usize);
        let page = self
            .get(page_no)
            .map_err(|e| format!("pointer {pg_row:#x}: {e}"))?;
        let Some(data) = &page.data else {
            return Err(format!(
                "pointer {pg_row:#x}: page {page_no} is not a data page"
            ));
        };
        match data.slots.get(row) {
            Some(slot) if slot.ok => {
                let slot = *slot;
                Ok(RowRef { page, slot })
            }
            Some(_) => Err(format!(
                "pointer {pg_row:#x}: row {row} of page {page_no} has a broken offset"
            )),
            None => Err(format!(
                "pointer {pg_row:#x}: page {page_no} has no row {row}"
            )),
        }
    }
}
