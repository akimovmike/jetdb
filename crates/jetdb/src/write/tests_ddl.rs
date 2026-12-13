//! Census of the catalog and ACE rules that DDL (create table, create index)
//! copies from Access (docs/write-plan-p4.md, D2: F1, F4-F12). Nothing here is
//! production code: each test measures the corpus and the write fixtures and
//! pins what it finds, so a rule that stops holding fails the test.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Cursor;
use std::path::{Path, PathBuf};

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

/// A MSysObjects row, the columns the census reads.
#[derive(Debug, Clone)]
struct Obj {
    id: i64,
    parent: i64,
    name: String,
    ty: i64,
    flags: i64,
    owner: Vec<u8>,
}

impl Obj {
    /// A user table: Type 1, Flags 0, not an `MSys*` name.
    fn is_user_table(&self) -> bool {
        self.ty == 1 && self.flags == 0 && !self.name.to_ascii_lowercase().starts_with("msys")
    }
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

/// A MSysACEs row.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Ace {
    object: i64,
    sid: Vec<u8>,
    acm: i64,
    inherit: bool,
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

    /// The single object with `name` and `ty` (and `parent` when given); an error
    /// naming the count when there is not exactly one.
    fn only<'a>(
        objs: &'a [Obj],
        name: &str,
        ty: i64,
        parent: Option<i64>,
    ) -> Result<&'a Obj, usize> {
        let found: Vec<_> = objs
            .iter()
            .filter(|o| o.name == name && o.ty == ty && parent.is_none_or(|p| o.parent == p))
            .collect();
        match found[..] {
            [one] => Ok(one),
            _ => Err(found.len()),
        }
    }

    /// Type of the `MSysDb` row.
    const TYPE_DATABASE: i64 = 2;
    /// Type of the `Tables` container.
    const TYPE_CONTAINER: i64 = 3;
    /// `ParentId` of the `Tables` container.
    const CONTAINERS: i64 = 0x0F00_0000;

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

    /// An ACE as the rule compares it: `(SID, ACM, FInheritable)`.
    type AceKey = (Vec<u8>, i64, bool);

    /// The ACEs stored for object `id`, as a set.
    fn stored(aces: &[Ace], id: i64) -> BTreeSet<AceKey> {
        aces.iter()
            .filter(|a| a.object == id)
            .map(|a| (a.sid.clone(), a.acm, a.inherit))
            .collect()
    }

    /// The placeholder SIDs: the SIDs of the inheritable ACEs of the `Tables`
    /// container that MSysDb's ACEs do not carry.
    fn placeholders(aces: &[Ace], container: i64, msysdb: i64) -> BTreeSet<Vec<u8>> {
        let db_sids: BTreeSet<_> = aces
            .iter()
            .filter(|a| a.object == msysdb)
            .map(|a| &a.sid)
            .collect();
        aces.iter()
            .filter(|a| a.object == container && a.inherit && !db_sids.contains(&a.sid))
            .map(|a| a.sid.clone())
            .collect()
    }

    /// F11: the ACEs of a new table. The container's inheritable ACEs with the
    /// placeholder SID replaced by `owner`, ACMs OR-merged per SID, not inheritable.
    fn derive(aces: &[Ace], container: i64, placeholder: &[u8], owner: &[u8]) -> BTreeSet<AceKey> {
        let mut merged: BTreeMap<Vec<u8>, i64> = BTreeMap::new();
        for a in aces.iter().filter(|a| a.object == container && a.inherit) {
            let sid = if a.sid == placeholder { owner } else { &a.sid };
            *merged.entry(sid.to_vec()).or_default() |= a.acm;
        }
        merged.into_iter().map(|(s, m)| (s, m, false)).collect()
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
            let ph = placeholders(&aces, container.id, msysdb.id);
            placeholder_counts
                .entry(ph.len())
                .or_default()
                .push(db.label.clone());
            let Some(placeholder) = ph.iter().next().filter(|_| ph.len() == 1) else {
                return;
            };
            for t in objs.iter().filter(|o| o.is_user_table()) {
                let derived = derive(&aces, container.id, placeholder, &t.owner);
                let ok = derived == stored(&aces, t.id);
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
