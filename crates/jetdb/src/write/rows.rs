//! Strict decode of one Jet4/ACE row against its table definition.
//!
//! The read path turns a row it cannot decode into a skipped row or a `Null`;
//! here every irregularity is a defect.

use std::collections::{BTreeMap, BTreeSet};

use super::fsck::{Defect, FindingKind};
use super::keys::Raw;
use super::lval;
use super::pages::Pages;
use crate::encoding::{self, TextEncoding};
use crate::format::ColumnType;
use crate::table::{ColumnDef, TableDef};

/// What the checker keeps of a decoded column value.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Cell {
    Null,
    Int(i64),
    Text(String),
    Other,
}

impl Cell {
    pub fn int(&self) -> Option<i64> {
        match self {
            Self::Int(v) => Some(*v),
            _ => None,
        }
    }
}

fn bad(detail: String) -> Defect {
    Defect {
        kind: FindingKind::RowDecode,
        detail,
    }
}

/// A row split into its parts.
struct Cracked<'a> {
    row: &'a [u8],
    col_count: usize,
    null_mask: &'a [u8],
    /// Where fixed data may reach: the offset table, or the null mask.
    fixed_end: usize,
    /// Offsets of the variable columns, then the end of the variable data.
    var_offsets: Vec<usize>,
}

fn u16_at(b: &[u8], pos: usize) -> usize {
    usize::from(u16::from_le_bytes([b[pos], b[pos + 1]]))
}

fn crack(row: &[u8], has_var_cols: bool) -> Result<Cracked<'_>, Defect> {
    if row.len() < 2 {
        return Err(bad(format!("row is {} bytes", row.len())));
    }
    let col_count = u16_at(row, 0);
    let mask_len = col_count.div_ceil(8);
    let Some(mask_start) = row.len().checked_sub(mask_len).filter(|&s| s >= 2) else {
        return Err(bad(format!(
            "row of {} bytes has no room for the null mask of {col_count} columns",
            row.len()
        )));
    };
    let null_mask = &row[mask_start..];
    if !has_var_cols {
        return Ok(Cracked {
            row,
            col_count,
            null_mask,
            fixed_end: mask_start,
            var_offsets: Vec::new(),
        });
    }
    let Some(vcc_pos) = mask_start.checked_sub(2).filter(|&p| p >= 2) else {
        return Err(bad("row has no room for the variable column count".into()));
    };
    let var_count = u16_at(row, vcc_pos);
    // var_count + 1 offsets, the last being the end of the data, are stored
    // in reverse order just before the count.
    let table_len = 2 * (var_count + 1);
    let Some(table_start) = vcc_pos.checked_sub(table_len).filter(|&p| p >= 2) else {
        return Err(bad(format!(
            "variable offset table of {} entries does not fit in the row",
            var_count + 1
        )));
    };
    let var_offsets: Vec<usize> = (0..=var_count)
        .map(|i| u16_at(row, vcc_pos - 2 - 2 * i))
        .collect();
    for (i, pair) in var_offsets.windows(2).enumerate() {
        if pair[0] > pair[1] {
            return Err(bad(format!(
                "variable column {i} starts at {}, after the {} that ends it",
                pair[0], pair[1]
            )));
        }
    }
    if var_offsets[var_count] > table_start {
        return Err(bad(format!(
            "variable data ends at {}, inside the offset table at {table_start}",
            var_offsets[var_count]
        )));
    }
    Ok(Cracked {
        row,
        col_count,
        null_mask,
        fixed_end: table_start,
        var_offsets,
    })
}

impl Cracked<'_> {
    /// Whether the null mask marks the column present; a column the row is
    /// too short to have counts as absent.
    fn present(&self, col_num: u16) -> bool {
        let n = usize::from(col_num);
        n < self.col_count && self.null_mask[n / 8] & (1 << (n % 8)) != 0
    }
}

fn fixed_len(col: &ColumnDef) -> usize {
    col.col_type
        .fixed_size()
        .unwrap_or(usize::from(col.col_size))
}

fn read_int(bytes: &[u8], signed: bool) -> i64 {
    let mut buf = [0u8; 8];
    buf[..bytes.len()].copy_from_slice(bytes);
    let v = u64::from_le_bytes(buf);
    if signed && !bytes.is_empty() {
        let shift = 64 - 8 * bytes.len() as u32;
        ((v << shift) as i64) >> shift
    } else {
        v as i64
    }
}

/// Decode `row`, a live row of the table `def`; `lval_pages` maps a column
/// number to the long-value pages the column owns.
pub(super) fn decode(
    pc: &mut Pages,
    def: &TableDef,
    lval_pages: &BTreeMap<u16, BTreeSet<u32>>,
    row: &[u8],
) -> Result<Vec<Cell>, Defect> {
    let has_var_cols = def.columns.iter().any(|c| !c.is_fixed);
    let cracked = crack(row, has_var_cols)?;
    let empty = BTreeSet::new();
    let mut cells = Vec::with_capacity(def.columns.len());
    for col in &def.columns {
        let present = cracked.present(col.col_num);
        if col.col_type == ColumnType::Boolean && (col.is_fixed || !col.is_calculated) {
            cells.push(Cell::Other);
            continue;
        }
        if !present {
            cells.push(Cell::Null);
            continue;
        }
        let cell = if col.is_fixed {
            fixed_cell(&cracked, col)?
        } else {
            let pages = lval_pages.get(&col.col_num).unwrap_or(&empty);
            var_cell(pc, &cracked, col, def.text_encoding, pages)?
        };
        cells.push(cell);
    }
    Ok(cells)
}

/// The raw content of the fixed-size `cols` of the live row `row`, for key
/// encoding. A boolean is its null-mask bit. A numeric column that a file
/// stores as a variable column is read from its variable data.
pub(super) fn key_columns<'r>(
    row: &'r [u8],
    has_var_cols: bool,
    cols: &[&ColumnDef],
) -> Result<Vec<Raw<'r>>, Defect> {
    let cracked = crack(row, has_var_cols)?;
    let mut out = Vec::with_capacity(cols.len());
    for col in cols {
        let present = cracked.present(col.col_num);
        out.push(if col.col_type == ColumnType::Boolean {
            Raw::Boolean(present)
        } else if !present {
            Raw::Null
        } else if col.is_fixed {
            let start = 2 + usize::from(col.fixed_offset);
            let end = start + fixed_len(col);
            if end > cracked.fixed_end {
                return Err(bad(format!(
                    "fixed column {} needs bytes {start}..{end}, the fixed data ends at {}",
                    col.name, cracked.fixed_end
                )));
            }
            Raw::Bytes(&row[start..end])
        } else {
            let k = usize::from(col.var_col_num);
            if k + 1 >= cracked.var_offsets.len() {
                return Err(bad(format!(
                    "variable column {} has no offset entry",
                    col.name
                )));
            }
            Raw::Bytes(&row[cracked.var_offsets[k]..cracked.var_offsets[k + 1]])
        });
    }
    Ok(out)
}

/// Whether the null mask of `row` marks each of the columns `col_nums` absent.
pub(super) fn null_columns(
    row: &[u8],
    has_var_cols: bool,
    col_nums: &[u16],
) -> Result<Vec<bool>, Defect> {
    let cracked = crack(row, has_var_cols)?;
    Ok(col_nums.iter().map(|&c| !cracked.present(c)).collect())
}

fn fixed_cell(cracked: &Cracked, col: &ColumnDef) -> Result<Cell, Defect> {
    let start = 2 + usize::from(col.fixed_offset);
    let end = start + fixed_len(col);
    if end > cracked.fixed_end {
        return Err(bad(format!(
            "fixed column {} needs bytes {start}..{end}, the fixed data ends at {}",
            col.name, cracked.fixed_end
        )));
    }
    let bytes = &cracked.row[start..end];
    Ok(match col.col_type {
        ColumnType::Byte => Cell::Int(read_int(bytes, false)),
        ColumnType::Int | ColumnType::Long | ColumnType::BigInt | ColumnType::ComplexType => {
            Cell::Int(read_int(bytes, true))
        }
        _ => Cell::Other,
    })
}

fn var_cell(
    pc: &mut Pages,
    cracked: &Cracked,
    col: &ColumnDef,
    text: TextEncoding,
    pages: &BTreeSet<u32>,
) -> Result<Cell, Defect> {
    let k = usize::from(col.var_col_num);
    if k + 1 >= cracked.var_offsets.len() {
        return Err(bad(format!(
            "variable column {} (number {k}) has no offset entry, the row has {}",
            col.name,
            cracked.var_offsets.len().saturating_sub(1)
        )));
    }
    let data = &cracked.row[cracked.var_offsets[k]..cracked.var_offsets[k + 1]];
    if col.is_calculated {
        return Ok(Cell::Other);
    }
    match col.col_type {
        ColumnType::Text => encoding::decode_text(data, text)
            .map(Cell::Text)
            .map_err(|_| bad(format!("text of column {} is not valid", col.name))),
        ColumnType::Memo | ColumnType::Ole if !data.is_empty() => {
            lval::check(pc, data, pages)?;
            Ok(Cell::Other)
        }
        ColumnType::Byte
        | ColumnType::Int
        | ColumnType::Long
        | ColumnType::BigInt
        | ColumnType::ComplexType
            if (1..=8).contains(&data.len()) =>
        {
            Ok(Cell::Int(read_int(data, true)))
        }
        _ => Ok(Cell::Other),
    }
}
