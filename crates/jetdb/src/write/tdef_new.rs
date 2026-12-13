//! The table definition of a new table, and the rewrite of an existing one
//! that gains an index: pure functions over one tdef page, no I/O and no
//! session (docs/write-plan-p4.md, D3).
//!
//! [`encode`] writes what DAO `CREATE TABLE` writes (F1-F7, junk bytes zero).
//! [`Segments`] splits a single-page tdef into its raw parts and joins them
//! back without losing a byte; [`rewrite_add_index`] (Y7) copies every
//! existing part verbatim and only inserts the new count block, real-index
//! section, logical entry and name.

use super::pages::PAGE_SIZE;
use super::tdef_raw::{
    u16_at, u32_at, COLS, COLUMN_LEN, COUNT_BLOCKS, COUNT_BLOCK_LEN, IDX_SLOTS, LOGICAL_IDXS,
    LOGICAL_IDX_LEN, REAL_IDXS, REAL_IDX_LEN, TYPE_TDEF,
};
use super::WriteError;

/// What a bad spec or a page that does not fit says.
fn unsupported<T>(what: impl Into<String>) -> Result<T, WriteError> {
    Err(WriteError::Unsupported(what.into()))
}

// ---------------------------------------------------------------------------
// Spec types (the public API of D4)
// ---------------------------------------------------------------------------

/// The column types a new table may have.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NewType {
    Bool,
    Byte,
    Int,
    Long,
    /// A Long AutoNumber (increment).
    AutoLong,
    Single,
    Double,
    Currency,
    DateTime,
    Guid,
    /// Text of 1..=255 characters.
    Text(u8),
    Memo,
    Ole,
}

/// One column of a new table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnSpec {
    pub name: String,
    pub ty: NewType,
}

/// The direction of an index column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Order {
    Asc,
    Desc,
}

/// One index of a table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexSpec {
    pub name: String,
    /// Column names with their direction, 1..=10.
    pub cols: Vec<(String, Order)>,
    /// The primary key: implies unique and required.
    pub primary: bool,
    pub unique: bool,
    pub ignore_nulls: bool,
    pub required: bool,
}

/// A new table.
#[derive(Debug, Clone, PartialEq)]
pub struct TableSpec {
    pub name: String,
    pub columns: Vec<ColumnSpec>,
    pub indexes: Vec<IndexSpec>,
    /// Creation time as an Access date; the catalog row uses it, the tdef
    /// does not.
    pub created: f64,
}

/// The pages a new table's tdef points at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TdefPages {
    /// The tdef page itself (no byte of the tdef names it).
    pub tdef: u32,
    /// The map host: owned map row 0, free map row 1, then one row per
    /// index, then two per Memo/OLE column.
    pub host: u32,
    /// The root page of each index, in spec order.
    pub roots: Vec<u32>,
}

/// The sort key of an index name in the catalog's collation; `None` when it
/// has none.
pub(super) type NameKey<'a> = &'a dyn Fn(&str) -> Option<Vec<u8>>;

// ---------------------------------------------------------------------------
// Constants of the layout
// ---------------------------------------------------------------------------

/// Jackcess's MAGIC_TABLE_NUMBER: at +12 and in every column descriptor and
/// logical entry.
const MAGIC_TABLE: u32 = 1625;
/// The marker of a real-index section.
const MAGIC_REAL: u32 = 1923;
/// `[24]` of the header.
const HEADER_24: u8 = 0x01;
/// `[40]` of the header: a user table.
const USER_TABLE: u8 = 0x4E;
/// Where the length of the tdef sits.
pub(super) const LEN_AT: usize = 8;
/// Where the free space of the page sits.
pub(super) const FREE_AT: usize = 2;
/// The page header bytes in front of the tdef body are part of the page, so
/// a tdef fits while `len + 8 <= PAGE_SIZE` (Y6).
const MAX_LEN: usize = PAGE_SIZE - 8;
/// Most columns of a table, columns of an index, indexes of a table.
const MAX_COLUMNS: usize = 255;
const MAX_INDEX_COLUMNS: usize = IDX_SLOTS;
const MAX_INDEXES: usize = 32;
/// `00 ffffffff 00000000 04 04` after the two numbers of a logical entry.
const LOGICAL_TAIL_HEAD: [u8; 11] = [0, 0xFF, 0xFF, 0xFF, 0xFF, 0, 0, 0, 0, 4, 4];

/// G8: the flag bytes of a real index Access is known to write (singles,
/// the primary key, unique + IgnoreNulls, unique + Required, Required +
/// IgnoreNulls); every other combination refuses. `0x80 | 0x01 unique |
/// 0x02 ignore nulls | 0x08 required`. D1's probe result may trim this list.
const ALLOWED_INDEX_FLAGS: &[u8] = &[0x80, 0x81, 0x82, 0x88, 0x89, 0x83, 0x8A];

const FLAG_UNIQUE: u8 = 0x01;
const FLAG_IGNORE_NULLS: u8 = 0x02;
const FLAG_REQUIRED: u8 = 0x08;
const FLAG_BASE: u8 = 0x80;

/// The column type bytes of the types a new table may have.
const T_BOOL: u8 = 0x01;
const T_BYTE: u8 = 0x02;
const T_INT: u8 = 0x03;
const T_LONG: u8 = 0x04;
const T_CURRENCY: u8 = 0x05;
const T_SINGLE: u8 = 0x06;
const T_DOUBLE: u8 = 0x07;
const T_DATETIME: u8 = 0x08;
const T_TEXT: u8 = 0x0A;
const T_OLE: u8 = 0x0B;
const T_MEMO: u8 = 0x0C;
const T_GUID: u8 = 0x0F;

/// Column flags (F2).
const COL_FIXED: u8 = 0x03;
const COL_AUTO: u8 = 0x07;
const COL_VAR: u8 = 0x02;

impl NewType {
    fn type_byte(self) -> u8 {
        match self {
            Self::Bool => T_BOOL,
            Self::Byte => T_BYTE,
            Self::Int => T_INT,
            Self::Long | Self::AutoLong => T_LONG,
            Self::Currency => T_CURRENCY,
            Self::Single => T_SINGLE,
            Self::Double => T_DOUBLE,
            Self::DateTime => T_DATETIME,
            Self::Text(_) => T_TEXT,
            Self::Ole => T_OLE,
            Self::Memo => T_MEMO,
            Self::Guid => T_GUID,
        }
    }

    /// A variable column: stored in the variable part of a row. DDL stores a
    /// GUID that way too.
    fn is_var(self) -> bool {
        matches!(self, Self::Text(_) | Self::Memo | Self::Ole | Self::Guid)
    }

    fn is_long_value(self) -> bool {
        matches!(self, Self::Memo | Self::Ole)
    }

    fn flags(self) -> u8 {
        match self {
            Self::AutoLong => COL_AUTO,
            t if t.is_var() => COL_VAR,
            _ => COL_FIXED,
        }
    }

    /// The length field of the descriptor.
    fn length(self) -> u16 {
        match self {
            Self::Bool | Self::Byte => 1,
            Self::Int => 2,
            Self::Long | Self::AutoLong | Self::Single => 4,
            Self::Double | Self::Currency | Self::DateTime => 8,
            Self::Guid => 16,
            Self::Text(chars) => 2 * u16::from(chars),
            Self::Memo | Self::Ole => 0,
        }
    }

    /// The bytes a fixed column takes in a row. A Boolean lives in the null
    /// mask and takes none.
    fn fixed_bytes(self) -> u16 {
        match self {
            Self::Bool => 0,
            t if t.is_var() => 0,
            t => t.length(),
        }
    }
}

// ---------------------------------------------------------------------------
// Validation
// ---------------------------------------------------------------------------

/// G4: ASCII printable, 1..=64, none of ``. ! ` [ ] \``, no leading or
/// trailing space.
fn check_name(what: &str, name: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > 64 {
        return Err(format!("{what} name {name:?} is not 1..=64 characters"));
    }
    if let Some(c) = name
        .chars()
        .find(|&c| !(' '..='~').contains(&c) || ".!`[]\\".contains(c))
    {
        return Err(format!(
            "{what} name {name:?} has the character {c:?}, which a name may not have"
        ));
    }
    if name.starts_with(' ') || name.ends_with(' ') {
        return Err(format!("{what} name {name:?} starts or ends with a space"));
    }
    Ok(())
}

/// The flag byte of an index (`primary` implies unique and required), or why
/// the combination is not written (G8).
fn index_flags(idx: &IndexSpec) -> Result<u8, String> {
    let mut f = FLAG_BASE;
    if idx.unique || idx.primary {
        f |= FLAG_UNIQUE;
    }
    if idx.ignore_nulls {
        f |= FLAG_IGNORE_NULLS;
    }
    if idx.required || idx.primary {
        f |= FLAG_REQUIRED;
    }
    if ALLOWED_INDEX_FLAGS.contains(&f) {
        Ok(f)
    } else {
        Err(format!(
            "index {:?}: the flag combination {f:#04x} (primary {}, unique {}, ignore nulls {}, \
             required {}) is not one Access writes",
            idx.name, idx.primary, idx.unique, idx.ignore_nulls, idx.required
        ))
    }
}

/// The column of `name` (ASCII case-insensitive).
fn find_column(spec: &TableSpec, name: &str) -> Option<usize> {
    spec.columns
        .iter()
        .position(|c| c.name.eq_ignore_ascii_case(name))
}

/// One index of a validated spec: its columns `(column number, ascending)`
/// and its flag byte.
type IndexPlan = (Vec<(u16, bool)>, u8);

/// Everything about a spec that makes it refuse before a byte is written;
/// returns each index's real-section columns `(column number, ascending)`
/// and flag byte.
fn validate(spec: &TableSpec) -> Result<Vec<IndexPlan>, String> {
    if spec.columns.is_empty() || spec.columns.len() > MAX_COLUMNS {
        return Err(format!(
            "{} columns, a table has 1..={MAX_COLUMNS}",
            spec.columns.len()
        ));
    }
    if spec.indexes.len() > MAX_INDEXES {
        return Err(format!(
            "{} indexes, a table has at most {MAX_INDEXES}",
            spec.indexes.len()
        ));
    }
    for (i, c) in spec.columns.iter().enumerate() {
        check_name("column", &c.name)?;
        if spec.columns[..i]
            .iter()
            .any(|p| p.name.eq_ignore_ascii_case(&c.name))
        {
            return Err(format!("column name {:?} is used twice", c.name));
        }
        if matches!(c.ty, NewType::Text(0)) {
            return Err(format!("column {:?}: Text of 0 characters", c.name));
        }
    }
    if spec
        .columns
        .iter()
        .filter(|c| c.ty == NewType::AutoLong)
        .count()
        > 1
    {
        return Err("more than one AutoNumber column".to_string());
    }
    if spec.indexes.iter().filter(|i| i.primary).count() > 1 {
        return Err("more than one primary key".to_string());
    }

    let mut out: Vec<IndexPlan> = Vec::new();
    for (k, idx) in spec.indexes.iter().enumerate() {
        check_name("index", &idx.name)?;
        if spec.indexes[..k]
            .iter()
            .any(|p| p.name.eq_ignore_ascii_case(&idx.name))
        {
            return Err(format!("index name {:?} is used twice", idx.name));
        }
        if idx.cols.is_empty() || idx.cols.len() > MAX_INDEX_COLUMNS {
            return Err(format!(
                "index {:?} has {} columns, an index has 1..={MAX_INDEX_COLUMNS}",
                idx.name,
                idx.cols.len()
            ));
        }
        let flags = index_flags(idx)?;
        let mut cols: Vec<(u16, bool)> = Vec::new();
        for (name, order) in &idx.cols {
            let Some(c) = find_column(spec, name) else {
                return Err(format!("index {:?}: no column {name:?}", idx.name));
            };
            if spec.columns[c].ty.is_long_value() {
                return Err(format!(
                    "index {:?}: column {name:?} is a Memo or OLE column",
                    idx.name
                ));
            }
            if cols.iter().any(|&(n, _)| usize::from(n) == c) {
                return Err(format!(
                    "index {:?}: column {name:?} is listed twice",
                    idx.name
                ));
            }
            cols.push((c as u16, *order == Order::Asc));
        }
        // G5: one real index per logical index, no sharing.
        if let Some(p) = out.iter().position(|(c, _)| *c == cols) {
            return Err(format!(
                "index {:?} has the same columns and directions as index {:?}",
                idx.name, spec.indexes[p].name
            ));
        }
        out.push((cols, flags));
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Encoding
// ---------------------------------------------------------------------------

fn put_u16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

/// A name as stored: u16 byte length, then UTF-16LE (F3).
fn put_name(out: &mut Vec<u8>, name: &str) {
    let units: Vec<u16> = name.encode_utf16().collect();
    put_u16(out, (2 * units.len()) as u16);
    for u in units {
        put_u16(out, u);
    }
}

/// `pg_row` of a row of a page.
fn pg_row(page: u32, row: u32) -> u32 {
    (page << 8) | row
}

/// The length of the tdef of `spec`: F7's formula.
fn encoded_len(spec: &TableSpec) -> usize {
    let r = spec.indexes.len();
    let m = spec.columns.iter().filter(|c| c.ty.is_long_value()).count();
    COUNT_BLOCKS
        + COUNT_BLOCK_LEN * r
        + COLUMN_LEN * spec.columns.len()
        + spec
            .columns
            .iter()
            .map(|c| 2 + 2 * c.name.len())
            .sum::<usize>()
        + REAL_IDX_LEN * r
        + LOGICAL_IDX_LEN * r
        + spec
            .indexes
            .iter()
            .map(|i| 2 + 2 * i.name.len())
            .sum::<usize>()
        + 10 * m
        + 2
}

/// The 4096-byte tdef page of a new table (F1-F7): the page header, the
/// body, zero fill. `sort` is the header's sort order, which every column
/// carries (F2/F12). `name_key` is the key the logical indexes are ordered by
/// (F5): the catalog collation's text key of a name.
pub(super) fn encode(
    spec: &TableSpec,
    sort: [u8; 4],
    pages: &TdefPages,
    name_key: NameKey,
) -> Result<Vec<u8>, WriteError> {
    encode_inner(spec, sort, pages, name_key, &[])
}

/// [`encode`] with the extended flag 0x01 ("WITH COMPRESSION", F2) set on
/// the columns whose positions are in `compressed`. Only the byte test
/// passes any: production never sets it (G1).
fn encode_inner(
    spec: &TableSpec,
    sort: [u8; 4],
    pages: &TdefPages,
    name_key: NameKey,
    compressed: &[usize],
) -> Result<Vec<u8>, WriteError> {
    let ctx = |e: String| WriteError::Unsupported(format!("create table {}: {e}", spec.name));
    let indexes = validate(spec).map_err(ctx)?;
    if pages.roots.len() != spec.indexes.len() {
        return Err(ctx(format!(
            "{} root pages for {} indexes",
            pages.roots.len(),
            spec.indexes.len()
        )));
    }
    let len = encoded_len(spec);
    if len > MAX_LEN {
        return Err(ctx(format!(
            "the table definition is {len} bytes and does not fit one page ({MAX_LEN})"
        )));
    }
    // Y4/F5: the order of the logical entries, by the key of the names.
    let mut keyed: Vec<(Vec<u8>, usize)> = Vec::new();
    for (i, idx) in spec.indexes.iter().enumerate() {
        let Some(key) = name_key(&idx.name) else {
            return Err(ctx(format!("index name {:?} has no sort key", idx.name)));
        };
        keyed.push((key, i));
    }
    keyed.sort();

    let r = spec.indexes.len();
    let host = pages.host;
    let n_var = spec.columns.iter().filter(|c| c.ty.is_var()).count();
    let mut b: Vec<u8> = Vec::with_capacity(PAGE_SIZE);

    // F1: the header.
    b.extend_from_slice(&[TYPE_TDEF, 0x01]);
    put_u16(&mut b, (PAGE_SIZE - len - 8) as u16);
    put_u32(&mut b, 0); // next page
    put_u32(&mut b, len as u32);
    put_u32(&mut b, MAGIC_TABLE);
    put_u32(&mut b, 0); // row count
    put_u32(&mut b, 0); // autonumber counter
    b.extend_from_slice(&[HEADER_24, 0, 0, 0]);
    b.extend_from_slice(&[0; 12]); // 28..39, junk in Access
    b.push(USER_TABLE);
    put_u16(&mut b, spec.columns.len() as u16); // max cols
    put_u16(&mut b, n_var as u16);
    put_u16(&mut b, spec.columns.len() as u16);
    put_u32(&mut b, r as u32);
    put_u32(&mut b, r as u32);
    put_u32(&mut b, pg_row(host, 0));
    put_u32(&mut b, pg_row(host, 1));
    debug_assert_eq!(b.len(), COUNT_BLOCKS);

    // F6: count blocks.
    b.resize(b.len() + COUNT_BLOCK_LEN * r, 0);

    // F2: column descriptors.
    let (mut fixed_at, mut vars_before) = (0u16, 0u16);
    for (n, c) in spec.columns.iter().enumerate() {
        let (var_idx, offset) = if c.ty.is_var() {
            (vars_before, 0)
        } else {
            let at = if c.ty == NewType::Bool { 0 } else { fixed_at };
            fixed_at += c.ty.fixed_bytes();
            (vars_before, at)
        };
        if c.ty.is_var() {
            vars_before += 1;
        }
        let start = b.len();
        b.push(c.ty.type_byte());
        put_u32(&mut b, MAGIC_TABLE);
        put_u16(&mut b, n as u16);
        put_u16(&mut b, var_idx);
        put_u16(&mut b, n as u16);
        b.extend_from_slice(&sort);
        b.push(c.ty.flags());
        b.push(u8::from(compressed.contains(&n)));
        b.extend_from_slice(&[0; 4]);
        put_u16(&mut b, offset);
        put_u16(&mut b, c.ty.length());
        debug_assert_eq!(b.len() - start, COLUMN_LEN);
    }

    // F3: column names.
    for c in &spec.columns {
        put_name(&mut b, &c.name);
    }

    // F4: real-index sections, in spec order.
    for (i, (cols, flags)) in indexes.iter().enumerate() {
        let start = b.len();
        put_u32(&mut b, MAGIC_REAL);
        for slot in 0..IDX_SLOTS {
            match cols.get(slot) {
                Some(&(col, asc)) => {
                    put_u16(&mut b, col);
                    b.push(u8::from(asc));
                }
                None => b.extend_from_slice(&[0xFF, 0xFF, 0]),
            }
        }
        put_u32(&mut b, pg_row(host, 2 + i as u32));
        put_u32(&mut b, pages.roots[i]);
        b.extend_from_slice(&[0; 4]); // +42..45, junk in Access
        b.push(*flags);
        b.extend_from_slice(&[0; 5]);
        debug_assert_eq!(b.len() - start, REAL_IDX_LEN);
    }

    // F5: logical entries, sorted by name.
    for &(_, i) in &keyed {
        let start = b.len();
        put_u32(&mut b, MAGIC_TABLE);
        put_u32(&mut b, i as u32); // creation order
        put_u32(&mut b, i as u32); // its real index
        b.extend_from_slice(&LOGICAL_TAIL_HEAD);
        b.push(u8::from(spec.indexes[i].primary));
        put_u32(&mut b, 0);
        debug_assert_eq!(b.len() - start, LOGICAL_IDX_LEN);
    }
    for &(_, i) in &keyed {
        put_name(&mut b, &spec.indexes[i].name);
    }

    // F7: the long-value maps, then the terminator.
    let mut k = 0u32;
    for (n, c) in spec.columns.iter().enumerate() {
        if c.ty.is_long_value() {
            put_u16(&mut b, n as u16);
            put_u32(&mut b, pg_row(host, 2 + r as u32 + 2 * k));
            put_u32(&mut b, pg_row(host, 3 + r as u32 + 2 * k));
            k += 1;
        }
    }
    put_u16(&mut b, 0xFFFF);

    if b.len() != len {
        return unsupported(format!(
            "internal error: the table definition of {} is {} bytes, F7's formula says {len}",
            spec.name,
            b.len()
        ));
    }
    b.resize(PAGE_SIZE, 0);
    Ok(b)
}

// ---------------------------------------------------------------------------
// Segments
// ---------------------------------------------------------------------------

/// The raw parts of a single-page tdef; [`Segments::join`] gives the page
/// back byte for byte.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Segments {
    /// The page header and the table header, bytes 0..63.
    pub header: Vec<u8>,
    /// One 12-byte block per real index.
    pub count_blocks: Vec<Vec<u8>>,
    /// The 25-byte column descriptors.
    pub columns: Vec<Vec<u8>>,
    /// The column names, each with its 2-byte length.
    pub col_names: Vec<Vec<u8>>,
    /// The 52-byte real-index sections.
    pub real: Vec<Vec<u8>>,
    /// The 28-byte logical entries, in stored order.
    pub logical: Vec<Vec<u8>>,
    /// The logical-index names, each with its 2-byte length, in stored order.
    pub idx_names: Vec<Vec<u8>>,
    /// The long-value maps with their `ff ff` terminator.
    pub tail: Vec<u8>,
    /// Everything after the tail up to the end of the page.
    pub rest: Vec<u8>,
}

/// Bytes `at..at + n` of `b`, or a refusal.
fn take(b: &[u8], at: &mut usize, n: usize, what: &str) -> Result<Vec<u8>, WriteError> {
    let end = at.checked_add(n).filter(|&e| e <= b.len());
    let Some(end) = end else {
        return unsupported(format!(
            "tdef: {what} runs past the page (bytes {}..{})",
            *at,
            at.saturating_add(n)
        ));
    };
    let out = b[*at..end].to_vec();
    *at = end;
    Ok(out)
}

fn take_name(b: &[u8], at: &mut usize, what: &str) -> Result<Vec<u8>, WriteError> {
    if *at + 2 > b.len() {
        return unsupported(format!("tdef: {what} runs past the page"));
    }
    let n = usize::from(u16_at(b, *at));
    take(b, at, 2 + n, what)
}

impl Segments {
    /// Split a tdef page. Single-page tdefs only.
    pub fn split(page: &[u8]) -> Result<Self, WriteError> {
        if page.len() != PAGE_SIZE {
            return unsupported(format!("tdef: a {}-byte page", page.len()));
        }
        if page[0] != TYPE_TDEF {
            return unsupported(format!("tdef: page type {:#04x}", page[0]));
        }
        if u32_at(page, 4) != 0 {
            return unsupported("tdef: the definition continues on another page");
        }
        let len = u32_at(page, LEN_AT) as usize;
        if !(COUNT_BLOCKS..=MAX_LEN).contains(&len) {
            return unsupported(format!("tdef: length {len}"));
        }
        let n_cols = usize::from(u16_at(page, COLS));
        let n_logical = u32_at(page, LOGICAL_IDXS) as usize;
        let n_real = u32_at(page, REAL_IDXS) as usize;
        // Each count must fit the page before anything is allocated.
        if n_cols > PAGE_SIZE || n_logical > PAGE_SIZE || n_real > PAGE_SIZE {
            return unsupported("tdef: a count is larger than the page");
        }
        let mut at = 0;
        let header = take(page, &mut at, COUNT_BLOCKS, "header")?;
        let mut count_blocks = Vec::new();
        for _ in 0..n_real {
            count_blocks.push(take(page, &mut at, COUNT_BLOCK_LEN, "count block")?);
        }
        let mut columns = Vec::new();
        for _ in 0..n_cols {
            columns.push(take(page, &mut at, COLUMN_LEN, "column descriptor")?);
        }
        let mut col_names = Vec::new();
        for _ in 0..n_cols {
            col_names.push(take_name(page, &mut at, "column name")?);
        }
        let mut real = Vec::new();
        for _ in 0..n_real {
            real.push(take(page, &mut at, REAL_IDX_LEN, "real-index section")?);
        }
        let mut logical = Vec::new();
        for _ in 0..n_logical {
            logical.push(take(page, &mut at, LOGICAL_IDX_LEN, "logical entry")?);
        }
        let mut idx_names = Vec::new();
        for _ in 0..n_logical {
            idx_names.push(take_name(page, &mut at, "index name")?);
        }
        let tail_start = at;
        loop {
            let col = take(page, &mut at, 2, "long-value map list")?;
            if col == [0xFF, 0xFF] {
                break;
            }
            take(page, &mut at, 8, "long-value map")?;
        }
        let tail = page[tail_start..at].to_vec();
        let rest = page[at..].to_vec();
        Ok(Self {
            header,
            count_blocks,
            columns,
            col_names,
            real,
            logical,
            idx_names,
            tail,
            rest,
        })
    }

    /// The page: every part in order.
    pub fn join(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(PAGE_SIZE);
        out.extend_from_slice(&self.header);
        for part in self
            .count_blocks
            .iter()
            .chain(&self.columns)
            .chain(&self.col_names)
            .chain(&self.real)
            .chain(&self.logical)
            .chain(&self.idx_names)
        {
            out.extend_from_slice(part);
        }
        out.extend_from_slice(&self.tail);
        out.extend_from_slice(&self.rest);
        out
    }

    /// Bytes of the body up to the end of the tail (what the length field
    /// counts on a tdef Access wrote).
    pub(super) fn body_len(&self) -> usize {
        self.join().len() - self.rest.len()
    }
}

/// The text of a stored name (2-byte length, UTF-16LE).
fn stored_name(raw: &[u8]) -> Result<String, WriteError> {
    if !raw.len().is_multiple_of(2) {
        return unsupported("tdef: a name of an odd byte length");
    }
    let units: Vec<u16> = raw[2..]
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    String::from_utf16(&units).or_else(|_| unsupported("tdef: a name that is not valid UTF-16"))
}

// ---------------------------------------------------------------------------
// Rewrite: add one index
// ---------------------------------------------------------------------------

/// The tdef `page` with one more index (Y7).
///
/// `col_nums` are the column numbers of `idx.cols`, in order (the caller
/// resolves the names); `map_row` is the `pg_row` of the new index's
/// usage-map row (the caller places it), `root` the root page of its tree.
/// Every existing part is copied verbatim; inserted are one zero count block,
/// one real section (appended, real number = the old count), one logical
/// entry (number = highest + 1) and its name, the logical entries and names
/// being re-sorted together by the key of the name. The counts, the free
/// space and the length change.
pub(super) fn rewrite_add_index(
    page: &[u8],
    idx: &IndexSpec,
    col_nums: &[u16],
    map_row: (u32, u8),
    root: u32,
    name_key: NameKey,
) -> Result<Vec<u8>, WriteError> {
    let ctx = |e: String| WriteError::Unsupported(format!("create index {}: {e}", idx.name));
    let mut seg = Segments::split(page)?;
    check_name("index", &idx.name).map_err(ctx)?;
    let flags = index_flags(idx).map_err(ctx)?;
    if idx.cols.is_empty() || idx.cols.len() > MAX_INDEX_COLUMNS {
        return Err(ctx(format!(
            "{} columns, an index has 1..={MAX_INDEX_COLUMNS}",
            idx.cols.len()
        )));
    }
    if col_nums.len() != idx.cols.len() {
        return Err(ctx(format!(
            "{} column numbers for {} columns",
            col_nums.len(),
            idx.cols.len()
        )));
    }
    for (k, &n) in col_nums.iter().enumerate() {
        if col_nums[..k].contains(&n) {
            return Err(ctx(format!("column number {n} is listed twice")));
        }
        let Some(desc) = seg.columns.iter().find(|c| u16_at(c, 5) == n) else {
            return Err(ctx(format!("the table has no column number {n}")));
        };
        if matches!(desc[0], T_MEMO | T_OLE) {
            return Err(ctx(format!("column number {n} is a Memo or OLE column")));
        }
    }
    if seg.logical.len() >= MAX_INDEXES || seg.real.len() >= MAX_INDEXES {
        return Err(ctx(format!(
            "the table has {} indexes, at most {MAX_INDEXES}",
            seg.logical.len()
        )));
    }
    let mut names = Vec::new();
    for raw in &seg.idx_names {
        names.push(stored_name(raw)?);
    }
    if names.iter().any(|n| n.eq_ignore_ascii_case(&idx.name)) {
        return Err(ctx("the table has an index of that name".to_string()));
    }

    // The new parts.
    let real_num = seg.real.len() as u32;
    let num = match seg.logical.iter().map(|e| u32_at(e, 4)).max() {
        None => 0,
        Some(m) => m.checked_add(1).ok_or_else(|| {
            ctx(format!(
                "a logical index number is {m:#x}, so there is no number after it"
            ))
        })?,
    };
    let mut section = Vec::with_capacity(REAL_IDX_LEN);
    put_u32(&mut section, MAGIC_REAL);
    for slot in 0..IDX_SLOTS {
        match col_nums.get(slot) {
            Some(&col) => {
                put_u16(&mut section, col);
                section.push(u8::from(idx.cols[slot].1 == Order::Asc));
            }
            None => section.extend_from_slice(&[0xFF, 0xFF, 0]),
        }
    }
    put_u32(&mut section, pg_row(map_row.0, u32::from(map_row.1)));
    put_u32(&mut section, root);
    section.extend_from_slice(&[0; 4]);
    section.push(flags);
    section.extend_from_slice(&[0; 5]);
    let mut entry = Vec::with_capacity(LOGICAL_IDX_LEN);
    put_u32(&mut entry, MAGIC_TABLE);
    put_u32(&mut entry, num);
    put_u32(&mut entry, real_num);
    entry.extend_from_slice(&LOGICAL_TAIL_HEAD);
    entry.push(u8::from(idx.primary));
    put_u32(&mut entry, 0);
    let mut name = Vec::new();
    put_name(&mut name, &idx.name);

    // The logical entries and their names, sorted together by name key.
    let mut keyed: Vec<(Vec<u8>, Vec<u8>, Vec<u8>)> = Vec::new();
    for ((e, raw), n) in seg.logical.iter().zip(&seg.idx_names).zip(&names) {
        let Some(key) = name_key(n) else {
            return Err(ctx(format!(
                "the existing index name {n:?} has no sort key"
            )));
        };
        keyed.push((key, e.clone(), raw.clone()));
    }
    let Some(new_key) = name_key(&idx.name) else {
        return Err(ctx("the index name has no sort key".to_string()));
    };
    keyed.push((new_key, entry.clone(), name.clone()));
    // Stable: names with equal keys keep their stored order, the new one last.
    keyed.sort_by(|a, b| a.0.cmp(&b.0));

    let before = seg.body_len();
    seg.count_blocks.push(vec![0; COUNT_BLOCK_LEN]);
    seg.real.push(section);
    seg.logical = keyed.iter().map(|k| k.1.clone()).collect();
    seg.idx_names = keyed.into_iter().map(|k| k.2).collect();
    let delta = seg.body_len() - before;

    let h = &mut seg.header;
    let new_len = u32_at(h, LEN_AT) as usize + delta;
    if new_len > MAX_LEN {
        return Err(ctx(format!(
            "the table definition would be {new_len} bytes and not fit one page ({MAX_LEN})"
        )));
    }
    let Some(free) = usize::from(u16_at(h, FREE_AT)).checked_sub(delta) else {
        return Err(ctx(
            "the page has no free space for the new index".to_string()
        ));
    };
    h[LEN_AT..LEN_AT + 4].copy_from_slice(&(new_len as u32).to_le_bytes());
    h[FREE_AT..FREE_AT + 2].copy_from_slice(&(free as u16).to_le_bytes());
    for at in [LOGICAL_IDXS, REAL_IDXS] {
        let n = u32_at(h, at) + 1;
        h[at..at + 4].copy_from_slice(&n.to_le_bytes());
    }
    // The page keeps its size: the rest shrinks by what the body grew.
    if seg.rest.len() < delta {
        return Err(ctx("the table definition does not fit one page".to_string()));
    }
    let keep = seg.rest.len() - delta;
    if seg.rest[keep..].iter().any(|&b| b != 0) {
        return Err(ctx(
            "bytes after the table definition would be pushed off the page".to_string(),
        ));
    }
    seg.rest.truncate(keep);
    let out = seg.join();
    debug_assert_eq!(out.len(), PAGE_SIZE);
    Ok(out)
}

#[cfg(test)]
#[path = "tests_tdef_new.rs"]
mod tests;
