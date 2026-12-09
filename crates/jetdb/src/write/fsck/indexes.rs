//! Phase PC-2: every real index of a table, read as a B-tree and compared
//! with the rows of the table.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::rc::Rc;

use super::{Checker, FindingKind, Severity, TableInfo};
use crate::table::ColumnDef;
use crate::write::btree::{self, TYPE_LEAF, TYPE_NODE};
use crate::write::keys::{self, KeyColumn, KeyType};
use crate::write::pages::{FLAG_STUB, FLAG_TARGET};
use crate::write::rows;
use crate::write::tdef_raw::RawRealIdx;

const FLAG_UNIQUE: u8 = 0x01;
const FLAG_IGNORE_NULLS: u8 = 0x02;
/// Order byte of an index column: set for ascending.
const ORDER_ASCENDING: u8 = 0x01;
/// Access allows 32 indexes per table; a table claiming more is not walked
/// past this many, which bounds the work a hostile file can ask for.
const MAX_INDEXES: usize = 64;
/// Findings of one kind shown per index; the rest are counted.
const SHOWN: usize = 3;

/// A counter that lets the first few findings of a kind through.
#[derive(Default)]
struct Cap {
    total: usize,
}

impl Cap {
    fn hit(&mut self) -> bool {
        self.total += 1;
        self.total <= SHOWN
    }

    fn more(&self) -> Option<usize> {
        self.total.checked_sub(SHOWN).filter(|&n| n > 0)
    }
}

/// What a leaf entry points at.
enum Target {
    /// The bytes of the live row, found directly or through a stub.
    Row(Vec<u8>),
    /// Not a live row; why.
    Bad(String),
    /// A broken stub, already reported as a row defect.
    Reported,
}

/// What two equal keys in a unique index mean.
enum Repeat {
    /// Both rows have a value in every key column: the index holds a key twice.
    Violation,
    /// Both rows have every key column null; Access lets those repeat.
    AllNull,
    /// Some key columns are null, or a row could not be read. Whether Access
    /// lets such keys repeat is not evidenced.
    Undecided,
}

/// The key columns of an index, when every one of them can be encoded.
struct KeyPlan<'t> {
    cols: Vec<(&'t ColumnDef, KeyColumn)>,
}

fn hex(b: &[u8]) -> String {
    b.iter().fold(String::new(), |mut s, x| {
        let _ = write!(s, "{x:02x}");
        s
    })
}

impl Checker<'_> {
    /// Check every real index of `t`. `live` is the number of live rows the
    /// row walk found, `None` when it could not run.
    pub(super) fn check_indexes(&mut self, t: &Rc<TableInfo>, live: Option<u64>) {
        let Some(raw) = &t.raw else { return };
        for (i, idx) in raw.real_idxs.iter().enumerate() {
            if i >= MAX_INDEXES {
                self.index_finding(
                    t,
                    Severity::Unchecked,
                    FindingKind::IndexLimit,
                    idx.root,
                    format!(
                        "index {i}: a table with more than {MAX_INDEXES} real indexes is \
                         checked only up to the {MAX_INDEXES}th"
                    ),
                );
                continue;
            }
            self.check_index(t, i, idx, live);
        }
    }

    fn index_finding(
        &mut self,
        t: &TableInfo,
        severity: Severity,
        kind: FindingKind,
        page: u32,
        detail: String,
    ) {
        self.add(severity, kind, Some(&t.name), Some(page), detail);
    }

    fn check_index(&mut self, t: &Rc<TableInfo>, i: usize, idx: &RawRealIdx, live: Option<u64>) {
        self.stats.indexes += 1;
        let root_type = self.types.get(idx.root as usize).copied();
        if !matches!(root_type, Some(TYPE_NODE | TYPE_LEAF)) {
            self.index_finding(
                t,
                Severity::Unchecked,
                FindingKind::IndexRootUnchecked,
                idx.root,
                format!(
                    "index {i}: the root page {} is {}, not an index page; the tree is not checked",
                    idx.root,
                    root_type.map_or("outside the file".to_string(), |ty| format!(
                        "of type {ty:#x}"
                    ))
                ),
            );
            return;
        }
        self.stats.indexes_walked += 1;
        let tree = btree::walk(&mut self.pc, &mut self.walked, idx.root);
        for d in &tree.defects {
            self.index_finding(
                t,
                Severity::Error,
                d.kind,
                d.page,
                format!("index {i}: {}", d.detail),
            );
        }
        for (kind, n) in &tree.more {
            self.index_finding(
                t,
                Severity::Error,
                *kind,
                idx.root,
                format!("index {i}: {n} more tree defects of this kind not listed"),
            );
        }
        if tree.defects.is_empty() {
            self.check_page_set(t, i, idx, &tree);
        }

        let plan = self.key_plan(t, i, idx);
        let mut cap_rows = Cap::default();
        let mut cap_keys = Cap::default();
        let mut cap_unique = Cap::default();
        let mut partial_null_repeats = 0usize;
        let mut unkeyed = (0usize, String::new());
        let mut keyed = 0u64;
        let mut entries = 0u64;
        let mut seen: BTreeMap<u32, [u64; 4]> = BTreeMap::new();
        let mut prev: Option<(Vec<u8>, u32)> = None;
        let unique = idx.flags & FLAG_UNIQUE != 0;
        for &leaf in &tree.leaves {
            let Ok(page) = self.pc.get(leaf) else {
                continue;
            };
            let ip = btree::parse_page(&page.bytes);
            for e in &ip.entries {
                entries += 1;
                let bit = &mut seen.entry(e.data_page).or_insert([0; 4])[usize::from(e.row) / 64];
                let mask = 1u64 << (e.row % 64);
                if *bit & mask != 0 && cap_rows.hit() {
                    self.index_finding(
                        t,
                        Severity::Error,
                        FindingKind::IndexRowPointer,
                        leaf,
                        format!(
                            "index {i}: two entries name row {} of page {}",
                            e.row, e.data_page
                        ),
                    );
                }
                *bit |= mask;
                let target = self.entry_target(t, e.ptr());
                match &target {
                    Target::Bad(why) => {
                        if cap_rows.hit() {
                            self.index_finding(
                                t,
                                Severity::Error,
                                FindingKind::IndexRowPointer,
                                leaf,
                                format!("index {i}: entry names a row that is not live: {why}"),
                            );
                        }
                    }
                    Target::Row(row) => {
                        if let Some(plan) = &plan {
                            match self.row_key(t, plan, row) {
                                Ok(want) if want != e.key => {
                                    keyed += 1;
                                    if cap_keys.hit() {
                                        self.index_finding(
                                            t,
                                            Severity::Error,
                                            FindingKind::IndexKeyMismatch,
                                            leaf,
                                            format!(
                                                "index {i}: entry for row {} of page {} has key \
                                                 {}, the row encodes {}",
                                                e.row,
                                                e.data_page,
                                                hex(&e.key),
                                                hex(&want)
                                            ),
                                        );
                                    }
                                }
                                Ok(_) => keyed += 1,
                                Err(why) => {
                                    unkeyed.0 += 1;
                                    if unkeyed.1.is_empty() {
                                        unkeyed.1 = why;
                                    }
                                }
                            }
                        }
                    }
                    Target::Reported => {}
                }
                if unique {
                    if let Some((pk, pptr)) = &prev {
                        if *pk == e.key {
                            match self.repeated_key(t, idx, *pptr, e.ptr()) {
                                Repeat::Violation => {
                                    if cap_unique.hit() {
                                        self.index_finding(
                                            t,
                                            Severity::Error,
                                            FindingKind::IndexUnique,
                                            leaf,
                                            format!(
                                                "index {i}: a unique index holds the key {} twice",
                                                hex(&e.key)
                                            ),
                                        );
                                    }
                                }
                                Repeat::AllNull => {}
                                Repeat::Undecided => partial_null_repeats += 1,
                            }
                        }
                    }
                    prev = Some((e.key.clone(), e.ptr()));
                }
            }
        }
        for (cap, kind, what) in [
            (&cap_rows, FindingKind::IndexRowPointer, "row pointer"),
            (&cap_keys, FindingKind::IndexKeyMismatch, "key"),
            (&cap_unique, FindingKind::IndexUnique, "duplicate key"),
        ] {
            if let Some(n) = cap.more() {
                self.index_finding(
                    t,
                    Severity::Error,
                    kind,
                    idx.root,
                    format!("index {i}: {n} more {what} defects not listed"),
                );
            }
        }
        if partial_null_repeats > 0 {
            self.index_finding(
                t,
                Severity::Unchecked,
                FindingKind::IndexUniqueUnchecked,
                idx.root,
                format!(
                    "index {i}: {partial_null_repeats} repeated key(s) with some null key columns \
                     or unreadable rows in a unique index; only all-null repeats are known to be allowed"
                ),
            );
        }
        self.stats.index_entries += entries;
        self.stats.index_entries_key_checked += keyed;
        if plan.is_some() && unkeyed.0 == 0 {
            if keyed > 0 {
                self.stats.indexes_key_checked += 1;
            } else if self.nothing_to_hold(t, idx, entries, live) {
                self.stats.indexes_verified_empty += 1;
            } else {
                self.index_finding(
                    t,
                    Severity::Unchecked,
                    FindingKind::IndexKeyUnchecked,
                    idx.root,
                    format!(
                        "index {i}: no key was compared: {entries} entries, {} live rows",
                        live.map_or("unknown".to_string(), |l| l.to_string())
                    ),
                );
            }
        }
        if unkeyed.0 > 0 {
            self.index_finding(
                t,
                Severity::Unchecked,
                FindingKind::IndexKeyUnchecked,
                idx.root,
                format!(
                    "index {i}: {} rows could not be keyed: {}",
                    unkeyed.0, unkeyed.1
                ),
            );
        }
        self.check_cardinality(t, i, idx, entries, live);
    }

    /// The pages the walk reached against the usage map of the index.
    fn check_page_set(&mut self, t: &TableInfo, i: usize, idx: &RawRealIdx, tree: &btree::Tree) {
        let Some(mapped) = t.index_pages.get(&i) else {
            return;
        };
        for (what, set) in [
            (
                "a page of the tree is not in the usage map",
                tree.pages.difference(mapped),
            ),
            (
                "a page of the usage map is not in the tree",
                mapped.difference(&tree.pages),
            ),
        ] {
            let pages: Vec<u32> = set.copied().collect();
            if let Some(&first) = pages.first() {
                self.index_finding(
                    t,
                    Severity::Error,
                    FindingKind::IndexPagesMismatch,
                    first,
                    format!(
                        "index {i} (root {}): {what}; {} page(s), first {:?}",
                        idx.root,
                        pages.len(),
                        &pages[..pages.len().min(5)]
                    ),
                );
            }
        }
    }

    /// The columns of the index with their key types, or `None` after
    /// reporting why the keys of this index are not checked.
    fn key_plan<'t>(
        &mut self,
        t: &'t TableInfo,
        i: usize,
        idx: &RawRealIdx,
    ) -> Option<KeyPlan<'t>> {
        let reason = match &t.def {
            None => Some("the table model is unreadable".to_string()),
            Some(def) => {
                let mut cols = Vec::new();
                let mut reason = None;
                for &(col_num, order) in &idx.cols {
                    let Some(col) = def.columns.iter().find(|c| c.col_num == col_num) else {
                        reason = Some(format!("column {col_num} is missing"));
                        break;
                    };
                    let usable = KeyType::of(&col.col_type).filter(|_| !col.is_calculated);
                    match usable {
                        Some(ty) => cols.push((
                            col,
                            KeyColumn {
                                ty,
                                ascending: order & ORDER_ASCENDING != 0,
                            },
                        )),
                        None => {
                            reason = Some(if col.is_calculated {
                                "calculated column".to_string()
                            } else {
                                format!("{:?} column", col.col_type)
                            });
                            break;
                        }
                    }
                }
                if reason.is_none() {
                    return Some(KeyPlan { cols });
                }
                reason
            }
        };
        self.index_finding(
            t,
            Severity::Unchecked,
            FindingKind::IndexKeyUnchecked,
            idx.root,
            format!(
                "index {i}: keys are not checked ({})",
                reason.unwrap_or_default()
            ),
        );
        None
    }

    /// The key a row must have in the index, from its raw bytes.
    fn row_key(&mut self, t: &TableInfo, plan: &KeyPlan, row: &[u8]) -> Result<Vec<u8>, String> {
        let def = t.def.as_ref().ok_or("no table model")?;
        let has_var = def.columns.iter().any(|c| !c.is_fixed);
        let cols: Vec<&ColumnDef> = plan.cols.iter().map(|(c, _)| *c).collect();
        let raw = rows::key_columns(row, has_var, &cols).map_err(|d| d.detail)?;
        let kcols: Vec<KeyColumn> = plan.cols.iter().map(|(_, k)| *k).collect();
        keys::encode(&kcols, &raw)
    }

    /// What the entry pointer `ptr` names: the bytes of a live row, which
    /// the pointer of a moved row reaches through its stub.
    fn entry_target(&mut self, t: &TableInfo, ptr: u32) -> Target {
        let Some(owned) = &t.owned else {
            return Target::Reported;
        };
        if !owned.pages.contains(&(ptr >> 8)) {
            return Target::Bad(format!("page {} is not a data page of the table", ptr >> 8));
        }
        let r = match self.pc.row(ptr) {
            Ok(r) => r,
            Err(e) => return Target::Bad(e),
        };
        match r.slot.flags {
            0 => Target::Row(r.bytes().to_vec()),
            FLAG_STUB => {
                let Some(stub) = r.bytes().get(..4) else {
                    return Target::Reported;
                };
                let to = u32::from_le_bytes([stub[0], stub[1], stub[2], stub[3]]);
                if !owned.pages.contains(&(to >> 8)) {
                    return Target::Reported;
                }
                match self.pc.row(to) {
                    Ok(m) if m.slot.flags == FLAG_TARGET => Target::Row(m.bytes().to_vec()),
                    _ => Target::Reported,
                }
            }
            flags => Target::Bad(format!("the slot is flagged {flags:#x}")),
        }
    }

    /// Classify two entries with equal keys by the null columns of their rows.
    /// Only repeats of all-null keys are evidenced (the corpus has them in
    /// `TableUnique1_temp` and `TableUnique2_temp`), so only those pass.
    fn repeated_key(&mut self, t: &TableInfo, idx: &RawRealIdx, a: u32, b: u32) -> Repeat {
        let Some(def) = &t.def else {
            return Repeat::Undecided;
        };
        let has_var = def.columns.iter().any(|c| !c.is_fixed);
        // A boolean is never null (its value is the null-mask bit), so an
        // index that has one never has an all-null key.
        let nums: Vec<u16> = idx
            .cols
            .iter()
            .filter(|&&(n, _)| {
                def.columns
                    .iter()
                    .any(|c| c.col_num == n && c.col_type != crate::format::ColumnType::Boolean)
            })
            .map(|&(n, _)| n)
            .collect();
        let all_possible = nums.len() == idx.cols.len();
        let mut kinds = [false; 2];
        for (k, p) in [a, b].into_iter().enumerate() {
            let Target::Row(row) = self.entry_target(t, p) else {
                return Repeat::Undecided;
            };
            let Ok(nulls) = rows::null_columns(&row, has_var, &nums) else {
                return Repeat::Undecided;
            };
            if nulls.iter().any(|&n| n) {
                if !(all_possible && nulls.iter().all(|&n| n)) {
                    return Repeat::Undecided;
                }
                kinds[k] = true;
            }
        }
        match kinds {
            [false, false] => Repeat::Violation,
            [true, true] => Repeat::AllNull,
            _ => Repeat::Undecided,
        }
    }

    /// Whether an index with no compared key is empty for a reason: the table
    /// has no row it must hold, or every row has all key columns null and the
    /// index ignores those.
    fn nothing_to_hold(
        &mut self,
        t: &TableInfo,
        idx: &RawRealIdx,
        entries: u64,
        live: Option<u64>,
    ) -> bool {
        let Some(live) = live else { return false };
        if entries != 0 {
            return false;
        }
        live == 0
            || (idx.flags & FLAG_IGNORE_NULLS != 0
                && self.null_rows(t, idx).is_some_and(|(all, _)| all == live))
    }

    /// Entries against live rows. An index that skips null keys is not
    /// checked, but the counts that decide the rule are reported.
    fn check_cardinality(
        &mut self,
        t: &TableInfo,
        i: usize,
        idx: &RawRealIdx,
        entries: u64,
        live: Option<u64>,
    ) {
        let Some(live) = live else { return };
        if idx.flags & FLAG_IGNORE_NULLS != 0 {
            let (all, any) = self.null_rows(t, idx).unwrap_or((0, 0));
            let fits = if entries == live {
                "every row is indexed"
            } else if entries + all == live {
                "rows with all key columns null are skipped"
            } else if entries + any == live {
                "rows with any key column null are skipped"
            } else {
                "neither rule fits"
            };
            self.index_finding(
                t,
                Severity::Unchecked,
                FindingKind::IndexCardinalityUnchecked,
                idx.root,
                format!(
                    "index {i}: the index ignores nulls; {entries} entries, {live} live rows, \
                     {all} rows with all key columns null, {any} with any ({fits})"
                ),
            );
        } else if entries != live {
            self.index_finding(
                t,
                Severity::Error,
                FindingKind::IndexCardinality,
                idx.root,
                format!("index {i}: {entries} entries for {live} live rows"),
            );
        }
    }

    /// How many live rows have a null in every, and in any, key column of
    /// the index. A boolean is never null.
    fn null_rows(&mut self, t: &TableInfo, idx: &RawRealIdx) -> Option<(u64, u64)> {
        let (def, owned) = (t.def.as_ref()?, t.owned.as_ref()?);
        let has_var = def.columns.iter().any(|c| !c.is_fixed);
        let nums: Vec<u16> = idx
            .cols
            .iter()
            .map(|&(n, _)| n)
            .filter(|n| {
                def.columns
                    .iter()
                    .any(|c| c.col_num == *n && c.col_type != crate::format::ColumnType::Boolean)
            })
            .collect();
        let all_cols = nums.len() == idx.cols.len();
        let (mut all, mut any) = (0u64, 0u64);
        for &p in &owned.pages {
            let Ok(page) = self.pc.get(p) else { continue };
            let Some(dp) = &page.data else { continue };
            for (r, slot) in dp.slots.iter().enumerate() {
                if !slot.ok || slot.flags != 0 && slot.flags != FLAG_STUB {
                    continue;
                }
                let ptr = p << 8 | r as u32;
                let Target::Row(row) = self.entry_target(t, ptr) else {
                    continue;
                };
                let Ok(nulls) = rows::null_columns(&row, has_var, &nums) else {
                    continue;
                };
                if nulls.iter().any(|&n| n) {
                    any += 1;
                    if all_cols && nulls.iter().all(|&n| n) {
                        all += 1;
                    }
                }
            }
        }
        Some((all, any))
    }
}
