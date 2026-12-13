//! Census of the catalog and ACE rules that DDL (create table, create index)
//! copies from Access (docs/write-plan-p4.md, D2: F1, F4-F12). Nothing here is
//! production code: each test measures the corpus and the write fixtures and
//! pins what it finds, so a rule that stops holding fails the test.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Cursor;
use std::path::{Path, PathBuf};

use super::ddl::{Ace, Obj};
use super::keys::{self, Collation, KeyColumn, KeyType, Raw};
use super::pages::Pages;
use super::rows::tests_rows::corpus_files;
use super::tdef_raw;
use crate::catalog::{find_table, read_catalog};
use crate::data::{read_table_rows, Value};
use crate::file::PageReader;
use crate::format::{ObjectType, CATALOG_PAGE};
use crate::table::{read_table_def, TableDef};

/// Where the DAO-written fixtures live.
fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/write-fixtures")
}

/// Every `.mdb` / `.accdb` of `testdata/` and of the write fixtures, sorted.
/// The local, gitignored probe and smoke outputs (`p4-probe/`, `p4-smoke/`)
/// are not part of the pinned corpus: with them present `full_corpus` would
/// be false and every pinned count silently unchecked.
fn all_paths() -> Vec<PathBuf> {
    let mut out = Vec::new();
    for dir in [
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata"),
        fixture_dir(),
    ] {
        if dir.is_dir() {
            corpus_files(&dir, &mut out);
        }
    }
    out.retain(|p| {
        !p.components()
            .any(|c| matches!(c.as_os_str().to_str(), Some("p4-probe" | "p4-smoke")))
    });
    out
}

/// A file that opened, with its page-0 sort bytes.
struct Db {
    /// `testdata/...` or `write-fixtures/...`, for messages and exceptions.
    label: String,
    /// The file name alone.
    file: String,
    fixture: bool,
    cohort: String,
    /// Page 0, bytes `0x6E..0x72` of the decrypted header: LCID u16, variant,
    /// version.
    header_sort: [u8; 4],
    reader: PageReader,
}

/// What a scan skipped.
#[derive(Default)]
struct Skipped {
    /// Not a Jet4/ACE file (Jet3 keeps a 2-byte sort order elsewhere).
    jet3: Vec<String>,
    /// Did not open or the catalog did not read (encrypted, damaged).
    unreadable: Vec<String>,
}

impl Skipped {
    fn show(&self) {
        println!(
            "skipped: {} Jet3, {} unreadable {:?}",
            self.jet3.len(),
            self.unreadable.len(),
            self.unreadable
        );
    }
}

/// Opens every file and calls `f` on the Jet4/ACE ones whose catalog reads.
/// Returns `None` when there is nothing to scan (the caller skips).
fn for_each_db(mut f: impl FnMut(&mut Db, &[Obj])) -> Option<Skipped> {
    let paths = all_paths();
    if paths.is_empty() {
        eprintln!("SKIP: no testdata and no write fixtures");
        return None;
    }
    let mut skipped = Skipped::default();
    for path in paths {
        let file = path.file_name().unwrap().to_string_lossy().into_owned();
        let label = match path.to_string_lossy().split_once("testdata/") {
            Some((_, rest)) => rest.to_string(),
            None => format!("write-fixtures/{file}"),
        };
        let Ok(bytes) = std::fs::read(&path) else {
            skipped.unreadable.push(label);
            continue;
        };
        let Ok(mut reader) = PageReader::open_reader(Cursor::new(bytes)) else {
            skipped.unreadable.push(label);
            continue;
        };
        let version = reader.header().version;
        if version.is_jet3() {
            skipped.jet3.push(label);
            continue;
        }
        let page0 = reader.read_page(0).unwrap();
        let header_sort = [page0[0x6E], page0[0x6F], page0[0x70], page0[0x71]];
        let Ok(objs) = read_objects(&mut reader) else {
            skipped.unreadable.push(label);
            continue;
        };
        let mut db = Db {
            fixture: path.starts_with(fixture_dir()),
            label,
            file,
            cohort: format!("{version:?}"),
            header_sort,
            reader,
        };
        f(&mut db, &objs);
    }
    Some(skipped)
}

/// The integer of a numeric value.
fn int(v: &Value) -> Option<i64> {
    match v {
        Value::Byte(x) => Some(i64::from(*x)),
        Value::Int(x) => Some(i64::from(*x)),
        Value::Long(x) => Some(i64::from(*x)),
        _ => None,
    }
}

/// The columns of a table as indexes, by name.
fn col(def: &TableDef, name: &str) -> Result<usize, String> {
    def.columns
        .iter()
        .position(|c| c.name == name)
        .ok_or_else(|| format!("no column {name}"))
}

fn read_objects(reader: &mut PageReader) -> Result<Vec<Obj>, String> {
    let def = read_table_def(reader, "MSysObjects", CATALOG_PAGE).map_err(|e| e.to_string())?;
    let rows = read_table_rows(reader, &def)
        .map_err(|e| e.to_string())?
        .rows;
    let (id, parent, name, ty, flags, owner) = (
        col(&def, "Id")?,
        col(&def, "ParentId")?,
        col(&def, "Name")?,
        col(&def, "Type")?,
        col(&def, "Flags")?,
        col(&def, "Owner")?,
    );
    let mut out = Vec::new();
    for r in rows {
        let (Some(id), Some(parent), Value::Text(name), Some(ty)) =
            (int(&r[id]), int(&r[parent]), &r[name], int(&r[ty]))
        else {
            continue;
        };
        out.push(Obj {
            id,
            parent,
            name: name.clone(),
            ty,
            flags: int(&r[flags]).unwrap_or(0),
            owner: match &r[owner] {
                Value::Binary(b) => b.clone(),
                _ => Vec::new(),
            },
        });
    }
    Ok(out)
}

fn read_aces(reader: &mut PageReader) -> Result<Vec<Ace>, String> {
    let catalog = read_catalog(reader).map_err(|e| e.to_string())?;
    let page = find_table(&catalog, "MSysACEs")
        .map_err(|e| e.to_string())?
        .table_page;
    let def = read_table_def(reader, "MSysACEs", page).map_err(|e| e.to_string())?;
    let rows = read_table_rows(reader, &def)
        .map_err(|e| e.to_string())?
        .rows;
    let (acm, inh, sid, object) = (
        col(&def, "ACM")?,
        col(&def, "FInheritable")?,
        col(&def, "SID")?,
        col(&def, "ObjectId")?,
    );
    let mut out = Vec::new();
    for r in rows {
        let (Some(acm), Value::Bool(inherit), Value::Binary(sid), Some(object)) =
            (int(&r[acm]), &r[inh], &r[sid], int(&r[object]))
        else {
            return Err(format!("unexpected MSysACEs row {r:?}"));
        };
        out.push(Ace {
            object,
            sid: sid.clone(),
            acm,
            inherit: *inherit,
        });
    }
    Ok(out)
}

/// The column number of `name` in MSysObjects and its raw sort bytes.
fn catalog_name_sort(reader: &mut PageReader) -> Result<[u8; 4], String> {
    let def = read_table_def(reader, "MSysObjects", CATALOG_PAGE).map_err(|e| e.to_string())?;
    let num = def.columns[col(&def, "Name")?].col_num;
    let raw = tdef_raw::parse(&mut Pages::new(reader), CATALOG_PAGE)?;
    Ok(keys::raw_column(&raw, num)?.sort)
}

/// Whether the whole corpus (and not a partial checkout) is present, so the
/// pinned counts apply: 130 files, which `header_sort_equals_catalog_name_sort`
/// splits into 113 read, 12 Jet3 and 5 encrypted.
fn full_corpus() -> bool {
    let n = all_paths().len();
    if n != 130 {
        eprintln!("partial corpus ({n} of 130 files): the pinned counts are not checked");
    }
    n == 130
}

mod census {
    use super::super::ddl::{
        derive, only, placeholders, stored, AceKey, CONTAINERS, TYPE_CONTAINER, TYPE_DATABASE,
    };
    use super::*;

    #[test]
    fn header_sort_equals_catalog_name_sort() {
        // (cohort, sort) -> files, over the files whose sorts are equal.
        let mut tally: BTreeMap<(String, [u8; 4]), usize> = BTreeMap::new();
        let mut unequal = Vec::new();
        let Some(skipped) = for_each_db(|db, _| {
            let name_sort = catalog_name_sort(&mut db.reader).unwrap();
            if name_sort == db.header_sort {
                *tally
                    .entry((db.cohort.clone(), db.header_sort))
                    .or_default() += 1;
            } else {
                unequal.push(format!(
                    "{}: header {:02X?} catalog Name {:02X?}",
                    db.label, db.header_sort, name_sort
                ));
            }
        }) else {
            return;
        };
        skipped.show();
        for ((cohort, sort), n) in &tally {
            println!(
                "{cohort} LCID {} variant {} version {}: {n} files",
                u16::from_le_bytes([sort[0], sort[1]]),
                sort[2],
                sort[3]
            );
        }
        println!("total equal: {}", tally.values().sum::<usize>());
        assert!(
            unequal.is_empty(),
            "header sort != catalog sort: {unequal:#?}"
        );
    }

    #[test]
    fn user_table_owner_is_msysdb_owner() {
        // (file, table) of each user table whose Owner differs from MSysDb's.
        let (mut testdata, mut fixtures) = ((0usize, 0usize), (0usize, 0usize));
        let mut exceptions: Vec<(String, String)> = Vec::new();
        let mut no_msysdb = Vec::new();
        let Some(skipped) = for_each_db(|db, objs| {
            let Ok(msysdb) = only(objs, "MSysDb", TYPE_DATABASE, None) else {
                no_msysdb.push(db.label.clone());
                return;
            };
            let tally = if db.fixture {
                &mut fixtures
            } else {
                &mut testdata
            };
            for t in objs.iter().filter(|o| o.is_user_table()) {
                tally.0 += 1;
                if t.owner == msysdb.owner {
                    tally.1 += 1;
                } else {
                    exceptions.push((db.file.clone(), t.name.clone()));
                }
            }
        }) else {
            return;
        };
        skipped.show();
        println!(
            "testdata: {}/{} user tables carry MSysDb's Owner",
            testdata.1, testdata.0
        );
        println!("write-fixtures: {}/{}", fixtures.1, fixtures.0);
        println!("exceptions: {exceptions:?}");
        assert!(no_msysdb.is_empty(), "no single MSysDb row: {no_msysdb:?}");
        if full_corpus() {
            assert_eq!(testdata, (357, 356));
            assert_eq!(
                fixtures.0, fixtures.1,
                "a fixture table with a foreign Owner"
            );
            assert_eq!(
                exceptions,
                [("binIdxTestV2010.accdb".to_string(), "Test".to_string())]
            );
        }
    }

    /// F11 through the production derivation, as the set the stored rows are
    /// compared with (derived ACEs are not inheritable).
    fn derived_set(
        aces: &[Ace],
        container: i64,
        placeholder: &[u8],
        owner: &[u8],
    ) -> BTreeSet<AceKey> {
        derive(aces, container, placeholder, owner)
            .into_iter()
            .map(|(sid, acm)| (sid, acm, false))
            .collect()
    }

    #[test]
    fn user_table_aces_derive_from_tables_container() {
        // Per-file counts of placeholders, for the "exactly one" report.
        let mut placeholder_counts: BTreeMap<usize, Vec<String>> = BTreeMap::new();
        let mut no_marker = Vec::new();
        let (mut tables, mut matched) = (0usize, 0usize);
        let (mut fixture_tables, mut fixture_matched) = (0usize, 0usize);
        let mut exceptions: BTreeSet<(String, String)> = BTreeSet::new();
        let mut fixture_failures = Vec::new();
        let Some(skipped) = for_each_db(|db, objs| {
            let (Ok(container), Ok(msysdb)) = (
                only(objs, "Tables", TYPE_CONTAINER, Some(CONTAINERS)),
                only(objs, "MSysDb", TYPE_DATABASE, None),
            ) else {
                no_marker.push(db.label.clone());
                return;
            };
            let aces = read_aces(&mut db.reader).unwrap();
            let by_object = stored(&aces);
            let ph = placeholders(&aces, container.id, msysdb.id);
            placeholder_counts
                .entry(ph.len())
                .or_default()
                .push(db.label.clone());
            let Some(placeholder) = ph.iter().next().filter(|_| ph.len() == 1) else {
                return;
            };
            for t in objs.iter().filter(|o| o.is_user_table()) {
                let derived = derived_set(&aces, container.id, placeholder, &t.owner);
                let ok = derived == by_object.get(&t.id).cloned().unwrap_or_default();
                // The DAO-written fixtures of P2, P3 and P3b.
                let dao = db.fixture
                    && ["p2-", "p3-", "p3b-"]
                        .iter()
                        .any(|p| db.file.starts_with(p));
                tables += 1;
                matched += usize::from(ok);
                if dao {
                    fixture_tables += 1;
                    fixture_matched += usize::from(ok);
                    if !ok {
                        fixture_failures.push(format!("{} {}", db.label, t.name));
                    }
                }
                if !ok {
                    exceptions.insert((db.file.clone(), t.name.clone()));
                }
            }
        }) else {
            return;
        };
        skipped.show();
        for (n, files) in &placeholder_counts {
            println!("{n} placeholder SIDs: {} files", files.len());
            if *n != 1 {
                println!("   {files:?}");
            }
        }
        println!("derived == stored: {matched}/{tables} user tables");
        println!("DAO fixture tables: {fixture_matched}/{fixture_tables}");
        println!("exceptions: {exceptions:#?}");
        assert!(
            no_marker.is_empty(),
            "no single Tables/MSysDb: {no_marker:?}"
        );
        assert!(
            fixture_failures.is_empty(),
            "the DAO fixtures disagree: {fixture_failures:?}"
        );
        // Exactly one placeholder SID in every file: a file with none or several
        // is a file where derivation does not apply.
        let odd: Vec<_> = placeholder_counts
            .iter()
            .filter(|(n, _)| **n != 1)
            .collect();
        assert!(
            odd.is_empty(),
            "files without exactly one placeholder: {odd:?}"
        );
        if full_corpus() {
            assert_eq!(placeholder_counts[&1].len(), 113);
            assert_eq!(fixture_tables, 64);
            assert_eq!((matched, tables), (425, 435));
            let named: BTreeSet<(String, String)> = [
                ("binIdxTestV2010.accdb", "Test"),
                ("compIndexTestV2000.mdb", "Table1"),
                ("compIndexTestV2003.mdb", "Table1"),
                ("compIndexTestV2007.accdb", "Table1"),
                ("compIndexTestV2010.accdb", "Table1"),
                ("test2V2000.mdb", "MSP_PROJECTS"),
                ("test2V2003.mdb", "MSP_PROJECTS"),
                ("test2V2007.accdb", "MSP_PROJECTS"),
                ("test2V2010.accdb", "MSP_PROJECTS"),
                ("testEmoticonsV2010.accdb", "data"),
            ]
            .map(|(f, t)| (f.to_string(), t.to_string()))
            .into();
            assert_eq!(exceptions, named);
        }
    }

    /// Offsets of the sections of a tdef buffer (docs/write-format-notes.md):
    /// count blocks, columns, column names, real indexes, logical indexes,
    /// logical-index names.
    struct Sections {
        columns: usize,
        real: usize,
        logical: usize,
    }

    fn u16_at(b: &[u8], at: usize) -> usize {
        usize::from(u16::from_le_bytes([b[at], b[at + 1]]))
    }

    fn u32_at(b: &[u8], at: usize) -> u32 {
        u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
    }

    fn sections(b: &[u8]) -> Result<Sections, String> {
        let (cols, logical, real) = (
            u16_at(b, 45),
            u32_at(b, 47) as usize,
            u32_at(b, 51) as usize,
        );
        let columns = 63 + 12 * real;
        let mut at = columns + 25 * cols;
        for _ in 0..cols {
            at += 2 + u16_at(b, at);
        }
        let real_at = at;
        let logical_at = real_at + 52 * real;
        if logical_at + 28 * logical > b.len() {
            return Err("sections run past the page".to_string());
        }
        Ok(Sections {
            columns,
            real: real_at,
            logical: logical_at,
        })
    }

    /// Jackcess's MAGIC_TABLE_NUMBER, at +12 and in every column.
    const MAGIC_TABLE: u32 = 1625;
    /// The marker of a real-index section.
    const MAGIC_REAL: u32 = 1923;
    /// `00 ffffffff 00000000 04 04` and the zeros after the type.
    const LOGICAL_TAIL_HEAD: [u8; 11] = [0, 0xFF, 0xFF, 0xFF, 0xFF, 0, 0, 0, 0, 4, 4];

    /// `(file, table)` of the P3b tables whose maps grew past a new table's.
    const GROWN: [(&str, &str); 7] = [
        ("p3b-ace12.accdb", "t_text"),
        ("p3b-ace14.accdb", "t_text"),
        ("p3b-ace14.accdb", "t_sweep"),
        ("p3b-ace14.accdb", "t_sweep2"),
        ("p3b-jet4.mdb", "t_text"),
        ("p3b-jet4.mdb", "t_sweep"),
        ("p3b-jet4.mdb", "t_sweep2"),
    ];

    #[test]
    fn dao_tdef_layout_census() {
        let mut failures: Vec<String> = Vec::new();
        let mut checked = 0usize;
        let mut multi_page = Vec::new();
        let mut big_t = Vec::new();
        let (mut host_rows, mut logical_entries, mut real_sections, mut columns) = (0, 0, 0, 0);
        let (mut fk_entries, mut grown_rows) = (0, Vec::new());
        let Some(skipped) = for_each_db(|db, objs| {
            let dao = db.fixture
                && ["p2-", "p3-", "p3b-"]
                    .iter()
                    .any(|p| db.file.starts_with(p));
            if !dao {
                return;
            }
            for t in objs.iter().filter(|o| o.is_user_table()) {
                let tdef = (t.id & 0xFF_FFFF) as u32;
                let who = format!("{} {} (T={tdef})", db.label, t.name);
                let mut pages = Pages::new(&mut db.reader);
                let raw = tdef_raw::parse(&mut pages, tdef).unwrap();
                if raw.chain.len() != 1 {
                    multi_page.push(who);
                    continue;
                }
                let page = pages.get(tdef).unwrap();
                let b = &page.bytes;
                let len = u32_at(b, 8) as usize;
                let s = sections(b).unwrap();
                let (ncols, nlog, nreal) = (
                    u16_at(b, 45),
                    u32_at(b, 47) as usize,
                    u32_at(b, 51) as usize,
                );
                let mut bad = |what: String| failures.push(format!("{who}: {what}"));

                // F1: the header.
                if b[..2] != [0x02, 0x01] {
                    bad(format!("type/signature {:02X?}", &b[..2]));
                }
                if u16_at(b, 2) != 4096 - len - 8 {
                    bad(format!("free {} != 4096 - {len} - 8", u16_at(b, 2)));
                }
                if u32_at(b, 4) != 0 {
                    bad("next page is not 0".to_string());
                }
                if u32_at(b, 12) != MAGIC_TABLE {
                    bad(format!("+12 is {}, not 1625", u32_at(b, 12)));
                }
                if b[24] != 0x01 {
                    bad(format!("+24 is {:#x}", b[24]));
                }
                if b[40] != 0x4E {
                    bad(format!("+40 is {:#x}", b[40]));
                }
                if u16_at(b, 41) != ncols {
                    bad(format!("max cols {} != cols {ncols}", u16_at(b, 41)));
                }
                if nlog != raw.logical.len() || nreal != raw.real_idxs.len() {
                    bad("index counts disagree with tdef_raw".to_string());
                }
                let host = tdef + 1;
                if u32_at(b, 55) != host << 8 || u32_at(b, 59) != (host << 8) | 1 {
                    bad(format!(
                        "owned/free pg_row {:#x}/{:#x}, host {host}",
                        u32_at(b, 55),
                        u32_at(b, 59)
                    ));
                }

                // F2: the magic opens every column descriptor.
                for k in 0..ncols {
                    columns += 1;
                    let at = s.columns + 25 * k;
                    if u32_at(b, at + 1) != MAGIC_TABLE {
                        bad(format!("column {k}: +1 is {}", u32_at(b, at + 1)));
                    }
                }

                // F4: real-index sections, map pg_row (T+1, row 2+i).
                for i in 0..nreal {
                    real_sections += 1;
                    let at = s.real + 52 * i;
                    if u32_at(b, at) != MAGIC_REAL {
                        bad(format!("real index {i}: marker {}", u32_at(b, at)));
                    }
                    if u32_at(b, at + 34) != (host << 8) | (2 + i as u32) {
                        bad(format!("real index {i}: map {:#x}", u32_at(b, at + 34)));
                    }
                }

                // F5: logical entries.
                for i in 0..nlog {
                    logical_entries += 1;
                    let e = &b[s.logical + 28 * i..s.logical + 28 * (i + 1)];
                    let ty = e[23];
                    if ty != raw.logical[i].index_type {
                        bad(format!("logical {i}: type {ty} != tdef_raw's"));
                    }
                    if ty == 2 {
                        // A relationship entry (DAO `Relations`, not DDL): its
                        // own layout, checked only for the fields it shares.
                        fk_entries += 1;
                        if u32_at(e, 0) != MAGIC_TABLE
                            || e[24..28] != [0; 4]
                            || e[21] > 1
                            || e[22] > 1
                        {
                            bad(format!("relationship entry {i}: {e:02X?}"));
                        }
                        continue;
                    }
                    if u32_at(e, 0) != MAGIC_TABLE
                        || e[12..23] != LOGICAL_TAIL_HEAD
                        || ty > 1
                        || e[24..28] != [0; 4]
                    {
                        bad(format!("logical {i}: {e:02X?}"));
                    }
                }

                // F8: the map host's rows are 69 bytes, for a tdef page < 512.
                let pointers: Vec<u32> = [raw.owned_map, raw.free_map]
                    .into_iter()
                    .chain(raw.real_idxs.iter().map(|r| r.usage_map))
                    .chain(raw.lval.iter().flat_map(|l| [l.owned, l.free]))
                    .collect();
                if tdef < 512 {
                    // The tables the P3b sweeps filled grew their maps in place
                    // (tens to hundreds of pages): the bitmap is then longer than
                    // the 64 bytes of a new table's, in whole words.
                    let grown = GROWN.contains(&(db.file.as_str(), t.name.as_str()));
                    for p in pointers {
                        host_rows += 1;
                        match pages.row(p) {
                            Ok(_) if p >> 8 != host => {
                                bad(format!("map row {p:#x} is not on page {host}"))
                            }
                            Ok(r) => {
                                let n = r.bytes().len();
                                if grown {
                                    grown_rows.push(n);
                                    if n < 69 || (n - 5) % 4 != 0 {
                                        bad(format!("grown map row {p:#x}: {n} bytes"));
                                    }
                                } else if n != 69 {
                                    bad(format!("map row {p:#x}: {n} bytes, not 69"));
                                }
                            }
                            Err(e) => bad(format!("map row {p:#x}: {e}")),
                        }
                    }
                } else {
                    big_t.push(who.clone());
                }
                checked += 1;
                println!(
                    "{who}: len {len}, {ncols} columns, {nreal} real, {nlog} logical; \
                     header, column magic, real marker/map, logical tail, host rows ok"
                );
            }
        }) else {
            return;
        };
        skipped.show();
        println!(
            "{checked} tables; {columns} columns, {real_sections} real sections, \
             {logical_entries} logical entries, {host_rows} map rows (T < 512)"
        );
        println!(
            "{fk_entries} relationship entries (type 2) checked on their own layout; \
             {} map rows of grown tables: {grown_rows:?}",
            grown_rows.len()
        );
        println!("multi-page tdefs skipped: {multi_page:?}");
        println!("T >= 512, map rows not checked: {big_t:?}");
        assert!(failures.is_empty(), "{failures:#?}");
        if full_corpus() {
            // 64 user tables in p2-, p3- and p3b-: 5
            // have a two-page tdef (`Table2`), which is skipped.
            assert_eq!((checked, multi_page.len()), (59, 5));
            assert_eq!(
                (columns, real_sections, logical_entries, fk_entries),
                (243, 100, 103, 6)
            );
            assert_eq!((host_rows, grown_rows.len(), big_t.len()), (224, 37, 2));
        }
    }
}

/// The key of an index name: the name as a Text value in the catalog's
/// collation, ascending (what the sort of a logical index name is compared
/// by). Every parameter is admitted (`all_proven`): this is a census of
/// Access's order, not of what the writer may encode today.
fn name_key(
    coll: Collation,
    enc: crate::encoding::TextEncoding,
    name: &str,
) -> Result<Vec<u8>, String> {
    let units: Vec<u8> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let col = KeyColumn {
        ty: KeyType::Text { coll, enc },
        ascending: true,
    };
    keys::encode(&[col], &[Raw::Bytes(&units)])
}

/// Whether `names` are in non-decreasing order of `key`.
fn sorted_by<K: Ord>(names: &[String], key: impl Fn(&str) -> K) -> bool {
    names.windows(2).all(|w| key(&w[0]) <= key(&w[1]))
}

#[test]
fn logical_names_sorted_by_collation_key() {
    use super::collate::proven::all_proven;
    // Names `a` before `b` in the same table, confirmed by the key rule.
    let known = [
        ("Users2_9_idx", "Users2CID_0"),
        ("I_MSP_PROJECTS", "I_PROJ_NAME"),
    ];
    let mut confirmed = [0usize; 2];
    let (mut tables, mut single_page, mut multi_page) = (0usize, 0usize, 0usize);
    let (mut with_pair, mut sorted, mut ties) = (0usize, 0usize, 0usize);
    // Tables of two or more logical names: how many each alternative rule fits.
    let (mut ascii_upper, mut ci_ordinal, mut ordinal) = (0usize, 0usize, 0usize);
    let (mut no_collation, mut unkeyable) = (Vec::new(), Vec::new());
    let mut counter_examples: Vec<String> = Vec::new();
    let mut by_cohort: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    let Some(skipped) = for_each_db(|db, _| {
        let Some(coll) = Collation::of(db.header_sort) else {
            no_collation.push(db.label.clone());
            return;
        };
        let enc = db.reader.text_encoding();
        let catalog = read_catalog(&mut db.reader).unwrap();
        let mut tdefs = vec![("MSysObjects".to_string(), CATALOG_PAGE)];
        tdefs.extend(
            catalog
                .iter()
                .filter(|e| e.object_type == ObjectType::Table)
                .map(|e| (e.name.clone(), e.table_page)),
        );
        for (table, page) in tdefs {
            tables += 1;
            let Ok(raw) = tdef_raw::parse(&mut Pages::new(&mut db.reader), page) else {
                continue;
            };
            // Multi-page tdefs are checked too (the order is a property of
            // the stored names, and `MSP_PROJECTS` is one): counted apart.
            if raw.chain.len() == 1 {
                single_page += 1;
            } else {
                multi_page += 1;
            }
            let Ok(def) = read_table_def(&mut db.reader, &table, page) else {
                continue;
            };
            let names: Vec<String> = def.indexes.iter().map(|i| i.name.clone()).collect();
            if names.len() < 2 {
                continue;
            }
            // `all_proven` is per thread and scoped to the closure.
            let keyed: Result<Vec<_>, _> = all_proven(|| {
                names
                    .iter()
                    .map(|n| name_key(coll, enc, n))
                    .collect::<Result<Vec<_>, _>>()
            });
            let Ok(keyed) = keyed else {
                unkeyable.push(format!("{} {table}", db.label));
                continue;
            };
            with_pair += 1;
            let cohort = by_cohort.entry(db.cohort.clone()).or_default();
            cohort.0 += 1;
            ties += usize::from(keyed.windows(2).any(|w| w[0] == w[1]));
            ascii_upper += usize::from(sorted_by(&names, |n| n.to_ascii_uppercase()));
            ci_ordinal += usize::from(sorted_by(&names, |n| n.to_lowercase()));
            ordinal += usize::from(sorted_by(&names, |n| n.to_string()));
            if keyed.windows(2).all(|w| w[0] <= w[1]) {
                sorted += 1;
                cohort.1 += 1;
            } else {
                let order: Vec<_> = names
                    .iter()
                    .map(|n| {
                        format!(
                            "{n}({})",
                            def.indexes
                                .iter()
                                .find(|i| &i.name == n)
                                .map_or(0, |i| i.index_type)
                        )
                    })
                    .collect();
                counter_examples.push(format!("{} {table}: {order:?}", db.label));
            }
            for (k, (a, b)) in known.iter().enumerate() {
                let pos = |n: &str| names.iter().position(|x| x == n);
                if let (Some(x), Some(y)) = (pos(a), pos(b)) {
                    assert!(x < y, "{} {table}: {a} must come before {b}", db.label);
                    // And the key rule says so too, for a reason (not by luck).
                    assert!(
                        keyed[x] < keyed[y],
                        "{} {table}: key({a}) >= key({b})",
                        db.label
                    );
                    confirmed[k] += 1;
                }
            }
        }
    }) else {
        return;
    };
    skipped.show();
    println!("{tables} tables: {single_page} single-page, {multi_page} multi-page (both checked)");
    println!(
        "{} files without a collation (sort not 1033/0/0|1), skipped: {no_collation:?}",
        no_collation.len()
    );
    println!("tables with an index name that has no key: {unkeyable:?}");
    println!("tables with 2+ logical names: {with_pair}");
    println!("  in collation-key order: {sorted} (ties in the key: {ties})");
    println!("  in ASCII-uppercase order: {ascii_upper}; lowercase order: {ci_ordinal}; plain ordinal: {ordinal}");
    println!("  by cohort (tables, sorted): {by_cohort:?}");
    println!("known pairs confirmed: {confirmed:?}");
    println!("counter-examples: {counter_examples:#?}");
    assert!(
        counter_examples.is_empty(),
        "the collation-key rule fails on {} tables: {counter_examples:#?}",
        counter_examples.len()
    );
    if full_corpus() {
        // `Users2_9_idx` < `Users2CID_0` in the 4 `fixedTextTest*`, and
        // `I_MSP_PROJECTS` < `I_PROJ_NAME` in the 4 `test2V*` `MSP_PROJECTS`.
        assert_eq!(confirmed, [4, 4]);
        // The ASCII-uppercase order is contradicted by the corpus.
        assert!(ascii_upper < with_pair);
        // Pinned: 896 tables of two or more names, all in key order; the
        // ASCII-uppercase order fits 845 of them (51 counter-examples).
        assert_eq!((with_pair, ascii_upper), (896, 845));
        assert_eq!(no_collation.len(), 24);
    }
}

// ---------------------------------------------------------------------------
// D1: the Access DDL probe (docs/write-plan-p4.md, bead D1;
// scripts/vm/probe-p4.ps1; report docs/vm-runs/2026-12-13-p4-probe.md).
//
// The probe files are local and gitignored (`tests/write-fixtures/p4-probe/`):
// every test here skips, printing why, when they are absent.
// ---------------------------------------------------------------------------

mod probe {
    use std::collections::HashMap;

    use super::super::ddl::{
        derive, only, placeholders, stored, AceKey, CONTAINERS, TYPE_CONTAINER, TYPE_DATABASE,
    };
    use super::super::tdef_new::Segments;
    use super::*;

    const PS: usize = 4096;
    /// The owner field of a long-value data page: "LVAL" read as a u32.
    const LVAL_TAG: u32 = 0x4C41_564C;

    /// The probe bases: (name, extension).
    pub(in crate::write) const SMALL: [(&str, &str); 5] = [
        ("jet4", "mdb"),
        ("jet4x", "mdb"),
        ("ace12", "accdb"),
        ("ace14", "accdb"),
        ("ace14leg", "accdb"),
    ];
    pub(in crate::write) const BIG: [(&str, &str); 3] = [
        ("big-jet4", "mdb"),
        ("big-ace14", "accdb"),
        ("big-ace14leg", "accdb"),
    ];

    pub(in crate::write) fn probe_dir() -> PathBuf {
        fixture_dir().join("p4-probe")
    }

    /// One probe file: its bytes, a reader over them and its catalog rows.
    pub(in crate::write) struct Img {
        pub label: String,
        pub bytes: Vec<u8>,
        pub reader: PageReader,
        pub objs: Vec<Obj>,
        pub header_sort: [u8; 4],
    }

    impl Img {
        pub fn pages(&self) -> u32 {
            (self.bytes.len() / PS) as u32
        }

        pub fn page(&self, n: u32) -> &[u8] {
            &self.bytes[n as usize * PS..(n as usize + 1) * PS]
        }

        /// The tdef page of the table `name`, by the catalog.
        pub fn table_page(&mut self, name: &str) -> Option<u32> {
            let catalog = read_catalog(&mut self.reader).ok()?;
            find_table(&catalog, name).ok().map(|e| e.table_page)
        }
    }

    /// `<base>-<step>.<ext>`, or `None` (a note is printed) when absent.
    pub(in crate::write) fn open(base: &str, step: &str, ext: &str) -> Option<Img> {
        let path = probe_dir().join(format!("{base}-{step}.{ext}"));
        let Ok(bytes) = std::fs::read(&path) else {
            eprintln!("SKIP: {} not found", path.display());
            return None;
        };
        let mut reader = PageReader::open_reader(Cursor::new(bytes.clone())).ok()?;
        let page0 = reader.read_page_copy(0).ok()?;
        let objs = read_objects(&mut reader).ok()?;
        Some(Img {
            label: format!("{base}-{step}"),
            bytes,
            reader,
            objs,
            header_sort: [page0[0x6E], page0[0x6F], page0[0x70], page0[0x71]],
        })
    }

    pub(in crate::write) fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect::<String>()
    }

    fn short(v: &Value) -> String {
        match v {
            Value::Binary(b) if b.len() > 12 => format!("x{}..({}B)", hex(&b[..8]), b.len()),
            Value::Binary(b) => format!("x{}", hex(b)),
            Value::Text(s) => format!("{s:?}"),
            Value::Null => "NULL".to_string(),
            other => format!("{other:?}"),
        }
    }

    /// The columns and rows of a table, rendered one string a row.
    fn render_rows(img: &mut Img, name: &str, page: u32) -> Result<Vec<String>, String> {
        let def = read_table_def(&mut img.reader, name, page).map_err(|e| e.to_string())?;
        let got = read_table_rows(&mut img.reader, &def).map_err(|e| e.to_string())?;
        if got.skipped_rows > 0 {
            return Err(format!("{} unreadable rows", got.skipped_rows));
        }
        Ok(got
            .rows
            .iter()
            .map(|r| {
                def.columns
                    .iter()
                    .zip(r)
                    .map(|(c, v)| format!("{}={}", c.name, short(v)))
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect())
    }

    /// Rows only in `a`, rows only in `b` (as multisets).
    fn multiset_diff(a: &[String], b: &[String]) -> (Vec<String>, Vec<String>) {
        let mut count: BTreeMap<&str, i64> = BTreeMap::new();
        for r in a {
            *count.entry(r).or_default() += 1;
        }
        for r in b {
            *count.entry(r).or_default() -= 1;
        }
        let (mut only_a, mut only_b) = (Vec::new(), Vec::new());
        for (r, n) in count {
            for _ in 0..n.max(0) {
                only_a.push(r.to_string());
            }
            for _ in 0..(-n).max(0) {
                only_b.push(r.to_string());
            }
        }
        (only_a, only_b)
    }

    /// What one table of a file did between two images.
    pub(in crate::write) struct RowDelta {
        pub table: String,
        pub removed: Vec<String>,
        pub added: Vec<String>,
        pub note: Option<String>,
    }

    /// Row changes of every table of the catalog (system tables included)
    /// between `before` and `after`. A table that only the after file has is
    /// reported as all-added.
    pub(in crate::write) fn row_deltas(before: &mut Img, after: &mut Img) -> Vec<RowDelta> {
        let mut tables: BTreeMap<String, u32> = BTreeMap::new();
        tables.insert("MSysObjects".to_string(), CATALOG_PAGE);
        for img in [&*before, &*after] {
            for o in img.objs.iter().filter(|o| o.ty == 1) {
                tables.insert(o.name.clone(), (o.id & 0xFF_FFFF) as u32);
            }
        }
        let mut out = Vec::new();
        for (name, _) in tables.clone() {
            let (pb, pa) = (
                before.table_page(&name).or(Some(0)).filter(|p| *p != 0),
                after.table_page(&name).or(Some(0)).filter(|p| *p != 0),
            );
            let rb = pb.map(|p| render_rows(before, &name, p));
            let ra = pa.map(|p| render_rows(after, &name, p));
            let delta = match (rb, ra) {
                (Some(Ok(b)), Some(Ok(a))) => {
                    let (removed, added) = multiset_diff(&b, &a);
                    RowDelta {
                        table: name,
                        removed,
                        added,
                        note: None,
                    }
                }
                (None, Some(Ok(a))) => RowDelta {
                    table: name,
                    removed: Vec::new(),
                    added: a,
                    note: Some("table only in the after file".to_string()),
                },
                (b, a) => RowDelta {
                    table: name,
                    removed: Vec::new(),
                    added: Vec::new(),
                    note: Some(format!(
                        "unreadable: before {:?}, after {:?}",
                        b.map(|r| r.err()),
                        a.map(|r| r.err())
                    )),
                },
            };
            out.push(delta);
        }
        out
    }

    /// The owner table name of each tdef page, from the catalog rows.
    fn owner_names(imgs: &[&Img]) -> HashMap<u32, String> {
        let mut m = HashMap::new();
        m.insert(CATALOG_PAGE, "MSysObjects".to_string());
        for img in imgs {
            for o in img.objs.iter().filter(|o| o.ty == 1) {
                m.insert((o.id & 0xFF_FFFF) as u32, o.name.clone());
            }
        }
        m
    }

    fn page_label(n: u32, p: &[u8], owners: &HashMap<u32, String>) -> String {
        let owner = |p: &[u8]| {
            let o = u32::from_le_bytes([p[4], p[5], p[6], p[7]]);
            owners
                .get(&o)
                .cloned()
                .unwrap_or_else(|| format!("page {o}"))
        };
        match p[0] {
            0x00 => "zero page".to_string(),
            0x01 if n == 1 => "global usage map (page 1)".to_string(),
            0x01 if u32::from_le_bytes([p[4], p[5], p[6], p[7]]) == LVAL_TAG => {
                "long-value (LVAL) data page".to_string()
            }
            0x01 if u32::from_le_bytes([p[4], p[5], p[6], p[7]]) == 0 => {
                "map host page (owner 0)".to_string()
            }
            0x01 => format!("data of {}", owner(p)),
            0x02 => format!(
                "tdef of {}",
                owners.get(&n).cloned().unwrap_or_else(|| "?".into())
            ),
            0x03 => format!("index node of {}", owner(p)),
            0x04 => format!("index leaf of {}", owner(p)),
            0x05 => "usage-map bitmap page".to_string(),
            t => format!("type {t:#04x}"),
        }
    }

    /// Byte ranges in which `a` and `b` differ, at most `max`, as text.
    pub(in crate::write) fn ranges(a: &[u8], b: &[u8], max: usize) -> String {
        let mut out: Vec<(usize, usize)> = Vec::new();
        for i in 0..a.len().min(b.len()) {
            if a[i] != b[i] {
                match out.last_mut() {
                    Some(r) if i <= r.1 + 8 => r.1 = i + 1,
                    _ => out.push((i, i + 1)),
                }
            }
        }
        let n = out.len();
        let shown: Vec<String> = out
            .iter()
            .take(max)
            .map(|(s, e)| format!("{s}..{e}"))
            .collect();
        format!(
            "{}{}",
            shown.join(","),
            if n > max {
                format!(",+{} more", n - max)
            } else {
                String::new()
            }
        )
    }

    /// Changed and new pages between two images, grouped by label.
    pub(in crate::write) struct PageDiff {
        /// label -> pages
        pub changed: BTreeMap<String, Vec<u32>>,
        pub new: BTreeMap<String, Vec<u32>>,
    }

    pub(in crate::write) fn page_diff(before: &Img, after: &Img) -> PageDiff {
        let owners = owner_names(&[before, after]);
        let (n0, n1) = (before.pages(), after.pages());
        let mut d = PageDiff {
            changed: BTreeMap::new(),
            new: BTreeMap::new(),
        };
        for n in 0..n1 {
            let pa = after.page(n);
            if n < n0 {
                let pb = before.page(n);
                if pa != pb {
                    d.changed
                        .entry(page_label(n, pa, &owners))
                        .or_default()
                        .push(n);
                }
            } else {
                d.new.entry(page_label(n, pa, &owners)).or_default().push(n);
            }
        }
        d
    }

    fn pages_text(p: &[u32]) -> String {
        if p.len() <= 10 {
            format!("{p:?}")
        } else {
            format!("{:?}..{:?} ({} pages)", &p[..3], &p[p.len() - 2..], p.len())
        }
    }

    pub(in crate::write) fn print_page_diff(title: &str, before: &Img, after: &Img) -> PageDiff {
        let d = page_diff(before, after);
        println!(
            "{title}: {} -> {} pages ({} -> {} bytes)",
            before.pages(),
            after.pages(),
            before.bytes.len(),
            after.bytes.len()
        );
        println!("  changed pages (existing), by type and owner:");
        for (label, p) in &d.changed {
            println!("    {label}: {}", pages_text(p));
        }
        if d.changed.is_empty() {
            println!("    (none)");
        }
        println!("  new pages, by type and owner:");
        for (label, p) in &d.new {
            println!("    {label}: {}", pages_text(p));
        }
        if d.new.is_empty() {
            println!("    (none)");
        }
        d
    }

    pub(in crate::write) fn print_row_deltas(title: &str, deltas: &[RowDelta]) {
        println!("  {title}: rows by table (only tables that changed):");
        let mut any = false;
        for d in deltas {
            if d.removed.is_empty() && d.added.is_empty() && d.note.is_none() {
                continue;
            }
            any = true;
            println!(
                "    {}: +{} -{}{}",
                d.table,
                d.added.len(),
                d.removed.len(),
                d.note
                    .as_ref()
                    .map(|n| format!(" [{n}]"))
                    .unwrap_or_default()
            );
            for r in &d.removed {
                println!("      - {r}");
            }
            for r in &d.added {
                println!("      + {r}");
            }
        }
        if !any {
            println!("    (none)");
        }
    }

    // -- tdef view -----------------------------------------------------------

    pub(in crate::write) fn stored_name(raw: &[u8]) -> String {
        let units: Vec<u16> = raw[2..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16_lossy(&units)
    }

    pub(in crate::write) fn u16le(b: &[u8], at: usize) -> u16 {
        u16::from_le_bytes([b[at], b[at + 1]])
    }

    pub(in crate::write) fn u32le(b: &[u8], at: usize) -> u32 {
        u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
    }

    /// One logical index of a tdef with its real section.
    #[derive(Debug, Clone)]
    pub(in crate::write) struct Index {
        pub name: String,
        pub num: u32,
        pub real: u32,
        pub ty: u8,
        /// `(col_num, asc)` of the used slots.
        pub cols: Vec<(u16, bool)>,
        pub map: u32,
        pub root: u32,
        pub flags: u8,
        pub count_block: Vec<u8>,
    }

    pub(in crate::write) struct TdefView {
        pub seg: Segments,
        /// Logical indexes in stored order.
        pub indexes: Vec<Index>,
        pub col_names: Vec<String>,
    }

    pub(in crate::write) fn tdef_view(page: &[u8]) -> TdefView {
        let seg = Segments::split(page).expect("single-page tdef");
        let col_names = seg.col_names.iter().map(|n| stored_name(n)).collect();
        let mut indexes = Vec::new();
        for (e, n) in seg.logical.iter().zip(&seg.idx_names) {
            let real = u32le(e, 8);
            let sec = &seg.real[real as usize];
            indexes.push(Index {
                name: stored_name(n),
                num: u32le(e, 4),
                real,
                ty: e[23],
                cols: (0..10)
                    .map(|k| (u16le(sec, 4 + 3 * k), sec[6 + 3 * k] == 1))
                    .filter(|c| c.0 != 0xFFFF)
                    .collect(),
                map: u32le(sec, 34),
                root: u32le(sec, 38),
                flags: sec[46],
                count_block: seg.count_blocks[real as usize].clone(),
            });
        }
        TdefView {
            seg,
            indexes,
            col_names,
        }
    }

    // -- the p_all table ---------------------------------------------------------

    /// p_all's indexes as probe-p4.ps1 creates them, in creation order:
    /// (name, flag byte Access should write, logical type).
    pub(in crate::write) const P_ALL_INDEXES: [(&str, u8, u8); 13] = [
        ("pk", 0x89, 1),
        ("b_idx", 0x81, 0),
        ("A_idx", 0x80, 0),
        ("_x", 0x82, 0),
        ("a1", 0x88, 0),
        ("Z", 0x80, 0),
        ("Users2_9", 0x80, 0),
        ("Users2C", 0x80, 0),
        ("ux_ig", 0x83, 0),
        ("ux_rq", 0x89, 0),
        ("a-c", 0x80, 0),
        ("ab", 0x80, 0),
        ("rq_ig", 0x8A, 0),
    ];

    /// The Access-side facts about the catalog of an image that DDL copies.
    struct Markers {
        container: Obj,
        msysdb: Obj,
    }

    fn markers(img: &Img) -> Markers {
        Markers {
            container: only(&img.objs, "Tables", TYPE_CONTAINER, Some(CONTAINERS))
                .unwrap_or_else(|n| panic!("{}: {n} Tables containers", img.label))
                .clone(),
            msysdb: only(&img.objs, "MSysDb", TYPE_DATABASE, None)
                .unwrap_or_else(|n| panic!("{}: {n} MSysDb rows", img.label))
                .clone(),
        }
    }

    /// The MSysObjects row of `name`: column names and values.
    pub(in crate::write) fn catalog_row(img: &mut Img, name: &str) -> Option<Vec<(String, Value)>> {
        let def = read_table_def(&mut img.reader, "MSysObjects", CATALOG_PAGE).ok()?;
        let rows = read_table_rows(&mut img.reader, &def).ok()?.rows;
        let at = col(&def, "Name").ok()?;
        rows.into_iter()
            .find(|r| matches!(&r[at], Value::Text(t) if t == name))
            .map(|r| {
                def.columns
                    .iter()
                    .map(|c| c.name.clone())
                    .zip(r)
                    .collect::<Vec<_>>()
            })
    }

    pub(in crate::write) fn field<'a>(row: &'a [(String, Value)], name: &str) -> &'a Value {
        &row.iter().find(|(n, _)| n == name).unwrap().1
    }

    /// The changed pages that no p_all page explains, with their byte ranges
    /// and, for a tdef, the row count at +16.
    fn print_page_details(before: &Img, after: &Img, tdef_pages: &[u32]) {
        let owners = owner_names(&[before, after]);
        for n in 0..before.pages().min(after.pages()) {
            let (pb, pa) = (before.page(n), after.page(n));
            if pb == pa {
                continue;
            }
            let label = page_label(n, pa, &owners);
            let user = label.contains("p_all") || label.contains("tb_");
            if user || label.starts_with("data of MSys") || label.starts_with("index leaf of MSys")
            {
                continue;
            }
            let extra = if pa[0] == 0x02 && !tdef_pages.contains(&n) {
                format!(
                    "; rows {} -> {}, free {} -> {}",
                    u32le(pb, 16),
                    u32le(pa, 16),
                    u16le(pb, 2),
                    u16le(pa, 2)
                )
            } else {
                String::new()
            };
            println!("    page {n} ({label}): bytes {}{extra}", ranges(pb, pa, 8));
        }
    }

    /// Q1: what the DDL of step (a) touched.
    fn q1(base: &str, ext: &str) -> Option<()> {
        let mut before = open(base, "0", ext)?;
        let mut after = open(base, "a", ext)?;
        println!("\n=== (a) {base}: -0 -> -a ===");
        let d = print_page_diff(base, &before, &after);
        println!("  changed pages of system tables / page 0 / maps (byte ranges):");
        print_page_details(&before, &after, &[]);
        let t_all = after.table_page("p_all").unwrap();
        let p_all_host = {
            let raw = tdef_raw::parse(&mut Pages::new(&mut after.reader), t_all).unwrap();
            raw.owned_map >> 8
        };
        println!("  map rows changed on owner-0 pages other than p_all's host page {p_all_host}:");
        let mut foreign_map_rows = Vec::new();
        for n in 0..before.pages().min(after.pages()) {
            let (pb, pa) = (before.page(n), after.page(n));
            if pb != pa && pa[0] == 0x01 && u32le(pa, 4) == 0 && n != 1 && n != p_all_host {
                println!("    page {n}: bytes {}", ranges(pb, pa, 6));
                foreign_map_rows.extend(print_map_page_rows(&mut before, &after, n));
            }
        }
        // Kill gate (i), pages: only the two system tables' pages, the global
        // map, page 0 and p_all's own pages change.
        let owners = owner_names(&[&before, &after]);
        let mut stray = Vec::new();
        for n in 0..before.pages().min(after.pages()) {
            let (pb, pa) = (before.page(n), after.page(n));
            if pb == pa {
                continue;
            }
            let label = page_label(n, pa, &owners);
            let ok = n == 0
                || n == 1
                || n == p_all_host
                || label.contains("p_all")
                || ["MSysObjects", "MSysACEs"]
                    .iter()
                    .any(|t| label.ends_with(t))
                || (label == "map host page (owner 0)"
                    && foreign_map_rows
                        .iter()
                        .all(|w| w.starts_with("MSysObjects") || w.starts_with("MSysACEs")));
            if !ok {
                stray.push(format!("{n} ({label})"));
            }
        }
        println!("  changed pages outside the expected set: {stray:?}");
        assert!(
            stray.is_empty(),
            "{base}: unexpected changed pages {stray:?}"
        );
        let deltas = row_deltas(&mut before, &mut after);
        print_row_deltas("rows", &deltas);
        // The expected shape: MSysObjects +1 and MSysACEs +N, nothing else.
        let others: Vec<&str> = deltas
            .iter()
            .filter(|d| !(d.removed.is_empty() && d.added.is_empty()))
            .filter(|d| d.table != "MSysObjects" && d.table != "MSysACEs" && d.table != "p_all")
            .map(|d| d.table.as_str())
            .collect();
        println!("  other tables with a changed row: {others:?}");
        assert!(
            others.is_empty(),
            "{base}: unexpected row changes in {others:?}"
        );
        let objects = deltas.iter().find(|d| d.table == "MSysObjects").unwrap();
        assert_eq!(
            (objects.added.len(), objects.removed.len()),
            (1, 0),
            "{base}: MSysObjects"
        );
        let aces = deltas.iter().find(|d| d.table == "MSysACEs").unwrap();
        let want = if base == "jet4" { 2 } else { 3 };
        assert_eq!((aces.added.len(), aces.removed.len()), (want, 0), "{base}");
        // A new p_all page is either appended or a reused free page.
        let t = after.table_page("p_all").unwrap();
        let appended = t >= before.pages();
        println!(
            "  p_all T={t}: {} (file {} -> {} pages)",
            if appended {
                "appended"
            } else {
                "a REUSED free page"
            },
            before.pages(),
            after.pages()
        );
        let _ = d;
        Some(())
    }

    /// Q2: the new catalog row and the ACE rows against F9 / F11.
    fn q2(base: &str, ext: &str) -> Option<()> {
        let mut zero = open(base, "0", ext)?;
        let mut a = open(base, "a", ext)?;
        let m = markers(&zero);
        let t = a.table_page("p_all").unwrap();
        let row = catalog_row(&mut a, "p_all").expect("p_all row");
        let id = |n: &str| match field(&row, n) {
            v if int(v).is_some() => int(v).unwrap(),
            v => panic!("{base}: {n} is {v:?}"),
        };
        let ts = |n: &str| match field(&row, n) {
            Value::Timestamp(t) => *t,
            v => panic!("{base}: {n} is {v:?}"),
        };
        assert_eq!(id("Id"), i64::from(t), "{base}: Id is the tdef page");
        assert_eq!(id("ParentId"), m.container.id, "{base}: ParentId");
        assert_eq!(id("Type"), 1, "{base}: Type");
        assert_eq!(id("Flags"), 0, "{base}: Flags");
        assert_eq!(
            field(&row, "Owner"),
            &Value::Binary(m.msysdb.owner.clone()),
            "{base}: Owner is MSysDb's"
        );
        let nulls: Vec<&str> = row
            .iter()
            .map(|(n, _)| n.as_str())
            .filter(|n| {
                ![
                    "Id",
                    "ParentId",
                    "Name",
                    "Type",
                    "DateCreate",
                    "DateUpdate",
                    "Flags",
                    "Owner",
                ]
                .contains(n)
            })
            .collect();
        for n in &nulls {
            assert_eq!(field(&row, n), &Value::Null, "{base}: {n} is NULL");
        }
        let (created, updated) = (ts("DateCreate"), ts("DateUpdate"));
        // F9 said DateCreate == DateUpdate. p_all is one CREATE TABLE and 12
        // CREATE INDEX statements, and each index statement touches
        // DateUpdate: the finding is that they differ.
        println!(
            "\n=== {base}: p_all catalog row ===\n  Id {} (= T {t}), ParentId {} (Tables container), \
             Owner {} (= MSysDb Owner), NULL: {nulls:?}\n  DateCreate {created} DateUpdate {updated} \
             (DateUpdate - DateCreate = {:.1} s)",
            id("Id"),
            id("ParentId"),
            hex(&m.msysdb.owner),
            (updated - created) * 86400.0
        );
        assert!(updated >= created, "{base}: DateUpdate before DateCreate");

        // ACEs: stored rows of T == derive() from the container of -0.
        let aces0 = read_aces(&mut zero.reader).unwrap();
        let aces = read_aces(&mut a.reader).unwrap();
        let ph = placeholders(&aces0, m.container.id, m.msysdb.id);
        assert_eq!(ph.len(), 1, "{base}: placeholders {ph:?}");
        let placeholder = ph.iter().next().unwrap();
        let derived = derive(&aces0, m.container.id, placeholder, &m.msysdb.owner);
        let want: BTreeSet<AceKey> = derived
            .iter()
            .map(|(s, acm)| (s.clone(), *acm, false))
            .collect();
        let got = stored(&aces)
            .get(&i64::from(t))
            .cloned()
            .unwrap_or_default();
        let user_tables = zero.objs.iter().filter(|o| o.is_user_table()).count();
        let phys: Vec<(Vec<u8>, i64)> = aces
            .iter()
            .filter(|a| a.object == i64::from(t))
            .map(|a| (a.sid.clone(), a.acm))
            .collect();
        println!(
            "  ACEs: {} stored rows for T, derived {} ({} user tables in -0); placeholder {}; \
             derive == stored: {}; row order == derive order: {}",
            phys.len(),
            derived.len(),
            user_tables,
            hex(placeholder),
            want == got,
            phys == derived
        );
        for (sid, acm) in &phys {
            println!("    SID {} ACM {acm}", hex(sid));
        }
        assert_eq!(want, got, "{base}: ACE rows differ from the derivation");
        assert!(got.iter().all(|k| !k.2), "{base}: inheritable stored ACE");
        if base == "jet4" {
            // Y3's zero-table oracle: a fresh CreateDatabase file.
            assert_eq!(user_tables, 0, "jet4 is a fresh CreateDatabase file");
        }
        Some(())
    }

    /// The text key of `name` in the collation of `img`.
    fn key_of(img: &Img, name: &str) -> Vec<u8> {
        let coll = Collation::of(img.header_sort).expect("a collation");
        let enc = crate::encoding::TextEncoding::Unicode;
        super::super::collate::proven::all_proven(|| name_key(coll, enc, name))
            .unwrap_or_else(|e| panic!("{}: key of {name:?}: {e}", img.label))
    }

    fn flag_text(f: u8) -> String {
        format!(
            "{f:#04x} (unique {}, ignore_nulls {}, required {})",
            f & 1 != 0,
            f & 2 != 0,
            f & 8 != 0
        )
    }

    /// Q3 and Q4: the order of the logical names and the flag bytes of p_all.
    fn q3_q4(base: &str, ext: &str) -> Option<()> {
        let mut a = open(base, "a", ext)?;
        let t = a.table_page("p_all").unwrap();
        let tdef = tdef_view(a.page(t));
        let names: Vec<String> = tdef.indexes.iter().map(|i| i.name.clone()).collect();
        println!("\n=== {base}: p_all logical index order (Q3) and flags (Q4) ===");
        println!("  stored order: {names:?}");
        let by_key = {
            let mut v = names.clone();
            v.sort_by_key(|n| key_of(&a, n));
            v
        };
        let ordinal = {
            let mut v = names.clone();
            v.sort_by_key(|n| n.to_lowercase());
            v
        };
        let ascii_upper = {
            let mut v = names.clone();
            v.sort_by_key(|n| n.to_ascii_uppercase());
            v
        };
        println!("  Access == collation-key order: {}", names == by_key);
        println!("  Access == lowercased ordinal order: {}", names == ordinal);
        println!(
            "  Access == ASCII-uppercase order: {}",
            names == ascii_upper
        );
        let pos = |n: &str| names.iter().position(|x| x == n).unwrap();
        let pair = |x: &str, y: &str| {
            let first = if pos(x) < pos(y) { x } else { y };
            let ours = if key_of(&a, x) < key_of(&a, y) { x } else { y };
            format!("Access {first} first, our key {ours} first")
        };
        println!("  a-c / ab: {}", pair("a-c", "ab"));
        println!("  a1 / A_idx: {}", pair("a1", "A_idx"));
        assert_eq!(names, by_key, "{base}: not in collation-key order");

        // Q4: numbers and flags, by creation order.
        println!("  creation order -> name, num, real, type, flags:");
        let mut flag_set = BTreeSet::new();
        for (k, (name, want_flags, want_ty)) in P_ALL_INDEXES.iter().enumerate() {
            let ix = tdef
                .indexes
                .iter()
                .find(|i| i.name == *name)
                .unwrap_or_else(|| panic!("{base}: no index {name}"));
            println!(
                "    {k:2} {name:9} num {} real {} type {} cols {:?} flags {}",
                ix.num,
                ix.real,
                ix.ty,
                ix.cols,
                flag_text(ix.flags)
            );
            assert_eq!((ix.num, ix.real), (k as u32, k as u32), "{base} {name}");
            assert_eq!(ix.ty, *want_ty, "{base} {name}: logical type");
            assert_eq!(ix.flags, *want_flags, "{base} {name}: flags");
            flag_set.insert(ix.flags);
        }
        let allowed: BTreeSet<u8> = [0x80, 0x81, 0x82, 0x88, 0x89, 0x83, 0x8A].into();
        println!(
            "  flag values seen: {:02x?}; all in G8's set: {}",
            flag_set.iter().collect::<Vec<_>>(),
            flag_set.is_subset(&allowed)
        );
        assert!(flag_set.is_subset(&allowed), "{base}: flags outside G8");
        assert_eq!(tdef.indexes.len(), P_ALL_INDEXES.len());
        Some(())
    }

    /// Every map row pointer of every table of `img`, with a label.
    fn map_pointers(img: &mut Img) -> HashMap<u32, String> {
        let mut out = HashMap::new();
        let tables: Vec<(String, u32)> = img
            .objs
            .iter()
            .filter(|o| o.ty == 1)
            .map(|o| (o.name.clone(), (o.id & 0xFF_FFFF) as u32))
            .chain([("MSysObjects".to_string(), CATALOG_PAGE)])
            .collect();
        for (name, page) in tables {
            let Ok(raw) = tdef_raw::parse(&mut Pages::new(&mut img.reader), page) else {
                continue;
            };
            out.insert(raw.owned_map, format!("{name} owned map"));
            out.insert(raw.free_map, format!("{name} free map"));
            for (i, r) in raw.real_idxs.iter().enumerate() {
                out.insert(r.usage_map, format!("{name} index #{i} map"));
            }
            for l in &raw.lval {
                out.insert(l.owned, format!("{name} col {} LVAL owned map", l.col_num));
                out.insert(l.free, format!("{name} col {} LVAL free map", l.col_num));
            }
        }
        out
    }

    /// For a changed owner-0 data page that is not a new table's host: which
    /// rows changed and whose map they are.
    fn print_map_page_rows(before: &mut Img, after: &Img, n: u32) -> Vec<String> {
        let mut who = Vec::new();
        let owners = map_pointers(before);
        let (pb, pa) = (before.page(n).to_vec(), after.page(n));
        let dp = super::super::pages::parse_data_page(pa);
        for (row, slot) in dp.slots.iter().enumerate() {
            if !slot.ok || slot.end > pa.len() {
                continue;
            }
            let (rb, ra) = (&pb[slot.start..slot.end], &pa[slot.start..slot.end]);
            if rb != ra {
                let pg_row = (n << 8) | row as u32;
                let d = rb.iter().zip(ra).position(|(x, y)| x != y).unwrap();
                who.push(owners.get(&pg_row).cloned().unwrap_or_default());
                println!(
                    "      row {row} (pg_row {pg_row:#x}, {}): byte {d} of {} {:#04x} -> {:#04x}",
                    owners
                        .get(&pg_row)
                        .map_or("not a map of any table", |s| s.as_str()),
                    ra.len(),
                    rb[d],
                    ra[d]
                );
            }
        }
        who
    }

    /// Q6: CREATE INDEX on an existing table (`-b0` -> `-b1`).
    fn q6(base: &str, ext: &str) -> Option<()> {
        let mut b0 = open(base, "b0", ext)?;
        let mut b1 = open(base, "b1", ext)?;
        println!("\n=== (b) {base}: -b0 -> -b1 ===");
        print_page_diff(base, &b0, &b1);
        print_page_details(&b0, &b1, &[]);
        let deltas = row_deltas(&mut b0, &mut b1);
        print_row_deltas("rows", &deltas);
        println!("  DateCreate / DateUpdate of the b0 tables (seconds apart), before and after the CREATE INDEXes:");
        for table in ["tb_par", "tb_plain", "tb_memo", "tb_child"] {
            let secs = |img: &mut Img| {
                let row = catalog_row(img, table).unwrap();
                match (field(&row, "DateCreate"), field(&row, "DateUpdate")) {
                    (Value::Timestamp(c), Value::Timestamp(u)) => (u - c) * 86400.0,
                    other => panic!("{other:?}"),
                }
            };
            println!(
                "    {table}: {:.2} s -> {:.2} s",
                secs(&mut b0),
                secs(&mut b1)
            );
        }
        // Y7 / kill gate (iii): the rows that changed, the pages that changed.
        let changed_tables: Vec<&str> = deltas
            .iter()
            .filter(|d| !(d.removed.is_empty() && d.added.is_empty()))
            .map(|d| d.table.as_str())
            .collect();
        assert_eq!(
            changed_tables,
            ["MSysObjects"],
            "{base}: rows changed outside MSysObjects"
        );
        let objects = deltas.iter().find(|d| d.table == "MSysObjects").unwrap();
        assert_eq!(
            (objects.removed.len(), objects.added.len()),
            (3, 3),
            "{base}"
        );
        // Each of the 3 rows changes in DateUpdate alone.
        let strip = |r: &str| {
            r.split(' ')
                .filter(|f| !f.starts_with("DateUpdate="))
                .collect::<Vec<_>>()
                .join(" ")
        };
        let (mut rs, mut ad): (Vec<String>, Vec<String>) = (
            objects.removed.iter().map(|r| strip(r)).collect(),
            objects.added.iter().map(|r| strip(r)).collect(),
        );
        rs.sort();
        ad.sort();
        assert_eq!(
            rs, ad,
            "{base}: a MSysObjects row changed in more than DateUpdate"
        );
        // Pages that may change: page 0, the global map (page 1), the data
        // pages of MSysObjects, and per table its tdef, its map host page and
        // the pages of the new indexes.
        let owners = owner_names(&[&b0, &b1]);
        let mut allowed: BTreeSet<u32> = [0u32, 1].into();
        for n in 0..b0.pages() {
            if page_label(n, b1.page(n), &owners) == "data of MSysObjects" {
                allowed.insert(n);
            }
        }
        for table in ["tb_plain", "tb_memo", "tb_child"] {
            let t = b0.table_page(table).unwrap();
            assert_eq!(b1.table_page(table), Some(t), "{base} {table}: T moved");
            let (v0, v1) = (tdef_view(b0.page(t)), tdef_view(b1.page(t)));
            let (n0, n1) = (v0.indexes.len(), v1.indexes.len());
            println!("  --- {table} (T={t}) ---");
            let (p0, p1) = (b0.page(t).to_vec(), b1.page(t).to_vec());
            let (p0, p1) = (&p0[..], &p1[..]);
            println!(
                "  tdef header: free {} -> {}, len {} -> {}, logical {} -> {}, real {} -> {}; \
                 other header bytes changed: {}",
                u16le(p0, 2),
                u16le(p1, 2),
                u32le(p0, 8),
                u32le(p1, 8),
                u32le(p0, 47),
                u32le(p1, 47),
                u32le(p0, 51),
                u32le(p1, 51),
                ranges(&p0[..63], &p1[..63], 8)
            );
            println!(
                "  row count +16: {} -> {}; autonumber +20: {} -> {}; owned/free map +55/+59: {:#x},{:#x} -> {:#x},{:#x}",
                u32le(p0, 16),
                u32le(p1, 16),
                u32le(p0, 20),
                u32le(p1, 20),
                u32le(p0, 55),
                u32le(p0, 59),
                u32le(p1, 55),
                u32le(p1, 59)
            );
            // Sections.
            let (s0, s1) = (&v0.seg, &v1.seg);
            for (k, (a, b)) in s0.columns.iter().zip(&s1.columns).enumerate() {
                if a != b {
                    println!(
                        "  column {k} descriptor differs at bytes {}: {} -> {}",
                        ranges(a, b, 4),
                        hex(a),
                        hex(b)
                    );
                }
            }
            println!(
                "  columns equal: {}, column names equal: {}, tail (LVAL maps) equal: {} ({} B), rest after tail equal up to the shift",
                s0.columns == s1.columns,
                s0.col_names == s1.col_names,
                s0.tail == s1.tail,
                s0.tail.len()
            );
            println!(
                "  count blocks before: {:?}",
                s0.count_blocks.iter().map(|b| hex(b)).collect::<Vec<_>>()
            );
            println!(
                "  count blocks after : {:?}",
                s1.count_blocks.iter().map(|b| hex(b)).collect::<Vec<_>>()
            );
            println!(
                "  real sections {n0} -> {n1}: old ones byte-equal: {:?}; diffs of old ones: {:?}",
                (0..n0)
                    .map(|i| s0.real[i] == s1.real[i])
                    .collect::<Vec<_>>(),
                (0..n0)
                    .map(|i| ranges(&s0.real[i], &s1.real[i], 4))
                    .collect::<Vec<_>>()
            );
            println!(
                "  names before: {:?}",
                v0.indexes
                    .iter()
                    .map(|i| i.name.as_str())
                    .collect::<Vec<_>>()
            );
            println!(
                "  names after : {:?}",
                v1.indexes
                    .iter()
                    .map(|i| i.name.as_str())
                    .collect::<Vec<_>>()
            );
            for i in &v0.indexes {
                let j = v1
                    .indexes
                    .iter()
                    .find(|x| x.name == i.name)
                    .expect("old name kept");
                let same = (i.num, i.real, i.ty, &i.cols, i.map, i.root, i.flags)
                    == (j.num, j.real, j.ty, &j.cols, j.map, j.root, j.flags);
                let entry_same = s0
                    .logical
                    .iter()
                    .zip(&v0.indexes)
                    .find(|(_, x)| x.name == i.name)
                    .map(|(e, _)| e)
                    == s1
                        .logical
                        .iter()
                        .zip(&v1.indexes)
                        .find(|(_, x)| x.name == i.name)
                        .map(|(e, _)| e);
                println!(
                    "    old {:9} num {} real {} logical type {} cols {:?} root {} map {:#x}: unchanged {same}, logical entry bytes unchanged {entry_same}",
                    i.name, i.num, i.real, i.ty, i.cols, i.root, i.map
                );
            }
            for (k, i) in v1.indexes.iter().enumerate() {
                if v0.indexes.iter().any(|x| x.name == i.name) {
                    continue;
                }
                let (page, row) = (i.map >> 8, i.map & 0xFF);
                let host = b1.page(page).to_vec();
                let host = &host[..];
                let host_before = (page < b0.pages()).then(|| b0.page(page));
                let rows_after = super::super::pages::parse_data_page(host).slots.len();
                let rows_before =
                    host_before.map(|h| super::super::pages::parse_data_page(h).slots.len());
                let map_len = {
                    let dp = super::super::pages::parse_data_page(host);
                    let sl = dp.slots[row as usize];
                    (sl.end - sl.start, host[sl.start], u32le(host, sl.start + 1))
                };
                let umap_pages = super::super::umap::decode(&mut Pages::new(&mut b1.reader), i.map)
                    .map(|m| m.pages.into_iter().collect::<Vec<_>>());
                let root_page = b1.page(i.root).to_vec();
                let root_page = &root_page[..];
                println!(
                    "    NEW {:9} stored position {k}, num {} real {} type {} cols {:?} flags {:#04x}\n        \
                     map pg_row (page {page}, row {row}); tdef host (T+1) = {}, T's owned-map page = {}; host page rows {:?} -> {rows_after}; \
                     map row: {} B, kind {}, start {}; pages in map {:?}\n        \
                     root {} (type {:#04x}, owner {}, {} the file's old size {}); count block {}",
                    i.name,
                    i.num,
                    i.real,
                    i.ty,
                    i.cols,
                    i.flags,
                    t + 1,
                    u32le(p1, 55) >> 8,
                    rows_before,
                    map_len.0,
                    map_len.1,
                    map_len.2,
                    umap_pages,
                    i.root,
                    root_page[0],
                    u32le(root_page, 4),
                    if i.root >= b0.pages() { "appended past" } else { "REUSED, inside" },
                    b0.pages(),
                    hex(&i.count_block)
                );
                let _ = host;
            }
            // Logical entries: the old ones as a set, in the stored order.
            let order: Vec<u32> = v1.indexes.iter().map(|i| i.num).collect();
            println!("  logical nums in stored order: {order:?}");

            // --- assertions (Y7, G9, Q3) ---
            allowed.insert(t);
            let host_page = u32le(p1, 55) >> 8;
            allowed.insert(host_page);
            assert_eq!(
                u32le(p0, 55),
                u32le(p1, 55),
                "{base} {table}: owned map moved"
            );
            assert_eq!(
                u32le(p0, 59),
                u32le(p1, 59),
                "{base} {table}: free map moved"
            );
            // Columns, names, LVAL tail: unchanged but the junk word of a
            // variable column (+21..22).
            assert_eq!(s0.col_names, s1.col_names, "{base} {table}");
            assert_eq!(v0.col_names, v1.col_names, "{base} {table}: column names");
            assert_eq!(s0.tail, s1.tail, "{base} {table}");
            for (k, (a, b)) in s0.columns.iter().zip(&s1.columns).enumerate() {
                let d: Vec<usize> = (0..25).filter(|&i| a[i] != b[i]).collect();
                assert!(
                    d.iter().all(|&i| (21..23).contains(&i)) && (d.is_empty() || a[15] & 1 == 0),
                    "{base} {table} column {k}: descriptor changed at {d:?}"
                );
            }
            // Old real sections: junk bytes only (unused-slot order bytes and +42..45).
            for i in 0..n0 {
                let (a, b) = (&s0.real[i], &s1.real[i]);
                let used = v0
                    .indexes
                    .iter()
                    .find(|x| x.real == i as u32)
                    .unwrap()
                    .cols
                    .len();
                let d: Vec<usize> = (0..52).filter(|&k| a[k] != b[k]).collect();
                assert!(
                    d.iter().all(|&k| (42..46).contains(&k)
                        || ((6..34).contains(&k) && (k - 6) % 3 == 0 && (k - 6) / 3 >= used)),
                    "{base} {table} real {i}: a non-junk byte changed {d:?}"
                );
                assert_eq!(
                    s0.count_blocks[i], s1.count_blocks[i],
                    "{base} {table} count block {i}"
                );
            }
            for i in &v0.indexes {
                let j = v1.indexes.iter().find(|x| x.name == i.name).unwrap();
                assert_eq!(
                    (i.num, i.real, i.ty, &i.cols, i.map, i.root, i.flags),
                    (j.num, j.real, j.ty, &j.cols, j.map, j.root, j.flags),
                    "{base} {table} {}: existing index changed",
                    i.name
                );
                // Its tree is byte-unchanged.
                let m = super::super::umap::decode(&mut Pages::new(&mut b0.reader), i.map).unwrap();
                for pg in m.pages {
                    assert_eq!(
                        b0.page(pg),
                        b1.page(pg),
                        "{base} {table} {}: page {pg}",
                        i.name
                    );
                }
            }
            // The data pages are unchanged.
            let owned =
                super::super::umap::decode(&mut Pages::new(&mut b0.reader), u32le(p0, 55)).unwrap();
            for pg in owned.pages {
                assert_eq!(b0.page(pg), b1.page(pg), "{base} {table}: data page {pg}");
            }
            // New indexes: appended in creation order (real = old count + j).
            let host0_rows = super::super::pages::parse_data_page(b0.page(host_page))
                .slots
                .len();
            let mut new: Vec<&Index> = v1
                .indexes
                .iter()
                .filter(|i| !v0.indexes.iter().any(|x| x.name == i.name))
                .collect();
            new.sort_by_key(|i| i.real);
            assert!(!new.is_empty());
            for (j, i) in new.iter().enumerate() {
                assert_eq!(
                    i.real as usize,
                    n0 + j,
                    "{base} {table} {}: real number",
                    i.name
                );
                assert_eq!(
                    i.num as usize,
                    n0 + j,
                    "{base} {table} {}: logical number",
                    i.name
                );
                assert_eq!(i.ty, 0);
                // G9: the map row is a new row, at the end, of the host page
                // that holds the table's owned and free maps.
                assert_eq!(i.map >> 8, host_page, "{base} {table} {}: map page", i.name);
                assert_eq!(
                    (i.map & 0xFF) as usize,
                    host0_rows + j,
                    "{base} {table} {}: map row",
                    i.name
                );
                let pages = super::super::umap::decode(&mut Pages::new(&mut b1.reader), i.map)
                    .unwrap()
                    .pages;
                assert!(!pages.is_empty());
                let root_type = b1.page(i.root)[0];
                assert!(pages.contains(&i.root));
                assert_eq!(
                    root_type,
                    if pages.len() == 1 { 4 } else { 3 },
                    "{base} {table} {}",
                    i.name
                );
                allowed.extend(pages);
                // Access's count block: 300 rows.
                assert_eq!(u32le(&i.count_block, 0), 300, "{base} {table} {}", i.name);
            }
            // The logical entries are stored sorted by the key of the name.
            let names: Vec<&str> = v1.indexes.iter().map(|i| i.name.as_str()).collect();
            assert!(
                names
                    .windows(2)
                    .all(|w| key_of(&b1, w[0]) <= key_of(&b1, w[1])),
                "{base} {table}: stored names not in key order {names:?}"
            );
        }
        let d = page_diff(&b0, &b1);
        let stray: Vec<u32> = d
            .changed
            .values()
            .flatten()
            .copied()
            .filter(|p| !allowed.contains(p))
            .collect();
        println!("  changed pages outside the expected set: {stray:?}");
        assert!(
            stray.is_empty(),
            "{base}: unexpected changed pages {stray:?}"
        );
        // Which map pages changed outside the tables.
        println!("  changed owner-0 data pages (map hosts):");
        let owners0 = owner_names(&[&b0, &b1]);
        for n in 0..b0.pages() {
            let (pb, pa) = (b0.page(n), b1.page(n));
            if pb != pa && pa[0] == 0x01 && u32le(pa, 4) == 0 && n != 1 {
                println!(
                    "    page {n} ({}): bytes {}",
                    page_label(n, pa, &owners0),
                    ranges(pb, pa, 6)
                );
                print_map_page_rows(&mut b0, &b1, n);
            }
        }
        Some(())
    }

    /// The map row of a pointer: `(kind, row length, start page, pages set)`.
    fn map_facts(img: &mut Img, pg_row: u32) -> (u8, usize, Option<u32>, Vec<u32>) {
        let (kind, len, start) = {
            let mut pages = Pages::new(&mut img.reader);
            let row = pages.row(pg_row).unwrap();
            let b = row.bytes();
            (b[0], b.len(), (b[0] == 0).then(|| u32le(b, 1)))
        };
        let set = super::super::umap::decode(&mut Pages::new(&mut img.reader), pg_row)
            .map(|m| m.pages.into_iter().collect())
            .unwrap_or_default();
        (kind, len, start, set)
    }

    /// Q8: the usage maps of a new table on a big file (T >= 512), for G7.
    fn q8(base: &str, ext: &str) -> Option<usize> {
        let zero = open(base, "0", ext)?;
        let mut a = open(base, "a", ext)?;
        println!("\n=== (e) {base}: -0 -> -a, usage maps of p_all on a big file ===");
        print_page_diff(base, &zero, &a);
        let system_only = |d: &RowDelta| d.table.starts_with("MSys") || d.table == "p_all";
        let _ = system_only;
        let t = a.table_page("p_all").unwrap();
        let raw = tdef_raw::parse(&mut Pages::new(&mut a.reader), t).unwrap();
        let h = raw.owned_map >> 8;
        let view = tdef_view(a.page(t));
        println!(
            "  T = {t} ({} the old file size {}), host page H = {h} (T+1 = {}), T & !7 = {}, H & !7 = {}",
            if t >= zero.pages() { "appended past" } else { "REUSED, inside" },
            zero.pages(),
            t + 1,
            t & !7,
            h & !7
        );
        let mut maps: Vec<(String, u32)> = vec![
            ("owned".to_string(), raw.owned_map),
            ("free".to_string(), raw.free_map),
        ];
        let mut by_real: Vec<&Index> = view.indexes.iter().collect();
        by_real.sort_by_key(|i| i.real);
        for i in &by_real {
            maps.push((format!("index {} ({})", i.real, i.name), i.map));
        }
        for l in &raw.lval {
            maps.push((format!("LVAL col {} owned", l.col_num), l.owned));
            maps.push((format!("LVAL col {} free", l.col_num), l.free));
        }
        println!(
            "  map                      pg_row    kind len start  T&!7 H&!7 minset&!7  pages set"
        );
        let mut rules = [0usize; 4];
        let mut kinds = BTreeSet::new();
        let mut hosts = BTreeSet::new();
        for (label, pg_row) in &maps {
            let (kind, len, start, set) = map_facts(&mut a, *pg_row);
            kinds.insert((kind, len));
            hosts.insert(pg_row >> 8);
            let min = set.first().copied();
            let st = start.unwrap_or(u32::MAX);
            let r = [
                st == (t & !7),
                st == (h & !7),
                min.is_some_and(|m| st == (m & !7)),
                st == 0,
            ];
            for (k, v) in r.iter().enumerate() {
                rules[k] += usize::from(*v);
            }
            println!(
                "  {label:24} {pg_row:#09x} {kind:4} {len:3} {:5} {:5} {:4} {:>9}  {:?}",
                start.map_or("-".to_string(), |s| s.to_string()),
                r[0],
                r[1],
                min.map_or("-".to_string(), |m| (m & !7).to_string()),
                if set.len() > 6 {
                    format!("{} pages", set.len())
                } else {
                    format!("{set:?}")
                }
            );
        }
        println!(
            "  maps {}; start == T&!7: {}, == H&!7: {}, == lowest set page &!7: {}, == 0: {}; (kind,len) {kinds:?}; host pages {hosts:?}",
            maps.len(),
            rules[0],
            rules[1],
            rules[2],
            rules[3]
        );
        let roots: Vec<u32> = by_real.iter().map(|i| i.root).collect();
        println!("  roots: {roots:?}");
        assert!(t >= 512, "{base}: not a big file (T = {t})");
        // What Access does (G7): every map is an inline row of 69 bytes; an
        // empty map (owned, free, LVAL) starts at 0; an index map starts at
        // the 8-aligned page below its first page, which is its root. That
        // is NOT `T & !7` for the whole table.
        let mut off_t_rule = 0;
        for (label, pg_row) in &maps {
            let (kind, len, start, set) = map_facts(&mut a, *pg_row);
            assert_eq!((kind, len), (0, 69), "{base} {label}");
            let index = by_real.iter().find(|i| i.map == *pg_row);
            match index {
                None => {
                    assert_eq!(
                        (start, set.len()),
                        (Some(0), 0),
                        "{base} {label}: an empty map starts at 0"
                    );
                }
                Some(i) => {
                    assert_eq!(set, vec![i.root], "{base} {label}: the map holds its root");
                    assert_eq!(
                        start,
                        Some(i.root & !7),
                        "{base} {label}: start = root & !7"
                    );
                    off_t_rule += usize::from(start != Some(t & !7));
                }
            }
        }
        println!(
            "  index maps whose start is not T & !7: {off_t_rule} of {}",
            by_real.len()
        );
        Some(off_t_rule)
    }

    /// Q9: the sort bytes of the columns of p_all.
    fn q9(base: &str, ext: &str, step: &str) -> Option<()> {
        let mut a = open(base, step, ext)?;
        let t = a.table_page("p_all")?;
        let raw = tdef_raw::parse(&mut Pages::new(&mut a.reader), t).unwrap();
        let sorts: BTreeSet<[u8; 4]> = raw.columns.iter().map(|c| c.sort).collect();
        println!(
            "  {base}: header sort {:02x?} (LCID {}, variant {}, version {}); p_all column sorts {:02x?}",
            a.header_sort,
            u16::from_le_bytes([a.header_sort[0], a.header_sort[1]]),
            a.header_sort[2],
            a.header_sort[3],
            sorts
        );
        assert_eq!(
            sorts,
            BTreeSet::from([a.header_sort]),
            "{base}: column sort != header sort"
        );
        let want_version = match base {
            "ace14" | "big-ace14" => 1,
            _ => 0,
        };
        assert_eq!(a.header_sort[3], want_version, "{base}: version byte");
        Some(())
    }

    /// Q10: what the Access UI open did (`from` -> `to`).
    fn q10(title: &str, base: &str, ext: &str, from: &str, to: &str) -> Option<()> {
        let mut before = open(base, from, ext)?;
        let mut after = open(base, to, ext)?;
        println!("\n=== (d) {base}: -{from} -> -{to} ({title}) ===");
        print_page_diff(base, &before, &after);
        print_page_details(&before, &after, &[]);
        let deltas = row_deltas(&mut before, &mut after);
        print_row_deltas("rows", &deltas);
        let nav = |img: &mut Img| {
            let page = img.table_page("MSysNavPaneObjectIDs")?;
            render_rows(img, "MSysNavPaneObjectIDs", page)
                .ok()
                .map(|r| r.len())
        };
        println!(
            "  MSysNavPaneObjectIDs rows: {:?} -> {:?}",
            nav(&mut before),
            nav(&mut after)
        );
        if to == "d" {
            // The open worked (the file exists and is readable) and left p_all
            // alone: its catalog row, ACE rows, tdef, host and roots are
            // byte-for-byte as DDL left them; Access added the nav-pane rows.
            let t = before.table_page("p_all").unwrap();
            let name = |d: &RowDelta, what: &str| {
                d.removed
                    .iter()
                    .chain(&d.added)
                    .filter(|r| r.contains(what))
                    .count()
            };
            let objects = deltas.iter().find(|d| d.table == "MSysObjects").unwrap();
            assert_eq!(
                name(objects, "Name=\"p_all\""),
                0,
                "{base}: the p_all catalog row changed"
            );
            if let Some(aces) = deltas.iter().find(|d| d.table == "MSysACEs") {
                assert_eq!(
                    name(aces, &format!("ObjectId=Long({t})")),
                    0,
                    "{base}: p_all ACEs changed"
                );
            }
            let raw = tdef_raw::parse(&mut Pages::new(&mut before.reader), t).unwrap();
            let mut own = vec![t, raw.owned_map >> 8];
            own.extend(raw.real_idxs.iter().map(|r| r.root));
            for pg in own {
                assert_eq!(
                    before.page(pg),
                    after.page(pg),
                    "{base}: p_all page {pg} changed"
                );
            }
            let nav_rows = deltas
                .iter()
                .find(|d| d.table == "MSysNavPaneObjectIDs")
                .unwrap();
            let mine: Vec<&String> = nav_rows
                .added
                .iter()
                .filter(|r| r.contains("Name=\"p_all\""))
                .collect();
            println!("  nav-pane row Access added for p_all: {mine:?}");
            assert_eq!(mine.len(), 1, "{base}: MSysNavPaneObjectIDs row of p_all");
            assert!(
                mine[0].starts_with(&format!("Id=Long({t}) ")),
                "{base}: {}",
                mine[0]
            );
        } else {
            // The control (no table opened): no nav-pane object row appears.
            let nav_rows = deltas.iter().find(|d| d.table == "MSysNavPaneObjectIDs");
            assert!(
                nav_rows.is_none_or(|d| d.added.is_empty() && d.removed.is_empty()),
                "{base}: the control added nav-pane object rows"
            );
        }
        Some(())
    }

    /// F9 said `DateCreate == DateUpdate` for a DAO-DDL table. Count, over the
    /// DAO-written fixtures of P2/P3/P3b, the user tables for which it holds.
    fn dates_census() {
        let (mut equal, mut differ) = (0usize, Vec::new());
        let Some(_) = for_each_db(|db, objs| {
            if !db.fixture {
                return;
            }
            let def = read_table_def(&mut db.reader, "MSysObjects", CATALOG_PAGE).unwrap();
            let rows = read_table_rows(&mut db.reader, &def).unwrap().rows;
            let (name, c, u) = (
                col(&def, "Name").unwrap(),
                col(&def, "DateCreate").unwrap(),
                col(&def, "DateUpdate").unwrap(),
            );
            for t in objs.iter().filter(|o| o.is_user_table()) {
                let r = rows
                    .iter()
                    .find(|r| matches!(&r[name], Value::Text(n) if *n == t.name))
                    .unwrap();
                match (&r[c], &r[u]) {
                    (Value::Timestamp(a), Value::Timestamp(b)) if a == b => equal += 1,
                    (Value::Timestamp(a), Value::Timestamp(b)) => differ.push(format!(
                        "{} {}: {:.2} s",
                        db.file,
                        t.name,
                        (b - a) * 86400.0
                    )),
                    other => panic!("{other:?}"),
                }
            }
        }) else {
            return;
        };
        println!(
            "\n=== DateCreate == DateUpdate over the P2/P3/P3b DAO fixtures ===\n  equal: {equal}, different: {}; e.g. {:?}",
            differ.len(),
            differ.iter().filter(|d| d.contains("k_") || d.contains("p2_")).take(8).collect::<Vec<_>>()
        );
        assert!(equal + differ.len() > 0);
    }

    /// Q7 and the (d) results: the lines of report.txt.
    fn q7() {
        let path = probe_dir().join("report.txt");
        let Ok(text) = std::fs::read_to_string(&path) else {
            eprintln!("SKIP: no report.txt");
            return;
        };
        let text = text.trim_start_matches('\u{feff}');
        println!("\n=== (c) and (d): report.txt ===");
        for line in text.lines() {
            println!("  {line}");
        }
        for (base, _) in SMALL {
            let line = text
                .lines()
                .find(|l| l.starts_with(&format!("{base} c ")))
                .unwrap_or_else(|| panic!("no (c) line for {base}"));
            assert!(
                line.starts_with(&format!("{base} c refused: "))
                    && line.contains("would create duplicate values in the index"),
                "{base}: {line}"
            );
        }
        if let Ok(open_report) = std::fs::read_to_string(probe_dir().join("open-report.txt")) {
            println!("  open-report.txt:");
            for line in open_report.trim_start_matches('\u{feff}').lines() {
                println!("    {line}");
            }
        } else {
            println!("  open-report.txt: absent (pending)");
        }
    }

    /// What Access wrote for one `CREATE INDEX` on a big file (the VM probe
    /// `scripts/vm/probe-p4-bigindex.ps1`).
    struct BigIndex {
        root: u32,
        tree: BTreeSet<u32>,
        marked: BTreeSet<u32>,
        /// Page and row of the new index's map row, the page of the owned
        /// map, and the rows that page held before.
        host: u32,
        row: u32,
        owned_host: u32,
        rows_before: usize,
        start: u32,
    }

    fn open_big(name: &str, step: &str, ext: &str) -> Option<Img> {
        let path = probe_dir()
            .join("bigidx")
            .join(format!("{name}-{step}.{ext}"));
        let bytes = std::fs::read(&path).ok()?;
        let mut reader = PageReader::open_reader(Cursor::new(bytes.clone())).ok()?;
        let page0 = reader.read_page_copy(0).ok()?;
        let objs = read_objects(&mut reader).ok()?;
        Some(Img {
            label: format!("{name}-{step}"),
            bytes,
            reader,
            objs,
            header_sort: [page0[0x6E], page0[0x6F], page0[0x70], page0[0x71]],
        })
    }

    /// The real index of `table` in `after` that `before` does not have.
    fn new_index(before: &mut Img, after: &mut Img, table: &str) -> Result<BigIndex, String> {
        let tb = before.table_page(table).ok_or("no table before")?;
        let ta = after.table_page(table).ok_or("no table after")?;
        let rb =
            tdef_raw::parse(&mut Pages::new(&mut before.reader), tb).map_err(|e| e.to_string())?;
        let ra =
            tdef_raw::parse(&mut Pages::new(&mut after.reader), ta).map_err(|e| e.to_string())?;
        let old: Vec<_> = rb
            .real_idxs
            .iter()
            .map(|r| (r.cols.clone(), r.usage_map, r.root))
            .collect();
        let fresh: Vec<_> = ra
            .real_idxs
            .iter()
            .filter(|r| !old.contains(&(r.cols.clone(), r.usage_map, r.root)))
            .collect();
        let [new] = fresh[..] else {
            return Err(format!("{} real indexes are new", fresh.len()));
        };
        let marked = super::super::umap::decode(&mut Pages::new(&mut after.reader), new.usage_map)
            .map_err(|e| e.to_string())?
            .pages;
        let start = {
            let mut pages = Pages::new(&mut after.reader);
            let row = pages.row(new.usage_map).map_err(|e| e.to_string())?;
            let b = row.bytes();
            if (b[0], b.len()) != (0, 69) {
                return Err(format!("the map row is kind {} of {} bytes", b[0], b.len()));
            }
            u32le(b, 1)
        };
        let tree = super::super::btree::walk(
            &mut Pages::new(&mut after.reader),
            &mut BTreeSet::new(),
            new.root,
        )
        .pages;
        let host = new.usage_map >> 8;
        let rows_before = if host < before.pages() {
            super::super::pages::parse_data_page(before.page(host))
                .slots
                .len()
        } else {
            0
        };
        Ok(BigIndex {
            root: new.root,
            tree,
            marked,
            host,
            row: new.usage_map & 0xFF,
            owned_host: ra.owned_map >> 8,
            rows_before,
            start,
        })
    }

    /// The five VM `CREATE INDEX` runs on files of 512 pages or more
    /// (`bigidx/`, local, gitignored): where Access puts the pages and the
    /// map row of the new index, against the rule `ddl::map_start` implements
    /// (G7: `start` = lowest page of the map `& !7` from page 512 on) and
    /// against what `create_index` writes on the same file.
    ///
    /// Measured: the rule holds on all five. Access puts the map row at the
    /// end of the page of the owned map (row = rows before), marks exactly
    /// the pages of the tree, and takes the tree's pages from free pages
    /// below the end of the file first (all five runs: three reuse every
    /// page, two reuse some and append the rest), where `create_index` only
    /// appends; the rule holds for the lowest page either way.
    #[test]
    fn p4_bigindex_census() {
        use super::super::tdef_new::{IndexSpec, Order};
        use super::super::WriteSession;
        // (name, extension, table, index, column)
        let runs = [
            ("jet4-text", "mdb", "t_text", "ix_vm_n", "n"),
            ("jet4-sweep", "mdb", "t_sweep", "ix_vm_fam", "fam"),
            ("ace14-text", "accdb", "t_text", "ix_vm_n", "n"),
            ("ace14-sweep", "accdb", "t_sweep", "ix_vm_fam", "fam"),
            (
                "sports",
                "accdb",
                "Points-House-Cumulative",
                "ix_vm_pts",
                "Points",
            ),
        ];
        let mut done = 0;
        let mut ours_done = 0;
        for (name, ext, table, index, column) in runs {
            let (Some(mut before), Some(mut after)) =
                (open_big(name, "0", ext), open_big(name, "1", ext))
            else {
                eprintln!("SKIP: bigidx/{name}-0/1.{ext} not found");
                continue;
            };
            let n_before = before.pages();
            assert!(n_before >= 512, "{name}: not a big file");
            let a =
                new_index(&mut before, &mut after, table).unwrap_or_else(|e| panic!("{name}: {e}"));
            let lowest = *a.marked.first().expect("the map marks pages");
            let highest = *a.marked.last().unwrap();
            let appended = a.tree.iter().filter(|&&p| p >= n_before).count();
            println!(
                "CENSUS {name}: {n_before} -> {} pages; {index}: root {}, tree of {} pages ({appended} appended, {} reused), lowest {lowest}, highest {highest}",
                after.pages(),
                a.root,
                a.tree.len(),
                a.tree.len() - appended,
            );
            println!(
                "CENSUS {name}:   map row on page {} row {} (owned map on page {}, {} rows there before), start {} vs lowest & !7 = {}: {}; window {} pages of 512; the map marks the tree: {}",
                a.host,
                a.row,
                a.owned_host,
                a.rows_before,
                a.start,
                lowest & !7,
                if a.start == lowest & !7 { "RULE HOLDS" } else { "RULE DIFFERS" },
                highest - a.start + 1,
                a.tree == a.marked,
            );
            assert_eq!(a.start, lowest & !7, "{name}: the map-start rule");
            assert!(u64::from(highest - a.start) < 512, "{name}: the window");
            assert_eq!(a.tree, a.marked, "{name}: the map marks the tree");
            assert_eq!(a.host, a.owned_host, "{name}: the map row's page");
            assert_eq!(a.row as usize, a.rows_before, "{name}: the map row is last");
            done += 1;

            // What create_index writes on the same file.
            let mut s = WriteSession::from_bytes(before.bytes.clone()).expect("open before");
            let spec = IndexSpec {
                name: index.to_string(),
                cols: vec![(column.to_string(), Order::Asc)],
                primary: false,
                unique: false,
                ignore_nulls: false,
                required: false,
            };
            if let Err(e) = s.create_index(table, &spec) {
                println!("CENSUS {name}:   create_index refuses this file: {e}");
                continue;
            }
            let page = find_table(&s.catalog().unwrap(), table).unwrap().table_page;
            let raw = tdef_raw::parse(&mut Pages::new(&mut s.reader), page).unwrap();
            let ours = raw.real_idxs.last().unwrap();
            let start = u32le(
                Pages::new(&mut s.reader)
                    .row(ours.usage_map)
                    .unwrap()
                    .bytes(),
                1,
            );
            let marked = super::super::umap::decode(&mut Pages::new(&mut s.reader), ours.usage_map)
                .unwrap()
                .pages;
            let lowest = *marked.first().unwrap();
            println!(
                "CENSUS {name}:   create_index: map row on page {} row {} ({}), start {start} vs lowest {lowest} & !7 = {}, {} pages appended from {} (file {n_before} -> {})",
                ours.usage_map >> 8,
                ours.usage_map & 0xFF,
                if (ours.usage_map >> 8, ours.usage_map & 0xFF) == (a.host, a.row) {
                    "as Access"
                } else {
                    "NOT AS ACCESS"
                },
                lowest & !7,
                marked.len(),
                ours.root,
                s.reader.page_count(),
            );
            assert_eq!(
                (ours.usage_map >> 8, ours.usage_map & 0xFF),
                (a.host, a.row),
                "{name}"
            );
            assert_eq!(start, lowest & !7, "{name}: create_index follows the rule");
            ours_done += 1;
        }
        println!("CENSUS: {done} pairs, the rule holds on all; create_index agrees on map row and rule on {ours_done}");
    }

    #[test]
    fn p4_probe_census() {
        if !probe_dir().join("jet4-0.mdb").exists() {
            eprintln!("SKIP: no p4-probe files (local, gitignored)");
            return;
        }
        for (base, ext) in SMALL {
            q1(base, ext);
            q2(base, ext);
            q3_q4(base, ext);
            q6(base, ext);
        }
        dates_census();
        q7();
        let mut off_t_rule = 0;
        let mut bigs = 0;
        for (base, ext) in BIG {
            if let Some(n) = q8(base, ext) {
                off_t_rule += n;
                bigs += 1;
            }
        }
        if bigs > 0 {
            // G7's working rule `T & !7` is contradicted: 12 of 13 maps on
            // big-jet4 and big-ace14 start elsewhere.
            assert!(
                off_t_rule > 0,
                "every index map starts at T & !7: the rule may hold after all"
            );
        }
        println!("\n=== column sort of p_all (Q9) ===");
        for (base, ext) in SMALL {
            q9(base, ext, "a");
        }
        for (base, ext) in BIG {
            q9(base, ext, "a");
        }
        for (base, ext) in [("jet4x", "mdb"), ("ace12", "accdb"), ("ace14leg", "accdb")] {
            q10("Access UI open of -a: OpenTable p_all", base, ext, "a", "d");
            q10(
                "control: Access UI open of the untouched base",
                base,
                ext,
                "0",
                "d0",
            );
        }
        q10(
            "control: Access UI open of the untouched base",
            "ace14",
            "accdb",
            "0",
            "d0",
        );
    }
}
