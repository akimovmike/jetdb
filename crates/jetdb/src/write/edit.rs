//! Row edits on a session: `rows`, `table_def`, `insert`, `update` and `delete`, and
//! the refusals that keep them to the tables whose rows they can change
//! without help from an index, a rule or an expression of Access.
//!
//! Every refusal is decided before anything is staged, from parsed data, and
//! names the table and the column. An operation then runs as one staged step,
//! so a failure leaves the session as it was.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use super::ddl::{DdlToken, SysTable};
use super::encode::encode;
use super::fsck::Finding;
use super::keys::{self, KeyColumn, KeyType, Raw};
use super::lval::{self, INLINE_MAX};
use super::pages::{
    add_row, empty_data_page, overwrite_row, parse_data_page, set_flags, Pages, FLAG_DELETED,
    FLAG_STUB, FLAG_TARGET, TYPE_DATA,
};
use super::rows::{self, check_var_rule, raw_row, Encoded, RawRow, MAX_ROW};
use super::session::{index_label, WriteSession};
use super::tdef_raw::{self, RawLval, RawTdef};
use super::{umap, WriteError};
use crate::catalog::{find_table, read_catalog, CatalogEntry};
use crate::data::{self, Value};
use crate::format::{column_flags, index_flags, index_type, ColumnType, ObjectType};
use crate::prop::{entry_properties, PropMapType, PropertyMap};
use crate::table::{read_table_def, ColumnDef, TableDef};

/// Where the row count of the table definition is, in its first page.
const TDEF_ROW_COUNT: usize = 16;

/// Where the last assigned Long AutoNumber of the table is, in the first page
/// of its table definition (E8: equal to the column maximum, or above it after
/// a delete; never decremented).
const TDEF_AUTO_COUNTER: usize = 20;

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
    Update,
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
    /// A system table: the SYSTEM catalog flag or a name starting with `MSys`
    /// (ASCII case-insensitive; the flag alone misses many MSys tables).
    pub is_system: bool,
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
    /// The AutoNumber an insert assigns, decided by [`Table::assign_auto`]
    /// (it reads rows, so `load` does not). `None` until then.
    pub auto: Option<AutoAssign>,
}

/// The Long AutoNumber value an insert gives its row, and the counter that
/// goes to the table definition with the row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct AutoAssign {
    pub col_num: u16,
    pub value: i32,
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
            is_system: entry.is_system() || name.to_ascii_lowercase().starts_with("msys"),
            has_data_macros: has_data_macros(entry),
            def,
            raw,
            props,
            calculated,
            inherited,
            auto: None,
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
            // An update that leaves a complex column alone keeps its ComplexID.
            if op != Op::Update
                && (col.complex_id.is_some() || col.col_type == ColumnType::ComplexType)
            {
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
            if col.is_calculated {
                return refuse(
                    name,
                    format!("column {cname} is calculated, and its stored result would go stale"),
                );
            }
            // An update refuses these only for a column it sets. An insert
            // assigns the one AutoNumber itself (`refuse_unassignable_auto`),
            // and refuses a value given for it in `plan_insert`.
            if op == Op::Insert && !col.is_auto_number() {
                self.refuse_set(col)?;
            }
        }
        if op == Op::Insert {
            self.refuse_unassignable_auto()?;
        }
        Ok(())
    }

    /// The refusals about the AutoNumber columns of a table an insert must
    /// number: only exactly one Long AutoNumber with no `DefaultValue` is
    /// assigned (counter + 1). A GUID AutoNumber needs a random generator; a
    /// `DefaultValue` is how Access would mark a Random AutoNumber (unverified:
    /// the counter-below-column-max refusal in [`Table::assign_auto`] is what
    /// stops one whose file shows no marker).
    pub(super) fn refuse_unassignable_auto(&self) -> Result<(), WriteError> {
        let name = &self.name;
        let mut autos = Vec::new();
        for col in &self.def.columns {
            let cname = &col.name;
            let complex = col.complex_id.is_some() || col.col_type == ColumnType::ComplexType;
            if complex && col.flags & column_flags::AUTO_LONG != 0 {
                return refuse(
                    name,
                    format!("column {cname} is a complex AutoNumber, numbered in a hidden table"),
                );
            }
            if col.col_type == ColumnType::Guid
                && self.column_prop(cname, "DefaultValue")?.is_some_and(
                    |v| matches!(v, Value::Text(t) if t.to_ascii_lowercase().contains("genguid")),
                )
            {
                return refuse(
                    name,
                    format!(
                        "column {cname} is a GUID generated by GenGUID(), which is not assigned"
                    ),
                );
            }
            if col.is_auto_number() {
                autos.push(col);
            }
        }
        for col in &autos {
            let cname = &col.name;
            if col.col_type != ColumnType::Long {
                return refuse(
                    name,
                    format!(
                        "column {cname} is a {:?} AutoNumber (a GUID), which needs a random \
                         generator and is not assigned",
                        col.col_type
                    ),
                );
            }
            if self.column_prop(cname, "DefaultValue")?.is_some() {
                return refuse(
                    name,
                    format!(
                        "AutoNumber column {cname} has a DefaultValue, which marks a Random \
                         AutoNumber and is not assigned"
                    ),
                );
            }
        }
        if autos.len() > 1 {
            return refuse(
                name,
                format!(
                    "it has {} AutoNumber columns ({}), and only one is assigned",
                    autos.len(),
                    autos
                        .iter()
                        .map(|c| c.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            );
        }
        Ok(())
    }

    /// The AutoNumber the next insert assigns, from the counter of the table
    /// definition (the last number assigned) and the live rows, and keep it in
    /// `self.auto`. `None` for a table without a Long AutoNumber. Refuses a
    /// counter past `i32::MAX - 1`, and a counter below the column maximum
    /// (never seen in a file Access wrote, E8c: the table is not the one this
    /// numbering is known for, or is a Random AutoNumber). Reads only: nothing
    /// is staged. Call after [`Table::refuse_table`]`(Op::Insert)`.
    pub(super) fn assign_auto(&mut self, s: &mut WriteSession) -> Result<(), WriteError> {
        self.auto = None;
        let Some(col) = self.def.columns.iter().find(|c| c.is_auto_number()) else {
            return Ok(());
        };
        let name = &self.name;
        let cname = &col.name;
        let page = s.reader.read_page_copy(self.page)?;
        let at = &page[TDEF_AUTO_COUNTER..TDEF_AUTO_COUNTER + 4];
        let counter = u32::from_le_bytes([at[0], at[1], at[2], at[3]]);
        if i64::from(counter) > i64::from(i32::MAX) - 1 {
            return refuse(
                name,
                format!("the AutoNumber counter of column {cname} is {counter}, at the end of its range"),
            );
        }
        let has_var = self.def.columns.iter().any(|c| !c.is_fixed);
        let col = col.clone();
        let mut max: Option<i32> = None;
        for e in walk(s, self)? {
            let raw = rows::key_columns(&e.bytes, has_var, &[&col])
                .or_else(|d| refuse(name, format!("row {}: {}", e.id, d.detail)))?;
            match raw.first() {
                Some(Raw::Null) => {}
                Some(Raw::Bytes(b)) if b.len() == 4 => {
                    let v = i32::from_le_bytes([b[0], b[1], b[2], b[3]]);
                    max = Some(max.map_or(v, |m| m.max(v)));
                }
                _ => {
                    return refuse(
                        name,
                        format!("row {}: AutoNumber column {cname} is not a Long", e.id),
                    )
                }
            }
        }
        if max.is_some_and(|m| i64::from(counter) < i64::from(m)) {
            return refuse(
                name,
                format!(
                    "the AutoNumber counter of column {cname} is {counter}, below the largest \
                     value {} in its rows, which Access does not write (a Random AutoNumber?)",
                    max.unwrap_or_default()
                ),
            );
        }
        self.auto = Some(AutoAssign {
            col_num: col.col_num,
            value: counter as i32 + 1,
        });
        Ok(())
    }

    /// The refusals about setting `col`: an AutoNumber, a complex column, an
    /// AppendOnly column and a column with a ValidationRule, whose rule is not
    /// evaluated.
    fn refuse_set(&self, col: &ColumnDef) -> Result<(), WriteError> {
        let (name, cname) = (&self.name, &col.name);
        if col.is_auto_number() {
            return refuse(
                name,
                format!(
                    "column {cname} is an AutoNumber, which Access numbers: no value can be set"
                ),
            );
        }
        if col.complex_id.is_some() || col.col_type == ColumnType::ComplexType {
            return refuse(
                name,
                format!("column {cname} is a complex column, whose rows live in a hidden table"),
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
        Ok(())
    }

    /// The column `cname`, or a refusal naming it.
    fn column(&self, cname: &str) -> Result<&ColumnDef, WriteError> {
        match self.def.columns.iter().find(|c| c.name == cname) {
            Some(col) => Ok(col),
            None => refuse(&self.name, format!("no column {cname}")),
        }
    }

    /// What `value` becomes in a row for `col`: the bytes to `set`, and for a
    /// long value (Memo, OLE) the payload to store first, the bytes being a
    /// placeholder of the size of the finished column data (the descriptor,
    /// and the data when inline), so a size check is the size of the finished
    /// row. Pure: nothing is staged.
    fn plan_value(
        &self,
        col: &ColumnDef,
        value: &Value,
    ) -> Result<(Encoded, Option<LongValue>), WriteError> {
        let (name, cname) = (&self.name, &col.name);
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
        if matches!(value, Value::Null) && self.column_prop(cname, "Required")?.is_some_and(is_true)
        {
            return refuse(
                name,
                format!("column {cname} is Required, NULL is not allowed"),
            );
        }
        let encoded = match encode(col, value) {
            Err(WriteError::Unsupported(why)) => return refuse(name, why),
            other => other?,
        };
        match encoded {
            Encoded::Long(data) => {
                let inline = data.len() <= INLINE_MAX;
                let maps = self.raw.lval.iter().find(|m| m.col_num == col.col_num);
                if !inline && !maps.is_some_and(|m| m.owned != 0) {
                    return refuse(
                        name,
                        format!(
                            "column {cname} has no long-value pages map for a value of {} bytes",
                            data.len()
                        ),
                    );
                }
                let size = lval::HEADER + if inline { data.len() } else { 0 };
                let long = LongValue {
                    col: col.clone(),
                    maps: maps.cloned(),
                    data,
                };
                Ok((Encoded::Var(vec![0; size]), Some(long)))
            }
            encoded => Ok((encoded, None)),
        }
    }

    /// What an update of the columns `set` writes, checked against the table
    /// as a whole. Pure: nothing is staged, so every refusal about the columns
    /// and values is made before the session is touched; the refusals about
    /// a row (too short for a column, too long once set) come from
    /// [`UpdatePlan::apply`].
    pub(super) fn plan_update(&self, set: &[(&str, Value)]) -> Result<UpdatePlan, WriteError> {
        let name = &self.name;
        if set.is_empty() {
            return refuse(name, "an update with no columns to set");
        }
        check_var_rule(&self.def, self.raw.max_cols, self.raw.var_cols)?;
        if self.raw.owned_map == 0 {
            return refuse(name, "it has no owned-pages map");
        }
        let mut cols: Vec<PlannedColumn> = Vec::new();
        for (cname, value) in set {
            let col = self.column(cname)?;
            if cols.iter().any(|c| c.col.col_num == col.col_num) {
                return refuse(name, format!("column {cname} is given twice"));
            }
            self.refuse_set(col)?;
            let (encoded, long) = self.plan_value(col, value)?;
            cols.push(PlannedColumn {
                col: col.clone(),
                encoded,
                long,
            });
        }
        let key_cols = cols.iter().any(|c| self.in_real_index(c.col.col_num));
        Ok(UpdatePlan { cols, key_cols })
    }

    /// Whether the column number is a key column of a real index.
    fn in_real_index(&self, col_num: u16) -> bool {
        self.raw
            .real_idxs
            .iter()
            .any(|i| i.cols.iter().any(|&(n, _)| n == col_num))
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
            let col = self.column(cname)?;
            if given.iter().any(|(c, _)| c.col_num == col.col_num) {
                return refuse(name, format!("column {cname} is given twice"));
            }
            self.refuse_set(col)?;
            given.push((col, value));
        }
        let mut row = RawRow::empty(&self.def, self.raw.max_cols, self.raw.var_cols)?;
        let mut longs = Vec::new();
        // First: assign the AutoNumber, before the row is built and before any
        // null check on it (an AutoNumber key is never null once assigned).
        let mut assigned = None;
        if let Some(auto) = self.def.columns.iter().find(|c| c.is_auto_number()) {
            let Some(a) = self.auto.filter(|a| a.col_num == auto.col_num) else {
                return refuse(
                    name,
                    format!("AutoNumber column {} has no assigned value", auto.name),
                );
            };
            let (encoded, _) = self.plan_value(auto, &Value::Long(a.value))?;
            row.set(name, auto, encoded)?;
            assigned = Some(a);
        }
        for &(col, value) in &given {
            let (encoded, long) = self.plan_value(col, value)?;
            row.set(name, col, encoded)?;
            longs.extend(long);
        }
        for col in &self.def.columns {
            if given.iter().any(|(c, _)| c.col_num == col.col_num)
                || assigned.is_some_and(|a| a.col_num == col.col_num)
            {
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
        Ok(InsertPlan {
            row,
            longs,
            auto: assigned,
        })
    }
}

/// A real index whose keys a call checks: every one is encoded (Semantics 6);
/// a unique one (flag 0x01, or the index of the primary key) is also checked
/// for duplicates, and one with NULL refused in every column (the primary
/// key, or flag 0x08) for NULLs.
struct CheckedIndex<'a> {
    label: String,
    unique: bool,
    no_nulls: bool,
    cols: Vec<&'a ColumnDef>,
    kcols: Vec<KeyColumn>,
}

impl Table {
    /// Refuse unless the indexes of the table can be maintained.
    ///
    /// A system table is refused first: insert, delete and a key update all
    /// pass here, and none of them is allowed on one until DDL support.
    pub(super) fn require_keyable(&self, s: &mut WriteSession) -> Result<(), WriteError> {
        if self.is_system {
            return refuse(
                &self.name,
                "it is a system table, which is not written until DDL support",
            );
        }
        s.keyable(&self.name, &self.def, &self.raw)
            .or_else(|why| refuse(&self.name, why))
    }

    /// Every real index of the table, with its key rules (K4, Semantics 6).
    fn checked_indexes(&self) -> Result<Vec<CheckedIndex<'_>>, WriteError> {
        let mut out = Vec::new();
        for (i, idx) in self.raw.real_idxs.iter().enumerate() {
            let pk = self
                .raw
                .logical
                .iter()
                .any(|l| l.real as usize == i && l.index_type == index_type::PRIMARY);
            let unique = pk || idx.flags & index_flags::UNIQUE != 0;
            let no_nulls = pk || idx.flags & index_flags::REQUIRED != 0;
            let label = index_label(&self.def, &self.raw, i);
            let mut cols = Vec::new();
            let mut kcols = Vec::new();
            for &(n, order) in &idx.cols {
                let col = self.def.columns.iter().find(|c| c.col_num == n);
                let built = col
                    .ok_or_else(|| "the column does not exist".to_string())
                    .and_then(|c| {
                        let r = keys::raw_column(&self.raw, n)?;
                        Ok((c, keys::key_column(c, r, self.def.text_encoding, order)?))
                    });
                let (col, k) = match built {
                    Ok(b) => b,
                    Err(why) => {
                        return refuse(
                            &self.name,
                            format!("index {label} column {n} has no key encoding ({why})"),
                        )
                    }
                };
                cols.push(col);
                kcols.push(k);
            }
            out.push(CheckedIndex {
                label,
                unique,
                no_nulls,
                cols,
                kcols,
            });
        }
        Ok(out)
    }

    /// The raw key columns of `row` in `idx`.
    fn key_raw<'r>(
        &self,
        idx: &CheckedIndex,
        row: &'r [u8],
        has_var: bool,
    ) -> Result<Vec<Raw<'r>>, WriteError> {
        rows::key_columns(row, has_var, &idx.cols)
            .or_else(|d| refuse(&self.name, format!("index {}: {}", idx.label, d.detail)))
    }

    /// The encoded key of `raw` in `idx`.
    fn encode_key(&self, idx: &CheckedIndex, raw: &[Raw]) -> Result<Vec<u8>, WriteError> {
        keys::encode(&idx.kcols, raw).or_else(|why| {
            // X3: name the column whose value alone is unkeyable, if one is.
            let col = idx
                .kcols
                .iter()
                .zip(raw)
                .zip(&idx.cols)
                .find(|((&k, &r), _)| keys::encode(&[k], &[r]).is_err())
                .map(|(_, c)| format!(", column {}", c.name))
                .unwrap_or_default();
            refuse(&self.name, format!("index {}{col}: {why}", idx.label))
        })
    }

    /// The key columns of `row` as text, for a message.
    fn key_text(&self, s: &mut WriteSession, idx: &CheckedIndex, row: &[u8]) -> String {
        let values = data::row_values_of(&mut s.reader, row, &self.def, &self.calculated);
        let shown: Vec<String> = idx
            .cols
            .iter()
            .map(|c| {
                let at = self.def.columns.iter().position(|d| d.col_num == c.col_num);
                match (&values, at) {
                    (Some(v), Some(at)) => {
                        super::text::value_text(&v[at]).unwrap_or_else(|| "NULL".into())
                    }
                    _ => "?".into(),
                }
            })
            .collect();
        shown.join(", ")
    }

    /// The key rules for the rows a call is about to write (`new_rows`: their
    /// bytes as they will be stored), before anything is staged. `excluded`
    /// are the rows the call replaces: their old keys are not compared, so a
    /// key may shift to a value another of them held.
    ///
    /// - Every real index, unique or not, must key each new row: a value
    ///   outside the proven set is refused here, never at save (Semantics 6).
    /// - A primary-key column, and a column of an index with flag 0x08,
    ///   refuses NULL.
    /// - In a unique index (flag 0x01, or the primary key) a key that has any
    ///   NULL column never collides (Access accepts repeated all-null and
    ///   partial-null keys, `docs/write-format-notes.md` §P3 fixtures); any
    ///   other key must differ from every live row outside `excluded` and
    ///   from the other rows of the call.
    ///
    /// `ponytail:` O(rows) per call (one walk of the table); cache the key
    /// sets per session if bulk inserts get slow.
    pub(super) fn check_keys(
        &self,
        s: &mut WriteSession,
        new_rows: &[&[u8]],
        excluded: &BTreeSet<RowId>,
    ) -> Result<(), WriteError> {
        let indexes = self.checked_indexes()?;
        if indexes.is_empty() {
            return Ok(());
        }
        let has_var = self.def.columns.iter().any(|c| !c.is_fixed);
        // Per index: the new keys and the row of the call that has each, and
        // the bytes of the first key column of those, so that a live row whose
        // first column differs from all of them is passed without encoding.
        // Only for a first column whose key is a function of its bytes alone:
        // a Text key folds case and storage form (X7), so Text rows are all
        // encoded.
        let raw_filter: Vec<bool> = indexes
            .iter()
            .map(|idx| !matches!(idx.kcols.first().map(|k| k.ty), Some(KeyType::Text { .. })))
            .collect();
        let mut news: Vec<HashMap<Vec<u8>, usize>> = vec![HashMap::new(); indexes.len()];
        let mut firsts: Vec<HashSet<Vec<u8>>> = vec![HashSet::new(); indexes.len()];
        for (r, row) in new_rows.iter().enumerate() {
            for (k, idx) in indexes.iter().enumerate() {
                let raw = self.key_raw(idx, row, has_var)?;
                let key = self.encode_key(idx, &raw)?;
                if let Some(at) = raw.iter().position(|c| matches!(c, Raw::Null)) {
                    if idx.no_nulls {
                        return Err(WriteError::KeyViolation(format!(
                            "table {} index {}: column {} is NULL, which this index does not \
                             allow",
                            self.name, idx.label, idx.cols[at].name
                        )));
                    }
                    // A key with a NULL column never collides.
                    continue;
                }
                if !idx.unique {
                    continue;
                }
                if let (true, Some(Raw::Bytes(b))) = (raw_filter[k], raw.first()) {
                    firsts[k].insert(b.to_vec());
                }
                if news[k].insert(key, r).is_some() {
                    let shown = self.key_text(s, idx, row);
                    return Err(WriteError::KeyViolation(format!(
                        "table {} index {}: key ({shown}) would be held by two rows of this call",
                        self.name, idx.label
                    )));
                }
            }
        }
        if news.iter().all(HashMap::is_empty) {
            return Ok(());
        }
        for e in walk(s, self)? {
            if excluded.contains(&e.id) {
                continue;
            }
            for (k, idx) in indexes.iter().enumerate() {
                if news[k].is_empty() {
                    continue;
                }
                let raw = self.key_raw(idx, &e.bytes, has_var)?;
                if raw.iter().any(|c| matches!(c, Raw::Null)) {
                    continue;
                }
                if let (true, Some(Raw::Bytes(b))) = (raw_filter[k], raw.first()) {
                    if !firsts[k].contains(*b) {
                        continue;
                    }
                }
                let key = self.encode_key(idx, &raw)?;
                if let Some(&r) = news[k].get(&key) {
                    let shown = self.key_text(s, idx, new_rows[r]);
                    return Err(WriteError::KeyViolation(format!(
                        "table {} index {}: key ({shown}) already held by row {}",
                        self.name, idx.label, e.id
                    )));
                }
            }
        }
        Ok(())
    }
}

/// One column of an update, as it goes into a row.
#[derive(Debug)]
struct PlannedColumn {
    col: ColumnDef,
    /// The bytes to `set`; for a long value a placeholder of the size of the
    /// descriptor and the inline data.
    encoded: Encoded,
    long: Option<LongValue>,
}

/// The columns an update sets, planned against the table.
#[derive(Debug)]
pub(super) struct UpdatePlan {
    cols: Vec<PlannedColumn>,
    /// A column set is a key column of a real index: the call needs a keyable
    /// table and the key checks. An update of other columns keeps every key.
    pub(super) key_cols: bool,
}

impl UpdatePlan {
    /// Set the columns in `row`, a long value as its placeholder.
    pub(super) fn apply(&self, table: &str, row: &mut RawRow) -> Result<(), WriteError> {
        for c in &self.cols {
            row.set(table, &c.col, c.encoded.clone())?;
        }
        Ok(())
    }

    /// Set the long values in `row` once they are stored: each descriptor,
    /// and the data when it is inline.
    fn apply_longs(
        &self,
        s: &mut WriteSession,
        table: &str,
        row: &mut RawRow,
    ) -> Result<(), WriteError> {
        for long in self.cols.iter().filter_map(|c| c.long.as_ref()) {
            let header = lval::write(s, long.maps.as_ref(), &long.data)?;
            let mut var = header.to_vec();
            if long.data.len() <= INLINE_MAX {
                var.extend_from_slice(&long.data);
            }
            row.set(table, &long.col, Encoded::Var(var))?;
        }
        Ok(())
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
    /// The AutoNumber the row got; its value is the counter to write.
    pub auto: Option<AutoAssign>,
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

/// Add `delta` to the row count in the first page of the table definition,
/// and set the AutoNumber counter there to `counter` when there is one, in the
/// same page write.
fn add_row_count(
    s: &mut WriteSession,
    tdef: u32,
    delta: i64,
    counter: Option<i32>,
) -> Result<(), WriteError> {
    let mut page = s.reader.read_page_copy(tdef)?;
    if let Some(c) = counter {
        let c = u32::try_from(c)
            .map_err(|_| WriteError::Unsupported("the AutoNumber counter is negative".into()))?;
        page[TDEF_AUTO_COUNTER..TDEF_AUTO_COUNTER + 4].copy_from_slice(&c.to_le_bytes());
    }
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
    insert_row(s, table, values, false)
}

/// The insert of the DDL code into MSysObjects or MSysACEs (Y2): the path of
/// [`insert`] with only the system-table refusal skipped. Every other check
/// stays: `refuse_table`, `keyable`, the key checks (uniqueness of `Id` and
/// of `ParentIdName`), the placement and the row count.
pub(super) fn insert_internal(
    s: &mut WriteSession,
    _: DdlToken,
    table: SysTable,
    values: &[(&str, Value)],
) -> Result<RowId, WriteError> {
    insert_row(s, table.name(), values, true)
}

/// `insert`'s body. `internal` skips the refusal of a system table, which
/// only [`insert_internal`] asks for.
fn insert_row(
    s: &mut WriteSession,
    table: &str,
    values: &[(&str, Value)],
    internal: bool,
) -> Result<RowId, WriteError> {
    let mut t = Table::load(s, table)?;
    t.refuse_table(Op::Insert)?;
    if internal {
        s.keyable(&t.name, &t.def, &t.raw)
            .or_else(|why| refuse(&t.name, why))?;
    } else {
        t.require_keyable(s)?;
    }
    t.assign_auto(s)?;
    let plan = t.plan_insert(values)?;
    t.check_keys(s, &[&plan.row.to_bytes()], &BTreeSet::new())?;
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
        add_row_count(s, t.page, 1, plan.auto.map(|a| a.value))?;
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
    t.require_keyable(s)?;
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
        add_row_count(s, t.page, -(ids.len() as i64), None)?;
        Ok(ids.len())
    })
}

/// Whether the stub that replaces a plain row is filled with zeros behind its
/// pointer, as Jackcess writes it. Access keeps the old bytes of the row
/// there; set this to `false` to do the same.
const ZERO_STUB_TAIL: bool = true;

/// One row of an update, decided before anything is staged.
struct Step {
    entry: Entry,
    row: RawRow,
    /// The new row fits where the data row is.
    in_place: bool,
}

pub(super) fn update(
    s: &mut WriteSession,
    table: &str,
    ids: &[RowId],
    set: &[(&str, Value)],
) -> Result<usize, WriteError> {
    let t = Table::load(s, table)?;
    t.refuse_table(Op::Update)?;
    let plan = t.plan_update(set)?;
    if plan.key_cols {
        t.require_keyable(s)?;
    }
    if ids.is_empty() {
        return refuse(table, "an update with no row ids");
    }
    let owned = owned_pages(s, &t)?;
    let has_var = t.def.columns.iter().any(|c| !c.is_fixed);
    let mut steps = Vec::with_capacity(ids.len());
    let mut seen = BTreeSet::new();
    let mut pc = Pages::new(&mut s.reader);
    for &id in ids {
        if !seen.insert(id) {
            return refuse(table, format!("row id {id} is given twice"));
        }
        let entry = resolve(&mut pc, &owned, t.page, id)
            .or_else(|e| refuse(table, format!("row id {id} is not a row of the table: {e}")))?;
        let mut row = raw_row(&entry.bytes, has_var)
            .or_else(|e| refuse(table, format!("row {id}: {}", e.detail)))?;
        plan.apply(table, &mut row)
            .or_else(|e| refuse(table, format!("row {id}: {e}")))?;
        let old_len = entry.bytes.len();
        let in_place = row.len() <= old_len;
        if in_place {
            row.pad_to(old_len);
            if row.len() != old_len {
                return refuse(
                    table,
                    format!("row {id} is {old_len} bytes, over {MAX_ROW}, and cannot be padded"),
                );
            }
        } else if entry.target.is_none() && old_len < 4 {
            return refuse(
                table,
                format!("row {id} is {old_len} bytes, too short to leave a stub of 4"),
            );
        }
        steps.push(Step {
            entry,
            row,
            in_place,
        });
    }
    if plan.key_cols {
        let news: Vec<Vec<u8>> = steps.iter().map(|st| st.row.to_bytes()).collect();
        let news: Vec<&[u8]> = news.iter().map(Vec::as_slice).collect();
        t.check_keys(s, &news, &seen)?;
    }
    s.staged(|s| {
        for step in steps {
            write_step(s, &t, &plan, step)?;
        }
        Ok(ids.len())
    })
}

/// Store the long values of a step and the row: in place, or behind a stub.
fn write_step(
    s: &mut WriteSession,
    t: &Table,
    plan: &UpdatePlan,
    step: Step,
) -> Result<(), WriteError> {
    let Step {
        entry,
        mut row,
        in_place,
    } = step;
    plan.apply_longs(s, &t.name, &mut row)?;
    let bytes = row.to_bytes();
    if in_place {
        let at = entry.target.unwrap_or(entry.id);
        let mut page = s.reader.read_page_copy(at.page)?;
        overwrite_row(&mut page, usize::from(at.row), &bytes)?;
        s.reader.write_page(at.page, page)?;
        return Ok(());
    }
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
    let slot = add_row(&mut page, &bytes, FLAG_TARGET)?;
    s.reader.write_page(page_no, page)?;
    let target = RowId {
        page: page_no,
        row: slot,
    };
    // The header slot keeps its number and span: it becomes a stub, or a stub
    // is pointed at the new row.
    let mut page = s.reader.read_page_copy(entry.id.page)?;
    let header = parse_data_page(&page)
        .slots
        .get(usize::from(entry.id.row))
        .copied()
        .ok_or_else(|| WriteError::Unsupported(format!("row {} has no slot", entry.id)))?;
    let mut stub = page[header.start..header.end].to_vec();
    if entry.target.is_none() && ZERO_STUB_TAIL {
        stub[4..].fill(0);
    }
    stub[..4].copy_from_slice(&target.pg_row().to_le_bytes());
    overwrite_row(&mut page, usize::from(entry.id.row), &stub)?;
    if entry.target.is_none() {
        set_flags(&mut page, usize::from(entry.id.row), FLAG_STUB)?;
    }
    s.reader.write_page(entry.id.page, page)?;
    if let Some(old) = entry.target {
        let mut page = s.reader.read_page_copy(old.page)?;
        set_flags(&mut page, usize::from(old.row), FLAG_DELETED)?;
        s.reader.write_page(old.page, page)?;
    }
    Ok(())
}
