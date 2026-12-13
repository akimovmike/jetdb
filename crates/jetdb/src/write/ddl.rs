//! DDL (docs/write-plan-p4.md, D4, D5): the preflight that every create path
//! runs before it writes a byte, the one door into the system tables
//! ([`DdlToken`]), the catalog and ACE rows a new table gets, `create_table`,
//! `create_index` on an existing table and the post-check of both on the
//! serialized output.
//!
//! The system tables are written only through `edit::insert_internal`, which
//! only the code of this file can call (Y2): the public insert, delete and
//! key update still refuse every system table.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use super::caps::{self, Cohort};
use super::edit::{insert_internal, walk, Op, RowId, Table};
use super::ibuild::{build_tree, index_entries, pages_needed};
use super::keys::{self, Collation, KeyColumn, KeyType, Raw};
use super::pages::{add_row, empty_data_page, Pages};
use super::rows;
use super::session::WriteSession;
use super::tdef_new::{self, IndexSpec, NewType, Order, Segments, TableSpec, TdefPages};
use super::tdef_raw::{self, u16_at, u32_at, RawRealIdx, COUNT_BLOCKS, COUNT_BLOCK_LEN, REAL_IDXS};
use super::umap;
use super::WriteError;
use crate::data::{self, Value};
use crate::encoding::TextEncoding;
use crate::file::PageReader;
use crate::format::{ColumnType, CATALOG_PAGE};
use crate::table::{read_table_def, ColumnDef, IndexColumnOrder, TableDef};

/// The proof that the caller is the DDL code: only this file builds one (the
/// field is private to this module), and the only thing it opens is
/// `edit::insert_internal` (Y2).
pub(super) struct DdlToken(());

/// The two system tables DDL inserts into. No other system table is
/// reachable through the internal insert.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SysTable {
    Objects,
    Aces,
}

impl SysTable {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Objects => "MSysObjects",
            Self::Aces => "MSysACEs",
        }
    }
}

/// `Type` of the `MSysDb` row.
pub(super) const TYPE_DATABASE: i64 = 2;
/// `Type` of the `Tables` container.
pub(super) const TYPE_CONTAINER: i64 = 3;
/// `Type` of a table.
const TYPE_TABLE: i64 = 1;
/// `ParentId` of the `Tables` container.
pub(super) const CONTAINERS: i64 = 0x0F00_0000;
/// Where the sort order of the database sits in page 0 (F12): LCID u16,
/// variant, version.
const HEADER_SORT: std::ops::Range<usize> = 0x6E..0x72;
/// G7: below this page every inline map starts at 0; from it on a map
/// starts at its lowest page rounded down to 8 ([`map_start`]). Measured for
/// create table (probe section 8) and for create index from page 512 on
/// (the VM `CREATE INDEX` runs on five big files, `p4_bigindex_census`:
/// `start` = lowest marked page `& !7` on all five, the tree inside the
/// window, the map row at the end of the page of the owned map). New pages
/// that lie on both sides of it are not measured and refuse.
const MAP_START_LIMIT: u64 = 512;
/// Pages an inline map row (69 bytes, a 64-byte bitmap) can mark.
const MAP_WINDOW: u64 = 512;
/// Rows of 69 bytes the map host page of a new table holds.
const MAX_HOST_ROWS: usize = 55;
/// Longest table name, in UTF-16 units.
const MAX_NAME_UNITS: usize = 64;

/// What the preflight reads from the file and the create paths then use.
#[derive(Debug, Clone)]
pub(super) struct Preflight {
    /// The page-0 sort order, which every new column carries (Y4).
    pub sort: [u8; 4],
    pub collation: Collation,
    pub enc: TextEncoding,
    /// `Id` of the `Tables` container, the `ParentId` of a new table.
    pub tables_container_id: i32,
    /// The `Owner` of the `MSysDb` row, which a new table gets (F10).
    pub owner: Vec<u8>,
    /// The ACEs of a new table, `(SID, ACM)` (F11).
    pub aces: Vec<(Vec<u8>, i32)>,
    /// The page the tdef of a new table gets: the next one appended.
    pub next_page: u32,
}

/// Which step refuses: `create table X: <reason>`.
fn fail<T>(what: &str, why: impl std::fmt::Display) -> Result<T, WriteError> {
    Err(WriteError::Unsupported(format!("{what}: {why}")))
}

/// An error of a read or of another refusal, under the name of the call.
fn within(what: &str, e: WriteError) -> WriteError {
    match e {
        WriteError::Unsupported(m) => WriteError::Unsupported(format!("{what}: {m}")),
        other => other,
    }
}

/// The text key of `name` as a Text value of the catalog collation,
/// ascending: what the `ParentIdName` index of MSysObjects compares by.
/// `Err` when a unit is outside the proven set of `coll` (X9).
pub(super) fn text_key(coll: Collation, enc: TextEncoding, name: &str) -> Result<Vec<u8>, String> {
    let units: Vec<u8> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let col = KeyColumn {
        ty: KeyType::Text { coll, enc },
        ascending: true,
    };
    keys::encode(&[col], &[Raw::Bytes(&units)])
}

/// The checks every create path shares: the cohort, the page-0 sort order
/// equal to the sort order of the catalog's `Name` column, and a collation
/// for it (Y4, Semantics 7). Gives the cohort, the sort bytes and the
/// collation. `what` names the call in the refusal (`create table X`).
pub(super) fn check_collation(
    s: &mut WriteSession,
    what: &str,
) -> Result<(Cohort, [u8; 4], Collation), WriteError> {
    let cohort = caps::cohort(s.reader.header().version).map_err(|e| within(what, e))?;
    let page0 = s.reader.read_page(0)?;
    let mut header_sort = [0u8; 4];
    header_sort.copy_from_slice(&page0[HEADER_SORT]);

    let objects = Table::load(s, "MSysObjects").map_err(|e| within(what, e))?;
    let name_col = objects
        .def
        .columns
        .iter()
        .find(|c| c.name == "Name")
        .map(|c| c.col_num);
    let name_sort = name_col
        .ok_or_else(|| "MSysObjects has no Name column".to_string())
        .and_then(|n| keys::raw_column(&objects.raw, n).map(|c| c.sort));
    let name_sort = match name_sort {
        Ok(sort) => sort,
        Err(why) => return fail(what, format!("MSysObjects Name column: {why}")),
    };
    if name_sort != header_sort {
        return fail(
            what,
            format!(
                "the header sort order {} differs from the sort order of the catalog Name \
                 column {}",
                sort_text(header_sort),
                sort_text(name_sort)
            ),
        );
    }
    let Some(collation) = Collation::of(name_sort) else {
        return fail(
            what,
            format!(
                "this database's catalog sorts names as {}; DDL needs General or General \
                 legacy (P3b)",
                sort_text(name_sort)
            ),
        );
    };
    Ok((cohort, name_sort, collation))
}

/// `LCID/variant/version`, e.g. `1041/0/0`.
fn sort_text(sort: [u8; 4]) -> String {
    format!(
        "{}/{}/{}",
        u16::from_le_bytes([sort[0], sort[1]]),
        sort[2],
        sort[3]
    )
}

/// A MSysObjects row, the columns DDL reads.
#[derive(Debug, Clone)]
pub(super) struct Obj {
    pub id: i64,
    pub parent: i64,
    pub name: String,
    pub ty: i64,
    pub flags: i64,
    pub owner: Vec<u8>,
}

impl Obj {
    /// A user table: Type 1, Flags 0, not an `MSys*` name.
    pub(super) fn is_user_table(&self) -> bool {
        self.ty == TYPE_TABLE
            && self.flags == 0
            && !self.name.to_ascii_lowercase().starts_with("msys")
    }
}

/// The integer of a numeric value.
fn int(v: &Value) -> Option<i64> {
    match v {
        Value::Byte(x) => Some(i64::from(*x)),
        Value::Int(x) => Some(i64::from(*x)),
        Value::Long(x) => Some(i64::from(*x)),
        _ => None,
    }
}

/// The position of the column `name` in `def`, a definition of `table`.
fn column_in(def: &TableDef, table: &str, name: &str) -> Result<usize, WriteError> {
    def.columns
        .iter()
        .position(|c| c.name == name)
        .ok_or_else(|| WriteError::Unsupported(format!("{table} has no column {name}")))
}

/// The live rows of MSysObjects. A row without an Id, a ParentId, a Name or
/// a Type cannot be an object a name collides with and is left out.
fn read_objects(s: &mut WriteSession) -> Result<Vec<Obj>, WriteError> {
    let def = s.table_def("MSysObjects")?;
    let rows: Vec<Vec<Value>> = s.rows("MSysObjects")?.into_iter().map(|(_, r)| r).collect();
    objects_of(&def, &rows)
}

/// [`read_objects`] over rows already read.
fn objects_of(def: &TableDef, rows: &[Vec<Value>]) -> Result<Vec<Obj>, WriteError> {
    let at = |n: &str| column_in(def, "MSysObjects", n);
    let at = [
        at("Id")?,
        at("ParentId")?,
        at("Name")?,
        at("Type")?,
        at("Flags")?,
        at("Owner")?,
    ];
    let mut out = Vec::new();
    for row in rows {
        let (Some(id), Some(parent), Value::Text(name), Some(ty)) = (
            int(&row[at[0]]),
            int(&row[at[1]]),
            &row[at[2]],
            int(&row[at[3]]),
        ) else {
            continue;
        };
        out.push(Obj {
            id,
            parent,
            name: name.clone(),
            ty,
            flags: int(&row[at[4]]).unwrap_or(0),
            owner: match &row[at[5]] {
                Value::Binary(b) => b.clone(),
                _ => Vec::new(),
            },
        });
    }
    Ok(out)
}

/// A MSysACEs row.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Ace {
    pub object: i64,
    pub sid: Vec<u8>,
    pub acm: i64,
    pub inherit: bool,
}

fn read_aces(s: &mut WriteSession) -> Result<Vec<Ace>, WriteError> {
    let def = s.table_def("MSysACEs")?;
    let rows: Vec<Vec<Value>> = s.rows("MSysACEs")?.into_iter().map(|(_, r)| r).collect();
    aces_of(&def, &rows)
}

/// [`read_aces`] over rows already read.
fn aces_of(def: &TableDef, rows: &[Vec<Value>]) -> Result<Vec<Ace>, WriteError> {
    let at = |n: &str| column_in(def, "MSysACEs", n);
    let at = [at("ACM")?, at("FInheritable")?, at("SID")?, at("ObjectId")?];
    let mut out = Vec::new();
    for (n, row) in rows.iter().enumerate() {
        let (Some(acm), Value::Bool(inherit), Value::Binary(sid), Some(object)) =
            (int(&row[at[0]]), &row[at[1]], &row[at[2]], int(&row[at[3]]))
        else {
            return Err(WriteError::Unsupported(format!(
                "MSysACEs row {n} has a value DDL does not read"
            )));
        };
        out.push(Ace {
            object,
            sid: sid.clone(),
            acm,
            inherit: *inherit,
        });
    }
    Ok(out)
}

/// An ACE as the rule compares it: `(SID, ACM, FInheritable)`.
pub(super) type AceKey = (Vec<u8>, i64, bool);

/// The ACEs stored for each object, as sets.
pub(super) fn stored(aces: &[Ace]) -> BTreeMap<i64, BTreeSet<AceKey>> {
    let mut out: BTreeMap<i64, BTreeSet<AceKey>> = BTreeMap::new();
    for a in aces {
        out.entry(a.object)
            .or_default()
            .insert((a.sid.clone(), a.acm, a.inherit));
    }
    out
}

/// The placeholder SIDs: the SIDs of the inheritable ACEs of the `Tables`
/// container that MSysDb's own ACEs do not carry (D2).
pub(super) fn placeholders(aces: &[Ace], container: i64, msysdb: i64) -> BTreeSet<Vec<u8>> {
    let db_sids: BTreeSet<_> = aces
        .iter()
        .filter(|a| a.object == msysdb)
        .map(|a| &a.sid)
        .collect();
    aces.iter()
        .filter(|a| a.object == container && a.inherit && !db_sids.contains(&a.sid))
        .map(|a| a.sid.clone())
        .collect()
}

/// F11: the ACEs of a new table, `(SID, ACM)` in the order the container
/// lists them: its inheritable ACEs with the placeholder SID replaced by
/// `owner` and the ACMs of a SID OR-merged.
pub(super) fn derive(
    aces: &[Ace],
    container: i64,
    placeholder: &[u8],
    owner: &[u8],
) -> Vec<(Vec<u8>, i64)> {
    let mut out: Vec<(Vec<u8>, i64)> = Vec::new();
    for a in aces.iter().filter(|a| a.object == container && a.inherit) {
        let sid = if a.sid == placeholder { owner } else { &a.sid };
        match out.iter_mut().find(|(s, _)| s == sid) {
            Some((_, acm)) => *acm |= a.acm,
            None => out.push((sid.to_vec(), a.acm)),
        }
    }
    out
}

/// The only object with `name` and `ty` (and `parent` when given), or how
/// many there are.
pub(super) fn only<'a>(
    objs: &'a [Obj],
    name: &str,
    ty: i64,
    parent: Option<i64>,
) -> Result<&'a Obj, usize> {
    let found: Vec<_> = objs
        .iter()
        .filter(|o| o.name == name && o.ty == ty && parent.is_none_or(|p| o.parent == p))
        .collect();
    match found[..] {
        [one] => Ok(one),
        _ => Err(found.len()),
    }
}

/// `MSysObjects` / `MSysACEs` take an insert: no refusal of the insert path
/// (F15: a row count that does not match refuses here) and keyable.
fn check_insertable(s: &mut WriteSession, what: &str, table: SysTable) -> Result<(), WriteError> {
    let t = Table::load(s, table.name()).map_err(|e| within(what, e))?;
    t.refuse_table(Op::Insert).map_err(|e| within(what, e))?;
    if let Err(why) = s.keyable(&t.name, &t.def, &t.raw) {
        return fail(what, format!("table {}: {why}", t.name));
    }
    Ok(())
}

/// G4 for a table name: 1..=64 UTF-16 units, no control character, none of
/// ``. ! ` [ ] \``, no space at either end, not starting `MSys`, `USys` or
/// `~` (ASCII case-insensitive). The proven set is checked by the caller
/// through the key of the name.
fn check_table_name(what: &str, name: &str) -> Result<(), WriteError> {
    let units = name.encode_utf16().count();
    if units == 0 || units > MAX_NAME_UNITS {
        return fail(
            what,
            format!("the table name has {units} UTF-16 units, a name has 1..={MAX_NAME_UNITS}"),
        );
    }
    if let Some(c) = name
        .chars()
        .find(|&c| c.is_control() || ".!`[]\\".contains(c))
    {
        return fail(
            what,
            format!("the table name {name:?} has the character {c:?}, which a name may not have"),
        );
    }
    if name.starts_with(' ') || name.ends_with(' ') {
        return fail(
            what,
            format!("the table name {name:?} starts or ends with a space"),
        );
    }
    let lower = name.to_ascii_lowercase();
    if ["msys", "usys", "~"].iter().any(|p| lower.starts_with(p)) {
        return fail(
            what,
            format!("the table name {name:?} starts like a system object (MSys, USys or ~)"),
        );
    }
    Ok(())
}

/// Everything that must hold before a table is created, checked before any
/// write: the cohort and collation (Y4), MSysObjects and MSysACEs insertable,
/// the markers of the file (the `Tables` container, MSysDb, the placeholder
/// SID, the ACE rule on the existing tables: Y3), the table name (G4) and
/// its uniqueness (X7), the spec and the size of its tdef (Y6), the pages it
/// would take (G7) and the creation time (G6).
pub(super) fn preflight(s: &mut WriteSession, spec: &TableSpec) -> Result<Preflight, WriteError> {
    let what = format!("create table {}", spec.name);
    let what = what.as_str();

    let (cohort, sort, collation) = check_collation(s, what)?;
    let enc = s.reader.text_encoding();
    check_insertable(s, what, SysTable::Objects)?;
    check_insertable(s, what, SysTable::Aces)?;

    // The markers (Y3).
    let objs = read_objects(s).map_err(|e| within(what, e))?;
    let container = match only(&objs, "Tables", TYPE_CONTAINER, Some(CONTAINERS)) {
        Ok(o) => o,
        Err(n) => {
            return fail(
                what,
                format!(
                    "the catalog has {n} Tables containers (Type 3, ParentId 0x0F000000), \
                     DDL needs exactly one"
                ),
            )
        }
    };
    let msysdb = match only(&objs, "MSysDb", TYPE_DATABASE, None) {
        Ok(o) => o,
        Err(n) => {
            return fail(
                what,
                format!("the catalog has {n} MSysDb rows, DDL needs exactly one"),
            )
        }
    };
    if msysdb.owner.is_empty() {
        return fail(what, "the MSysDb row has no Owner");
    }
    let aces = read_aces(s).map_err(|e| within(what, e))?;
    let found = placeholders(&aces, container.id, msysdb.id);
    let placeholder = match found.iter().next() {
        Some(p) if found.len() == 1 => p,
        _ => {
            return fail(
                what,
                format!(
                    "{} placeholder SIDs among the inheritable ACEs of the Tables container, \
                     DDL needs exactly one",
                    found.len()
                ),
            )
        }
    };
    let by_object = stored(&aces);
    for t in objs
        .iter()
        .filter(|o| o.is_user_table() && o.owner == msysdb.owner)
    {
        let derived: BTreeSet<AceKey> = derive(&aces, container.id, placeholder, &t.owner)
            .into_iter()
            .map(|(sid, acm)| (sid, acm, false))
            .collect();
        if by_object.get(&t.id).cloned().unwrap_or_default() != derived {
            return fail(
                what,
                format!(
                    "this file's tables do not follow the inherited-ACE rule (the ACEs of \
                     table {:?} differ from the derivation)",
                    t.name
                ),
            );
        }
    }
    let owner = msysdb.owner.clone();
    let mut new_aces = Vec::new();
    for (sid, acm) in derive(&aces, container.id, placeholder, &owner) {
        let Ok(acm) = i32::try_from(acm) else {
            return fail(what, format!("an ACM of {acm} does not fit a Long"));
        };
        new_aces.push((sid, acm));
    }
    let Ok(tables_container_id) = i32::try_from(container.id) else {
        return fail(what, "the Tables container's Id does not fit a Long");
    };

    // The name (G4, X7).
    check_table_name(what, &spec.name)?;
    let key = match text_key(collation, enc, &spec.name) {
        Ok(k) => k,
        Err(why) => {
            return fail(
                what,
                format!(
                    "the table name {:?} has no sort key in the catalog collation ({why})",
                    spec.name
                ),
            )
        }
    };
    for o in objs.iter().filter(|o| o.parent == container.id) {
        match text_key(collation, enc, &o.name) {
            Ok(k) if k == key => {
                return fail(
                    what,
                    format!(
                        "the name collides with the existing object {:?} (Type {}) under the \
                         Tables container: names compare by the catalog's sort key",
                        o.name, o.ty
                    ),
                )
            }
            Ok(_) => {}
            Err(why) => {
                return fail(
                    what,
                    format!(
                        "the existing object {:?} under the Tables container has no sort key \
                         ({why}), so its name cannot be compared",
                        o.name
                    ),
                )
            }
        }
    }

    // The spec, by a dry run of the encoder with placeholder pages (Y6, G4,
    // G5, G8, types, counts).
    let next_page = s.reader.page_count();
    let r = spec.indexes.len();
    let key_of = |n: &str| text_key(collation, enc, n).ok();
    let dry = TdefPages {
        tdef: next_page,
        host: next_page.saturating_add(1),
        roots: (0..r as u32)
            .map(|i| next_page.saturating_add(2 + i))
            .collect(),
    };
    tdef_new::encode(spec, sort, &dry, &key_of)?;
    let m = spec
        .columns
        .iter()
        .filter(|c| matches!(c.ty, NewType::Memo | NewType::Ole))
        .count();
    let host_rows = 2 + r + 2 * m;
    if host_rows > MAX_HOST_ROWS {
        return fail(
            what,
            format!(
                "the map page would need {host_rows} rows (2 + {r} indexes + 2 x {m} Memo/OLE \
                 columns), it holds {MAX_HOST_ROWS}"
            ),
        );
    }

    // G7: the new pages must not straddle page 512 (the map start there is
    // not measured). Each of the maps of a new table holds one root, so it
    // fits its window.
    let last = u64::from(next_page) + 1 + r as u64;
    caps::ddl(cohort, sort, u64::from(next_page) >= MAP_START_LIMIT)
        .or_else(|why| fail(what, why))?;
    if (u64::from(next_page) < MAP_START_LIMIT) != (last < MAP_START_LIMIT) {
        return fail(
            what,
            format!(
                "the table would take pages {next_page}..={last}, on both sides of page 512; \
                 the map start there is not measured (all below 512 or all from 512 on is)"
            ),
        );
    }

    // G6.
    if !spec.created.is_finite() {
        return fail(what, "the creation time is not a finite number");
    }

    Ok(Preflight {
        sort,
        collation,
        enc,
        tables_container_id,
        owner,
        aces: new_aces,
        next_page,
    })
}

/// F9: the MSysObjects row of a new table whose tdef is `tdef_page`. Every
/// column not named here is NULL.
pub(super) fn catalog_row(
    pre: &Preflight,
    spec: &TableSpec,
    tdef_page: u32,
) -> Vec<(&'static str, Value)> {
    vec![
        ("Id", Value::Long(tdef_page as i32)),
        ("ParentId", Value::Long(pre.tables_container_id)),
        ("Name", Value::Text(spec.name.clone())),
        ("Type", Value::Int(TYPE_TABLE as i16)),
        ("Flags", Value::Long(0)),
        ("Owner", Value::Binary(pre.owner.clone())),
        ("DateCreate", Value::Timestamp(spec.created)),
        ("DateUpdate", Value::Timestamp(spec.created)),
    ]
}

/// F11: the MSysACEs rows of the new table whose tdef is `tdef_page`, not
/// inheritable.
pub(super) fn ace_rows(pre: &Preflight, tdef_page: u32) -> Vec<Vec<(&'static str, Value)>> {
    pre.aces
        .iter()
        .map(|(sid, acm)| {
            vec![
                ("ACM", Value::Long(*acm)),
                ("FInheritable", Value::Bool(false)),
                ("SID", Value::Binary(sid.clone())),
                ("ObjectId", Value::Long(tdef_page as i32)),
            ]
        })
        .collect()
}

/// Insert the catalog row and the ACE rows of a new table whose tdef is
/// `tdef_page` (Semantics 3.5). The caller runs it inside one `staged` step;
/// a failure part-way leaves rows behind until that step rolls back.
pub(super) fn insert_catalog_rows(
    s: &mut WriteSession,
    pre: &Preflight,
    spec: &TableSpec,
    tdef_page: u32,
) -> Result<(), WriteError> {
    step()?;
    insert_internal(
        s,
        DdlToken(()),
        SysTable::Objects,
        &catalog_row(pre, spec, tdef_page),
    )?;
    for row in ace_rows(pre, tdef_page) {
        step()?;
        insert_internal(s, DdlToken(()), SysTable::Aces, &row)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// DDL state (Y8)
// ---------------------------------------------------------------------------

/// What a table touched by DDL in this session started as.
#[derive(Debug, Clone)]
pub(super) enum DdlBase {
    /// A table `create_table` made: its spec.
    Spec(TableSpec),
    /// An existing table, as the raw bytes of its table definition stood
    /// before its first `create_index` (D5).
    Source(Vec<u8>),
}

/// The DDL state of one table (`WriteSession::ddl`): its base and the
/// indexes added to it since, in call order.
#[derive(Debug, Clone)]
pub(super) struct DdlEntry {
    pub base: DdlBase,
    pub added: Vec<IndexSpec>,
}

impl DdlEntry {
    /// How many real indexes the table has now: those of the base and the
    /// added ones (one real index per logical one, G5).
    pub(super) fn index_count(&self) -> usize {
        let base = match &self.base {
            DdlBase::Spec(spec) => spec.indexes.len(),
            // A table definition too short to hold the count has none the
            // post-check could name; it refuses there.
            DdlBase::Source(raw) => raw
                .get(REAL_IDXS..REAL_IDXS + 4)
                .map_or(0, |_| u32_at(raw, REAL_IDXS) as usize),
        };
        base + self.added.len()
    }
}

// ---------------------------------------------------------------------------
// Fault injection (tests)
// ---------------------------------------------------------------------------

#[cfg(test)]
thread_local! {
    /// `Some(k)`: the step with number `k` of the next create fails.
    pub(super) static FAULT_AT: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    /// Steps taken since the counter was last reset.
    pub(super) static STEPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// One step of the create path (each alloc, the tdef write, each internal
/// insert). Tests make step number `FAULT_AT` fail, to see the rollback.
fn step() -> Result<(), WriteError> {
    #[cfg(test)]
    {
        let n = STEPS.with(|c| {
            let n = c.get();
            c.set(n + 1);
            n
        });
        if FAULT_AT.with(std::cell::Cell::get) == Some(n) {
            return Err(WriteError::Unsupported(format!(
                "injected fault at step {n}"
            )));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// create_table
// ---------------------------------------------------------------------------

/// Bytes of a map row: `[00][start u32][64-byte bitmap]` (F8).
const MAP_ROW_LEN: usize = 69;

/// G7, measured (probe section 8 for create table, `p4_bigindex_census` for
/// create index): the `start` of an inline map row whose first page is
/// `first`: 0 below page 512, `first & !7` from there on.
/// An empty map starts at 0 (the caller passes `None`).
pub(super) fn map_start(first: Option<u32>) -> u32 {
    match first {
        Some(p) if u64::from(p) >= MAP_START_LIMIT => p & !7,
        _ => 0,
    }
}

/// An inline map row with the start its first page `first` gets and no
/// page marked yet (the pages join it through `alloc_page`).
pub(super) fn map_row_image(first: Option<u32>) -> [u8; MAP_ROW_LEN] {
    let mut row = [0u8; MAP_ROW_LEN];
    row[1..5].copy_from_slice(&map_start(first).to_le_bytes());
    row
}

/// Whether the pages `first..first + count` all fit the window of the inline
/// map row whose start is that of `first`.
pub(super) fn fits_window(first: u32, count: usize) -> bool {
    let start = u64::from(map_start(Some(first)));
    u64::from(first) - start + count as u64 <= MAP_WINDOW
}

impl WriteSession {
    /// Create the table `spec` in the session's snapshot: its table
    /// definition, its map page, one empty root page per index, and its rows
    /// in MSysObjects and MSysACEs, exactly as DAO `CREATE TABLE` writes
    /// them. The table then takes inserts, deletes and key updates like any
    /// other; its indexes are built again at the save and verified by the
    /// gate, and a post-check compares the output with the spec.
    ///
    /// Refuses with [`WriteError::Unsupported`], before anything changes, a
    /// database whose catalog collation, header sort order, catalog rows or
    /// ACE rows DDL does not know how to extend, a bad name or spec (see
    /// docs/write-plan-p4.md, Semantics 2), a table definition over one page
    /// and a table whose new pages would lie on both sides of page 512 (the
    /// map start there is not measured; on either side of it is: 0 below, the
    /// first page of the map rounded down to 8 from there on). A failure
    /// leaves the session as it was. `spec.created` is the creation time as
    /// an Access date; the library reads no clock.
    pub fn create_table(&mut self, spec: &TableSpec) -> Result<(), WriteError> {
        let pre = preflight(self, spec)?;
        // The DDL state follows the pages (Y8): only after the step that
        // wrote them returned Ok.
        let entry = self.staged(|s| build_table(s, &pre, spec))?;
        self.ddl.insert(spec.name.clone(), entry);
        Ok(())
    }
}

/// Write the pages and the catalog rows of a new table; the caller runs it
/// as one `staged` step.
fn build_table(
    s: &mut WriteSession,
    pre: &Preflight,
    spec: &TableSpec,
) -> Result<DdlEntry, WriteError> {
    let size = s.reader.format().page_size;
    let r = spec.indexes.len();
    let long_values = spec
        .columns
        .iter()
        .filter(|c| matches!(c.ty, NewType::Memo | NewType::Ole))
        .count();
    let wrong = |what: &str, got: u32, want: u32| {
        WriteError::Unsupported(format!(
            "create table {}: internal error: the {what} page is {got}, expected {want}",
            spec.name
        ))
    };

    // T: a placeholder, written for real once the other pages exist (F8).
    step()?;
    let t = s.alloc_page(vec![0u8; size], &[])?;
    if t != pre.next_page {
        return Err(wrong("table definition", t, pre.next_page));
    }

    // H: the map host. Row 0 owned, row 1 free, one row per index, two per
    // Memo/OLE column, every map empty; the roots join theirs below.
    // Each index map starts by the rule of its root page (G7), the others
    // are empty and start at 0.
    let mut host = empty_data_page(size, 0);
    for row in 0..2 + r + 2 * long_values {
        let first = (2..2 + r).contains(&row).then(|| t + row as u32);
        add_row(&mut host, &map_row_image(first), 0)?;
    }
    step()?;
    let h = s.alloc_page(host, &[])?;
    if h != t + 1 {
        return Err(wrong("map host", h, t + 1));
    }

    // One empty root leaf per index, owned by T, in its map row.
    let mut roots = Vec::with_capacity(r);
    for i in 0..r {
        let want = t + 2 + i as u32;
        let images = build_tree(&[], t, &[want]).map_err(|e| {
            WriteError::Unsupported(format!("create table {}: empty root: {e}", spec.name))
        })?;
        let [(_, image)] = <[_; 1]>::try_from(images).map_err(|_| {
            WriteError::Unsupported(format!(
                "create table {}: internal error: an empty tree is not one page",
                spec.name
            ))
        })?;
        step()?;
        let root = s.alloc_page(image, &[(h << 8) | (2 + i as u32)])?;
        if root != want {
            return Err(wrong("index root", root, want));
        }
        roots.push(root);
    }

    // The final table definition.
    let key_of = |n: &str| text_key(pre.collation, pre.enc, n).ok();
    let pages = TdefPages {
        tdef: t,
        host: h,
        roots,
    };
    let tdef = tdef_new::encode(spec, pre.sort, &pages, &key_of)?;
    step()?;
    s.reader.write_page(t, tdef)?;

    insert_catalog_rows(s, pre, spec, t)?;
    Ok(DdlEntry {
        base: DdlBase::Spec(spec.clone()),
        added: Vec::new(),
    })
}

// ---------------------------------------------------------------------------
// create_index (docs/write-plan-p4.md, D5)
// ---------------------------------------------------------------------------

/// Everything one `create_index` call writes, computed (and every refusal
/// raised) before the first page changes.
struct IndexPlan {
    /// The table definition as it stood: the base of a `Source` entry.
    old_tdef: Vec<u8>,
    new_tdef: Vec<u8>,
    tdef_page: u32,
    /// The page that holds the owned map of the table, with the new map row
    /// appended; the row's `pg_row`.
    host_page: u32,
    host_image: Vec<u8>,
    map: u32,
    /// The pages of the new tree, root first, as `(page, image)`.
    trees: Vec<(u32, Vec<u8>)>,
}

/// The flag byte of the real section of `idx` (G8 checks the combination).
fn real_flags(idx: &IndexSpec) -> u8 {
    0x80 | u8::from(idx.unique || idx.primary)
        | (u8::from(idx.ignore_nulls) << 1)
        | (u8::from(idx.required || idx.primary) << 3)
}

/// A key's columns as text, for a message.
fn shown_key(s: &mut WriteSession, t: &Table, cols: &[&ColumnDef], row: &[u8]) -> String {
    let values = data::row_values_of(&mut s.reader, row, &t.def, &t.calculated);
    let shown: Vec<String> = cols
        .iter()
        .map(|c| {
            let at = t.def.columns.iter().position(|d| d.col_num == c.col_num);
            match (&values, at) {
                (Some(v), Some(at)) => super::text::value_text(&v[at]).unwrap_or("NULL".into()),
                _ => "?".into(),
            }
        })
        .collect();
    shown.join(", ")
}

/// Every refusal of `create_index`, the data checks over the live rows and
/// the pages to write, all computed without changing a page.
fn plan_index(
    s: &mut WriteSession,
    table: &str,
    spec: &IndexSpec,
) -> Result<IndexPlan, WriteError> {
    let what = format!("create index {}", spec.name);
    let what = what.as_str();
    let (cohort, sort, collation) = check_collation(s, what)?;
    let enc = s.reader.text_encoding();

    // The table: a live user table, keyable, one tdef page (Y6).
    let t = Table::load(s, table).map_err(|e| within(what, e))?;
    let objs = read_objects(s).map_err(|e| within(what, e))?;
    let user = only(&objs, table, TYPE_TABLE, None).is_ok_and(Obj::is_user_table);
    if t.is_system || !user || table.to_ascii_lowercase().starts_with("usys") {
        return fail(
            what,
            format!("table {table} is a system table or not a plain user table"),
        );
    }
    t.refuse_table(Op::Delete).map_err(|e| within(what, e))?;
    // Keyable as the save rebuilds it. A table in a relationship passes (the
    // foreign-key rules concern row changes, and this call changes no row).
    s.indexes_rebuildable(&t.name, &t.def, &t.raw)
        .or_else(|why| fail(what, format!("table {table}: {why}")))?;
    if t.raw.chain.len() != 1 {
        return fail(
            what,
            format!(
                "table {table}'s definition spans {} pages; only a single-page one is rewritten",
                t.raw.chain.len()
            ),
        );
    }

    // The name: the sort key must exist and differ from every name of the
    // table, which are re-sorted with it (F5).
    let new_key = match text_key(collation, enc, &spec.name) {
        Ok(k) => k,
        Err(why) => {
            return fail(
                what,
                format!(
                    "the index name {:?} has no sort key in the catalog collation ({why})",
                    spec.name
                ),
            )
        }
    };
    for d in &t.def.indexes {
        match text_key(collation, enc, &d.name) {
            Ok(k) if k == new_key => {
                return fail(
                    what,
                    format!(
                        "table {table} has the index {:?}: names compare by the catalog's sort \
                         key",
                        d.name
                    ),
                )
            }
            Ok(_) => {}
            Err(why) => {
                return fail(
                    what,
                    format!(
                        "the existing index name {:?} has no sort key ({why}), so the logical \
                         indexes cannot be put in order again",
                        d.name
                    ),
                )
            }
        }
    }

    // The columns: keyable, none twice, flags and primary as G8 and G5 say.
    if spec.cols.is_empty() || spec.cols.len() > tdef_raw::IDX_SLOTS {
        return fail(
            what,
            format!(
                "{} columns, an index has 1..={}",
                spec.cols.len(),
                tdef_raw::IDX_SLOTS
            ),
        );
    }
    let mut cols: Vec<&ColumnDef> = Vec::new();
    let mut kcols: Vec<KeyColumn> = Vec::new();
    let mut real_cols: Vec<(u16, u8)> = Vec::new();
    for (name, order) in &spec.cols {
        let Some(c) = t
            .def
            .columns
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(name))
        else {
            return fail(what, format!("table {table} has no column {name:?}"));
        };
        if cols.iter().any(|p| p.col_num == c.col_num) {
            return fail(what, format!("column {name:?} is listed twice"));
        }
        if c.is_calculated {
            return fail(
                what,
                format!(
                    "column {name:?} is a calculated column, which an index key cannot be \
                     rebuilt from at the save"
                ),
            );
        }
        let order_byte = u8::from(*order == Order::Asc);
        let k = keys::raw_column(&t.raw, c.col_num)
            .and_then(|r| keys::key_column(c, r, t.def.text_encoding, order_byte))
            .map_err(|why| {
                WriteError::Unsupported(format!(
                    "{what}: column {name:?} ({:?}) cannot be indexed: {why}",
                    c.col_type
                ))
            })?;
        if k.ty == KeyType::BigInt {
            return fail(what, format!("column {name:?} is a BigInt column"));
        }
        cols.push(c);
        kcols.push(k);
        real_cols.push((c.col_num, order_byte));
    }
    if spec.primary
        && t.raw
            .logical
            .iter()
            .any(|l| l.index_type == crate::format::index_type::PRIMARY)
    {
        return fail(what, format!("table {table} has a primary key already"));
    }
    // G5: one real index per logical index, no sharing.
    if let Some(p) = t.raw.real_idxs.iter().position(|r| r.cols == real_cols) {
        let label = super::session::index_label(&t.def, &t.raw, p);
        return fail(
            what,
            format!("the columns and directions equal those of the index {label} of table {table}"),
        );
    }

    // Placement (probe 6.2): a new row at the end of the page that holds the
    // owned map; never a new host page (G9).
    if t.raw.owned_map == 0 {
        return fail(what, format!("table {table} has no owned-pages map"));
    }
    let host_page = t.raw.owned_map >> 8;
    let first = s.reader.page_count();
    let owned = umap::decode(&mut Pages::new(&mut s.reader), t.raw.owned_map)
        .map_err(|e| WriteError::Unsupported(format!("{what}: owned-pages map: {e}")))?
        .pages;
    let mut host_image = s.reader.read_page_copy(host_page)?;
    let rows = {
        let parsed = super::pages::parse_data_page(&host_image);
        // A row appended to a data page the table owns would be a row of the
        // table. (The host page's header owner is the tdef page, as Access
        // writes it, so the owner field can't tell.)
        if owned.contains(&host_page) {
            return fail(
                what,
                format!(
                    "page {host_page}, which holds the owned map of {table}, is a data page \
                     of the table"
                ),
            );
        }
        if host_image[0] != super::pages::TYPE_DATA
            || !parsed.defects.is_empty()
            || parsed.slots.iter().any(|sl| !sl.ok || sl.flags != 0)
        {
            return fail(
                what,
                format!("page {host_page}, which holds the usage maps of {table}, is not sound"),
            );
        }
        parsed.slots.len()
    };
    let row = match add_row(&mut host_image, &map_row_image(Some(first)), 0) {
        Ok(r) if usize::from(r) == rows => r,
        Ok(r) => {
            return fail(
                what,
                format!("internal error: the new map row is {r}, expected {rows}"),
            )
        }
        Err(e) => {
            return fail(
                what,
                format!(
                    "page {host_page}, which holds the usage maps of {table}, has no room for \
                     one more map row ({e}); a new page is never allocated for it"
                ),
            )
        }
    };
    let map = (host_page << 8) | u32::from(row);

    // The table definition (G4 names, G8 flags, Y6 size, Y7 verbatim parts).
    let old_tdef = s.reader.read_page_copy(t.page)?;
    let col_nums: Vec<u16> = real_cols.iter().map(|c| c.0).collect();
    let key_of = |n: &str| text_key(collation, enc, n).ok();
    let mut new_tdef =
        tdef_new::rewrite_add_index(&old_tdef, spec, &col_nums, (host_page, row), first, &key_of)?;

    // The data rules over the live rows, before anything is staged.
    let label = &spec.name;
    let required = spec.required || spec.primary;
    let unique = spec.unique || spec.primary;
    if required || unique {
        let has_var = t.def.columns.iter().any(|c| !c.is_fixed);
        let mut seen: HashMap<Vec<u8>, RowId> = HashMap::new();
        for e in walk(s, &t).map_err(|e| within(what, e))? {
            let raw = rows::key_columns(&e.bytes, has_var, &cols).map_err(|d| {
                WriteError::Unsupported(format!(
                    "{what}: row {} cannot be read for the index: {}",
                    e.id, d.detail
                ))
            })?;
            if let Some(at) = raw.iter().position(|c| matches!(c, Raw::Null)) {
                if required {
                    return Err(WriteError::KeyViolation(format!(
                        "table {table} index {label}: row {} has NULL in column {}, which this \
                         index does not allow",
                        e.id, cols[at].name
                    )));
                }
                // A key with a NULL column never collides (P3a B1).
                continue;
            }
            if !unique {
                continue;
            }
            let key = keys::encode(&kcols, &raw).map_err(|why| {
                WriteError::Unsupported(format!(
                    "{what}: row {} has a key that cannot be encoded: {why}",
                    e.id
                ))
            })?;
            if let Some(&other) = seen.get(&key) {
                let shown = shown_key(s, &t, &cols, &e.bytes);
                return Err(WriteError::KeyViolation(format!(
                    "table {table} index {label}: key ({shown}) is held by rows {other} and {}, \
                     so the index cannot be unique",
                    e.id
                )));
            }
            seen.insert(key, e.id);
        }
    }

    // The tree, from the live rows, on pages appended after the file (root
    // first). All of them must sit on one side of page 512 and inside the
    // window of the inline map row (G7).
    let new_idx = RawRealIdx {
        cols: real_cols,
        usage_map: map,
        root: first,
        flags: real_flags(spec),
    };
    let entries = index_entries(
        &mut Pages::new(&mut s.reader),
        &owned,
        &t.def,
        &t.raw,
        &new_idx,
    )
    .map_err(|e| WriteError::Unsupported(format!("{what}: {e}")))?;
    let needed = pages_needed(&entries);
    if needed == 0 {
        return fail(what, "the entries cannot be packed into pages");
    }
    let last = u64::from(first) + needed as u64 - 1;
    caps::ddl(cohort, sort, u64::from(first) >= MAP_START_LIMIT).or_else(|why| fail(what, why))?;
    if (u64::from(first) < MAP_START_LIMIT) != (last < MAP_START_LIMIT) {
        return fail(
            what,
            format!(
                "the tree would take pages {first}..={last}, on both sides of page 512; the \
                 map start there is not measured"
            ),
        );
    }
    if !fits_window(first, needed) {
        return fail(
            what,
            format!(
                "the tree takes {needed} pages from {first}, more than the {MAP_WINDOW} pages \
                 an inline usage map reaches"
            ),
        );
    }
    let numbers: Vec<u32> = (first..first + needed as u32).collect();
    let trees = build_tree(&entries, t.page, &numbers)
        .map_err(|e| WriteError::Unsupported(format!("{what}: {e}")))?;

    // The count block Access writes: [rows][distinct keys][0] (probe 12.3).
    let distinct = entries.iter().map(|e| &e.key).collect::<HashSet<_>>().len();
    let at = COUNT_BLOCKS + COUNT_BLOCK_LEN * t.raw.real_idxs.len();
    new_tdef[at..at + 4].copy_from_slice(&(entries.len() as u32).to_le_bytes());
    new_tdef[at + 4..at + 8].copy_from_slice(&(distinct as u32).to_le_bytes());
    new_tdef[at + 8..at + 12].fill(0);

    Ok(IndexPlan {
        old_tdef,
        new_tdef,
        tdef_page: t.page,
        host_page,
        host_image,
        map,
        trees,
    })
}

/// Write `plan`: the map row, the pages of the tree (each in the new map)
/// and the table definition, as one `staged` step of the caller.
fn apply_index(s: &mut WriteSession, plan: &IndexPlan, table: &str) -> Result<(), WriteError> {
    let wrong = |page: u32, want: u32| {
        WriteError::Unsupported(format!(
            "create index on {table}: internal error: a tree page is {page}, expected {want}"
        ))
    };
    step()?;
    s.reader
        .write_page(plan.host_page, plan.host_image.clone())?;
    for (want, image) in &plan.trees {
        step()?;
        let got = s.alloc_page(image.clone(), &[plan.map])?;
        if got != *want {
            return Err(wrong(got, *want));
        }
    }
    step()?;
    s.reader.write_page(plan.tdef_page, plan.new_tdef.clone())?;
    Ok(())
}

impl WriteSession {
    /// Add the index `spec` to the existing user table `table`: a new real
    /// index and logical entry in its table definition, a new usage-map row
    /// at the end of the page that holds the table's owned map, and the
    /// pages of its tree, built from the live rows and appended to the file,
    /// all as DAO `CREATE INDEX` writes them. The new index is rebuilt at
    /// the save like every index of a table DDL touched, and the output is
    /// checked against the table as it was (docs/write-plan-p4.md, Y7).
    ///
    /// Refuses, before anything changes: a table that is not a plain keyable
    /// user table with a single-page definition, a bad index name or flag
    /// combination, a column that cannot be indexed, an index with the same
    /// columns and directions as one the table has, a second primary key, a
    /// map page with no room for one more row, and a tree that would cross
    /// page 512. With `unique`, `primary` or `required` it refuses with
    /// [`WriteError::KeyViolation`] a table whose rows already break the rule
    /// (duplicate keys, NULLs where none are allowed). A failure leaves the
    /// session as it was.
    ///
    /// The `DateUpdate` of the table's row in MSysObjects is left alone:
    /// Access sets it to "now", the library reads no clock, and nothing reads
    /// the field for correctness (probe 11, kill gate (i)).
    pub fn create_index(&mut self, table: &str, spec: &IndexSpec) -> Result<(), WriteError> {
        let plan = plan_index(self, table, spec)?;
        self.staged(|s| apply_index(s, &plan, table))?;
        // The DDL state follows the pages (Y8): only now.
        match self.ddl.get_mut(table) {
            Some(entry) => entry.added.push(spec.clone()),
            None => {
                self.ddl.insert(
                    table.to_string(),
                    DdlEntry {
                        base: DdlBase::Source(plan.old_tdef),
                        added: vec![spec.clone()],
                    },
                );
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// verify_output (Semantics 6)
// ---------------------------------------------------------------------------

/// A mismatch of the post-check.
fn post<T>(why: impl std::fmt::Display) -> Result<T, WriteError> {
    Err(WriteError::Unsupported(format!("DDL post-check: {why}")))
}

/// The column type a spec type reads as.
fn column_type(t: NewType) -> ColumnType {
    match t {
        NewType::Bool => ColumnType::Boolean,
        NewType::Byte => ColumnType::Byte,
        NewType::Int => ColumnType::Int,
        NewType::Long | NewType::AutoLong => ColumnType::Long,
        NewType::Single => ColumnType::Float,
        NewType::Double => ColumnType::Double,
        NewType::Currency => ColumnType::Money,
        NewType::DateTime => ColumnType::Timestamp,
        NewType::Guid => ColumnType::Guid,
        NewType::Text(_) => ColumnType::Text,
        NewType::Memo => ColumnType::Memo,
        NewType::Ole => ColumnType::Ole,
    }
}

/// The size a column of type `t` has in its descriptor: characters count
/// twice for Text.
fn column_size(t: NewType) -> u16 {
    match t {
        NewType::Bool | NewType::Byte => 1,
        NewType::Int => 2,
        NewType::Long | NewType::AutoLong | NewType::Single => 4,
        NewType::Double | NewType::Currency | NewType::DateTime => 8,
        NewType::Guid => 16,
        NewType::Text(chars) => 2 * u16::from(chars),
        NewType::Memo | NewType::Ole => 0,
    }
}

/// The columns of `def` read as `table`'s rows (every live row, none skipped).
fn read_rows(
    reader: &mut PageReader,
    def: &TableDef,
    table: &str,
) -> Result<Vec<Vec<Value>>, WriteError> {
    let got = data::read_table_rows(reader, def)
        .or_else(|e| post(format!("{table} cannot be read: {e}")))?;
    if got.skipped_rows > 0 {
        return post(format!(
            "{} row(s) of {table} are unreadable",
            got.skipped_rows
        ));
    }
    Ok(got.rows)
}

/// The post-check of the DDL state on the serialized output (the prod
/// guard of Semantics 6): the catalog rows, the ACE rows and the table
/// definition of every table the session made are exactly what the spec
/// says. Any mismatch is `Unsupported("DDL post-check: …")`.
///
/// That every DDL index scope is `checked` is not asked here: the save adds
/// every DDL index to the gate's `rebuilt` set, and the gate then refuses an
/// index whose scope is missing or not `checked` (`IndexNotVerified`).
pub(super) fn verify_output(
    bytes: &[u8],
    ddl: &BTreeMap<String, DdlEntry>,
) -> Result<(), WriteError> {
    if ddl.is_empty() {
        return Ok(());
    }
    let mut reader = PageReader::open_reader(std::io::Cursor::new(bytes.to_vec()))
        .or_else(|e| post(format!("the output cannot be opened: {e}")))?;
    let header_sort = {
        let page0 = reader
            .read_page(0)
            .or_else(|e| post(format!("page 0: {e}")))?;
        <[u8; 4]>::try_from(&page0[HEADER_SORT]).unwrap_or([0; 4])
    };
    let objects_def = read_table_def(&mut reader, "MSysObjects", CATALOG_PAGE)
        .or_else(|e| post(format!("MSysObjects cannot be read: {e}")))?;
    let object_rows = read_rows(&mut reader, &objects_def, "MSysObjects")?;
    let objs = objects_of(&objects_def, &object_rows)?;
    let Some(aces_page) = objs
        .iter()
        .find(|o| o.name == "MSysACEs" && o.ty == TYPE_TABLE)
        .map(|o| (o.id & 0x00FF_FFFF) as u32)
    else {
        return post("the output has no MSysACEs table");
    };
    let aces_def = read_table_def(&mut reader, "MSysACEs", aces_page)
        .or_else(|e| post(format!("MSysACEs cannot be read: {e}")))?;
    let ace_rows = read_rows(&mut reader, &aces_def, "MSysACEs")?;
    let aces = aces_of(&aces_def, &ace_rows)?;
    let container = match only(&objs, "Tables", TYPE_CONTAINER, Some(CONTAINERS)) {
        Ok(o) => o,
        Err(n) => return post(format!("the output has {n} Tables containers")),
    };
    let msysdb = match only(&objs, "MSysDb", TYPE_DATABASE, None) {
        Ok(o) => o,
        Err(n) => return post(format!("the output has {n} MSysDb rows")),
    };
    let found = placeholders(&aces, container.id, msysdb.id);
    let placeholder = match found.iter().next() {
        Some(p) if found.len() == 1 => p.clone(),
        _ => {
            return post(format!(
                "{} placeholder SIDs among the ACEs of the Tables container",
                found.len()
            ))
        }
    };

    let ctx = Output {
        objects_def: &objects_def,
        object_rows: &object_rows,
        aces: &aces,
        container: container.id,
        owner: &msysdb.owner,
        placeholder: &placeholder,
        header_sort,
    };
    for (name, entry) in ddl {
        match &entry.base {
            DdlBase::Spec(spec) => verify_spec_table(&mut reader, &ctx, spec, &entry.added)?,
            DdlBase::Source(source) => {
                verify_source_table(&mut reader, &ctx, name, source, &entry.added)?
            }
        }
    }
    Ok(())
}

/// The bytes of the table header that an insert or delete (row count,
/// AutoNumber counter, free space, length) and a `create_index` (the two
/// index counts) legitimately change.
const HEADER_MASK: [std::ops::Range<usize>; 5] = [2..4, 8..12, 16..20, 20..24, 47..55];

/// The map row of the real index `real` lies on the page of the owned map
/// and marks the root of the index.
fn check_index_map(
    reader: &mut PageReader,
    name: &str,
    owned_map: u32,
    real: &tdef_raw::RawRealIdx,
    label: &str,
) -> Result<(), WriteError> {
    if real.usage_map >> 8 != owned_map >> 8 {
        return post(format!(
            "table {name}: the map row of index {label:?} is on page {}, not on the page {} of \
             the owned map",
            real.usage_map >> 8,
            owned_map >> 8
        ));
    }
    match umap::decode(&mut Pages::new(reader), real.usage_map) {
        Ok(m) if m.pages.contains(&real.root) => Ok(()),
        Ok(_) => post(format!(
            "table {name}: the map row of index {label:?} does not mark its root {}",
            real.root
        )),
        Err(e) => post(format!(
            "table {name}: the map row of index {label:?} cannot be read: {e}"
        )),
    }
}

/// One table of `Source` base (Y7): the table definition in the output is
/// the captured one with exactly the indexes `added` more.
fn verify_source_table(
    reader: &mut PageReader,
    out: &Output,
    name: &str,
    source: &[u8],
    added: &[IndexSpec],
) -> Result<(), WriteError> {
    let col = |n: &str| column_in(out.objects_def, "MSysObjects", n);
    let (at_name, at_type, at_id) = (col("Name")?, col("Type")?, col("Id")?);
    let rows: Vec<&Vec<Value>> = out
        .object_rows
        .iter()
        .filter(|r| {
            r[at_name] == Value::Text(name.to_string()) && int(&r[at_type]) == Some(TYPE_TABLE)
        })
        .collect();
    let [row] = rows[..] else {
        return post(format!(
            "table {name}: {} MSysObjects rows have that name, expected one",
            rows.len()
        ));
    };
    let Some(page) = int(&row[at_id])
        .filter(|&i| i > 0)
        .map(|i| (i & 0x00FF_FFFF) as u32)
    else {
        return post(format!("table {name}: MSysObjects Id is not a page number"));
    };

    // Both parsers read the output definition.
    let raw = tdef_raw::parse(&mut Pages::new(reader), page).or_else(|e| {
        post(format!(
            "table {name}: tdef_raw cannot read its definition: {e}"
        ))
    })?;
    let def = read_table_def(reader, name, page)
        .or_else(|e| post(format!("table {name}: its definition cannot be read: {e}")))?;
    if raw.chain != [page] {
        return post(format!(
            "table {name}: its definition is on pages {:?}, expected [{page}]",
            raw.chain
        ));
    }
    let now = reader
        .read_page_copy(page)
        .or_else(|e| post(format!("table {name}: page {page}: {e}")))?;
    let new = Segments::split(&now)
        .or_else(|e| post(format!("table {name}: its definition cannot be split: {e}")))?;
    let old = Segments::split(source).or_else(|e| {
        post(format!(
            "table {name}: the captured definition cannot be split: {e}"
        ))
    })?;
    let n_old = old.real.len();
    let total = n_old + added.len();

    // Everything outside the mask is the captured bytes.
    for i in 0..old.header.len() {
        if HEADER_MASK.iter().any(|r| r.contains(&i)) {
            continue;
        }
        if old.header[i] != new.header[i] {
            return post(format!(
                "table {name}: header byte {i} changed from {:#04x} to {:#04x}",
                old.header[i], new.header[i]
            ));
        }
    }
    if old.columns != new.columns || old.col_names != new.col_names {
        return post(format!(
            "table {name}: its column descriptors or names changed"
        ));
    }
    if new.real.len() != total || new.count_blocks.len() != total {
        return post(format!(
            "table {name}: {} real sections and {} count blocks, expected {total}",
            new.real.len(),
            new.count_blocks.len()
        ));
    }
    // The length and the free space of the definition are those of the bytes
    // it has (Access writes `len` = the body up to the end of the long-value
    // maps, `free` = what is left of the page after it and the 8 bytes of the
    // page header), and the count blocks of the old indexes are untouched
    // (create_index writes only its own).
    let len = u32_at(&now, tdef_new::LEN_AT) as usize;
    let free = usize::from(u16_at(&now, tdef_new::FREE_AT));
    if len != new.body_len() || free != now.len().saturating_sub(len + 8) {
        return post(format!(
            "table {name}: its length field is {len} and its free space {free}, expected {} \
             and {}",
            new.body_len(),
            now.len().saturating_sub(new.body_len() + 8)
        ));
    }
    if new.count_blocks[..n_old] != old.count_blocks[..] {
        let k = (0..n_old)
            .find(|&k| new.count_blocks[k] != old.count_blocks[k])
            .unwrap_or(0);
        return post(format!(
            "table {name}: the count block of the old index {k} changed"
        ));
    }
    if new.real[..n_old] != old.real[..] {
        let k = (0..n_old)
            .find(|&k| new.real[k] != old.real[k])
            .unwrap_or(0);
        return post(format!(
            "table {name}: the real index section {k} (its columns, roots or map row) changed"
        ));
    }
    if old.tail != new.tail {
        return post(format!("table {name}: its long-value map list changed"));
    }
    if new.rest.len() > old.rest.len() || old.rest[..new.rest.len()] != new.rest[..] {
        return post(format!(
            "table {name}: the bytes after its definition changed"
        ));
    }

    // The logical entries: every old one is there unchanged, the others are
    // the added indexes in order, all in the order of their names' keys.
    if new.logical.len() != old.logical.len() + added.len() {
        return post(format!(
            "table {name}: {} logical indexes, expected {}",
            new.logical.len(),
            old.logical.len() + added.len()
        ));
    }
    let pairs = |seg: &Segments| -> Vec<(Vec<u8>, Vec<u8>)> {
        seg.logical
            .iter()
            .cloned()
            .zip(seg.idx_names.iter().cloned())
            .collect()
    };
    let mut rest = pairs(&new);
    for p in pairs(&old) {
        let Some(at) = rest.iter().position(|q| *q == p) else {
            return post(format!(
                "table {name}: a logical index of the source changed or is missing"
            ));
        };
        rest.remove(at);
    }
    rest.sort_by_key(|(entry, _)| u32_at(entry, 4));
    let old_max = old.logical.iter().map(|e| u32_at(e, 4)).max();
    let enc = reader.text_encoding();
    let coll = Collation::of(out.header_sort);
    let mut prev: Option<Vec<u8>> = None;
    for raw_name in &new.idx_names {
        let units: Vec<u16> = raw_name[2..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        let text = String::from_utf16_lossy(&units);
        let Some(k) = coll.and_then(|c| text_key(c, enc, &text).ok()) else {
            return post(format!(
                "table {name}: the index name {text:?} has no sort key"
            ));
        };
        if prev.as_ref().is_some_and(|p| *p > k) {
            return post(format!(
                "table {name}: the logical indexes are not in the order of their names' keys \
                 (at {text:?})"
            ));
        }
        prev = Some(k);
    }

    // The indexes added: the parsers and the sections agree with the specs.
    // Real and logical counts differ where a relationship's logical entry
    // shares a real index; each added index is one of both.
    let logical_total = old.logical.len() + added.len();
    if def.indexes.len() != logical_total
        || raw.logical.len() != logical_total
        || raw.real_idxs.len() != total
    {
        return post(format!(
            "table {name}: {} indexes ({} real, {} logical), expected {total} real and \
             {logical_total} logical",
            def.indexes.len(),
            raw.real_idxs.len(),
            raw.logical.len()
        ));
    }
    if def.columns.len() != old.columns.len() || raw.columns.len() != old.columns.len() {
        return post(format!("table {name}: its column count changed"));
    }
    let mut floor = old_max;
    for (k, idx) in added.iter().enumerate() {
        let (entry, stored) = &rest[k];
        let stored_name = String::from_utf16_lossy(
            &stored[2..]
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect::<Vec<_>>(),
        );
        let num = u32_at(entry, 4);
        let ok = stored_name == idx.name
            && u32_at(entry, 8) as usize == n_old + k
            && entry[23] == u8::from(idx.primary)
            && floor.is_none_or(|f| num > f);
        if !ok {
            return post(format!(
                "table {name}: the logical entry of index {:?} reads as {stored_name:?} real {} \
                 number {num}",
                idx.name,
                u32_at(entry, 8)
            ));
        }
        floor = Some(num);
        let mut cols = Vec::new();
        for (cn, order) in &idx.cols {
            let Some(c) = def.columns.iter().find(|c| c.name.eq_ignore_ascii_case(cn)) else {
                return post(format!(
                    "table {name}: index {:?} names no column {cn:?}",
                    idx.name
                ));
            };
            cols.push((c.col_num, *order == Order::Asc));
        }
        let real = &raw.real_idxs[n_old + k];
        let Some(d) = def.indexes.iter().find(|d| d.name == idx.name) else {
            return post(format!("table {name}: index {:?} is missing", idx.name));
        };
        let got_def: Vec<(u16, bool)> = d
            .columns
            .iter()
            .map(|c| (c.col_num, c.order == IndexColumnOrder::Ascending))
            .collect();
        let got_raw: Vec<(u16, bool)> = real.cols.iter().map(|&(c, o)| (c, o == 1)).collect();
        let flags = real_flags(idx);
        let ok = got_def == cols
            && got_raw == cols
            && real.flags == flags
            && d.flags & 0x0B == flags & 0x0B
            && d.index_type == u8::from(idx.primary)
            && real.root != 0
            && d.first_data_page == real.root;
        if !ok {
            return post(format!(
                "table {name}: index {:?} reads as columns {got_def:?}/{got_raw:?} flags {:#04x} \
                 (spec {cols:?}, {flags:#04x})",
                idx.name, real.flags
            ));
        }
        check_index_map(reader, name, raw.owned_map, real, &idx.name)?;
    }
    Ok(())
}

/// What the post-check read of the output once, for every table.
struct Output<'a> {
    objects_def: &'a TableDef,
    object_rows: &'a [Vec<Value>],
    aces: &'a [Ace],
    container: i64,
    owner: &'a [u8],
    placeholder: &'a [u8],
    header_sort: [u8; 4],
}

/// One table of `Spec` base: the catalog row, the ACE rows, the table
/// definition.
fn verify_spec_table(
    reader: &mut PageReader,
    out: &Output,
    spec: &TableSpec,
    added: &[IndexSpec],
) -> Result<(), WriteError> {
    let name = &spec.name;
    let col = |n: &str| column_in(out.objects_def, "MSysObjects", n);

    // The one live table row of the name under the Tables container (as the
    // preflight scopes the name check), every F9 field. Names are unique per
    // container, so a form or macro of the same name elsewhere is no clash.
    let (at_name, at_type, at_parent) = (col("Name")?, col("Type")?, col("ParentId")?);
    let rows: Vec<&Vec<Value>> = out
        .object_rows
        .iter()
        .filter(|r| {
            r[at_name] == Value::Text(name.clone())
                && int(&r[at_type]) == Some(TYPE_TABLE)
                && int(&r[at_parent]) == Some(out.container)
        })
        .collect();
    let [row] = rows[..] else {
        return post(format!(
            "table {name}: {} table rows of the Tables container have that name, expected one",
            rows.len()
        ));
    };
    let want = |n: &str, want: Value| -> Result<(), WriteError> {
        let got = &row[col(n)?];
        if *got == want {
            Ok(())
        } else {
            post(format!(
                "table {name}: MSysObjects {n} is {got:?}, expected {want:?}"
            ))
        }
    };
    let id = int(&row[col("Id")?]);
    let Some(id) = id.filter(|&i| i > 0 && i <= i64::from(i32::MAX)) else {
        return post(format!("table {name}: MSysObjects Id is not a page number"));
    };
    want("Type", Value::Int(TYPE_TABLE as i16))?;
    want("Flags", Value::Long(0))?;
    want("ParentId", Value::Long(out.container as i32))?;
    want("Owner", Value::Binary(out.owner.to_vec()))?;
    want("DateCreate", Value::Timestamp(spec.created))?;
    want("DateUpdate", Value::Timestamp(spec.created))?;
    let named = [
        "Id",
        "ParentId",
        "Name",
        "Type",
        "Flags",
        "Owner",
        "DateCreate",
        "DateUpdate",
    ];
    for (c, v) in out.objects_def.columns.iter().zip(row.iter()) {
        if !named.contains(&c.name.as_str()) && *v != Value::Null {
            return post(format!(
                "table {name}: MSysObjects {} is {v:?}, expected NULL",
                c.name
            ));
        }
    }
    let page = id as u32;
    if i64::from(page) != id {
        return post(format!("table {name}: MSysObjects Id {id} is not a page"));
    }

    // The ACE rows: the derivation from the container, nothing else.
    let mut want_aces: Vec<(Vec<u8>, i64, bool)> =
        derive(out.aces, out.container, out.placeholder, out.owner)
            .into_iter()
            .map(|(sid, acm)| (sid, acm, false))
            .collect();
    let mut got_aces: Vec<(Vec<u8>, i64, bool)> = out
        .aces
        .iter()
        .filter(|a| a.object == id)
        .map(|a| (a.sid.clone(), a.acm, a.inherit))
        .collect();
    want_aces.sort();
    got_aces.sort();
    if want_aces != got_aces {
        return post(format!(
            "table {name}: its MSysACEs rows differ from the rows the Tables container derives \
             ({} stored, {} derived)",
            got_aces.len(),
            want_aces.len()
        ));
    }

    // The table definition, by both parsers.
    let raw = tdef_raw::parse(&mut Pages::new(reader), page).or_else(|e| {
        post(format!(
            "table {name}: tdef_raw cannot read its definition: {e}"
        ))
    })?;
    let def = read_table_def(reader, name, page)
        .or_else(|e| post(format!("table {name}: its definition cannot be read: {e}")))?;
    if raw.chain != [page] {
        return post(format!(
            "table {name}: its definition is on pages {:?}, expected [{page}]",
            raw.chain
        ));
    }
    if def.columns.len() != spec.columns.len() || raw.columns.len() != spec.columns.len() {
        return post(format!(
            "table {name}: {} columns ({} raw), expected {}",
            def.columns.len(),
            raw.columns.len(),
            spec.columns.len()
        ));
    }
    for (k, ((c, rc), s)) in def
        .columns
        .iter()
        .zip(&raw.columns)
        .zip(&spec.columns)
        .enumerate()
    {
        let auto = c.flags & 0x04 != 0;
        let ok = c.name == s.name
            && c.col_type == column_type(s.ty)
            && c.col_size == column_size(s.ty)
            && usize::from(c.col_num) == k
            && rc.col_num == c.col_num
            && rc.sort == out.header_sort
            && auto == (s.ty == NewType::AutoLong);
        if !ok {
            return post(format!(
                "table {name}: column {k} reads as {:?} {:?} size {} (spec {:?} {:?})",
                c.name, c.col_type, c.col_size, s.name, s.ty
            ));
        }
    }

    // Indexes: the spec's, then the added ones, in creation order = real
    // number.
    let all: Vec<&IndexSpec> = spec.indexes.iter().chain(added).collect();
    if def.indexes.len() != all.len()
        || raw.real_idxs.len() != all.len()
        || raw.logical.len() != all.len()
        || raw.num_real_idxs as usize != all.len()
    {
        return post(format!(
            "table {name}: {} indexes ({} real, {} logical), expected {}",
            def.indexes.len(),
            raw.real_idxs.len(),
            raw.logical.len(),
            all.len()
        ));
    }
    let host = raw.owned_map >> 8;
    for (k, idx) in all.iter().enumerate() {
        let Some((j, d)) = def
            .indexes
            .iter()
            .enumerate()
            .find(|(_, d)| d.name == idx.name)
        else {
            return post(format!("table {name}: index {:?} is missing", idx.name));
        };
        let real = &raw.real_idxs[k];
        let mut cols = Vec::new();
        for (cn, order) in &idx.cols {
            let Some(c) = spec
                .columns
                .iter()
                .position(|c| c.name.eq_ignore_ascii_case(cn))
            else {
                return post(format!(
                    "table {name}: index {:?} names no column {cn:?}",
                    idx.name
                ));
            };
            cols.push((c as u16, *order == Order::Asc));
        }
        let got_def: Vec<(u16, bool)> = d
            .columns
            .iter()
            .map(|c| (c.col_num, c.order == IndexColumnOrder::Ascending))
            .collect();
        let got_raw: Vec<(u16, bool)> = real.cols.iter().map(|&(c, o)| (c, o == 1)).collect();
        let flags = real_flags(idx);
        let ok = got_def == cols
            && got_raw == cols
            && real.flags == flags
            && d.flags & 0x0B == flags & 0x0B
            && d.index_type == u8::from(idx.primary)
            && raw.logical[j].real as usize == k
            && raw.logical[j].index_type == u8::from(idx.primary)
            && real.root != 0
            && d.first_data_page == real.root
            // The map rows of the spec's own indexes sit after the owned and
            // free maps in the host (F8).
            && (k >= spec.indexes.len() || real.usage_map == (host << 8) | (2 + k as u32));
        if !ok {
            return post(format!(
                "table {name}: index {:?} reads as columns {got_def:?}/{got_raw:?} flags {:#04x} \
                 (spec {cols:?}, {flags:#04x})",
                idx.name, real.flags
            ));
        }
        if k >= spec.indexes.len() {
            check_index_map(reader, name, raw.owned_map, real, &idx.name)?;
        }
    }
    let lval: Vec<u16> = spec
        .columns
        .iter()
        .enumerate()
        .filter(|(_, c)| matches!(c.ty, NewType::Memo | NewType::Ole))
        .map(|(n, _)| n as u16)
        .collect();
    if raw.lval.iter().map(|l| l.col_num).collect::<Vec<_>>() != lval {
        return post(format!(
            "table {name}: its long-value maps differ from the spec"
        ));
    }
    Ok(())
}

#[cfg(test)]
#[path = "tests_ddl_pre.rs"]
mod tests;
