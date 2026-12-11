//! Read-only reader of one index B-tree of a Jet4/ACE file: the strict parse
//! of an index page and a bounded walk of a whole tree.
//!
//! Page layout: docs/write-format-notes.md, "Index pages". The walk checks
//! the structure only (levels, free space, prefix counts, order, node entries
//! against the last entry of their child, the leaf chain); what the entries
//! mean for the table is checked by the caller.

use std::collections::{BTreeMap, BTreeSet};

use super::fsck::FindingKind;
use super::pages::{Pages, PAGE_SIZE};

pub(super) const TYPE_NODE: u8 = 0x03;
pub(super) const TYPE_LEAF: u8 = 0x04;

/// The entry mask: one bit per body byte, set where an entry ends.
const MASK: usize = 27;
const MASK_END: usize = 480;
/// Where the first entry starts.
const BODY: usize = 0x1E0;
/// The tree is not deeper than this, so a hostile pointer chain stops.
pub(super) const MAX_DEPTH: usize = 16;
/// Defects of one kind kept per tree; the rest are counted.
const SHOWN_PER_KIND: usize = 3;

/// One entry, prefix restored. A leaf entry is the key, a 3-byte data page
/// and a row byte; a node entry has the child page after that.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Entry {
    pub key: Vec<u8>,
    pub data_page: u32,
    pub row: u8,
    pub child: u32,
}

impl Entry {
    /// The row pointer in the `pg_row` form of a data page pointer.
    pub fn ptr(&self) -> u32 {
        self.data_page << 8 | u32::from(self.row)
    }

    fn order(&self) -> (&[u8], u32) {
        (&self.key, self.ptr())
    }
}

/// A defect of a page or tree: the check that found it, the page, a detail.
pub(super) struct TreeDefect {
    pub kind: FindingKind,
    pub page: u32,
    pub detail: String,
}

/// The strict parse of one index page.
pub(super) struct IndexPage {
    pub node: bool,
    pub prev: u32,
    pub next: u32,
    pub tail: u32,
    pub level: u8,
    pub entries: Vec<Entry>,
    pub defects: Vec<(FindingKind, String)>,
}

fn u16_at(b: &[u8], pos: usize) -> u16 {
    u16::from_le_bytes([b[pos], b[pos + 1]])
}

fn u32_at(b: &[u8], pos: usize) -> u32 {
    u32::from_le_bytes([b[pos], b[pos + 1], b[pos + 2], b[pos + 3]])
}

/// Parse `bytes`, a page of type 0x03 or 0x04.
pub(super) fn parse_page(bytes: &[u8]) -> IndexPage {
    let node = bytes[0] == TYPE_NODE;
    let mut page = IndexPage {
        node,
        prev: u32_at(bytes, 12),
        next: u32_at(bytes, 16),
        tail: u32_at(bytes, 20),
        level: bytes[26],
        entries: Vec::new(),
        defects: Vec::new(),
    };
    if bytes[1] != 1 {
        page.defects.push((
            FindingKind::IndexPageMalformed,
            format!("byte 1 of the page is {:#x}, not 0x01", bytes[1]),
        ));
    }
    let body = &bytes[BODY..];
    let mut ends = Vec::new();
    for (i, &byte) in bytes[MASK..MASK_END].iter().enumerate() {
        for j in 0..8 {
            if byte >> j & 1 == 1 {
                ends.push(i * 8 + j);
            }
        }
    }
    if let Some(&bad) = ends.iter().find(|&&e| e > body.len()) {
        page.defects.push((
            FindingKind::IndexPageMalformed,
            format!("the entry mask marks an entry end at {bad}, past the page end"),
        ));
        ends.retain(|&e| e <= body.len());
    }
    let last_end = ends.last().copied().unwrap_or(0);
    let free = u16_at(bytes, 2);
    let computed = PAGE_SIZE - (BODY + last_end);
    if usize::from(free) != computed {
        page.defects.push((
            FindingKind::IndexFreeSpace,
            format!("free space is {free}, the entries leave {computed}"),
        ));
    }

    let prefix_len = usize::from(u16_at(bytes, 24));
    let min_len = if node { 8 } else { 4 };
    let mut prefix: &[u8] = &[];
    let mut start = 0;
    for (k, &end) in ends.iter().enumerate() {
        let stored = &body[start..end];
        start = end;
        let full = if k == 0 {
            if prefix_len > stored.len() {
                page.defects.push((
                    FindingKind::IndexPrefixCount,
                    format!(
                        "prefix count {prefix_len} is longer than the first entry of {} bytes",
                        stored.len()
                    ),
                ));
            }
            prefix = &stored[..prefix_len.min(stored.len())];
            stored.to_vec()
        } else {
            [prefix, stored].concat()
        };
        if full.len() < min_len {
            page.defects.push((
                FindingKind::IndexPageMalformed,
                format!(
                    "entry {k} is {} bytes, an entry of this page has at least {min_len}",
                    full.len()
                ),
            ));
            continue;
        }
        let n = full.len();
        let ptr = n - if node { 8 } else { 4 };
        let entry = Entry {
            key: full[..ptr].to_vec(),
            data_page: u32::from_be_bytes([0, full[ptr], full[ptr + 1], full[ptr + 2]]),
            row: full[ptr + 3],
            child: if node {
                u32::from_be_bytes([full[n - 4], full[n - 3], full[n - 2], full[n - 1]])
            } else {
                0
            },
        };
        if let Some(prev) = page.entries.last() {
            if prev.order() >= entry.order() {
                page.defects.push((
                    FindingKind::IndexOrder,
                    format!("entry {k} is not above the entry before it"),
                ));
            }
        }
        page.entries.push(entry);
    }
    page
}

/// What walking a tree found.
#[derive(Default)]
pub(super) struct Tree {
    /// Every index page reached.
    pub pages: BTreeSet<u32>,
    /// The leaves in key order.
    pub leaves: Vec<u32>,
    /// The first few defects of each kind.
    pub defects: Vec<TreeDefect>,
    /// Defects of each kind beyond those listed.
    pub more: BTreeMap<FindingKind, usize>,
    /// Whether every non-root node level is chained prev/next left to right
    /// in child order, with 0 at both ends. Informational: no finding is
    /// raised for it; only the gate scope's `checked` flag consumes it.
    pub node_chain_ok: bool,
    /// Node entries above the last entry of their child and below the first
    /// entry after that child. Access leaves these when it deletes the last
    /// entry of a leaf (VM run 2026-12-11), so they are not a finding; a
    /// rebuilt index must have none (`checked`).
    pub stale_separators: usize,
}

/// The last entry of a subtree.
enum Last {
    Entry(Vec<u8>, u32),
    Empty,
    /// The subtree could not be read, so nothing is compared with it.
    Unknown,
}

struct PrevLeaf {
    page: u32,
    next: u32,
    last: Option<(Vec<u8>, u32)>,
}

struct Walker<'p, 'f> {
    pc: &'p mut Pages<'f>,
    visited: &'p mut BTreeSet<u32>,
    prev: Option<PrevLeaf>,
    tree: Tree,
    /// Pages named so far, entered or not.
    probes: u32,
    /// The walk gave up: it named more pages than the file holds.
    stopped: bool,
    /// The last node page seen at each depth below the root: `(page, next)`.
    node_prev: BTreeMap<usize, (u32, u32)>,
    node_chain_ok: bool,
    /// Node entries above the last entry of their child, still to be compared
    /// with the first entry of the next leaf: `(node page, child, key, ptr)`.
    above: Vec<(u32, u32, Vec<u8>, u32)>,
}

/// Walk the tree under `root`, a page of type 0x03 or 0x04. `visited` holds
/// the pages of every tree walked so far: a page is entered once per file and
/// the depth is bounded, so a hostile file can neither loop nor make the work
/// grow with the number of indexes.
pub(super) fn walk(pc: &mut Pages, visited: &mut BTreeSet<u32>, root: u32) -> Tree {
    let mut w = Walker {
        pc,
        visited,
        prev: None,
        tree: Tree::default(),
        probes: 0,
        stopped: false,
        node_prev: BTreeMap::new(),
        node_chain_ok: true,
        above: Vec::new(),
    };
    w.visit(root, None, 0);
    if w.node_prev.values().any(|&(_, next)| next != 0) {
        w.node_chain_ok = false;
    }
    w.tree.node_chain_ok = w.node_chain_ok && !w.stopped;
    // No entry follows: nothing bounds them from above.
    w.tree.stale_separators += w.above.len();
    if let Some(p) = &w.prev {
        if p.next != 0 {
            w.defect(
                FindingKind::IndexLeafChain,
                p.page,
                format!("the last leaf points on to page {}", p.next),
            );
        }
    }
    w.tree
}

impl Walker<'_, '_> {
    fn defect(&mut self, kind: FindingKind, page: u32, detail: String) {
        if self.tree.defects.iter().filter(|d| d.kind == kind).count() < SHOWN_PER_KIND {
            self.tree.defects.push(TreeDefect { kind, page, detail });
        } else {
            *self.tree.more.entry(kind).or_default() += 1;
        }
    }

    fn visit(&mut self, page_no: u32, expect_level: Option<u8>, depth: usize) -> Last {
        if self.stopped {
            return Last::Unknown;
        }
        // A tree has at most as many pages as the file: naming more means the
        // pointers are garbage, and the work a hostile file can ask for stays
        // bounded by the file size.
        self.probes += 1;
        if self.probes > self.pc.count {
            self.stopped = true;
            // Past the per-kind cap on purpose: this is the line that says why
            // the report is short.
            self.tree.defects.push(TreeDefect {
                kind: FindingKind::IndexChildPointer,
                page: page_no,
                detail: format!(
                    "the tree names more pages than the file holds ({}); the walk stops",
                    self.pc.count
                ),
            });
            return Last::Unknown;
        }
        if page_no >= self.pc.count {
            self.defect(
                FindingKind::IndexChildPointer,
                page_no,
                format!(
                    "pointer to page {page_no}, but the file has {} pages",
                    self.pc.count
                ),
            );
            return Last::Unknown;
        }
        if depth > MAX_DEPTH {
            self.defect(
                FindingKind::IndexChildPointer,
                page_no,
                format!("the tree is deeper than {MAX_DEPTH} levels"),
            );
            return Last::Unknown;
        }
        if !self.visited.insert(page_no) {
            self.defect(
                FindingKind::IndexChildPointer,
                page_no,
                "page is reached twice: a pointer cycle, a shared child, or a page of another index"
                    .into(),
            );
            return Last::Unknown;
        }
        let page = match self.pc.get(page_no) {
            Ok(p) => p,
            Err(e) => {
                self.defect(FindingKind::IndexChildPointer, page_no, e.to_string());
                return Last::Unknown;
            }
        };
        let ty = page.page_type();
        if ty != TYPE_NODE && ty != TYPE_LEAF {
            self.defect(
                FindingKind::IndexChildPointer,
                page_no,
                format!("pointer to a page of type {ty:#x}, not an index page"),
            );
            return Last::Unknown;
        }
        self.tree.pages.insert(page_no);
        let ip = parse_page(&page.bytes);
        for (kind, detail) in &ip.defects {
            self.defect(*kind, page_no, detail.clone());
        }
        if expect_level.is_some_and(|e| e != ip.level) {
            self.defect(
                FindingKind::IndexLevel,
                page_no,
                format!(
                    "level is {}, its parent is at level {}",
                    ip.level,
                    expect_level.map_or(0, |e| e + 1)
                ),
            );
        }
        if ip.node {
            if depth > 0 {
                self.chain_node(page_no, &ip, depth);
            }
            self.node(page_no, &ip, depth)
        } else {
            self.leaf(page_no, &ip)
        }
    }

    /// Record a non-root node page in the chain of its level: the pages of a
    /// level are met left to right, so each must name the one before it as
    /// `prev`, and be named as `next` by it; the ends hold 0.
    fn chain_node(&mut self, page_no: u32, ip: &IndexPage, depth: usize) {
        let ok = match self.node_prev.get(&depth) {
            None => ip.prev == 0,
            Some(&(p, next)) => next == page_no && ip.prev == p,
        };
        if !ok {
            self.node_chain_ok = false;
        }
        self.node_prev.insert(depth, (page_no, ip.next));
    }

    fn node(&mut self, page_no: u32, ip: &IndexPage, depth: usize) -> Last {
        if ip.level == 0 {
            self.defect(
                FindingKind::IndexLevel,
                page_no,
                "a node page is at level 0".into(),
            );
        }
        let child_level = ip.level.saturating_sub(1);
        for e in &ip.entries {
            let sub = self.visit(e.child, Some(child_level), depth + 1);
            match sub {
                Last::Entry(key, ptr) if e.order() < (key.as_slice(), ptr) => self.defect(
                    FindingKind::IndexNodeEntry,
                    page_no,
                    format!(
                        "node entry for child {} is below the last entry of that child",
                        e.child
                    ),
                ),
                Last::Entry(key, ptr) if e.order() > (key.as_slice(), ptr) => {
                    self.above.push((page_no, e.child, e.key.clone(), e.ptr()));
                }
                Last::Empty => self.defect(
                    FindingKind::IndexNodeEntry,
                    page_no,
                    format!("child {} of a node entry has no entries", e.child),
                ),
                _ => {}
            }
        }
        if ip.tail == 0 {
            self.defect(
                FindingKind::IndexChildPointer,
                page_no,
                "a node page has no tail pointer".into(),
            );
            return Last::Unknown;
        }
        match self.visit(ip.tail, Some(child_level), depth + 1) {
            // An empty tail: the subtree ends with the last leaf entry met,
            // not with the node's own last entry, which may be stale.
            Last::Empty => match self.prev.as_ref().and_then(|p| p.last.clone()) {
                Some((k, p)) if !ip.entries.is_empty() => Last::Entry(k, p),
                _ => Last::Empty,
            },
            other => other,
        }
    }

    fn leaf(&mut self, page_no: u32, ip: &IndexPage) -> Last {
        if ip.level != 0 {
            self.defect(
                FindingKind::IndexLevel,
                page_no,
                format!("a leaf page is at level {}", ip.level),
            );
        }
        if ip.tail != 0 {
            self.defect(
                FindingKind::IndexChildPointer,
                page_no,
                format!("a leaf page has a tail pointer to {}", ip.tail),
            );
        }
        let first = ip.entries.first().map(|e| (e.key.as_slice(), e.ptr()));
        let last = ip.entries.last().map(|e| (e.key.clone(), e.ptr()));
        let mut problems = Vec::new();
        match &self.prev {
            None if ip.prev != 0 => problems.push((
                FindingKind::IndexLeafChain,
                format!("the first leaf points back to page {}", ip.prev),
            )),
            None => {}
            Some(p) => {
                if p.next != page_no {
                    problems.push((
                        FindingKind::IndexLeafChain,
                        format!(
                            "leaf {} points on to {}, but the next leaf is {page_no}",
                            p.page, p.next
                        ),
                    ));
                }
                if ip.prev != p.page {
                    problems.push((
                        FindingKind::IndexLeafChain,
                        format!(
                            "leaf points back to {}, but the leaf before it is {}",
                            ip.prev, p.page
                        ),
                    ));
                }
                if let (Some((pk, pp)), Some((fk, fp))) = (&p.last, first) {
                    if (pk.as_slice(), *pp) >= (fk, fp) {
                        problems.push((
                            FindingKind::IndexOrder,
                            format!("leaf does not start above the end of leaf {}", p.page),
                        ));
                    }
                }
            }
        }
        if let Some(f) = first {
            for (node, child, key, ptr) in std::mem::take(&mut self.above) {
                if (key.as_slice(), ptr) >= f {
                    self.defect(
                        FindingKind::IndexNodeEntry,
                        node,
                        format!(
                            "node entry for child {child} is not below the first entry after that child (leaf {page_no})"
                        ),
                    );
                } else {
                    self.tree.stale_separators += 1;
                }
            }
        }
        for (kind, detail) in problems {
            self.defect(kind, page_no, detail);
        }
        let carried = self.prev.take().and_then(|p| p.last);
        self.prev = Some(PrevLeaf {
            page: page_no,
            next: ip.next,
            last: last.clone().or(carried),
        });
        self.tree.leaves.push(page_no);
        match last {
            Some((k, p)) => Last::Entry(k, p),
            None => Last::Empty,
        }
    }
}
