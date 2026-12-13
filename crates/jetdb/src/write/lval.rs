//! Long values (memo / OLE): the strict walk of one from the raw bytes of its
//! row, and the writer of a new one.

use std::collections::BTreeSet;

use super::fsck::{Defect, FindingKind};
use super::pages::{add_row, empty_data_page, overwrite_row, parse_data_page, Pages, FLAG_DELETED};
use super::session::WriteSession;
use super::tdef_raw::RawLval;
use super::WriteError;

const LVAL_INLINE: u32 = 0x8000_0000;
const LVAL_SINGLE_PAGE: u32 = 0x4000_0000;
const LVAL_TYPE_MASK: u32 = 0xC000_0000;
/// `[length with type bits][pg_row][unknown]`, before inline data.
pub(super) const HEADER: usize = 12;
/// The owner field of a long-value page: ASCII "LVAL".
const LVAL_TAG: u32 = 0x4C41_564C;
/// The longest value stored inline in the row (Jackcess `MAX_INLINE_LONG_VALUE_SIZE`).
pub(super) const INLINE_MAX: usize = 64;
/// The longest value kept as one row of a long-value page.
const SINGLE_MAX: usize = 4076;
/// Value bytes in one row of a multi-page chain, after its 4-byte pointer.
const CHUNK: usize = 4072;
/// The length field has 30 bits.
const LEN_MAX: usize = 0x3FFF_FFFF;

fn defect(kind: FindingKind, detail: String) -> Defect {
    Defect { kind, detail }
}

/// One row of a long-value page, bytes and all, after checking that its
/// page belongs to the column.
fn chunk(pc: &mut Pages, pg_row: u32, pages: &BTreeSet<u32>) -> Result<Vec<u8>, Defect> {
    let page = pg_row >> 8;
    if !pages.contains(&page) {
        return Err(defect(
            FindingKind::LvalPageNotInMap,
            format!("long value points at page {page}, which is not in the column's map"),
        ));
    }
    let row = pc
        .row(pg_row)
        .map_err(|e| defect(FindingKind::LvalMalformed, e))?;
    if row.slot.flags & FLAG_DELETED != 0 {
        return Err(defect(
            FindingKind::LvalMalformed,
            format!(
                "long value row {pg_row:#x} is flagged {:#x}",
                row.slot.flags
            ),
        ));
    }
    Ok(row.bytes().to_vec())
}

/// Check the long value whose variable-length bytes are `var_data`, with
/// `pages` the long-value pages the column owns.
pub(super) fn check(pc: &mut Pages, var_data: &[u8], pages: &BTreeSet<u32>) -> Result<(), Defect> {
    if var_data.len() < HEADER {
        return Err(defect(
            FindingKind::LvalMalformed,
            format!(
                "long value is {} bytes, shorter than its header",
                var_data.len()
            ),
        ));
    }
    let word = u32::from_le_bytes([var_data[0], var_data[1], var_data[2], var_data[3]]);
    let len = (word & !LVAL_TYPE_MASK) as usize;
    let pg_row = u32::from_le_bytes([var_data[4], var_data[5], var_data[6], var_data[7]]);
    let stored = match word & LVAL_TYPE_MASK {
        LVAL_INLINE => var_data.len() - HEADER,
        LVAL_SINGLE_PAGE => chunk(pc, pg_row, pages)?.len(),
        0 => chain(pc, pg_row, pages)?,
        _ => {
            return Err(defect(
                FindingKind::LvalMalformed,
                format!(
                    "long value has the unknown type bits {:#x}",
                    word & LVAL_TYPE_MASK
                ),
            ))
        }
    };
    if stored != len {
        return Err(defect(
            FindingKind::LvalLength,
            format!("long value header says {len} bytes, the data is {stored}"),
        ));
    }
    Ok(())
}

/// The bytes of a multi-page value: each chunk row starts with the pointer
/// to the next one, 0 ending the chain.
fn chain(pc: &mut Pages, first: u32, pages: &BTreeSet<u32>) -> Result<usize, Defect> {
    let mut seen = BTreeSet::new();
    let mut total = 0usize;
    let mut pg_row = first;
    while pg_row != 0 {
        if !seen.insert(pg_row) {
            return Err(defect(
                FindingKind::LvalCycle,
                format!("long value chain returns to {pg_row:#x}"),
            ));
        }
        let row = chunk(pc, pg_row, pages)?;
        if row.len() < 4 {
            return Err(defect(
                FindingKind::LvalMalformed,
                format!("long value chunk {pg_row:#x} is {} bytes", row.len()),
            ));
        }
        total += row.len() - 4;
        pg_row = u32::from_le_bytes([row[0], row[1], row[2], row[3]]);
    }
    // Checked once the chain is known sound, so a cycle reports as a cycle.
    for &pg_row in &seen {
        let live = pc.row(pg_row).ok().and_then(|r| {
            let d = r.page.data.as_ref()?;
            Some(
                d.slots
                    .iter()
                    .filter(|s| s.flags & FLAG_DELETED == 0)
                    .count(),
            )
        });
        if live != Some(1) {
            return Err(defect(
                FindingKind::LvalChainPageShared,
                format!(
                    "page {} of a multi-page long value holds {} live rows; Access \
                     frees such a page whole when it deletes the value",
                    pg_row >> 8,
                    live.unwrap_or(0)
                ),
            ));
        }
    }
    Ok(total)
}

/// `[length with type bits][pg_row][0]`, the header of a long value in its row.
fn descriptor(kind: u32, len: usize, pg_row: u32) -> [u8; HEADER] {
    let mut d = [0u8; HEADER];
    d[..4].copy_from_slice(&(kind | len as u32).to_le_bytes());
    d[4..8].copy_from_slice(&pg_row.to_le_bytes());
    d
}

/// Put one row on a long-value page of the column and give its `pg_row`.
///
/// The page is read again after `place_row`, which may append pages and so
/// repack page 1; no copy of a page lives across it. With no free-space map
/// `place_row` would take the last owned page, which may be a chain page, so
/// the row gets a page of its own instead.
fn put_row(s: &mut WriteSession, maps: &RawLval, row: &[u8]) -> Result<u32, WriteError> {
    if maps.free == 0 {
        return put_alone(s, maps, row);
    }
    let size = s.reader.format().page_size;
    let page_no = s.place_row(
        maps.owned,
        maps.free,
        LVAL_TAG,
        row.len(),
        empty_data_page(size, LVAL_TAG),
    )?;
    let mut page = s.reader.read_page_copy(page_no)?;
    let slot = add_row(&mut page, row, 0)?;
    s.reader.write_page(page_no, page)?;
    Ok(page_no << 8 | u32::from(slot))
}

/// Put `row` alone on a new long-value page that joins the owned map only.
///
/// Every row of a multi-page value goes this way: Access keeps such pages out
/// of the free-space map, puts nothing else on them, and frees each page whole
/// when it deletes the value, so another value sharing the page would be lost.
fn put_alone(s: &mut WriteSession, maps: &RawLval, row: &[u8]) -> Result<u32, WriteError> {
    let mut page = empty_data_page(s.reader.format().page_size, LVAL_TAG);
    let slot = add_row(&mut page, row, 0)?;
    let page_no = s.alloc_page(page, &[maps.owned])?;
    Ok(page_no << 8 | u32::from(slot))
}

/// Point the chain row `prev` at `next`, in place.
fn link(s: &mut WriteSession, prev: u32, next: u32) -> Result<(), WriteError> {
    let (page_no, row) = (prev >> 8, (prev & 0xFF) as usize);
    let mut page = s.reader.read_page_copy(page_no)?;
    let slot = parse_data_page(&page).slots.get(row).copied();
    let Some(slot) = slot else {
        return Err(WriteError::Unsupported(format!(
            "long value row {prev:#x} is not on its page"
        )));
    };
    let mut bytes = page[slot.start..slot.end].to_vec();
    bytes[..4].copy_from_slice(&next.to_le_bytes());
    overwrite_row(&mut page, row, &bytes)?;
    s.reader.write_page(page_no, page)?;
    Ok(())
}

/// Store the long value `data` the way Jackcess does (`writeLongValue`) and
/// give its 12-byte header, which goes at the start of the variable-length
/// bytes of the row. `maps` are the long-value maps of its column.
///
/// | length | kind | stored |
/// |---|---|---|
/// | up to 64 | inline `0x80` | nothing: the caller appends `data` after the header |
/// | up to 4076 | single page `0x40` | one row of a long-value page, `data` |
/// | more | multi-page `0x00` | rows `[next pg_row u32][up to 4072 bytes]`, the last `next` being 0 |
///
/// A single-page row goes on the pages of the column's own maps, by the
/// placement of rows (`place_row`), with the tag "LVAL" as the owner. Each row
/// of a chain gets a new page of its own, in the owned map and never in the
/// free-space map, as Access writes them (`put_alone`). A chain is written
/// first row first, each row's `next` patched in once the row after it has a
/// place.
/// The whole write is one staged step. A value over 64 bytes in a
/// column with no maps, or whose owned map is 0, is refused.
pub(super) fn write(
    s: &mut WriteSession,
    maps: Option<&RawLval>,
    data: &[u8],
) -> Result<[u8; HEADER], WriteError> {
    if data.len() > LEN_MAX {
        return Err(WriteError::Unsupported(format!(
            "a long value of {} bytes, over the 30-bit length",
            data.len()
        )));
    }
    if data.len() <= INLINE_MAX {
        return Ok(descriptor(LVAL_INLINE, data.len(), 0));
    }
    let Some(maps) = maps.filter(|m| m.owned != 0) else {
        return Err(WriteError::Unsupported(format!(
            "a long value of {} bytes in a column with no long-value pages map",
            data.len()
        )));
    };
    s.staged(|s| {
        if data.len() <= SINGLE_MAX {
            let pg_row = put_row(s, maps, data)?;
            return Ok(descriptor(LVAL_SINGLE_PAGE, data.len(), pg_row));
        }
        let (mut first, mut prev) = (0u32, 0u32);
        for chunk in data.chunks(CHUNK) {
            let mut row = Vec::with_capacity(4 + chunk.len());
            row.extend_from_slice(&[0; 4]);
            row.extend_from_slice(chunk);
            let pg_row = put_alone(s, maps, &row)?;
            if prev == 0 {
                first = pg_row;
            } else {
                link(s, prev, pg_row)?;
            }
            prev = pg_row;
        }
        Ok(descriptor(0, data.len(), first))
    })
}
