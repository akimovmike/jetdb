//! Row edits on a session: `rows`, `table_def`, `insert` and `delete`, and
//! the refusals that keep them to the tables whose rows they can change
//! without help from an index, a rule or an expression of Access.
//!
//! Every refusal is decided before anything is staged, from parsed data, and
//! names the table and the column. An operation then runs as one staged step,
//! so a failure leaves the session as it was.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use super::encode::{encode, is_written};
use super::fsck::Finding;
use super::lval::{self, INLINE_MAX};
use super::pages::{
    add_row, empty_data_page, set_flags, Pages, FLAG_DELETED, FLAG_STUB, FLAG_TARGET, TYPE_DATA,
};
use super::rows::{Encoded, RawRow, MAX_ROW};
use super::session::WriteSession;
use super::tdef_raw::{self, RawLval, RawTdef};
use super::{umap, WriteError};
use crate::catalog::{find_table, read_catalog, CatalogEntry};
use crate::data::{self, Value};
use crate::format::{column_flags, ColumnType, ObjectType};
use crate::prop::{entry_properties, PropMapType, PropertyMap};
use crate::table::{read_table_def, ColumnDef, TableDef};

/// Where the row count of the table definition is, in its first page.
const TDEF_ROW_COUNT: usize = 16;

/// Hidden columns of a replicated table, which Access fills in itself.
const REPLICATION_COLUMNS: [&str; 3] = ["s_GUID", "s_Lineage", "s_Generation"];

/// A row of a table: the page and the slot of its header, which a stub of a
/// moved row is. The number never changes while the row lives, and slots are
/// never reused (L3), so an index entry that points at it stays valid.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RowId {
    pub page: u32,
    pub row: u8,
}

impl RowId {
    /// The `pg_row` pointer to the slot: the page in the upper three bytes.
    pub(super) fn pg_row(self) -> u32 {
        self.page << 8 | u32::from(self.row)
    }

    fn of_pg_row(pg_row: u32) -> Self {
        Self {
            page: pg_row >> 8,
            row: (pg_row & 0xFF) as u8,
        }
    }
}

impl std::fmt::Display for RowId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.page, self.row)
    }
}

/// What an operation does, for the guards that differ by it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Op {
    Insert,
    Delete,
}

fn refuse<T>(table: &str, why: impl std::fmt::Display) -> Result<T, WriteError> {
    Err(WriteError::Unsupported(format!("table {table}: {why}")))
}

/// Everything the guards and the writers need to know about a table, read
/// once through the overlay.
pub(super) struct Table {
    pub name: String,
    /// The first page of the table definition, which owns its data pages.
    pub page: u32,
    /// The catalog entry holds data macros (`LvExtra`).
    pub has_data_macros: bool,
    pub def: TableDef,
    pub raw: RawTdef,
    /// The property maps of the table, or why they could not be read.
    pub props: Result<Vec<PropertyMap>, String>,
    /// The result types of the calculated columns, to decode the rows.
    pub calculated: HashMap<String, ColumnType>,
    /// What the source file's consistency check found about the table, apart
    /// from its indexes (`Finding::index` is `None`).
    pub inherited: Vec<String>,
}

impl Table {
    /// The local table `name`, as the session sees it now. Refuses a linked
    /// table and an unknown name.
    pub(super) fn load(s: &mut WriteSession, name: &str) -> Result<Self, WriteError> {
        let catalog = read_catalog(&mut s.reader)?;
        let entry = match find_table(&catalog, name) {
            Ok(entry) => entry,
            Err(_) if is_linked(&catalog, name) => {
                return refuse(
                    name,
                    "a linked table: its rows are in another database, not in this file",
                )
            }
            Err(_) => return Err(WriteError::Unsupported(format!("unknown table {name}"))),
        };
        let def = read_table_def(&mut s.reader, name, entry.table_page)?;
        let raw = tdef_raw::parse(&mut Pages::new(&mut s.reader), entry.table_page)
            .map_err(|e| WriteError::Unsupported(format!("table {name}: {e}")))?;
        let calculated = data::calculated_column_types_in(&catalog, &def);
        let props = entry_properties(entry, s.reader.text_encoding())
            .map(|p| p.maps)
            .map_err(|e| e.to_string());
        let inherited = non_index_findings(&s.source_report.findings, name);
        Ok(Self {
            name: name.to_string(),
            page: entry.table_page,
            has_data_macros: has_data_macros(entry),
            def,
            raw,
            props,
            calculated,
            inherited,
        })
    }

    /// The property maps, refusing a table whose properties are unreadable:
    /// the read path would use none, which would hide a rule or a default.
    fn maps(&self) -> Result<&[PropertyMap], WriteError> {
        match &self.props {
            Ok(maps) => Ok(maps),
            Err(e) => refuse(
                &self.name,
                format!("its properties (LvProp) cannot be read: {e}"),
            ),
        }
    }

    /// The value of the property `name` of the column `col`.
    fn column_prop(&self, col: &str, name: &str) -> Result<Option<&Value>, WriteError> {
        Ok(self
            .maps()?
            .iter()
            .filter(|m| m.map_type == PropMapType::Column && m.name == col)
            .flat_map(|m| &m.properties)
            .find(|p| p.name == name)
            .map(|p| &p.value))
    }

    /// The refusals about the table as a whole, for `op`.
    pub(super) fn refuse_table(&self, op: Op) -> Result<(), WriteError> {
        let name = &self.name;
        if !self.raw.real_idxs.is_empty()
            || !self.raw.logical.is_empty()
            || self.raw.num_real_idxs != 0
        {
            return refuse(
                name,
                "it has an index (a key, a unique or foreign-key constraint, or a plain \
                 index), and an index is not maintained yet",
            );
        }
        if !self.inherited.is_empty() {
            return refuse(
                name,
                format!(
                    "the file already has findings about it that no save passes: {}",
                    self.inherited.join("; ")
                ),
            );
        }
        if self.has_data_macros {
            return refuse(
                name,
                "it has data macros, which fire on a change of its rows",
            );
        }
        let maps = self.maps()?;
        let rule = maps
            .iter()
            .filter(|m| m.map_type == PropMapType::Default)
            .flat_map(|m| &m.properties)
            .find(|p| p.name == "ValidationRule")
            .map(|p| &p.value);
        if rule.is_some_and(is_set) {
            return refuse(
                name,
                "it has a table ValidationRule, which is not evaluated",
            );
        }
        for col in &self.def.columns {
            if col.is_hidden() && REPLICATION_COLUMNS.contains(&col.name.as_str()) {
                return refuse(
                    name,
                    format!(
                        "column {} marks a replicated table, whose replication data Access keeps",
                        col.name
                    ),
                );
            }
            if col.complex_id.is_some() || col.col_type == ColumnType::ComplexType {
                return refuse(
                    name,
                    format!(
                        "column {} is a complex column (attachments, multiple values or version \
                         history), whose rows live in a hidden table",
                        col.name
                    ),
                );
            }
        }
        if op == Op::Delete {
            return Ok(());
        }
        for col in &self.def.columns {
            let cname = &col.name;
            if col.is_auto_number() {
                return refuse(
                    name,
                    format!("column {cname} is an AutoNumber, not assigned yet"),
                );
            }
            if col.is_calculated {
                return refuse(
                    name,
                    format!("column {cname} is calculated, and its stored result would go stale"),
                );
            }
            if self.column_prop(cname, "AppendOnly")?.is_some_and(is_true) {
                return refuse(name, format!("column {cname} is AppendOnly"));
            }
            if self
                .column_prop(cname, "ValidationRule")?
                .is_some_and(is_set)
            {
                return refuse(
                    name,
                    format!("column {cname} has a ValidationRule, which is not evaluated"),
                );
            }
            if is_written(col.col_type)
                && col.col_type != ColumnType::Boolean
                && col.col_type.fixed_size().is_some() != col.is_fixed
            {
                return refuse(
                    name,
                    format!(
                        "column {cname} is a {:?} stored as {}",
                        col.col_type,
                        if col.is_fixed { "fixed" } else { "variable" }
                    ),
                );
            }
        }
        Ok(())
    }

    /// The row to insert for `values`, and the long values to write first.
    /// Pure: nothing is staged, so every refusal about the values is made
    /// before the session is touched.
    pub(super) fn plan_insert(&self, values: &[(&str, Value)]) -> Result<InsertPlan, WriteError> {
        let name = &self.name;
        if values.is_empty() {
            return refuse(name, "an insert with no values");
        }
        let mut given: Vec<(&ColumnDef, &Value)> = Vec::new();
        for (cname, value) in values {
            let Some(col) = self.def.columns.iter().find(|c| c.name == *cname) else {
                return refuse(name, format!("no column {cname}"));
            };
            if given.iter().any(|(c, _)| c.col_num == col.col_num) {
                return refuse(name, format!("column {cname} is given twice"));
            }
            given.push((col, value));
        }
        let mut row = RawRow::empty(&self.def, self.raw.max_cols, self.raw.var_cols)?;
        let mut longs = Vec::new();
        for &(col, value) in &given {
            let cname = &col.name;
            if col.flags & column_flags::HYPERLINK != 0 {
                return refuse(
                    name,
                    format!("column {cname} is a hyperlink, whose stored form is not written"),
                );
            }
            if matches!(col.col_type, ColumnType::Text | ColumnType::Memo)
                && matches!(value, Value::Text(s) if s.is_empty())
                && !self
                    .column_prop(cname, "AllowZeroLength")?
                    .is_some_and(is_true)
            {
                return refuse(
                    name,
                    format!("column {cname} does not allow a zero-length string"),
                );
            }
            if matches!(value, Value::Null)
                && self.column_prop(cname, "Required")?.is_some_and(is_true)
            {
                return refuse(
                    name,
                    format!("column {cname} is Required, NULL is not allowed"),
                );
            }
            match encode(col, value)? {
                Encoded::Long(data) => {
                    let inline = data.len() <= INLINE_MAX;
                    let maps = self.raw.lval.iter().find(|m| m.col_num == col.col_num);
                    if !inline && !maps.is_some_and(|m| m.owned != 0) {
                        return refuse(
                            name,
                            format!(
                                "column {cname} has no long-value pages map for a value of {} \
                                 bytes",
                                data.len()
                            ),
                        );
                    }
                    // The descriptor, and the data when inline, so the size
                    // check below is the size of the finished row.
                    let size = lval::HEADER + if inline { data.len() } else { 0 };
                    row.set(name, col, Encoded::Var(vec![0; size]))?;
                    longs.push(LongValue {
                        col: col.clone(),
                        maps: maps.cloned(),
                        data,
                    });
                }
                encoded => row.set(name, col, encoded)?,
            }
        }
        for col in &self.def.columns {
            if given.iter().any(|(c, _)| c.col_num == col.col_num) {
                continue;
            }
            let cname = &col.name;
            if self.column_prop(cname, "Required")?.is_some_and(is_true) {
                return refuse(
                    name,
                    format!("column {cname} is Required, so it must be given"),
                );
            }
            if let Some(default) = self
                .column_prop(cname, "DefaultValue")?
                .filter(|v| is_set(v))
            {
                let shown = match default {
                    Value::Text(s) => s.clone(),
                    other => format!("{other:?}"),
                };
                return refuse(
                    name,
                    format!(
                        "column {cname} has the default {shown:?}, which is not applied; \
                         give a value"
                    ),
                );
            }
        }
        if row.len() > MAX_ROW {
            return refuse(
                name,
                format!("the row would be {} bytes, over {MAX_ROW}", row.len()),
            );
        }
        if self.raw.owned_map == 0 {
            return refuse(name, "it has no owned-pages map");
        }
        Ok(InsertPlan { row, longs })
    }
}

/// A long value (Memo, OLE) of an insert, to store before its row.
#[derive(Debug)]
pub(super) struct LongValue {
    pub col: ColumnDef,
    pub maps: Option<RawLval>,
    pub data: Vec<u8>,
}

#[derive(Debug)]
pub(super) struct InsertPlan {
    /// The row with a placeholder of the right size for each long value.
    pub row: RawRow,
    pub longs: Vec<LongValue>,
}

/// Whether the entry of a linked table (a database file or ODBC) is named
/// `name`.
fn is_linked(catalog: &[CatalogEntry], name: &str) -> bool {
    catalog.iter().any(|e| {
        e.name == name
            && matches!(
                e.object_type,
                ObjectType::LinkedTable | ObjectType::LinkedOdbcTable
            )
    })
}

/// Data macros are the `LvExtra` of the catalog entry of the table.
fn has_data_macros(entry: &CatalogEntry) -> bool {
    entry.lv_extra.is_some()
}

/// The details of the findings of the source about `table` that no index
/// scope covers: the gate lets a write to such a table through only if it
/// leaves the whole table alone.
fn non_index_findings(findings: &[Finding], table: &str) -> Vec<String> {
    findings
        .iter()
        .filter(|f| f.object.as_deref() == Some(table) && f.index.is_none())
        .map(|f| format!("{:?}: {}", f.kind, f.detail))
        .collect()
}

/// A property that is explicitly Yes.
fn is_true(v: &Value) -> bool {
    matches!(v, Value::Bool(true))
}

/// A property that holds something: not NULL, not an empty text.
fn is_set(v: &Value) -> bool {
    !matches!(v, Value::Null) && !matches!(v, Value::Text(s) if s.is_empty())
}

/// How the header slot of a row resolves: the data row it names.
pub(super) struct Entry {
    pub id: RowId,
    /// The moved row the header stubs to, when it is a stub.
    pub target: Option<RowId>,
    /// The bytes of the data row.
    pub bytes: Vec<u8>,
}

/// The data row of `id`, which must be a valid id of the table: a slot of a
/// data page that is in the owned map and carries the table definition as
/// owner, holding a live row (flags 0), or a stub (0x4000) that points at a
/// moved row (0x8000) of such a page. Gives the target of a stub.
fn resolve(pc: &mut Pages, owned: &BTreeSet<u32>, tdef: u32, id: RowId) -> Result<Entry, String> {
    let check = |pc: &mut Pages, id: RowId| -> Result<(Vec<u8>, u16), String> {
        if !owned.contains(&id.page) {
            return Err(format!("page {} is not a data page of the table", id.page));
        }
        let r = pc.row(id.pg_row())?;
        let data = r.page.data.as_ref().ok_or("not a data page")?;
        if r.page.bytes[0] != TYPE_DATA || data.owner != tdef {
            return Err(format!("page {} belongs to another object", id.page));
        }
        Ok((r.bytes().to_vec(), r.slot.flags))
    };
    let (bytes, flags) = check(pc, id)?;
    match flags {
        0 => Ok(Entry {
            id,
            target: None,
            bytes,
        }),
        FLAG_STUB => {
            let ptr = bytes
                .get(..4)
                .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                .ok_or("the stub is shorter than a pointer")?;
            let target = RowId::of_pg_row(ptr);
            let (moved, flags) = check(pc, target)?;
            if flags != FLAG_TARGET {
                return Err(format!(
                    "the stub points at {target}, flagged {flags:#x}, not a moved row"
                ));
            }
            Ok(Entry {
                id,
                target: Some(target),
                bytes: moved,
            })
        }
        FLAG_TARGET => Err("it is the target of a moved row, not a row of its own".into()),
        _ => Err("the row is deleted".into()),
    }
}

/// The pages the table owns.
fn owned_pages(s: &mut WriteSession, t: &Table) -> Result<BTreeSet<u32>, WriteError> {
    if t.raw.owned_map == 0 {
        return refuse(&t.name, "it has no owned-pages map");
    }
    umap::decode(&mut Pages::new(&mut s.reader), t.raw.owned_map)
        .map(|m| m.pages)
        .map_err(|e| WriteError::Unsupported(format!("table {}: owned-pages map: {e}", t.name)))
}

/// Every live row of the table, header slots in (page, slot) order. An owned
/// page that is no sound data page of the table, a slot that cannot be read
/// and a stub that does not resolve are errors: skipping one would hide a
/// row from the caller.
pub(super) fn walk(s: &mut WriteSession, t: &Table) -> Result<Vec<Entry>, WriteError> {
    let owned = owned_pages(s, t)?;
    let fail = |why: String| WriteError::Unsupported(format!("table {}: {why}", t.name));
    let mut pc = Pages::new(&mut s.reader);
    let mut out = Vec::new();
    for &page in &owned {
        let p = pc
            .get(page)
            .map_err(|e| fail(format!("page {page}: {e}")))?;
        let Some(data) = &p.data else {
            return Err(fail(format!("page {page} is not a data page")));
        };
        if data.owner != t.page || !data.defects.is_empty() {
            return Err(fail(format!(
                "page {page} is not a sound data page of the table"
            )));
        }
        for (i, slot) in data.slots.iter().enumerate() {
            if !slot.ok {
                return Err(fail(format!("page {page} row {i} has a broken offset")));
            }
            if slot.flags == 0 || slot.flags == FLAG_STUB {
                let id = RowId { page, row: i as u8 };
                out.push(
                    resolve(&mut pc, &owned, t.page, id)
                        .map_err(|e| fail(format!("row {id}: {e}")))?,
                );
            }
        }
    }
    Ok(out)
}

pub(super) fn table_def(s: &mut WriteSession, table: &str) -> Result<TableDef, WriteError> {
    Ok(Table::load(s, table)?.def)
}

pub(super) fn rows(
    s: &mut WriteSession,
    table: &str,
) -> Result<Vec<(RowId, Vec<Value>)>, WriteError> {
    let t = Table::load(s, table)?;
    let entries = walk(s, &t)?;
    let mut out = Vec::with_capacity(entries.len());
    for e in entries {
        let Some(values) = data::row_values_of(&mut s.reader, &e.bytes, &t.def, &t.calculated)
        else {
            return refuse(
                table,
                format!("row {} counts as live but does not decode", e.id),
            );
        };
        out.push((e.id, values));
    }
    Ok(out)
}

/// Add `delta` to the row count in the first page of the table definition.
fn add_row_count(s: &mut WriteSession, tdef: u32, delta: i64) -> Result<(), WriteError> {
    let mut page = s.reader.read_page_copy(tdef)?;
    let field = &mut page[TDEF_ROW_COUNT..TDEF_ROW_COUNT + 4];
    let count = i64::from(u32::from_le_bytes([field[0], field[1], field[2], field[3]]));
    let new = u32::try_from(count + delta).map_err(|_| {
        WriteError::Unsupported("the row count of the table leaves its range".into())
    })?;
    field.copy_from_slice(&new.to_le_bytes());
    s.reader.write_page(tdef, page)?;
    Ok(())
}

pub(super) fn insert(
    s: &mut WriteSession,
    table: &str,
    values: &[(&str, Value)],
) -> Result<RowId, WriteError> {
    let t = Table::load(s, table)?;
    t.refuse_table(Op::Insert)?;
    let plan = t.plan_insert(values)?;
    s.staged(|s| {
        let mut row = plan.row;
        for long in &plan.longs {
            let header = lval::write(s, long.maps.as_ref(), &long.data)?;
            let mut var = header.to_vec();
            if long.data.len() <= INLINE_MAX {
                var.extend_from_slice(&long.data);
            }
            row.set(&t.name, &long.col, Encoded::Var(var))?;
        }
        let bytes = row.to_bytes();
        let size = s.reader.format().page_size;
        let page_no = s.place_row(
            t.raw.owned_map,
            t.raw.free_map,
            t.page,
            bytes.len(),
            empty_data_page(size, t.page),
        )?;
        // Read again: placing a row may have appended pages and repacked page 1.
        let mut page = s.reader.read_page_copy(page_no)?;
        let slot = add_row(&mut page, &bytes, 0)?;
        s.reader.write_page(page_no, page)?;
        add_row_count(s, t.page, 1)?;
        Ok(RowId {
            page: page_no,
            row: slot,
        })
    })
}

pub(super) fn delete(
    s: &mut WriteSession,
    table: &str,
    ids: &[RowId],
) -> Result<usize, WriteError> {
    let t = Table::load(s, table)?;
    t.refuse_table(Op::Delete)?;
    if ids.is_empty() {
        return refuse(table, "a delete with no row ids");
    }
    let owned = owned_pages(s, &t)?;
    let mut flagged: BTreeMap<u32, BTreeSet<u8>> = BTreeMap::new();
    let mut seen = BTreeSet::new();
    let mut pc = Pages::new(&mut s.reader);
    for &id in ids {
        if !seen.insert(id) {
            return refuse(table, format!("row id {id} is given twice"));
        }
        let entry = resolve(&mut pc, &owned, t.page, id)
            .or_else(|e| refuse(table, format!("row id {id} is not a row of the table: {e}")))?;
        for hit in std::iter::once(id).chain(entry.target) {
            if !flagged.entry(hit.page).or_default().insert(hit.row) {
                return refuse(
                    table,
                    format!("row id {id} names a row another id already names"),
                );
            }
        }
    }
    if u64::from(t.raw.num_rows) < ids.len() as u64 {
        return refuse(
            table,
            format!(
                "the table definition counts {} rows, fewer than the {} to delete",
                t.raw.num_rows,
                ids.len()
            ),
        );
    }
    s.staged(|s| {
        for (&page_no, rows) in &flagged {
            let mut page = s.reader.read_page_copy(page_no)?;
            for &row in rows {
                set_flags(&mut page, usize::from(row), FLAG_DELETED)?;
            }
            s.reader.write_page(page_no, page)?;
        }
        add_row_count(s, t.page, -(ids.len() as i64))?;
        Ok(ids.len())
    })
}
