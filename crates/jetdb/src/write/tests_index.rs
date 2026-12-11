//! Teeth for the PC-2 index checks: each test corrupts one property of an
//! index of a clean fixture in memory and expects the matching findings.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::OnceLock;

use super::btree::{self, Entry};
use super::keys::{self, KeyColumn, KeyType};
use super::pages::Pages;
use super::rows::{self, tests_rows::for_each_table};
use super::tdef_raw::{self, RawRealIdx};
use super::tests::{
    assert_clean, assert_kinds, data_pages, load, put_u16, put_u32, reader, row_range, run,
    run_all, tdef_page, u16_at, u32_at, E, PS,
};
use super::{FindingKind, FsckReport, Severity};

/// A small file with a composite index on two long columns: a node page over
/// two leaves, 512 entries.
const COMP: &str = "V2000/compIndexTestV2000.mdb";
/// Tables that ignore nulls in their indexes.
const IGNORE_NULLS: &str = "V2000/testIndexPropertiesV2000.mdb";

const MASK: usize = 27;
const BODY: usize = 0x1E0;

/// An index of a fixture and its tree.
struct Found {
    idx: RawRealIdx,
    leaves: Vec<u32>,
    tdef: u32,
}

fn indexes(b: &[u8]) -> Vec<Found> {
    let rep = run(b);
    let mut out = Vec::new();
    for table in rep.object_pages.keys() {
        let tdef = tdef_page(b, &rep, table);
        let mut r = reader(b.to_vec());
        let mut pc = Pages::new(&mut r);
        let raw = tdef_raw::parse(&mut pc, tdef).expect("tdef");
        for idx in raw.real_idxs {
            if !matches!(b[idx.root as usize * PS], 3 | 4) {
                continue;
            }
            let tree = btree::walk(&mut pc, &mut BTreeSet::new(), idx.root);
            assert!(tree.defects.is_empty(), "fixture index is sound");
            out.push(Found {
                idx,
                leaves: tree.leaves,
                tdef,
            });
        }
    }
    out
}

/// The index with a node root and two leaves.
fn two_leaf_index(b: &[u8]) -> Found {
    indexes(b)
        .into_iter()
        .find(|f| b[f.idx.root as usize * PS] == 3 && f.leaves.len() == 2)
        .expect("an index with a node root over two leaves")
}

/// Absolute byte ranges of the stored entries of an index page.
fn ranges(b: &[u8], page: u32) -> Vec<(usize, usize)> {
    let base = page as usize * PS;
    let mut out = Vec::new();
    let mut start = 0;
    for (i, &byte) in b[base + MASK..base + BODY].iter().enumerate() {
        for j in 0..8 {
            if byte >> j & 1 == 1 {
                out.push((base + BODY + start, base + BODY + i * 8 + j));
                start = i * 8 + j;
            }
        }
    }
    out
}

fn full_bytes(e: &Entry, node: bool) -> Vec<u8> {
    let mut v = e.key.clone();
    v.extend_from_slice(&e.data_page.to_be_bytes()[1..]);
    v.push(e.row);
    if node {
        v.extend_from_slice(&e.child.to_be_bytes());
    }
    v
}

/// The entries of an index page, prefix restored, as stored bytes.
fn fulls(b: &[u8], page: u32) -> Vec<Vec<u8>> {
    let base = page as usize * PS;
    let ip = btree::parse_page(&b[base..base + PS]);
    ip.entries.iter().map(|e| full_bytes(e, ip.node)).collect()
}

/// Write `fulls` into the page as its entries, compressing `prefix` bytes of
/// every entry after the first, and set free space and prefix count to match.
fn rewrite(b: &mut [u8], page: u32, fulls: &[Vec<u8>], prefix: usize) {
    let base = page as usize * PS;
    b[base + MASK..base + BODY].fill(0);
    b[base + BODY..base + PS].fill(0);
    let mut end = 0;
    for (k, full) in fulls.iter().enumerate() {
        let stored = if k == 0 { &full[..] } else { &full[prefix..] };
        b[base + BODY + end..base + BODY + end + stored.len()].copy_from_slice(stored);
        end += stored.len();
        b[base + MASK + end / 8] |= 1 << (end % 8);
    }
    put_u16(b, base + 2, (PS - (BODY + end)) as u16);
    put_u16(b, base + 24, prefix as u16);
}

fn common_prefix(fulls: &[Vec<u8>]) -> usize {
    let first = &fulls[0];
    (0..first.len())
        .take_while(|&i| fulls.iter().all(|f| f.get(i) == first.get(i)))
        .count()
}

fn has(rep: &FsckReport, severity: Severity, kind: FindingKind) -> bool {
    rep.findings
        .iter()
        .any(|f| f.severity == severity && f.kind == kind)
}

#[track_caller]
fn assert_all_errors_in(rep: &FsckReport, allowed: &[FindingKind]) {
    for f in &rep.findings {
        assert!(
            f.severity == E && allowed.contains(&f.kind),
            "unexpected {f:#?} in {:#?}",
            rep.findings
        );
    }
}

#[test]
fn a_clean_fixture_has_sound_indexes() {
    let b = load(COMP);
    assert_clean(&b);
    let f = two_leaf_index(&b);
    assert_eq!(
        fulls(&b, f.leaves[0]).len() + fulls(&b, f.leaves[1]).len(),
        512
    );
    // The rewrite helper reproduces a clean page byte for byte in meaning.
    let mut c = b.clone();
    for &leaf in &f.leaves {
        let all = fulls(&b, leaf);
        let prefix = usize::from(u16_at(&b, leaf as usize * PS + 24));
        rewrite(&mut c, leaf, &all, prefix);
    }
    assert_clean(&c);
}

#[test]
fn leaf_entry_dropped() {
    let mut b = load(COMP);
    let f = two_leaf_index(&b);
    let leaf = f.leaves[1];
    let mut all = fulls(&b, leaf);
    let prefix = usize::from(u16_at(&b, leaf as usize * PS + 24));
    all.remove(all.len() / 2);
    rewrite(&mut b, leaf, &all, prefix);
    assert_kinds(&run(&b), &[(E, FindingKind::IndexCardinality)]);
}

#[test]
fn two_equal_length_leaf_entries_swapped() {
    let mut b = load(COMP);
    let f = two_leaf_index(&b);
    let r = ranges(&b, f.leaves[0]);
    let (a, c) = (r[3], r[4]);
    assert_eq!(a.1 - a.0, c.1 - c.0, "entries of one length");
    let first = b[a.0..a.1].to_vec();
    let second = b[c.0..c.1].to_vec();
    b[a.0..a.1].copy_from_slice(&second);
    b[c.0..c.1].copy_from_slice(&first);
    assert_kinds(&run(&b), &[(E, FindingKind::IndexOrder)]);
}

#[test]
fn leaf_prev_pointer_broken() {
    let mut b = load(COMP);
    let f = two_leaf_index(&b);
    put_u32(&mut b, f.leaves[1] as usize * PS + 12, 0);
    assert_kinds(&run(&b), &[(E, FindingKind::IndexLeafChain)]);
}

#[test]
fn first_leaf_pointing_back() {
    let mut b = load(COMP);
    let f = two_leaf_index(&b);
    put_u32(&mut b, f.leaves[0] as usize * PS + 12, f.leaves[1]);
    assert_kinds(&run(&b), &[(E, FindingKind::IndexLeafChain)]);
}

#[test]
fn leaf_next_pointer_broken() {
    let mut b = load(COMP);
    let f = two_leaf_index(&b);
    put_u32(&mut b, f.leaves[0] as usize * PS + 16, 0);
    assert_kinds(&run(&b), &[(E, FindingKind::IndexLeafChain)]);
    let mut b = load(COMP);
    put_u32(&mut b, f.leaves[1] as usize * PS + 16, f.leaves[0]);
    assert_kinds(&run(&b), &[(E, FindingKind::IndexLeafChain)]);
}

#[test]
fn node_entry_differs_from_the_last_entry_of_its_child() {
    let mut b = load(COMP);
    let f = two_leaf_index(&b);
    let (_, end) = ranges(&b, f.idx.root)[0];
    // The last key byte: key, then 3 + 1 bytes of row pointer and 4 of child.
    b[end - 9] ^= 0x01;
    assert_kinds(&run(&b), &[(E, FindingKind::IndexNodeEntry)]);
}

#[test]
fn prefix_count_longer_than_the_first_entry() {
    let mut b = load(COMP);
    let f = two_leaf_index(&b);
    put_u16(&mut b, f.leaves[1] as usize * PS + 24, 4000);
    let rep = run(&b);
    assert!(
        has(&rep, E, FindingKind::IndexPrefixCount),
        "{:#?}",
        rep.findings
    );
}

#[test]
fn prefix_count_beyond_the_common_prefix() {
    let mut b = load(COMP);
    let f = two_leaf_index(&b);
    // A writer that strips one byte more than the entries share leaves
    // entries that no longer read back as they were.
    let leaf = f.leaves[0];
    let all = fulls(&b, leaf);
    let cp = common_prefix(&all);
    assert!(cp + 1 < all[0].len());
    rewrite(&mut b, leaf, &all, cp + 1);
    let rep = run(&b);
    assert!(
        has(&rep, E, FindingKind::IndexKeyMismatch) || has(&rep, E, FindingKind::IndexNodeEntry),
        "{:#?}",
        rep.findings
    );
    assert_all_errors_in(
        &rep,
        &[
            FindingKind::IndexKeyMismatch,
            FindingKind::IndexNodeEntry,
            FindingKind::IndexOrder,
        ],
    );
}

/// The inline usage map row of the index: its bytes start `[0][start][bits]`.
fn clear_map_bit(b: &mut [u8], idx: &RawRealIdx, page: u32) {
    let (map_page, map_row) = (idx.usage_map >> 8, (idx.usage_map & 0xFF) as u16);
    let (s, _) = row_range(b, map_page, map_row);
    assert_eq!(b[s], 0, "the fixture has an inline usage map");
    let bit = (page - u32_at(b, s + 1)) as usize;
    assert_ne!(
        b[s + 5 + bit / 8] & (1 << (bit % 8)),
        0,
        "the page is in the map"
    );
    b[s + 5 + bit / 8] &= !(1 << (bit % 8));
}

#[test]
fn usage_map_bit_removed_from_an_index_page() {
    let mut b = load(COMP);
    let f = two_leaf_index(&b);
    clear_map_bit(&mut b, &f.idx, f.leaves[1]);
    // The page also loses its role, so it is an unowned page now.
    assert_kinds(
        &run(&b),
        &[
            (E, FindingKind::IndexPagesMismatch),
            (Severity::Warning, FindingKind::PageLeak),
        ],
    );
}

#[test]
fn usage_map_names_a_page_the_tree_does_not_reach() {
    let mut b = load(COMP);
    let f = two_leaf_index(&b);
    // A page the tree does not reach is added to the usage map.
    let (map_page, map_row) = (f.idx.usage_map >> 8, (f.idx.usage_map & 0xFF) as u16);
    let (s, _) = row_range(&b, map_page, map_row);
    let spare = (0..2000u32)
        .find(|&p| {
            let bit = (p as i64 - i64::from(u32_at(&b, s + 1))) as usize;
            p > u32_at(&b, s + 1) && b[s + 5 + bit / 8] & (1 << (bit % 8)) == 0
        })
        .expect("a page outside the map");
    let bit = (spare - u32_at(&b, s + 1)) as usize;
    b[s + 5 + bit / 8] |= 1 << (bit % 8);
    let rep = run(&b);
    assert!(
        has(&rep, E, FindingKind::IndexPagesMismatch),
        "{:#?}",
        rep.findings
    );
}

#[test]
fn one_numeric_key_byte_changed() {
    let mut b = load(COMP);
    // A single-leaf index whose last entry has a non-null numeric key.
    let (leaf, mut all) = indexes(&b)
        .into_iter()
        .filter(|f| f.leaves.len() == 1)
        .map(|f| (f.leaves[0], fulls(&b, f.leaves[0])))
        .find(|(_, all)| all.last().is_some_and(|e| e[0] == 0x7F && e.len() > 6))
        .expect("an index with a numeric key");
    // Raise one key byte of the last entry (the 4 bytes after the key are
    // its row pointer): it stays the highest entry, so only the key no
    // longer matches the row.
    let last = all.last_mut().expect("entries");
    let key_len = last.len() - 4;
    let at = (1..key_len)
        .rev()
        .find(|&i| last[i] < 0xFF)
        .expect("a key byte that can be raised");
    last[at] += 1;
    let prefix = common_prefix(&all);
    rewrite(&mut b, leaf, &all, prefix);
    assert_kinds(&run(&b), &[(E, FindingKind::IndexKeyMismatch)]);
}

#[test]
fn child_pointer_cycle() {
    let mut b = load(COMP);
    let f = two_leaf_index(&b);
    // The tail of the root points back to the root.
    put_u32(&mut b, f.idx.root as usize * PS + 20, f.idx.root);
    let rep = run(&b);
    assert!(
        rep.findings
            .iter()
            .any(|f| f.kind == FindingKind::IndexChildPointer && f.detail.contains("reached twice")),
        "{:#?}",
        rep.findings
    );
    assert!(
        rep.findings.iter().all(|f| f.severity == E),
        "{:#?}",
        rep.findings
    );
}

#[test]
fn node_entry_child_pointing_at_the_root() {
    let mut b = load(COMP);
    let f = two_leaf_index(&b);
    let (_, end) = ranges(&b, f.idx.root)[0];
    b[end - 4..end].copy_from_slice(&f.idx.root.to_be_bytes());
    let rep = run(&b);
    assert!(
        has(&rep, E, FindingKind::IndexChildPointer),
        "{:#?}",
        rep.findings
    );
}

#[test]
fn child_pointer_past_the_end_of_the_file() {
    let mut b = load(COMP);
    let f = two_leaf_index(&b);
    put_u32(&mut b, f.idx.root as usize * PS + 20, 0x00FF_FFFF);
    let rep = run(&b);
    assert!(
        has(&rep, E, FindingKind::IndexChildPointer),
        "{:#?}",
        rep.findings
    );
}

#[test]
fn free_space_of_an_index_page() {
    let mut b = load(COMP);
    let f = two_leaf_index(&b);
    let at = f.leaves[0] as usize * PS + 2;
    let v = u16_at(&b, at);
    put_u16(&mut b, at, v + 2);
    assert_kinds(&run(&b), &[(E, FindingKind::IndexFreeSpace)]);
}

#[test]
fn level_of_an_index_page() {
    let f = two_leaf_index(&load(COMP));
    // A leaf below level 0, which is also not what its parent expects.
    let mut b = load(COMP);
    b[f.leaves[0] as usize * PS + 26] = 1;
    assert_kinds(&run(&b), &[(E, FindingKind::IndexLevel)]);
    // A root leaf has no parent to compare with, but it is a leaf.
    let single = indexes(&load(COMP))
        .into_iter()
        .find(|f| f.leaves.len() == 1)
        .expect("a single-leaf index");
    let mut b = load(COMP);
    b[single.idx.root as usize * PS + 26] = 1;
    assert_kinds(&run(&b), &[(E, FindingKind::IndexLevel)]);
    // A node whose level does not match its children.
    let mut b = load(COMP);
    b[f.idx.root as usize * PS + 26] = 2;
    assert_kinds(&run(&b), &[(E, FindingKind::IndexLevel)]);
    // A node at level 0 has children at level 0, as they are.
    let mut b = load(COMP);
    b[f.idx.root as usize * PS + 26] = 0;
    assert_kinds(&run(&b), &[(E, FindingKind::IndexLevel)]);
}

#[test]
fn entry_naming_a_page_that_is_not_a_data_page_of_the_table() {
    let mut b = load(COMP);
    let f = two_leaf_index(&b);
    let r = ranges(&b, f.leaves[1]);
    let (_, end) = r[r.len() - 1];
    // The data page of the last entry becomes the tdef page of the table.
    b[end - 4..end - 1].copy_from_slice(&f.tdef.to_be_bytes()[1..]);
    let rep = run(&b);
    assert!(
        has(&rep, E, FindingKind::IndexRowPointer),
        "{:#?}",
        rep.findings
    );
}

#[test]
fn entry_naming_a_data_page_of_another_table() {
    let mut b = load(COMP);
    let rep = run(&b);
    let f = two_leaf_index(&b);
    let foreign = data_pages(&b, &rep, "MSysACEs")[0];
    let r = ranges(&b, f.leaves[1]);
    let (_, end) = r[r.len() - 1];
    b[end - 4..end - 1].copy_from_slice(&foreign.to_be_bytes()[1..]);
    let rep = run(&b);
    assert!(
        rep.findings
            .iter()
            .any(|f| f.kind == FindingKind::IndexRowPointer
                && f.detail.contains("is not a data page of the table")),
        "{:#?}",
        rep.findings
    );
}

#[test]
fn two_entries_naming_one_row() {
    let mut b = load(COMP);
    let f = two_leaf_index(&b);
    let leaf = f.leaves[1];
    let mut all = fulls(&b, leaf);
    let n = all.len();
    // The last entry takes the row pointer of the one before it (and a key
    // above it, so that only the pointer is wrong).
    let ptr: Vec<u8> = all[n - 2][all[n - 2].len() - 4..].to_vec();
    let at = all[n - 1].len() - 4;
    all[n - 1][at..].copy_from_slice(&ptr);
    rewrite(&mut b, leaf, &all, 0);
    let rep = run(&b);
    assert!(
        has(&rep, E, FindingKind::IndexRowPointer),
        "{:#?}",
        rep.findings
    );
}

#[test]
fn root_that_is_not_an_index_page_is_unchecked() {
    let mut b = load(COMP);
    let f = two_leaf_index(&b);
    b[f.idx.root as usize * PS] = 0x05;
    let rep = run_all(&b);
    assert!(
        has(&rep, Severity::Unchecked, FindingKind::IndexRootUnchecked),
        "{:#?}",
        rep.findings
    );
    // The page is no longer a legal index page, which is reported as well.
    assert!(has(&rep, E, FindingKind::PageTypeWrongForRole));
}

/// A unique index with at least two entries in its first leaf.
fn unique_index(b: &[u8]) -> Found {
    indexes(b)
        .into_iter()
        .find(|f| f.idx.flags & 1 != 0 && fulls(b, f.leaves[0]).len() >= 2)
        .expect("a unique index")
}

#[test]
fn unique_index_holding_a_key_twice() {
    let mut b = load(COMP);
    let f = unique_index(&b);
    let leaf = f.leaves[0];
    let mut all = fulls(&b, leaf);
    // Entry 1 takes the key of entry 0 and keeps its own row pointer.
    let key0 = all[0][..all[0].len() - 4].to_vec();
    let ptr1 = all[1][all[1].len() - 4..].to_vec();
    all[1] = [key0, ptr1].concat();
    let prefix = common_prefix(&all).min(8);
    rewrite(&mut b, leaf, &all, prefix);
    let rep = run(&b);
    assert!(
        has(&rep, E, FindingKind::IndexUnique),
        "{:#?}",
        rep.findings
    );
}

#[test]
fn the_same_edit_in_a_non_unique_index_is_not_a_unique_violation() {
    let mut b = load(COMP);
    let f = two_leaf_index(&b);
    assert_eq!(f.idx.flags & 1, 0, "a non-unique index");
    let leaf = f.leaves[0];
    let mut all = fulls(&b, leaf);
    let key0 = all[0][..all[0].len() - 4].to_vec();
    let ptr1 = all[1][all[1].len() - 4..].to_vec();
    all[1] = [key0, ptr1].concat();
    let prefix = common_prefix(&all).min(8);
    rewrite(&mut b, leaf, &all, prefix);
    let rep = run(&b);
    assert!(
        !has(&rep, E, FindingKind::IndexUnique),
        "{:#?}",
        rep.findings
    );
}

#[test]
fn indexes_that_ignore_nulls_have_their_counts_verified() {
    let b = load(IGNORE_NULLS);
    let rep = run_all(&b);
    // 11 rows of which one has every key column null (and six have one): the
    // index holds 10 entries, so only the all-null row is left out. That
    // rule is checked now, so no note about it is left.
    assert!(
        !has(
            &rep,
            Severity::Unchecked,
            FindingKind::IndexCardinalityUnchecked
        ),
        "{:#?}",
        rep.findings
    );
    assert!(
        rep.findings.iter().all(|f| f.severity != E),
        "{:#?}",
        rep.findings
    );
}

#[test]
fn text_keys_are_unchecked_per_index() {
    let b = load(IGNORE_NULLS);
    let rep = run_all(&b);
    assert!(rep
        .findings
        .iter()
        .any(|f| f.kind == FindingKind::IndexKeyUnchecked
            && f.severity == Severity::Unchecked
            && f.detail.contains("Text column")));
}

#[test]
fn leaf_that_starts_at_or_below_the_end_of_the_leaf_before() {
    let mut b = load(COMP);
    let f = two_leaf_index(&b);
    let before = fulls(&b, f.leaves[0]);
    let mut all = fulls(&b, f.leaves[1]);
    // The first entry of the second leaf repeats the last one of the first.
    all[0] = before.last().expect("entries").clone();
    rewrite(&mut b, f.leaves[1], &all, 0);
    let rep = run(&b);
    assert!(
        rep.findings
            .iter()
            .any(|f| f.kind == FindingKind::IndexOrder && f.detail.contains("does not start above")),
        "{:#?}",
        rep.findings
    );
}

#[test]
fn child_with_no_entries() {
    let mut b = load(COMP);
    let f = two_leaf_index(&b);
    rewrite(&mut b, f.leaves[0], &[], 0);
    let rep = run(&b);
    assert!(
        has(&rep, E, FindingKind::IndexNodeEntry),
        "{:#?}",
        rep.findings
    );
}

#[test]
fn node_without_a_tail_and_leaf_with_one() {
    let mut b = load(COMP);
    let f = two_leaf_index(&b);
    put_u32(&mut b, f.idx.root as usize * PS + 20, 0);
    let rep = run(&b);
    assert!(
        rep.findings
            .iter()
            .any(|f| f.kind == FindingKind::IndexChildPointer && f.detail.contains("no tail")),
        "{:#?}",
        rep.findings
    );
    let mut b = load(COMP);
    put_u32(&mut b, f.leaves[0] as usize * PS + 20, 5);
    let rep = run(&b);
    assert!(
        rep.findings
            .iter()
            .any(|f| f.kind == FindingKind::IndexChildPointer && f.detail.contains("has a tail")),
        "{:#?}",
        rep.findings
    );
}

#[test]
fn chain_of_nodes_deeper_than_the_limit() {
    let mut b = load(COMP);
    let f = two_leaf_index(&b);
    let root = f.idx.root as usize * PS;
    let pages = b.len() / PS;
    let node = b[root..root + PS].to_vec();
    // Eighteen pages added to the file are nodes that each point on to the
    // next one.
    b.resize(b.len() + 18 * PS, 0);
    let chain: Vec<usize> = (pages..pages + 18).collect();
    put_u32(&mut b, root + 20, chain[0] as u32);
    for (i, &p) in chain.iter().enumerate() {
        b[p * PS..(p + 1) * PS].copy_from_slice(&node);
        let next = chain.get(i + 1).map_or(f.leaves[1], |&n| n as u32);
        put_u32(&mut b, p * PS + 20, next);
        // No entries: only the tail leads on, so the walk names one page per level.
        rewrite(&mut b, p as u32, &[], 0);
    }
    let rep = run(&b);
    assert!(
        rep.findings
            .iter()
            .any(|f| f.kind == FindingKind::IndexChildPointer && f.detail.contains("deeper than")),
        "{:#?}",
        rep.findings
    );
}

#[test]
fn malformed_index_page() {
    let f = two_leaf_index(&load(COMP));
    let leaf = f.leaves[0] as usize * PS;
    // Byte 1 of the page.
    let mut b = load(COMP);
    b[leaf + 1] = 0;
    assert!(has(&run(&b), E, FindingKind::IndexPageMalformed));
    // An entry end past the end of the page.
    let mut b = load(COMP);
    b[leaf + 479] |= 0x80;
    assert!(has(&run(&b), E, FindingKind::IndexPageMalformed));
    // An entry too short to hold a row pointer: the first one ends at 2.
    let mut b = load(COMP);
    let all = fulls(&b, f.leaves[0]);
    rewrite(&mut b, f.leaves[0], &all[..1], 0);
    b[leaf + MASK..leaf + BODY].fill(0);
    b[leaf + MASK] = 0x04;
    assert!(has(&run(&b), E, FindingKind::IndexPageMalformed));
}

#[test]
fn entry_naming_a_deleted_row() {
    let mut b = load(COMP);
    let f = two_leaf_index(&b);
    let all = fulls(&b, f.leaves[1]);
    let e = &all[all.len() - 1];
    let ptr = &e[e.len() - 4..];
    let (page, row) = (
        u32::from_be_bytes([0, ptr[0], ptr[1], ptr[2]]),
        usize::from(ptr[3]),
    );
    let at = page as usize * PS + 14 + 2 * row;
    let raw = u16_at(&b, at);
    put_u16(&mut b, at, raw | 0xC000);
    let rep = run(&b);
    assert!(
        rep.findings
            .iter()
            .any(|f| f.kind == FindingKind::IndexRowPointer && f.detail.contains("not live")),
        "{:#?}",
        rep.findings
    );
}

#[test]
fn a_page_is_entered_once_per_file_whatever_the_number_of_indexes() {
    let b = load(COMP);
    let f = two_leaf_index(&b);
    let mut r = reader(b);
    let mut pc = Pages::new(&mut r);
    let mut walked = BTreeSet::new();
    let first = btree::walk(&mut pc, &mut walked, f.idx.root);
    assert!(first.defects.is_empty());
    // A second index with the same root finds every page taken.
    let second = btree::walk(&mut pc, &mut walked, f.idx.root);
    assert_eq!(second.defects.len(), 1, "stops at the root");
    assert!(second.leaves.is_empty());
}

/// Absolute offset of the real-index section of `f` in its table definition
/// (found by the usage map pointer followed by the root, bytes 34 and 38).
fn idx_section(b: &[u8], f: &Found) -> usize {
    let mut needle = f.idx.usage_map.to_le_bytes().to_vec();
    needle.extend_from_slice(&f.idx.root.to_le_bytes());
    let page = &b[f.tdef as usize * PS..(f.tdef as usize + 1) * PS];
    let hits: Vec<usize> = (0..PS - 8)
        .filter(|&i| page[i..i + 8] == needle[..])
        .collect();
    assert_eq!(hits.len(), 1, "the section is found once");
    f.tdef as usize * PS + hits[0] - 34
}

#[test]
fn index_without_a_usage_map_pointer() {
    let mut b = load(COMP);
    let f = two_leaf_index(&b);
    let sec = idx_section(&b, &f);
    put_u32(&mut b, sec + 34, 0);
    let rep = run(&b);
    assert!(
        has(&rep, E, FindingKind::IndexUsageMapMissing),
        "{:#?}",
        rep.findings
    );
    // The same index with its pointer is clean.
    assert_clean(&load(COMP));
}

/// A unique index of two columns with two entries in its first leaf, and the
/// rows of those entries.
fn unique_pair(b: &[u8]) -> (Found, [u32; 2]) {
    let f = indexes(b)
        .into_iter()
        .find(|f| f.idx.flags & 1 != 0 && f.idx.cols.len() == 2 && fulls(b, f.leaves[0]).len() >= 2)
        .expect("a unique index of two columns");
    let ip = btree::parse_page(&b[f.leaves[0] as usize * PS..(f.leaves[0] as usize + 1) * PS]);
    let ptrs = [ip.entries[0].ptr(), ip.entries[1].ptr()];
    (f, ptrs)
}

/// Mark `col` of the row at `ptr` null in its null mask.
fn null_out(b: &mut [u8], ptr: u32, col: u16) {
    let (s, e) = row_range(b, ptr >> 8, (ptr & 0xFF) as u16);
    let mask = usize::from(u16_at(b, s)).div_ceil(8);
    b[e - mask + usize::from(col / 8)] &= !(1 << (col % 8));
}

/// Entry 1 takes the key of entry 0 and keeps its own row pointer.
fn repeat_first_key(b: &mut [u8], leaf: u32) {
    let mut all = fulls(b, leaf);
    let key0 = all[0][..all[0].len() - 4].to_vec();
    let ptr1 = all[1][all[1].len() - 4..].to_vec();
    all[1] = [key0, ptr1].concat();
    let prefix = common_prefix(&all).min(8);
    rewrite(b, leaf, &all, prefix);
}

#[test]
fn equal_keys_with_no_null_column_are_a_unique_violation() {
    let mut b = load(COMP);
    let (f, _) = unique_pair(&b);
    repeat_first_key(&mut b, f.leaves[0]);
    let rep = run(&b);
    assert!(
        has(&rep, E, FindingKind::IndexUnique),
        "{:#?}",
        rep.findings
    );
    assert!(!has(
        &rep,
        Severity::Unchecked,
        FindingKind::IndexUniqueUnchecked
    ));
}

#[test]
fn equal_keys_with_some_null_columns_are_unchecked() {
    let mut b = load(COMP);
    let (f, ptrs) = unique_pair(&b);
    repeat_first_key(&mut b, f.leaves[0]);
    // The first key column is null in both rows, the second is not.
    let col = f.idx.cols[0].0;
    for p in ptrs {
        null_out(&mut b, p, col);
    }
    let rep = run_all(&b);
    assert!(
        has(&rep, Severity::Unchecked, FindingKind::IndexUniqueUnchecked),
        "{:#?}",
        rep.findings
    );
    assert!(
        !has(&rep, E, FindingKind::IndexUnique),
        "{:#?}",
        rep.findings
    );
}

#[test]
fn equal_keys_with_every_column_null_may_repeat() {
    let mut b = load(COMP);
    let (f, ptrs) = unique_pair(&b);
    repeat_first_key(&mut b, f.leaves[0]);
    for p in ptrs {
        for &(col, _) in &f.idx.cols {
            null_out(&mut b, p, col);
        }
    }
    let rep = run_all(&b);
    assert!(
        !has(&rep, E, FindingKind::IndexUnique),
        "{:#?}",
        rep.findings
    );
    assert!(
        !has(&rep, Severity::Unchecked, FindingKind::IndexUniqueUnchecked),
        "{:#?}",
        rep.findings
    );
}

#[test]
fn node_whose_entries_all_point_outside_the_file() {
    let mut b = load(COMP);
    let f = two_leaf_index(&b);
    let pages = (b.len() / PS) as u32;
    let entries: Vec<Vec<u8>> = (0..250u32)
        .map(|k| {
            let mut e = vec![0x7F, 0x80, 0, (k >> 8) as u8, k as u8];
            e.extend_from_slice(&[0, 0, 1, 0]);
            e.extend_from_slice(&(pages + 1000 + k).to_be_bytes());
            e
        })
        .collect();
    rewrite(&mut b, f.idx.root, &entries, 0);
    // The walk enters nothing it was not allowed to and remembers nothing
    // beyond the file.
    let mut visited = BTreeSet::new();
    let mut r = reader(b.clone());
    let tree = btree::walk(&mut Pages::new(&mut r), &mut visited, f.idx.root);
    assert!(
        visited.iter().all(|&p| p < pages),
        "visited {} pages",
        visited.len()
    );
    assert!(tree.defects.len() <= 8, "{} defects", tree.defects.len());
    let rep = run(&b);
    let child_errors = rep
        .findings
        .iter()
        .filter(|x| x.kind == FindingKind::IndexChildPointer)
        .count();
    assert!((1..=8).contains(&child_errors), "{child_errors} findings");
    assert!(rep.findings.len() < 40, "{} findings", rep.findings.len());
}

fn unchecked_no_key_compared(rep: &FsckReport) -> bool {
    rep.findings.iter().any(|f| {
        f.severity == Severity::Unchecked
            && f.kind == FindingKind::IndexKeyUnchecked
            && f.detail.contains("no key was compared")
    })
}

#[test]
fn index_of_a_table_without_rows_is_verified_empty() {
    let rep = run_all(&load(IGNORE_NULLS));
    assert!(rep.stats.indexes_verified_empty > 0, "{:?}", rep.stats);
    assert!(!unchecked_no_key_compared(&rep), "{:#?}", rep.findings);
}

#[test]
fn entries_that_name_no_row_leave_the_keys_unchecked() {
    let mut b = load(COMP);
    let f = two_leaf_index(&b);
    for &leaf in &f.leaves {
        let mut all = fulls(&b, leaf);
        for e in &mut all {
            let n = e.len();
            // Every entry names page 1, which is no data page of the table.
            e[n - 4..n - 1].copy_from_slice(&[0, 0, 1]);
        }
        let prefix = common_prefix(&all).min(8);
        rewrite(&mut b, leaf, &all, prefix);
    }
    let rep = run_all(&b);
    assert!(unchecked_no_key_compared(&rep), "{:#?}", rep.findings);
    assert!(has(&rep, E, FindingKind::IndexRowPointer));
}

#[test]
fn live_rows_without_entries_leave_the_keys_unchecked() {
    let mut b = load(COMP);
    let f = two_leaf_index(&b);
    for &leaf in &f.leaves {
        rewrite(&mut b, leaf, &[], 0);
    }
    let rep = run_all(&b);
    assert!(unchecked_no_key_compared(&rep), "{:#?}", rep.findings);
    assert!(has(&rep, E, FindingKind::IndexCardinality));
    assert_eq!(rep.stats.indexes_verified_empty, 0, "{:?}", rep.stats);
}

#[test]
fn equal_keys_whose_rows_disagree_about_nulls_are_unchecked() {
    let mut b = load(COMP);
    let (f, ptrs) = unique_pair(&b);
    repeat_first_key(&mut b, f.leaves[0]);
    // Only the first row has every key column null.
    for &(col, _) in &f.idx.cols {
        null_out(&mut b, ptrs[0], col);
    }
    let rep = run_all(&b);
    assert!(
        has(&rep, Severity::Unchecked, FindingKind::IndexUniqueUnchecked),
        "{:#?}",
        rep.findings
    );
}

#[test]
fn a_node_that_names_more_pages_than_the_file_holds_stops_the_walk() {
    let mut b = load(COMP);
    let f = two_leaf_index(&b);
    // Every entry names a page inside the file that was entered already.
    let entries: Vec<Vec<u8>> = (0..250u32)
        .map(|k| {
            let mut e = vec![0x7F, 0x80, 0, (k >> 8) as u8, k as u8];
            e.extend_from_slice(&[0, 0, 1, 0]);
            e.extend_from_slice(&f.leaves[0].to_be_bytes());
            e
        })
        .collect();
    rewrite(&mut b, f.idx.root, &entries, 0);
    let rep = run(&b);
    let details: Vec<&str> = rep
        .findings
        .iter()
        .filter(|x| x.kind == FindingKind::IndexChildPointer)
        .map(|x| x.detail.as_str())
        .collect();
    assert!(
        details
            .iter()
            .any(|d| d.contains("names more pages than the file holds")),
        "{details:#?}"
    );
    assert!(
        details
            .iter()
            .any(|d| d.contains("more tree defects of this kind not listed")),
        "{details:#?}"
    );
    assert!(details.len() <= 8, "{} findings", details.len());
}

#[test]
fn an_empty_index_that_gains_an_entry_is_not_verified_empty() {
    let b = load(IGNORE_NULLS);
    let base = run_all(&b).stats.indexes_verified_empty;
    let mut hit = false;
    for f in indexes(&b) {
        if f.leaves.len() != 1 || !fulls(&b, f.leaves[0]).is_empty() {
            continue;
        }
        let mut c = b.clone();
        let mut entry = vec![0x7F, 0, 0, 0, 0];
        entry.extend_from_slice(&[0, 0, 1, 0]);
        rewrite(&mut c, f.leaves[0], &[entry], 0);
        let rep = run_all(&c);
        if rep.stats.indexes_verified_empty + 1 == base {
            assert!(unchecked_no_key_compared(&rep), "{:#?}", rep.findings);
            hit = true;
        }
    }
    assert!(hit, "an empty index that counted as verified empty");
}

const TEXT: u8 = 0x0A;
const LONG: u8 = 0x04;

#[test]
fn an_index_that_ignores_nulls_and_holds_no_all_null_row_is_verified_empty() {
    let b = load(IGNORE_NULLS);
    let base = run_all(&b).stats.indexes_verified_empty;
    let mut hit = false;
    for f in indexes(&b) {
        if f.idx.flags & 2 == 0 || f.leaves.len() != 1 {
            continue;
        }
        let ptrs: Vec<u32> = {
            let ip =
                btree::parse_page(&b[f.leaves[0] as usize * PS..(f.leaves[0] as usize + 1) * PS]);
            ip.entries.iter().map(Entry::ptr).collect()
        };
        if ptrs.is_empty() {
            continue;
        }
        // Every row that was indexed gets all key columns null, and the index
        // loses its entries: the rows are skipped, as Access would.
        let mut c = b.clone();
        for p in ptrs {
            for &(col, _) in &f.idx.cols {
                null_out(&mut c, p, col);
            }
        }
        rewrite(&mut c, f.leaves[0], &[], 0);
        // The fixture's key columns are text, which has no key encoder; the
        // columns become Long so that the keys of the index are checkable.
        let page = f.tdef as usize * PS;
        for &(col, _) in &f.idx.cols {
            let at: Vec<usize> = (page..page + PS - 7)
                .filter(|&p| c[p] == TEXT && u16_at(&c, p + 5) == col)
                .collect();
            if let [p] = at[..] {
                c[p] = LONG;
            }
        }
        let rep = run_all(&c);
        if rep.stats.indexes_verified_empty > base {
            hit = true;
        }
    }
    assert!(
        hit,
        "an index whose rows are all skipped counted as verified empty"
    );
}

// --- B0: the layout of the live trees of the corpus ----------------------------

/// The pages of one walked tree, copied out, so the census assertions run on
/// the real tree and on a mutated scratch copy alike.
#[derive(Clone)]
struct Image {
    root: u32,
    pages: BTreeMap<u32, Vec<u8>>,
}

/// Cohort-wide counts of what the census saw.
#[derive(Default, Debug)]
struct Census {
    files: BTreeSet<PathBuf>,
    indexes: u64,
    leaves: u64,
    nodes: u64,
    empty_leaves: u64,
    /// Leaves with entries by `pc` against the E2 bound.
    pc_at_bound: u64,
    pc_zero: u64,
    pc_short: u64,
    /// Node pages by the same measure (printed only).
    node_pc_at_bound: u64,
    node_pc_zero: u64,
    node_pc_short: u64,
    /// Leaves with a successor, and those whose successor is a higher page.
    leaves_chained: u64,
    next_above: u64,
    /// Non-root levels of more than one page, of leaves and of nodes.
    chained_leaf_levels: u64,
    chained_node_levels: u64,
}

impl Census {
    fn add(&mut self, o: &Census) {
        self.files.extend(o.files.iter().cloned());
        self.indexes += o.indexes;
        self.leaves += o.leaves;
        self.nodes += o.nodes;
        self.empty_leaves += o.empty_leaves;
        self.pc_at_bound += o.pc_at_bound;
        self.pc_zero += o.pc_zero;
        self.pc_short += o.pc_short;
        self.node_pc_at_bound += o.node_pc_at_bound;
        self.node_pc_zero += o.node_pc_zero;
        self.node_pc_short += o.node_pc_short;
        self.leaves_chained += o.leaves_chained;
        self.next_above += o.next_above;
        self.chained_leaf_levels += o.chained_leaf_levels;
        self.chained_node_levels += o.chained_node_levels;
    }
}

fn common_prefix2(a: &[u8], b: &[u8]) -> usize {
    a.iter().zip(b).take_while(|(x, y)| x == y).count()
}

/// E2's bound: `min(cp(first full entry, last full entry), shortest key)`.
/// `None` for a page without entries.
fn pc_bound(ip: &btree::IndexPage) -> Option<usize> {
    let fulls: Vec<Vec<u8>> = ip.entries.iter().map(|e| full_bytes(e, ip.node)).collect();
    let (first, last) = (fulls.first()?, fulls.last()?);
    let shortest = ip.entries.iter().map(|e| e.key.len()).min()?;
    Some(common_prefix2(first, last).min(shortest))
}

/// The pages of the tree by level, left to right: the root, its children
/// (entries, then the tail), and so on. `Err` for a pointer out of the image.
fn levels(img: &Image) -> Result<Vec<Vec<u32>>, String> {
    fn go(
        img: &Image,
        page: u32,
        depth: usize,
        out: &mut Vec<Vec<u32>>,
        seen: &mut BTreeSet<u32>,
    ) -> Result<(), String> {
        if !seen.insert(page) {
            return Err(format!("page {page} is reached twice"));
        }
        let bytes = img
            .pages
            .get(&page)
            .ok_or(format!("page {page} is not in the tree"))?;
        if out.len() <= depth {
            out.push(Vec::new());
        }
        out[depth].push(page);
        let ip = btree::parse_page(bytes);
        if ip.node {
            for e in &ip.entries {
                go(img, e.child, depth + 1, out, seen)?;
            }
            if ip.tail != 0 {
                go(img, ip.tail, depth + 1, out, seen)?;
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    go(img, img.root, 0, &mut out, &mut BTreeSet::new())?;
    Ok(out)
}

/// E1, E2 (leaves, upper bound), E5 (counted), E6 and E7 on one tree. Returns
/// the failures, each starting with the name of the assertion.
fn census_tree(img: &Image, c: &mut Census) -> Vec<String> {
    let mut bad = Vec::new();
    c.indexes += 1;
    for (&page, bytes) in &img.pages {
        if bytes[8..12] != [0; 4] {
            bad.push(format!(
                "E1: page {page} has bytes 8..11 {:?}",
                &bytes[8..12]
            ));
        }
        let ip = btree::parse_page(bytes);
        for (kind, detail) in &ip.defects {
            bad.push(format!("parse: page {page}: {kind:?}: {detail}"));
        }
        let pc = usize::from(u16_at(bytes, 24));
        if ip.node {
            c.nodes += 1;
            if let Some(bound) = pc_bound(&ip) {
                match pc {
                    0 => c.node_pc_zero += 1,
                    p if p == bound => c.node_pc_at_bound += 1,
                    _ => c.node_pc_short += 1,
                }
            }
            // E6: a separate rightmost child, never empty.
            if ip.tail == 0 {
                bad.push(format!("E6: node {page} has no tail pointer"));
            } else if ip.entries.iter().any(|e| e.child == ip.tail) {
                bad.push(format!(
                    "E6: tail {} of node {page} also has an entry",
                    ip.tail
                ));
            } else if let Some(t) = img.pages.get(&ip.tail) {
                if btree::parse_page(t).entries.is_empty() {
                    bad.push(format!("E6: tail {} of node {page} is empty", ip.tail));
                }
            } else {
                bad.push(format!(
                    "E6: tail {} of node {page} is not in the tree",
                    ip.tail
                ));
            }
            if ip.level == 0 {
                bad.push(format!("E7: node {page} is at level 0"));
            }
        } else {
            c.leaves += 1;
            if ip.tail != 0 || ip.level != 0 {
                bad.push(format!(
                    "E7: leaf {page} has tail {} and level {}",
                    ip.tail, ip.level
                ));
            }
            if ip.next != 0 {
                c.leaves_chained += 1;
                if ip.next > page {
                    c.next_above += 1;
                }
            }
            match pc_bound(&ip) {
                None => c.empty_leaves += 1,
                Some(bound) => {
                    if pc > bound {
                        bad.push(format!(
                            "E2: leaf {page} has pc {pc} above its bound {bound}"
                        ));
                    }
                    match pc {
                        0 => c.pc_zero += 1,
                        p if p == bound => c.pc_at_bound += 1,
                        _ => c.pc_short += 1,
                    }
                }
            }
        }
    }
    // E7: the root has no neighbours; every other level is one chain.
    match levels(img) {
        Err(e) => bad.push(format!("E7: {e}")),
        Ok(levels) => {
            for (depth, pages) in levels.iter().enumerate() {
                for (i, &page) in pages.iter().enumerate() {
                    let b = &img.pages[&page];
                    let want_prev = if i == 0 { 0 } else { pages[i - 1] };
                    let want_next = pages.get(i + 1).copied().unwrap_or(0);
                    let (prev, next) = (u32_at(b, 12), u32_at(b, 16));
                    if prev != want_prev || next != want_next {
                        bad.push(format!(
                            "E7: page {page} (level depth {depth}, position {i}) has prev {prev} \
                             next {next}, wanted {want_prev} and {want_next}"
                        ));
                    }
                }
                if depth > 0 && pages.len() > 1 {
                    if img.pages[&pages[0]][0] == btree::TYPE_NODE {
                        c.chained_node_levels += 1;
                    } else {
                        c.chained_leaf_levels += 1;
                    }
                }
            }
        }
    }
    bad
}

/// What one pass over the corpus found.
struct Scan {
    cohorts: BTreeMap<String, Census>,
    failures: Vec<String>,
    /// Real trees for the teeth: a leaf with one entry, a level-2 tree whose
    /// level 1 is chained, and any tree with a node root.
    one_entry_leaf: Option<(Image, u32)>,
    chained_level_1: Option<Image>,
    node_root: Option<Image>,
}

fn scan() -> &'static Scan {
    static SCAN: OnceLock<Scan> = OnceLock::new();
    SCAN.get_or_init(|| {
        let mut s = Scan {
            cohorts: BTreeMap::new(),
            failures: Vec::new(),
            one_entry_leaf: None,
            chained_level_1: None,
            node_root: None,
        };
        let mut cur: Option<(PathBuf, crate::file::PageReader, BTreeSet<u32>)> = None;
        for_each_table(|version, t| {
            if cur.as_ref().map(|c| &c.0) != Some(&t.path) {
                let r = crate::file::PageReader::open(&t.path).expect("open");
                cur = Some((t.path.clone(), r, BTreeSet::new()));
            }
            let (_, reader, visited) = cur.as_mut().unwrap();
            let mut pc = Pages::new(reader);
            let cohort = s.cohorts.entry(format!("{version:?}")).or_default();
            cohort.files.insert(t.path.clone());
            for idx in &t.raw.real_idxs {
                // MSysObjects is also in the catalog: a tree is counted once.
                if !matches!(pc.page_type(idx.root), Ok(3 | 4)) || visited.contains(&idx.root) {
                    continue;
                }
                let tree = btree::walk(&mut pc, visited, idx.root);
                let at = format!("{} {} root {}", t.file, t.def.name, idx.root);
                for d in &tree.defects {
                    s.failures.push(format!(
                        "{at}: walk defect {:?} page {}: {}",
                        d.kind, d.page, d.detail
                    ));
                }
                let img = Image {
                    root: idx.root,
                    pages: tree
                        .pages
                        .iter()
                        .map(|&p| (p, pc.get(p).expect("page").bytes.clone()))
                        .collect(),
                };
                let cohort = s.cohorts.get_mut(&format!("{version:?}")).unwrap();
                for f in census_tree(&img, cohort) {
                    s.failures.push(format!("{at}: {f}"));
                }
                if s.one_entry_leaf.is_none() {
                    let one = img.pages.iter().find(|(_, b)| {
                        let ip = btree::parse_page(b);
                        !ip.node && ip.entries.len() == 1
                    });
                    if let Some((&leaf, _)) = one {
                        s.one_entry_leaf = Some((img.clone(), leaf));
                    }
                }
                let lv = levels(&img).expect("walked tree");
                if s.chained_level_1.is_none() && lv.len() >= 3 && lv[1].len() >= 2 {
                    s.chained_level_1 = Some(img.clone());
                }
                if s.node_root.is_none() && img.pages[&img.root][0] == btree::TYPE_NODE {
                    s.node_root = Some(img);
                }
            }
        });
        s
    })
}

#[test]
fn index_layout_census() {
    let s = scan();
    let mut total = Census::default();
    println!(
        "cohort   files indexes  leaves(empty)  nodes | leaf pc: =bound  =0  0<pc<bound | \
         node pc: =bound  =0  short | next>page/chained | chained levels: leaf node"
    );
    for (name, c) in &s.cohorts {
        println!(
            "{name:7} {:6} {:7} {:7}({:4}) {:6} | {:15} {:5} {:6} | {:16} {:5} {:6} | {:6}/{:<8} | {:20} {:4}",
            c.files.len(),
            c.indexes,
            c.leaves,
            c.empty_leaves,
            c.nodes,
            c.pc_at_bound,
            c.pc_zero,
            c.pc_short,
            c.node_pc_at_bound,
            c.node_pc_zero,
            c.node_pc_short,
            c.next_above,
            c.leaves_chained,
            c.chained_leaf_levels,
            c.chained_node_levels,
        );
        total.add(c);
    }
    println!(
        "total   {:6} {:7} {:7}({:4}) {:6} | {:15} {:5} {:6} | {:16} {:5} {:6} | {:6}/{:<8} | {:20} {:4}",
        total.files.len(),
        total.indexes,
        total.leaves,
        total.empty_leaves,
        total.nodes,
        total.pc_at_bound,
        total.pc_zero,
        total.pc_short,
        total.node_pc_at_bound,
        total.node_pc_zero,
        total.node_pc_short,
        total.next_above,
        total.leaves_chained,
        total.chained_leaf_levels,
        total.chained_node_levels,
    );
    println!(
        "E5: {} of {} leaves with a successor have next > page ({:.2}%)",
        total.next_above,
        total.leaves_chained,
        100.0 * total.next_above as f64 / total.leaves_chained.max(1) as f64
    );
    assert!(
        s.failures.is_empty(),
        "{} failures, first 20: {:#?}",
        s.failures.len(),
        &s.failures[..s.failures.len().min(20)]
    );
    // The corpus must be there, not skipped.
    for (name, floor) in [("Jet4", 40), ("Ace12", 25), ("Ace14", 20)] {
        let n = s.cohorts.get(name).map_or(0, |c| c.files.len());
        assert!(n >= floor, "{name}: {n} files, floor {floor}");
    }
    assert!(total.leaves > 5000 && total.nodes > 50, "{total:?}");
    // E5 floor: Access almost always allocates leaves in ascending order.
    assert!(
        total.next_above * 100 >= total.leaves_chained * 99,
        "E5: {} of {}",
        total.next_above,
        total.leaves_chained
    );
}

fn first_failure(img: &Image, tag: &str) -> Option<String> {
    census_tree(img, &mut Census::default())
        .into_iter()
        .find(|f| f.starts_with(tag))
}

#[track_caller]
fn assert_census_clean(img: &Image) {
    let bad = census_tree(img, &mut Census::default());
    assert!(bad.is_empty(), "the unmutated tree fails: {bad:?}");
}

#[test]
fn census_teeth_leaf_pc_above_the_bound() {
    let (img, leaf) = scan().one_entry_leaf.clone().expect("a one-entry leaf");
    assert_census_clean(&img);
    let ip = btree::parse_page(&img.pages[&leaf]);
    let bound = pc_bound(&ip).expect("entries");
    let mut bad = img.clone();
    put_u16(bad.pages.get_mut(&leaf).unwrap(), 24, bound as u16 + 1);
    assert!(first_failure(&bad, "E2").is_some());
    // The bound itself is allowed.
    let mut ok = img;
    put_u16(ok.pages.get_mut(&leaf).unwrap(), 24, bound as u16);
    assert_census_clean(&ok);
}

#[test]
fn census_teeth_root_with_a_neighbour() {
    let img = scan().node_root.clone().expect("a node root");
    assert_census_clean(&img);
    for (off, name) in [(12, "prev"), (16, "next")] {
        let mut bad = img.clone();
        put_u32(bad.pages.get_mut(&img.root).unwrap(), off, 7);
        assert!(first_failure(&bad, "E7").is_some(), "root {name}");
    }
}

#[test]
fn census_teeth_broken_level_1_chain() {
    let img = scan().chained_level_1.clone().expect("a chained level 1");
    assert_census_clean(&img);
    let lv = levels(&img).unwrap();
    let (a, b) = (lv[1][0], lv[1][1]);
    // The next pointer cut, the prev pointer wrong, the first node pointing back.
    for (page, off, value) in [(a, 16, 0), (b, 12, 0), (a, 12, b)] {
        let mut bad = img.clone();
        put_u32(bad.pages.get_mut(&page).unwrap(), off, value);
        assert!(first_failure(&bad, "E7").is_some(), "page {page} +{off}");
    }
}

#[test]
fn census_teeth_bytes_8_to_11() {
    let img = scan().node_root.clone().expect("a node root");
    for page in img.pages.keys().copied().collect::<Vec<_>>() {
        let mut bad = img.clone();
        bad.pages.get_mut(&page).unwrap()[9] = 1;
        assert!(first_failure(&bad, "E1").is_some(), "page {page}");
    }
}

#[test]
fn census_teeth_node_tail() {
    let img = scan().node_root.clone().expect("a node root");
    let root = img.root;
    let ip = btree::parse_page(&img.pages[&root]);
    let mut none = img.clone();
    put_u32(none.pages.get_mut(&root).unwrap(), 20, 0);
    assert!(first_failure(&none, "E6").is_some(), "tail 0");
    let mut dup = img.clone();
    put_u32(dup.pages.get_mut(&root).unwrap(), 20, ip.entries[0].child);
    assert!(
        first_failure(&dup, "E6").is_some(),
        "tail also has an entry"
    );
}

#[test]
fn census_teeth_leaf_with_a_tail() {
    let (img, leaf) = scan().one_entry_leaf.clone().expect("a one-entry leaf");
    let mut bad = img.clone();
    put_u32(bad.pages.get_mut(&leaf).unwrap(), 20, 3);
    assert!(first_failure(&bad, "E7").is_some(), "leaf tail");
    let mut bad = img;
    bad.pages.get_mut(&leaf).unwrap()[26] = 1;
    assert!(first_failure(&bad, "E7").is_some(), "leaf level");
}

// --- B0: GUID keys ---------------------------------------------------------------

/// A GUID-keyed index of the corpus whose columns are all encodable.
struct GuidIndex {
    version: String,
    path: PathBuf,
    table: String,
    root: u32,
    cols: Vec<KeyColumn>,
    col_defs: Vec<crate::table::ColumnDef>,
    has_var: bool,
}

#[test]
fn guid_keys_match_corpus() {
    use crate::format::ColumnType;
    assert_eq!(KeyType::of(&ColumnType::Guid), Some(KeyType::Guid));
    let mut found: Vec<GuidIndex> = Vec::new();
    let mut other_guid = 0;
    for_each_table(|version, t| {
        for idx in &t.raw.real_idxs {
            let cols: Vec<_> = idx
                .cols
                .iter()
                .map(|&(n, o)| (t.def.columns.iter().find(|c| c.col_num == n).unwrap(), o))
                .collect();
            if !cols.iter().any(|(c, _)| c.col_type == ColumnType::Guid) {
                continue;
            }
            let keyed: Option<Vec<KeyColumn>> = cols
                .iter()
                .map(|(c, o)| {
                    KeyType::of(&c.col_type)
                        .filter(|_| !c.is_calculated)
                        .map(|ty| KeyColumn {
                            ty,
                            ascending: o & 1 != 0,
                        })
                })
                .collect();
            match keyed {
                Some(cols_k) => found.push(GuidIndex {
                    version: format!("{version:?}"),
                    path: t.path.clone(),
                    table: t.def.name.clone(),
                    root: idx.root,
                    cols: cols_k,
                    col_defs: cols.iter().map(|(c, _)| (*c).clone()).collect(),
                    has_var: t.def.columns.iter().any(|c| !c.is_fixed),
                }),
                None => other_guid += 1,
            }
        }
    });
    // Compare every entry of every such index with the key its row encodes.
    let mut per_cohort: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    let mut by_file: BTreeMap<PathBuf, Vec<&GuidIndex>> = BTreeMap::new();
    for g in &found {
        by_file.entry(g.path.clone()).or_default().push(g);
    }
    for (path, list) in &by_file {
        let bytes = std::fs::read(path).unwrap();
        let rep = run_all(&bytes);
        let mut r = reader(bytes.clone());
        let mut pc = Pages::new(&mut r);
        for g in list {
            let tree = btree::walk(&mut pc, &mut BTreeSet::new(), g.root);
            assert!(tree.defects.is_empty(), "{}", path.display());
            let refs: Vec<&crate::table::ColumnDef> = g.col_defs.iter().collect();
            let mut entries = 0;
            for &leaf in &tree.leaves {
                let ip = btree::parse_page(&pc.get(leaf).unwrap().bytes);
                for e in &ip.entries {
                    entries += 1;
                    let row = pc
                        .row(e.ptr())
                        .unwrap_or_else(|why| panic!("{} {}: {why}", path.display(), g.table));
                    let raw = rows::key_columns(row.bytes(), g.has_var, &refs)
                        .unwrap_or_else(|d| panic!("{} {}: {}", path.display(), g.table, d.detail));
                    let want = keys::encode(&g.cols, &raw).expect("encode");
                    assert_eq!(
                        e.key,
                        want,
                        "{} {} entry {:#x}",
                        path.display(),
                        g.table,
                        e.ptr()
                    );
                }
            }
            let c = per_cohort.entry(g.version.clone()).or_default();
            c.0 += 1;
            c.1 += entries;
            // And fsck now compares the keys: no unchecked note, no mismatch.
            for f in &rep.findings {
                if f.object.as_deref() == Some(g.table.as_str()) {
                    assert!(
                        !(f.kind == super::FindingKind::IndexKeyUnchecked
                            && f.page == Some(g.root)),
                        "{} {}: {f:#?}",
                        path.display(),
                        g.table
                    );
                    assert_ne!(
                        f.kind,
                        super::FindingKind::IndexKeyMismatch,
                        "{} {}",
                        path.display(),
                        g.table
                    );
                }
            }
        }
    }
    println!(
        "GUID-keyed indexes that are fully encodable (indexes, entries) per cohort: {per_cohort:?}; \
         GUID indexes with a text column, still unchecked: {other_guid}"
    );
    for cohort in ["Jet4", "Ace12", "Ace14"] {
        let (n, entries) = per_cohort.get(cohort).copied().unwrap_or_default();
        assert!(
            n >= 2 && entries >= 6,
            "{cohort}: {n} indexes, {entries} entries"
        );
    }
}

#[test]
fn a_guid_key_that_differs_from_its_row_is_a_mismatch() {
    // Table13 of testIndexCodes is keyed by a GUID in the first fixed column.
    let mut b = load("V2000/testIndexCodesV2000.mdb");
    let rep = run_all(&b);
    let tdef = tdef_page(&b, &rep, "Table13");
    let mut r = reader(b.clone());
    let mut pc = Pages::new(&mut r);
    let raw = tdef_raw::parse(&mut pc, tdef).expect("tdef");
    let idx = raw
        .real_idxs
        .iter()
        .find(|i| i.cols.len() == 1 && i.cols[0].1 & 1 != 0)
        .expect("the ascending GUID index");
    let table13 = |rep: &FsckReport, kind: FindingKind| {
        rep.findings
            .iter()
            .any(|f| f.kind == kind && f.object.as_deref() == Some("Table13"))
    };
    let unchecked_here = |rep: &FsckReport| {
        rep.findings.iter().any(|f| {
            f.kind == FindingKind::IndexKeyUnchecked
                && f.object.as_deref() == Some("Table13")
                && f.page == Some(idx.root)
        })
    };
    assert!(!unchecked_here(&rep));
    assert!(!table13(&rep, FindingKind::IndexKeyMismatch));
    let tree = btree::walk(&mut pc, &mut BTreeSet::new(), idx.root);
    let leaf = pc.get(tree.leaves[0]).unwrap();
    let e = btree::parse_page(&leaf.bytes).entries[0].clone();
    let row = pc.row(e.ptr()).unwrap();
    let at = e.data_page as usize * PS + row.slot.start + 2 + 3;
    b[at] ^= 0x10;
    let rep = run_all(&b);
    assert!(
        rep.findings
            .iter()
            .any(|f| f.kind == FindingKind::IndexKeyMismatch
                && f.object.as_deref() == Some("Table13")),
        "{:#?}",
        rep.findings
    );
}

// ---- B2: IGNORE_NULLS rules and the `checked` flag of the gate scope ----

/// The `IGNORE_NULLS` tables of `testIndexProperties*`, per cohort.
const IGNORE_NULLS_FILES: [&str; 4] = [
    "V2000/testIndexPropertiesV2000.mdb",
    "V2003/testIndexPropertiesV2003.mdb",
    "V2007/testIndexPropertiesV2007.accdb",
    "V2010/testIndexPropertiesV2010.accdb",
];

fn findings_of<'r>(rep: &'r FsckReport, table: &str, i: u16) -> Vec<&'r super::Finding> {
    rep.findings
        .iter()
        .filter(|f| f.object.as_deref() == Some(table) && f.index == Some(i))
        .collect()
}

#[test]
fn ignore_nulls_all_null_rule_is_verified() {
    for file in IGNORE_NULLS_FILES {
        let rep = run_all(&load(file));
        let mut seen = 0;
        for (table, i) in rep.index_scopes.keys() {
            if !table.starts_with("TableIgnoreNulls") {
                continue;
            }
            seen += 1;
            // The count rule holds, so neither a cardinality error nor the
            // old "unchecked" note is left for these indexes.
            for f in findings_of(&rep, table, *i) {
                assert!(
                    !matches!(
                        f.kind,
                        FindingKind::IndexCardinality | FindingKind::IndexCardinalityUnchecked
                    ),
                    "{file} {table} {i}: {f:?}"
                );
            }
        }
        assert!(seen >= 8, "{file}: {seen} scopes");
        assert!(
            rep.findings.iter().all(|f| f.severity != E),
            "{file}: {:#?}",
            rep.findings
        );
        assert!(
            !has(
                &rep,
                Severity::Unchecked,
                FindingKind::IndexCardinalityUnchecked
            ),
            "{file}"
        );
        // The keys of these indexes are text, which P3a cannot encode, so
        // IndexKeyUnchecked stays. The `_temp` tables hold no rows: their
        // indexes are verified empty and `checked`. The others are not
        // `checked` (fail-closed until P3b); an IGNORE_NULLS index with
        // encodable keys is checked in B3, which builds one.
        for ((table, i), scope) in &rep.index_scopes {
            if !table.starts_with("TableIgnoreNulls") {
                continue;
            }
            assert!(
                findings_of(&rep, table, *i)
                    .iter()
                    .all(|f| f.kind == FindingKind::IndexKeyUnchecked),
                "{file} {table} {i}"
            );
            assert_eq!(
                scope.checked,
                table.ends_with("_temp"),
                "{file} {table} {i}"
            );
        }
    }
}

/// The non-empty indexes that ignore nulls and sit on one leaf.
fn ignoring_indexes(b: &[u8]) -> Vec<Found> {
    indexes(b)
        .into_iter()
        .filter(|f| {
            f.idx.flags & 2 != 0 && f.leaves.len() == 1 && !fulls(b, f.leaves[0]).is_empty()
        })
        .collect()
}

#[test]
fn ignore_nulls_wrong_count_is_error() {
    let b = load(IGNORE_NULLS);
    let found = ignoring_indexes(&b);
    assert!(!found.is_empty());
    for f in found {
        let mut all = fulls(&b, f.leaves[0]);
        all.pop();
        let mut c = b.clone();
        rewrite(&mut c, f.leaves[0], &all, 0);
        let rep = run_all(&c);
        let hits: Vec<_> = rep
            .findings
            .iter()
            .filter(|x| {
                x.severity == E
                    && x.kind == FindingKind::IndexCardinality
                    && x.detail.contains("ignores nulls")
            })
            .collect();
        assert_eq!(hits.len(), 1, "{:#?}", rep.findings);
        assert!(!rep
            .findings
            .iter()
            .any(|x| x.kind == FindingKind::IndexCardinalityUnchecked
                && x.index == hits[0].index
                && x.object == hits[0].object));
    }
}

#[test]
fn ignore_nulls_all_null_entry_row_is_error() {
    // The entry rule on a byte edit: the row of an entry loses every key
    // column, but the index keeps the entry.
    let b = load(IGNORE_NULLS);
    let found = ignoring_indexes(&b);
    assert!(!found.is_empty());
    for f in found {
        let ip = btree::parse_page(&b[f.leaves[0] as usize * PS..(f.leaves[0] as usize + 1) * PS]);
        let mut c = b.clone();
        for &(col, _) in &f.idx.cols {
            null_out(&mut c, ip.entries[0].ptr(), col);
        }
        let rep = run_all(&c);
        assert!(
            rep.findings.iter().any(|x| x.severity == E
                && x.kind == FindingKind::IndexCardinality
                && x.detail.contains("all null")),
            "{:#?}",
            rep.findings
        );
    }
}

/// The scope flag of every index, as `(table, index) -> checked`.
fn checked_of(rep: &FsckReport, table: &str, i: u16) -> bool {
    rep.index_scopes[&(table.to_string(), i)].checked
}

/// Table-index pairs of a clean file that are `checked` and hold entries.
fn checked_with_entries(file: &str) -> Vec<(String, u16)> {
    let b = load(file);
    let rep = run_all(&b);
    let mut r = reader(b.clone());
    let mut pc = Pages::new(&mut r);
    let mut out = Vec::new();
    for ((t, i), s) in &rep.index_scopes {
        if !s.checked || !findings_of(&rep, t, *i).is_empty() {
            continue;
        }
        let tree = btree::walk(&mut pc, &mut BTreeSet::new(), s.root);
        let n: usize = tree
            .leaves
            .iter()
            .map(|&l| {
                btree::parse_page(&b[l as usize * PS..(l as usize + 1) * PS])
                    .entries
                    .len()
            })
            .sum();
        if n > 0 {
            out.push((t.clone(), *i));
        }
    }
    out
}

#[test]
fn clean_key_checked_corpus_index_is_checked_in_each_cohort() {
    // Jet4 (two versions), ACE12 and ACE14.
    for file in [
        "V2000/compIndexTestV2000.mdb",
        "V2003/compIndexTestV2003.mdb",
        "V2007/compIndexTestV2007.accdb",
        "V2010/compIndexTestV2010.accdb",
    ] {
        let found = checked_with_entries(file);
        assert!(!found.is_empty(), "{file}");
        let rep = run_all(&load(file));
        // Every index whose keys were compared with no finding is checked.
        assert!(
            rep.index_scopes.values().filter(|s| s.checked).count()
                >= rep.stats.indexes_key_checked as usize,
            "{file}"
        );
    }
}

/// `COMP` with a second node level: the root becomes level 2 over two
/// appended level-1 pages, each over one leaf. Returns the file and the two
/// new pages.
fn deepened(b: &[u8]) -> (Vec<u8>, [u32; 2]) {
    let f = two_leaf_index(b);
    let root = f.idx.root;
    let base = root as usize * PS;
    let ip = btree::parse_page(&b[base..base + PS]);
    assert_eq!(ip.entries.len(), 1, "a root of one entry and a tail");
    assert_eq!(ip.tail, f.leaves[1]);
    let mut c = b.to_vec();
    let first = c.len() / PS;
    let (n1, n2) = (first as u32, first as u32 + 1);
    for (n, prev, next, child) in [(n1, 0, n2, f.leaves[0]), (n2, n1, 0, f.leaves[1])] {
        let mut page = b[base..base + PS].to_vec();
        page[26] = 1;
        put_u32(&mut page, 12, prev);
        put_u32(&mut page, 16, next);
        put_u32(&mut page, 20, child);
        c.extend_from_slice(&page);
        rewrite(&mut c, n, &[], 0);
    }
    let mut entry = full_bytes(&ip.entries[0], true);
    let len = entry.len();
    entry[len - 4..].copy_from_slice(&n1.to_be_bytes());
    rewrite(&mut c, root, &[entry], 0);
    c[base + 26] = 2;
    put_u32(&mut c, base + 20, n2);
    (c, [n1, n2])
}

fn new_findings(base: &FsckReport, rep: &FsckReport) -> Vec<super::Finding> {
    rep.findings
        .iter()
        .filter(|f| !base.findings.contains(f))
        .cloned()
        .collect()
}

#[test]
fn checked_false_on_broken_node_chain() {
    let b = load(COMP);
    let f = two_leaf_index(&b);
    let table = {
        let rep = run(&b);
        rep.object_pages
            .keys()
            .find(|t| {
                rep.index_scopes.keys().any(|(n, _)| n == *t) && tdef_page(&b, &rep, t) == f.tdef
            })
            .cloned()
            .expect("table")
    };
    let rep0 = run_all(&b);
    let i = rep0
        .index_scopes
        .iter()
        .find(|((t, _), s)| *t == table && s.root == f.idx.root)
        .map(|((_, i), _)| *i)
        .expect("index");
    assert!(checked_of(&rep0, &table, i));

    let (chained, [n1, n2]) = deepened(&b);
    let tree = |bytes: &[u8]| {
        let mut r = reader(bytes.to_vec());
        let mut pc = Pages::new(&mut r);
        btree::walk(&mut pc, &mut BTreeSet::new(), f.idx.root)
    };
    let t = tree(&chained);
    assert!(t.defects.is_empty(), "the deepened tree is sound");
    assert!(t.node_chain_ok);
    let rep1 = run_all(&chained);
    assert!(
        checked_of(&rep1, &table, i),
        "{:#?}",
        new_findings(&rep0, &rep1)
    );

    // Each break of the chain: the walk says so, `checked` goes false, and
    // no finding is added to the report (the record is informational).
    let breaks = [
        ("first prev", n1, 12, 7),
        ("next", n1, 16, 0),
        ("prev", n2, 12, 0),
        ("last next", n2, 16, 7),
    ];
    for (what, page, field, value) in breaks {
        let mut c = chained.clone();
        put_u32(&mut c, page as usize * PS + field, value);
        let t = tree(&c);
        assert!(t.defects.is_empty(), "{what}");
        assert!(!t.node_chain_ok, "{what}");
        let rep = run_all(&c);
        assert!(!checked_of(&rep, &table, i), "{what}");
        assert_eq!(new_findings(&rep1, &rep), vec![], "{what}");
    }
}

#[test]
fn checked_false_on_tree_defect() {
    let b = load(COMP);
    let rep0 = run_all(&b);
    let f = two_leaf_index(&b);
    let i = rep0
        .index_scopes
        .iter()
        .find(|(_, s)| s.root == f.idx.root)
        .map(|((t, i), _)| (t.clone(), *i))
        .expect("index");
    assert!(checked_of(&rep0, &i.0, i.1));
    // A wrong free-space count on a leaf: a tree defect that leaves every
    // key, row pointer and the count as they were.
    let mut c = b.clone();
    let at = f.leaves[0] as usize * PS + 2;
    let free = u16_at(&c, at);
    put_u16(&mut c, at, free ^ 1);
    let rep = run_all(&c);
    assert!(
        has(&rep, E, FindingKind::IndexFreeSpace),
        "{:#?}",
        rep.findings
    );
    assert!(!checked_of(&rep, &i.0, i.1));
}

#[test]
fn checked_false_on_key_mismatch_and_on_wrong_count() {
    let b = load(COMP);
    let rep0 = run_all(&b);
    let f = two_leaf_index(&b);
    let (t, i) = rep0
        .index_scopes
        .iter()
        .find(|(_, s)| s.root == f.idx.root)
        .map(|((t, i), _)| (t.clone(), *i))
        .expect("index");
    assert!(checked_of(&rep0, &t, i));
    // The last key of the tree gains a byte: it differs from its row, and
    // the order and the node entries still hold.
    let mut c = b.clone();
    let mut all = fulls(&c, f.leaves[1]);
    let last = all.last_mut().expect("entries");
    let at = last.len() - 4;
    last.insert(at, 0x00);
    let prefix = common_prefix(&all).min(8);
    rewrite(&mut c, f.leaves[1], &all, prefix);
    let rep = run(&c);
    assert!(has(&rep, E, FindingKind::IndexKeyMismatch));
    assert_all_errors_in(&rep, &[FindingKind::IndexKeyMismatch]);
    assert!(!checked_of(&rep, &t, i));
    // A middle entry of the second leaf is gone: the count is not exact.
    let mut c = b.clone();
    let mut all = fulls(&c, f.leaves[1]);
    all.remove(1);
    let prefix = common_prefix(&all).min(8);
    rewrite(&mut c, f.leaves[1], &all, prefix);
    let rep = run(&c);
    assert_all_errors_in(&rep, &[FindingKind::IndexCardinality]);
    assert!(has(&rep, E, FindingKind::IndexCardinality));
    assert!(!checked_of(&rep, &t, i));
}
