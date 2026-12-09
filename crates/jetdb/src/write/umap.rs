//! Strict decoding of usage maps, keeping the pages that host them.

use std::collections::BTreeSet;

use super::pages::{Pages, PAGE_SIZE};

/// Pages a type-0x05 bitmap page covers: 4092 bytes of bitmap, 8 bits each.
const BITS_PER_MAP_PAGE: u64 = ((PAGE_SIZE - 4) * 8) as u64;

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
