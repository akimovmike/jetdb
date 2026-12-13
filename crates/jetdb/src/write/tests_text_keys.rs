//! Text keys against every Access-written text index of the corpus
//! and of the P3b sweep fixtures: the oracle for the ported encoder. The
//! scans run inside `proven::all_proven`, which admits every parameter except
//! an entry over 510 bytes, and record what each key that equals Access's
//! entry reported (`Evidence`); the generated table (`collate/proven.rs`) is
//! the default everywhere else.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Cursor;
use std::path::PathBuf;
use std::sync::OnceLock;

use super::super::btree;
use super::super::collate::{self, proven, Param};
use super::super::pages::{Pages, FLAG_STUB, FLAG_TARGET, PAGE_SIZE};
use super::super::rows::{
    self,
    tests_rows::{for_each_table, Tbl},
};
use super::super::tdef_raw::RawColumn;
use super::super::tests::run_all;
use super::super::{FindingKind, FsckReport, Severity};
use super::*;
use crate::file::PageReader;
use crate::format::{ColumnType, JetVersion};

const LISTED: usize = 40;

fn hex(b: &[u8]) -> String {
    b.iter()
        .map(|x| format!("{x:02X}"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn other(c: Collation) -> Collation {
    match c {
        Collation::GenLegacy => Collation::General,
        Collation::General => Collation::GenLegacy,
    }
}

/// What one index of the corpus gave.
#[derive(Default)]
pub(super) struct IdxScan {
    path: PathBuf,
    file: String,
    table: String,
    index: usize,
    cohort: String,
    /// Collation of the first Text column; `mixed` when another differs.
    coll: Option<Collation>,
    mixed: bool,
    walkable: bool,
    entries: u64,
    compared: u64,
    unresolved: u64,
    /// Rows whose entry is over 510 bytes (X8), and other unkeyable rows.
    over510: Vec<String>,
    unkeyed: Vec<String>,
    /// Unkeyable rows whose Text value is `FF FE` + even bytes (`ambiguous_bom`).
    bom: Vec<String>,
    mismatches: Vec<String>,
    root: u32,
    /// Entries with a non-null Text value.
    nonnull: u64,
    fsck_mismatch: bool,
    fsck_unkeyed: bool,
    /// Whether the production table's fsck reports the index unkeyed.
    prod_unkeyed: bool,
    /// Direction of each Text column of the index: `asc`, `desc`, `asc+desc`.
    dir: String,
    /// The same mismatches, structured.
    mismatch_recs: Vec<MismatchRec>,
    /// Entries over 510 bytes by our untruncated key, against Access's entry.
    pub trunc: Vec<TruncRec>,
    /// Production table (`Opts::prod_keys`): entries keyed, and the entries
    /// that matched Access's under `all_proven` and are refused.
    prod_keyed: u64,
    prod_refused: Vec<Refusal>,
    /// Entries whose key reports `PCase` 3 (F6), with where Access put them.
    pcase3: Vec<Pcase3Rec>,
}

/// A key that differs from Access's entry.
#[allow(dead_code)]
pub(super) struct MismatchRec {
    pub file: String,
    pub table: String,
    pub index: usize,
    pub ptr: u32,
    pub dir: String,
    pub coll: Collation,
    pub units: Vec<Vec<u16>>,
    pub ours: Vec<u8>,
    pub access: Vec<u8>,
    pub at: usize,
}

/// An entry whose untruncated key is over 510 bytes.
pub(super) struct TruncRec {
    pub file: String,
    pub table: String,
    pub index: usize,
    pub dir: String,
    pub cohort: String,
    pub coll: Collation,
    pub units: Vec<Vec<u16>>,
    pub full_len: usize,
    pub access_len: usize,
    pub eq_full: bool,
    pub eq_trunc: bool,
    pub common: usize,
}

/// An entry the production table refuses although it equals Access's.
#[allow(dead_code)]
pub(super) struct Refusal {
    pub ptr: u32,
    pub units: Vec<Vec<u16>>,
    pub matched: bool,
    pub param: Option<(Collation, Param, u32)>,
    pub why: String,
}

/// F6 evidence: a key that reports `PCase` 3.
#[allow(dead_code)]
pub(super) struct Pcase3Rec {
    pub ptr: u32,
    pub units: Vec<Vec<u16>>,
    pub ours: Vec<u8>,
    pub access: Vec<u8>,
    pub equal: bool,
    /// Position in tree order, and the positions of entries whose key is a
    /// proper prefix of Access's key of this one.
    pub pos: usize,
    pub prefix_of: Vec<usize>,
    pub order: Vec<(Vec<u8>, u32)>,
}

/// Whether a Text key column holds `FF FE` followed by an even number of bytes.
/// Access stores a value that starts with U+FEFF uncompressed, so its first two
/// bytes are the compressed-text marker and the value reads as compressed text:
/// its units cannot be known, and the row stays unkeyable.
fn ambiguous_bom(raw: &[Raw], kcols: &[KeyColumn]) -> bool {
    raw.iter().zip(kcols).any(|(r, k)| {
        matches!((r, k.ty), (Raw::Bytes(b), KeyType::Text { .. })
            if b.starts_with(&[0xFF, 0xFE]) && b.len() % 2 == 0)
    })
}

impl IdxScan {
    fn checked(&self) -> bool {
        self.walkable
            && self.mismatches.is_empty()
            && self.unkeyed.is_empty()
            && self.bom.is_empty()
    }
}

#[derive(Default)]
struct Census {
    units: BTreeMap<&'static str, BTreeSet<u16>>,
    values: u64,
    max_ioffset: u32,
    max_extra: u32,
    max_upos: u32,
    max_ucount: u32,
    max_zrun: u32,
    max_entry: usize,
    sections: BTreeSet<u32>,
    pcase: BTreeMap<u32, u64>,
    pcase3_values: u64,
}

#[derive(Default)]
pub(super) struct Scan {
    pub idxs: Vec<IdxScan>,
    census: BTreeMap<String, Census>,
    not_walkable: u64,
    pub ev: Evidence,
}

/// The census-A parameters, in the order of the generated table.
pub(super) const ALL_PARAMS: [Param; 12] = [
    Param::Unit,
    Param::IOffset,
    Param::ExtraLen,
    Param::PCase,
    Param::UPos,
    Param::UCount,
    Param::ZRun,
    Param::Sections,
    Param::EntryLen,
    Param::Composite,
    Param::Positions,
    Param::Truncated,
];

/// Index of `p` in [`ALL_PARAMS`]; exhaustive, so a new variant fails to build.
pub(super) fn pidx(p: Param) -> usize {
    match p {
        Param::Unit => 0,
        Param::IOffset => 1,
        Param::ExtraLen => 2,
        Param::PCase => 3,
        Param::UPos => 4,
        Param::UCount => 5,
        Param::ZRun => 6,
        Param::Sections => 7,
        Param::EntryLen => 8,
        Param::Composite => 9,
        Param::Positions => 10,
        Param::Truncated => 11,
    }
}

pub(super) fn coll_name(c: Collation) -> &'static str {
    match c {
        Collation::GenLegacy => "GenLegacy",
        Collation::General => "General",
    }
}

/// The values of each parameter that keys equal to Access's entries reported.
#[derive(Default)]
pub(super) struct Obs {
    seen: [Vec<bool>; ALL_PARAMS.len()],
    /// Matching keys (encoded text values).
    pub keys: u64,
    /// Units seen in a matching key with an offset-dependent item (an extra
    /// code or an unprintable code) after them: their effect on `charOffset`
    /// was compared. Only for keys with one Text column.
    pub unit_ex: Vec<bool>,
    /// Units seen in a matching key with no such item after them.
    pub unit_tail: Vec<bool>,
}

impl Obs {
    fn mark(&mut self, p: Param, v: u32) {
        let s = &mut self.seen[pidx(p)];
        let v = v as usize;
        if v >= s.len() {
            s.resize(v + 1, false);
        }
        s[v] = true;
    }

    #[allow(dead_code)]
    pub fn has(&self, p: Param, v: u32) -> bool {
        self.seen[pidx(p)].get(v as usize).copied().unwrap_or(false)
    }

    /// The observed values of `p`, ascending.
    pub fn values(&self, p: Param) -> Vec<u32> {
        self.seen[pidx(p)]
            .iter()
            .enumerate()
            .filter(|(_, &b)| b)
            .map(|(i, _)| i as u32)
            .collect()
    }
}

/// What the scans learned about the encoder, per collation name.
#[derive(Default)]
pub(super) struct Evidence {
    /// Parameters reported by keys that equal Access's entry.
    pub matched: BTreeMap<&'static str, Obs>,
    /// Units of the one-unit keys that differ from Access's entry: removed
    /// from the proven set without exoneration.
    pub mismatch_units: BTreeMap<&'static str, BTreeSet<u32>>,
    /// Units of the longer keys that differ from Access's entry (listed; the
    /// ex/tail classes decide).
    pub mismatch_units_multi: BTreeMap<&'static str, BTreeSet<u32>>,
    /// Matching entries per (cohort, collation).
    pub files: BTreeSet<String>,
}

impl Evidence {
    pub fn merge(&mut self, o: &Evidence) {
        for (c, obs) in &o.matched {
            let mine = self.matched.entry(c).or_default();
            mine.keys += obs.keys;
            for (dst, src) in [
                (&mut mine.unit_ex, &obs.unit_ex),
                (&mut mine.unit_tail, &obs.unit_tail),
            ] {
                if dst.len() < src.len() {
                    dst.resize(src.len(), false);
                }
                for (i, b) in src.iter().enumerate() {
                    dst[i] |= *b;
                }
            }
            for p in ALL_PARAMS {
                for v in obs.values(p) {
                    mine.mark(p, v);
                }
            }
        }
        for (c, u) in &o.mismatch_units {
            self.mismatch_units.entry(c).or_default().extend(u);
        }
        for (c, u) in &o.mismatch_units_multi {
            self.mismatch_units_multi.entry(c).or_default().extend(u);
        }
        self.files.extend(o.files.iter().cloned());
    }
}

/// What a scan does besides the key compare under `all_proven`.
#[derive(Clone, Copy, Default)]
pub(super) struct Opts {
    /// Every Jet4/ACE file of the corpus, not only the save-eligible ones.
    pub all_files: bool,
    /// Key every column as the other collation (the discrimination check).
    pub flip: bool,
    /// Run the checker under `all_proven`.
    pub with_fsck: bool,
    /// Run the checker under the table in force outside the scan.
    pub with_prod: bool,
    /// Also encode every entry with the table in force outside the scan.
    pub prod_keys: bool,
}

fn class_of(coll: Collation, unit: u16) -> &'static str {
    if (0xD800..=0xDFFF).contains(&unit) {
        return "surrogate";
    }
    match collate::handler_for(coll, unit).map(|c| c.handler()) {
        Ok(collate::Handler::Simple) => "S",
        Ok(collate::Handler::Intl) => "I",
        Ok(collate::Handler::Unprint) => "U",
        Ok(collate::Handler::UnprintExt) => "P",
        Ok(collate::Handler::IntlExt) => "Z",
        Ok(collate::Handler::Ignored) => "X",
        Err(_) => "?",
    }
}

/// Run the encoder on `units` with a recording callback.
fn record(c: &mut Census, units: &[u16], coll: Collation, asc: bool) {
    let mut out = Vec::new();
    let mut classes: Vec<(&'static str, u16)> = Vec::new();
    let mut pcase3 = false;
    let mut pcases = Vec::new();
    let mut maxes = [0u32; 5];
    let mut sections = Vec::new();
    let mut report = |p: Param, v: u32| {
        match p {
            Param::Unit => classes.push((class_of(coll, v as u16), v as u16)),
            Param::IOffset => maxes[0] = maxes[0].max(v),
            Param::ExtraLen => maxes[1] = maxes[1].max(v),
            Param::UPos => maxes[2] = maxes[2].max(v),
            Param::UCount => maxes[3] = maxes[3].max(v),
            Param::ZRun => maxes[4] = maxes[4].max(v),
            Param::PCase => {
                pcases.push(v);
                pcase3 |= v == 3;
            }
            Param::Sections => sections.push(v),
            Param::EntryLen | Param::Composite | Param::Positions | Param::Truncated => {}
        }
        Ok(())
    };
    let _ = collate::encode_text(units, coll, asc, &mut report, &mut out);
    c.values += 1;
    for (class, u) in classes {
        c.units.entry(class).or_default().insert(u);
    }
    c.max_ioffset = c.max_ioffset.max(maxes[0]);
    c.max_extra = c.max_extra.max(maxes[1]);
    c.max_upos = c.max_upos.max(maxes[2]);
    c.max_ucount = c.max_ucount.max(maxes[3]);
    c.max_zrun = c.max_zrun.max(maxes[4]);
    c.max_entry = c.max_entry.max(out.len() + 1);
    c.sections.extend(sections);
    for v in pcases {
        *c.pcase.entry(v).or_default() += 1;
    }
    if pcase3 {
        c.pcase3_values += 1;
    }
}

/// The bytes of the row `ptr` names, a moved row read through its stub.
fn resolve(pc: &mut Pages, ptr: u32) -> Option<Vec<u8>> {
    let r = pc.row(ptr).ok()?;
    match r.slot.flags {
        0 => Some(r.bytes().to_vec()),
        FLAG_STUB => {
            let b = r.bytes().get(..4)?;
            let to = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
            let m = pc.row(to).ok()?;
            (m.slot.flags == FLAG_TARGET).then(|| m.bytes().to_vec())
        }
        _ => None,
    }
}

/// The key columns of `idx`, or the first reason there is none.
fn index_key_columns<'t>(
    t: &'t Tbl,
    idx: &super::super::tdef_raw::RawRealIdx,
) -> Result<(Vec<&'t crate::table::ColumnDef>, Vec<KeyColumn>), String> {
    let mut cols = Vec::new();
    let mut kcols = Vec::new();
    for &(n, order) in &idx.cols {
        let col = t
            .def
            .columns
            .iter()
            .find(|c| c.col_num == n)
            .ok_or_else(|| format!("column {n} is missing"))?;
        let k =
            raw_column(&t.raw, n).and_then(|r| key_column(col, r, t.def.text_encoding, order))?;
        cols.push(col);
        kcols.push(k);
    }
    Ok((cols, kcols))
}

fn units_text(raw: &[Raw], kcols: &[KeyColumn]) -> String {
    let mut parts = Vec::new();
    for (r, k) in raw.iter().zip(kcols) {
        if let (Raw::Bytes(b), KeyType::Text { enc, .. }) = (r, k.ty) {
            parts.push(match collate::units_from_raw(b, enc) {
                Ok(u) => u
                    .iter()
                    .map(|x| format!("{x:04X}"))
                    .collect::<Vec<_>>()
                    .join(" "),
                Err(e) => format!("({})", e.0),
            });
        }
    }
    format!("[{}]", parts.join(" | "))
}

/// The table the production checks of a scan use: the one in force outside
/// it, and the generated one when the scan itself runs inside `all_proven`.
fn prod_mode_for(outer: proven::Mode) -> proven::Mode {
    if outer == proven::Mode::AllProven {
        proven::Mode::Production
    } else {
        outer
    }
}

fn dir_text(kcols: &[KeyColumn]) -> String {
    let mut d: Vec<&str> = Vec::new();
    for k in kcols
        .iter()
        .filter(|k| matches!(k.ty, KeyType::Text { .. }))
    {
        let t = if k.ascending { "asc" } else { "desc" };
        if !d.contains(&t) {
            d.push(t);
        }
    }
    d.join("+")
}

/// The UTF-16 units of each Text column of a row, for the reports.
fn text_units(raw: &[Raw], kcols: &[KeyColumn]) -> Vec<Vec<u16>> {
    let mut out = Vec::new();
    for (r, k) in raw.iter().zip(kcols) {
        if let (Raw::Bytes(b), KeyType::Text { enc, .. }) = (r, k.ty) {
            out.push(collate::units_from_raw(b, enc).unwrap_or_default());
        }
    }
    out
}

/// The units of a key in order, each with whether an offset-dependent item
/// (an `IOffset` or `UPos` report) of a later unit follows it. `exercise` is
/// false for keys with several Text columns, where it is not told apart.
fn unit_occurrences(
    params: &[(Collation, Param, u32)],
    exercise: bool,
) -> Vec<(Collation, u32, bool)> {
    let mut occ: Vec<(Collation, u32, bool)> = Vec::new();
    for &(c, p, v) in params {
        match p {
            Param::Unit => occ.push((c, v, false)),
            Param::IOffset | Param::UPos if exercise && occ.len() > 1 => {
                let n = occ.len() - 1;
                for o in &mut occ[..n] {
                    o.2 = true;
                }
            }
            _ => {}
        }
    }
    occ
}

/// The fixed followers of a `t_pair` row (`sweep-rows.py --pairs`): an
/// international unit, then an unprintable one, after the unit under test, so
/// the unit's effect on the extra-code and unprintable offsets is compared.
pub(super) const PAIR_REF: [u32; 2] = [0x00E9, 0x0001];

/// The number of leading units of a pair row (1, or 2 for a surrogate pair),
/// or 0 when `occ` is not a pair row.
fn pair_lead(occ: &[(Collation, u32, bool)]) -> usize {
    let n = occ.len();
    if !(3..=4).contains(&n) || occ[n - 2].1 != PAIR_REF[0] || occ[n - 1].1 != PAIR_REF[1] {
        return 0;
    }
    if n == 4 && !(0xD800..=0xDBFF).contains(&occ[0].1) {
        return 0;
    }
    n - 2
}

type Walk<'a> = dyn Fn(&mut dyn FnMut(JetVersion, &Tbl)) + 'a;

#[allow(clippy::too_many_arguments)]
fn scan_table(
    version: JetVersion,
    t: &Tbl,
    pc: &mut Pages,
    report: Option<&FsckReport>,
    prod: Option<&FsckReport>,
    opts: Opts,
    prod_mode: proven::Mode,
    scan: &mut Scan,
) {
    let flip = opts.flip;
    let has_var = t.def.columns.iter().any(|c| !c.is_fixed);
    for (i, idx) in t.raw.real_idxs.iter().enumerate() {
        let Ok((cols, mut kcols)) = index_key_columns(t, idx) else {
            continue;
        };
        let colls: Vec<Collation> = kcols
            .iter()
            .filter_map(|k| match k.ty {
                KeyType::Text { coll, .. } => Some(coll),
                _ => None,
            })
            .collect();
        let Some(&first) = colls.first() else {
            continue;
        };
        if flip {
            for k in &mut kcols {
                if let KeyType::Text { coll, enc } = k.ty {
                    k.ty = KeyType::Text {
                        coll: other(coll),
                        enc,
                    };
                }
            }
        }
        let mut s = IdxScan {
            path: t.path.clone(),
            file: t.file.clone(),
            table: t.def.name.clone(),
            index: i,
            root: idx.root,
            cohort: format!("{version:?}"),
            coll: Some(first),
            mixed: colls.iter().any(|c| *c != first),
            dir: dir_text(&kcols),
            ..IdxScan::default()
        };
        if !matches!(pc.page_type(idx.root), Ok(3 | 4)) {
            scan.not_walkable += 1;
            continue;
        }
        let tree = btree::walk(pc, &mut BTreeSet::new(), idx.root);
        if !tree.defects.is_empty() {
            scan.not_walkable += 1;
            continue;
        }
        s.walkable = true;
        // Access's entries in tree order, and the entries with a PCase 3 key.
        let mut order: Vec<(Vec<u8>, u32)> = Vec::new();
        let mut pcase3: Vec<Pcase3Rec> = Vec::new();
        for &leaf in &tree.leaves {
            let Ok(page) = pc.get(leaf) else {
                s.unresolved += 1;
                continue;
            };
            let ip = btree::parse_page(&page.bytes);
            for e in &ip.entries {
                s.entries += 1;
                order.push((e.key.clone(), e.ptr()));
                let Some(row) = resolve(pc, e.ptr()) else {
                    s.unresolved += 1;
                    continue;
                };
                let Ok(raw) = rows::key_columns(&row, has_var, &cols) else {
                    s.unresolved += 1;
                    continue;
                };
                s.nonnull +=
                    u64::from(raw.iter().zip(&kcols).any(|(r, k)| {
                        matches!(k.ty, KeyType::Text { .. }) && !matches!(r, Raw::Null)
                    }));
                if !flip {
                    for (r, k) in raw.iter().zip(&kcols) {
                        if let (Raw::Bytes(b), KeyType::Text { coll, enc }) = (r, k.ty) {
                            if let Ok(units) = collate::units_from_raw(b, enc) {
                                let c = scan.census.entry(format!("{coll:?}")).or_default();
                                record(c, &units, coll, k.ascending);
                            }
                        }
                    }
                }
                let (res, rec) = proven::record(|| encode(&kcols, &raw));
                match res {
                    Ok(want) => {
                        s.compared += 1;
                        let matched = want == e.key;
                        if !flip {
                            let has_text = rec.params.iter().any(|(_, p, _)| *p == Param::Unit);
                            let one_text_col = kcols
                                .iter()
                                .filter(|k| matches!(k.ty, KeyType::Text { .. }))
                                .count()
                                == 1;
                            let occ = unit_occurrences(&rec.params, one_text_col);
                            if matched && has_text {
                                let mut seen_colls: Vec<&'static str> = Vec::new();
                                for &(c, p, v) in &rec.params {
                                    let name = coll_name(c);
                                    let o = scan.ev.matched.entry(name).or_default();
                                    if !seen_colls.contains(&name) {
                                        seen_colls.push(name);
                                        o.keys += 1;
                                    }
                                    o.mark(p, v);
                                }
                                for &(c, u, ex) in &occ {
                                    let o = scan.ev.matched.entry(coll_name(c)).or_default();
                                    let v = if ex { &mut o.unit_ex } else { &mut o.unit_tail };
                                    if v.len() <= u as usize {
                                        v.resize(0x1_0000, false);
                                    }
                                    v[u as usize] = true;
                                }
                            } else if has_text {
                                // A pair row (`t_pair`) differs because of its
                                // first unit (or surrogate pair): the followers
                                // are fixed, proven units.
                                let lead = if t.def.name == "t_pair" {
                                    pair_lead(&occ)
                                } else {
                                    0
                                };
                                let alone = occ.len() == 1 || lead > 0;
                                let occ = if lead > 0 { &occ[..lead] } else { &occ[..] };
                                for &(c, u, _) in occ {
                                    let m = if alone {
                                        &mut scan.ev.mismatch_units
                                    } else {
                                        &mut scan.ev.mismatch_units_multi
                                    };
                                    m.entry(coll_name(c)).or_default().insert(u);
                                }
                            }
                            if rec
                                .params
                                .iter()
                                .any(|&(_, p, v)| p == Param::PCase && v == 3)
                            {
                                pcase3.push(Pcase3Rec {
                                    ptr: e.ptr(),
                                    units: text_units(&raw, &kcols),
                                    ours: want.clone(),
                                    access: e.key.clone(),
                                    equal: matched,
                                    pos: order.len() - 1,
                                    prefix_of: Vec::new(),
                                    order: Vec::new(),
                                });
                            }
                        }
                        if !matched {
                            let at = want
                                .iter()
                                .zip(&e.key)
                                .position(|(a, b)| a != b)
                                .unwrap_or(want.len().min(e.key.len()));
                            s.mismatches.push(format!(
                                "{} {} index {i} (root {}): row {:#x} units {}, ours {}, \
                                 Access {}, first differing byte {at}",
                                t.file,
                                t.def.name,
                                idx.root,
                                e.ptr(),
                                units_text(&raw, &kcols),
                                hex(&want),
                                hex(&e.key),
                            ));
                            s.mismatch_recs.push(MismatchRec {
                                file: t.file.clone(),
                                table: t.def.name.clone(),
                                index: i,
                                ptr: e.ptr(),
                                dir: s.dir.clone(),
                                coll: first,
                                units: text_units(&raw, &kcols),
                                ours: want.clone(),
                                access: e.key.clone(),
                                at,
                            });
                        }
                        if !flip {
                            let c = scan.census.entry(format!("{first:?}")).or_default();
                            c.max_entry = c.max_entry.max(want.len());
                        }
                        if opts.prod_keys {
                            let (pres, prec) = proven::with_mode(prod_mode, || {
                                proven::record(|| encode(&kcols, &raw))
                            });
                            match pres {
                                Ok(k) => {
                                    s.prod_keyed += 1;
                                    assert_eq!(k, want, "{} {} index {i}", t.file, t.def.name);
                                }
                                Err(why) => s.prod_refused.push(Refusal {
                                    ptr: e.ptr(),
                                    units: text_units(&raw, &kcols),
                                    matched,
                                    param: prec.refused,
                                    why,
                                }),
                            }
                        }
                    }
                    Err(why) => {
                        let line = format!(
                            "{} {} index {i}: row {:#x} units {}: {why}; Access entry {} bytes",
                            t.file,
                            t.def.name,
                            e.ptr(),
                            units_text(&raw, &kcols),
                            e.key.len()
                        );
                        if why.contains("510") {
                            // Diagnostic only: the untruncated key of a
                            // single-column index against Access's entry.
                            let note = match (&kcols[..], &raw[..]) {
                                (&[k], &[Raw::Bytes(b)]) => {
                                    let KeyType::Text { coll, enc } = k.ty else {
                                        unreachable!()
                                    };
                                    let units = collate::units_from_raw(b, enc).unwrap_or_default();
                                    let mut full = vec![if k.ascending { 0x7F } else { 0x80 }];
                                    let r = collate::encode_text(
                                        &units,
                                        coll,
                                        k.ascending,
                                        &mut |_, _| Ok(()),
                                        &mut full,
                                    );
                                    format!(
                                        "; untruncated key {} bytes ({r:?}), equals Access's entry: {}, \
                                         common prefix {} bytes",
                                        full.len(),
                                        full == e.key,
                                        full.iter().zip(&e.key).take_while(|(a, b)| a == b).count()
                                    )
                                }
                                _ => String::new(),
                            };
                            s.over510.push(line + &note);
                            // X8/F21: the whole entry untruncated, against
                            // Access's entry, whole or cut as the Java cuts it.
                            let mut full = Vec::new();
                            let (built, rec) = proven::record(|| {
                                kcols
                                    .iter()
                                    .zip(&raw)
                                    .try_for_each(|(k, r)| encode_column(&mut full, *k, *r))
                            });
                            if built.is_ok() {
                                let cut = truncate_entry(&full);
                                // An entry Access stored cut, equal to ours cut:
                                // evidence for every parameter it reported,
                                // and for the cut itself.
                                if !flip && cut == e.key {
                                    let mut seen_colls: Vec<Collation> = Vec::new();
                                    for &(c, p, v) in &rec.params {
                                        let o = scan.ev.matched.entry(coll_name(c)).or_default();
                                        if !seen_colls.contains(&c) {
                                            seen_colls.push(c);
                                            o.keys += 1;
                                            o.mark(Param::Truncated, 1);
                                            o.mark(Param::EntryLen, cut.len() as u32);
                                            o.mark(Param::Composite, kcols.len() as u32);
                                        }
                                        o.mark(p, v);
                                    }
                                }
                                s.trunc.push(TruncRec {
                                    file: t.file.clone(),
                                    table: t.def.name.clone(),
                                    index: i,
                                    dir: s.dir.clone(),
                                    cohort: s.cohort.clone(),
                                    coll: first,
                                    units: text_units(&raw, &kcols),
                                    full_len: full.len(),
                                    access_len: e.key.len(),
                                    eq_full: full == e.key,
                                    eq_trunc: cut == e.key,
                                    common: full
                                        .iter()
                                        .zip(&e.key)
                                        .take_while(|(a, b)| a == b)
                                        .count(),
                                });
                            }
                        } else if ambiguous_bom(&raw, &kcols) {
                            s.bom.push(line);
                        } else {
                            s.unkeyed.push(line);
                        }
                        if opts.prod_keys {
                            s.prod_refused.push(Refusal {
                                ptr: e.ptr(),
                                units: text_units(&raw, &kcols),
                                matched: false,
                                param: None,
                                why,
                            });
                        }
                    }
                }
            }
        }
        // F6: where Access put each PCase 3 key relative to the entries whose
        // key is a proper prefix of it.
        if !pcase3.is_empty() {
            let mut by_key: HashMap<&[u8], Vec<usize>> = HashMap::new();
            for (n, (k, _)) in order.iter().enumerate() {
                by_key.entry(k.as_slice()).or_default().push(n);
            }
            for r in &mut pcase3 {
                for len in 1..r.access.len() {
                    if let Some(v) = by_key.get(&r.access[..len]) {
                        r.prefix_of.extend(v);
                    }
                }
                let lo = r.pos.saturating_sub(2);
                r.order = order[lo..(r.pos + 3).min(order.len())].to_vec();
            }
            s.pcase3 = pcase3;
        }
        if let Some(rep) = report {
            let here = |f: &&super::super::Finding| {
                f.object.as_deref() == Some(t.def.name.as_str()) && f.index == Some(i as u16)
            };
            s.fsck_mismatch = rep
                .findings
                .iter()
                .filter(here)
                .any(|f| f.kind == FindingKind::IndexKeyMismatch);
            s.fsck_unkeyed = rep.findings.iter().filter(here).any(|f| {
                f.kind == FindingKind::IndexKeyUnchecked
                    && (f.detail.contains("could not be keyed")
                        || f.detail.contains("keys are not checked"))
            });
        }
        if let Some(rep) = prod {
            s.prod_unkeyed = rep.findings.iter().any(|f| {
                f.object.as_deref() == Some(t.def.name.as_str())
                    && f.index == Some(i as u16)
                    && f.kind == FindingKind::IndexKeyUnchecked
                    && (f.detail.contains("could not be keyed")
                        || f.detail.contains("keys are not checked"))
            });
        }
        scan.idxs.push(s);
    }
}

/// Walk every table of the corpus accepted by `filter`, inside `all_proven`.
fn scan(filter: &dyn Fn(&Tbl) -> bool, flip: bool, with_fsck: bool, with_prod: bool) -> Scan {
    scan_files(false, filter, flip, with_fsck, with_prod)
}

/// `all_files`: every Jet4/ACE file of the corpus (the fsck baseline's set),
/// not only the save-eligible ones.
fn scan_files(
    all_files: bool,
    filter: &dyn Fn(&Tbl) -> bool,
    flip: bool,
    with_fsck: bool,
    with_prod: bool,
) -> Scan {
    scan_with(
        Opts {
            all_files,
            flip,
            with_fsck,
            with_prod,
            prod_keys: false,
        },
        filter,
    )
}

pub(super) fn scan_with(opts: Opts, filter: &dyn Fn(&Tbl) -> bool) -> Scan {
    scan_walk(opts, filter, &|each| {
        if opts.all_files {
            for_each_table_all(each);
        } else {
            for_each_table(|v, t| each(v, t));
        }
    })
}

/// Scan the tables `walk` yields, inside `all_proven`.
fn scan_walk(opts: Opts, filter: &dyn Fn(&Tbl) -> bool, walk: &Walk) -> Scan {
    let outer = proven::mode();
    let prod_mode = prod_mode_for(outer);
    proven::all_proven(|| {
        let mut out = Scan::default();
        let mut cur: Option<(PathBuf, PageReader, Option<FsckReport>, Option<FsckReport>)> = None;
        let mut each = |version: JetVersion, t: &Tbl| {
            if !filter(t) {
                return;
            }
            if cur.as_ref().map(|c| &c.0) != Some(&t.path) {
                let Ok(bytes) = std::fs::read(&t.path) else {
                    return;
                };
                let report = opts.with_fsck.then(|| run_all(&bytes));
                let prod = opts
                    .with_prod
                    .then(|| proven::with_mode(prod_mode, || run_all(&bytes)));
                let Ok(r) = PageReader::open_reader(Cursor::new(bytes)) else {
                    return;
                };
                cur = Some((t.path.clone(), r, report, prod));
            }
            let (_, r, rep, prod) = cur.as_mut().expect("current file");
            let mut pc = Pages::new(r);
            scan_table(
                version,
                t,
                &mut pc,
                rep.as_ref(),
                prod.as_ref(),
                opts,
                prod_mode,
                &mut out,
            );
        };
        walk(&mut each);
        out
    })
}

/// The P3b sweep fixtures that exist, with their names.
pub(super) fn p3b_fixture_paths() -> Vec<PathBuf> {
    ["p3b-jet4.mdb", "p3b-ace12.accdb", "p3b-ace14.accdb"]
        .iter()
        .map(|n| {
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/write-fixtures")
                .join(n)
        })
        .filter(|p| p.exists())
        .collect()
}

/// Scan the P3b fixtures.
pub(super) fn scan_fixtures(opts: Opts) -> Scan {
    let files = p3b_fixture_paths();
    scan_walk(opts, &|_| true, &|each| for_each_table_of(&files, each))
}

/// Every `.mdb` / `.accdb` file of `testdata/`.
pub(super) fn collect_corpus_files(out: &mut Vec<PathBuf>) {
    collect_files(
        &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata"),
        out,
    );
}

fn collect_files(dir: &std::path::Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = rd.flatten().map(|e| e.path()).collect();
    entries.sort();
    for p in entries {
        if p.is_dir() {
            collect_files(&p, out);
        } else if matches!(
            p.extension().and_then(|x| x.to_str()),
            Some("mdb" | "accdb")
        ) {
            out.push(p);
        }
    }
}

/// `for_each_table` over every Jet4/ACE file of the corpus that opens,
/// eligible or not.
fn for_each_table_all(f: &mut dyn FnMut(JetVersion, &Tbl)) {
    let mut files = Vec::new();
    collect_files(
        &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata"),
        &mut files,
    );
    for_each_table_of(&files, f);
}

/// The tables of each of `files` that opens (rows are not loaded).
pub(super) fn for_each_table_of(files: &[PathBuf], f: &mut dyn FnMut(JetVersion, &Tbl)) {
    use crate::format::ObjectType;
    use crate::table::read_table_def;
    for path in files {
        let Ok(mut reader) = PageReader::open(path) else {
            continue;
        };
        let version = reader.header().version;
        if version.is_jet3() {
            continue;
        }
        let mut tables = vec![("MSysObjects".to_string(), crate::format::CATALOG_PAGE)];
        if let Ok(cat) = crate::catalog::read_catalog(&mut reader) {
            for e in cat {
                if e.object_type == ObjectType::Table {
                    tables.push((e.name, e.table_page));
                }
            }
        }
        for (name, page) in tables {
            let Ok(def) = read_table_def(&mut reader, &name, page) else {
                continue;
            };
            let mut pc = Pages::new(&mut reader);
            let Ok(raw) = super::super::tdef_raw::parse(&mut pc, page) else {
                continue;
            };
            f(
                version,
                &Tbl {
                    path: path.clone(),
                    file: path
                        .file_name()
                        .map_or(String::new(), |n| n.to_string_lossy().into_owned()),
                    def,
                    raw,
                    rows: Vec::new(),
                },
            );
        }
    }
}

pub(super) fn main_scan() -> &'static Scan {
    static S: OnceLock<Scan> = OnceLock::new();
    S.get_or_init(|| scan(&|_| true, false, true, false))
}

/// The save-eligible corpus without the checker (evidence only).
pub(super) fn corpus_scan() -> &'static Scan {
    static S: OnceLock<Scan> = OnceLock::new();
    S.get_or_init(|| scan_with(Opts::default(), &|_| true))
}

/// Every Jet4/ACE file of the corpus, eligible or not (truncation evidence).
pub(super) fn all_files_scan() -> &'static Scan {
    static S: OnceLock<Scan> = OnceLock::new();
    S.get_or_init(|| {
        scan_with(
            Opts {
                all_files: true,
                ..Opts::default()
            },
            &|_| true,
        )
    })
}

/// The P3b fixtures, key-compared under `all_proven`.
pub(super) fn fixture_scan() -> &'static Scan {
    static S: OnceLock<Scan> = OnceLock::new();
    S.get_or_init(|| scan_fixtures(Opts::default()))
}

/// The P3b fixtures, or skip the test.
macro_rules! skip_if_missing {
    () => {{
        let files = p3b_fixture_paths();
        if files.len() < 3 {
            eprintln!(
                "SKIP: P3b fixtures not found ({} of 3 in crates/jetdb/tests/write-fixtures)",
                files.len()
            );
            return;
        }
        files
    }};
}
pub(super) use skip_if_missing;

// ---- Access's truncation of long keys (IndexData.java:1441-1472) ----

pub(super) use super::truncate_entry;
use super::{key_digest_table, KEPT_KEY_LENGTH, MAX_KEY_LENGTH};

#[test]
fn key_digest_port_follows_the_java_recurrence() {
    // Known answers from a transliteration of `createKeyDigestTable` and the
    // loop of `truncateEntryBytes` written independently of this port (the
    // Java comment's "byte-swapped CRC-16" is not what the recurrence
    // computes, so the port is pinned to the recurrence itself).
    let t = key_digest_table();
    assert_eq!(t[0], 0);
    assert_eq!(t[1], 0x0580);
    let mut entry = vec![0xAA; KEPT_KEY_LENGTH];
    entry.extend([7u8, 38, 0x55]);
    let cut = truncate_entry(&entry);
    assert_eq!(cut.len(), MAX_KEY_LENGTH);
    assert_eq!(cut[..KEPT_KEY_LENGTH], entry[..KEPT_KEY_LENGTH]);
    assert_eq!(u16::from_be_bytes([cut[508], cut[509]]), 0x11A6);
    // 510 bytes or fewer are not cut; the last byte does not feed the digest.
    let short = vec![1u8; 510];
    assert_eq!(truncate_entry(&short), short);
    let mut other = entry.clone();
    *other.last_mut().unwrap() = 0x99;
    assert_eq!(truncate_entry(&other)[508..], cut[508..]);
}

#[derive(Default)]
struct Bucket {
    indexes: u64,
    nonempty: u64,
    entries: u64,
    over510_entries: u64,
    over510_indexes: u64,
}

#[test]
fn text_keys_match_corpus() {
    let s = main_scan();
    let mut buckets: BTreeMap<(String, String), Bucket> = BTreeMap::new();
    let mut failures: Vec<String> = Vec::new();
    let mut mismatches: Vec<&String> = Vec::new();
    let mut over: Vec<&String> = Vec::new();
    let (mut unresolved, mut mixed) = (0, 0);
    for x in &s.idxs {
        unresolved += x.unresolved;
        mixed += u64::from(x.mixed);
        mismatches.extend(&x.mismatches);
        over.extend(&x.over510);
        failures.extend(x.unkeyed.iter().take(3).cloned());
        let b = buckets
            .entry((x.cohort.clone(), format!("{:?}", x.coll.expect("text"))))
            .or_default();
        if x.checked() {
            b.indexes += 1;
            b.nonempty += u64::from(x.compared > 0);
            b.entries += x.compared;
        }
        b.over510_entries += x.over510.len() as u64;
        b.over510_indexes += u64::from(!x.over510.is_empty());
        let direct = !x.over510.is_empty() || !x.unkeyed.is_empty();
        if x.fsck_mismatch {
            failures.push(format!(
                "fsck reports IndexKeyMismatch: {} {} index {}",
                x.file, x.table, x.index
            ));
        }
        if x.fsck_unkeyed != direct && x.unresolved == 0 {
            failures.push(format!(
                "fsck unkeyed={} but the direct walk unkeyed={direct}: {} {} index {}",
                x.fsck_unkeyed, x.file, x.table, x.index
            ));
        }
    }
    println!("text_keys_match_corpus per (cohort, collation):");
    for ((c, k), b) in &buckets {
        println!(
            "  {c} {k}: indexes checked {} ({} with entries), entries compared {}, \
             over-510 entries {} in {} indexes",
            b.indexes, b.nonempty, b.entries, b.over510_entries, b.over510_indexes
        );
    }
    println!(
        "  indexes scanned {}, not walkable {}, mixed-collation {mixed}, entries unresolved \
         {unresolved}",
        s.idxs.len(),
        s.not_walkable
    );
    println!(
        "over-510 entries (Access cuts them; ours are unkeyable): {}",
        over.len()
    );
    for l in over.iter().take(LISTED) {
        println!("  {l}");
    }
    println!("mismatches: {}", mismatches.len());
    for m in mismatches.iter().take(LISTED) {
        println!("  {m}");
    }
    assert!(mismatches.is_empty(), "{} mismatches", mismatches.len());
    assert!(failures.is_empty(), "{failures:#?}");
    let n = |c: &str, k: &str| {
        buckets
            .get(&(c.to_string(), k.to_string()))
            .map_or(0, |b| b.indexes)
    };
    let floors = [
        ("Jet4", "GenLegacy", 300),
        ("Ace12", "GenLegacy", 200),
        ("Ace14", "GenLegacy", 40),
        ("Ace14", "General", 170),
    ];
    for (c, k, f) in floors {
        assert!(
            n(c, k) >= f,
            "{c} {k}: {} indexes checked, floor {f}",
            n(c, k)
        );
    }
}

#[test]
fn text_keys_discriminate_collations() {
    let s = scan(&|_| true, true, false, false);
    let mut per: BTreeMap<(String, String), (u64, u64)> = BTreeMap::new();
    for x in &s.idxs {
        let e = per
            .entry((x.cohort.clone(), format!("{:?}", x.coll.expect("text"))))
            .or_default();
        e.0 += x.compared;
        e.1 += x.mismatches.len() as u64;
    }
    println!("text_keys_discriminate_collations (compared, mismatches with the other collation):");
    for ((c, k), (n, m)) in &per {
        println!("  {c} {k} columns keyed as the other collation: {n} entries, {m} mismatches");
    }
    for k in ["GenLegacy", "General"] {
        let m: u64 = per
            .iter()
            .filter(|((_, c), _)| c == k)
            .map(|(_, v)| v.1)
            .sum();
        assert!(
            m > 0,
            "{k} columns keyed as the other collation: no mismatch"
        );
    }
}

fn text_column(name: &str, ty: ColumnType) -> crate::table::ColumnDef {
    crate::table::ColumnDef {
        name: name.to_string(),
        col_type: ty,
        col_num: 1,
        var_col_num: 0,
        fixed_offset: 0,
        col_size: 100,
        flags: 0,
        is_fixed: false,
        scale: 0,
        precision: 0,
        is_calculated: false,
        display_index: 0,
        complex_id: None,
    }
}

#[test]
fn text_keys_of_unknown_sort_order_stay_unchecked() {
    use crate::format::ObjectType;
    let _ = ObjectType::Table;
    // (c) synthetic sort orders, on key_column itself.
    let col = text_column("t", ColumnType::Text);
    let uni = TextEncoding::Unicode;
    proven::all_proven(|| {
        for sort in [
            [0x09, 0x04, 1, 0],
            [0x09, 0x04, 0, 2],
            [0x11, 0x04, 0, 0],
            [0, 0, 0, 0],
        ] {
            let raw = RawColumn { col_num: 1, sort };
            let e = key_column(&col, &raw, uni, 1).expect_err("no collation");
            assert!(e.starts_with("Text column, sort order"), "{e}");
        }
        let raw = RawColumn {
            col_num: 1,
            sort: [0x09, 0x04, 1, 0],
        };
        assert_eq!(
            key_column(&col, &raw, uni, 1),
            Err("Text column, sort order 1033/1/v0".to_string())
        );
        let raw = RawColumn {
            col_num: 1,
            sort: [0x09, 0x04, 0, 1],
        };
        assert!(key_column(&col, &raw, uni, 1).is_ok());
        let memo = text_column("m", ColumnType::Memo);
        assert_eq!(key_column(&memo, &raw, uni, 1), Err("Memo column".into()));
        let mut calc = col.clone();
        calc.is_calculated = true;
        assert_eq!(
            key_column(&calc, &raw, uni, 1),
            Err("calculated column".into())
        );
        let binary = text_column("b", ColumnType::Binary);
        assert_eq!(
            key_column(&binary, &raw, uni, 1),
            Err("Binary column".into())
        );
        assert!(key_column(&col, &raw, TextEncoding::Jet3 { code_page: 1252 }, 1).is_err());
    });

    // (a) the 1041 indexes of vbaJapanese*, (b) a Memo index of the corpus:
    // fsck inside all_proven says Unchecked with the reason of key_column.
    let mut seen: BTreeMap<&str, u64> = BTreeMap::new();
    let mut reports: BTreeMap<PathBuf, FsckReport> = BTreeMap::new();
    let mut checks: Vec<(PathBuf, String, usize, u32, String, &'static str)> = Vec::new();
    for_each_table(|_, t| {
        for (i, idx) in t.raw.real_idxs.iter().enumerate() {
            let Err(why) = index_key_columns(t, idx) else {
                continue;
            };
            let kind = if why.contains("sort order 1041/0/v0") && t.file.starts_with("vbaJapanese")
            {
                "1041"
            } else if why == "Memo column" {
                "Memo"
            } else {
                continue;
            };
            checks.push((t.path.clone(), t.def.name.clone(), i, idx.root, why, kind));
        }
    });
    for (path, table, i, root, why, kind) in checks {
        let rep = reports.entry(path.clone()).or_insert_with(|| {
            proven::all_proven(|| run_all(&std::fs::read(&path).expect("read")))
        });
        let f = rep.findings.iter().find(|f| {
            f.kind == FindingKind::IndexKeyUnchecked
                && f.object.as_deref() == Some(table.as_str())
                && f.index == Some(i as u16)
                && f.page == Some(root)
        });
        let f = f.unwrap_or_else(|| {
            panic!("{} {table} index {i}: no Unchecked finding", path.display())
        });
        assert_eq!(f.severity, Severity::Unchecked);
        assert!(f.detail.contains(&why), "{}: {}", why, f.detail);
        *seen.entry(kind).or_default() += 1;
        assert!(
            !rep.findings
                .iter()
                .any(|f| f.kind == FindingKind::IndexKeyMismatch),
            "{}: a mismatch",
            path.display()
        );
    }
    println!("unknown sort orders left Unchecked: {seen:?}");
    assert!(
        seen.get("1041").copied().unwrap_or(0) > 0,
        "no 1041 index seen"
    );
    assert!(
        seen.get("Memo").copied().unwrap_or(0) > 0,
        "no Memo index seen"
    );
}

/// A Text value of `units` as UTF-16LE.
fn utf16(units: &[u16]) -> Vec<u8> {
    units.iter().flat_map(|u| u.to_le_bytes()).collect()
}

fn text_col(coll: Collation, asc: bool) -> KeyColumn {
    KeyColumn {
        ty: KeyType::Text {
            coll,
            enc: TextEncoding::Unicode,
        },
        ascending: asc,
    }
}

#[test]
fn long_keys_unkeyable_until_proven() {
    // 255 CJK units: two inline bytes each, so the entry passes 510 bytes.
    let units: Vec<u16> = (0..255).map(|i| 0x4E00 + i).collect();
    let bytes = utf16(&units);
    for coll in [Collation::GenLegacy, Collation::General] {
        for asc in [true, false] {
            let cols = [text_col(coll, asc)];
            let e =
                proven::all_proven(|| encode(&cols, &[Raw::Bytes(&bytes)])).expect_err("over 510");
            assert!(e.contains("longer than 510 bytes"), "{coll:?} {asc}: {e}");
            // Production cuts it where truncation is proven (T4c), else refuses.
            let cut = proven::production(|| proven::admit(coll, Param::Truncated, 1)).is_ok();
            match proven::production(|| encode(&cols, &[Raw::Bytes(&bytes)])) {
                Ok(k) => assert!(cut && k.len() == MAX_KEY_LENGTH, "{coll:?} {asc}"),
                Err(e) => assert!(!cut && e.contains("510"), "{coll:?} {asc}: {e}"),
            }
        }
    }
    // The longest prefix that still fits is keyed in all_proven; the same
    // value twice in one composite entry is over 510 bytes.
    let col = text_col(Collation::General, true);
    let fit = (1..=255)
        .rev()
        .find(|&n| {
            proven::all_proven(|| encode(&[col], &[Raw::Bytes(&utf16(&units[..n]))])).is_ok()
        })
        .expect("some prefix fits");
    let fits = utf16(&units[..fit]);
    let alone = proven::all_proven(|| encode(&[col], &[Raw::Bytes(&fits)])).expect("fits alone");
    assert!(alone.len() <= 510, "{}", alone.len());
    println!(
        "long_keys_unkeyable_until_proven: {fit} CJK units key to {} bytes",
        alone.len()
    );
    let e = proven::all_proven(|| encode(&[col, col], &[Raw::Bytes(&fits), Raw::Bytes(&fits)]))
        .expect_err("composite over 510");
    assert!(e.contains("longer than 510 bytes"), "{e}");
    // The corpus entries over 510 bytes are unkeyable, never a mismatch.
    let s = main_scan();
    let over: usize = s.idxs.iter().map(|x| x.over510.len()).sum();
    let mism: usize = s.idxs.iter().map(|x| x.mismatches.len()).sum();
    println!("long_keys_unkeyable_until_proven: corpus entries over 510 bytes: {over}");
    for x in s.idxs.iter().filter(|x| !x.over510.is_empty()) {
        for l in x.over510.iter().take(3) {
            println!("  {l}");
        }
        // fsck (production) keys them only where truncation is proven.
        let cut = x
            .coll
            .is_some_and(|c| proven::production(|| proven::admit(c, Param::Truncated, 1)).is_ok());
        assert!(
            x.fsck_unkeyed || cut,
            "{} {}: fsck did not report it",
            x.file,
            x.table
        );
    }
    assert_eq!(mism, 0);
}

#[test]
fn production_table_refuses_every_text_key() {
    // The test is about the empty proven set.
    proven::nothing_proven(|| {
        for coll in [Collation::GenLegacy, Collation::General] {
            for asc in [true, false] {
                let col = text_col(coll, asc);
                for v in [
                    &b"A\0"[..],
                    &b"a\0b\0"[..],
                    &b""[..],
                    &[0xFF, 0xFE, b'a'][..],
                ] {
                    let e = encode(&[col], &[Raw::Bytes(v)])
                        .expect_err(&format!("{coll:?} {asc} {v:?}"));
                    assert!(e.contains("not proven yet"), "{e}");
                }
                let null = encode(&[col], &[Raw::Null]).expect("null");
                assert_eq!(null, [if asc { 0x00 } else { 0xFF }]);
            }
        }
        // The switch is what changes it.
        let ok = proven::all_proven(|| {
            encode(
                &[text_col(Collation::GenLegacy, true)],
                &[Raw::Bytes(b"A\0")],
            )
        });
        assert!(ok.is_ok());
    });
}

#[test]
fn pk_real_index_unique_flag_census() {
    let mut per: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    let mut without: Vec<String> = Vec::new();
    for_each_table(|version, t| {
        for l in &t.raw.logical {
            if l.index_type != crate::format::index_type::PRIMARY {
                continue;
            }
            let Some(real) = t.raw.real_idxs.get(l.real as usize) else {
                continue;
            };
            let e = per.entry(format!("{version:?}")).or_default();
            if real.flags & 0x01 != 0 {
                e.0 += 1;
            } else {
                e.1 += 1;
                without.push(format!("{} {} real index {}", t.file, t.def.name, l.real));
            }
        }
    });
    println!("pk_real_index_unique_flag_census (with flag 0x01, without) per cohort: {per:?}");
    for w in without.iter().take(LISTED) {
        println!("  without 0x01: {w}");
    }
}

#[test]
fn text_key_coverage_census() {
    let s = main_scan();
    println!("text_key_coverage_census (corpus text values, per collation):");
    for (coll, c) in &s.census {
        println!("{coll}: values {}", c.values);
        for class in ["S", "I", "U", "P", "Z", "X", "surrogate"] {
            let set = c.units.get(class).cloned().unwrap_or_default();
            let list: Vec<String> = set.iter().map(|u| format!("{u:04X}")).collect();
            println!(
                "  class {class}: {} distinct units: {}",
                set.len(),
                list.join(" ")
            );
        }
        println!(
            "  max Z run {}, max U position {}, max U count {}, max extra length {}, \
             max I offset {}, max entry length {} bytes",
            c.max_zrun, c.max_upos, c.max_ucount, c.max_extra, c.max_ioffset, c.max_entry
        );
        println!("  sections seen {:?}", c.sections);
        println!(
            "  PCase counts {:?}; values reporting PCase 3: {} (expected 0)",
            c.pcase, c.pcase3_values
        );
    }
    assert!(s.census.contains_key("GenLegacy") && s.census.contains_key("General"));
}

// ---- fixed-length Text ----

#[test]
fn fixed_length_text_keys() {
    // (path, table, index, column, size, raw values of the column in the rows)
    type Fixed = (PathBuf, String, usize, String, u16, Vec<String>);
    let mut fixed: Vec<Fixed> = Vec::new();
    for_each_table(|_, t| {
        if !t.file.starts_with("fixedTextTest") {
            return;
        }
        let has_var = t.def.columns.iter().any(|c| !c.is_fixed);
        for c in &t.def.columns {
            if c.col_type != ColumnType::Text || !c.is_fixed {
                continue;
            }
            let values: Vec<String> = t
                .rows
                .iter()
                .filter_map(|r| rows::key_columns(r, has_var, &[c]).ok())
                .map(|v| match v[0] {
                    Raw::Bytes(b) => hex(b),
                    other => format!("{other:?}"),
                })
                .collect();
            for (i, idx) in t.raw.real_idxs.iter().enumerate() {
                if idx.cols.iter().any(|&(n, _)| n == c.col_num) {
                    fixed.push((
                        t.path.clone(),
                        t.def.name.clone(),
                        i,
                        c.name.clone(),
                        c.col_size,
                        values.clone(),
                    ));
                }
            }
        }
    });
    let s = scan(&|t| t.file.starts_with("fixedTextTest"), false, true, false);
    println!("fixed-length Text columns that are in an index, fixedTextTest*:");
    assert!(!fixed.is_empty(), "no fixed-length Text column is indexed");
    for (path, table, i, col, size, values) in &fixed {
        let x = s
            .idxs
            .iter()
            .find(|x| &x.path == path && &x.table == table && x.index == *i);
        println!(
            "  {} {table} index {i} column {col} (size {size}): raw values {values:?}; scan {}",
            path.file_name().and_then(|n| n.to_str()).unwrap_or("?"),
            x.map_or("none (not keyable)".to_string(), |x| format!(
                "entries {}, compared {}, mismatches {}, unkeyed {}, fsck mismatch {}, fsck unkeyed {}",
                x.entries,
                x.compared,
                x.mismatches.len(),
                x.unkeyed.len(),
                x.fsck_mismatch,
                x.fsck_unkeyed
            ))
        );
        let x = x.expect("a keyable index");
        for m in x.mismatches.iter().chain(&x.unkeyed).take(5) {
            println!("    {m}");
        }
        assert!(x.checked() && x.compared > 0 && !x.fsck_mismatch && !x.fsck_unkeyed);
    }
}

// ---- values the key path cannot decode ----

struct Target {
    path: PathBuf,
    table: String,
    index: usize,
    root: u32,
    /// Offset of the text value in the file, and its length.
    at: usize,
    len: usize,
}

/// First keyed row of an index that is clean in the corpus, per predicate on
/// the stored length of the first Text value.
fn find_targets(preds: &[&dyn Fn(usize) -> bool]) -> Vec<Option<Target>> {
    let clean: BTreeSet<(PathBuf, String, usize)> = main_scan()
        .idxs
        .iter()
        .filter(|x| {
            x.checked()
                && x.over510.is_empty()
                && x.entries > 0
                && x.entries == x.compared
                && !x.fsck_unkeyed
                && !x.fsck_mismatch
        })
        .map(|x| (x.path.clone(), x.table.clone(), x.index))
        .collect();
    let mut found: Vec<Option<Target>> = preds.iter().map(|_| None).collect();
    let mut cur: Option<(PathBuf, PageReader)> = None;
    for_each_table(|_, t| {
        if found.iter().all(Option::is_some) {
            return;
        }
        for (i, idx) in t.raw.real_idxs.iter().enumerate() {
            if !clean.contains(&(t.path.clone(), t.def.name.clone(), i)) {
                continue;
            }
            let Ok((cols, kcols)) = index_key_columns(t, idx) else {
                continue;
            };
            let Some(pos) = kcols
                .iter()
                .position(|k| matches!(k.ty, KeyType::Text { .. }))
            else {
                continue;
            };
            if cur.as_ref().map(|c| &c.0) != Some(&t.path) {
                let r = PageReader::open(&t.path).expect("open");
                cur = Some((t.path.clone(), r));
            }
            let (_, r) = cur.as_mut().expect("reader");
            let mut pc = Pages::new(r);
            let tree = btree::walk(&mut pc, &mut BTreeSet::new(), idx.root);
            let has_var = t.def.columns.iter().any(|c| !c.is_fixed);
            for &leaf in &tree.leaves {
                let ip = btree::parse_page(&pc.get(leaf).expect("leaf").bytes);
                for e in &ip.entries {
                    let Ok(r) = pc.row(e.ptr()) else { continue };
                    if r.slot.flags != 0 {
                        continue;
                    }
                    let Ok(raw) = rows::key_columns(r.bytes(), has_var, &cols) else {
                        continue;
                    };
                    let Raw::Bytes(b) = raw[pos] else { continue };
                    let off = b.as_ptr() as usize - r.bytes().as_ptr() as usize;
                    let at = (e.ptr() >> 8) as usize * PAGE_SIZE + r.slot.start + off;
                    for (k, p) in preds.iter().enumerate() {
                        if found[k].is_none() && p(b.len()) {
                            found[k] = Some(Target {
                                path: t.path.clone(),
                                table: t.def.name.clone(),
                                index: i,
                                root: idx.root,
                                at,
                                len: b.len(),
                            });
                        }
                    }
                }
            }
        }
    });
    found
}

fn errors_of(rep: &FsckReport) -> BTreeSet<String> {
    rep.findings
        .iter()
        .filter(|f| f.severity == Severity::Error)
        .map(|f| format!("{:?} {:?} {:?} {:?}", f.kind, f.object, f.page, f.index))
        .collect()
}

#[test]
fn unkeyable_value_is_unchecked_not_error() {
    let odd = |l: usize| !l.is_multiple_of(2) && l >= 3;
    let even4 = |l: usize| l.is_multiple_of(2) && l >= 4;
    let any4 = |l: usize| l >= 4;
    let targets = find_targets(&[&odd, &even4, &any4]);
    let cases: [(&str, &str); 3] = [
        ("odd-length value", "odd-length UTF-16 text"),
        ("unpaired surrogate", "unpaired surrogate"),
        (
            "compressed value with a dangling byte",
            "odd-length uncompressed segment",
        ),
    ];
    for (k, (name, reason)) in cases.iter().enumerate() {
        let t = targets[k]
            .as_ref()
            .unwrap_or_else(|| panic!("no corpus row for the case: {name}"));
        let mut bytes = std::fs::read(&t.path).expect("read");
        let before = proven::all_proven(|| run_all(&bytes));
        let new: Vec<u8> = match k {
            0 => vec![b'A'; t.len],
            1 => {
                let mut v = vec![0x00, 0xD8];
                v.extend((0..(t.len - 2) / 2).flat_map(|_| [b'A', 0]));
                v
            }
            _ => {
                let mut v = vec![0xFF, 0xFE];
                v.extend(std::iter::repeat_n(b'A', t.len - 4));
                v.extend([0x00, b'A']);
                v
            }
        };
        assert_eq!(new.len(), t.len);
        bytes[t.at..t.at + t.len].copy_from_slice(&new);
        let after = proven::all_proven(|| run_all(&bytes));
        let f = after.findings.iter().find(|f| {
            f.kind == FindingKind::IndexKeyUnchecked
                && f.object.as_deref() == Some(t.table.as_str())
                && f.index == Some(t.index as u16)
                && f.page == Some(t.root)
                && f.detail.contains("could not be keyed")
        });
        let f =
            f.unwrap_or_else(|| panic!("{name}: {} {}: no Unchecked", t.path.display(), t.table));
        assert_eq!(f.severity, Severity::Unchecked);
        assert!(f.detail.contains(reason), "{name}: {}", f.detail);
        // No new Error about an index. The read path may still reject the
        // value itself (a RowDecode of the damaged row): that is not a key
        // finding, and is printed.
        let (eb, ea) = (errors_of(&before), errors_of(&after));
        let new_errors: Vec<&String> = ea.difference(&eb).collect();
        assert!(
            new_errors.iter().all(|e| !e.starts_with("Index")),
            "{name}: new index errors {new_errors:?}"
        );
        println!("  {name}: new non-index Errors from the read path: {new_errors:?}");
        assert!(
            !before
                .findings
                .iter()
                .any(|f| f.kind == FindingKind::IndexKeyUnchecked
                    && f.object.as_deref() == Some(t.table.as_str())
                    && f.index == Some(t.index as u16)
                    && f.detail.contains("could not be keyed")),
            "{name}: the unmodified row was already unkeyed"
        );
        println!(
            "unkeyable_value_is_unchecked_not_error: {name}: {} {} index {} -> {}",
            t.path.display(),
            t.table,
            t.index,
            f.detail
        );
    }
}

/// The baseline rule: with the production table, a Text index keeps its
/// `IndexKeyUnchecked` line exactly when some entry has a non-null Text value;
/// an index with only null (or no) entries loses it.
#[test]
fn production_keeps_unchecked_exactly_for_text_indexes_with_values() {
    // The test is about the empty proven set.
    proven::nothing_proven(|| {
        let s = scan_files(true, &|_| true, false, false, true);
        let (mut kept, mut lost) = (0, 0);
        for x in &s.idxs {
            if x.nonnull > 0 {
                kept += 1;
                assert!(
                    x.prod_unkeyed,
                    "{} {} index {} (root {}): {} non-null values but no Unchecked line",
                    x.file, x.table, x.index, x.root, x.nonnull
                );
            } else {
                lost += 1;
                assert!(
                    !x.prod_unkeyed,
                    "{} {} index {}: only null entries but still unchecked",
                    x.file, x.table, x.index
                );
            }
        }
        let empty = s
            .idxs
            .iter()
            .filter(|x| x.nonnull == 0 && x.entries == 0)
            .count();
        println!(
        "text indexes keeping the line: {kept}, losing it: {lost} ({empty} hold no entry, {} hold \
         only null keys)",
        lost - empty
    );
    });
}

// ---- the sweep fixtures ----

/// `seq` and family of every row of a rows file `sweep-rows.py` wrote, by the
/// UTF-16 units of the value (the first row with those units wins). Empty
/// when `target/p3b-rows/` is absent.
fn rows_file(coll: Collation) -> &'static HashMap<Vec<u16>, (u32, String)> {
    static GENLEG: OnceLock<HashMap<Vec<u16>, (u32, String)>> = OnceLock::new();
    static GEN: OnceLock<HashMap<Vec<u16>, (u32, String)>> = OnceLock::new();
    let (cell, stem) = match coll {
        Collation::GenLegacy => (&GENLEG, "genleg"),
        Collation::General => (&GEN, "gen"),
    };
    cell.get_or_init(|| {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/p3b-rows");
        let text = ["rows", "pairs"]
            .map(|ext| {
                std::fs::read_to_string(dir.join(format!("{stem}.{ext}"))).unwrap_or_default()
            })
            .concat();
        let mut map = HashMap::new();
        for line in text.lines() {
            let mut f = line.split('\t');
            let (Some(seq), Some(fam), Some(hex)) = (f.next(), f.next(), f.next()) else {
                continue;
            };
            let units: Vec<u16> = (0..hex.len() / 4)
                .filter_map(|i| u16::from_str_radix(&hex[i * 4..i * 4 + 4], 16).ok())
                .collect();
            if let Ok(seq) = seq.parse() {
                map.entry(units).or_insert((seq, fam.to_string()));
            }
        }
        map
    })
}

/// `seq N family F` of the sweep row with these units, or `?`.
fn row_name(coll: Collation, units: &[Vec<u16>]) -> String {
    // The sweep value is the last Text column of the index.
    match units.last().and_then(|u| rows_file(coll).get(u)) {
        Some((seq, fam)) => format!("seq {seq} family {fam}"),
        None => "seq ? family ? (rows file absent or not a sweep row)".to_string(),
    }
}

fn units_hex(units: &[Vec<u16>]) -> String {
    units
        .iter()
        .map(|u| {
            u.iter()
                .take(24)
                .map(|x| format!("{x:04X}"))
                .collect::<Vec<_>>()
                .join(" ")
                + if u.len() > 24 { " …" } else { "" }
        })
        .collect::<Vec<_>>()
        .join(" | ")
}

/// Which part of the key differs: the census-A row it belongs to.
fn region(m: &MismatchRec) -> &'static str {
    let end = if m.dir.starts_with("desc") {
        0xFE
    } else {
        0x01
    };
    let first_end = m
        .ours
        .iter()
        .position(|&b| b == end)
        .unwrap_or(m.ours.len());
    let (short, long) = (
        m.ours.len().min(m.access.len()),
        m.ours.len().max(m.access.len()),
    );
    if m.at == 0 {
        "flag byte (null / direction)"
    } else if m.at < first_end {
        "inline codes (A1, A2, A10)"
    } else if m.at >= short && short < long {
        "length (one key ends inside the other: A6/A8/A9)"
    } else {
        "after the first END: extra / crazy / unprintable sections (A3-A6)"
    }
}

/// Mismatches grouped by (collation, direction, family, region), one example
/// per group.
fn group_mismatches(recs: &[&MismatchRec]) -> String {
    let mut groups: BTreeMap<(String, String, String, &'static str), (u64, &MismatchRec)> =
        BTreeMap::new();
    for m in recs {
        let name = row_name(m.coll, &m.units);
        let fam = name
            .split("family ")
            .nth(1)
            .unwrap_or("?")
            .split(' ')
            .next()
            .unwrap_or("?");
        let fam = fam
            .trim_end_matches(|c: char| c.is_ascii_digit())
            .trim_end_matches(':');
        let e = groups
            .entry((
                coll_name(m.coll).to_string(),
                m.dir.clone(),
                fam.to_string(),
                region(m),
            ))
            .or_insert((0, m));
        e.0 += 1;
    }
    let mut out = String::new();
    for ((coll, dir, fam, region), (n, m)) in &groups {
        out += &format!(
            "  {n} x [{coll} {dir} family {fam}, {region}]: e.g. {} {} index {}, {}, units {}, \
             ours {}, Access {}, first differing byte {}\n",
            m.file,
            m.table,
            m.index,
            row_name(m.coll, &m.units),
            units_hex(&m.units),
            hex(&m.ours),
            hex(&m.access),
            m.at
        );
    }
    out
}

fn scan_summary(label: &str, s: &Scan) {
    println!(
        "{label}: per (file, collation, index): entries compared, mismatches, over-510 entries"
    );
    for x in &s.idxs {
        println!(
            "  {} {} index {} [{} {}]: entries {}, compared {}, mismatches {}, over-510 {}, \
             unkeyed {}, unresolved {}",
            x.file,
            x.table,
            x.index,
            coll_name(x.coll.expect("text")),
            x.dir,
            x.entries,
            x.compared,
            x.mismatches.len(),
            x.trunc.len(),
            x.unkeyed.len(),
            x.unresolved
        );
    }
}

#[test]
fn text_keys_match_sweep() {
    skip_if_missing!();
    let s = fixture_scan();
    scan_summary("text_keys_match_sweep", s);
    let mut tables: BTreeSet<(String, String)> = BTreeSet::new();
    let mut recs: Vec<&MismatchRec> = Vec::new();
    for x in &s.idxs {
        tables.insert((x.file.clone(), x.table.clone()));
        recs.extend(&x.mismatch_recs);
    }
    println!("mismatches: {}", recs.len());
    if !recs.is_empty() {
        let report = group_mismatches(&recs);
        println!("{report}");
        // Every mismatch, for the triage (scratch, not committed).
        let mut tsv = String::new();
        for m in &recs {
            tsv += &format!(
                "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
                m.file,
                m.table,
                m.index,
                m.dir,
                row_name(m.coll, &m.units),
                m.units
                    .iter()
                    .map(|u| u.iter().map(|x| format!("{x:04X}")).collect::<String>())
                    .collect::<Vec<_>>()
                    .join("|"),
                hex(&m.ours),
                hex(&m.access),
                m.at
            );
        }
        let _ = std::fs::write(scratch_dir().join("sweep-mismatches.tsv"), tsv);
    }
    // A finding, not an expectation: the sweep holds rows whose Java key
    // differs from Access's (repeat marks, units that advance Access's char
    // offset by more than one). The guard is X1: none of those keys can be
    // produced by the production table.
    let mut keyable = Vec::new();
    for m in &recs {
        let one = m.units.len() == 1 && m.dir != "asc+desc";
        assert!(one, "a composite mismatch: {} {}", m.file, m.table);
        let bytes = utf16(&m.units[0]);
        let col = text_col(m.coll, m.dir == "asc");
        if proven::production(|| encode(&[col], &[Raw::Bytes(&bytes)])).is_ok() {
            keyable.push(format!(
                "{} {} {}: {}",
                m.file,
                m.table,
                row_name(m.coll, &m.units),
                units_hex(&m.units)
            ));
        }
    }
    println!(
        "text_keys_match_sweep: {} differing keys, {} of them keyable with the production table",
        recs.len(),
        keyable.len()
    );
    assert!(
        keyable.is_empty(),
        "{} differing keys are keyed by the production table: {:#?}",
        keyable.len(),
        &keyable[..keyable.len().min(5)]
    );
    let mut failures = Vec::new();
    for x in &s.idxs {
        if !x.walkable || x.unresolved > 0 || !x.unkeyed.is_empty() {
            failures.push(format!(
                "{} {} index {}: walkable {}, unresolved {}, unkeyed {:?}",
                x.file,
                x.table,
                x.index,
                x.walkable,
                x.unresolved,
                x.unkeyed.iter().take(2).collect::<Vec<_>>()
            ));
        }
        // Every entry is compared, over 510 bytes, or an ambiguous U+FEFF value.
        if x.entries != x.compared + x.trunc.len() as u64 + x.bom.len() as u64 {
            failures.push(format!(
                "{} {} index {}: {} entries, {} compared, {} over 510",
                x.file,
                x.table,
                x.index,
                x.entries,
                x.compared,
                x.trunc.len()
            ));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
    // Only t_pair's U+FEFF row (`FEFF 00E9 0001`) is ambiguous, once per index.
    for x in s.idxs.iter().filter(|x| !x.bom.is_empty()) {
        println!(
            "text_keys_match_sweep: ambiguous U+FEFF value: {}",
            x.bom[0]
        );
        assert!(x.table == "t_pair" && x.bom.len() == 1, "{:#?}", x.bom);
    }
    // The fixture shape: t_text everywhere, both sweeps in jet4 and ace14.
    for (file, sweep) in [
        ("p3b-jet4.mdb", true),
        ("p3b-ace12.accdb", false),
        ("p3b-ace14.accdb", true),
    ] {
        assert!(
            tables.contains(&(file.to_string(), "t_text".to_string())),
            "{file}"
        );
        for t in ["t_sweep", "t_sweep2"] {
            assert_eq!(
                tables.contains(&(file.to_string(), t.to_string())),
                sweep,
                "{file} {t}"
            );
        }
    }
    for x in s.idxs.iter().filter(|x| x.table == "t_sweep") {
        assert!(
            x.compared > 70_000,
            "{} index {}: {}",
            x.file,
            x.index,
            x.compared
        );
    }
    let dirs: BTreeSet<(&str, &str)> = s
        .idxs
        .iter()
        .filter(|x| x.table == "t_sweep")
        .map(|x| (x.file.as_str(), x.dir.as_str()))
        .collect();
    for f in ["p3b-jet4.mdb", "p3b-ace14.accdb"] {
        assert!(
            dirs.contains(&(f, "asc")) && dirs.contains(&(f, "desc")),
            "{f}: {dirs:?}"
        );
    }
}

/// The grouping of mismatches, on keys that must differ: the fixtures read as
/// the other collation. Skipped without fixtures.
#[test]
fn sweep_mismatches_are_grouped_by_census_row() {
    skip_if_missing!();
    let s = scan_fixtures_where(
        Opts {
            flip: true,
            ..Opts::default()
        },
        &|t| t.def.name == "t_sweep2" || t.def.name == "t_text",
    );
    let recs: Vec<&MismatchRec> = s.idxs.iter().flat_map(|x| &x.mismatch_recs).collect();
    assert!(!recs.is_empty());
    let report = group_mismatches(&recs);
    println!("sweep_mismatches_are_grouped_by_census_row:\n{report}");
    assert!(report.contains("first differing byte"));
    // Families are named only when `sweep-rows.py`'s output is in target/.
    if !rows_file(Collation::General).is_empty() {
        assert!(report.contains("family long:"), "{report}");
    }
    assert!(report.contains(" x ["), "{report}");
}

fn scan_fixtures_where(opts: Opts, filter: &dyn Fn(&Tbl) -> bool) -> Scan {
    let files = p3b_fixture_paths();
    scan_walk(opts, filter, &|each| for_each_table_of(&files, each))
}

// ---- F6 evidence ----

#[test]
fn pcase3_rows_against_access() {
    let mut all: Vec<&IdxScan> = main_scan().idxs.iter().collect();
    if p3b_fixture_paths().len() == 3 {
        all.extend(&fixture_scan().idxs);
    }
    let (mut n, mut equal, mut with_prefix, mut before, mut after) = (0, 0, 0, 0, 0);
    let mut listed = 0;
    for x in all.iter().filter(|x| !x.pcase3.is_empty()) {
        for r in &x.pcase3 {
            n += 1;
            equal += usize::from(r.equal);
            with_prefix += usize::from(!r.prefix_of.is_empty());
            before += r.prefix_of.iter().filter(|&&p| p < r.pos).count();
            after += r.prefix_of.iter().filter(|&&p| p > r.pos).count();
            if listed < LISTED {
                listed += 1;
                println!(
                    "pcase3_rows_against_access: {} {} index {} [{} {}] {}: units {}, ours {}, \
                     Access {}, equal {}, tree position {}, proper-prefix entries at {:?}",
                    x.file,
                    x.table,
                    x.index,
                    coll_name(x.coll.expect("text")),
                    x.dir,
                    row_name(x.coll.expect("text"), &r.units),
                    units_hex(&r.units),
                    hex(&r.ours),
                    hex(&r.access),
                    r.equal,
                    r.pos,
                    r.prefix_of
                );
                for (k, p) in &r.order {
                    println!("    neighbour {}: {}", p, hex(k));
                }
            }
        }
    }
    println!(
        "pcase3_rows_against_access: {n} entries report PCase 3; Access's key equals ours for \
         {equal}; {with_prefix} have an entry whose key is a proper prefix of theirs \
         ({before} such entries sort before, {after} after)"
    );
}

// ---- the production table ----

#[derive(Default)]
struct ProdBucket {
    indexes: u64,
    keyed: u64,
    refused: BTreeMap<String, u64>,
}

fn prod_report(label: &str, s: &Scan, log: &mut String) -> BTreeMap<(String, String), ProdBucket> {
    let mut buckets: BTreeMap<(String, String), ProdBucket> = BTreeMap::new();
    let mut lost = Vec::new();
    let mut inconsistent = Vec::new();
    for x in &s.idxs {
        let b = buckets
            .entry((x.cohort.clone(), format!("{:?}", x.coll.expect("text"))))
            .or_default();
        b.keyed += x.prod_keyed;
        for r in &x.prod_refused {
            let why = match r.param {
                Some((_, p, v)) => format!("{p:?} {v}"),
                None => "not keyable at all (over 510 bytes, undecodable)".to_string(),
            };
            *b.refused.entry(why.clone()).or_default() += 1;
            if r.matched {
                lost.push(format!(
                    "{} {} index {} [{}]: {}, units {}: refused, {why}",
                    x.file,
                    x.table,
                    x.index,
                    x.dir,
                    row_name(x.coll.expect("text"), &r.units),
                    units_hex(&r.units)
                ));
            }
        }
        if x.walkable
            && x.mismatches.is_empty()
            && x.unkeyed.is_empty()
            && x.prod_refused.is_empty()
        {
            b.indexes += 1;
        }
        if x.walkable && x.prod_unkeyed != !x.prod_refused.is_empty() {
            inconsistent.push(format!(
                "{} {} index {}: fsck unkeyed {}, direct refusals {}",
                x.file,
                x.table,
                x.index,
                x.prod_unkeyed,
                x.prod_refused.len()
            ));
        }
    }
    println!("{label} per (cohort, collation), production table:");
    for ((c, k), b) in &buckets {
        println!(
            "  {c} {k}: indexes checked {}, entries keyed {}, entries refused {:?}",
            b.indexes, b.keyed, b.refused
        );
    }
    println!(
        "{label}: keys that matched Access under all_proven but are refused in production: {}",
        lost.len()
    );
    for l in lost.iter().take(LISTED) {
        println!("  {l}");
    }
    for l in &lost {
        log.push_str(&format!("{label}: {l}\n"));
    }
    assert!(
        inconsistent.is_empty(),
        "fsck and the direct production keying disagree: {inconsistent:#?}"
    );
    buckets
}

/// Where scratch logs of this bead go (`target/p3b-t4/`, not committed).
pub(super) fn scratch_dir() -> PathBuf {
    let d = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/p3b-t4");
    let _ = std::fs::create_dir_all(&d);
    d
}

#[test]
fn text_keys_checked_in_production() {
    assert_eq!(proven::mode(), proven::Mode::Production);
    let opts = Opts {
        with_prod: true,
        prod_keys: true,
        ..Opts::default()
    };
    let mut log = String::new();
    let corpus = scan_with(opts, &|_| true);
    let buckets = prod_report("corpus", &corpus, &mut log);
    let floors = [
        ("Jet4", "GenLegacy", 300),
        ("Ace12", "GenLegacy", 200),
        ("Ace14", "GenLegacy", 40),
        ("Ace14", "General", 170),
    ];
    for (c, k, f) in floors {
        let n = buckets
            .get(&(c.to_string(), k.to_string()))
            .map_or(0, |b| b.indexes);
        assert!(
            n >= f,
            "{c} {k}: {n} indexes checked in production, floor {f}"
        );
    }
    if p3b_fixture_paths().len() == 3 {
        let fx = scan_fixtures(opts);
        prod_report("fixtures", &fx, &mut log);
    }
    let _ = std::fs::write(scratch_dir().join("production-refused.log"), log);
}
