//! Strict decoding of usage maps, keeping the pages that host them.

use std::collections::BTreeSet;

use super::pages::{parse_data_page, Pages, PAGE_SIZE, TYPE_DATA};
use super::WriteError;

/// Pages a type-0x05 bitmap page covers: 4092 bytes of bitmap, 8 bits each.
const BITS_PER_MAP_PAGE: u64 = ((PAGE_SIZE - 4) * 8) as u64;
/// The same, as the divisor of a page number.
const MAP_PAGE_BITS: u32 = BITS_PER_MAP_PAGE as u32;

/// A decoded usage map.
#[derive(Debug, Clone)]
pub(super) struct UsageMap {
    /// Every page the map marks.
    pub pages: BTreeSet<u32>,
    /// The type-0x05 pages of a reference map; empty for an inline map.
    pub map_pages: Vec<u32>,
    /// The data page holding the row of the map.
    pub host: u32,
}

fn add_bits(
    out: &mut BTreeSet<u32>,
    bitmap: &[u8],
    first_page: u64,
    page_count: u32,
) -> Result<(), String> {
    for (i, &byte) in bitmap.iter().enumerate() {
        if byte == 0 {
            continue;
        }
        for bit in 0..8u64 {
            if byte & (1 << bit) != 0 {
                let page = first_page + 8 * i as u64 + bit;
                if page >= u64::from(page_count) {
                    return Err(format!(
                        "map marks page {page}, but the file has {page_count} pages"
                    ));
                }
                out.insert(page as u32);
            }
        }
    }
    Ok(())
}

/// Decode the usage map in the row `pg_row` points at.
pub(super) fn decode(pc: &mut Pages, pg_row: u32) -> Result<UsageMap, String> {
    let row = pc.row(pg_row)?;
    if row.slot.flags != 0 {
        return Err(format!(
            "map row {pg_row:#x} is flagged {:#x}",
            row.slot.flags
        ));
    }
    let bytes = row.bytes();
    let host = pg_row >> 8;
    let count = pc.count;
    let mut pages = BTreeSet::new();
    let mut map_pages = Vec::new();
    match bytes.first() {
        None => return Err(format!("map row {pg_row:#x} is empty")),
        Some(0) => {
            if bytes.len() < 5 {
                return Err(format!("inline map row {pg_row:#x} has no start page"));
            }
            let start = u32::from_le_bytes([bytes[1], bytes[2], bytes[3], bytes[4]]);
            add_bits(&mut pages, &bytes[5..], u64::from(start), count)?;
        }
        Some(1) => {
            let pointers = &bytes[1..];
            if !pointers.len().is_multiple_of(4) {
                return Err(format!(
                    "reference map row {pg_row:#x} holds {} pointer bytes, not a multiple of 4",
                    pointers.len()
                ));
            }
            for (i, chunk) in pointers.chunks_exact(4).enumerate() {
                let ptr = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                if ptr == 0 {
                    continue;
                }
                if map_pages.contains(&ptr) {
                    return Err(format!("reference map lists page {ptr} twice"));
                }
                let page = pc
                    .get(ptr)
                    .map_err(|e| format!("reference map pointer {i}: {e}"))?;
                if page.page_type() != 0x05 {
                    return Err(format!(
                        "reference map pointer {i} names page {ptr} of type {:#x}, not 0x05",
                        page.page_type()
                    ));
                }
                map_pages.push(ptr);
                add_bits(
                    &mut pages,
                    &page.bytes[4..],
                    i as u64 * BITS_PER_MAP_PAGE,
                    count,
                )?;
            }
        }
        Some(t) => return Err(format!("map row {pg_row:#x} has unsupported type {t}")),
    }
    Ok(UsageMap {
        pages,
        map_pages,
        host,
    })
}

// -- writers ---------------------------------------------------------------
//
// Pure edits of the bytes of a map row or a map page; the allocator in
// session.rs reads and writes the pages around them.

/// The byte range of row `row` of the data page `page`, for rewriting it in
/// place. The row must be a sound, unflagged, non-empty one.
pub(super) fn row_span(page: &[u8], row: usize) -> Result<(usize, usize), WriteError> {
    let bad = |why: &str| WriteError::Unsupported(format!("usage map row {row}: {why}"));
    if page.len() != PAGE_SIZE || page[0] != TYPE_DATA {
        return Err(bad("its page is not a data page"));
    }
    match parse_data_page(page).slots.get(row) {
        Some(s) if s.ok && s.flags == 0 && s.end > s.start => Ok((s.start, s.end)),
        _ => Err(bad("its slot is missing, flagged, empty or broken")),
    }
}

/// Set (`on`) or clear the bit of `page` in an inline map row
/// `[0][start u32][bitmap]`. `false`: the page is outside the range of the
/// map, and nothing changed. The global map has the same layout.
pub(super) fn inline_set(row: &mut [u8], page: u32, on: bool) -> bool {
    if row.len() < 5 {
        return false;
    }
    let start = u32::from_le_bytes([row[1], row[2], row[3], row[4]]);
    let Some(off) = page.checked_sub(start) else {
        return false;
    };
    let byte = 5 + (off / 8) as usize;
    if byte >= row.len() {
        return false;
    }
    if on {
        row[byte] |= 1 << (off % 8);
    } else {
        row[byte] &= !(1 << (off % 8));
    }
    true
}

/// Whether the bit of `page` is set in an inline map row `[0][start u32][bitmap]`;
/// `None`: the page is outside the range of the map.
pub(super) fn inline_bit(row: &[u8], page: u32) -> Option<bool> {
    if row.len() < 5 {
        return None;
    }
    let start = u32::from_le_bytes([row[1], row[2], row[3], row[4]]);
    let off = page.checked_sub(start)?;
    let byte = *row.get(5 + (off / 8) as usize)?;
    Some(byte & (1 << (off % 8)) != 0)
}

/// Bytes of page-1 free space `grow_global` leaves, so that Access can still
/// grow the global map itself.
const GLOBAL_RESERVE: usize = 64;

/// Mark page `n` allocated (its bit cleared: a set bit means free) in the
/// global map, row 0 of the data page 1 `page1`, growing the row the way
/// Access does when `n` lies past its coverage.
///
/// Growth (VM record `docs/vm-runs/2026-12-10-p1-verify.md`, "Global map
/// growth"): the coverage becomes `n + 1` rounded up to a multiple of 32
/// pages; the row keeps its bytes as a prefix and gains `0xFF` bytes (pages
/// past the end of the file read as free); the row's offset moves down by
/// the growth, and so does that of every other row, whose bytes are
/// unchanged; the page's free space shrinks by the growth.
///
/// Refused, with `page1` unchanged: a map that is not inline with start 0; a
/// page 1 with a flagged or broken slot or a free-space field that disagrees
/// with its slots; a page 1 left with under `GLOBAL_RESERVE` free bytes.
pub(super) fn grow_global(page1: &mut [u8], n: u32) -> Result<(), WriteError> {
    let bad = |why: &str| WriteError::Unsupported(format!("global usage map growth: {why}"));
    if page1.len() != PAGE_SIZE || page1[0] != TYPE_DATA {
        return Err(bad("page 1 is not a data page"));
    }
    let parsed = parse_data_page(page1);
    let free = match parsed.computed_free {
        Some(f) if usize::from(parsed.free) == f => f,
        _ => return Err(bad("the slots or free space of page 1 are unsound")),
    };
    if parsed.slots.iter().any(|s| !s.ok || s.flags != 0) {
        return Err(bad("page 1 has a flagged or broken slot"));
    }
    let Some(row0) = parsed.slots.first().filter(|s| s.end > s.start + 4) else {
        return Err(bad("page 1 has no global map row"));
    };
    let (start, end) = (row0.start, row0.end);
    if page1[start] != 0 || page1[start + 1..start + 5] != [0; 4] {
        return Err(bad("the map is not inline with start 0"));
    }
    if inline_set(&mut page1[start..end], n, false) {
        return Ok(());
    }
    let covered = (end - start - 5) as u64 * 8;
    let new_coverage = (u64::from(n) + 1).next_multiple_of(32);
    // `n` is past the coverage, so the growth is at least 4 bytes.
    let k = ((new_coverage - covered) / 8) as usize;
    if free < k + GLOBAL_RESERVE {
        return Err(bad(&format!(
            "page 1 has {free} free bytes, the growth needs {k} and a reserve of {GLOBAL_RESERVE}"
        )));
    }
    let lowest = parsed.slots.iter().map(|s| s.start).min().unwrap_or(start);
    // Every row moves down by k; the old bytes of row 0 end up as the prefix
    // of the longer row, and the top k bytes are the new bitmap.
    page1.copy_within(lowest..PAGE_SIZE, lowest - k);
    page1[PAGE_SIZE - k..].fill(0xFF);
    for (i, s) in parsed.slots.iter().enumerate() {
        let at = 14 + 2 * i;
        page1[at..at + 2].copy_from_slice(&((s.start - k) as u16).to_le_bytes());
    }
    page1[2..4].copy_from_slice(&((free - k) as u16).to_le_bytes());
    if !inline_set(&mut page1[start - k..], n, false) {
        return Err(bad(&format!("the grown map does not reach page {n}")));
    }
    Ok(())
}

/// Every page an inline map row marks.
pub(super) fn inline_pages(row: &[u8]) -> Result<BTreeSet<u32>, WriteError> {
    let overflow = || WriteError::Unsupported("an inline usage map past the page numbers".into());
    if row.len() < 5 {
        return Err(overflow());
    }
    let start = u32::from_le_bytes([row[1], row[2], row[3], row[4]]);
    let mut pages = BTreeSet::new();
    for (i, &byte) in row[5..].iter().enumerate() {
        for bit in 0..8u32 {
            if byte & (1 << bit) != 0 {
                let off = u32::try_from(i)
                    .ok()
                    .and_then(|i| i.checked_mul(8))
                    .and_then(|o| o.checked_add(bit))
                    .and_then(|o| o.checked_add(start))
                    .ok_or_else(overflow)?;
                pages.insert(off);
            }
        }
    }
    Ok(pages)
}

/// Turn the inline map row into an empty reference map row of the same
/// length: `[1][u32 pointers, all 0]`. `pages` are the pages it marked; the
/// caller adds them again. Refused when the length is no whole number of
/// pointers, or when the pointers cannot reach the highest of `pages`.
pub(super) fn promote_to_reference(
    row: &mut [u8],
    pages: &BTreeSet<u32>,
) -> Result<(), WriteError> {
    if row.first() != Some(&0) {
        return Err(WriteError::Unsupported("promoting a non-inline map".into()));
    }
    let body = row.len() - 1;
    if !body.is_multiple_of(4) {
        return Err(WriteError::Unsupported(
            "an inline usage map whose length is no whole number of pointers".into(),
        ));
    }
    if let Some(&max) = pages.last() {
        if (max / MAP_PAGE_BITS) as usize >= body / 4 {
            return Err(WriteError::Unsupported(
                "an inline usage map too short to promote".into(),
            ));
        }
    }
    row.fill(0);
    row[0] = 1;
    Ok(())
}

/// The pointer slot of `page` in the reference map row `[1][pointers]`, and
/// the page it holds (0: none yet).
pub(super) fn reference_slot(row: &[u8], page: u32) -> Result<(usize, u32), WriteError> {
    let i = (page / MAP_PAGE_BITS) as usize;
    if i >= (row.len() - 1) / 4 {
        return Err(WriteError::Unsupported(
            "a usage map row with no pointer for the page".into(),
        ));
    }
    let at = 1 + 4 * i;
    let ptr = u32::from_le_bytes([row[at], row[at + 1], row[at + 2], row[at + 3]]);
    Ok((i, ptr))
}

/// Store `ptr` in slot `slot` of the reference map row.
pub(super) fn set_pointer(row: &mut [u8], slot: usize, ptr: u32) {
    row[1 + 4 * slot..5 + 4 * slot].copy_from_slice(&ptr.to_le_bytes());
}

/// A type-0x05 bitmap page with no page marked.
pub(super) fn new_map_page() -> Vec<u8> {
    let mut page = vec![0u8; PAGE_SIZE];
    page[0] = 0x05;
    page[1] = 0x01;
    page
}

/// Mark `page` in the type-0x05 bitmap page `map` of its slot.
pub(super) fn map_page_set(map: &mut [u8], page: u32) {
    let bit = page % MAP_PAGE_BITS;
    map[4 + (bit / 8) as usize] |= 1 << (bit % 8);
}

/// Clear the bit of `page` in the type-0x05 bitmap page `map` of its slot.
pub(super) fn map_page_clear(map: &mut [u8], page: u32) {
    let bit = page % MAP_PAGE_BITS;
    map[4 + (bit / 8) as usize] &= !(1 << (bit % 8));
}

/// Whether the bit of `page` is set in the type-0x05 bitmap page `map` of its
/// slot.
pub(super) fn map_page_has(map: &[u8], page: u32) -> bool {
    let bit = page % MAP_PAGE_BITS;
    map[4 + (bit / 8) as usize] & (1 << (bit % 8)) != 0
}
