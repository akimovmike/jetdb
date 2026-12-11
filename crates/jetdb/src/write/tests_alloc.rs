//! Teeth for the allocator and the usage-map writers: the pure map edits,
//! then appends on corpus files, each checked by fsck and the gate and by
//! injecting a write fault at every step.

use std::collections::BTreeSet;

use super::super::fsck::gate;
use super::super::pages::{parse_data_page, Pages};
use super::super::tests::{load, u32_at};
use super::super::{fsck, tdef_raw, umap, FsckReport, Severity, WriteError};
use super::{serialize, WriteSession};
use crate::file::FileError;

const PS: usize = 4096;

// -- pure map edits ----------------------------------------------------------

/// An inline row `[0][start][len bytes of bitmap]`, all bits clear.
fn inline_row(start: u32, len: usize) -> Vec<u8> {
    let mut row = vec![0u8; 5 + len];
    row[1..5].copy_from_slice(&start.to_le_bytes());
    row
}

#[test]
fn inline_set_in_range() {
    let mut row = inline_row(8, 8);
    assert!(umap::inline_set(&mut row, 8, true));
    assert!(umap::inline_set(&mut row, 8 + 9, true));
    assert!(umap::inline_set(&mut row, 8 + 63, true));
    assert_eq!(row[5], 0b01);
    assert_eq!(row[6], 0b10);
    assert_eq!(row[12], 0b1000_0000);
    assert_eq!(row[5..].iter().map(|b| b.count_ones()).sum::<u32>(), 3);
    assert!(umap::inline_set(&mut row, 8 + 9, false));
    assert_eq!(row[6], 0);
    // Outside the range: refused, and the row does not change.
    let same = row.clone();
    assert!(!umap::inline_set(&mut row, 7, true));
    assert!(!umap::inline_set(&mut row, 8 + 64, true));
    assert!(!umap::inline_set(&mut inline_row(0, 0), 0, true));
    assert!(row == same);
}

#[test]
fn inline_out_of_range_promotes() {
    // A map with pages, and an empty one (a row of 5 bytes: no bitmap at all).
    for len in [64, 0] {
        let mut row = inline_row(0, len);
        let pages: BTreeSet<u32> = if len == 0 {
            [].into()
        } else {
            [3, 100, 500].into()
        };
        for &p in &pages {
            assert!(umap::inline_set(&mut row, p, true));
        }
        let before = row.len();
        assert!(!umap::inline_set(&mut row, 8 * len as u32, true));
        assert_eq!(umap::inline_pages(&row).unwrap(), pages);
        umap::promote_to_reference(&mut row, &pages).unwrap();
        assert_eq!(row.len(), before);
        assert_eq!(row[0], 1);
        assert!(row[1..].iter().all(|&b| b == 0));
    }
    // A length that is no whole number of pointers cannot become a reference map.
    let mut odd = inline_row(0, 6);
    assert!(matches!(
        umap::promote_to_reference(&mut odd, &BTreeSet::new()),
        Err(WriteError::Unsupported(_))
    ));
    // Pointers that cannot reach the highest page.
    let mut short = inline_row(0, 4);
    assert!(matches!(
        umap::promote_to_reference(&mut short, &[2 * 32_736].into()),
        Err(WriteError::Unsupported(_))
    ));
    assert!(umap::promote_to_reference(&mut short, &[2 * 32_736 - 1].into()).is_ok());
}

#[test]
fn promote_keeps_row_length_and_pages() {
    let mut row = inline_row(16, 64);
    let pages: BTreeSet<u32> = [16, 17, 100, 527].into();
    for &p in &pages {
        assert!(umap::inline_set(&mut row, p, true));
    }
    let len = row.len();
    let old = umap::inline_pages(&row).unwrap();
    assert_eq!(old, pages);
    umap::promote_to_reference(&mut row, &old).unwrap();
    assert_eq!(row.len(), len);
    // Re-adding through the reference path puts every page in slot 0.
    let mut map = umap::new_map_page();
    assert_eq!(&map[..4], [5, 1, 0, 0]);
    for &p in &old {
        assert_eq!(umap::reference_slot(&row, p).unwrap(), (0, 0));
        umap::map_page_set(&mut map, p);
    }
    umap::set_pointer(&mut row, 0, 77);
    assert_eq!(umap::reference_slot(&row, 5).unwrap(), (0, 77));
    let set: BTreeSet<u32> = (0..8 * 4092u32)
        .filter(|&p| map[4 + p as usize / 8] & (1 << (p % 8)) != 0)
        .collect();
    assert_eq!(set, pages);
    // The slot past the last pointer is refused.
    let slots = (len as u32 - 1) / 4;
    assert!(umap::reference_slot(&row, slots * 32_736).is_err());
    assert_eq!(umap::reference_slot(&row, 32_736).unwrap(), (1, 0));
}

/// A data page of `rows` (row 0 at the end of the page, each next one below),
/// with a 4-byte owner and a free-space field matching the slots.
fn data_page(rows: &[Vec<u8>]) -> Vec<u8> {
    let mut page = vec![0u8; PS];
    page[0] = 1;
    page[1] = 1;
    page[4..8].copy_from_slice(&1u32.to_le_bytes());
    page[12..14].copy_from_slice(&(rows.len() as u16).to_le_bytes());
    let mut at = PS;
    for (i, r) in rows.iter().enumerate() {
        at -= r.len();
        page[at..at + r.len()].copy_from_slice(r);
        page[14 + 2 * i..16 + 2 * i].copy_from_slice(&(at as u16).to_le_bytes());
    }
    let free = at - (14 + 2 * rows.len());
    page[2..4].copy_from_slice(&(free as u16).to_le_bytes());
    page
}

/// The global row of `cov` pages with every bit free, a distinctive second
/// row and a filler row of `filler` bytes (none when 0).
fn page_one(cov: usize, filler: usize) -> (Vec<u8>, Vec<Vec<u8>>) {
    let mut global = inline_row(0, cov / 8);
    global[5..].fill(0xFF);
    let row1: Vec<u8> = (0..69u8).map(|b| b.wrapping_mul(7) | 1).collect();
    let mut rows = vec![global, row1];
    if filler > 0 {
        rows.push((0..filler).map(|b| (b % 251) as u8 ^ 0x5A).collect());
    }
    (data_page(&rows), rows)
}

fn slot_starts(page: &[u8]) -> Vec<usize> {
    parse_data_page(page)
        .slots
        .iter()
        .map(|s| s.start)
        .collect()
}

#[test]
fn global_clear_in_range() {
    let (mut page, _) = page_one(512, 0);
    let before = page.clone();
    umap::grow_global(&mut page, 100).unwrap();
    // Only the bit changed: no growth.
    let at = slot_starts(&before)[0] + 5 + 12;
    assert_eq!(page[at], !(1u8 << 4));
    page[at] = 0xFF;
    assert!(page == before);
}

#[test]
fn global_grow_repacks_page_one() {
    let (page, rows) = page_one(512, 100);
    let mut grown = page.clone();
    // 512 pages covered; page 600 needs 608: 12 more bytes.
    umap::grow_global(&mut grown, 600).unwrap();
    let k = 12;
    let (old, new) = (parse_data_page(&page), parse_data_page(&grown));
    assert!(new.defects.is_empty(), "{:?}", new.defects);
    assert_eq!(usize::from(new.free), usize::from(old.free) - k);
    assert_eq!(new.computed_free, Some(usize::from(new.free)));
    assert_eq!(new.slots.len(), 3);
    for (o, n) in old.slots.iter().zip(&new.slots) {
        assert_eq!(n.start, o.start - k);
        assert_eq!(n.flags, 0);
    }
    for (i, row) in rows.iter().enumerate().skip(1) {
        let s = new.slots[i];
        assert!(&grown[s.start..s.end] == row.as_slice(), "row {i} bytes");
    }
    let s = new.slots[0];
    let row0 = &grown[s.start..s.end];
    assert_eq!(row0.len(), rows[0].len() + k);
    assert_eq!(&row0[..rows[0].len()], &rows[0][..]);
    // The new bitmap is free except for page 600, which is bit 88 of it.
    let mut want = vec![0xFFu8; k];
    want[(600 - 512) / 8] &= !(1 << (600 % 8));
    assert_eq!(&row0[rows[0].len()..], &want[..]);
    assert_eq!(&grown[..2], &page[..2]);
    assert_eq!(&grown[4..14], &page[4..14]);
    // Growth to exactly the end of the new coverage, and one page past it.
    for (n, extra) in [(639u32, 16usize), (640, 20), (512, 4)] {
        let mut g = page.clone();
        umap::grow_global(&mut g, n).unwrap();
        let s = parse_data_page(&g).slots[0];
        assert_eq!(s.end - s.start, rows[0].len() + extra, "page {n}");
        let cov = (n + 1).next_multiple_of(32);
        let want: BTreeSet<u32> = (0..cov).filter(|&p| p != n).collect();
        assert_eq!(
            umap::inline_pages(&g[s.start..s.end]).unwrap(),
            want,
            "page {n}"
        );
    }
}

#[test]
fn global_growth_refused_when_page1_full() {
    // Growing to page 64 of a 64-page map needs 4 bytes (coverage 96).
    let k = 4;
    let (page, _) = page_one(64, 0);
    let spare = usize::from(parse_data_page(&page).free);
    // Fill page 1 to exactly k + 64 free bytes: allowed; one fewer: refused.
    let fill = |free: usize| {
        let rows = parse_data_page(&page);
        let mut rows: Vec<Vec<u8>> = rows
            .slots
            .iter()
            .map(|s| page[s.start..s.end].to_vec())
            .collect();
        // A new row costs its bytes and a 2-byte slot.
        rows.push(vec![0x33; spare - free - 2]);
        data_page(&rows)
    };
    let mut ok = fill(k + 64);
    umap::grow_global(&mut ok, 64).unwrap();
    assert_eq!(usize::from(parse_data_page(&ok).free), 64);
    let mut full = fill(k + 63);
    let same = full.clone();
    match umap::grow_global(&mut full, 64) {
        Err(WriteError::Unsupported(m)) => assert!(m.contains("reserve"), "{m}"),
        other => panic!("expected Unsupported, got {other:?}"),
    }
    assert!(full == same);
}

#[test]
fn global_growth_refuses_unsound_page_one() {
    let (page, _) = page_one(64, 0);
    let refuse = |mut p: Vec<u8>, what: &str| {
        let same = p.clone();
        assert!(
            matches!(
                umap::grow_global(&mut p, 64),
                Err(WriteError::Unsupported(_))
            ),
            "{what}"
        );
        assert!(p == same, "{what}: page changed");
    };
    let starts = slot_starts(&page);
    // A flagged slot (any, not only row 0), and a broken one.
    for flag in [0x4000u16, 0x8000, 0xC000] {
        let mut p = page.clone();
        p[16..18].copy_from_slice(&(starts[1] as u16 | flag).to_le_bytes());
        refuse(p, "flagged row 1");
    }
    let mut p = page.clone();
    p[14..16].copy_from_slice(&(starts[0] as u16 | 0x4000).to_le_bytes());
    refuse(p, "flagged row 0");
    let mut p = page.clone();
    p[16..18].copy_from_slice(&(starts[1] as u16 | 0x2000).to_le_bytes());
    refuse(p, "reserved bit");
    // The free-space field disagrees with the slots.
    let mut p = page.clone();
    p[2] ^= 1;
    refuse(p, "free field");
    // Not an inline map, or a start other than 0.
    let mut p = page.clone();
    p[starts[0]] = 1;
    refuse(p, "reference map");
    let mut p = page.clone();
    p[starts[0] + 1] = 8;
    refuse(p, "start 8");
    let mut p = page.clone();
    p[0] = 5;
    refuse(p, "not a data page");
}

// -- helpers -----------------------------------------------------------------

fn open(name: &str) -> WriteSession {
    WriteSession::from_bytes(load(name)).unwrap_or_else(|e| panic!("{name}: {e}"))
}

pub(super) fn state(s: &mut WriteSession) -> (Vec<u8>, BTreeSet<u32>, u32) {
    (
        serialize(&mut s.reader, 0).unwrap(),
        s.reader.dirty_pages(),
        s.reader.page_count(),
    )
}

/// `(tdef page, owned map pg_row, free-space map pg_row)` of `table`.
fn table_maps(s: &mut WriteSession, table: &str) -> (u32, u32, u32) {
    let cat = crate::catalog::read_catalog(&mut s.reader).unwrap();
    let tdef = crate::catalog::find_table(&cat, table).unwrap().table_page;
    let raw = tdef_raw::parse(&mut Pages::new(&mut s.reader), tdef).unwrap();
    (tdef, raw.owned_map, raw.free_map)
}

fn map_row(s: &mut WriteSession, pg_row: u32) -> Vec<u8> {
    let page = s.reader.read_page_copy(pg_row >> 8).unwrap();
    let (a, b) = umap::row_span(&page, (pg_row & 0xFF) as usize).unwrap();
    page[a..b].to_vec()
}

fn map_pages(s: &mut WriteSession, pg_row: u32) -> BTreeSet<u32> {
    umap::decode(&mut Pages::new(&mut s.reader), pg_row)
        .unwrap()
        .pages
}

/// Selection assertion: nothing that shares a map host page with `table`, the
/// table included, carries a finding in the source, so the gate may pass an
/// output that touches the host pages.
fn assert_clean_hosts(s: &WriteSession, table: &str, maps: &[u32]) {
    let hosts: BTreeSet<u32> = maps.iter().filter(|&&m| m != 0).map(|m| m >> 8).collect();
    let rep = &s.source_report;
    let sharing: Vec<&String> = rep
        .object_pages
        .iter()
        .filter(|(_, p)| hosts.iter().any(|h| p.contains(h)))
        .map(|(o, _)| o)
        .collect();
    assert!(sharing.iter().any(|o| *o == table), "{table} hosts no map");
    for o in sharing {
        assert!(
            !rep.findings.iter().any(|f| f.object.as_deref() == Some(o)),
            "{o} shares a map host page with {table} and has a finding"
        );
    }
    assert!(rep.findings.iter().all(|f| f.object.is_some()));
}

/// fsck of the serialized session: no `Error`, save-eligible.
pub(super) fn check(s: &mut WriteSession) -> FsckReport {
    let bytes = serialize(&mut s.reader, 0).unwrap();
    let rep = fsck(&mut super::super::tests::reader(bytes)).unwrap();
    let errors: Vec<_> = rep
        .findings
        .iter()
        .filter(|f| f.severity == Severity::Error)
        .collect();
    assert!(errors.is_empty(), "{errors:#?}");
    assert!(rep.save_eligible);
    rep
}

/// `check` and the gate against the source.
pub(super) fn check_gate(s: &mut WriteSession) {
    let rep = check(s);
    if let Err(f) = gate(
        &rep,
        &s.source_report,
        &s.reader.dirty_pages(),
        &BTreeSet::new(),
    ) {
        panic!("gate refused: {f:#?}");
    }
}

/// The output has no finding the source did not have.
fn assert_findings_inherited(s: &mut WriteSession) {
    let rep = check(s);
    for f in &rep.findings {
        assert!(s.source_report.findings.contains(f), "new finding {f:?}");
    }
}

/// Run `op` with a write fault injected at step 0, 1, 2, ... until it
/// succeeds; every failure must leave the session byte-for-byte as it was.
/// Gives the result and the number of steps `op` needs.
pub(super) fn fault_everywhere<T>(
    s: &mut WriteSession,
    mut op: impl FnMut(&mut WriteSession) -> Result<T, WriteError>,
) -> (T, u32) {
    let before = state(s);
    for k in 0..100_000 {
        s.reader.fail_writes_after(Some(k));
        let r = op(s);
        s.reader.fail_writes_after(None);
        match r {
            Ok(v) => return (v, k),
            Err(WriteError::File(FileError::Io(e))) => {
                assert!(e.to_string().contains("injected"), "{e}");
                assert!(!s.reader.in_scope(), "step {k}: scope left open");
                assert!(state(s) == before, "step {k}: state changed");
            }
            Err(e) => panic!("step {k}: {e}"),
        }
    }
    panic!("never succeeded");
}

// -- appends on corpus files -------------------------------------------------

#[test]
fn append_empty_data_page_clean() {
    for (file, table) in [
        ("V2000/testPromotionV2000.mdb", "jobDB1"),
        ("V2007/testV2007.accdb", "Table3"),
        ("V2010/compIndexTestV2010.accdb", "Table1"),
    ] {
        let mut s = open(file);
        let (tdef, owned, free) = table_maps(&mut s, table);
        assert!(free != 0, "{file}: the table has no free-space map");
        assert_clean_hosts(&s, table, &[owned, free]);
        let count = s.reader.page_count();
        let owned_before = map_pages(&mut s, owned);
        let free_before = map_pages(&mut s, free);

        let n = s.append_empty_data_page(table).unwrap();

        assert_eq!(n, count, "{file}");
        assert_eq!(s.reader.page_count(), count + 1);
        // fsck first: a missing global clear is `OwnedPageFree`, a missing
        // owned-map add a `PageLeak` that the gate refuses.
        check_gate(&mut s);
        let page = s.reader.read_page_copy(n).unwrap();
        assert_eq!(&page[..4], [1, 1, (PS - 14) as u8, ((PS - 14) >> 8) as u8]);
        assert_eq!(u32_at(&page, 4), tdef);
        assert!(page[8..].iter().all(|&b| b == 0));
        // The new page is in the owned map and in the free-space map: fsck only
        // checks free ⊆ owned, so the free bit is asserted here.
        let mut want = owned_before;
        want.insert(n);
        assert!(map_pages(&mut s, owned) == want, "{file}: owned map");
        let mut want = free_before;
        want.insert(n);
        assert!(map_pages(&mut s, free) == want, "{file}: free-space map");
        let dirty: BTreeSet<u32> = [1, owned >> 8, free >> 8, n].into();
        assert_eq!(s.reader.dirty_pages(), dirty, "{file}");
    }
}

#[test]
fn append_promotes_owned_map() {
    // Tables whose inline maps start far from the end of the file, so the new
    // page is out of their range.
    for (file, table) in [
        ("V2000/controlPropertyTestV2000.mdb", "tblGenExport"),
        ("V2007/propertyIdTestV2007.accdb", "tblGenExport"),
        ("V2010/macroGeneratedTestV2010.accdb", "tblAudit"),
    ] {
        let mut s = open(file);
        let (_, owned, free) = table_maps(&mut s, table);
        assert!(free != 0);
        assert_clean_hosts(&s, table, &[owned, free]);
        let n = s.reader.page_count();
        let rows = [owned, free].map(|m| {
            let row = map_row(&mut s, m);
            assert_eq!(row[0], 0, "{file}: inline before");
            row
        });
        let before = [owned, free].map(|m| map_pages(&mut s, m));
        // Fixture selection: the owned map cannot reach the new page.
        assert!(!umap::inline_set(&mut rows[0].clone(), n, true), "{file}");

        assert_eq!(s.append_empty_data_page(table).unwrap(), n);

        // The owned map is promoted first, so its bitmap page is n + 1; the
        // free-space map follows with n + 2 when it was promoted too.
        let mut next = n + 1;
        for (i, m) in [owned, free].into_iter().enumerate() {
            let row = map_row(&mut s, m);
            if umap::inline_set(&mut rows[i].clone(), n, true) {
                assert_eq!(row[0], 0, "{file}: map {i} stays inline");
            } else {
                assert_eq!(row[0], 1, "{file}: map {i} is a reference map");
                assert_eq!(row.len(), rows[i].len(), "{file}: same row length");
                assert_eq!(umap::reference_slot(&row, n).unwrap(), (0, next), "{file}");
                assert_eq!(s.reader.read_page_copy(next).unwrap()[0], 5);
                next += 1;
            }
            let mut want = before[i].clone();
            want.insert(n);
            assert!(map_pages(&mut s, m) == want, "{file}: map {i} pages");
        }
        assert_eq!(s.reader.page_count(), next);
        assert!(next >= n + 2, "{file}: the owned map got a bitmap page");
        check_gate(&mut s);
    }
}

/// The 2591-page file with its first append done: the global map covers 2592
/// pages and 2591 of them are used, so the next page is past the coverage.
fn at_coverage_edge() -> WriteSession {
    // 2591 pages and a global map that covers 2592: room for one more page.
    let mut s = open("V2007/testIndexCodesV2007.accdb");
    let (_, owned, free) = table_maps(&mut s, "MSysACEs");
    assert!(umap::inline_set(&mut map_row(&mut s, owned), 2591, true));
    assert!(umap::inline_set(&mut map_row(&mut s, free), 2591, true));
    assert_eq!(s.append_empty_data_page("MSysACEs").unwrap(), 2591);
    assert_findings_inherited(&mut s);
    assert_eq!(map_row(&mut s, 1 << 8).len(), 5 + 2592 / 8);
    s
}

#[test]
fn append_beyond_global_coverage_grows() {
    let mut s = at_coverage_edge();
    let first = s.reader.page_count();
    assert_eq!(first, 2592);
    let n = s.append_empty_data_page("MSysACEs").unwrap();
    assert_eq!(n, 2592);
    assert!(!s.reader.in_scope());
    assert!(s.reader.page_count() > 2592);
    // The page is allocated in the grown map: a set bit would be a free page.
    let global = map_row(&mut s, 1 << 8);
    assert_eq!(global.len(), 5 + 2624 / 8);
    assert!(!umap::inline_pages(&global).unwrap().contains(&n));
    let (_, owned, _) = table_maps(&mut s, "MSysACEs");
    assert!(map_pages(&mut s, owned).contains(&n));
    check_gate(&mut s);
}

/// Page 1 of the 2591-page file, parsed: its slots and the bytes of each row.
fn page_one_rows(s: &mut WriteSession) -> (Vec<u8>, Vec<(usize, Vec<u8>)>) {
    let page = s.reader.read_page_copy(1).unwrap();
    let rows = parse_data_page(&page)
        .slots
        .iter()
        .map(|r| (r.start, page[r.start..r.end].to_vec()))
        .collect();
    (page, rows)
}

#[test]
fn global_map_grows_like_access() {
    let mut s = open("V2007/testIndexCodesV2007.accdb");
    // Source facts the rest relies on (the VM-recorded layout).
    let (src_page, src_rows) = page_one_rows(&mut s);
    assert_eq!(s.reader.page_count(), 2591);
    assert_eq!(src_rows.len(), 2);
    assert_eq!(src_rows[0].1.len(), 5 + 2592 / 8);
    assert_eq!(u16::from_le_bytes([src_page[2], src_page[3]]), 3680);
    let mut s = at_coverage_edge();
    let (before, rows_before) = page_one_rows(&mut s);

    let n = s.append_empty_data_page("MSysACEs").unwrap();
    assert_eq!(n, 2592);
    let (after, rows_after) = page_one_rows(&mut s);

    // Coverage 2592 -> 2624: row 0 is 4 bytes longer.
    assert_eq!(rows_after[0].1.len(), rows_before[0].1.len() + 4);
    // Row 1 is byte-identical and only its offset moved; every offset is -4.
    assert!(rows_after[1].1 == rows_before[1].1);
    for (b, a) in rows_before.iter().zip(&rows_after) {
        assert_eq!(a.0, b.0 - 4);
    }
    assert_eq!(rows_after.len(), 2);
    assert_eq!(
        u16::from_le_bytes([after[2], after[3]]),
        u16::from_le_bytes([before[2], before[3]]) - 4
    );
    assert_eq!(&after[4..14], &before[4..14]);
    // The old bitmap is the prefix, except the bits of the appended pages;
    // the padding past the end of the file is free.
    let total = s.reader.page_count();
    let mut want = rows_before[0].1.clone();
    want.extend([0xFF; 4]);
    for p in 2592..total {
        want[5 + p as usize / 8] &= !(1 << (p % 8));
    }
    assert!(rows_after[0].1 == want, "global map bytes");
    let free: BTreeSet<u32> = umap::inline_pages(&rows_after[0].1).unwrap();
    assert!((total..2624).all(|p| free.contains(&p)));
    // The same through the save path: fsck and the gate.
    let mut out = Vec::new();
    s.save_to(&mut out).unwrap();
    let rep = fsck(&mut super::super::tests::reader(out)).unwrap();
    assert!(rep
        .findings
        .iter()
        .all(|f| s.source_report.findings.contains(f)));
}

#[test]
fn global_growth_fault_restores_state() {
    let mut s = at_coverage_edge();
    // Every step of the growing append fails once; each failure restores the
    // session byte for byte (checked inside `fault_everywhere`).
    let (n, steps) = fault_everywhere(&mut s, |s| s.append_empty_data_page("MSysACEs"));
    assert_eq!(n, 2592);
    assert!(steps >= 4, "{steps} steps");
    assert_eq!(map_row(&mut s, 1 << 8).len(), 5 + 2624 / 8);
    check_gate(&mut s);
}

/// Add a filler row to page 1 so that `free` bytes stay free.
fn fill_page_one(s: &mut WriteSession, free: usize) {
    let mut page = s.reader.read_page_copy(1).unwrap();
    let parsed = parse_data_page(&page);
    let rows = parsed.slots.len();
    let lowest = parsed.slots.iter().map(|r| r.start).min().unwrap();
    let have = usize::from(parsed.free);
    // The row costs its bytes and a slot.
    let len = have - free - 2;
    page[lowest - len..lowest].fill(0x33);
    page[14 + 2 * rows..16 + 2 * rows].copy_from_slice(&((lowest - len) as u16).to_le_bytes());
    page[12..14].copy_from_slice(&(rows as u16 + 1).to_le_bytes());
    page[2..4].copy_from_slice(&(free as u16).to_le_bytes());
    s.staged(|s| s.reader.write_page(1, page).map_err(Into::into))
        .unwrap();
}

#[test]
fn global_growth_refused_when_page1_full_in_session() {
    // The growth is 4 bytes; 64 more stay free.
    let mut s = at_coverage_edge();
    fill_page_one(&mut s, 4 + 63);
    let before = state(&mut s);
    match s.append_empty_data_page("MSysACEs") {
        Err(WriteError::Unsupported(m)) => assert!(m.contains("reserve"), "{m}"),
        other => panic!("expected Unsupported, got {other:?}"),
    }
    assert!(!s.reader.in_scope());
    assert!(state(&mut s) == before);
    assert_eq!(s.reader.page_count(), 2592);

    let mut s = at_coverage_edge();
    fill_page_one(&mut s, 4 + 64);
    assert_eq!(s.append_empty_data_page("MSysACEs").unwrap(), 2592);
    let page = s.reader.read_page_copy(1).unwrap();
    assert_eq!(parse_data_page(&page).free, 64);
    assert_eq!(parse_data_page(&page).computed_free, Some(64));
}

#[test]
fn map_row_on_page1_reread_after_growth() {
    // Row 1 of page 1 is an inline map of 512 pages. Adding page 2591 to it
    // promotes it to a reference map, whose bitmap page is page 2592: past
    // the coverage of the global map, so the page that holds the row is
    // repacked between the promotion and the pointer write.
    let mut s = open("V2007/testIndexCodesV2007.accdb");
    let map = (1 << 8) | 1;
    let (_, rows) = page_one_rows(&mut s);
    assert_eq!(rows[1].1[0], 0, "an inline map");
    let old = map_pages(&mut s, map);
    let mut content = vec![0u8; PS];
    content[0] = 4;
    let n = s.alloc_page(content, &[map]).unwrap();
    assert_eq!(n, 2591);
    assert_eq!(s.reader.page_count(), 2593);

    let global = map_row(&mut s, 1 << 8);
    assert_eq!(global.len(), 5 + 2624 / 8);
    let used = umap::inline_pages(&global).unwrap();
    assert!(!used.contains(&2591) && !used.contains(&2592));
    let row = map_row(&mut s, map);
    assert_eq!(row[0], 1);
    assert_eq!(row.len(), rows[1].1.len());
    assert_eq!(umap::reference_slot(&row, n).unwrap(), (0, 2592));
    let mut want = old;
    want.insert(n);
    assert!(map_pages(&mut s, map) == want);
    assert_eq!(s.reader.read_page_copy(2592).unwrap()[0], 5);
    // Both rows of page 1 are still where its slots say.
    let (page, after) = page_one_rows(&mut s);
    assert_eq!(after[0].1.len(), 5 + 2624 / 8);
    assert_eq!(after[1].0, rows[1].0 - 4);
    assert_eq!(parse_data_page(&page).computed_free, Some(3676));
}

#[test]
fn failed_nested_step_keeps_the_enclosing_one() {
    // An enclosing step that handles a failed inner allocation keeps its own
    // writes, and the failed one leaves nothing behind.
    let mut alone = open("V2007/testIndexCodesV2007.accdb");
    alone.append_empty_data_page("MSysACEs").unwrap();
    let mut s = open("V2007/testIndexCodesV2007.accdb");
    let first = s
        .staged(|s| {
            let first = s.append_empty_data_page("MSysACEs")?;
            // The second allocation fails at its second write.
            s.reader.fail_writes_after(Some(1));
            let inner = s.append_empty_data_page("MSysACEs");
            s.reader.fail_writes_after(None);
            assert!(matches!(inner, Err(WriteError::File(FileError::Io(_)))));
            assert!(s.reader.in_scope());
            Ok(first)
        })
        .unwrap();
    assert_eq!(first, 2591);
    assert!(!s.reader.in_scope());
    assert!(state(&mut s) == state(&mut alone));
    assert_findings_inherited(&mut s);
}

#[test]
fn alloc_fault_at_every_write_step_restores_state() {
    for (file, table, promotes) in [
        ("V2000/testPromotionV2000.mdb", "jobDB1", false),
        ("V2007/testV2007.accdb", "Table3", false),
        ("V2000/controlPropertyTestV2000.mdb", "tblGenExport", true),
    ] {
        let mut s = open(file);
        let (n, steps) = fault_everywhere(&mut s, |s| s.append_empty_data_page(table));
        assert_eq!(n, s.reader.page_count() - if promotes { 3 } else { 1 });
        // data page, global map, owned map, free map; a promotion adds a bitmap
        // page, its global bit, its pointer and a bit per page, twice.
        assert!(
            steps >= if promotes { 12 } else { 4 },
            "{file}: {steps} steps"
        );
        check_gate(&mut s);
    }
}

#[test]
fn second_alloc_fault_restores_dirty_state() {
    let mut s = open("V2000/testPromotionV2000.mdb");
    let first = s.append_empty_data_page("jobDB1").unwrap();
    let after_first = state(&mut s);
    // The second append rewrites pages the first one already put in the overlay.
    let (second, steps) = fault_everywhere(&mut s, |s| s.append_empty_data_page("jobDB1"));
    assert_eq!(second, first + 1);
    assert_eq!(steps, 4);
    assert!(state(&mut s) != after_first);
    check_gate(&mut s);
}

#[test]
fn append_into_existing_reference_free_map() {
    let mut s = open("V2007/testIndexCodesV2007.accdb");
    let (_, owned, free) = table_maps(&mut s, "MSysACEs");
    assert_clean_hosts(&s, "MSysACEs", &[owned, free]);
    let row = map_row(&mut s, free);
    assert_eq!(row[0], 1);
    let (_, bitmap) = umap::reference_slot(&row, 0).unwrap();
    assert!(bitmap != 0, "an existing bitmap page");
    let (n, _) = fault_everywhere(&mut s, |s| s.append_empty_data_page("MSysACEs"));
    // The pointer row is untouched; only the bitmap page got the bit.
    assert!(map_row(&mut s, free) == row);
    assert!(map_pages(&mut s, free).contains(&n));
    assert!(map_pages(&mut s, owned).contains(&n));
    let dirty: BTreeSet<u32> = [1, owned >> 8, bitmap, n].into();
    assert_eq!(s.reader.dirty_pages(), dirty);
    check_gate(&mut s);
}

#[test]
fn append_into_existing_reference_owned_map() {
    // The table carries findings of its own, so the gate refuses any touch of
    // it; the output must still hold no finding the source lacked.
    let mut s = open("V2010/binIdxTestV2010.accdb");
    let (_, owned, free) = table_maps(&mut s, "Test");
    let row = map_row(&mut s, owned);
    assert_eq!(row[0], 1);
    let (_, bitmap) = umap::reference_slot(&row, 0).unwrap();
    assert!(bitmap != 0, "an existing bitmap page");
    let (n, _) = fault_everywhere(&mut s, |s| s.append_empty_data_page("Test"));
    assert!(map_row(&mut s, owned) == row);
    assert!(map_pages(&mut s, owned).contains(&n));
    assert!(map_pages(&mut s, free).contains(&n));
    assert!(s.reader.dirty_pages().contains(&bitmap));
    assert_findings_inherited(&mut s);
}

#[test]
fn reference_map_slot_without_a_bitmap_page_gets_one() {
    // A page number 32 736 on lies in slot 1, which is still empty: the add
    // appends a bitmap page, clears its global bit, stores the pointer, then
    // sets the bit. Fault at each of those writes. The page does not exist, so
    // only the map bytes are checked, not fsck.
    let mut s = open("V2010/binIdxTestV2010.accdb");
    let (_, owned, _) = table_maps(&mut s, "Test");
    let before_row = map_row(&mut s, owned);
    let count = s.reader.page_count();
    let page = 32_736 + 5;
    let (_, steps) = fault_everywhere(&mut s, |s| s.staged(|s| s.reference_add(owned, page)));
    assert_eq!(steps, 4);
    let row = map_row(&mut s, owned);
    assert_eq!(umap::reference_slot(&row, page).unwrap(), (1, count));
    assert_eq!(
        umap::reference_slot(&row, 0).unwrap(),
        umap::reference_slot(&before_row, 0).unwrap()
    );
    let map = s.reader.read_page_copy(count).unwrap();
    assert_eq!(&map[..4], [5, 1, 0, 0]);
    assert_eq!(map[4], 1 << 5);
    assert_eq!(map[5..].iter().map(|b| b.count_ones()).sum::<u32>(), 0);
    // Its global bit is clear.
    let global = map_row(&mut s, 1 << 8);
    assert!(!umap::inline_pages(&global).unwrap().contains(&count));
}
