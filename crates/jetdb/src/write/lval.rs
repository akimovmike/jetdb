//! Strict walk of a long value (memo / OLE) from the raw bytes of its row.

use std::collections::BTreeSet;

use super::fsck::{Defect, FindingKind};
use super::pages::{Pages, FLAG_DELETED};

const LVAL_INLINE: u32 = 0x8000_0000;
const LVAL_SINGLE_PAGE: u32 = 0x4000_0000;
const LVAL_TYPE_MASK: u32 = 0xC000_0000;
/// `[length with type bits][pg_row][unknown]`, before inline data.
const HEADER: usize = 12;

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
    Ok(total)
}
