//! Teeth for the index rule of the save gate: an index finding passes only
//! while the pages and the digest of its index are unchanged.

use std::collections::{BTreeMap, BTreeSet};

use super::fsck::{gate, index_digests, IndexScope};
use super::keys::Raw;
use super::pages::{parse_data_page, Pages};
use super::rows;
use super::tdef_raw::{self, RawTdef};
use super::tests::{load, reader, run_all, tdef_page, PS};
use super::umap;
use super::{fsck, Finding, FindingKind, FsckReport, Severity};
use crate::file::PageReader;
use crate::table::{read_table_def, TableDef};

const FIXTURE: &str = "V2010/testV2010.accdb";
const TABLE: &str = "Table1";

/// Table1 of the fixture, opened, with its source report.
struct Fx {
    bytes: Vec<u8>,
    src: FsckReport,
    tdef: u32,
    /// The data pages of the table.
    data: Vec<u32>,
}

fn fx() -> Fx {
    let bytes = load(FIXTURE);
    let src = run_all(&bytes);
    let tdef = tdef_page(&bytes, &src, TABLE);
    let data = src.object_pages[TABLE]
        .iter()
        .copied()
        .filter(|&p| {
            bytes[p as usize * PS] == 1 && super::tests::u32_at(&bytes, p as usize * PS + 4) == tdef
        })
        .collect();
    Fx {
        bytes,
        src,
        tdef,
        data,
    }
}

impl Fx {
    fn table_findings(&self) -> Vec<&Finding> {
        self.src
            .findings
            .iter()
            .filter(|f| f.object.as_deref() == Some(TABLE))
            .collect()
    }

    /// The inherited index findings of the table.
    fn index_findings(&self) -> Vec<Finding> {
        self.table_findings()
            .into_iter()
            .filter(|f| f.index.is_some())
            .cloned()
            .collect()
    }

    fn model(&self) -> (RawTdef, TableDef) {
        let mut r = reader(self.bytes.clone());
        let raw = tdef_raw::parse(&mut Pages::new(&mut r), self.tdef).expect("tdef");
        let def = read_table_def(&mut r, TABLE, self.tdef).expect("table def");
        (raw, def)
    }

    /// `(page, slot)` of the first live row of the table.
    fn first_row(&self) -> (u32, usize) {
        let page = self.data[0];
        let dp = parse_data_page(&self.bytes[page as usize * PS..][..PS]);
        let slot = dp
            .slots
            .iter()
            .position(|s| s.flags == 0)
            .expect("a live row");
        (page, slot)
    }

    /// The file offset of the first byte of column `col` in the first live row.
    fn column_offset(&self, col: &str) -> usize {
        let (_, def) = self.model();
        let (page, slot) = self.first_row();
        let base = page as usize * PS;
        let dp = parse_data_page(&self.bytes[base..][..PS]);
        let s = dp.slots[slot];
        let row = &self.bytes[base + s.start..base + s.end];
        let c = def.columns.iter().find(|c| c.name == col).expect("column");
        let has_var = def.columns.iter().any(|c| !c.is_fixed);
        let raw = rows::key_columns(row, has_var, &[c]).unwrap_or_else(|d| panic!("{}", d.detail));
        let Raw::Bytes(b) = raw[0] else {
            panic!("column {col} is not a byte column in the first row")
        };
        base + s.start + (b.as_ptr() as usize - row.as_ptr() as usize)
    }

    /// Apply `edit` to the pages through the overlay, as a session does, and
    /// give the report of the result with the pages written.
    fn edit(&self, edit: impl FnOnce(&mut PageReader)) -> (FsckReport, BTreeSet<u32>) {
        let mut r = reader(self.bytes.clone());
        r.begin();
        edit(&mut r);
        r.commit();
        let touched = r.dirty_pages();
        (fsck(&mut r).expect("fsck"), touched)
    }

    /// `edit` that rewrites page `page` with `f` applied.
    fn patch(&self, page: u32, f: impl FnOnce(&mut Vec<u8>)) -> (FsckReport, BTreeSet<u32>) {
        self.edit(|r| {
            let mut b = r.read_page_copy(page).unwrap();
            f(&mut b);
            r.write_page(page, b).unwrap();
        })
    }
}

/// `rep` as the P1 gate saw it: no finding names an index.
fn without_index(rep: &FsckReport) -> FsckReport {
    let mut rep = rep.clone();
    for f in &mut rep.findings {
        f.index = None;
    }
    rep
}

fn assert_refused_with_inherited(
    fx: &Fx,
    out: &FsckReport,
    touched: &BTreeSet<u32>,
    inherited: &Finding,
) {
    let refused = gate(out, &fx.src, touched, &BTreeSet::new()).expect_err("the gate must refuse");
    // The detail names the first value that could not be keyed, which the
    // edit may change; the finding is the same index's.
    let same = |f: &Finding| {
        (f.severity, f.kind, &f.object, f.page, f.index)
            == (
                inherited.severity,
                inherited.kind,
                &inherited.object,
                inherited.page,
                inherited.index,
            )
    };
    assert!(
        refused.iter().any(same),
        "the refused list lacks the inherited finding {inherited:?}: {refused:#?}"
    );
}

#[test]
fn table1_source_findings_are_only_index_findings() {
    // Needs a Text index that cannot be keyed: nothing is proven.
    crate::write::collate::proven::nothing_proven(|| {
        let fx = fx();
        let findings = fx.table_findings();
        assert!(!findings.is_empty());
        for f in &findings {
            assert_eq!(f.kind, FindingKind::IndexKeyUnchecked, "{f:?}");
            assert!(f.index.is_some(), "{f:?}");
        }
        assert!(fx.src.save_eligible);
        assert_eq!(fx.data.len(), 1, "one data page: {:?}", fx.data);
    });
}

#[test]
fn gate_index_finding_passes_non_key_byte_change() {
    // Needs a Text index that cannot be keyed: nothing is proven.
    crate::write::collate::proven::nothing_proven(|| {
        let fx = fx();
        let e = fx.column_offset("E");
        let page = e / PS;
        let (out, touched) = fx.patch(page as u32, |b| b[e % PS] ^= 0x01);
        assert_eq!(touched, BTreeSet::from([page as u32]));
        assert_eq!(out.findings, fx.src.findings, "only the data changed");
        assert_eq!(gate(&out, &fx.src, &touched, &BTreeSet::new()), Ok(()));
        // The P1 rule refuses: the touched page belongs to the table.
        let refused = gate(
            &without_index(&out),
            &without_index(&fx.src),
            &touched,
            &BTreeSet::new(),
        )
        .expect_err("a whole-table rule refuses a write to a data page");
        assert!(refused.iter().all(|f| f.object.as_deref() == Some(TABLE)));
    });
}

#[test]
fn gate_index_finding_refused_on_key_byte_change() {
    // Needs a Text index that cannot be keyed: nothing is proven.
    crate::write::collate::proven::nothing_proven(|| {
        let fx = fx();
        let b = fx.column_offset("B");
        let page = b / PS;
        let (out, touched) = fx.patch(page as u32, |p| p[b % PS] ^= 0x01);
        let inherited = fx.index_findings();
        assert!(out.findings.iter().any(|f| inherited.contains(f)));
        // Only the index on B has a different digest, so only its findings are
        // refused for it.
        let (raw, def) = fx.model();
        let b_num = def.columns.iter().find(|c| c.name == "B").unwrap().col_num;
        let b_idx = raw
            .real_idxs
            .iter()
            .position(|i| i.cols.iter().any(|&(n, _)| n == b_num))
            .expect("an index on B") as u16;
        let on_b: Vec<&Finding> = inherited
            .iter()
            .filter(|f| f.index == Some(b_idx))
            .collect();
        assert!(!on_b.is_empty());
        for f in on_b {
            assert_refused_with_inherited(&fx, &out, &touched, f);
        }
    });
}

#[test]
fn gate_index_finding_refused_when_index_page_touched() {
    // Needs a Text index that cannot be keyed: nothing is proven.
    crate::write::collate::proven::nothing_proven(|| {
        let fx = fx();
        let (raw, _) = fx.model();
        let mut r = reader(fx.bytes.clone());
        let mut pc = Pages::new(&mut r);
        let (i, idx) = raw.real_idxs.iter().enumerate().next().expect("an index");
        let m = umap::decode(&mut pc, idx.usage_map).expect("usage map");
        let page = idx.root;
        assert!(m.pages.contains(&page));
        // A byte-identical rewrite.
        let (out, touched) = fx.patch(page, |_| {});
        assert_eq!(touched, BTreeSet::from([page]));
        assert_eq!(out.findings, fx.src.findings);
        let inherited = fx
            .index_findings()
            .into_iter()
            .find(|f| f.index == Some(i as u16))
            .expect("a finding of the index");
        assert_refused_with_inherited(&fx, &out, &touched, &inherited);
    });
}

#[test]
fn gate_index_finding_refused_when_row_flagged_deleted() {
    let fx = fx();
    let (page, slot) = fx.first_row();
    let (out, touched) = fx.patch(page, |b| {
        let at = 14 + 2 * slot;
        let v = u16::from_le_bytes([b[at], b[at + 1]]) | 0xC000;
        b[at..at + 2].copy_from_slice(&v.to_le_bytes());
    });
    // Every index finding of the source is refused: the pointer set changed.
    for f in fx.index_findings() {
        assert_refused_with_inherited(&fx, &out, &touched, &f);
    }
}

#[test]
fn gate_index_finding_refused_without_digest() {
    let finding = Finding {
        severity: Severity::Unchecked,
        kind: FindingKind::IndexKeyUnchecked,
        object: Some("T".into()),
        page: Some(7),
        index: Some(0),
        detail: "index 0: keys are not checked".into(),
    };
    let rep = |digest| FsckReport {
        findings: vec![finding.clone()],
        stats: Default::default(),
        save_eligible: true,
        object_pages: BTreeMap::from([("T".to_string(), BTreeSet::from([3, 7, 9]))]),
        index_scopes: BTreeMap::from([(
            ("T".to_string(), 0),
            IndexScope {
                root: 7,
                pages: BTreeSet::from([3, 7]),
                digest,
                checked: true,
            },
        )]),
    };
    let touched = BTreeSet::from([9]);
    // Equal digests pass: the report is only refused for lacking one.
    assert_eq!(
        gate(
            &rep(Some([5; 32])),
            &rep(Some([5; 32])),
            &touched,
            &BTreeSet::new()
        ),
        Ok(())
    );
    let refused = gate(&rep(None), &rep(None), &touched, &BTreeSet::new()).expect_err("no digest");
    assert_eq!(refused, [finding]);
}

#[test]
fn index_scope_excludes_host_and_includes_tdef() {
    let fx = fx();
    let (raw, _) = fx.model();
    let mut r = reader(fx.bytes.clone());
    let mut pc = Pages::new(&mut r);
    assert!(!raw.real_idxs.is_empty());
    for (i, idx) in raw.real_idxs.iter().enumerate() {
        let scope = &fx.src.index_scopes[&(TABLE.to_string(), i as u16)];
        let m = umap::decode(&mut pc, idx.usage_map).expect("usage map");
        assert_eq!(scope.root, idx.root);
        assert!(scope.digest.is_some());
        for p in &raw.chain {
            assert!(scope.pages.contains(p), "tdef page {p}");
        }
        for p in m.pages.iter().chain(&m.map_pages) {
            assert!(scope.pages.contains(p), "index page {p}");
        }
        // The host holds the map row and is a page of the table all the same.
        assert!(fx.src.object_pages[TABLE].contains(&m.host));
        assert!(!scope.pages.contains(&m.host), "host page {}", m.host);
    }
    assert!(!fx
        .src
        .index_scopes
        .contains_key(&(TABLE.to_string(), raw.real_idxs.len() as u16)));
}

#[test]
fn index_digest_changes_on_one_pointer_or_key_byte() {
    let fx = fx();
    let (raw, def) = fx.model();
    let digests = |bytes: Vec<u8>, owned: &BTreeSet<u32>| {
        let mut r = reader(bytes);
        let mut pc = Pages::new(&mut r);
        index_digests(&mut pc, Some(owned), Some(&def), &raw.real_idxs)
    };
    let owned: BTreeSet<u32> = fx.data.iter().copied().collect();
    let base = digests(fx.bytes.clone(), &owned);
    assert!(base.iter().all(Option::is_some));
    assert_eq!(base, digests(fx.bytes.clone(), &owned), "deterministic");
    let col_idx = |name: &str| {
        let n = def.columns.iter().find(|c| c.name == name).unwrap().col_num;
        raw.real_idxs
            .iter()
            .position(|i| i.cols.iter().any(|&(c, _)| c == n))
            .expect("an index")
    };
    let (ia, ib) = (col_idx("A"), col_idx("B"));
    assert_ne!(ia, ib);

    // One byte of B: only the index on B changes.
    let mut b = fx.bytes.clone();
    b[fx.column_offset("B")] ^= 0x01;
    let changed = digests(b, &owned);
    assert_ne!(changed[ib], base[ib]);
    assert_eq!(changed[ia], base[ia]);

    // One byte of A: only the index on A changes.
    let mut b = fx.bytes.clone();
    b[fx.column_offset("A")] ^= 0x01;
    let changed = digests(b, &owned);
    assert_ne!(changed[ia], base[ia]);
    assert_eq!(changed[ib], base[ib]);

    // A byte of a column no index holds: no change.
    let mut b = fx.bytes.clone();
    b[fx.column_offset("E")] ^= 0x01;
    assert_eq!(digests(b, &owned), base);

    // The same rows and keys on another page: every pointer changes.
    let last = *fx.data.last().unwrap();
    let mut b = fx.bytes.clone();
    let copy = b[last as usize * PS..][..PS].to_vec();
    let moved = (b.len() / PS) as u32;
    b.extend_from_slice(&copy);
    let mut owned2 = owned.clone();
    owned2.remove(&last);
    owned2.insert(moved);
    let changed = digests(b, &owned2);
    for (c, o) in changed.iter().zip(&base) {
        assert!(c.is_some());
        assert_ne!(c, o);
    }
}

/// A one-index report for table `T`: `findings` about index 0 and the scope
/// of that index (`None` leaves it out), equal digest, pages `{3, 7}`.
fn rebuilt_rep(findings: Vec<Finding>, checked: Option<bool>) -> FsckReport {
    FsckReport {
        findings,
        stats: Default::default(),
        save_eligible: true,
        object_pages: BTreeMap::from([("T".to_string(), BTreeSet::from([3, 7, 9]))]),
        index_scopes: checked
            .map(|checked| {
                (
                    ("T".to_string(), 0),
                    IndexScope {
                        root: 7,
                        pages: BTreeSet::from([3, 7]),
                        digest: Some([5; 32]),
                        checked,
                    },
                )
            })
            .into_iter()
            .collect(),
    }
}

fn inherited_warning() -> Finding {
    Finding {
        severity: Severity::Warning,
        kind: FindingKind::IndexPagesMismatch,
        object: Some("T".into()),
        page: Some(7),
        index: Some(0),
        detail: "index 0: a warning the source already had".into(),
    }
}

fn rebuilt_zero() -> BTreeSet<(String, u16)> {
    BTreeSet::from([("T".to_string(), 0)])
}

#[test]
fn gate_refuses_inherited_finding_on_rebuilt_index() {
    let f = inherited_warning();
    let out = rebuilt_rep(vec![f.clone()], Some(true));
    let src = rebuilt_rep(vec![f.clone()], Some(true));
    let touched = BTreeSet::from([9]);
    // The same finding, the same scope, no touched page of the index: the
    // inherited rule lets it through when the index was not rebuilt.
    assert_eq!(gate(&out, &src, &touched, &BTreeSet::new()), Ok(()));
    // Rebuilt: it never passes, and the verified scope adds nothing else.
    assert_eq!(gate(&out, &src, &touched, &rebuilt_zero()), Err(vec![f]));
    // Another index of the table being rebuilt does not refuse this one.
    let other = BTreeSet::from([("T".to_string(), 1)]);
    let refused = gate(&out, &src, &touched, &other).expect_err("scope of index 1 is missing");
    assert!(refused
        .iter()
        .all(|f| f.kind == FindingKind::IndexNotVerified && f.index == Some(1)));
}

#[test]
fn gate_refuses_rebuilt_index_not_checked() {
    let touched = BTreeSet::new();
    let src = rebuilt_rep(vec![], Some(true));
    // Verified: passes.
    assert_eq!(
        gate(
            &rebuilt_rep(vec![], Some(true)),
            &src,
            &touched,
            &rebuilt_zero()
        ),
        Ok(())
    );
    // Not checked, and no scope at all: both are refused with the new kind.
    for (out, why) in [
        (rebuilt_rep(vec![], Some(false)), "not checked"),
        (rebuilt_rep(vec![], None), "no scope"),
    ] {
        let refused = gate(&out, &src, &touched, &rebuilt_zero()).expect_err(why);
        assert_eq!(refused.len(), 1, "{why}: {refused:?}");
        let f = &refused[0];
        assert_eq!(f.severity, Severity::Error, "{why}");
        assert_eq!(f.kind, FindingKind::IndexNotVerified, "{why}");
        assert_eq!(f.object.as_deref(), Some("T"), "{why}");
        assert_eq!(f.index, Some(0), "{why}");
        assert!(f.detail.contains("not verified"), "{why}: {}", f.detail);
    }
    // The same reports pass when the index was not rebuilt.
    assert_eq!(
        gate(
            &rebuilt_rep(vec![], Some(false)),
            &src,
            &touched,
            &BTreeSet::new()
        ),
        Ok(())
    );
}
