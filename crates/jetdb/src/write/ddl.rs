//! DDL, first half (docs/write-plan-p4.md, D4a): the preflight that every
//! create path runs before it writes a byte, the one door into the system
//! tables ([`DdlToken`]), and the catalog and ACE rows a new table gets.
//!
//! Nothing here writes a page except through `edit::insert_internal`, which
//! only the code of this file can call (Y2): the public insert, delete and
//! key update still refuse every system table.

// `create_table` (D4b) and `create_index` (D5) are not written yet, so
// nothing outside the tests calls these items.
#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};

use super::caps::{self, Cohort};
use super::edit::{insert_internal, Op, Table};
use super::keys::{self, Collation, KeyColumn, KeyType, Raw};
use super::session::WriteSession;
use super::tdef_new::{self, NewType, TableSpec, TdefPages};
use super::WriteError;
use crate::data::Value;
use crate::encoding::TextEncoding;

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
/// G7: the pages of a new table must all lie below this page until the map
/// start rule for larger page numbers is measured.
const MAP_START_LIMIT: u64 = 512;
/// Rows of 69 bytes the map host page of a new table holds.
const MAX_HOST_ROWS: usize = 55;
/// Longest table name, in UTF-16 units.
const MAX_NAME_UNITS: usize = 64;

/// What the preflight reads from the file and the create paths then use.
#[derive(Debug, Clone)]
pub(super) struct Preflight {
    pub cohort: Cohort,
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

/// The position of the column `name` of `table`.
fn column_at(s: &mut WriteSession, table: &str, name: &str) -> Result<usize, WriteError> {
    s.table_def(table)?
        .columns
        .iter()
        .position(|c| c.name == name)
        .ok_or_else(|| WriteError::Unsupported(format!("{table} has no column {name}")))
}

/// The live rows of MSysObjects. A row without an Id, a ParentId, a Name or
/// a Type cannot be an object a name collides with and is left out.
fn read_objects(s: &mut WriteSession) -> Result<Vec<Obj>, WriteError> {
    let at = [
        column_at(s, "MSysObjects", "Id")?,
        column_at(s, "MSysObjects", "ParentId")?,
        column_at(s, "MSysObjects", "Name")?,
        column_at(s, "MSysObjects", "Type")?,
        column_at(s, "MSysObjects", "Flags")?,
        column_at(s, "MSysObjects", "Owner")?,
    ];
    let mut out = Vec::new();
    for (_, row) in s.rows("MSysObjects")? {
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
    let at = [
        column_at(s, "MSysACEs", "ACM")?,
        column_at(s, "MSysACEs", "FInheritable")?,
        column_at(s, "MSysACEs", "SID")?,
        column_at(s, "MSysACEs", "ObjectId")?,
    ];
    let mut out = Vec::new();
    for (id, row) in s.rows("MSysACEs")? {
        let (Some(acm), Value::Bool(inherit), Value::Binary(sid), Some(object)) =
            (int(&row[at[0]]), &row[at[1]], &row[at[2]], int(&row[at[3]]))
        else {
            return Err(WriteError::Unsupported(format!(
                "MSysACEs row {id} has a value DDL does not read"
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

    // G7.
    let last = u64::from(next_page) + 1 + r as u64;
    if last >= MAP_START_LIMIT {
        return fail(
            what,
            format!(
                "the table would take pages {next_page}..={last}; a table at page 512 or \
                 above needs the map-start rule for pages >= 512, not measured yet"
            ),
        );
    }

    // G6.
    if !spec.created.is_finite() {
        return fail(what, "the creation time is not a finite number");
    }

    Ok(Preflight {
        cohort,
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
    insert_internal(
        s,
        DdlToken(()),
        SysTable::Objects,
        &catalog_row(pre, spec, tdef_page),
    )?;
    for row in ace_rows(pre, tdef_page) {
        insert_internal(s, DdlToken(()), SysTable::Aces, &row)?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "tests_ddl_pre.rs"]
mod tests;
