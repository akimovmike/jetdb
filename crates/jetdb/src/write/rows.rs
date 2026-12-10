//! Strict decode of one Jet4/ACE row against its table definition.
//!
//! The read path turns a row it cannot decode into a skipped row or a `Null`;
//! here every irregularity is a defect.

use std::collections::{BTreeMap, BTreeSet};

use super::fsck::{Defect, FindingKind};
use super::keys::Raw;
use super::lval;
use super::pages::Pages;
use super::WriteError;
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

/// The longest row Access writes in a Jet4/ACE data page (Jackcess
/// `Jet4Format.defineMaxRowSize`).
pub(super) const MAX_ROW: usize = 4060;

/// What a value encoder hands to [`RawRow::set`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Encoded {
    /// The bytes of a fixed-size column.
    Fixed(Vec<u8>),
    /// The bytes of a variable-length column.
    Var(Vec<u8>),
    /// A Boolean, which lives in the null mask alone.
    Bool(bool),
    /// The payload of a Memo or OLE column; the long-value writer turns it
    /// into the descriptor that goes in the row.
    Long(Vec<u8>),
    Null,
}

/// Whether the table definition and its columns agree on what a row looks
/// like: the rows have an offset table exactly when some column is variable,
/// and every column number is below the column count of a row (`max_cols`).
pub(super) fn check_var_rule(
    def: &TableDef,
    max_cols: u16,
    var_cols: u16,
) -> Result<(), WriteError> {
    let refuse = |why: String| {
        Err(WriteError::Unsupported(format!(
            "table {}: {why}",
            def.name
        )))
    };
    let has_var = def.columns.iter().any(|c| !c.is_fixed);
    if has_var != (var_cols > 0) {
        return refuse(format!(
            "the table definition has {var_cols} variable columns but the columns {} one",
            if has_var { "include" } else { "lack" }
        ));
    }
    if let Some(c) = def.columns.iter().find(|c| c.col_num >= max_cols) {
        return refuse(format!(
            "column {} is number {}, the table definition has room for {max_cols}",
            c.name, c.col_num
        ));
    }
    Ok(())
}

/// A row as the parts [`crack`] finds, with no knowledge of columns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RawRow {
    pub col_count: u16,
    /// `row[2..]` up to the first variable column (up to the null mask
    /// without variable columns): the whole fixed area, with the gaps and
    /// the bytes of deleted columns Access leaves in it.
    pub head: Vec<u8>,
    /// The data of each variable column of the row, by variable column number.
    pub vars: Vec<Vec<u8>>,
    /// The bytes between the end of the variable data and the offset table.
    pub gap: Vec<u8>,
    pub mask: Vec<u8>,
    /// Whether the table has variable columns, so the row has an offset table.
    pub has_var: bool,
}

/// Split `row` into its positional parts. With variable columns the first
/// variable offset must lie in `2..=` the start of the offset table, which
/// [`crack`] does not check and the slice below needs.
pub(super) fn raw_row(row: &[u8], has_var_cols: bool) -> Result<RawRow, Defect> {
    let c = crack(row, has_var_cols)?;
    let col_count = u16::from_le_bytes([row[0], row[1]]);
    let mask_start = row.len() - c.null_mask.len();
    let mask = c.null_mask.to_vec();
    if !has_var_cols {
        return Ok(RawRow {
            col_count,
            head: row[2..mask_start].to_vec(),
            vars: Vec::new(),
            gap: Vec::new(),
            mask,
            has_var: false,
        });
    }
    let first = c.var_offsets[0];
    if first < 2 || first > c.fixed_end {
        return Err(bad(format!(
            "variable data starts at {first}, outside 2..={}",
            c.fixed_end
        )));
    }
    let vars = c
        .var_offsets
        .windows(2)
        .map(|w| row[w[0]..w[1]].to_vec())
        .collect();
    let eod = c.var_offsets[c.var_offsets.len() - 1];
    Ok(RawRow {
        col_count,
        head: row[2..first].to_vec(),
        vars,
        gap: row[eod..c.fixed_end].to_vec(),
        mask,
        has_var: true,
    })
}

/// The byte of the null mask and the bit in it that belong to a column.
fn mask_bit(col_num: usize) -> (usize, u8) {
    (col_num / 8, 1 << (col_num % 8))
}

impl RawRow {
    /// The row bytes: the exact inverse of [`raw_row`]. The end of the
    /// variable data is written before the offsets, ahead of `gap`.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.len());
        out.extend_from_slice(&self.col_count.to_le_bytes());
        out.extend_from_slice(&self.head);
        if self.has_var {
            let mut offsets = vec![out.len() as u16];
            for v in &self.vars {
                out.extend_from_slice(v);
                offsets.push(out.len() as u16);
            }
            out.extend_from_slice(&self.gap);
            for off in offsets.iter().rev() {
                out.extend_from_slice(&off.to_le_bytes());
            }
            out.extend_from_slice(&(self.vars.len() as u16).to_le_bytes());
        }
        out.extend_from_slice(&self.mask);
        out
    }

    /// The length of [`to_bytes`](Self::to_bytes).
    pub fn len(&self) -> usize {
        let table = if self.has_var {
            2 * (self.vars.len() + 2)
        } else {
            0
        };
        2 + self.head.len()
            + self.vars.iter().map(Vec::len).sum::<usize>()
            + self.gap.len()
            + table
            + self.mask.len()
    }

    /// Grow the row to `len` bytes by lengthening `gap`, which sits behind the
    /// end of the variable data, or without variable columns the end of
    /// `head`: an in-place rewrite then keeps the span of the old row
    /// (Jackcess `padRowBuffer`). A row that is long enough, or a `len` past
    /// [`MAX_ROW`], is left alone.
    pub fn pad_to(&mut self, len: usize) {
        let now = self.len();
        if now >= len || len > MAX_ROW {
            return;
        }
        let extra = len - now;
        let tail = if self.has_var {
            &mut self.gap
        } else {
            &mut self.head
        };
        tail.resize(tail.len() + extra, 0);
    }

    /// Store `value` for `col` of the table `table`. This is the only place
    /// that knows which bytes a column owns; every other byte of the row is
    /// kept.
    ///
    /// A Boolean has only its mask bit. A fixed column owns
    /// `head[fixed_offset..][..len]`, a variable one `vars[var_col_num]`; the
    /// readers choose the area by `is_fixed` as well (`data.rs`
    /// `read_column_value`). NULL clears the mask bit and zeroes or empties
    /// the column's bytes.
    ///
    /// Refuses a column the row is too short to have (rows written before the
    /// column was added are not widened), a value of the wrong kind for the
    /// column, a Text, Binary, Memo or OLE column stored as fixed (the readers
    /// decode none of them there), and a row that would pass [`MAX_ROW`] by
    /// this change. A fixed-size type stored as variable takes its fixed
    /// bytes in the variable slot.
    pub fn set(&mut self, table: &str, col: &ColumnDef, value: Encoded) -> Result<(), WriteError> {
        let refuse = |why: String| {
            Err(WriteError::Unsupported(format!(
                "table {table}, column {}: {why}",
                col.name
            )))
        };
        let n = usize::from(col.col_num);
        if n >= usize::from(self.col_count) || n / 8 >= self.mask.len() {
            return refuse(format!(
                "the row has {} columns, this is column number {n}",
                self.col_count
            ));
        }
        let (byte, bit) = mask_bit(n);
        let is_bool = col.col_type == ColumnType::Boolean && (col.is_fixed || !col.is_calculated);
        if is_bool {
            let on = match value {
                Encoded::Bool(b) => b,
                Encoded::Null => false,
                _ => return refuse("a Boolean takes a Boolean value".into()),
            };
            self.mask[byte] = if on {
                self.mask[byte] | bit
            } else {
                self.mask[byte] & !bit
            };
            return Ok(());
        }
        let fixed_type = col.col_type.fixed_size().is_some();
        if col.is_fixed && !fixed_type {
            return refuse(format!(
                "a {:?} column stored as fixed, which the readers do not decode",
                col.col_type
            ));
        }
        let present = !matches!(value, Encoded::Null);
        if col.is_fixed {
            let len = fixed_len(col);
            let start = usize::from(col.fixed_offset);
            let Some(area) = self.head.get_mut(start..start + len) else {
                return refuse(format!(
                    "the fixed data of the row ends at {}, the column needs {start}..{}",
                    self.head.len(),
                    start + len
                ));
            };
            match value {
                Encoded::Fixed(bytes) if bytes.len() == len => area.copy_from_slice(&bytes),
                Encoded::Fixed(bytes) => {
                    return refuse(format!("{} bytes for a column of {len}", bytes.len()))
                }
                Encoded::Null => area.fill(0),
                _ => return refuse("a fixed column takes fixed bytes or NULL".into()),
            }
        } else {
            let k = usize::from(col.var_col_num);
            let Some(old) = self.vars.get(k).map(Vec::len) else {
                return refuse(format!(
                    "the row has {} variable columns, this is number {k}",
                    self.vars.len()
                ));
            };
            // A fixed-size type that a file stores as a variable column
            // (a GUID Access made through DDL, system tables) is read from
            // the variable data by `stored_value`, so its fixed bytes go
            // there.
            let bytes = match value {
                Encoded::Var(bytes) if !fixed_type => bytes,
                Encoded::Fixed(bytes) if fixed_type && bytes.len() == fixed_len(col) => bytes,
                Encoded::Fixed(bytes) if fixed_type => {
                    return refuse(format!(
                        "{} bytes for a column of {}",
                        bytes.len(),
                        fixed_len(col)
                    ))
                }
                Encoded::Null => Vec::new(),
                _ => return refuse("a variable column takes variable bytes or NULL".into()),
            };
            let after = self.len() - old + bytes.len();
            if bytes.len() > old && after > MAX_ROW {
                return refuse(format!("the row would be {after} bytes, over {MAX_ROW}"));
            }
            self.vars[k] = bytes;
        }
        if present {
            self.mask[byte] |= bit;
        } else {
            self.mask[byte] &= !bit;
        }
        Ok(())
    }

    /// The row to start an insert from: `max_cols` columns (tdef +41), the
    /// fixed area as long as the highest non-Boolean fixed column reaches,
    /// `var_cols` (tdef +43) empty variable slots, no gap, every column NULL.
    ///
    /// A Boolean takes no bytes of the fixed area, whatever offset the tdef
    /// gives it; Access writes the same (docs/write-plan-p2.md, Semantics 2).
    ///
    /// Refuses a table whose variable columns disagree with `var_cols`, a
    /// column number past `max_cols`, two non-Boolean fixed columns that
    /// overlap, a table with no non-Boolean column, and a row over
    /// [`MAX_ROW`].
    pub fn empty(def: &TableDef, max_cols: u16, var_cols: u16) -> Result<Self, WriteError> {
        let refuse = |why: String| {
            Err(WriteError::Unsupported(format!(
                "table {}: {why}",
                def.name
            )))
        };
        check_var_rule(def, max_cols, var_cols)?;
        let has_var = def.columns.iter().any(|c| !c.is_fixed);
        if def
            .columns
            .iter()
            .all(|c| c.col_type == ColumnType::Boolean)
        {
            return refuse("it has no column but Booleans, whose layout is not understood".into());
        }
        let mut ranges: Vec<(usize, usize, &str)> = def
            .columns
            .iter()
            .filter(|c| c.is_fixed && c.col_type != ColumnType::Boolean)
            .map(|c| {
                let start = usize::from(c.fixed_offset);
                (start, start + fixed_len(c), c.name.as_str())
            })
            .collect();
        ranges.sort();
        if let Some(w) = ranges.windows(2).find(|w| w[0].1 > w[1].0) {
            return refuse(format!("fixed columns {} and {} overlap", w[0].2, w[1].2));
        }
        let head = ranges.iter().map(|r| r.1).max().unwrap_or(0);
        let row = Self {
            col_count: max_cols,
            head: vec![0; head],
            vars: vec![Vec::new(); usize::from(var_cols)],
            gap: Vec::new(),
            mask: vec![0; usize::from(max_cols).div_ceil(8)],
            has_var,
        };
        if row.len() > MAX_ROW {
            return refuse(format!(
                "an empty row is {} bytes, over {MAX_ROW}",
                row.len()
            ));
        }
        Ok(row)
    }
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

#[cfg(test)]
#[path = "tests_rows.rs"]
pub(in crate::write) mod tests_rows;
