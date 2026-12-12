//! Text keys against every Access-written text index of the corpus (P3b T3):
//! the oracle for the ported encoder. The tests run inside
//! `proven::all_proven`, which admits every parameter except an entry over
//! 510 bytes; the production table (empty until T4) is the default everywhere
//! else.

use std::collections::{BTreeMap, BTreeSet};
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
struct IdxScan {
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
    mismatches: Vec<String>,
    root: u32,
    /// Entries with a non-null Text value.
    nonnull: u64,
    fsck_mismatch: bool,
    fsck_unkeyed: bool,
    /// Whether the production table's fsck reports the index unkeyed.
    prod_unkeyed: bool,
}

impl IdxScan {
    fn checked(&self) -> bool {
        self.walkable && self.mismatches.is_empty() && self.unkeyed.is_empty()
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
struct Scan {
    idxs: Vec<IdxScan>,
    census: BTreeMap<String, Census>,
    not_walkable: u64,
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
            Param::EntryLen | Param::Composite => {}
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

fn scan_table(
    version: JetVersion,
    t: &Tbl,
    pc: &mut Pages,
    report: Option<&FsckReport>,
    prod: Option<&FsckReport>,
    flip: bool,
    scan: &mut Scan,
) {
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
        for &leaf in &tree.leaves {
            let Ok(page) = pc.get(leaf) else {
                s.unresolved += 1;
                continue;
            };
            let ip = btree::parse_page(&page.bytes);
            for e in &ip.entries {
                s.entries += 1;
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
                match encode(&kcols, &raw) {
                    Ok(want) => {
                        s.compared += 1;
                        if want != e.key {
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
                        }
                        if !flip {
                            let c = scan.census.entry(format!("{first:?}")).or_default();
                            c.max_entry = c.max_entry.max(want.len());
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
                        } else {
                            s.unkeyed.push(line);
                        }
                    }
                }
            }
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
                let report = with_fsck.then(|| run_all(&bytes));
                let prod = with_prod.then(|| proven::production(|| run_all(&bytes)));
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
                flip,
                &mut out,
            );
        };
        if all_files {
            for_each_table_all(&mut each);
        } else {
            for_each_table(&mut each);
        }
        out
    })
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

/// `for_each_table` over every Jet4/ACE file that opens, eligible or not.
fn for_each_table_all(f: &mut dyn FnMut(JetVersion, &Tbl)) {
    use crate::format::ObjectType;
    use crate::table::read_table_def;
    let mut files = Vec::new();
    collect_files(
        &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata"),
        &mut files,
    );
    for path in files {
        let Ok(mut reader) = PageReader::open(&path) else {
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

fn main_scan() -> &'static Scan {
    static S: OnceLock<Scan> = OnceLock::new();
    S.get_or_init(|| scan(&|_| true, false, true, false))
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
            let e = encode(&cols, &[Raw::Bytes(&bytes)]).expect_err("production");
            assert!(!e.is_empty());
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
        assert!(
            x.fsck_unkeyed,
            "{} {}: fsck did not report it",
            x.file, x.table
        );
    }
    assert_eq!(mism, 0);
}

#[test]
fn production_table_refuses_every_text_key() {
    for coll in [Collation::GenLegacy, Collation::General] {
        for asc in [true, false] {
            let col = text_col(coll, asc);
            for v in [
                &b"A\0"[..],
                &b"a\0b\0"[..],
                &b""[..],
                &[0xFF, 0xFE, b'a'][..],
            ] {
                let e =
                    encode(&[col], &[Raw::Bytes(v)]).expect_err(&format!("{coll:?} {asc} {v:?}"));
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

/// The baseline rule of T3: with the production table, a Text index keeps its
/// `IndexKeyUnchecked` line exactly when some entry has a non-null Text value;
/// an index with only null (or no) entries loses it.
#[test]
fn production_keeps_unchecked_exactly_for_text_indexes_with_values() {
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
}
