//! Teeth for the allocator and the usage-map writers: the pure map edits,
//! then appends on corpus files, each checked by fsck and the gate and by
//! injecting a write fault at every step.

use std::collections::BTreeSet;

use super::super::fsck::gate;
use super::super::pages::Pages;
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

#[test]
fn global_clear_in_range() {
    let mut row = inline_row(0, 64);
    row[5..].fill(0xFF);
    umap::global_clear(&mut row, 100).unwrap();
    assert_eq!(row[5 + 12], !(1u8 << 4));
    assert_eq!(row[5..].iter().map(|b| b.count_zeros()).sum::<u32>(), 1);
}

#[test]
fn global_out_of_range_refused() {
    let mut row = inline_row(0, 64);
    row[5..].fill(0xFF);
    let same = row.clone();
    match umap::global_clear(&mut row, 512) {
        Err(WriteError::Unsupported(m)) => assert!(m.contains("global usage map growth"), "{m}"),
        other => panic!("expected Unsupported, got {other:?}"),
    }
    assert!(row == same);
}

// -- helpers -----------------------------------------------------------------

fn open(name: &str) -> WriteSession {
    WriteSession::from_bytes(load(name)).unwrap_or_else(|e| panic!("{name}: {e}"))
}

fn state(s: &mut WriteSession) -> (Vec<u8>, BTreeSet<u32>, u32) {
    (
        serialize(&mut s.reader).unwrap(),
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
fn check(s: &mut WriteSession) -> FsckReport {
    let bytes = serialize(&mut s.reader).unwrap();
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
fn check_gate(s: &mut WriteSession) {
    let rep = check(s);
    if let Err(f) = gate(&rep, &s.source_report, &s.reader.dirty_pages()) {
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
fn fault_everywhere<T>(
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

#[test]
fn append_beyond_global_coverage_rolls_back() {
    // 2591 pages and a global map that covers 2592: room for one more page.
    let mut s = open("V2007/testIndexCodesV2007.accdb");
    let (_, owned, free) = table_maps(&mut s, "Table2");
    assert!(umap::inline_set(&mut map_row(&mut s, owned), 2591, true));
    assert!(umap::inline_set(&mut map_row(&mut s, free), 2591, true));
    let first = s.append_empty_data_page("Table2").unwrap();
    assert_eq!(first, 2591);
    assert_findings_inherited(&mut s);
    let after_first = state(&mut s);
    match s.append_empty_data_page("Table2") {
        Err(WriteError::Unsupported(m)) => assert!(m.contains("global usage map growth"), "{m}"),
        other => panic!("expected Unsupported, got {other:?}"),
    }
    assert!(!s.reader.in_scope());
    assert!(state(&mut s) == after_first);
    assert_eq!(s.reader.page_count(), 2592);
}

#[test]
fn failed_nested_step_keeps_the_enclosing_one() {
    // An enclosing step that handles a failed inner allocation keeps its own
    // writes, and the failed one leaves nothing behind.
    let mut alone = open("V2007/testIndexCodesV2007.accdb");
    alone.append_empty_data_page("Table2").unwrap();
    let mut s = open("V2007/testIndexCodesV2007.accdb");
    let first = s
        .staged(|s| {
            let first = s.append_empty_data_page("Table2")?;
            assert!(matches!(
                s.append_empty_data_page("Table2"),
                Err(WriteError::Unsupported(_))
            ));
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
