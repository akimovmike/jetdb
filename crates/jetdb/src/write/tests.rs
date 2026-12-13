//! Teeth for the PC-1 checks: each test corrupts one property of a clean
//! fixture in memory and expects exactly the matching findings.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Cursor;

use super::fsck::{check_page0, decode_global_map, gate};
use super::*;
use crate::file::{DbHeader, PageReader};
use crate::format::db_header;

pub(super) const PS: usize = 4096;
/// A small fixture with two moved rows (stubs) and long values.
const OVERFLOW: &str = "V2000/overflowTestV2000.mdb";
/// A small fixture with deleted rows and many live rows in a user table.
const DELETED: &str = "V2000/delTestV2000.mdb";
pub(super) const E: Severity = Severity::Error;

pub(super) fn load(name: &str) -> Vec<u8> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../testdata")
        .join(name);
    std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

pub(super) fn reader(bytes: Vec<u8>) -> PageReader {
    PageReader::open_reader(Cursor::new(bytes)).expect("open")
}

/// The report with the Unchecked notes about indexes left out: a clean
/// fixture carries them and its corrupted copies do too, so the PC-1 teeth
/// compare without them. The PC-2 teeth that need them use `run_all`.
pub(super) fn strip(mut rep: FsckReport) -> FsckReport {
    rep.findings.retain(|f| {
        !(f.severity == Severity::Unchecked
            && matches!(
                f.kind,
                FindingKind::IndexKeyUnchecked
                    | FindingKind::IndexCardinalityUnchecked
                    | FindingKind::IndexRootUnchecked
            ))
    });
    rep
}

pub(super) fn run_all(bytes: &[u8]) -> FsckReport {
    fsck(&mut reader(bytes.to_vec())).expect("fsck")
}

pub(super) fn run(bytes: &[u8]) -> FsckReport {
    strip(run_all(bytes))
}

pub(super) fn u16_at(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}

pub(super) fn u32_at(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

pub(super) fn put_u16(b: &mut [u8], o: usize, v: u16) {
    b[o..o + 2].copy_from_slice(&v.to_le_bytes());
}

pub(super) fn put_u32(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_le_bytes());
}

/// Absolute byte range of row `row` of data page `page`.
pub(super) fn row_range(b: &[u8], page: u32, row: u16) -> (usize, usize) {
    let base = page as usize * PS;
    let start = base + usize::from(u16_at(b, base + 14 + 2 * usize::from(row)) & 0x1FFF);
    let end = if row == 0 {
        base + PS
    } else {
        base + usize::from(u16_at(b, base + 14 + 2 * (usize::from(row) - 1)) & 0x1FFF)
    };
    (start, end)
}

fn row_count(b: &[u8], page: u32) -> u16 {
    u16_at(b, page as usize * PS + 12)
}

fn raw_slot(b: &[u8], page: u32, row: u16) -> u16 {
    u16_at(b, page as usize * PS + 14 + 2 * usize::from(row))
}

fn is_lval_page(b: &[u8], page: u32) -> bool {
    b[page as usize * PS + 4..page as usize * PS + 8] == *b"LVAL"
}

/// The data pages of `object`: those that carry its tdef page as owner (the
/// LVAL pages and the pages that merely host a usage-map row do not).
pub(super) fn data_pages(b: &[u8], rep: &FsckReport, object: &str) -> Vec<u32> {
    let tdef = tdef_page(b, rep, object);
    rep.object_pages[object]
        .iter()
        .copied()
        .filter(|&p| b[p as usize * PS] == 1 && u32_at(b, p as usize * PS + 4) == tdef)
        .collect()
}

pub(super) fn tdef_page(b: &[u8], rep: &FsckReport, object: &str) -> u32 {
    *rep.object_pages[object]
        .iter()
        .find(|&&p| b[p as usize * PS] == 2)
        .expect("tdef page")
}

/// `(page, row)` of every live stub of `object`.
fn stubs(b: &[u8], rep: &FsckReport, object: &str) -> Vec<(u32, u16)> {
    let mut out = Vec::new();
    for p in data_pages(b, rep, object) {
        for r in 0..row_count(b, p) {
            if raw_slot(b, p, r) & 0xC000 == 0x4000 {
                out.push((p, r));
            }
        }
    }
    out
}

/// The `(severity, kind)` pairs of a report.
pub(super) fn kinds(rep: &FsckReport) -> BTreeSet<(Severity, FindingKind)> {
    rep.findings.iter().map(|f| (f.severity, f.kind)).collect()
}

#[track_caller]
pub(super) fn assert_kinds(rep: &FsckReport, expected: &[(Severity, FindingKind)]) {
    let want: BTreeSet<_> = expected.iter().copied().collect();
    assert_eq!(kinds(rep), want, "findings: {:#?}", rep.findings);
}

#[track_caller]
pub(super) fn assert_clean(b: &[u8]) -> FsckReport {
    let rep = run(b);
    assert!(rep.findings.is_empty(), "baseline: {:#?}", rep.findings);
    assert!(rep.save_eligible);
    rep
}

#[test]
fn global_map_bit_on_owned_page() {
    let mut b = load(DELETED);
    let rep = assert_clean(&b);
    let page = data_pages(&b, &rep, "Table")[0];
    let (s, _) = row_range(&b, 1, 0);
    assert_eq!(b[s], 0, "the fixture has an inline global map");
    let bit = (page - u32_at(&b, s + 1)) as usize;
    b[s + 5 + bit / 8] |= 1 << (bit % 8);
    assert_kinds(&run(&b), &[(E, FindingKind::OwnedPageFree)]);
}

#[test]
fn data_page_free_space() {
    let mut b = load(DELETED);
    let rep = assert_clean(&b);
    let page = data_pages(&b, &rep, "Table")[0] as usize;
    let free = u16_at(&b, page * PS + 2);
    put_u16(&mut b, page * PS + 2, free + 1);
    assert_kinds(&run(&b), &[(E, FindingKind::DataPageFreeSpace)]);
}

#[test]
fn data_page_owner() {
    let mut b = load(DELETED);
    let rep = assert_clean(&b);
    let page = data_pages(&b, &rep, "Table")[0] as usize;
    put_u32(&mut b, page * PS + 4, 7);
    assert_kinds(&run(&b), &[(E, FindingKind::DataPageOwner)]);
}

#[test]
fn row_offset_overlap() {
    let mut b = load(DELETED);
    let rep = assert_clean(&b);
    let page = rep
        .object_pages
        .keys()
        .flat_map(|o| data_pages(&b, &rep, o))
        .find(|&p| {
            row_count(&b, p) >= 2
                && raw_slot(&b, p, 0) & 0xC000 == 0
                && raw_slot(&b, p, 1) & 0xC000 == 0
        })
        .expect("a page with two live rows");
    let first = raw_slot(&b, page, 0);
    put_u16(&mut b, page as usize * PS + 16, first);
    let rep = run(&b);
    assert!(
        rep.findings
            .iter()
            .any(|f| f.severity == E && f.kind == FindingKind::RowOffsetInvalid),
        "{:#?}",
        rep.findings
    );
    // The overlap makes the rows of the page undecodable too, and the index
    // entries that name them point at rows with a broken offset; nothing else.
    assert!(
        rep.findings.iter().all(|f| matches!(
            f.kind,
            FindingKind::RowOffsetInvalid
                | FindingKind::RowDecode
                | FindingKind::RowCountMismatch
                | FindingKind::IndexRowPointer
                | FindingKind::IndexCardinality
        )),
        "{:#?}",
        rep.findings
    );
}

#[test]
fn stub_retargeted_to_another_table() {
    let mut b = load(OVERFLOW);
    let rep = assert_clean(&b);
    let (page, row) = stubs(&b, &rep, "Table1")[0];
    let foreign = data_pages(&b, &rep, "MSysACEs")[0];
    let (s, _) = row_range(&b, page, row);
    put_u32(&mut b, s, foreign << 8);
    // The stub now points at a row that is no target, the old target has
    // lost its stub, and the row it stood for is no longer counted.
    assert_kinds(
        &run(&b),
        &[
            (E, FindingKind::StubTargetInvalid),
            (E, FindingKind::TargetWithoutStub),
            (Severity::Warning, FindingKind::RowCountMismatch),
        ],
    );
}

#[test]
fn second_stub_to_the_same_target() {
    let mut b = load(OVERFLOW);
    let rep = assert_clean(&b);
    let all = stubs(&b, &rep, "Table1");
    assert!(all.len() >= 2, "the fixture has two stubs");
    let (pa, ra) = all[0];
    let (pb, rb) = all[1];
    let (sa, _) = row_range(&b, pa, ra);
    let (sb, _) = row_range(&b, pb, rb);
    let target = u32_at(&b, sa);
    put_u32(&mut b, sb, target);
    // The first target now has two stubs, the second none.
    assert_kinds(
        &run(&b),
        &[
            (E, FindingKind::TargetMultipleStubs),
            (E, FindingKind::TargetWithoutStub),
        ],
    );
}

#[test]
fn row_start_beyond_the_page_end() {
    let mut b = load(DELETED);
    let rep = assert_clean(&b);
    let page = data_pages(&b, &rep, "Table")[0] as usize;
    // Offsets are 13 bits wide: this one lies 4095 bytes past the page.
    put_u16(&mut b, page * PS + 14, 0x1FFF);
    let rep = run(&b);
    assert!(rep
        .findings
        .iter()
        .any(|f| f.severity == E && f.kind == FindingKind::RowOffsetInvalid));
}

#[test]
fn tdef_row_count_is_only_a_warning() {
    let mut b = load(DELETED);
    let rep = assert_clean(&b);
    let t = tdef_page(&b, &rep, "Table") as usize;
    let n = u32_at(&b, t * PS + 16);
    put_u32(&mut b, t * PS + 16, n + 1);
    let rep = run(&b);
    assert_kinds(&rep, &[(Severity::Warning, FindingKind::RowCountMismatch)]);
}

/// The long-value headers `[length | 0x40000000][pg_row][u32]` of single-page
/// values that live rows hold: `(absolute offset of the header, pg_row)`.
fn single_page_headers(b: &[u8]) -> Vec<(usize, u32)> {
    let pages = (b.len() / PS) as u32;
    let targets: BTreeSet<u32> = (0..pages)
        .filter(|&p| b[p as usize * PS] == 1 && is_lval_page(b, p))
        .flat_map(|p| (0..row_count(b, p)).map(move |r| (p, r)))
        .filter(|&(p, r)| raw_slot(b, p, r) & 0xC000 == 0)
        .map(|(p, r)| p << 8 | u32::from(r))
        .collect();
    let mut out = Vec::new();
    for p in (0..pages).filter(|&p| b[p as usize * PS] == 1 && !is_lval_page(b, p)) {
        for r in 0..row_count(b, p) {
            if raw_slot(b, p, r) & 0xC000 != 0 {
                continue;
            }
            let (s, e) = row_range(b, p, r);
            for o in s..e.saturating_sub(11) {
                if u32_at(b, o) & 0xC000_0000 == 0x4000_0000 && targets.contains(&u32_at(b, o + 4))
                {
                    out.push((o, u32_at(b, o + 4)));
                }
            }
        }
    }
    out
}

/// Apply `corrupt(bytes, header offset, target)` to each single-page header
/// in turn and give the first report with a finding of `kind`; a false hit
/// of the header scan just yields no such finding.
fn corrupt_a_long_value(
    original: &[u8],
    kind: FindingKind,
    corrupt: impl Fn(&mut [u8], usize, u32),
) -> FsckReport {
    for (o, target) in single_page_headers(original) {
        let mut b = original.to_vec();
        corrupt(&mut b, o, target);
        let rep = run(&b);
        if rep.findings.iter().any(|f| f.kind == kind) {
            return rep;
        }
    }
    panic!("no long value of the fixture gives {kind:?}");
}

#[test]
fn lval_pointer_to_a_page_outside_the_column() {
    let b = load(OVERFLOW);
    let rep = assert_clean(&b);
    let foreign = data_pages(&b, &rep, "MSysACEs")[0] << 8;
    let rep = corrupt_a_long_value(&b, FindingKind::LvalPageNotInMap, |b, o, _| {
        put_u32(b, o + 4, foreign)
    });
    assert!(
        rep.findings.iter().all(|f| f.severity == E),
        "{:#?}",
        rep.findings
    );
}

#[test]
fn lval_chain_cycle() {
    let b = load(OVERFLOW);
    assert_clean(&b);
    // Turn a single-page value into a chain whose only chunk links to itself.
    let rep = corrupt_a_long_value(&b, FindingKind::LvalCycle, |b, o, target| {
        let len = u32_at(b, o) & 0x00FF_FFFF;
        put_u32(b, o, len);
        let (s, _) = row_range(b, target >> 8, (target & 0xFF) as u16);
        put_u32(b, s, target);
    });
    assert!(
        rep.findings.iter().all(|f| f.severity == E),
        "{:#?}",
        rep.findings
    );
}

/// A chain row on a page with other live rows is a Warning, not an Error:
/// the source may carry it (an older writer packed chain tails), a save
/// that leaves its table alone inherits it, and the gate still refuses a
/// new one.
#[test]
fn lval_chain_page_shared_is_an_inheritable_warning() {
    let b = load(OVERFLOW);
    assert_clean(&b);
    // Turn a single-page value into a one-row chain on its (shared) page.
    let rep = corrupt_a_long_value(&b, FindingKind::LvalChainPageShared, |b, o, target| {
        let len = u32_at(b, o) & 0x00FF_FFFF;
        put_u32(b, o, len.saturating_sub(4));
        let (s, _) = row_range(b, target >> 8, (target & 0xFF) as u16);
        put_u32(b, s, 0);
    });
    let shared: Vec<_> = rep
        .findings
        .iter()
        .filter(|f| f.kind == FindingKind::LvalChainPageShared)
        .collect();
    assert!(
        shared.iter().all(|f| f.severity == Severity::Warning),
        "{shared:#?}"
    );
    assert!(
        rep.findings.iter().all(|f| f.severity != E),
        "{:#?}",
        rep.findings
    );
    let none = BTreeSet::new();
    assert!(
        gate(&rep, &rep, &none, &BTreeSet::new()).is_ok(),
        "inherited"
    );
    let clean = run(&b);
    assert!(
        gate(&rep, &clean, &none, &BTreeSet::new()).is_err(),
        "a new one is refused"
    );
}

#[test]
fn page_with_two_owners() {
    let mut b = load(DELETED);
    let rep = assert_clean(&b);
    let page = data_pages(&b, &rep, "Table")[0];
    // Add the page to the owned map of MSysACEs.
    let tdef = tdef_page(&b, &rep, "MSysACEs") as usize;
    let map = u32_at(&b, tdef * PS + 55);
    let (s, e) = row_range(&b, map >> 8, (map & 0xFF) as u16);
    assert_eq!(b[s], 0, "inline owned map");
    let bit = (page - u32_at(&b, s + 1)) as usize;
    assert!(s + 5 + bit / 8 < e, "the page is inside the map");
    b[s + 5 + bit / 8] |= 1 << (bit % 8);
    let rep = run(&b);
    assert!(
        rep.findings
            .iter()
            .any(|f| f.severity == E && f.kind == FindingKind::PageDoubleOwner),
        "{:#?}",
        rep.findings
    );
}

#[test]
fn file_truncated_off_a_page_boundary() {
    let mut b = load(DELETED);
    assert_clean(&b);
    b.truncate(b.len() - 100);
    let rep = run(&b);
    assert!(
        rep.findings
            .iter()
            .any(|f| f.severity == E && f.kind == FindingKind::FileSizeNotPageMultiple),
        "{:#?}",
        rep.findings
    );
}

fn page0_of(name: &str) -> (Vec<u8>, DbHeader) {
    let mut r = reader(load(name));
    (r.read_page_copy(0).expect("page 0"), r.header().clone())
}

#[test]
fn page0_signature_and_version() {
    let (page0, open) = page0_of(DELETED);
    let (findings, eligible) = check_page0(&page0, &open);
    assert!(findings.is_empty() && eligible);

    let mut bad = page0.clone();
    bad[db_header::SIGNATURE] ^= 0xFF;
    let (findings, eligible) = check_page0(&bad, &open);
    assert!(!eligible);
    assert_eq!(
        findings
            .iter()
            .map(|f| (f.severity, f.kind))
            .collect::<Vec<_>>(),
        [(E, FindingKind::Page0Signature)]
    );

    let mut bad = page0.clone();
    bad[db_header::VERSION] = 0x02;
    let (findings, eligible) = check_page0(&bad, &open);
    assert!(!eligible);
    assert_eq!(
        findings
            .iter()
            .map(|f| (f.severity, f.kind))
            .collect::<Vec<_>>(),
        [(E, FindingKind::Page0Version)]
    );
}

#[test]
fn catalog_row_the_lenient_reader_would_drop() {
    let mut b = load(DELETED);
    let rep = assert_clean(&b);
    let mut r = reader(b.clone());
    let def = crate::table::read_table_def(&mut r, "MSysObjects", 2).unwrap();
    let ty = def.columns.iter().find(|c| c.name == "Type").unwrap();
    assert!(ty.is_fixed);
    // A row that is no table, so the corruption leaves every page owned.
    let (page, row) = data_pages(&b, &rep, "MSysObjects")
        .into_iter()
        .flat_map(|p| (0..row_count(&b, p)).map(move |r| (p, r)))
        .find(|&(p, r)| {
            let (s, _) = row_range(&b, p, r);
            raw_slot(&b, p, r) & 0xC000 == 0
                && !matches!(u16_at(&b, s + 2 + usize::from(ty.fixed_offset)), 1 | 4 | 6)
        })
        .expect("a row that is no table");
    let (s, _) = row_range(&b, page, row);
    put_u16(&mut b, s + 2 + usize::from(ty.fixed_offset), 0x7777);
    assert_kinds(&run(&b), &[(E, FindingKind::CatalogRowUndecodable)]);
}

#[test]
fn catalog_table_page_outside_the_file() {
    let mut b = load(DELETED);
    let rep = assert_clean(&b);
    let mut r = reader(b.clone());
    let def = crate::table::read_table_def(&mut r, "MSysObjects", 2).unwrap();
    let col = |n: &str| {
        def.columns
            .iter()
            .find(|c| c.name == n)
            .unwrap()
            .fixed_offset as usize
    };
    let (id, ty) = (col("Id"), col("Type"));
    let (page, row) = data_pages(&b, &rep, "MSysObjects")
        .into_iter()
        .flat_map(|p| (0..row_count(&b, p)).map(move |r| (p, r)))
        .find(|&(p, r)| {
            let (s, _) = row_range(&b, p, r);
            raw_slot(&b, p, r) & 0xC000 == 0 && u16_at(&b, s + 2 + ty) == 1
        })
        .expect("a table row");
    let (s, _) = row_range(&b, page, row);
    put_u32(&mut b, s + 2 + id, 0x00FF_FFF0);
    let rep = run(&b);
    assert!(
        rep.findings.iter().any(|f| f.severity == E),
        "{:#?}",
        rep.findings
    );
}

#[test]
fn global_map_bits_past_the_file_end_are_dropped() {
    // [inline][start 0][bits 0..16]: pages 1, 3 and 9 are free, but the
    // file has only 4 pages.
    let row = [0, 0, 0, 0, 0, 0b0000_1010, 0b0000_0010];
    let free = decode_global_map(&row, 4).unwrap();
    assert_eq!(free.into_iter().collect::<Vec<_>>(), [1, 3]);
}

#[test]
fn global_map_start_near_the_u32_limit() {
    // Start u32::MAX with bit 1 set: the page number wraps.
    let row = [0, 0xFF, 0xFF, 0xFF, 0xFF, 0b0000_0010];
    assert!(decode_global_map(&row, 100).is_err());
    // The same in a real file: the Error makes the file not save-eligible.
    let mut b = load(DELETED);
    assert_clean(&b);
    let (s, _) = row_range(&b, 1, 0);
    put_u32(&mut b, s + 1, 0xFFFF_FFF0);
    let rep = run(&b);
    assert_kinds(&rep, &[(E, FindingKind::UsageMapInvalid)]);
    assert!(!rep.save_eligible);
}

/// Page numbers of the type-0x09 pages of `b`.
fn type9_pages(b: &[u8]) -> Vec<u32> {
    (0..(b.len() / PS) as u32)
        .filter(|&p| b[p as usize * PS] == 9)
        .collect()
}

#[test]
fn type_9_is_known_only_with_byte_1_set() {
    let mut b = load(OVERFLOW);
    assert_clean(&b);
    let page = type9_pages(&b)[0] as usize;
    b[page * PS + 1] = 0x02;
    assert_kinds(
        &run(&b),
        &[(Severity::Unchecked, FindingKind::UnknownPageType)],
    );
}

/// A source that claims `len` bytes but holds only `head`; the rest reads as
/// zeros.
struct Sparse {
    head: Vec<u8>,
    len: u64,
    pos: u64,
}

impl std::io::Read for Sparse {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = buf.len().min(self.len.saturating_sub(self.pos) as usize);
        for (i, out) in buf[..n].iter_mut().enumerate() {
            *out = self.head.get(self.pos as usize + i).copied().unwrap_or(0);
        }
        self.pos += n as u64;
        Ok(n)
    }
}

impl std::io::Seek for Sparse {
    fn seek(&mut self, from: std::io::SeekFrom) -> std::io::Result<u64> {
        self.pos = match from {
            std::io::SeekFrom::Start(n) => n,
            std::io::SeekFrom::End(d) => self.len.saturating_add_signed(d),
            std::io::SeekFrom::Current(d) => self.pos.saturating_add_signed(d),
        };
        Ok(self.pos)
    }
}

#[test]
fn file_over_2_gib_is_refused_before_anything_is_sized_by_it() {
    let head = load(DELETED);
    let len = (1u64 << 31) + 4096;
    let mut r = PageReader::open_reader(Sparse { head, len, pos: 0 }).expect("open");
    let rep = strip(fsck(&mut r).expect("fsck"));
    assert_kinds(&rep, &[(E, FindingKind::FileTooLarge)]);
    assert!(!rep.save_eligible);
}

/// What the lenient reader makes of the file, structure only: the object
/// types and where the tables live, and for each table its column count, its data pages
/// and how many rows it reads. Names, flags and cell values are left out on
/// purpose: a flipped byte in one of them is another legal value.
fn lenient_shape(bytes: &[u8]) -> Result<String, String> {
    let mut r = PageReader::open_reader(Cursor::new(bytes.to_vec())).map_err(|e| e.to_string())?;
    let catalog = crate::catalog::read_catalog(&mut r).map_err(|e| e.to_string())?;
    let mut out = String::new();
    for e in &catalog {
        out.push_str(&format!("{:?};", e.object_type));
        if e.object_type != crate::format::ObjectType::Table {
            continue;
        }
        out.push_str(&format!("{};", e.table_page));
        let def = crate::table::read_table_def(&mut r, &e.name, e.table_page)
            .map_err(|e| e.to_string())?;
        let rows = crate::data::read_table_rows(&mut r, &def).map_err(|e| e.to_string())?;
        out.push_str(&format!(
            "{} {:?} rows={};",
            def.columns.len(),
            def.data_pages,
            rows.rows.len()
        ));
    }
    Ok(out)
}

fn flips() -> usize {
    std::env::var("FSCK_FLIPS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(2000)
}

#[test]
fn flip_sweep() {
    let original = load("V2000/bigIndexTestV2000.mdb");
    assert_clean(&original);
    let shape = lenient_shape(&original).expect("the fixture reads");
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let (mut flagged, mut same) = (0, 0);
    for _ in 0..flips() {
        let pos = (next() % original.len() as u64) as usize;
        let mask = (next() % 255) as u8 + 1;
        let mut b = original.clone();
        b[pos] ^= mask;
        let clean = match PageReader::open_reader(Cursor::new(b.clone())) {
            Ok(mut r) => fsck(&mut r).is_ok_and(|rep| strip(rep).findings.is_empty()),
            Err(_) => false,
        };
        if !clean {
            flagged += 1;
        } else {
            same += 1;
            assert_eq!(
                lenient_shape(&b).as_deref(),
                Ok(shape.as_str()),
                "byte {pos} ^ {mask:#x} leaves the report clean but changes what is read"
            );
        }
    }
    println!("flip sweep: {flagged} flagged, {same} unobservable");
}

fn finding(severity: Severity, kind: FindingKind, object: Option<&str>, page: u32) -> Finding {
    Finding {
        severity,
        kind,
        object: object.map(str::to_string),
        page: Some(page),
        index: None,
        detail: String::new(),
    }
}

fn report(findings: Vec<Finding>, pages: &[(&str, &[u32])]) -> FsckReport {
    FsckReport {
        findings,
        stats: FsckStats::default(),
        save_eligible: true,
        object_pages: pages
            .iter()
            .map(|(o, ps)| (o.to_string(), ps.iter().copied().collect()))
            .collect::<BTreeMap<_, _>>(),
        index_scopes: BTreeMap::new(),
    }
}

#[test]
fn gate_cases() {
    let leak = finding(Severity::Warning, FindingKind::PageLeak, Some("T"), 9);
    let pages: &[(&str, &[u32])] = &[("T", &[3, 9]), ("U", &[5])];
    let source = report(vec![leak.clone()], pages);
    let none = BTreeSet::new();
    let touched = |p: u32| BTreeSet::from([p]);

    // An inherited Warning on an untouched object passes.
    assert!(gate(
        &report(vec![leak.clone()], pages),
        &source,
        &none,
        &BTreeSet::new()
    )
    .is_ok());
    assert!(gate(
        &report(vec![leak.clone()], pages),
        &source,
        &touched(5),
        &BTreeSet::new()
    )
    .is_ok());
    // A clean output passes.
    assert!(gate(
        &report(vec![], pages),
        &source,
        &touched(3),
        &BTreeSet::new()
    )
    .is_ok());

    // Inherited, but the object has a touched page.
    assert!(gate(
        &report(vec![leak.clone()], pages),
        &source,
        &touched(3),
        &BTreeSet::new()
    )
    .is_err());
    // A new Warning, a new Unchecked, an Error.
    let new_warning = finding(Severity::Warning, FindingKind::PageLeak, Some("T"), 11);
    assert!(gate(
        &report(vec![new_warning], pages),
        &source,
        &none,
        &BTreeSet::new()
    )
    .is_err());
    let unchecked = finding(
        Severity::Unchecked,
        FindingKind::TableRowsUnchecked,
        Some("U"),
        5,
    );
    assert!(gate(
        &report(vec![unchecked.clone()], pages),
        &source,
        &none,
        &BTreeSet::new()
    )
    .is_err());
    let error = finding(Severity::Error, FindingKind::RowDecode, Some("T"), 3);
    assert!(gate(
        &report(vec![error.clone()], pages),
        &report(vec![error], pages),
        &none,
        &BTreeSet::new()
    )
    .is_err());

    // An output that is not save-eligible fails even when clean.
    let mut ineligible = report(vec![], pages);
    ineligible.save_eligible = false;
    let refused = gate(&ineligible, &source, &none, &BTreeSet::new()).unwrap_err();
    assert_eq!(refused[0].kind, FindingKind::NotSaveEligible);

    // An inherited Unchecked is also refused when the source is not clean in
    // the same way: it needs the same finding, not the same kind.
    let other = finding(
        Severity::Unchecked,
        FindingKind::TableRowsUnchecked,
        Some("U"),
        6,
    );
    assert!(gate(
        &report(vec![unchecked], pages),
        &report(vec![other], pages),
        &none,
        &BTreeSet::new()
    )
    .is_err());
}

fn objectless(severity: Severity, kind: FindingKind, page: Option<u32>) -> Finding {
    Finding {
        severity,
        kind,
        object: None,
        page,
        index: None,
        detail: String::new(),
    }
}

#[test]
fn gate_leak_passes_when_page_untouched() {
    let pages: &[(&str, &[u32])] = &[("T", &[3])];
    let leak = objectless(Severity::Warning, FindingKind::PageLeak, Some(12));
    let rep = report(vec![leak], pages);
    let touched = |p: u32| BTreeSet::from([p]);
    assert!(gate(&rep, &rep, &BTreeSet::new(), &BTreeSet::new()).is_ok());
    // Other pages, an object's pages included, may be touched.
    assert!(gate(&rep, &rep, &touched(3), &BTreeSet::new()).is_ok());
    assert!(gate(&rep, &rep, &touched(13), &BTreeSet::new()).is_ok());
}

#[test]
fn gate_leak_refused_when_page_touched() {
    let pages: &[(&str, &[u32])] = &[("T", &[3])];
    let leak = objectless(Severity::Warning, FindingKind::PageLeak, Some(12));
    let rep = report(vec![leak.clone()], pages);
    // Even a write of identical bytes counts: the gate sees only the page set.
    let refused = gate(&rep, &rep, &BTreeSet::from([12]), &BTreeSet::new()).unwrap_err();
    assert_eq!(refused, std::slice::from_ref(&leak));
    // A leak the source did not have, on an untouched page.
    let clean = report(vec![], pages);
    assert_eq!(
        gate(&rep, &clean, &BTreeSet::new(), &BTreeSet::new()).unwrap_err(),
        std::slice::from_ref(&leak)
    );
}

#[test]
fn gate_objectless_non_leak_refused() {
    let pages: &[(&str, &[u32])] = &[("T", &[3])];
    let none = BTreeSet::new();
    for f in [
        // Not a PageLeak.
        objectless(Severity::Warning, FindingKind::RowCountMismatch, Some(12)),
        objectless(Severity::Warning, FindingKind::UnknownPageType, Some(12)),
        // A PageLeak that is not a Warning.
        objectless(Severity::Unchecked, FindingKind::PageLeak, Some(12)),
        objectless(Severity::Error, FindingKind::PageLeak, Some(12)),
        // A PageLeak with no page.
        objectless(Severity::Warning, FindingKind::PageLeak, None),
    ] {
        let rep = report(vec![f.clone()], pages);
        assert_eq!(gate(&rep, &rep, &none, &BTreeSet::new()).unwrap_err(), [f]);
    }
}
