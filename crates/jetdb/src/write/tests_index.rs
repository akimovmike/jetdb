//! Teeth for the PC-2 index checks: each test corrupts one property of an
//! index of a clean fixture in memory and expects the matching findings.

use std::collections::BTreeSet;

use super::btree::{self, Entry};
use super::pages::Pages;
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
fn indexes_that_ignore_nulls_report_their_counts() {
    let b = load(IGNORE_NULLS);
    let rep = run_all(&b);
    let notes: Vec<&str> = rep
        .findings
        .iter()
        .filter(|f| {
            f.kind == FindingKind::IndexCardinalityUnchecked
                && f.severity == Severity::Unchecked
                && f.object
                    .as_deref()
                    .is_some_and(|o| o.starts_with("TableIgnoreNulls"))
        })
        .map(|f| f.detail.as_str())
        .collect();
    // 11 rows of which one has every key column null (and six have one):
    // only the all-null row is left out of the index.
    assert!(
        notes.iter().any(|d| d.contains(
            "10 entries, 11 live rows, 1 rows with all key columns null, 6 with any \
             (rows with all key columns null are skipped)"
        )),
        "{notes:#?}"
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
