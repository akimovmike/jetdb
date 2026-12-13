//! Teeth for the data-page writers, row and long-value placement, and the
//! usage-map remove: pure edits of a page first, then writes on the P2
//! fixtures and corpus files, each ending in a save that passes the gate.

use std::collections::BTreeSet;

use super::super::fsck::{gate, FindingKind};
use super::super::pages::{
    add_row, overwrite_row, parse_data_page, set_flags, Pages, FLAG_DELETED, FLAG_TARGET,
};
use super::super::tests::{load, u32_at};
use super::super::{lval, tdef_raw, umap, WriteError};
use super::tests_fixtures::fixture;
use super::{serialize, WriteSession};
use crate::catalog::{find_table, read_catalog};
use crate::data::read_lval_data;
use crate::file::FileError;

const PS: usize = 4096;
/// The owner field of a long-value page: ASCII "LVAL".
const LVAL_TAG: u32 = 0x4C41_564C;

// -- pure page edits ---------------------------------------------------------

/// An empty data page owned by tdef page 7.
fn empty_page() -> Vec<u8> {
    let mut page = vec![0u8; PS];
    page[0] = 1;
    page[1] = 1;
    page[2..4].copy_from_slice(&((PS - 14) as u16).to_le_bytes());
    page[4..8].copy_from_slice(&7u32.to_le_bytes());
    page
}

fn bytes(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}

#[test]
fn add_row_keeps_free_space_formula() {
    let mut page = empty_page();
    let mut rows: Vec<(u8, Vec<u8>, u16)> = Vec::new();
    for (i, len) in [10usize, 1, 200, 33, 4, 700].into_iter().enumerate() {
        let flags = [0, 0, FLAG_TARGET, 0, 0, 0][i];
        let row = bytes(len, i as u8);
        let slot = add_row(&mut page, &row, flags).unwrap();
        // The slot number is the row count: nothing is ever reused.
        assert_eq!(usize::from(slot), i);
        rows.push((slot, row, flags));
        if i == 2 {
            // Delete a row: its slot stays occupied, the next row gets a new one.
            set_flags(&mut page, 1, FLAG_DELETED).unwrap();
            rows[1].2 = FLAG_DELETED;
        }
        let parsed = parse_data_page(&page);
        assert!(parsed.defects.is_empty(), "{:?}", parsed.defects);
        assert_eq!(parsed.computed_free, Some(usize::from(parsed.free)));
        assert_eq!(parsed.slots.len(), i + 1);
        assert_eq!(
            parsed.free as usize,
            PS - 14 - rows.iter().map(|r| r.1.len() + 2).sum::<usize>()
        );
    }
    let parsed = parse_data_page(&page);
    for (slot, row, flags) in &rows {
        let s = parsed.slots[usize::from(*slot)];
        assert_eq!(s.flags, *flags);
        assert_eq!(&page[s.start..s.end], &row[..]);
    }
    assert_eq!(u32_at(&page, 4), 7, "the owner is untouched");

    // `overwrite_row` keeps the span and refuses another length.
    let s = parsed.slots[2];
    let new = bytes(200, 99);
    let before = page.clone();
    assert!(overwrite_row(&mut page, 2, &new[..199]).is_err());
    assert!(page == before);
    overwrite_row(&mut page, 2, &new).unwrap();
    let after = parse_data_page(&page);
    assert_eq!((after.slots[2].start, after.slots[2].end), (s.start, s.end));
    assert_eq!(&page[s.start..s.end], &new[..]);
    assert_eq!(after.free, parsed.free);
    assert_eq!(after.slots[2].flags, FLAG_TARGET);
    // `set_flags` keeps the offset.
    set_flags(&mut page, 2, 0).unwrap();
    let after = parse_data_page(&page);
    assert_eq!((after.slots[2].start, after.slots[2].flags), (s.start, 0));
    assert!(set_flags(&mut page, 6, 0).is_err());
}

#[test]
fn add_row_refuses_256th_row_and_overfull() {
    // 255 rows is the most a page takes (the row number is a byte).
    let mut page = empty_page();
    for i in 0..255 {
        assert_eq!(usize::from(add_row(&mut page, &[i as u8], 0).unwrap()), i);
    }
    let before = page.clone();
    assert!(matches!(
        add_row(&mut page, &[1], 0),
        Err(WriteError::Unsupported(_))
    ));
    assert!(page == before, "a refused add leaves the page alone");
    assert_eq!(
        parse_data_page(&page).computed_free,
        Some(PS - 14 - 255 * 3)
    );

    // A row fits iff its bytes and its slot do.
    let mut page = empty_page();
    let free = PS - 14;
    let over = vec![5u8; free - 1];
    let before = page.clone();
    assert!(matches!(
        add_row(&mut page, &over, 0),
        Err(WriteError::Unsupported(_))
    ));
    assert!(page == before);
    assert!(
        add_row(&mut page, &[], 0).is_err(),
        "an empty row has no slot start"
    );
    assert_eq!(add_row(&mut page, &over[..free - 2], 0).unwrap(), 0);
    let parsed = parse_data_page(&page);
    assert_eq!((parsed.free, parsed.computed_free), (0, Some(0)));
    assert!(add_row(&mut page, &[1], 0).is_err());

    // A page whose free-space field disagrees with its slots is not touched.
    let mut page = empty_page();
    page[2..4].copy_from_slice(&100u16.to_le_bytes());
    assert!(add_row(&mut page, &[1, 2, 3], 0).is_err());
}

// -- sessions ----------------------------------------------------------------

fn state(s: &mut WriteSession) -> (Vec<u8>, BTreeSet<u32>, u32) {
    (
        serialize(&mut s.reader, 0).unwrap(),
        s.reader.dirty_pages(),
        s.reader.page_count(),
    )
}

fn open_bytes(bytes: Vec<u8>, what: &str) -> WriteSession {
    WriteSession::from_bytes(bytes).unwrap_or_else(|e| panic!("{what}: {e}"))
}

/// The fixtures that exist, opened.
fn fixtures() -> Vec<(&'static str, WriteSession)> {
    super::tests_fixtures::FIXTURES
        .into_iter()
        .filter_map(|(name, _)| fixture(name).map(|b| (name, open_bytes(b, name))))
        .collect()
}

fn raw(s: &mut WriteSession, table: &str) -> (u32, tdef_raw::RawTdef) {
    let tdef = find_table(&read_catalog(&mut s.reader).unwrap(), table)
        .unwrap()
        .table_page;
    let raw = tdef_raw::parse(&mut Pages::new(&mut s.reader), tdef).unwrap();
    (tdef, raw)
}

fn map_pages(s: &mut WriteSession, pg_row: u32) -> BTreeSet<u32> {
    umap::decode(&mut Pages::new(&mut s.reader), pg_row)
        .unwrap()
        .pages
}

fn map_row(s: &mut WriteSession, pg_row: u32) -> Vec<u8> {
    let page = s.reader.read_page_copy(pg_row >> 8).unwrap();
    let (a, b) = umap::row_span(&page, (pg_row & 0xFF) as usize).unwrap();
    page[a..b].to_vec()
}

/// A page of 4096 bytes in the shape of an empty data page of `owner`.
fn new_page(owner: u32) -> Vec<u8> {
    let mut page = vec![0u8; PS];
    page[0] = 1;
    page[1] = 1;
    page[2..4].copy_from_slice(&((PS - 14) as u16).to_le_bytes());
    page[4..8].copy_from_slice(&owner.to_le_bytes());
    page
}

/// The save gate on the session as it stands.
fn save_passes(s: &mut WriteSession) {
    let mut out = Vec::new();
    s.save_to(&mut out)
        .unwrap_or_else(|e| panic!("save: {e:?}"));
    assert_eq!(out.len(), s.reader.page_count() as usize * PS);
}

/// The highest page of `owned` that `free` also marks, as `place_row` picks.
fn candidate(s: &mut WriteSession, owned: u32, free: u32) -> Option<u32> {
    let own = map_pages(s, owned);
    if free == 0 {
        return own.last().copied();
    }
    let fr = map_pages(s, free);
    own.iter().rev().find(|p| fr.contains(p)).copied()
}

#[test]
fn place_row_appends_when_no_candidate() {
    for (name, mut s) in fixtures() {
        let (tdef, r) = raw(&mut s, "p2_empty");
        assert!(r.owned_map != 0, "{name}");
        assert_eq!(candidate(&mut s, r.owned_map, r.free_map), None, "{name}");
        let count = s.reader.page_count();
        let n = s
            .place_row(r.owned_map, r.free_map, tdef, 40, new_page(tdef))
            .unwrap();
        assert_eq!(n, count, "{name}: a new page at the end of the file");
        assert_eq!(s.reader.page_count(), count + 1);
        assert!(map_pages(&mut s, r.owned_map).contains(&n), "{name}");
        if r.free_map != 0 {
            assert!(map_pages(&mut s, r.free_map).contains(&n), "{name}");
        }
        let page = s.reader.read_page_copy(n).unwrap();
        assert_eq!((page[0], u32_at(&page, 4)), (1, tdef));
        save_passes(&mut s);
    }
}

/// Run `f` on the candidate of `table` after making the candidate fail its
/// check by `damage`, which gets the page bytes.
fn with_damaged_candidate(
    s: &mut WriteSession,
    table: &str,
    damage: impl FnOnce(&mut Vec<u8>),
) -> (u32, tdef_raw::RawTdef, u32) {
    let (tdef, r) = raw(s, table);
    let cand = candidate(s, r.owned_map, r.free_map).expect("a candidate page");
    let mut page = s.reader.read_page_copy(cand).unwrap();
    damage(&mut page);
    s.staged(|s| s.reader.write_page(cand, page).map_err(Into::into))
        .unwrap();
    (tdef, r, cand)
}

#[test]
fn place_row_refuses_foreign_candidate() {
    type Damage = fn(&mut Vec<u8>);
    let damages: [(&str, Damage); 3] = [
        ("another table's page", |p| {
            let owner = u32_at(p, 4) + 1;
            p[4..8].copy_from_slice(&owner.to_le_bytes())
        }),
        ("an LVAL page", |p| {
            p[4..8].copy_from_slice(&LVAL_TAG.to_le_bytes())
        }),
        ("a page of another type", |p| p[0] = 0x04),
    ];
    for (what, damage) in damages {
        // A fresh session per damage: each one is applied to a sound page.
        for (name, mut s) in fixtures() {
            let (tdef, r, cand) = with_damaged_candidate(&mut s, "p2_keyed", damage);
            let before = state(&mut s);
            // Even a row that would fit nowhere must not be put around it.
            for len in [10, 3000] {
                match s.place_row(r.owned_map, r.free_map, tdef, len, new_page(tdef)) {
                    Err(WriteError::Unsupported(m)) => {
                        assert!(m.contains(&cand.to_string()), "{name} {what}: {m}")
                    }
                    other => panic!("{name} {what}: expected Unsupported, got {other:?}"),
                }
                assert!(!s.reader.in_scope());
                assert!(state(&mut s) == before, "{name} {what}: state changed");
            }
        }
    }
    // The same for a long value: a data page of a table is no LVAL page.
    for (name, mut s) in fixtures() {
        let (tdef, r) = raw(&mut s, "p2_keyed");
        let before = state(&mut s);
        let cand = candidate(&mut s, r.owned_map, r.free_map).unwrap();
        assert_eq!(u32_at(&s.reader.read_page_copy(cand).unwrap(), 4), tdef);
        assert!(
            matches!(
                s.place_row(r.owned_map, r.free_map, LVAL_TAG, 10, new_page(LVAL_TAG)),
                Err(WriteError::Unsupported(_))
            ),
            "{name}"
        );
        assert!(state(&mut s) == before);
    }
}

#[test]
fn place_row_removes_full_page_from_free_map() {
    for (name, mut s) in fixtures() {
        let (tdef, r) = raw(&mut s, "p2_keyed");
        assert!(r.free_map != 0, "{name}");
        let cand = candidate(&mut s, r.owned_map, r.free_map).unwrap();
        let free_field = parse_data_page(&s.reader.read_page_copy(cand).unwrap()).free as usize;
        let owned_before = map_pages(&mut s, r.owned_map);
        let free_before = map_pages(&mut s, r.free_map);

        // A row that fits is placed there and no map changes.
        let n = s
            .place_row(
                r.owned_map,
                r.free_map,
                tdef,
                free_field - 2,
                new_page(tdef),
            )
            .unwrap();
        assert_eq!(n, cand, "{name}");
        assert!(map_pages(&mut s, r.free_map) == free_before);
        assert!(s.reader.dirty_pages().is_empty());

        // One byte more does not: the page leaves the free map (the bit,
        // checked here: fsck only requires free ⊆ owned) and a new page is
        // appended to both maps.
        let count = s.reader.page_count();
        let n = s
            .place_row(
                r.owned_map,
                r.free_map,
                tdef,
                free_field - 1,
                new_page(tdef),
            )
            .unwrap();
        assert_eq!(n, count, "{name}");
        let mut want_free = free_before.clone();
        want_free.remove(&cand);
        want_free.insert(n);
        let mut want_owned = owned_before.clone();
        want_owned.insert(n);
        assert!(map_pages(&mut s, r.free_map) == want_free, "{name}");
        assert!(map_pages(&mut s, r.owned_map) == want_owned, "{name}");
        save_passes(&mut s);
    }

    // No free-space map to leave (pointer 0): the full highest owned page
    // stays owned, and a page is appended to the owned map alone.
    for (name, mut s) in fixtures() {
        let (tdef, r) = raw(&mut s, "p2_keyed");
        let cand = candidate(&mut s, r.owned_map, 0).unwrap();
        let free_field = parse_data_page(&s.reader.read_page_copy(cand).unwrap()).free as usize;
        let free_before = map_pages(&mut s, r.free_map);
        let count = s.reader.page_count();
        let n = s
            .place_row(r.owned_map, 0, tdef, free_field - 1, new_page(tdef))
            .unwrap();
        assert_eq!(n, count, "{name}");
        let own = map_pages(&mut s, r.owned_map);
        assert!(own.contains(&cand) && own.contains(&n), "{name}");
        assert!(map_pages(&mut s, r.free_map) == free_before, "{name}");
    }
}

// -- map_remove --------------------------------------------------------------

#[test]
fn map_remove_inline_and_reference() {
    // Inline: the free-space map of a fixture table.
    for (name, mut s) in fixtures() {
        let (_, r) = raw(&mut s, "p2_keyed");
        let row = map_row(&mut s, r.free_map);
        assert_eq!(row[0], 0, "{name}: an inline map");
        let pages = map_pages(&mut s, r.free_map);
        let victim = *pages.last().expect("a page in the map");
        s.staged(|s| s.map_remove(r.free_map, victim)).unwrap();
        let mut want = pages.clone();
        want.remove(&victim);
        assert!(map_pages(&mut s, r.free_map) == want, "{name}");
        let after = map_row(&mut s, r.free_map);
        assert_eq!(after.len(), row.len());
        let diff = (0..row.len()).filter(|&i| row[i] != after[i]).count();
        assert_eq!(diff, 1, "{name}: one byte of the row changed");
        // Removing it again, and a page the map never had, change nothing.
        let same = state(&mut s).0;
        s.staged(|s| s.map_remove(r.free_map, victim)).unwrap();
        s.staged(|s| s.map_remove(r.free_map, 1)).unwrap();
        assert!(state(&mut s).0 == same, "{name}");
        save_passes(&mut s);
    }

    // Reference: the owned map of a table with a bitmap page.
    let mut s = open_bytes(load("V2010/binIdxTestV2010.accdb"), "Test");
    let (_, r) = raw(&mut s, "Test");
    let row = map_row(&mut s, r.owned_map);
    assert_eq!(row[0], 1, "a reference map");
    let pages = map_pages(&mut s, r.owned_map);
    // The first page: the last one is also in the free map, which must stay
    // inside the owned one.
    let victim = *pages.first().unwrap();
    let (slot, bitmap) = umap::reference_slot(&row, victim).unwrap();
    assert!(bitmap != 0);
    let original = state(&mut s).0;
    let map_before = s.reader.read_page_copy(bitmap).unwrap();
    s.staged(|s| s.map_remove(r.owned_map, victim)).unwrap();
    let map_after = s.reader.read_page_copy(bitmap).unwrap();
    let bit = victim as usize - slot * 4092 * 8;
    assert_ne!(map_before[4 + bit / 8] & (1 << (bit % 8)), 0);
    assert_eq!(map_after[4 + bit / 8] & (1 << (bit % 8)), 0);
    let diff: Vec<usize> = (0..PS).filter(|&i| map_before[i] != map_after[i]).collect();
    assert_eq!(diff, [4 + bit / 8], "only that bit changed");
    assert!(map_row(&mut s, r.owned_map) == row, "the row is untouched");
    let mut want = pages;
    want.remove(&victim);
    assert!(map_pages(&mut s, r.owned_map) == want);
    // The table has findings of its own and the page is in use, so the
    // output cannot pass the gate; adding the page back must restore every
    // byte instead.
    s.staged(|s| s.reference_add(r.owned_map, victim)).unwrap();
    assert!(state(&mut s).0 == original);
}

// -- long values -------------------------------------------------------------

/// The long-value maps of a column of `p2_types` by column kind.
fn lval_maps(s: &mut WriteSession) -> Vec<tdef_raw::RawLval> {
    let (_, r) = raw(s, "p2_types");
    assert!(r.lval.len() >= 2, "p2_types has a Memo and an OLE column");
    r.lval
}

/// The descriptor (and, inline, the data) a row would carry.
fn var_data(desc: [u8; 12], data: &[u8]) -> Vec<u8> {
    let mut v = desc.to_vec();
    if u32::from_le_bytes(desc[..4].try_into().unwrap()) >> 30 == 0b10 {
        v.extend_from_slice(data);
    }
    v
}

#[test]
fn lval_thresholds_64_65_4076_4077_and_3x4072() {
    // (length, type bits, rows of the chain)
    let cases = [
        (0usize, 0x80u8, 0usize),
        (1, 0x80, 0),
        (64, 0x80, 0),
        (65, 0x40, 1),
        (4076, 0x40, 1),
        (4077, 0x00, 2),
        (3 * 4072, 0x00, 3),
        (3 * 4072 + 1, 0x00, 4),
    ];
    for (name, mut s) in fixtures() {
        let maps = lval_maps(&mut s);
        for l in &maps {
            for (len, kind, rows) in cases {
                let data = bytes(len, len as u8);
                let count = s.reader.page_count();
                let desc = lval::write(&mut s, Some(l), &data).unwrap();
                let word = u32::from_le_bytes(desc[..4].try_into().unwrap());
                assert_eq!(word & 0x3FFF_FFFF, len as u32, "{name} {len}");
                assert_eq!((word >> 24) as u8 & 0xC0, kind, "{name} {len}");
                assert_eq!(desc[8..], [0; 4], "{name} {len}");
                if kind == 0x80 {
                    assert_eq!(desc[4..8], [0; 4]);
                    assert_eq!(s.reader.page_count(), count, "inline adds no page");
                }
                let var = var_data(desc, &data);
                let pages = map_pages(&mut s, l.owned);
                {
                    let mut pc = Pages::new(&mut s.reader);
                    lval::check(&mut pc, &var, &pages)
                        .unwrap_or_else(|d| panic!("{name} {len}: {:?} {}", d.kind, d.detail));
                }
                let back = read_lval_data(&var, Some(&mut s.reader)).unwrap();
                assert!(back == data, "{name} {len}: bytes differ");
                if kind != 0x80 {
                    // The chain: the pointer of each row, the last one ends it.
                    let mut pg_row = u32::from_le_bytes(desc[4..8].try_into().unwrap());
                    let mut seen = 0;
                    while pg_row != 0 {
                        let row = s.reader.read_pg_row(pg_row).unwrap();
                        seen += 1;
                        if kind == 0x40 {
                            assert_eq!(row.len(), len);
                            break;
                        }
                        assert!(row.len() <= 4 + 4072 && row.len() > 4);
                        pg_row = u32_at(&row, 0);
                    }
                    assert_eq!(seen, rows, "{name} {len}");
                }
            }
        }
        save_passes(&mut s);
    }
}

#[test]
fn lval_pages_in_column_maps_only() {
    for (name, mut s) in fixtures() {
        let maps = lval_maps(&mut s);
        let (a, b) = (maps[0].clone(), maps[1].clone());
        assert!(a.owned != b.owned, "{name}: the columns share a map");
        let (_, table) = raw(&mut s, "p2_types");
        let others: Vec<u32> = [b.owned, b.free, table.owned_map, table.free_map]
            .into_iter()
            .filter(|&m| m != 0)
            .collect();
        let others_before: Vec<_> = others.iter().map(|&m| map_row(&mut s, m)).collect();
        let owned_before = map_pages(&mut s, a.owned);
        let free_before = if a.free != 0 {
            map_pages(&mut s, a.free)
        } else {
            BTreeSet::new()
        };
        let count = s.reader.page_count();
        let data = bytes(3 * 4072 + 100, 3);
        lval::write(&mut s, Some(&a), &data).unwrap();

        let new: BTreeSet<u32> = (count..s.reader.page_count()).collect();
        let (mut data_pages, mut bitmaps) = (BTreeSet::new(), 0);
        for &p in &new {
            let page = s.reader.read_page_copy(p).unwrap();
            match page[0] {
                1 => {
                    assert_eq!(u32_at(&page, 4), LVAL_TAG, "{name}: page {p}");
                    data_pages.insert(p);
                }
                5 => bitmaps += 1,
                t => panic!("{name}: page {p} has type {t}"),
            }
        }
        assert_eq!(data_pages.len(), 4, "{name}: one chunk row per page");
        let mut want = owned_before;
        want.extend(&data_pages);
        assert!(map_pages(&mut s, a.owned) == want, "{name}");
        // Chain pages never join the free map, the short last one included
        // (Access frees them whole when it deletes the value).
        assert!(a.free != 0);
        assert!(map_pages(&mut s, a.free) == free_before, "{name}");
        // No other map of the table changed (unless it shares a host page row
        // with the grown ones, the rows themselves are the same bytes).
        for (m, before) in others.iter().zip(&others_before) {
            assert!(map_row(&mut s, *m) == *before, "{name}: map {m:#x} changed");
        }
        assert!(bitmaps <= 2);
        save_passes(&mut s);

        // A column with no maps takes an inline value and refuses the rest,
        // naming nothing written.
        let before = state(&mut s);
        for l in [
            None,
            Some(&tdef_raw::RawLval {
                owned: 0,
                ..a.clone()
            }),
        ] {
            lval::write(&mut s, l, &[7; 64]).unwrap();
            assert!(state(&mut s) == before, "inline writes nothing");
            match lval::write(&mut s, l, &[7; 65]) {
                Err(WriteError::Unsupported(_)) => {}
                other => panic!("{name}: expected Unsupported, got {other:?}"),
            }
            assert!(state(&mut s) == before);
        }
    }
}

#[test]
fn lval_multi_page_fault_at_every_step_restores_state() {
    for (name, mut s) in fixtures() {
        let maps = lval_maps(&mut s);
        let l = maps[0].clone();
        let data = bytes(3 * 4072 + 5, 9);
        let before = state(&mut s);
        let mut done = None;
        for k in 0..10_000 {
            s.reader.fail_writes_after(Some(k));
            let r = lval::write(&mut s, Some(&l), &data);
            s.reader.fail_writes_after(None);
            match r {
                Ok(desc) => {
                    done = Some((k, desc));
                    break;
                }
                Err(WriteError::File(FileError::Io(e))) => {
                    assert!(e.to_string().contains("injected"), "{e}");
                    assert!(!s.reader.in_scope(), "{name} step {k}: scope left open");
                    assert!(state(&mut s) == before, "{name} step {k}: state changed");
                }
                Err(e) => panic!("{name} step {k}: {e}"),
            }
        }
        let (steps, desc) = done.expect("the write never succeeded");
        // Four chunk pages, each: the page, its global bit and owned bit;
        assert!(steps >= 4 * 3, "{name}: only {steps} writes");
        let var = var_data(desc, &data);
        let pages = map_pages(&mut s, l.owned);
        lval::check(&mut Pages::new(&mut s.reader), &var, &pages)
            .unwrap_or_else(|d| panic!("{:?} {}", d.kind, d.detail));
        assert!(read_lval_data(&var, Some(&mut s.reader)).unwrap() == data);
        let rep = super::super::fsck(&mut super::super::tests::reader(
            serialize(&mut s.reader, 0).unwrap(),
        ))
        .unwrap();
        assert!(gate(
            &rep,
            &s.source_report,
            &s.reader.dirty_pages(),
            &BTreeSet::new()
        )
        .is_ok());
        save_passes(&mut s);
    }
}

/// Every page that holds a row of a multi-page value holds only that row:
/// Access frees such a page whole when it deletes the value (D7 VM run,
/// docs/vm-runs/2026-12-13-p4-verify.md), so a value put next to a chain row
/// would be lost.
#[test]
fn lval_chain_pages_hold_one_row() {
    for (name, mut s) in fixtures() {
        let maps = lval_maps(&mut s);
        let l = maps[0].clone();
        let mut vars = Vec::new();
        for (len, seed) in [
            (4072 + 1478, 1u8),
            (65, 2),
            (1210, 3),
            (3 * 4072 + 7, 4),
            (80, 5),
        ] {
            let data = bytes(len, seed);
            let desc = lval::write(&mut s, Some(&l), &data).unwrap();
            vars.push((var_data(desc, &data), data));
        }
        let mut chain_pages = BTreeSet::new();
        for (var, _) in &vars {
            if var[3] & 0xC0 != 0 {
                continue;
            }
            let mut pg_row = u32_at(var, 4);
            while pg_row != 0 {
                chain_pages.insert(pg_row >> 8);
                pg_row = u32_at(&s.reader.read_pg_row(pg_row).unwrap(), 0);
            }
        }
        assert_eq!(chain_pages.len(), 2 + 4, "{name}");
        let free = map_pages(&mut s, l.free);
        for &p in &chain_pages {
            let page = s.reader.read_page_copy(p).unwrap();
            let live = parse_data_page(&page)
                .slots
                .iter()
                .filter(|x| x.flags & FLAG_DELETED == 0)
                .count();
            assert_eq!(live, 1, "{name}: chain page {p} holds {live} rows");
            assert!(
                !free.contains(&p),
                "{name}: chain page {p} is in the free map"
            );
        }
        let pages = map_pages(&mut s, l.owned);
        for (var, data) in &vars {
            lval::check(&mut Pages::new(&mut s.reader), var, &pages)
                .unwrap_or_else(|d| panic!("{name}: {:?} {}", d.kind, d.detail));
            assert!(read_lval_data(var, Some(&mut s.reader)).unwrap() == *data);
        }
        save_passes(&mut s);

        // fsck's walk refuses a chain page that holds a second row.
        let (var, _) = &vars[0];
        let mut pg_row = u32_at(var, 4);
        pg_row = u32_at(&s.reader.read_pg_row(pg_row).unwrap(), 0);
        let tail = pg_row >> 8;
        let mut page = s.reader.read_page_copy(tail).unwrap();
        add_row(&mut page, &[9; 70], 0).unwrap();
        s.staged(|s| Ok(s.reader.write_page(tail, page)?)).unwrap();
        match lval::check(&mut Pages::new(&mut s.reader), var, &pages) {
            Err(d) => assert_eq!(
                d.kind,
                FindingKind::LvalChainPageShared,
                "{name}: {}",
                d.detail
            ),
            Ok(()) => panic!("{name}: a shared chain page passed"),
        }
    }
}
