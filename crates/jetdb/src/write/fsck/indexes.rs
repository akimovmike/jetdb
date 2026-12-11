//! Phase PC-2: every real index of a table, read as a B-tree and compared
//! with the rows of the table.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::rc::Rc;

use sha2::{Digest, Sha256};

use super::{Checker, Finding, FindingKind, IndexScope, Severity, TableInfo};
use crate::table::{ColumnDef, TableDef};
use crate::write::btree::{self, TYPE_LEAF, TYPE_NODE};
use crate::write::keys::{self, KeyColumn, KeyType, Raw};
use crate::write::pages::Pages;
use crate::write::pages::{FLAG_STUB, FLAG_TARGET};
use crate::write::rows;
use crate::write::tdef_raw::{RawRealIdx, RawTdef};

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
    /// Both rows have a null key column (all of them, or only some); Access
    /// lets those repeat.
    NullKey,
    /// A row could not be read, or the rows disagree about having a null key
    /// column (so their keys cannot be equal).
    Undecided,
}

/// The key columns of an index, when every one of them can be encoded.
struct KeyPlan<'t> {
    cols: Vec<(&'t ColumnDef, KeyColumn)>,
}

/// The target of the entry pointer `ptr` into a table that owns `owned`.
fn resolve_entry(pc: &mut Pages, owned: Option<&BTreeSet<u32>>, ptr: u32) -> Target {
    let Some(owned) = owned else {
        return Target::Reported;
    };
    if !owned.contains(&(ptr >> 8)) {
        return Target::Bad(format!("page {} is not a data page of the table", ptr >> 8));
    }
    let r = match pc.row(ptr) {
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
            if !owned.contains(&(to >> 8)) {
                return Target::Reported;
            }
            match pc.row(to) {
                Ok(m) if m.slot.flags == FLAG_TARGET => Target::Row(m.bytes().to_vec()),
                _ => Target::Reported,
            }
        }
        flags => Target::Bad(format!("the slot is flagged {flags:#x}")),
    }
}

/// One digest per index of `idxs`, over every row header of the table:
/// the owned data pages ascending, the slots of each ascending, for the
/// slots flagged 0 (a live row) or 0x4000 (a stub). Per row the stream has
/// the pointer of the header slot as `u32` LE, then for each key column of
/// the index its raw bytes as `rows::key_columns` gives them: a null is
/// `[0]`, a boolean `[1, b]`, bytes `[2, len u16 LE, bytes]`. A moved row is
/// read through its stub, but the stream is keyed by the header slot, which
/// a move leaves in place (a target slot, 0x8000, is never a header).
///
/// An index digests to `None` when any row cannot be resolved or keyed, or a
/// key column is not in the table model, so a gate that compares digests
/// refuses.
pub(in crate::write) fn index_digests(
    pc: &mut Pages,
    owned: Option<&BTreeSet<u32>>,
    def: Option<&TableDef>,
    idxs: &[RawRealIdx],
) -> Vec<Option<[u8; 32]>> {
    let Some(def) = def else {
        return vec![None; idxs.len()];
    };
    let has_var = def.columns.iter().any(|c| !c.is_fixed);
    let cols: Vec<Option<Vec<&ColumnDef>>> = idxs
        .iter()
        .map(|idx| {
            idx.cols
                .iter()
                .map(|&(n, _)| def.columns.iter().find(|c| c.col_num == n))
                .collect()
        })
        .collect();
    let mut hashers: Vec<Option<Sha256>> = cols
        .iter()
        .map(|c| c.as_ref().map(|_| Sha256::new()))
        .collect();
    let Some(pages) = owned else {
        return vec![None; idxs.len()];
    };
    for &page in pages {
        let Ok(p) = pc.get(page) else {
            return vec![None; idxs.len()];
        };
        let Some(data) = &p.data else {
            return vec![None; idxs.len()];
        };
        for (slot, s) in data.slots.iter().enumerate() {
            if s.flags != 0 && s.flags != FLAG_STUB {
                continue;
            }
            let Some(ptr) = u8::try_from(slot).ok().map(|r| page << 8 | u32::from(r)) else {
                return vec![None; idxs.len()];
            };
            let Target::Row(row) = resolve_entry(pc, owned, ptr) else {
                return vec![None; idxs.len()];
            };
            for (h, cols) in hashers.iter_mut().zip(&cols) {
                let (Some(hash), Some(cols)) = (h.as_mut(), cols) else {
                    continue;
                };
                if !hash_row(hash, ptr, &row, has_var, cols) {
                    *h = None;
                }
            }
        }
    }
    hashers
        .into_iter()
        .map(|h| h.map(|h| h.finalize().into()))
        .collect()
}

/// Add one row to `hash`; `false` when its key columns can't be read.
fn hash_row(hash: &mut Sha256, ptr: u32, row: &[u8], has_var: bool, cols: &[&ColumnDef]) -> bool {
    let Ok(raw) = rows::key_columns(row, has_var, cols) else {
        return false;
    };
    hash.update(ptr.to_le_bytes());
    for r in raw {
        match r {
            Raw::Null => hash.update([0]),
            Raw::Boolean(b) => hash.update([1, u8::from(b)]),
            Raw::Bytes(b) => {
                let Ok(len) = u16::try_from(b.len()) else {
                    return false;
                };
                hash.update([2]);
                hash.update(len.to_le_bytes());
                hash.update(b);
            }
        }
    }
    true
}

/// The columns of `idx` that can be null (a boolean never is), and whether
/// that is every column, so that a row can have all key columns null.
fn null_columns_of(def: &TableDef, idx: &RawRealIdx) -> (Vec<u16>, bool) {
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
    let all = nums.len() == idx.cols.len();
    (nums, all)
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
        self.register_scopes(t, raw);
        for (i, idx) in raw.real_idxs.iter().enumerate() {
            if i >= MAX_INDEXES {
                self.index_finding(
                    t,
                    i,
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

    /// The gate scope of each real index below `MAX_INDEXES`; an index past
    /// it has none, so a finding about it never passes the gate.
    fn register_scopes(&mut self, t: &TableInfo, raw: &RawTdef) {
        let n = raw.real_idxs.len().min(MAX_INDEXES);
        let digests = index_digests(
            &mut self.pc,
            t.owned.as_ref().map(|o| &o.pages),
            t.def.as_ref(),
            &raw.real_idxs[..n],
        );
        for (i, (idx, digest)) in raw.real_idxs.iter().zip(digests).enumerate() {
            let mut pages: BTreeSet<u32> = raw.chain.iter().copied().collect();
            for set in [t.index_pages.get(&i), t.index_map_pages.get(&i)]
                .into_iter()
                .flatten()
            {
                pages.extend(set);
            }
            self.index_scopes.insert(
                (t.name.clone(), i as u16),
                IndexScope {
                    root: idx.root,
                    pages,
                    digest,
                    checked: false,
                },
            );
        }
    }

    fn index_finding(
        &mut self,
        t: &TableInfo,
        i: usize,
        severity: Severity,
        kind: FindingKind,
        page: u32,
        detail: String,
    ) {
        self.push(Finding {
            severity,
            kind,
            object: Some(t.name.clone()),
            page: Some(page),
            index: Some(u16::try_from(i).unwrap_or(u16::MAX)),
            detail,
        });
    }

    fn check_index(&mut self, t: &Rc<TableInfo>, i: usize, idx: &RawRealIdx, live: Option<u64>) {
        self.stats.indexes += 1;
        let root_type = self.types.get(idx.root as usize).copied();
        if !matches!(root_type, Some(TYPE_NODE | TYPE_LEAF)) {
            self.index_finding(
                t,
                i,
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
                i,
                Severity::Error,
                d.kind,
                d.page,
                format!("index {i}: {}", d.detail),
            );
        }
        for (kind, n) in &tree.more {
            self.index_finding(
                t,
                i,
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
        let mut cap_nulls = Cap::default();
        // For an index that ignores nulls: the columns whose null decides
        // whether a row is skipped, and whether a row can be all-null at all.
        let ignore_nulls = idx.flags & FLAG_IGNORE_NULLS != 0;
        let null_plan = t.def.as_ref().filter(|_| ignore_nulls).map(|def| {
            let (nums, all_possible) = null_columns_of(def, idx);
            (def.columns.iter().any(|c| !c.is_fixed), nums, all_possible)
        });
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
                        i,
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
                                i,
                                Severity::Error,
                                FindingKind::IndexRowPointer,
                                leaf,
                                format!("index {i}: entry names a row that is not live: {why}"),
                            );
                        }
                    }
                    Target::Row(row) => {
                        if let Some((has_var, nums, true)) = &null_plan {
                            let nulls = rows::null_columns(row, *has_var, nums);
                            if nulls.is_ok_and(|n| n.iter().all(|&x| x)) && cap_nulls.hit() {
                                self.index_finding(
                                    t,
                                    i,
                                    Severity::Error,
                                    FindingKind::IndexCardinality,
                                    leaf,
                                    format!(
                                        "index {i}: an index that ignores nulls holds an entry \
                                         for row {} of page {}, whose key columns are all null",
                                        e.row, e.data_page
                                    ),
                                );
                            }
                        }
                        if let Some(plan) = &plan {
                            match self.row_key(t, plan, row) {
                                Ok(want) if want != e.key => {
                                    keyed += 1;
                                    if cap_keys.hit() {
                                        self.index_finding(
                                            t,
                                            i,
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
                                            i,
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
                                Repeat::NullKey => {}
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
            (&cap_nulls, FindingKind::IndexCardinality, "all-null entry"),
        ] {
            if let Some(n) = cap.more() {
                self.index_finding(
                    t,
                    i,
                    Severity::Error,
                    kind,
                    idx.root,
                    format!("index {i}: {n} more {what} defects not listed"),
                );
            }
        }
        if partial_null_repeats > 0 {
            self.index_finding(
                t, i,
                Severity::Unchecked,
                FindingKind::IndexUniqueUnchecked,
                idx.root,
                format!(
                    "index {i}: {partial_null_repeats} repeated key(s) in a unique index whose rows \
                     could not be read; only repeats with a null key column are known to be allowed"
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
                    i,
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
                i,
                Severity::Unchecked,
                FindingKind::IndexKeyUnchecked,
                idx.root,
                format!(
                    "index {i}: {} rows could not be keyed: {}",
                    unkeyed.0, unkeyed.1
                ),
            );
        }
        let exact = self.check_cardinality(t, i, idx, entries, live);
        let clean = tree.defects.is_empty()
            && tree.more.is_empty()
            && tree.node_chain_ok
            && tree.stale_separators == 0;
        let compared = plan.is_some()
            && unkeyed.0 == 0
            && keyed == entries
            && cap_keys.total == 0
            && cap_rows.total == 0
            && cap_nulls.total == 0
            && exact;
        let empty = root_type == Some(TYPE_LEAF) && entries == 0 && live == Some(0);
        if clean && (compared || empty) {
            if let Some(scope) = self.index_scopes.get_mut(&(t.name.clone(), i as u16)) {
                scope.checked = true;
            }
        }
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
                    i,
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
            i,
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
        resolve_entry(&mut self.pc, t.owned.as_ref().map(|o| &o.pages), ptr)
    }

    /// Classify two entries with equal keys by the null columns of their rows.
    ///
    /// A key with a null column is not a duplicate: the VM probe of
    /// `docs/write-format-notes.md` (§P3 fixtures, "Unique indexes and nulls")
    /// had Access accept, on Jet4, ACE12 and ACE14, a second row with an
    /// all-null key and a second `(1, null)` in a unique `(x, y)` index; the
    /// corpus holds all-null repeats in `TableUnique1_temp` and
    /// `TableUnique2_temp`. Equal encoded keys have equal null positions (every
    /// column's flag byte encodes null), so when both rows are readable and
    /// have a null key column the repeat is allowed. No null column in both is
    /// a violation. The rows disagreeing, or one that cannot be read, is
    /// `Undecided`.
    fn repeated_key(&mut self, t: &TableInfo, idx: &RawRealIdx, a: u32, b: u32) -> Repeat {
        let Some(def) = &t.def else {
            return Repeat::Undecided;
        };
        let has_var = def.columns.iter().any(|c| !c.is_fixed);
        // A boolean is never null (its value is the null-mask bit), so it is
        // left out: it cannot make a key a null key.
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
        let mut kinds = [false; 2];
        for (k, p) in [a, b].into_iter().enumerate() {
            let Target::Row(row) = self.entry_target(t, p) else {
                return Repeat::Undecided;
            };
            let Ok(nulls) = rows::null_columns(&row, has_var, &nums) else {
                return Repeat::Undecided;
            };
            kinds[k] = nulls.iter().any(|&n| n);
        }
        match kinds {
            [false, false] => Repeat::Violation,
            [true, true] => Repeat::NullKey,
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

    /// Entries against live rows; `true` when the count is proven exact.
    /// An index that ignores nulls skips the rows whose key columns are all
    /// null, so there `entries + all-null rows` must equal the live rows (the
    /// all-null entries themselves are reported in the entry loop).
    fn check_cardinality(
        &mut self,
        t: &TableInfo,
        i: usize,
        idx: &RawRealIdx,
        entries: u64,
        live: Option<u64>,
    ) -> bool {
        let Some(live) = live else { return false };
        if idx.flags & FLAG_IGNORE_NULLS != 0 {
            let Some((all, any)) = self.null_rows(t, idx) else {
                self.index_finding(
                    t,
                    i,
                    Severity::Unchecked,
                    FindingKind::IndexCardinalityUnchecked,
                    idx.root,
                    format!(
                        "index {i}: the index ignores nulls; {entries} entries, {live} live \
                         rows, the null rows could not be counted"
                    ),
                );
                return false;
            };
            if entries + all == live {
                return true;
            }
            self.index_finding(
                t,
                i,
                Severity::Error,
                FindingKind::IndexCardinality,
                idx.root,
                format!(
                    "index {i}: the index ignores nulls; {entries} entries and {all} rows with \
                     all key columns null for {live} live rows ({any} rows with any key column null)"
                ),
            );
            false
        } else if entries != live {
            self.index_finding(
                t,
                i,
                Severity::Error,
                FindingKind::IndexCardinality,
                idx.root,
                format!("index {i}: {entries} entries for {live} live rows"),
            );
            false
        } else {
            true
        }
    }

    /// How many live rows have a null in every, and in any, key column of
    /// the index. A boolean is never null.
    fn null_rows(&mut self, t: &TableInfo, idx: &RawRealIdx) -> Option<(u64, u64)> {
        let (def, owned) = (t.def.as_ref()?, t.owned.as_ref()?);
        let has_var = def.columns.iter().any(|c| !c.is_fixed);
        let (nums, all_cols) = null_columns_of(def, idx);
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
