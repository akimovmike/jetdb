//! The P2 fixtures in `crates/jetdb/tests/write-fixtures/`, built by Access
//! through `scripts/vm/make-p2-fixtures.ps1`: they open for writing and hold
//! the tables the P2 row tests rely on.

use std::path::Path;

use super::super::pages::{parse_data_page, Pages};
use super::super::{tdef_raw, FindingKind};
use super::WriteSession;
use crate::catalog::{find_table, read_catalog};
use crate::format::JetVersion;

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

        // p2_textkey carries findings, all of them about its (text) index.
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
