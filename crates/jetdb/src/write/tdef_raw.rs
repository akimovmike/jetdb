//! A raw parse of a Jet4/ACE table definition, keeping what the read model
//! drops: every real-index section, the free-space map pointer, the chain of
//! pages, and the usage maps of the long-value columns.

use std::collections::BTreeSet;

use super::pages::Pages;

pub(super) const TYPE_TDEF: u8 = 0x02;

// Offsets from the start of the tdef buffer (docs/write-format-notes.md).
pub(super) const ROW_COUNT: usize = 16;
pub(super) const MAX_COLS: usize = 41;
pub(super) const VAR_COLS: usize = 43;
pub(super) const COLS: usize = 45;
pub(super) const LOGICAL_IDXS: usize = 47;
pub(super) const REAL_IDXS: usize = 51;
pub(super) const OWNED_MAP: usize = 55;
pub(super) const FREE_MAP: usize = 59;
pub(super) const COUNT_BLOCKS: usize = 63;
pub(super) const COUNT_BLOCK_LEN: usize = 12;
pub(super) const COLUMN_LEN: usize = 25;
/// Bytes of a column entry that hold the sort order: 11-12 LCID (u16 LE),
/// 13 collation variant, 14 version (`ColumnImpl.readSortOrder`).
pub(super) const SORT: std::ops::Range<usize> = 11..15;
pub(super) const REAL_IDX_LEN: usize = 52;
pub(super) const LOGICAL_IDX_LEN: usize = 28;
/// Slots for the columns of an index.
pub(super) const IDX_SLOTS: usize = 10;

#[derive(Debug, Clone)]
pub(super) struct RawColumn {
    pub col_num: u16,
    /// Column-entry bytes 11..15: LCID (u16 LE, bytes 0-1), collation
    /// variant (byte 2), version (byte 3). Meaningful only for Text and Memo
    /// columns; for other types these bytes mean something else (precision,
    /// scale, flags) and must not be read as a sort order.
    pub sort: [u8; 4],
}

#[derive(Debug, Clone)]
pub(super) struct RawRealIdx {
    /// `(column number, order byte)` of each used slot.
    pub cols: Vec<(u16, u8)>,
    pub usage_map: u32,
    pub root: u32,
    /// The flag byte: 0x01 unique, 0x02 nulls are not indexed.
    pub flags: u8,
}

#[derive(Debug, Clone)]
pub(super) struct RawLogicalIdx {
    pub name_index: usize,
    /// The real index this logical one is stored in.
    pub real: u32,
    pub index_type: u8,
}

#[derive(Debug, Clone)]
pub(super) struct RawLval {
    pub col_num: u16,
    pub owned: u32,
    pub free: u32,
}

#[derive(Debug, Clone)]
pub(super) struct RawTdef {
    /// The pages of the tdef chain, first page first.
    pub chain: Vec<u32>,
    pub num_rows: u32,
    pub num_real_idxs: u32,
    /// Column slots a row has: the highest column number ever used, plus one.
    pub max_cols: u16,
    /// Variable columns of the table: the offset entries a new row carries.
    pub var_cols: u16,
    pub owned_map: u32,
    pub free_map: u32,
    pub columns: Vec<RawColumn>,
    pub real_idxs: Vec<RawRealIdx>,
    pub logical: Vec<RawLogicalIdx>,
    pub lval: Vec<RawLval>,
}

struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl Cursor<'_> {
    fn take(&mut self, n: usize) -> Result<&[u8], String> {
        let end = self
            .pos
            .checked_add(n)
            .filter(|&end| end <= self.buf.len())
            .ok_or_else(|| {
                format!(
                    "table definition ends at {} but a field needs bytes {}..{}",
                    self.buf.len(),
                    self.pos,
                    self.pos.saturating_add(n)
                )
            })?;
        let out = &self.buf[self.pos..end];
        self.pos = end;
        Ok(out)
    }

    fn u16(&mut self) -> Result<u16, String> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    fn u32(&mut self) -> Result<u32, String> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
}

pub(super) fn u16_at(b: &[u8], pos: usize) -> u16 {
    u16::from_le_bytes([b[pos], b[pos + 1]])
}

pub(super) fn u32_at(b: &[u8], pos: usize) -> u32 {
    u32::from_le_bytes([b[pos], b[pos + 1], b[pos + 2], b[pos + 3]])
}

/// Parse the table definition starting at page `tdef_page`.
pub(super) fn parse(pc: &mut Pages, tdef_page: u32) -> Result<RawTdef, String> {
    let (chain, buf) = read_chain(pc, tdef_page)?;
    if buf.len() < COUNT_BLOCKS {
        return Err(format!("table definition is {} bytes", buf.len()));
    }
    let num_cols = u16_at(&buf, COLS);
    let num_idxs = u32_at(&buf, LOGICAL_IDXS);
    let num_real_idxs = u32_at(&buf, REAL_IDXS);

    let mut cur = Cursor {
        buf: &buf,
        pos: COUNT_BLOCKS,
    };
    // Each count is checked against the buffer by `take`, so a hostile
    // count fails here instead of allocating.
    let blocks = (num_real_idxs as usize)
        .checked_mul(COUNT_BLOCK_LEN)
        .ok_or("real index count overflows")?;
    cur.take(blocks)?;

    let mut columns = Vec::new();
    for _ in 0..num_cols {
        let entry = cur.take(COLUMN_LEN)?;
        columns.push(RawColumn {
            col_num: u16_at(entry, 5),
            sort: [
                entry[SORT.start],
                entry[SORT.start + 1],
                entry[SORT.start + 2],
                entry[SORT.start + 3],
            ],
        });
    }
    skip_names(&mut cur, usize::from(num_cols))?;

    let mut real_idxs = Vec::new();
    for _ in 0..num_real_idxs {
        let sec = cur.take(REAL_IDX_LEN)?;
        let cols = (0..IDX_SLOTS)
            .map(|k| (u16_at(sec, 4 + 3 * k), sec[6 + 3 * k]))
            .filter(|&(col, _)| col != 0xFFFF)
            .collect();
        real_idxs.push(RawRealIdx {
            cols,
            usage_map: u32_at(sec, 34),
            root: u32_at(sec, 38),
            flags: sec[46],
        });
    }

    let mut logical = Vec::new();
    for i in 0..num_idxs {
        let sec = cur.take(LOGICAL_IDX_LEN)?;
        logical.push(RawLogicalIdx {
            name_index: i as usize,
            real: u32_at(sec, 8),
            index_type: sec[23],
        });
    }
    skip_names(&mut cur, num_idxs as usize)?;

    let mut lval = Vec::new();
    loop {
        let col_num = cur
            .u16()
            .map_err(|_| "long-value map list has no 0xFFFF terminator".to_string())?;
        if col_num == 0xFFFF {
            break;
        }
        lval.push(RawLval {
            col_num,
            owned: cur.u32()?,
            free: cur.u32()?,
        });
    }

    Ok(RawTdef {
        chain,
        num_rows: u32_at(&buf, ROW_COUNT),
        num_real_idxs,
        max_cols: u16_at(&buf, MAX_COLS),
        var_cols: u16_at(&buf, VAR_COLS),
        owned_map: u32_at(&buf, OWNED_MAP),
        free_map: u32_at(&buf, FREE_MAP),
        columns,
        real_idxs,
        logical,
        lval,
    })
}

fn skip_names(cur: &mut Cursor, count: usize) -> Result<(), String> {
    for _ in 0..count {
        let len = usize::from(cur.u16()?);
        cur.take(len)?;
    }
    Ok(())
}

/// The pages of the chain and its bytes: the first page whole, each later
/// page without its 8-byte header.
fn read_chain(pc: &mut Pages, tdef_page: u32) -> Result<(Vec<u32>, Vec<u8>), String> {
    let mut chain = vec![tdef_page];
    let mut seen = BTreeSet::from([tdef_page]);
    let first = pc
        .get(tdef_page)
        .map_err(|e| format!("tdef page {tdef_page}: {e}"))?;
    if first.page_type() != TYPE_TDEF {
        return Err(format!(
            "page {tdef_page} has type {:#x}, not a table definition",
            first.page_type()
        ));
    }
    let mut buf = first.bytes.clone();
    let mut next = u32_at(&first.bytes, 4);
    while next != 0 {
        if !seen.insert(next) {
            return Err(format!("tdef chain returns to page {next}"));
        }
        if chain.len() >= pc.count as usize {
            return Err("tdef chain is longer than the file".to_string());
        }
        let page = pc
            .get(next)
            .map_err(|e| format!("tdef chain page {next}: {e}"))?;
        if page.page_type() != TYPE_TDEF {
            return Err(format!(
                "tdef chain page {next} has type {:#x}",
                page.page_type()
            ));
        }
        buf.extend_from_slice(&page.bytes[8..]);
        chain.push(next);
        next = u32_at(&page.bytes, 4);
    }
    Ok((chain, buf))
}

impl RawTdef {
    /// What is inconsistent in the index sections: a logical index stored in
    /// a real index that does not exist, or an index column the table lacks.
    pub fn index_problems(&self) -> Vec<String> {
        let mut out = Vec::new();
        for l in &self.logical {
            if l.real >= self.num_real_idxs {
                out.push(format!(
                    "logical index {} (type {}) names real index {}, but there are {}",
                    l.name_index, l.index_type, l.real, self.num_real_idxs
                ));
            }
        }
        for (i, r) in self.real_idxs.iter().enumerate() {
            for &(col, _) in &r.cols {
                if !self.columns.iter().any(|c| c.col_num == col) {
                    out.push(format!(
                        "real index {i} uses column {col}, which does not exist"
                    ));
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::io::Cursor;
    use std::path::Path;

    use super::super::pages::Pages;
    use super::super::rows::tests_rows::for_each_table;
    use super::parse;
    use crate::catalog::{find_table, read_catalog};
    use crate::file::PageReader;
    use crate::format::ColumnType;
    use crate::table::read_table_def;

    /// The `sort` bytes of one column, read through `tdef_raw::parse`, or
    /// `None` when the corpus file is absent.
    fn sort_of(file: &str, table: &str, column: &str) -> Option<[u8; 4]> {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../testdata")
            .join(file);
        let Ok(bytes) = std::fs::read(&path) else {
            eprintln!("SKIP: test data not found: {file}");
            return None;
        };
        let mut reader = PageReader::open_reader(Cursor::new(bytes)).unwrap();
        let catalog = read_catalog(&mut reader).unwrap();
        let page = find_table(&catalog, table).unwrap().table_page;
        let def = read_table_def(&mut reader, table, page).unwrap();
        let col = def
            .columns
            .iter()
            .find(|c| c.name == column)
            .unwrap_or_else(|| panic!("{file}: {table} has no column {column}"));
        assert!(
            matches!(col.col_type, ColumnType::Text | ColumnType::Memo),
            "{file}: {table}.{column} is not a Text column"
        );
        let raw = parse(&mut Pages::new(&mut reader), page).unwrap();
        let raw_col = raw.columns.iter().find(|c| c.col_num == col.col_num);
        Some(raw_col.unwrap().sort)
    }

    #[test]
    fn tdef_raw_reads_sort_order() {
        // (file, table, column, LCID 1033/1041 as bytes, variant, version)
        let cases = [
            // ACE14, 1033 / 0 / 1
            (
                "V2010/bigIndexTestV2010.accdb",
                "MSysObjects",
                "Name",
                [0x09, 0x04, 0, 1],
            ),
            // ACE14, 1033 / 0 / 0 (a legacy-collation column in an ACE14 file)
            (
                "V2010/calcFieldTestV2010.accdb",
                "MSysObjects",
                "Name",
                [0x09, 0x04, 0, 0],
            ),
            // Jet4, 1041 / 0 / 0
            (
                "vbaJapaneseV2000.mdb",
                "MSysObjects",
                "Name",
                [0x11, 0x04, 0, 0],
            ),
        ];
        for (file, table, column, want) in cases {
            if let Some(got) = sort_of(file, table, column) {
                assert_eq!(got, want, "{file}: {table}.{column}");
            }
        }
    }

    /// X2's premise (F9): every Text and Memo column of every save-eligible
    /// corpus file carries one of three sort orders. A value outside the set
    /// fails the test; the set is not widened to make it pass.
    #[test]
    fn text_sort_order_census() {
        let mut per_sort: BTreeMap<String, usize> = BTreeMap::new();
        let mut per_kind: BTreeMap<String, usize> = BTreeMap::new();
        for_each_table(|version, t| {
            for c in &t.def.columns {
                let kind = match c.col_type {
                    ColumnType::Text => "Text",
                    ColumnType::Memo => "Memo",
                    _ => continue,
                };
                let r = t
                    .raw
                    .columns
                    .iter()
                    .find(|r| r.col_num == c.col_num)
                    .unwrap_or_else(|| {
                        panic!("{}: {}.{}: no raw column", t.file, t.def.name, c.name)
                    });
                let lcid = u16::from_le_bytes([r.sort[0], r.sort[1]]);
                let sort = (lcid, r.sort[2], r.sort[3]);
                assert!(
                    matches!(sort, (1033, 0, 0) | (1033, 0, 1) | (1041, 0, 0)),
                    "{}: table {}: column {}: sort order {sort:?} is outside the census set",
                    t.file,
                    t.def.name,
                    c.name
                );
                *per_sort.entry(format!("{version:?} {sort:?}")).or_default() += 1;
                *per_kind
                    .entry(format!("{version:?} {sort:?} {kind}"))
                    .or_default() += 1;
            }
        });
        println!("text_sort_order_census per (cohort, sort):");
        for (k, n) in &per_sort {
            println!("  {k}: {n}");
        }
        println!("text_sort_order_census per (cohort, sort, kind):");
        for (k, n) in &per_kind {
            println!("  {k}: {n}");
        }
    }
}
