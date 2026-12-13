//! The P2 fixtures in `crates/jetdb/tests/write-fixtures/`, built by Access
//! through `scripts/vm/make-p2-fixtures.ps1`: they open for writing and hold
//! the tables the P2 row tests rely on.

use std::path::Path;

use super::super::keys::{Collation, Raw};
use super::super::pages::{parse_data_page, Pages};
use super::super::rows::key_columns;
use super::super::{tdef_raw, FindingKind};
use super::WriteSession;
use crate::catalog::{find_table, read_catalog};
use crate::data::{read_table_rows, Value};
use crate::format::{ColumnType, JetVersion};
use crate::table::read_table_def;

/// `(file, version)` of each fixture.
pub(super) const FIXTURES: [(&str, JetVersion); 2] = [
    ("p2-jet4.mdb", JetVersion::Jet4),
    ("p2-ace14.accdb", JetVersion::Ace14),
];

/// The fixture's bytes, or `None` when it is absent (the test is skipped).
pub(super) fn fixture(name: &str) -> Option<Vec<u8>> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/write-fixtures")
        .join(name);
    match std::fs::read(&path) {
        Ok(b) => Some(b),
        Err(_) => {
            eprintln!("skipping: {} not found", path.display());
            None
        }
    }
}

fn raw(s: &mut WriteSession, table: &str) -> (u32, tdef_raw::RawTdef) {
    let tdef = find_table(&read_catalog(&mut s.reader).unwrap(), table)
        .unwrap()
        .table_page;
    let raw = tdef_raw::parse(&mut Pages::new(&mut s.reader), tdef).unwrap();
    (tdef, raw)
}

#[test]
fn p2_fixtures_open_and_select() {
    // Needs a Text index that cannot be keyed: nothing is proven.
    crate::write::collate::proven::nothing_proven(|| {
        for (name, version) in FIXTURES {
            let Some(bytes) = fixture(name) else { continue };
            let mut s = WriteSession::from_bytes(bytes).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(s.reader.header().version, version, "{name}");

            for table in ["p2_types", "p2_empty"] {
                let (_, r) = raw(&mut s, table);
                assert!(
                    r.real_idxs.is_empty() && r.logical.is_empty(),
                    "{name} {table}: has an index"
                );
            }
            let (_, empty) = raw(&mut s, "p2_empty");
            assert_eq!(empty.num_rows, 0, "{name} p2_empty");
            let (_, types) = raw(&mut s, "p2_types");
            assert_eq!(types.num_rows, 3, "{name} p2_types");
            let (_, keyed) = raw(&mut s, "p2_keyed");
            assert_eq!((keyed.num_rows, keyed.real_idxs.len()), (60, 1), "{name}");

            // With nothing proven, p2_textkey carries findings, all of them
            // about its (text) index (`p2_textkey_is_checked_once_proven` has
            // the production side).
            let textkey: Vec<_> = s
                .source_report
                .findings
                .iter()
                .filter(|f| f.object.as_deref() == Some("p2_textkey"))
                .collect();
            assert!(!textkey.is_empty(), "{name}: p2_textkey has no finding");
            for f in &textkey {
                assert_eq!(f.kind, FindingKind::IndexKeyUnchecked, "{name}: {f:?}");
            }
            for table in ["p2_types", "p2_keyed", "p2_empty"] {
                let found: Vec<_> = s
                    .source_report
                    .findings
                    .iter()
                    .filter(|f| f.object.as_deref() == Some(table))
                    .collect();
                assert!(found.is_empty(), "{name} {table}: {found:?}");
            }

            // p2_keyed has a nearly full data page, so a row that grows must move.
            let (tdef, _) = raw(&mut s, "p2_keyed");
            let mut min_free = usize::MAX;
            for n in 0..s.reader.page_count() {
                let page = s.reader.read_page_copy(n).unwrap();
                if page[0] == 0x01 && u32::from_le_bytes(page[4..8].try_into().unwrap()) == tdef {
                    min_free = min_free.min(parse_data_page(&page).free as usize);
                }
            }
            assert!(
                min_free < 200,
                "{name}: fullest p2_keyed page has {min_free} free"
            );
        }
    });
}

/// A unit above ASCII that is outside the proven set of `coll`, taken from
/// the generated limits (not picked by hand). Asserted outside the set.
pub(super) fn unproven_unit(coll: Collation) -> u16 {
    use super::super::collate::proven::{limits_of, Limit};
    use super::super::collate::Param;
    let ranges = match limits_of(coll).iter().find(|(p, _)| *p == Param::Unit) {
        Some(&(_, Limit::Set(r))) => r,
        other => panic!("{coll:?}: no Unit set: {other:?}"),
    };
    let inside = |u: u32| ranges.iter().any(|&(lo, hi)| (lo..=hi).contains(&u));
    let u = (0x80u32..0xD800)
        .find(|&u| !inside(u))
        .expect("a unit outside the set");
    assert!(!inside(u), "{coll:?}: U+{u:04X} is in the proven set");
    u as u16
}

/// `prefix` and the unproven unit of `coll`, as text.
pub(super) fn unproven_text(coll: Collation, prefix: &str) -> String {
    let u = char::from_u32(u32::from(unproven_unit(coll))).unwrap();
    format!("{prefix}{u}")
}

/// Production table: the Text keys of p2_textkey are inside the proven set, so
/// the source holds no finding about it, and its index is checked.
#[test]
fn p2_textkey_is_checked_once_proven() {
    for (name, version) in FIXTURES {
        let Some(bytes) = fixture(name) else { continue };
        let mut s = WriteSession::from_bytes(bytes).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(s.reader.header().version, version, "{name}");
        let found: Vec<_> = s
            .source_report
            .findings
            .iter()
            .filter(|f| f.object.as_deref() == Some("p2_textkey"))
            .collect();
        assert!(found.is_empty(), "{name}: {found:?}");
        let scope = &s.source_report.index_scopes[&("p2_textkey".to_string(), 0)];
        assert!(scope.checked, "{name}");
        // Jet4 is General legacy; the ACE14 file is General (v1).
        let (_, r) = raw(&mut s, "p2_textkey");
        let want = if version == JetVersion::Jet4 {
            Collation::GenLegacy
        } else {
            Collation::General
        };
        for c in &r.columns {
            assert_eq!(
                Collation::of(c.sort),
                Some(want),
                "{name} col {}",
                c.col_num
            );
        }
    }
}

/// `(file, version)` of each P3 fixture, built by Access through
/// `scripts/vm/make-p3-fixtures.ps1`.
pub(super) const P3_FIXTURES: [(&str, JetVersion); 3] = [
    ("p3-jet4.mdb", JetVersion::Jet4),
    ("p3-ace12.accdb", JetVersion::Ace12),
    ("p3-ace14.accdb", JetVersion::Ace14),
];

#[test]
fn p3_fixtures_open_and_select() {
    const TABLES: [&str; 9] = [
        "k_auto_noidx",
        "k_auto",
        "k_wide",
        "k_empty",
        "k_guid",
        "k_guidauto",
        "k_random",
        "k_rel_parent",
        "k_rel_child",
    ];
    for (name, version) in P3_FIXTURES {
        let Some(bytes) = fixture(name) else { continue };
        let mut s = WriteSession::from_bytes(bytes).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(s.reader.header().version, version, "{name}");

        let catalog = read_catalog(&mut s.reader).unwrap();
        for table in TABLES {
            find_table(&catalog, table).unwrap_or_else(|e| panic!("{name} {table}: {e}"));
            let found: Vec<_> = s
                .source_report
                .findings
                .iter()
                .filter(|f| f.object.as_deref() == Some(table))
                .collect();
            assert!(found.is_empty(), "{name} {table}: {found:?}");
        }
        // Every index of every k_* table verifies fully: the oracle the
        // rebuild tests compare against.
        let k_scopes: Vec<_> = s
            .source_report
            .index_scopes
            .iter()
            .filter(|((t, _), _)| t.starts_with("k_"))
            .collect();
        assert!(
            k_scopes.len() >= 10,
            "{name}: {} k_* indexes",
            k_scopes.len()
        );
        for ((t, i), scope) in &k_scopes {
            assert!(scope.checked, "{name} {t} index {i}: not checked");
        }

        let (_, noidx) = raw(&mut s, "k_auto_noidx");
        assert!(
            noidx.real_idxs.is_empty(),
            "{name}: k_auto_noidx has an index"
        );
        let (_, empty) = raw(&mut s, "k_empty");
        assert_eq!(empty.num_rows, 0, "{name} k_empty");

        // k_wide's tree has a root at level 2 or more, so node pages and the
        // node prev/next chain are exercised.
        let level = s
            .source_report
            .index_scopes
            .iter()
            .filter(|((t, _), _)| t == "k_wide")
            .map(|(_, scope)| s.reader.read_page_copy(scope.root).unwrap()[26])
            .max()
            .unwrap();
        assert!(level >= 2, "{name}: k_wide root level {level}");

        // DAO echoes `DefaultValue = GenUniqueID()` back on k_random.id but
        // stores nothing: no property, and Access numbered the rows 1..5. A
        // Random AutoNumber has no file marker known to jetdb; the
        // counter-below-column-max refusal is what stops one.
        let entry = find_table(&catalog, "k_random").unwrap();
        let props = crate::entry_properties(entry, s.reader.text_encoding()).unwrap();
        assert!(
            !props.maps.iter().any(|m| m.name == "id"),
            "{name}: k_random.id has properties: {:?}",
            props.maps
        );
        let (tdef, random) = raw(&mut s, "k_random");
        let counter = u32::from_le_bytes(
            s.reader.read_page_copy(tdef).unwrap()[20..24]
                .try_into()
                .unwrap(),
        );
        assert_eq!((random.num_rows, counter), (5, 5), "{name} k_random");
    }
}

/// What `Collation::of(sort)` must give for every Text column of a p3b file.
#[derive(Clone, Copy)]
enum WantColl {
    Is(Collation),
}

/// The sweep tables (`t_sweep`, `t_sweep2`) of a p3b file.
#[derive(Clone, Copy)]
enum WantSweep {
    /// The file has no sweep tables.
    Absent,
    /// Rows Access accepted: the rows file's lines minus the `REFUSED` lines.
    Rows {
        t_sweep: usize,
        t_sweep2: usize,
        t_pair: usize,
    },
}

/// What a unique Text index did with the second value of a probe.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Probe {
    Accepted,
    Refused,
}

/// One p3b fixture, built by `scripts/vm/make-p3b-fixtures.ps1`.
struct P3bFixture {
    name: &'static str,
    version: JetVersion,
    coll: WantColl,
    sweep: WantSweep,
    probes: [Probe; 4],
}

/// Rows of `t_text`: the script's `-TextRows` default (3000) plus the empty string.
const P3B_TEXT_ROWS: usize = 3001;

/// What Access did with the probes (make-p3b-fixtures.ps1 `PROBE` lines, 2026-12-12):
/// the same in every format. A case twin, a trailing-space twin and "" vs " " are
/// duplicates of a unique index (their keys are equal); U+0186 and U+0254 are not.
pub(super) const PROBES: [Probe; 4] = [
    Probe::Refused,  // case_twin: "abc" then "ABC"
    Probe::Refused,  // trailing_space: "abc" then "abc  "
    Probe::Accepted, // case_pair_0186_0254: U+0186 then U+0254 (F5)
    Probe::Refused,  // empty_vs_space: "" then " "
];

/// The VM run of 2026-12-12 (docs/write-plan-p3b.md, Execution log): Jet4 from
/// DAO 4.0 (General legacy, sweeps the legacy tables), ACE12 a copy of
/// testV2007 (General legacy), ACE14 a copy of testV2010 (General, sweeps the
/// General tables). Access refused none of the sweep rows.
const P3B_FIXTURES: [P3bFixture; 3] = [
    P3bFixture {
        name: "p3b-jet4.mdb",
        version: JetVersion::Jet4,
        coll: WantColl::Is(Collation::GenLegacy),
        sweep: WantSweep::Rows {
            t_sweep: 72_706,
            t_sweep2: 70,
            t_pair: 64_511,
        },
        probes: PROBES,
    },
    P3bFixture {
        name: "p3b-ace12.accdb",
        version: JetVersion::Ace12,
        coll: WantColl::Is(Collation::GenLegacy),
        sweep: WantSweep::Absent,
        probes: PROBES,
    },
    P3bFixture {
        name: "p3b-ace14.accdb",
        version: JetVersion::Ace14,
        coll: WantColl::Is(Collation::General),
        sweep: WantSweep::Rows {
            t_sweep: 73_498,
            t_sweep2: 70,
            t_pair: 64_511,
        },
        probes: PROBES,
    },
];

/// The live rows of `table`: the raw variable bytes of its `columns`
/// (`None` = null), as `key_columns` reads them.
pub(super) fn raw_var_values(
    s: &mut WriteSession,
    table: &str,
    columns: &[&str],
) -> Vec<Vec<Option<Vec<u8>>>> {
    let (tdef, _) = raw(s, table);
    let catalog = read_catalog(&mut s.reader).unwrap();
    let def = read_table_def(
        &mut s.reader,
        table,
        find_table(&catalog, table).unwrap().table_page,
    )
    .unwrap();
    let cols: Vec<_> = columns
        .iter()
        .map(|n| def.columns.iter().find(|c| c.name == *n).unwrap())
        .collect();
    let has_var = def.columns.iter().any(|c| !c.is_fixed);
    let mut out = Vec::new();
    for n in 0..s.reader.page_count() {
        let page = s.reader.read_page_copy(n).unwrap();
        if page[0] != 0x01 || u32::from_le_bytes(page[4..8].try_into().unwrap()) != tdef {
            continue;
        }
        let parsed = parse_data_page(&page);
        for slot in parsed.slots.iter().filter(|x| x.flags == 0 && x.ok) {
            let row = &page[slot.start..slot.end];
            let vals = key_columns(row, has_var, &cols)
                .unwrap_or_else(|d| panic!("{table}: {}", d.detail));
            out.push(
                vals.iter()
                    .map(|v| match v {
                        Raw::Bytes(b) => Some(b.to_vec()),
                        _ => None,
                    })
                    .collect(),
            );
        }
    }
    out
}

/// Jet4 and ACE store a compressed Text value as `FF FE` + one byte per char.
pub(super) fn is_compressed(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0xFF, 0xFE])
}

#[test]
fn p3b_fixtures_open_and_select() {
    for fx in &P3B_FIXTURES {
        let name = fx.name;
        let Some(bytes) = fixture(name) else { continue };
        let mut s = WriteSession::from_bytes(bytes).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(s.reader.header().version, fx.version, "{name}");
        let catalog = read_catalog(&mut s.reader).unwrap();

        // Which tables the file must have, and their row counts when known.
        let mut tables: Vec<(&str, Option<usize>)> = vec![("t_text", Some(P3B_TEXT_ROWS))];
        for t in ["t_sweep", "t_sweep2", "t_pair"] {
            let present = find_table(&catalog, t).is_ok();
            match fx.sweep {
                WantSweep::Absent => assert!(!present, "{name}: has {t}"),
                WantSweep::Rows {
                    t_sweep,
                    t_sweep2,
                    t_pair,
                } => {
                    assert!(present, "{name}: no {t}");
                    let n = match t {
                        "t_sweep" => t_sweep,
                        "t_sweep2" => t_sweep2,
                        _ => t_pair,
                    };
                    tables.push((t, Some(n)));
                }
            }
        }

        for (table, rows) in &tables {
            let table = *table;
            let entry =
                find_table(&catalog, table).unwrap_or_else(|e| panic!("{name} {table}: {e}"));
            // Text keys outside the proven set are the only finding.
            let found: Vec<_> = s
                .source_report
                .findings
                .iter()
                .filter(|f| f.object.as_deref() == Some(table))
                .collect();
            for f in &found {
                assert_eq!(
                    f.kind,
                    FindingKind::IndexKeyUnchecked,
                    "{name} {table}: {f:?}"
                );
            }

            let (_, r) = raw(&mut s, table);
            match rows {
                Some(n) => assert_eq!(r.num_rows as usize, *n, "{name} {table} rows"),
                None => eprintln!(
                    "{name} {table}: {} rows (count not recorded yet)",
                    r.num_rows
                ),
            }

            // Every Text column carries the sort order the file is meant to have.
            let def = read_table_def(&mut s.reader, table, entry.table_page).unwrap();
            for col in def
                .columns
                .iter()
                .filter(|c| c.col_type == ColumnType::Text)
            {
                let sort = r
                    .columns
                    .iter()
                    .find(|c| c.col_num == col.col_num)
                    .unwrap()
                    .sort;
                match fx.coll {
                    WantColl::Is(want) => assert_eq!(
                        Collation::of(sort),
                        Some(want),
                        "{name} {table}.{}: sort {sort:02x?}",
                        col.name
                    ),
                }
            }
        }

        // A12: `su` is the uncompressed twin of `s`; Access compressed at least one `s`.
        let raw_rows = raw_var_values(&mut s, "t_text", &["s", "su"]);
        assert_eq!(raw_rows.len(), P3B_TEXT_ROWS, "{name}: live t_text rows");
        let (mut compressed_s, mut compressed_su) = (0, 0);
        for row in &raw_rows {
            compressed_s += usize::from(row[0].as_deref().is_some_and(is_compressed));
            compressed_su += usize::from(row[1].as_deref().is_some_and(is_compressed));
        }
        assert!(compressed_s > 0, "{name}: no compressed t_text.s value");
        assert_eq!(
            compressed_su, 0,
            "{name}: t_text.su holds a compressed value"
        );

        // su = s for every row, and no two PK values are equal after folding
        // ASCII case and dropping trailing spaces, when the probe said Access
        // refuses such a pair (case_twin, trailing_space).
        let catalog = read_catalog(&mut s.reader).unwrap();
        let tdef = find_table(&catalog, "t_text").unwrap();
        let def = read_table_def(&mut s.reader, "t_text", tdef.table_page).unwrap();
        let pos = |n: &str| def.columns.iter().position(|c| c.name == n).unwrap();
        let (i_s, i_su) = (pos("s"), pos("su"));
        let data = read_table_rows(&mut s.reader, &def).unwrap();
        assert_eq!(data.skipped_rows, 0, "{name}");
        let mut seen = std::collections::BTreeSet::new();
        let mut folded_twins = 0;
        for row in &data.rows {
            let (Value::Text(a), Value::Text(b)) = (&row[i_s], &row[i_su]) else {
                panic!("{name}: t_text row without s/su text: {row:?}");
            };
            assert_eq!(a, b, "{name}: su differs from s");
            if !seen.insert(a.trim_end_matches(' ').to_ascii_lowercase()) {
                folded_twins += 1;
            }
        }
        if fx.probes[0] == Probe::Refused || fx.probes[1] == Probe::Refused {
            assert_eq!(
                folded_twins, 0,
                "{name}: PK values Access should have refused"
            );
        }
    }
}
