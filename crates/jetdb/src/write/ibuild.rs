//! The page builder of an index: the pages of a whole B-tree over sorted
//! entries, in the layout `btree.rs` parses and the corpus of Access shows
//! (docs/write-plan-p3a.md, Semantics 3 and evidence E1-E7).
//!
//! Leaves are packed greedily from the left; each node page holds one entry
//! per child but its last, which is the page's tail pointer. A node entry
//! carries the last entry of the whole subtree of its child.

use std::collections::BTreeSet;

use super::btree::{TYPE_LEAF, TYPE_NODE};
use super::keys::{self, KeyColumn, KeyType};
use super::pages::{Pages, FLAG_STUB, FLAG_TARGET, PAGE_SIZE};
use super::rows;
use super::tdef_raw::RawRealIdx;
use crate::format::ColumnType;
use crate::table::{ColumnDef, TableDef};

/// Where the entry mask starts.
const MASK: usize = 27;
/// Where the first entry starts.
const BODY: usize = 0x1E0;
/// Bytes of entries a page takes.
const BODY_LEN: usize = PAGE_SIZE - BODY;
/// Bytes after the key: a leaf entry has the row pointer (3 + 1), a node
/// entry the child page (4) as well.
const LEAF_TAIL: usize = 4;
const NODE_TAIL: usize = 8;

/// One entry of an index: the encoded key and the row it names.
#[cfg_attr(not(test), expect(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct IdxEntry {
    pub key: Vec<u8>,
    /// The data page in the upper three bytes, the row in the low one.
    pub ptr: u32,
}

/// The real-index flag: a row whose key columns are all null has no entry.
const FLAG_IGNORE_NULLS: u8 = 0x02;
/// Order byte of an index column: set for ascending.
const ORDER_ASCENDING: u8 = 0x01;

/// The entries an index must hold, from the live rows of the table whose
/// data pages are `owned`, sorted by `(key, ptr)`.
///
/// The walk is over the owned pages ascending, the slots of each ascending,
/// for the slots flagged 0 (a live row) or 0x4000 (a stub). A stub is the
/// header of a moved row: the key comes from its target (0x8000), the
/// pointer is the stub's own page and row (P2 L3). A target slot is never an
/// entry of its own. With IGNORE_NULLS (flag 0x02) a row whose key columns
/// are all null has none; a boolean is never null.
///
/// Key bytes come from the shared primitives `rows::key_columns` and
/// `keys::encode` only: nothing here is used by the checker (D5), which
/// derives what an entry must be from the other end, the tree.
///
/// Any row that cannot be read, or whose key cannot be encoded, is an error.
#[cfg_attr(not(test), expect(dead_code))]
pub(super) fn index_entries(
    pc: &mut Pages,
    owned: &BTreeSet<u32>,
    def: &TableDef,
    idx: &RawRealIdx,
) -> Result<Vec<IdxEntry>, String> {
    let mut cols: Vec<&ColumnDef> = Vec::with_capacity(idx.cols.len());
    let mut kcols: Vec<KeyColumn> = Vec::with_capacity(idx.cols.len());
    for &(num, order) in &idx.cols {
        let col = def
            .columns
            .iter()
            .find(|c| c.col_num == num)
            .ok_or_else(|| format!("index column {num} is not in the table"))?;
        if col.is_calculated {
            return Err(format!("index column {} is calculated", col.name));
        }
        let ty = KeyType::of(&col.col_type)
            .ok_or_else(|| format!("{:?} column {} has no key encoding", col.col_type, col.name))?;
        cols.push(col);
        kcols.push(KeyColumn {
            ty,
            ascending: order & ORDER_ASCENDING != 0,
        });
    }
    if cols.is_empty() {
        return Err("an index with no columns".to_string());
    }
    let has_var = def.columns.iter().any(|c| !c.is_fixed);
    // A boolean is its null-mask bit and never null.
    let nullable: Vec<u16> = cols
        .iter()
        .filter(|c| c.col_type != ColumnType::Boolean)
        .map(|c| c.col_num)
        .collect();
    let all_can_be_null = nullable.len() == cols.len();
    let skip_nulls = idx.flags & FLAG_IGNORE_NULLS != 0;

    let mut out = Vec::new();
    for &page in owned {
        let p = pc.get(page).map_err(|e| format!("page {page}: {e}"))?;
        let Some(data) = &p.data else {
            return Err(format!("page {page} is not a data page"));
        };
        for (slot, s) in data.slots.iter().enumerate() {
            if s.flags != 0 && s.flags != FLAG_STUB {
                continue;
            }
            let row_no = u8::try_from(slot).map_err(|_| format!("page {page} has row {slot}"))?;
            let ptr = page << 8 | u32::from(row_no);
            let head = pc.row(ptr)?;
            let target;
            let row: &[u8] = if s.flags == FLAG_STUB {
                let to = head
                    .bytes()
                    .get(..4)
                    .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                    .ok_or_else(|| format!("stub {ptr:#x} is shorter than a pointer"))?;
                if !owned.contains(&(to >> 8)) {
                    return Err(format!("stub {ptr:#x} points outside the table: {to:#x}"));
                }
                target = pc.row(to)?;
                if target.slot.flags != FLAG_TARGET {
                    return Err(format!(
                        "stub {ptr:#x} points at {to:#x}, flagged {:#x}, not a moved row",
                        target.slot.flags
                    ));
                }
                target.bytes()
            } else {
                head.bytes()
            };
            if skip_nulls && all_can_be_null {
                let nulls = rows::null_columns(row, has_var, &nullable)
                    .map_err(|d| format!("row {ptr:#x}: {}", d.detail))?;
                if nulls.iter().all(|&n| n) {
                    continue;
                }
            }
            let raw = rows::key_columns(row, has_var, &cols)
                .map_err(|d| format!("row {ptr:#x}: {}", d.detail))?;
            let key = keys::encode(&kcols, &raw).map_err(|e| format!("row {ptr:#x}: {e}"))?;
            out.push(IdxEntry { key, ptr });
        }
    }
    out.sort_by(|a, b| (&a.key, a.ptr).cmp(&(&b.key, b.ptr)));
    Ok(out)
}

/// Pages of one level: page `i` covers items `start..end` of the level
/// below (the entries, for leaves).
#[derive(Clone, Copy)]
struct Group {
    start: usize,
    end: usize,
}

fn common_prefix(a: &[u8], b: &[u8]) -> usize {
    a.iter().zip(b).take_while(|(x, y)| x == y).count()
}

/// The prefix count of a page: what the keys share with the first one, and
/// no more than the shortest key (the row pointer is never compressed).
fn prefix_len(keys: &[&[u8]]) -> usize {
    let Some(first) = keys.first() else { return 0 };
    let shared = keys
        .iter()
        .map(|k| common_prefix(first, k))
        .min()
        .unwrap_or(0);
    let shortest = keys.iter().map(|k| k.len()).min().unwrap_or(0);
    shared.min(shortest)
}

/// A page being filled: the size of its entries as the next one is added.
struct Fill<'a> {
    first: &'a [u8],
    tail: usize,
    /// Entries so far, the first included.
    count: usize,
    /// Full lengths of the entries after the first.
    later: usize,
    shared: usize,
    shortest: usize,
}

impl<'a> Fill<'a> {
    fn new(first: &'a [u8], tail: usize) -> Result<Self, String> {
        if first.len() + tail > BODY_LEN {
            return Err(format!(
                "an index entry of {} bytes does not fit an empty page of {BODY_LEN}",
                first.len() + tail
            ));
        }
        Ok(Self {
            first,
            tail,
            count: 1,
            later: 0,
            shared: first.len(),
            shortest: first.len(),
        })
    }

    /// Add `key` as the next entry if the page still holds it.
    fn try_add(&mut self, key: &'a [u8]) -> bool {
        let shared = self.shared.min(common_prefix(self.first, key));
        let shortest = self.shortest.min(key.len());
        let pc = shared.min(shortest);
        let later = self.later + key.len() + self.tail;
        let size = self.first.len() + self.tail + later - self.count * pc;
        if size > BODY_LEN {
            return false;
        }
        self.count += 1;
        self.later = later;
        self.shared = shared;
        self.shortest = shortest;
        true
    }
}

/// Leaves: each takes entries while they fit.
fn pack_leaves(keys: &[&[u8]]) -> Result<Vec<Group>, String> {
    let mut groups = Vec::new();
    let mut start = 0;
    while start < keys.len() {
        let mut fill = Fill::new(keys[start], LEAF_TAIL)?;
        let mut end = start + 1;
        while end < keys.len() && fill.try_add(keys[end]) {
            end += 1;
        }
        groups.push(Group { start, end });
        start = end;
    }
    Ok(groups)
}

/// Node pages over children whose subtrees end in `keys`. A page covers
/// `start..end`: an entry for each child but the last, which is the tail.
fn pack_nodes(keys: &[&[u8]]) -> Result<Vec<Group>, String> {
    let n = keys.len();
    let mut groups: Vec<Group> = Vec::new();
    let mut start = 0;
    while start < n {
        if start + 1 == n {
            // One child left would make a page with a tail and no entry, a
            // shape Access never writes: the page before gives up its last
            // entry, so its tail and the last child share a page.
            let prev = groups.pop().ok_or("a node level over one child")?;
            if prev.end - prev.start < 3 {
                return Err("entries too long to give every node page an entry".into());
            }
            Fill::new(keys[prev.end - 1], NODE_TAIL)?;
            groups.push(Group {
                start: prev.start,
                end: prev.end - 1,
            });
            groups.push(Group {
                start: prev.end - 1,
                end: n,
            });
            break;
        }
        let mut fill = Fill::new(keys[start], NODE_TAIL)?;
        let mut tail = start + 1;
        while tail + 1 < n && fill.try_add(keys[tail]) {
            tail += 1;
        }
        groups.push(Group {
            start,
            end: tail + 1,
        });
        start = tail + 1;
    }
    Ok(groups)
}

/// The pages of a tree, level by level from the leaves, and for each page the
/// index of the last entry of its subtree.
struct Plan {
    levels: Vec<Vec<Group>>,
    lasts: Vec<Vec<usize>>,
}

impl Plan {
    fn pages(&self) -> usize {
        self.levels.iter().map(Vec::len).sum()
    }
}

fn plan(entries: &[IdxEntry]) -> Result<Plan, String> {
    if entries.is_empty() {
        return Ok(Plan {
            levels: vec![vec![Group { start: 0, end: 0 }]],
            lasts: vec![vec![]],
        });
    }
    let keys: Vec<&[u8]> = entries.iter().map(|e| e.key.as_slice()).collect();
    let leaves = pack_leaves(&keys)?;
    let mut lasts = vec![leaves.iter().map(|g| g.end - 1).collect::<Vec<_>>()];
    let mut levels = vec![leaves];
    while lasts.last().is_some_and(|l| l.len() > 1) {
        let below = &lasts[lasts.len() - 1];
        let child_keys: Vec<&[u8]> = below.iter().map(|&i| keys[i]).collect();
        let groups = pack_nodes(&child_keys)?;
        let next = groups.iter().map(|g| below[g.end - 1]).collect();
        levels.push(groups);
        lasts.push(next);
    }
    Ok(Plan { levels, lasts })
}

/// How many pages [`build_tree`] makes of `entries`: the same packing, without
/// the pages. 0 where `build_tree` refuses the entries.
#[cfg_attr(not(test), expect(dead_code))]
pub(super) fn pages_needed(entries: &[IdxEntry]) -> usize {
    plan(entries).map_or(0, |p| p.pages())
}

fn full_entry(key: &[u8], ptr: u32, child: Option<u32>) -> Vec<u8> {
    let mut v = Vec::with_capacity(key.len() + NODE_TAIL);
    v.extend_from_slice(key);
    v.extend_from_slice(&(ptr >> 8).to_be_bytes()[1..]);
    v.push((ptr & 0xFF) as u8);
    if let Some(child) = child {
        v.extend_from_slice(&child.to_be_bytes());
    }
    v
}

/// What the header of an index page holds besides its entries.
struct Head {
    node: bool,
    level: u8,
    owner: u32,
    prev: u32,
    next: u32,
    tail: u32,
}

/// One page: the header, the entries with the prefix cut from all but the
/// first, the mask of entry ends and the free space.
fn page_image(head: &Head, keys: &[&[u8]], fulls: &[Vec<u8>]) -> Result<Vec<u8>, String> {
    let pc = prefix_len(keys);
    let mut page = vec![0u8; PAGE_SIZE];
    page[0] = if head.node { TYPE_NODE } else { TYPE_LEAF };
    page[1] = 1;
    page[4..8].copy_from_slice(&head.owner.to_le_bytes());
    page[12..16].copy_from_slice(&head.prev.to_le_bytes());
    page[16..20].copy_from_slice(&head.next.to_le_bytes());
    page[20..24].copy_from_slice(&head.tail.to_le_bytes());
    page[24..26].copy_from_slice(&(pc as u16).to_le_bytes());
    page[26] = head.level;
    let mut end = 0;
    for (i, full) in fulls.iter().enumerate() {
        let stored = if i == 0 { &full[..] } else { &full[pc..] };
        if end + stored.len() > BODY_LEN {
            return Err("the entries of a page do not fit it".into());
        }
        page[BODY + end..BODY + end + stored.len()].copy_from_slice(stored);
        end += stored.len();
        page[MASK + end / 8] |= 1 << (end % 8);
    }
    let free = PAGE_SIZE - (BODY + end);
    page[2..4].copy_from_slice(&(free as u16).to_le_bytes());
    Ok(page)
}

/// The pages of the tree over `entries`, sorted by `(key, ptr)`, owned by the
/// table definition page `owner`, as `(page number, image)` in the order of
/// `page_numbers`, which holds [`pages_needed`] numbers: the first is the
/// root, the others go to the leaves left to right, then to each node level
/// from the bottom up.
#[cfg_attr(not(test), expect(dead_code))]
pub(super) fn build_tree(
    entries: &[IdxEntry],
    owner: u32,
    page_numbers: &[u32],
) -> Result<Vec<(u32, Vec<u8>)>, String> {
    if let Some(w) = entries
        .windows(2)
        .find(|w| (&w[0].key, w[0].ptr) >= (&w[1].key, w[1].ptr))
    {
        return Err(format!(
            "index entries are not in ascending order at pointer {:#x}",
            w[1].ptr
        ));
    }
    let plan = plan(entries)?;
    let total = plan.pages();
    if page_numbers.len() != total {
        return Err(format!(
            "the tree takes {total} pages, {} page numbers were given",
            page_numbers.len()
        ));
    }
    // Build order is leaves first and the root last; the root takes the first
    // number given.
    let number = |flat: usize| {
        if flat + 1 == total {
            page_numbers[0]
        } else {
            page_numbers[flat + 1]
        }
    };
    let mut numbers: Vec<Vec<u32>> = Vec::new();
    let mut flat = 0;
    for level in &plan.levels {
        numbers.push((0..level.len()).map(|i| number(flat + i)).collect());
        flat += level.len();
    }
    let root_level = plan.levels.len() - 1;
    let mut out: Vec<(u32, Vec<u8>)> = Vec::with_capacity(total);
    for (li, level) in plan.levels.iter().enumerate() {
        for (gi, g) in level.iter().enumerate() {
            let chained = li != root_level;
            let mut head = Head {
                node: li > 0,
                level: li as u8,
                owner,
                prev: if chained && gi > 0 {
                    numbers[li][gi - 1]
                } else {
                    0
                },
                next: if chained {
                    numbers[li].get(gi + 1).copied().unwrap_or(0)
                } else {
                    0
                },
                tail: 0,
            };
            let (keys, fulls): (Vec<&[u8]>, Vec<Vec<u8>>) = if li == 0 {
                entries[g.start..g.end]
                    .iter()
                    .map(|e| (e.key.as_slice(), full_entry(&e.key, e.ptr, None)))
                    .unzip()
            } else {
                head.tail = numbers[li - 1][g.end - 1];
                (g.start..g.end - 1)
                    .map(|c| {
                        let e = &entries[plan.lasts[li - 1][c]];
                        (
                            e.key.as_slice(),
                            full_entry(&e.key, e.ptr, Some(numbers[li - 1][c])),
                        )
                    })
                    .unzip()
            };
            out.push((numbers[li][gi], page_image(&head, &keys, &fulls)?));
        }
    }
    // The order of `page_numbers`: the root, then the rest as built.
    out.rotate_right(1);
    Ok(out)
}
