//! Teeth for `create_index` (docs/write-plan-p4.md, D5) and for the map
//! start of a table created at page 512 or above (G7). A child of the
//! `create_table` tests, so it uses their helpers.

use std::collections::BTreeSet;

use super::*;
use crate::write::btree;
use crate::write::fsck::gate;
use crate::write::tdef_raw::RawTdef;
use crate::write::Finding;

const P3: [&str; 3] = ["p3-jet4.mdb", "p3-ace12.accdb", "p3-ace14.accdb"];

fn reader_of(bytes: &[u8]) -> PageReader {
    PageReader::open_reader(Cursor::new(bytes.to_vec())).unwrap()
}

/// The tdef page, raw and read definition of a table of `r`.
fn table_of(r: &mut PageReader, name: &str) -> (u32, RawTdef, TableDef) {
    let page = find_table(&read_catalog(r).unwrap(), name)
        .unwrap_or_else(|e| panic!("{name}: {e}"))
        .table_page;
    let raw = tdef_raw::parse(&mut Pages::new(r), page).unwrap();
    let def = read_table_def(r, name, page).unwrap();
    (page, raw, def)
}

/// `(key, row pointer)` of every leaf entry of the tree under `root`, in
/// order; the tree must have no defect.
fn leaf_entries(r: &mut PageReader, root: u32) -> Vec<(Vec<u8>, u32)> {
    let tree = btree::walk(&mut Pages::new(r), &mut BTreeSet::new(), root);
    assert!(
        tree.defects.is_empty(),
        "tree {root}: {:?}",
        tree.defects.first().map(|d| &d.detail)
    );
    let mut out = Vec::new();
    for leaf in tree.leaves {
        let page = r.read_page_copy(leaf).unwrap();
        out.extend(
            btree::parse_page(&page)
                .entries
                .into_iter()
                .map(|e| (e.key.clone(), e.ptr())),
        );
    }
    out
}

/// The bytes of the usage-map row `pg_row`.
fn map_bytes(r: &mut PageReader, pg_row: u32) -> Vec<u8> {
    Pages::new(r).row(pg_row).unwrap().bytes().to_vec()
}

/// The pages a usage map marks.
fn map_pages(r: &mut PageReader, pg_row: u32) -> BTreeSet<u32> {
    umap::decode(&mut Pages::new(r), pg_row).unwrap().pages
}

fn start_of(row: &[u8]) -> u32 {
    u32::from_le_bytes(row[1..5].try_into().unwrap())
}

fn ix(name: &str, cols: &[(&str, Order)]) -> IndexSpec {
    index(name, cols)
}

fn ux(name: &str, cols: &[(&str, Order)]) -> IndexSpec {
    unique(name, cols)
}

use Order::{Asc, Desc};

/// Run `f` over the three P3 fixtures that are present.
fn each_p3(mut f: impl FnMut(&str, WriteSession)) {
    for file in P3 {
        if let Some(s) = fixture(file) {
            f(file, s);
        }
    }
}

/// The scope of every real index of `table` in `bytes` is checked.
fn assert_checked(bytes: &[u8], table: &str, n: usize) {
    let report = report_of(bytes);
    for i in 0..n as u16 {
        let scope = report
            .index_scopes
            .get(&(table.to_string(), i))
            .unwrap_or_else(|| panic!("{table}: no scope for index {i}"));
        assert!(scope.checked, "{table} index {i} is not checked");
        assert!(scope.digest.is_some(), "{table} index {i}: no digest");
    }
}

// ---------------------------------------------------------------------------
// G7: create_table_on_big_file
// ---------------------------------------------------------------------------

#[test]
fn create_table_on_big_file() {
    let mut ran = 0;
    for (label, session) in [
        ("p3b-jet4.mdb", fixture("p3b-jet4.mdb")),
        ("p3b-ace14.accdb", fixture("p3b-ace14.accdb")),
        (
            "Sports.accdb",
            corpus("saveastext/SportsAdmin/Sports.accdb"),
        ),
    ] {
        let Some(mut s) = session else { continue };
        let source_findings = s.source_report.findings.clone();
        let t = s.reader.page_count();
        assert!(t >= 512, "{label}: {t} pages is not a big file");
        let spec = rows_spec("n_big");
        s.create_table(&spec)
            .unwrap_or_else(|e| panic!("{label}: {e}"));

        // Right after the create: each index map starts at its root's group
        // of 8, every other map is empty and starts at 0.
        let host = t + 1;
        let check_maps = |r: &mut PageReader, when: &str| {
            for i in 0..3u32 {
                let root = t + 2 + i;
                let row = map_bytes(r, (host << 8) | (2 + i));
                assert_eq!(row.len(), 69, "{label} {when}: index {i}");
                assert_eq!(row[0], 0, "{label} {when}: index {i} is not inline");
                assert_eq!(
                    start_of(&row),
                    root & !7,
                    "{label} {when}: index {i} (root {root})"
                );
                let pages = map_pages(r, (host << 8) | (2 + i));
                assert!(pages.contains(&root), "{label} {when}: root {root}");
            }
        };
        check_maps(&mut s.reader, "after create");
        for row in [0u32, 1, 5, 6] {
            let bytes = map_bytes(&mut s.reader, (host << 8) | row);
            assert_eq!((bytes[0], start_of(&bytes)), (0, 0), "{label}: row {row}");
            assert!(
                map_pages(&mut s.reader, (host << 8) | row).is_empty(),
                "{label}"
            );
        }

        for i in 0..20 {
            s.insert(
                "n_big",
                &[
                    ("code", text(&format!("code{i:03}"))),
                    ("n", Value::Long(i * 3)),
                    ("note", text(&format!("note {i}"))),
                ],
            )
            .unwrap_or_else(|e| panic!("{label}: row {i}: {e}"));
        }
        let want = values(s.rows("n_big").unwrap());
        assert_eq!(want.len(), 20);
        let bytes = output(&mut s);
        assert_eq!(report_of(&bytes).findings, source_findings, "{label}");
        assert_checked(&bytes, "n_big", 3);

        let mut r = reader_of(&bytes);
        check_maps(&mut r, "after save");
        let mut again = WriteSession::from_bytes(bytes).unwrap();
        assert_eq!(values(again.rows("n_big").unwrap()), want, "{label}");
        println!("{label}: T {t}, index maps start at root & !7, 20 rows read back");
        ran += 1;
    }
    println!("{ran} big files");
}

// ---------------------------------------------------------------------------
// create_index_matches_access (probe files)
// ---------------------------------------------------------------------------

const PROBES: [(&str, &str); 5] = [
    ("jet4", "mdb"),
    ("jet4x", "mdb"),
    ("ace12", "accdb"),
    ("ace14", "accdb"),
    ("ace14leg", "accdb"),
];

/// The indexes `scripts/vm/probe-p4.ps1` step (b) adds, per table, in order:
/// `(name, columns, unique)`.
type B1Index = (&'static str, &'static [(&'static str, Order)], bool);
const B1: [(&str, &[B1Index]); 3] = [
    (
        "tb_plain",
        &[
            ("ix_new", &[("c", Asc)], false),
            ("ux", &[("c2", Asc), ("c3", Desc)], true),
        ],
    ),
    (
        "tb_memo",
        &[
            ("ix_new2", &[("n", Asc)], false),
            ("ux2", &[("d", Desc), ("n", Asc)], true),
        ],
    ),
    ("tb_child", &[("ix_rel", &[("v", Asc)], false)]),
];

fn probe(base: &str, step: &str, ext: &str) -> Option<Vec<u8>> {
    std::fs::read(fixture_path(&format!("p4-probe/{base}-{step}.{ext}"))).ok()
}

/// The bytes of Access's tdef that are junk or that we place differently:
/// header 28..39, the +21..22 word of a variable column, the unused-slot
/// order byte and +42..45 of every real section, and the root (+38..41) of
/// a section beyond the first `n_old` (we append pages, Access may reuse
/// free ones).
fn access_mask(b1_page: &[u8], n_old: usize) -> BTreeSet<usize> {
    let seg = Segments::split(b1_page).unwrap();
    let mut m: BTreeSet<usize> = (28..40).collect();
    let mut at = COUNT_BLOCKS + 12 * seg.count_blocks.len();
    for c in &seg.columns {
        if c[15] & 1 == 0 {
            m.extend([at + 21, at + 22]);
        }
        at += 25;
    }
    at += seg.col_names.iter().map(Vec::len).sum::<usize>();
    for (k, sec) in seg.real.iter().enumerate() {
        let used = (0..IDX_SLOTS)
            .take_while(|&s| u16::from_le_bytes([sec[4 + 3 * s], sec[5 + 3 * s]]) != 0xFFFF)
            .count();
        for slot in used..IDX_SLOTS {
            m.insert(at + 4 + 3 * slot + 2);
        }
        m.extend(at + 42..at + 46);
        if k >= n_old {
            m.extend(at + 38..at + 42);
        }
        at += 52;
    }
    m
}

#[test]
fn create_index_matches_access() {
    let mut compared = 0;
    for (base, ext) in PROBES {
        let (Some(b0), Some(b1)) = (probe(base, "b0", ext), probe(base, "b1", ext)) else {
            continue;
        };
        let mut s = WriteSession::from_bytes(b0.clone()).unwrap();
        for (table, news) in B1 {
            for (name, cols, uniq) in news.iter() {
                let mut spec = ix(name, cols);
                spec.unique = *uniq;
                s.create_index(table, &spec)
                    .unwrap_or_else(|e| panic!("{base} {table} {name}: {e}"));
            }
        }
        let out = output(&mut s);
        let (mut ours, mut theirs) = (reader_of(&out), reader_of(&b1));
        let mut before = reader_of(&b0);
        for (table, news) in B1 {
            let (t, raw1, _) = table_of(&mut theirs, table);
            let (t_ours, raw_ours, _) = table_of(&mut ours, table);
            let (_, raw0, _) = table_of(&mut before, table);
            assert_eq!(t, t_ours, "{base} {table}");
            let n_old = raw0.real_idxs.len();
            assert_eq!(raw_ours.real_idxs.len(), n_old + news.len());
            // The tdef, outside the junk mask: everything else is Access's.
            let (page_ours, page_theirs) = (
                ours.read_page_copy(t).unwrap(),
                theirs.read_page_copy(t).unwrap(),
            );
            let mask = access_mask(&page_theirs, n_old);
            let outside: Vec<String> = (0..PAGE_SIZE)
                .filter(|i| page_ours[*i] != page_theirs[*i] && !mask.contains(i))
                .map(|i| {
                    format!(
                        "{i}: ours {:#04x}, Access {:#04x}",
                        page_ours[i], page_theirs[i]
                    )
                })
                .collect();
            assert!(
                outside.is_empty(),
                "{base} {table}: the tdef differs from Access outside the junk mask: {outside:?}"
            );
            for j in 0..news.len() {
                let (a, b) = (&raw_ours.real_idxs[n_old + j], &raw1.real_idxs[n_old + j]);
                // The map row: the same row of the same page; 69 bytes, the
                // same start, a page set of the same size, root first.
                assert_eq!(a.usage_map, b.usage_map, "{base} {table} {j}: map row");
                let (ra, rb) = (
                    map_bytes(&mut ours, a.usage_map),
                    map_bytes(&mut theirs, b.usage_map),
                );
                assert_eq!((ra.len(), rb.len()), (69, 69), "{base} {table} {j}");
                assert_eq!(start_of(&ra), start_of(&rb), "{base} {table} {j}: start");
                let (pa, pb) = (
                    map_pages(&mut ours, a.usage_map),
                    map_pages(&mut theirs, b.usage_map),
                );
                assert_eq!(pa.len(), pb.len(), "{base} {table} {j}: pages of the tree");
                assert_eq!(
                    pa.iter().next(),
                    Some(&a.root),
                    "{base} {table} {j}: root first"
                );
                assert_eq!(
                    pa.iter().copied().collect::<Vec<_>>(),
                    (a.root..a.root + pa.len() as u32).collect::<Vec<_>>(),
                    "{base} {table} {j}: appended pages"
                );
                // The leaf entries: the same keys and rows in the same order.
                let (ea, eb) = (
                    leaf_entries(&mut ours, a.root),
                    leaf_entries(&mut theirs, b.root),
                );
                assert!(!ea.is_empty());
                assert_eq!(ea, eb, "{base} {table} {j}: leaf entries");
            }
            println!(
                "{base} {table}: tdef equal outside the junk mask, {} map row(s) and trees equal",
                news.len()
            );
            compared += 1;
        }
    }
    println!("{compared} tables compared");
}

// ---------------------------------------------------------------------------
// Helpers over a session
// ---------------------------------------------------------------------------

/// A table with no index.
fn bare(name: &str, columns: Vec<ColumnSpec>) -> TableSpec {
    TableSpec {
        name: name.to_string(),
        columns,
        indexes: vec![],
        created: 46012.5,
    }
}

/// The message of a refused `create_index`, after checking that the call
/// left the overlay and the DDL state as they were.
fn index_refusal(s: &mut WriteSession, table: &str, spec: &IndexSpec) -> String {
    let before = snapshot(s);
    let ddl: Vec<String> = s.ddl.keys().cloned().collect();
    let m = match s.create_index(table, spec) {
        Err(WriteError::Unsupported(m)) => m,
        Err(e) => panic!("{table} {}: expected Unsupported, got {e:?}", spec.name),
        Ok(()) => panic!("{table} {}: the call was accepted", spec.name),
    };
    assert!(
        snapshot(s) == before,
        "{table} {}: the overlay changed",
        spec.name
    );
    assert_eq!(s.ddl.keys().cloned().collect::<Vec<_>>(), ddl);
    m
}

/// The message of a `create_index` refused for the rows, as `KeyViolation`.
fn violation(s: &mut WriteSession, table: &str, spec: &IndexSpec) -> String {
    let before = snapshot(s);
    let m = match s.create_index(table, spec) {
        Err(WriteError::KeyViolation(m)) => m,
        other => panic!(
            "{table} {}: expected KeyViolation, got {other:?}",
            spec.name
        ),
    };
    assert!(
        snapshot(s) == before,
        "{table} {}: the overlay changed",
        spec.name
    );
    assert!(!s.ddl.contains_key(table) || s.ddl[table].added.is_empty());
    m
}

fn has(m: &str, needle: &str) {
    assert!(m.contains(needle), "{needle:?} not in {m:?}");
}

/// Real index count of `table` in the session's overlay.
fn real_count(s: &mut WriteSession, table: &str) -> usize {
    Table::load(s, table).unwrap().raw.real_idxs.len()
}

// ---------------------------------------------------------------------------
// Data rules: duplicates and NULLs over the live rows (Semantics 4.2)
// ---------------------------------------------------------------------------

#[test]
fn create_unique_index_refuses_existing_duplicates() {
    each_p3(|file, mut s| {
        // An existing table (Source base): a column with duplicates among its
        // rows.
        let rows = values(s.rows("k_auto").unwrap());
        let def = s.table_def("k_auto").unwrap();
        let dup_col = ["n", "bt", "si", "f", "b"]
            .into_iter()
            .find(|c| {
                let at = def.columns.iter().position(|d| d.name == *c).unwrap();
                let vals: Vec<&Value> = rows
                    .iter()
                    .map(|r| &r[at])
                    .filter(|v| **v != Value::Null)
                    .collect();
                (0..vals.len()).any(|i| vals[..i].contains(&vals[i]))
            })
            .unwrap_or_else(|| panic!("{file}: k_auto has no column with duplicates"));
        let n_real = real_count(&mut s, "k_auto");
        let m = violation(&mut s, "k_auto", &ux("ux_dup", &[(dup_col, Desc)]));
        has(&m, "ux_dup");
        has(&m, "k_auto");
        // The composite key of a primary key is no duplicate, and passes.
        s.create_index("k_auto", &ux("ux_ok", &[("id", Desc)]))
            .unwrap();
        assert_eq!(real_count(&mut s, "k_auto"), n_real + 1);
        // Without `unique` the same column is fine, unless an index of the
        // table has exactly that column already (G5, not the data).
        let plain = s.create_index("k_auto", &ix("ix_dup", &[(dup_col, Desc)]));
        if let Err(e) = plain {
            has(&e.to_string(), "equal those of the index");
        }

        // Text twins under the collation (X7), on a table made here.
        let mut s2 = fixture(file).unwrap();
        s2.create_table(&bare(
            "tw",
            vec![col("id", NewType::Long), col("t", NewType::Text(20))],
        ))
        .unwrap();
        for (id, t) in [(1, "Abc"), (2, "aBC"), (3, "abd")] {
            s2.insert("tw", &[("id", Value::Long(id)), ("t", text(t))])
                .unwrap();
        }
        let m = violation(&mut s2, "tw", &ux("ux_t", &[("t", Asc)]));
        has(&m, "ux_t");
        has(&m, "(aBC)");
        // Distinct under the collation: accepted.
        s2.create_table(&bare("tw2", vec![col("t", NewType::Text(20))]))
            .unwrap();
        for t in ["Abc", "Abd"] {
            s2.insert("tw2", &[("t", text(t))]).unwrap();
        }
        s2.create_index("tw2", &ux("ux_t", &[("t", Asc)])).unwrap();
        // A numeric duplicate, in a composite key.
        s2.create_table(&bare(
            "nm",
            vec![col("a", NewType::Long), col("b", NewType::Int)],
        ))
        .unwrap();
        for (a, b) in [(1, 1), (1, 2), (2, 1), (1, 2)] {
            s2.insert("nm", &[("a", Value::Long(a)), ("b", Value::Int(b))])
                .unwrap();
        }
        let m = violation(&mut s2, "nm", &ux("ux_ab", &[("a", Asc), ("b", Desc)]));
        has(&m, "ux_ab");
        violation(&mut s2, "nm", &ux("ux_ba", &[("b", Asc), ("a", Asc)]));
        s2.create_index("nm", &ux("ux_a", &[("a", Asc), ("b", Asc), ("a", Asc)]))
            .unwrap_err();
        // NULLs never collide in a unique key (P3a B1): two rows with a NULL
        // in the key column are fine.
        s2.create_table(&bare(
            "nu",
            vec![col("id", NewType::Long), col("v", NewType::Long)],
        ))
        .unwrap();
        for id in 0..3 {
            s2.insert("nu", &[("id", Value::Long(id))]).unwrap();
        }
        s2.create_index("nu", &ux("ux_v", &[("v", Asc)])).unwrap();
        let bytes = output(&mut s2);
        assert_checked(&bytes, "nu", 1);
        println!("{file}: duplicates refused on {dup_col}, Text twins, numeric, NULLs pass");
    });
}

#[test]
fn create_required_index_refuses_existing_nulls() {
    each_p3(|file, mut s| {
        s.create_table(&bare(
            "nl",
            vec![col("id", NewType::Long), col("v", NewType::Long)],
        ))
        .unwrap();
        s.insert("nl", &[("id", Value::Long(1))]).unwrap();
        s.insert("nl", &[("id", Value::Long(2)), ("v", Value::Long(5))])
            .unwrap();

        let mut req = ix("ix_req", &[("v", Asc)]);
        req.required = true;
        let m = violation(&mut s, "nl", &req);
        has(&m, "ix_req");
        has(&m, "NULL");
        let m = violation(&mut s, "nl", &primary("pk_v", "v"));
        has(&m, "pk_v");
        has(&m, "NULL");
        // A composite one: a NULL in any column refuses.
        let mut req2 = ix("ix_req2", &[("id", Asc), ("v", Asc)]);
        req2.required = true;
        violation(&mut s, "nl", &req2);
        // The same column is accepted where no row has NULL, and a unique key
        // with a NULL is accepted.
        s.create_index("nl", &primary("pk_id", "id")).unwrap();
        s.create_index("nl", &ux("ux_v", &[("v", Asc)])).unwrap();
        // An existing table: k_auto has rows with NULL in `d`?
        let rows = values(s.rows("nl").unwrap());
        assert_eq!(rows.len(), 2);
        let bytes = output(&mut s);
        assert_checked(&bytes, "nl", 2);
        println!("{file}: required and primary refuse NULLs, unique accepts");
    });
}

// ---------------------------------------------------------------------------
// G9: create_index_refuses_when_host_full
// ---------------------------------------------------------------------------

/// Fill the data page `host` with rows until exactly `leave` bytes are free.
fn fill_host(s: &mut WriteSession, host: u32, leave: usize) {
    let mut page = s.reader.read_page_copy(host).unwrap();
    loop {
        let free = usize::from(u16::from_le_bytes([page[2], page[3]]));
        let d = free - leave;
        if d == 0 {
            break;
        }
        let len = if d >= 74 { 69 } else { d - 2 };
        assert!(d >= 3, "cannot land on {leave} free bytes from {free}");
        add_row(&mut page, &vec![0u8; len], 0).unwrap();
    }
    write_page(s, host, page);
}

#[test]
fn create_index_refuses_when_host_full() {
    each_p3(|file, mut s| {
        let t = Table::load(&mut s, "k_auto").unwrap();
        let host = t.raw.owned_map >> 8;
        // 70 bytes free: one byte short of a 69-byte row and its slot.
        fill_host(&mut s, host, 70);
        let m = index_refusal(&mut s, "k_auto", &ix("ix_full", &[("n", Desc)]));
        has(&m, "no room for one more map row");
        has(&m, "a new page is never allocated");
        // 71 bytes free: exactly one more row fits, and it is row `rows`.
        let mut s = fixture(file).unwrap();
        fill_host(&mut s, host, 71);
        let rows = crate::write::pages::parse_data_page(&s.reader.read_page_copy(host).unwrap())
            .slots
            .len() as u32;
        s.create_index("k_auto", &ix("ix_fit", &[("n", Desc)]))
            .unwrap();
        let t = Table::load(&mut s, "k_auto").unwrap();
        let last = t.raw.real_idxs.last().unwrap();
        assert_eq!(
            last.usage_map,
            (host << 8) | rows,
            "{file}: the row after the existing ones"
        );
        let page = s.reader.read_page_copy(host).unwrap();
        assert_eq!(
            u16::from_le_bytes([page[2], page[3]]),
            0,
            "{file}: the page is full now"
        );
        println!("{file}: host page {host}: 70 free refuses, 71 free takes row {rows}");
    });
}

// ---------------------------------------------------------------------------
// C1: create_index_on_untouched_table_is_rebuilt
// ---------------------------------------------------------------------------

#[test]
fn create_index_on_untouched_table_is_rebuilt() {
    each_p3(|file, mut s| {
        let source_findings = s.source_report.findings.clone();
        assert!(s.reader.dirty_pages().is_empty());
        let n = real_count(&mut s, "k_auto");
        s.create_index("k_auto", &ix("ix_new", &[("n", Desc)]))
            .unwrap();
        // No row of k_auto changed: none of its data pages is dirty.
        let owned = {
            let t = Table::load(&mut s, "k_auto").unwrap();
            umap::decode(&mut Pages::new(&mut s.reader), t.raw.owned_map)
                .unwrap()
                .pages
        };
        assert!(s.reader.dirty_pages().is_disjoint(&owned), "{file}");
        let want: BTreeSet<_> = (0..=n as u16).map(|i| ("k_auto".to_string(), i)).collect();
        let got: BTreeSet<_> = rebuilt_in_scope(&mut s)
            .into_iter()
            .filter(|(t, _)| t == "k_auto")
            .collect();
        assert_eq!(got, want, "{file}: every index of k_auto is rebuilt");
        let bytes = output(&mut s);
        assert_eq!(report_of(&bytes).findings, source_findings, "{file}");
        assert_checked(&bytes, "k_auto", n + 1);
        println!(
            "{file}: {} indexes of an untouched table rebuilt and checked",
            n + 1
        );
    });
}

// ---------------------------------------------------------------------------
// ddl_sequences_save
// ---------------------------------------------------------------------------

/// Save and check what every sequence must hold: the findings of the source
/// and nothing else, every index of `table` checked.
fn save_clean(s: &mut WriteSession, source: &[Finding], table: &str, n: usize) -> Vec<u8> {
    let bytes = output(s);
    assert_eq!(report_of(&bytes).findings, source, "{table}: fsck findings");
    assert_checked(&bytes, table, n);
    // The post-check is green on the very bytes (the save ran it already).
    verify_output(&bytes, &s.ddl).unwrap();
    bytes
}

#[test]
fn ddl_sequences_save() {
    each_p3(|file, mut s| {
        let source = s.source_report.findings.clone();

        // 1. create_table, rows, then create_index on it.
        s.create_table(&rows_spec("n_seq")).unwrap();
        for i in 0..30 {
            s.insert(
                "n_seq",
                &[
                    ("code", text(&format!("c{i:02}"))),
                    ("n", Value::Long(i % 7)),
                    ("note", text("x")),
                ],
            )
            .unwrap();
        }
        s.create_index("n_seq", &ux("ux_code_n", &[("code", Desc), ("n", Asc)]))
            .unwrap();
        s.create_table(&k_empty("n_empty2")).unwrap();
        s.create_index("n_empty2", &ix("ix_v", &[("v", Desc)]))
            .unwrap();
        assert_eq!(s.ddl["n_seq"].added.len(), 1);
        assert!(matches!(s.ddl["n_seq"].base, DdlBase::Spec(_)));
        let want = values(s.rows("n_seq").unwrap());
        let bytes = save_clean(&mut s, &source, "n_seq", 4);
        assert_checked(&bytes, "n_empty2", 2);
        let mut again = WriteSession::from_bytes(bytes).unwrap();
        assert_eq!(values(again.rows("n_seq").unwrap()), want);

        // 2. Two create_index calls on one existing table with no index.
        let mut s = fixture(file).unwrap();
        s.create_index("k_auto_noidx", &ux("ux_id", &[("id", Asc)]))
            .unwrap();
        s.create_index("k_auto_noidx", &ix("ix_t", &[("t", Asc)]))
            .unwrap();
        assert!(matches!(s.ddl["k_auto_noidx"].base, DdlBase::Source(_)));
        assert_eq!(s.ddl["k_auto_noidx"].added.len(), 2);
        assert_eq!(s.ddl["k_auto_noidx"].index_count(), 2);
        save_clean(&mut s, &source, "k_auto_noidx", 2);

        // 3. create_index, then insert + delete + key update on the table.
        let mut s = fixture(file).unwrap();
        s.create_index("k_auto", &ux("ux_id_n", &[("id", Asc), ("n", Asc)]))
            .unwrap();
        s.create_index("k_auto", &ix("ix_f", &[("f", Desc)]))
            .unwrap();
        let ids: Vec<_> = s
            .rows("k_auto")
            .unwrap()
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        let new = s
            .insert(
                "k_auto",
                &[
                    ("n", Value::Long(9001)),
                    ("si", Value::Int(3)),
                    ("f", Value::Double(2.5)),
                ],
            )
            .unwrap();
        assert_eq!(s.delete("k_auto", &[ids[1], ids[2]]).unwrap(), 2);
        s.update("k_auto", &[ids[3]], &[("f", Value::Double(-1.5))])
            .unwrap();
        s.update("k_auto", &[new], &[("n", Value::Long(9002))])
            .unwrap();
        let want = values(s.rows("k_auto").unwrap());
        assert_eq!(want.len(), ids.len() - 1);
        let n = real_count(&mut s, "k_auto");
        let bytes = save_clean(&mut s, &source, "k_auto", n);
        let mut again = WriteSession::from_bytes(bytes).unwrap();
        assert_eq!(values(again.rows("k_auto").unwrap()), want);

        // 4. Negative: a byte of an old column descriptor flipped after the
        // create_index: the post-check refuses.
        let mut s = fixture(file).unwrap();
        s.create_index("k_auto", &ix("ix_f", &[("f", Desc)]))
            .unwrap();
        let t = Table::load(&mut s, "k_auto").unwrap();
        let mut page = s.reader.read_page_copy(t.page).unwrap();
        let desc0 = COUNT_BLOCKS + 12 * t.raw.real_idxs.len();
        page[desc0 + 17] ^= 0x55;
        write_page(&mut s, t.page, page);
        let m = save_refusal(&mut s);
        has(&m, "DDL post-check: ");
        has(&m, "k_auto");
        println!("{file}: four sequences saved, the tampered descriptor refused: {m}");

        // 5. Negative: the length field, the free space and an old count
        // block of the definition after the create_index: the post-check
        // refuses each (the first two are masked in the header compare, the
        // third is not the index's own block).
        for what in ["length", "free space", "count block of an old index"] {
            let mut s = fixture(file).unwrap();
            s.create_index("k_auto", &ix("ix_f", &[("f", Desc)]))
                .unwrap();
            let t = Table::load(&mut s, "k_auto").unwrap();
            let mut page = s.reader.read_page_copy(t.page).unwrap();
            match what {
                "length" => page[8] = page[8].wrapping_add(1),
                "free space" => page[2] = page[2].wrapping_sub(1),
                _ => page[COUNT_BLOCKS + 5] ^= 0x01,
            }
            write_page(&mut s, t.page, page);
            let m = save_refusal(&mut s);
            has(&m, "DDL post-check: ");
            has(&m, "k_auto");
            println!("{file}: tampered {what} refused: {m}");
        }
    });
}

// ---------------------------------------------------------------------------
// verify_output, Source arm
// ---------------------------------------------------------------------------

#[test]
fn verify_output_source_arm() {
    each_p3(|file, mut s| {
        s.create_index("k_auto", &ux("ux_id_n", &[("id", Asc), ("n", Desc)]))
            .unwrap();
        s.create_index("k_auto", &ix("ix_f", &[("f", Desc)]))
            .unwrap();
        let bytes = output(&mut s);
        let good = s.ddl.clone();
        verify_output(&bytes, &good).unwrap();
        let refuses = |ddl: &BTreeMap<String, DdlEntry>, what: &str| {
            let m = match verify_output(&bytes, ddl) {
                Err(WriteError::Unsupported(m)) => m,
                other => panic!("{file}: {what}: {other:?}"),
            };
            has(&m, "DDL post-check: ");
            m
        };
        // The indexes beyond the source are exactly `added`, in order.
        let mut d = good.clone();
        d.get_mut("k_auto").unwrap().added.pop();
        refuses(&d, "one index fewer expected");
        let mut d = good.clone();
        d.get_mut("k_auto").unwrap().added.reverse();
        refuses(&d, "added in the other order");
        let mut d = good.clone();
        d.get_mut("k_auto").unwrap().added[0].unique = false;
        refuses(&d, "flags");
        let mut d = good.clone();
        d.get_mut("k_auto").unwrap().added[0].cols[1].1 = Asc;
        refuses(&d, "direction");
        let mut d = good.clone();
        d.get_mut("k_auto").unwrap().added[1].name = "ix_other".into();
        refuses(&d, "name");
        let mut d = good.clone();
        d.get_mut("k_auto").unwrap().added[1].primary = true;
        refuses(&d, "primary");
        // The captured base: a byte of an old column, an old section (root)
        // or the header outside the mask refuses; a header byte inside the
        // mask and the count blocks do not.
        let base = match &good["k_auto"].base {
            DdlBase::Source(b) => b.clone(),
            _ => panic!("not a Source base"),
        };
        let n_old = u32_at(&base, REAL_IDXS) as usize;
        let seg = Segments::split(&base).unwrap();
        let real_at = COUNT_BLOCKS
            + 12 * n_old
            + 25 * seg.columns.len()
            + seg.col_names.iter().map(Vec::len).sum::<usize>();
        let col_at = COUNT_BLOCKS + 12 * n_old;
        for (at, what) in [
            (col_at + 5, "a column number"),
            (col_at + 23, "a column length"),
            (real_at + 38, "the root of an old index"),
            (real_at + 46, "the flags of an old index"),
            (40, "header byte 40"),
            (12, "header byte 12"),
            (COUNT_BLOCKS + 4, "a count block of an old index"),
            (
                COUNT_BLOCKS + 1,
                "a count block of an old index (distinct keys)",
            ),
        ] {
            let mut b = base.clone();
            b[at] ^= 0x01;
            let mut d = good.clone();
            d.get_mut("k_auto").unwrap().base = DdlBase::Source(b);
            refuses(&d, what);
        }
        for (at, what) in [(16usize, "the row count"), (20, "the AutoNumber counter")] {
            let mut b = base.clone();
            b[at] ^= 0x01;
            let mut d = good.clone();
            d.get_mut("k_auto").unwrap().base = DdlBase::Source(b);
            verify_output(&bytes, &d).unwrap_or_else(|e| panic!("{file}: {what} refused: {e}"));
        }
        println!("{file}: Source arm refuses 6 changes of `added`, 8 of the base, passes 2 masked");
    });
}

// ---------------------------------------------------------------------------
// Names, tables and columns that refuse
// ---------------------------------------------------------------------------

/// A character the catalog collation has no proven key for.
fn unproven_char(coll: Collation, enc: crate::encoding::TextEncoding) -> char {
    (0x80u32..0xD800)
        .filter_map(char::from_u32)
        .find(|c| text_key(coll, enc, &format!("ix_{c}")).is_err())
        .expect("a character outside the proven set")
}

#[test]
fn create_index_refuses_unkeyable_existing_name() {
    each_p3(|file, mut s| {
        let (coll, enc) = (
            check_collation(&mut s, "t").unwrap().2,
            s.reader.text_encoding(),
        );
        let unit = unproven_char(coll, enc);
        // Rename the existing index `ix_b` of k_auto in the overlay to a name
        // with a unit outside the proven set: its place among the logical
        // indexes cannot be computed again.
        let t = Table::load(&mut s, "k_auto").unwrap();
        let mut page = s.reader.read_page_copy(t.page).unwrap();
        let wide = |n: &str| -> Vec<u8> { n.encode_utf16().flat_map(u16::to_le_bytes).collect() };
        let at = page
            .windows(8)
            .position(|w| w == wide("ix_b"))
            .unwrap_or_else(|| panic!("{file}: ix_b is not in the tdef"));
        let mut units = [0u16; 1];
        unit.encode_utf16(&mut units);
        page[at + 6..at + 8].copy_from_slice(&units[0].to_le_bytes());
        write_page(&mut s, t.page, page);
        let m = index_refusal(&mut s, "k_auto", &ix("ix_new", &[("n", Desc)]));
        has(&m, "has no sort key");
        has(&m, "put in order again");
        // Without the rename the same call is accepted.
        let mut ok = fixture(file).unwrap();
        ok.create_index("k_auto", &ix("ix_new", &[("n", Desc)]))
            .unwrap();
        println!("{file}: {m}");
    });
}

#[test]
fn create_index_refuses_bad_specs() {
    each_p3(|file, mut s| {
        let long = "x".repeat(65);
        for (name, needle) in [
            ("", "index name"),
            ("a.b", "index name"),
            ("a!b", "index name"),
            (" lead", "index name"),
            ("trail ", "index name"),
            ("ünï", "index name"),
            (long.as_str(), "index name"),
            ("IX_N", "has the index"),
        ] {
            let m = index_refusal(&mut s, "k_auto", &ix(name, &[("bt", Asc)]));
            assert!(m.starts_with("create index "), "{name:?}: {m}");
            has(&m, needle);
        }
        has(
            &index_refusal(&mut s, "k_auto", &ix("ix_new", &[("nope", Asc)])),
            "no column",
        );
        has(
            &index_refusal(
                &mut s,
                "k_auto",
                &ix("ix_new", &[("si", Asc), ("SI", Desc)]),
            ),
            "listed twice",
        );
        has(
            &index_refusal(&mut s, "k_auto", &ix("ix_new", &[])),
            "0 columns",
        );
        let eleven: Vec<(&str, Order)> = (0..11).map(|_| ("si", Asc)).collect();
        has(
            &index_refusal(&mut s, "k_auto", &ix("ix_new", &eleven)),
            "11 columns",
        );
        // A second primary key; G8: flag combinations Access does not write.
        has(
            &index_refusal(&mut s, "k_auto", &primary("pk_two", "bt")),
            "primary key already",
        );
        let mut odd = ux("ix_odd", &[("id", Asc)]);
        odd.required = true;
        odd.ignore_nulls = true;
        has(
            &index_refusal(&mut s, "k_auto_noidx", &odd),
            "not one Access writes",
        );
        // A Memo column cannot be indexed.
        s.create_table(&rows_spec("n_memo")).unwrap();
        let m = index_refusal(&mut s, "n_memo", &ix("ix_note", &[("note", Asc)]));
        has(&m, "cannot be indexed");
        has(&m, "Memo");
        // Unknown tables, queries and system tables.
        has(
            &index_refusal(&mut s, "no_such_table", &ix("ix_new", &[("a", Asc)])),
            "unknown table",
        );
        for t in ["MSysObjects", "MSysACEs"] {
            has(
                &index_refusal(&mut s, t, &ix("ix_new", &[("Id", Asc)])),
                "system table",
            );
        }
        println!("{file}: bad specs refuse");
    });
}

#[test]
fn refuses_system_and_linked_table() {
    // A user table renamed `USys...` in the overlay.
    each_p3(|file, mut s| {
        let (id, _) = objects_named(&mut s, "k_empty").remove(0);
        patch_text(&mut s, id.page, "k_empty", "USys_em");
        has(
            &index_refusal(&mut s, "USys_em", &ix("ix_v", &[("v", Asc)])),
            "system table",
        );
        let _ = file;
    });
    // A linked table and a query.
    if let Some(mut s) = corpus("V2007/linkerTestV2007.accdb") {
        let m = index_refusal(&mut s, "Table2", &ix("ix_new", &[("ID", Asc)]));
        has(&m, "linked");
    }
    if let Some(mut s) = corpus("V2007/queryTestV2007.accdb") {
        let q = query_names(&mut s).remove(0);
        has(
            &index_refusal(&mut s, &q, &ix("ix_new", &[("ID", Asc)])),
            "unknown table",
        );
    }
}

#[test]
fn refuses_same_columns_as_existing_index() {
    each_p3(|file, mut s| {
        // k_auto: ix_n (n asc), ix_nd (n asc, d desc), ix_d (d desc).
        let m = index_refusal(&mut s, "k_auto", &ix("ix_dup", &[("n", Asc)]));
        has(&m, "equal those of the index");
        has(&m, "ix_n");
        has(
            &index_refusal(&mut s, "k_auto", &ix("ix_dup2", &[("n", Asc), ("d", Desc)])),
            "ix_nd",
        );
        has(
            &index_refusal(&mut s, "k_auto", &ix("ix_dup3", &[("D", Desc)])),
            "ix_d",
        );
        // The other direction, another order, an added column: not equal.
        s.create_index("k_auto", &ix("ix_n_desc", &[("n", Desc)]))
            .unwrap();
        s.create_index("k_auto", &ix("ix_dn", &[("d", Desc), ("n", Asc)]))
            .unwrap();
        // And an index made in this session counts too.
        has(
            &index_refusal(&mut s, "k_auto", &ix("ix_again", &[("n", Desc)])),
            "ix_n_desc",
        );
        println!("{file}: G5 refuses equal (column, direction) lists");
    });
}

// ---------------------------------------------------------------------------
// Y7: create_index_keeps_existing_roots_and_numbers
// ---------------------------------------------------------------------------

/// What an index is, from the table definition: real number, columns,
/// root, map row, flags; the logical entries as `(num, real, type, name)`.
type Shape = (Vec<(u16, u8)>, u32, u32, u8);

fn shape(raw: &RawTdef) -> Vec<Shape> {
    raw.real_idxs
        .iter()
        .map(|r| (r.cols.clone(), r.root, r.usage_map, r.flags))
        .collect()
}

fn logical_of(page: &[u8]) -> Vec<(u32, u32, u8, Vec<u8>)> {
    let seg = Segments::split(page).unwrap();
    seg.logical
        .iter()
        .zip(&seg.idx_names)
        .map(|(e, n)| (u32_at(e, 4), u32_at(e, 8), e[23], n.clone()))
        .collect()
}

#[test]
fn create_index_keeps_existing_roots_and_numbers() {
    each_p3(|file, mut s| {
        let source = s.source_report.findings.clone();
        let (page, raw0, _) = table_of(&mut s.reader, "k_auto");
        let (shape0, logical0) = (
            shape(&raw0),
            logical_of(&s.reader.read_page_copy(page).unwrap()),
        );
        let trees0: Vec<_> = raw0
            .real_idxs
            .iter()
            .map(|r| leaf_entries(&mut s.reader, r.root))
            .collect();
        s.create_index("k_auto", &ix("ix_f", &[("f", Desc)]))
            .unwrap();
        let bytes = save_clean(&mut s, &source, "k_auto", shape0.len() + 1);

        let mut r = reader_of(&bytes);
        let (t, raw1, _) = table_of(&mut r, "k_auto");
        assert_eq!(t, page);
        // Existing real indexes: same numbers, columns, roots, maps, flags.
        assert_eq!(&shape(&raw1)[..shape0.len()], &shape0[..], "{file}");
        assert_eq!(raw1.real_idxs.len(), shape0.len() + 1);
        // The new one is real number n, logical number max + 1.
        let logical1 = logical_of(&r.read_page_copy(page).unwrap());
        let max = logical0.iter().map(|l| l.0).max().unwrap();
        for old in &logical0 {
            assert!(logical1.contains(old), "{file}: logical entry {old:?}");
        }
        let new: Vec<_> = logical1.iter().filter(|l| !logical0.contains(l)).collect();
        assert_eq!(new.len(), 1);
        assert_eq!(
            (new[0].0, new[0].1, new[0].2),
            (max + 1, shape0.len() as u32, 0)
        );
        // The trees of the old indexes hold the same entries as before.
        for (i, want) in trees0.iter().enumerate() {
            assert_eq!(
                &leaf_entries(&mut r, raw1.real_idxs[i].root),
                want,
                "{file}: index {i}"
            );
        }
        println!(
            "{file}: {} old indexes keep numbers, roots and entries",
            shape0.len()
        );
    });
}

// ---------------------------------------------------------------------------
// create_index_on_relationship_table
// ---------------------------------------------------------------------------

#[test]
fn create_index_on_relationship_table() {
    each_p3(|file, mut s| {
        let source = s.source_report.findings.clone();
        // k_rel_child holds a foreign-key logical entry (type 2); insert
        // refuses it, create_index does not.
        let (page, raw0, def0) = table_of(&mut s.reader, "k_rel_child");
        assert!(raw0.logical.iter().any(|l| l.index_type == 2), "{file}");
        assert!(s.keyable("k_rel_child", &def0, &raw0).is_err());
        s.create_index("k_rel_child", &ix("ix_pid_d", &[("pid", Desc)]))
            .unwrap();
        s.create_index(
            "k_rel_child",
            &ux("ux_pid_id", &[("pid", Asc), ("id", Asc)]),
        )
        .unwrap();
        // The parent side, whose foreign-key entry shares the primary key's
        // real index.
        s.create_index("k_rel_parent", &ix("ix_name", &[("name", Asc)]))
            .unwrap();
        let n_child = raw0.real_idxs.len() + 2;
        let n_parent = real_count(&mut s, "k_rel_parent");
        // A row change on either side still refuses.
        assert!(s.insert("k_rel_child", &[("pid", Value::Long(1))]).is_err());
        assert!(s.insert("k_rel_parent", &[("name", text("zz"))]).is_err());
        let bytes = save_clean(&mut s, &source, "k_rel_child", n_child);
        assert_checked(&bytes, "k_rel_parent", n_parent);
        let mut r = reader_of(&bytes);
        let (t, raw1, def1) = table_of(&mut r, "k_rel_child");
        assert_eq!(t, page);
        let types: Vec<(String, u8)> = raw1
            .logical
            .iter()
            .map(|l| (def1.indexes[l.name_index].name.clone(), l.index_type))
            .collect();
        assert_eq!(
            types,
            vec![
                ("fk_rel".to_string(), 2),
                ("ix_pid_d".to_string(), 0),
                ("pk_relc".to_string(), 1),
                ("ux_pid_id".to_string(), 0),
            ],
            "{file}"
        );
        println!("{file}: k_rel_child {types:?}");
    });
}

// ---------------------------------------------------------------------------
// create_index_then_save_gate
// ---------------------------------------------------------------------------

#[test]
fn create_index_then_save_gate() {
    each_p3(|file, mut s| {
        let source = s.source_report.findings.clone();
        let old_scopes: Vec<_> = s
            .source_report
            .index_scopes
            .iter()
            .filter(|((t, _), _)| t == "k_auto")
            .map(|(k, v)| (k.clone(), v.digest))
            .collect();
        assert!(!old_scopes.is_empty());
        s.create_index("k_auto", &ux("ux_id_si", &[("id", Asc), ("si", Asc)]))
            .unwrap();
        let n = old_scopes.len();
        let bytes = save_clean(&mut s, &source, "k_auto", n + 1);
        let report = report_of(&bytes);
        // The old scopes are inherited (same digests: the key columns of the
        // rows did not change), the new one is checked.
        for ((t, i), digest) in &old_scopes {
            let scope = &report.index_scopes[&(t.clone(), *i)];
            assert!(scope.checked, "{file}: old index {i}");
            assert_eq!(scope.digest, *digest, "{file}: index {i}");
        }
        assert!(report.index_scopes[&("k_auto".to_string(), n as u16)].checked);
        // The gate refuses the new index when its scope is not checked.
        let touched = s.reader.dirty_pages();
        let rebuilt: BTreeSet<_> = (0..=n as u16).map(|i| ("k_auto".to_string(), i)).collect();
        gate(&report, &s.source_report, &touched, &rebuilt).unwrap();
        let mut weak = report.clone();
        weak.index_scopes
            .get_mut(&("k_auto".to_string(), n as u16))
            .unwrap()
            .checked = false;
        let found = gate(&weak, &s.source_report, &touched, &rebuilt).unwrap_err();
        assert!(
            found
                .iter()
                .any(|f| f.kind == crate::write::FindingKind::IndexNotVerified
                    && f.object.as_deref() == Some("k_auto")),
            "{file}: {found:?}"
        );
        println!("{file}: old scopes inherited, new scope checked");
    });
}

// ---------------------------------------------------------------------------
// create_index_rolls_back
// ---------------------------------------------------------------------------

#[test]
fn create_index_rolls_back() {
    let _guard = FaultGuard;
    for (file, table, spec) in [
        (
            "p3-jet4.mdb",
            "k_auto",
            ux("ux_f", &[("id", Desc), ("n", Asc)]),
        ),
        ("p3-ace14.accdb", "k_wide", ix("ix_wide", &[("c1", Asc)])),
        ("p3-ace14.accdb", "k_empty", ix("ix_empty", &[("v", Asc)])),
    ] {
        let Some(mut s) = fixture(file) else { continue };
        let source = s.source_report.findings.clone();
        let before = snapshot(&mut s);
        let mut failed = 0;
        let mut steps = 0;
        for k in 0.. {
            FAULT_AT.with(|c| c.set(Some(k)));
            STEPS.with(|c| c.set(0));
            match s.create_index(table, &spec) {
                Ok(()) => {
                    steps = k;
                    break;
                }
                Err(WriteError::Unsupported(m)) => {
                    assert!(
                        m.contains("injected fault"),
                        "{file} {table}: step {k}: {m}"
                    );
                    failed += 1;
                    assert!(
                        s.ddl.is_empty(),
                        "{file} {table}: step {k} left the DDL state"
                    );
                    assert!(
                        snapshot(&mut s) == before,
                        "{file} {table}: step {k} left the overlay changed"
                    );
                }
                Err(e) => panic!("{file} {table}: step {k}: {e}"),
            }
            assert!(k < 100, "the create never succeeds");
        }
        FAULT_AT.with(|c| c.set(None));
        // The map row, every page of the tree, the tdef.
        let grown = s.reader.page_count() - before.0;
        assert_eq!(
            failed,
            2 + grown as usize,
            "{file} {table}: steps that failed"
        );
        assert_eq!(steps, failed);
        assert_eq!(s.ddl[table].added.len(), 1);
        // A valid call after the faults, and a save.
        s.create_index("k_guid", &ix("ix_after", &[("v", Desc)]))
            .unwrap();
        let n = real_count(&mut s, table);
        save_clean(&mut s, &source, table, n);
        println!("{file} {table}: {failed} faults rolled back, then a valid call and a save");
    }
}

// ---------------------------------------------------------------------------
// create_index_count_block
// ---------------------------------------------------------------------------

#[test]
fn create_index_count_block() {
    each_p3(|file, mut s| {
        let rows = values(s.rows("k_auto").unwrap());
        let def = s.table_def("k_auto").unwrap();
        let at = |c: &str| def.columns.iter().position(|d| d.name == c).unwrap();
        let n_old = real_count(&mut s, "k_auto");
        let distinct = |c: &str| {
            let mut v: Vec<String> = rows.iter().map(|r| format!("{:?}", r[at(c)])).collect();
            v.sort();
            v.dedup();
            v.len() as u32
        };
        s.create_index("k_auto", &ix("ix_n2", &[("n", Desc)]))
            .unwrap();
        s.create_index("k_auto", &ux("ux_id2", &[("id", Desc)]))
            .unwrap();
        s.create_index("k_auto", &ix("ix_bt", &[("bt", Asc)]))
            .unwrap();
        s.create_table(&k_empty("n_cb")).unwrap();
        s.create_index("n_cb", &ix("ix_v", &[("v", Asc)])).unwrap();
        s.create_index("k_empty", &ix("ix_v", &[("v", Asc)]))
            .unwrap();
        let t = Table::load(&mut s, "k_auto").unwrap();
        let page = s.reader.read_page_copy(t.page).unwrap();
        let block = |p: &[u8], i: usize| {
            let b = COUNT_BLOCKS + 12 * i;
            (u32_at(p, b), u32_at(p, b + 4), u32_at(p, b + 8))
        };
        let n = rows.len() as u32;
        assert_eq!(block(&page, n_old), (n, distinct("n"), 0), "{file}: ix_n2");
        assert_eq!(block(&page, n_old + 1), (n, n, 0), "{file}: ux_id2");
        assert_eq!(
            block(&page, n_old + 2),
            (n, distinct("bt"), 0),
            "{file}: ix_bt"
        );
        assert!(
            distinct("n") < n || distinct("bt") < n,
            "{file}: the data has duplicates"
        );
        // An empty table: [0][0][0].
        let t = Table::load(&mut s, "k_empty").unwrap();
        let page = s.reader.read_page_copy(t.page).unwrap();
        assert_eq!(block(&page, 1), (0, 0, 0), "{file}: empty table");
        let t = Table::load(&mut s, "n_cb").unwrap();
        let page = s.reader.read_page_copy(t.page).unwrap();
        assert_eq!(block(&page, 1), (0, 0, 0), "{file}: empty new table");
        println!("{file}: count blocks [rows][distinct][0] for 3 indexes and 2 empty tables");
    });
}

// ---------------------------------------------------------------------------
// Y6: a definition that would not fit one page
// ---------------------------------------------------------------------------

#[test]
fn create_index_refuses_a_full_definition() {
    each_p3(|file, mut s| {
        // The widest table the create path accepts; a 64-character index name
        // then needs more than the page has left.
        let mut widest = None;
        for n in 20..40 {
            let columns: Vec<ColumnSpec> = (0..n)
                .map(|i| col(&format!("{i:02}{}", "c".repeat(60)), NewType::Long))
                .collect();
            let mut probe = fixture(file).unwrap();
            if probe
                .create_table(&bare("n_wide", columns.clone()))
                .is_err()
            {
                break;
            }
            widest = Some(columns);
        }
        let columns = widest.expect("a table that fits");
        let first = columns[0].name.clone();
        s.create_table(&bare("n_wide", columns)).unwrap();
        let long = format!("ix_{}", "n".repeat(61));
        let m = index_refusal(&mut s, "n_wide", &ix(&long, &[(first.as_str(), Asc)]));
        has(&m, "not fit one page");
        println!("{file}: {m}");
    });
}

// ---------------------------------------------------------------------------
// G7 for create_index: pages at and above 512
// ---------------------------------------------------------------------------

#[test]
fn map_start_rule_and_window() {
    assert_eq!(map_start(None), 0);
    for p in [0u32, 7, 300, 511] {
        assert_eq!(map_start(Some(p)), 0, "{p}");
    }
    for (p, want) in [
        (512u32, 512u32),
        (515, 512),
        (520, 520),
        (4589, 4584),
        (6597, 6592),
    ] {
        assert_eq!(map_start(Some(p)), want, "{p}");
    }
    let row = map_row_image(Some(4589));
    assert_eq!((row.len(), row[0], start_of(&row)), (69, 0, 4584));
    assert!(row[5..].iter().all(|&b| b == 0));
    // The window of a 64-byte bitmap: 512 pages from the start.
    assert!(fits_window(100, 412));
    assert!(!fits_window(100, 413));
    assert!(fits_window(0, 512));
    assert!(fits_window(520, 512));
    assert!(fits_window(515, 509));
    assert!(!fits_window(515, 510));
}

/// The pages of `s` padded with blank pages to `count`.
fn pad(s: &mut WriteSession, count: u32) {
    let size = s.reader.format().page_size;
    while s.reader.page_count() < count {
        s.staged(|s| Ok(s.reader.append_page(vec![0; size])?))
            .unwrap();
    }
}

#[test]
fn create_index_map_start_at_512() {
    for file in ["p3-jet4.mdb", "p3-ace14.accdb"] {
        let spec = ix("ix_wide", &[("c1", Asc)]);
        // How many pages the tree takes.
        let mut probe = fixture(file).unwrap_or_else(|| panic!("{file}"));
        let before = probe.reader.page_count();
        probe.create_index("k_wide", &spec).unwrap();
        let pages = probe.reader.page_count() - before;
        assert!(pages >= 3, "{file}: the tree of k_wide takes {pages} pages");
        let _ = file;

        // Straddling 512: refused.
        for first in [512 - pages + 1, 511] {
            let mut s = fixture(file).unwrap();
            pad(&mut s, first);
            let m = index_refusal(&mut s, "k_wide", &spec);
            has(&m, "on both sides of page 512");
        }
        // All below 512, all from 512 on: accepted, with the start of the rule.
        for (first, start) in [(512 - pages, 0u32), (512, 512), (515, 512), (520, 520)] {
            let mut s = fixture(file).unwrap();
            pad(&mut s, first);
            s.create_index("k_wide", &spec).unwrap();
            let t = Table::load(&mut s, "k_wide").unwrap();
            let real = t.raw.real_idxs.last().unwrap();
            assert_eq!(real.root, first, "{file}");
            let row = map_bytes(&mut s.reader, real.usage_map);
            assert_eq!(
                (row[0], start_of(&row)),
                (0, start),
                "{file}: tree from page {first}"
            );
            assert_eq!(
                map_pages(&mut s.reader, real.usage_map),
                (first..first + pages).collect::<BTreeSet<_>>(),
                "{file}: tree from page {first}"
            );
        }
        println!("{file}: tree of {pages} pages: straddle refused, starts 0/512/512/520");
    }
}

// ---------------------------------------------------------------------------
// create_index on a big file
// ---------------------------------------------------------------------------

/// The first `(table, column)` of `s` that takes a plain index `name`, over
/// the user tables with rows.
fn some_index(s: &mut WriteSession, name: &str, unique: bool) -> Option<(String, String)> {
    let tables: Vec<String> = s
        .catalog()
        .unwrap()
        .into_iter()
        .filter(|e| e.object_type == ObjectType::Table && !e.is_system_or_hidden())
        .map(|e| e.name)
        .collect();
    for t in tables {
        let Ok(def) = s.table_def(&t) else { continue };
        let rows = s.rows(&t).map_or(0, |r| r.len());
        if rows == 0 {
            continue;
        }
        for c in &def.columns {
            let mut spec = ix(name, &[(c.name.as_str(), Asc)]);
            spec.unique = unique;
            if s.create_index(&t, &spec).is_ok() {
                return Some((t, c.name.clone()));
            }
        }
    }
    None
}

#[test]
fn create_index_on_big_file() {
    let mut ran = 0;
    for (label, session) in [
        ("p3b-jet4.mdb", fixture("p3b-jet4.mdb")),
        ("p3b-ace14.accdb", fixture("p3b-ace14.accdb")),
    ] {
        let Some(mut s) = session else { continue };
        let source = s.source_report.findings.clone();
        let first = s.reader.page_count();
        assert!(first >= 512);
        let Some((table, column)) = some_index(&mut s, "ix_big", false) else {
            panic!("{label}: no table takes an index");
        };
        let t = Table::load(&mut s, &table).unwrap();
        let real = t.raw.real_idxs.last().unwrap();
        assert_eq!(real.root, first, "{label}");
        let row = map_bytes(&mut s.reader, real.usage_map);
        assert_eq!((row[0], start_of(&row)), (0, first & !7), "{label}");
        let n = t.raw.real_idxs.len();
        let bytes = save_clean(&mut s, &source, &table, n);
        let mut r = reader_of(&bytes);
        let (_, raw, _) = table_of(&mut r, &table);
        let row = map_bytes(&mut r, raw.real_idxs[n - 1].usage_map);
        assert_eq!(
            (row[0], start_of(&row)),
            (0, first & !7),
            "{label}: after save"
        );
        println!(
            "{label}: ix_big on {table}.{column}, tree from page {first}, map start {}",
            first & !7
        );
        ran += 1;
    }
    println!("{ran} big files");
}

// ---------------------------------------------------------------------------
// emit_p4_smoke_index
// ---------------------------------------------------------------------------

#[test]
#[ignore = "writes the VM smoke outputs to tests/write-fixtures/p4-smoke/"]
fn emit_p4_smoke_index() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/write-fixtures/p4-smoke");
    std::fs::create_dir_all(&dir).unwrap();
    let bases: [(&str, bool, &str); 4] = [
        ("p3-jet4.mdb", true, "index-p3-jet4.mdb"),
        ("p3-ace12.accdb", true, "index-p3-ace12.accdb"),
        ("p3-ace14.accdb", true, "index-p3-ace14.accdb"),
        (
            "V2010/calcFieldTestV2010.accdb",
            false,
            "index-calcFieldTestV2010.accdb",
        ),
    ];
    let mut written = 0;
    for (name, in_fixtures, out) in bases {
        let Some(mut s) = base(name, in_fixtures) else {
            eprintln!("skipping {name}");
            continue;
        };
        let source = s.source_report.findings.clone();
        let mut made: Vec<String> = Vec::new();
        // A unique and a plain index on an existing table with rows: k_auto
        // if the file has it, else the first table that takes them.
        if s.table_def("k_auto").is_ok() {
            s.create_index("k_auto", &ux("ux_smoke", &[("id", Desc), ("n", Asc)]))
                .unwrap();
            s.create_index("k_auto", &ix("ix_smoke", &[("f", Desc), ("d", Asc)]))
                .unwrap();
            made.push("k_auto: ux_smoke (id DESC, n), ix_smoke (f DESC, d)".to_string());
        } else {
            // calcFieldTestV2010's one table has calculated columns, which
            // create_index refuses: index a table made here, with Text keys
            // in the file's General legacy sort.
            s.create_table(&bare(
                "n_smoke",
                vec![col("id", NewType::Long), col("t", NewType::Text(20))],
            ))
            .unwrap();
            for (id, t) in [
                (1, "Zeta"),
                (2, "alpha"),
                (3, "_under"),
                (4, "Beta"),
                (5, "a-c"),
            ] {
                s.insert("n_smoke", &[("id", Value::Long(id)), ("t", text(t))])
                    .unwrap();
            }
            s.create_index("n_smoke", &ux("ux_smoke", &[("t", Asc)]))
                .unwrap();
            s.create_index("n_smoke", &ix("ix_smoke", &[("id", Desc)]))
                .unwrap();
            made.push("n_smoke (5 rows): ux_smoke (t), ix_smoke (id DESC)".to_string());
        }
        if s.table_def("k_rel_child").is_ok() {
            s.create_index("k_rel_child", &ix("ix_smoke_rel", &[("pid", Desc)]))
                .unwrap();
            s.create_index(
                "k_rel_child",
                &ux("ux_smoke_rel", &[("pid", Asc), ("id", Asc)]),
            )
            .unwrap();
            made.push("k_rel_child: ix_smoke_rel (pid DESC), ux_smoke_rel (pid, id)".to_string());
        }
        let path = dir.join(out);
        let bytes = output(&mut s);
        assert_eq!(report_of(&bytes).findings, source, "{name}");
        std::fs::write(&path, bytes).unwrap();
        println!("{}", path.display());
        for m in &made {
            println!("  {name}: {m}");
        }
        written += 1;
    }
    println!("{written} files written");
}

/// A calculated column cannot be indexed: the index could not be rebuilt at
/// the save, so `plan_index` refuses it by name before anything changes
/// (`key_column` refuses it too, as a second line). The only corpus table with calculated columns
/// (calcFieldTestV2010 Table1) is refused earlier, for the findings the file
/// already has, so the column check is reached by setting the calculated
/// flag (extended flags 0xC0 of the descriptor) on an unindexed column of the
/// P3 fixtures' `k_auto`.
#[test]
fn create_index_refuses_calculated_column() {
    each_p3(|file, mut s| {
        let t = Table::load(&mut s, "k_auto").unwrap();
        let mut page = s.reader.read_page_copy(t.page).unwrap();
        let desc0 = COUNT_BLOCKS + 12 * t.raw.real_idxs.len();
        let at = t.def.columns.iter().position(|c| c.name == "f").unwrap();
        assert!(
            t.def.indexes.iter().all(|d| d
                .columns
                .iter()
                .all(|c| c.col_num != t.def.columns[at].col_num)),
            "f is indexed"
        );
        // The control: the same index on the column as it is.
        let mut control = fixture(file).unwrap();
        control
            .create_index("k_auto", &ix("ix_f", &[("f", Asc)]))
            .unwrap();
        page[desc0 + 25 * at + 16] |= 0xC0;
        write_page(&mut s, t.page, page);
        assert!(s.table_def("k_auto").unwrap().columns[at].is_calculated);
        let m = index_refusal(&mut s, "k_auto", &ix("ix_f", &[("f", Asc)]));
        has(&m, "create index ix_f");
        has(&m, "\"f\"");
        has(&m, "is a calculated column");
        println!("{file}: {m}");
    });
    if let Some(mut s) = corpus("V2010/calcFieldTestV2010.accdb") {
        let calc = s
            .table_def("Table1")
            .unwrap()
            .columns
            .iter()
            .find(|c| c.is_calculated)
            .unwrap()
            .name
            .clone();
        let m = index_refusal(&mut s, "Table1", &ix("ix_calc", &[(calc.as_str(), Asc)]));
        println!("calcFieldTestV2010: {m}");
    }
}

/// A logical index number of 0xFFFFFFFF in the file has no number after it:
/// the rewrite refuses instead of overflowing.
#[test]
fn rewrite_add_index_refuses_a_number_overflow() {
    each_p3(|file, mut s| {
        let t = Table::load(&mut s, "k_auto").unwrap();
        let page = s.reader.read_page_copy(t.page).unwrap();
        let col_num = t
            .def
            .columns
            .iter()
            .find(|c| c.name == "f")
            .unwrap()
            .col_num;
        let key = |n: &str| Some(n.to_ascii_lowercase().into_bytes());
        let spec = ix("ix_f", &[("f", Asc)]);
        let rewrite = |page: &[u8]| {
            crate::write::tdef_new::rewrite_add_index(page, &spec, &[col_num], (21, 3), 40, &key)
        };
        // The control: the page as it is.
        rewrite(&page).unwrap();
        for top in [u32::MAX, u32::MAX - 1] {
            let mut seg = Segments::split(&page).unwrap();
            seg.logical[0][4..8].copy_from_slice(&top.to_le_bytes());
            let r = rewrite(&seg.join());
            if top == u32::MAX {
                match r {
                    Err(WriteError::Unsupported(m)) => {
                        has(&m, "create index ix_f");
                        has(&m, "0xffffffff");
                        println!("{file}: {m}");
                    }
                    other => panic!("{file}: {other:?}"),
                }
            } else {
                // One below the top still has a next number.
                let out = rewrite(&seg.join()).unwrap();
                let s = Segments::split(&out).unwrap();
                assert!(s.logical.iter().any(|e| u32_at(e, 4) == u32::MAX));
            }
        }
    });
}
