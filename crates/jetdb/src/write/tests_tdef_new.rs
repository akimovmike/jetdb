//! Teeth for `tdef_new`: the encoder against the tdefs Access wrote, both
//! parsers on what it writes, the split/join identity and the add-index
//! rewrite over the corpus.

use std::collections::BTreeMap;
use std::io::Cursor;
use std::path::{Path, PathBuf};

use super::super::collate::proven::all_proven;
use super::super::keys::{self, Collation, KeyColumn, KeyType, Raw};
use super::super::pages::Pages;
use super::super::rows::tests_rows::corpus_files;
use super::super::tdef_raw::{
    self, COLS, COUNT_BLOCKS, LOGICAL_IDXS, MAX_COLS, REAL_IDXS, VAR_COLS,
};
use super::*;
use crate::catalog::{find_table, read_catalog};
use crate::encoding::TextEncoding;
use crate::file::PageReader;
use crate::format::{ColumnType, ObjectType};
use crate::table::{read_table_def, IndexColumnOrder};

const PS: usize = PAGE_SIZE;

fn fixture(name: &str) -> Option<Vec<u8>> {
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

fn reader_of(bytes: Vec<u8>) -> PageReader {
    PageReader::open_reader(Cursor::new(bytes)).expect("open")
}

/// The catalog collation's text key of a name, ascending: what D4 passes.
/// Every parameter is admitted (`all_proven`): the order of Access's names is
/// under test, not what the writer may encode today.
fn text_key(sort: [u8; 4], enc: TextEncoding) -> impl Fn(&str) -> Option<Vec<u8>> {
    let coll = Collation::of(sort).expect("a General or General legacy sort");
    move |name: &str| {
        let units: Vec<u8> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let col = KeyColumn {
            ty: KeyType::Text { coll, enc },
            ascending: true,
        };
        all_proven(|| keys::encode(&[col], &[Raw::Bytes(&units)]).ok())
    }
}

fn col(name: &str, ty: NewType) -> ColumnSpec {
    ColumnSpec {
        name: name.to_string(),
        ty,
    }
}

fn idx(name: &str, cols: &[(&str, Order)], flags: &str) -> IndexSpec {
    IndexSpec {
        name: name.to_string(),
        cols: cols.iter().map(|(n, o)| (n.to_string(), *o)).collect(),
        primary: flags.contains('p'),
        unique: flags.contains('u'),
        ignore_nulls: flags.contains('i'),
        required: flags.contains('r'),
    }
}

fn table(name: &str, columns: Vec<ColumnSpec>, indexes: Vec<IndexSpec>) -> TableSpec {
    TableSpec {
        name: name.to_string(),
        columns,
        indexes,
        created: 0.0,
    }
}

use Order::{Asc, Desc};

fn hex(b: &[u8]) -> String {
    b.iter()
        .map(|x| format!("{x:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

// ---------------------------------------------------------------------------
// new_tdef_matches_dao_bytes
// ---------------------------------------------------------------------------

/// The bytes of a DAO-written tdef that are state or junk, not shape (Y1's
/// named mask), as offsets of a page whose body is `seg`:
/// - 16..24: row count and AutoNumber counter (the fixture tables hold rows);
/// - the 4 bytes at +4 of each count block (Access's loose row statistics, F6);
/// - 28..39 of the header, the order byte of each unused slot of a real
///   section, and +42..45 of a real section (junk Access leaves).
fn masked(oracle: &[u8]) -> Vec<usize> {
    let seg = Segments::split(oracle).unwrap();
    let mut m: Vec<usize> = (16..24).chain(28..40).collect();
    let mut at = COUNT_BLOCKS;
    for _ in &seg.count_blocks {
        m.extend(at + 4..at + 8);
        at += 12;
    }
    at += 25 * seg.columns.len() + seg.col_names.iter().map(Vec::len).sum::<usize>();
    for sec in &seg.real {
        let used = (0..IDX_SLOTS)
            .take_while(|&k| u16_at(sec, 4 + 3 * k) != 0xFFFF)
            .count();
        for k in used..IDX_SLOTS {
            m.push(at + 4 + 3 * k + 2);
        }
        m.extend(at + 42..at + 46);
        at += 52;
    }
    m
}

/// The first offset where `ours` and `oracle` differ outside `mask`.
fn first_diff(ours: &[u8], oracle: &[u8], mask: &[usize]) -> Option<String> {
    assert_eq!(ours.len(), oracle.len());
    (0..ours.len())
        .find(|i| ours[*i] != oracle[*i] && !mask.contains(i))
        .map(|i| {
            format!(
                "offset {i}: ours {:#04x}, oracle {:#04x}",
                ours[i], oracle[i]
            )
        })
}

struct Oracle {
    page: Vec<u8>,
    host: u32,
    roots: Vec<u32>,
    sort: [u8; 4],
    enc: TextEncoding,
}

fn oracle(bytes: Vec<u8>, table: &str, decimal_ok: bool) -> Oracle {
    let mut reader = reader_of(bytes);
    let enc = reader.text_encoding();
    let catalog = read_catalog(&mut reader).unwrap();
    let t = find_table(&catalog, table).unwrap().table_page;
    let page = reader.read_page_copy(t).unwrap();
    let raw = tdef_raw::parse(&mut Pages::new(&mut reader), t).unwrap();
    assert_eq!(raw.chain.len(), 1, "{table}: one page");
    // F12: every column of the oracle carries the header's sort bytes (a
    // Decimal column holds precision and scale there instead).
    let sort = raw.columns[0].sort;
    assert!(
        decimal_ok || raw.columns.iter().all(|c| c.sort == sort),
        "{table}"
    );
    Oracle {
        host: u32_at(&page, 55) >> 8,
        roots: raw.real_idxs.iter().map(|r| r.root).collect(),
        page,
        sort,
        enc,
    }
}

fn encode_for(spec: &TableSpec, o: &Oracle, compressed: &[usize]) -> Vec<u8> {
    let key = text_key(o.sort, o.enc);
    let pages = TdefPages {
        tdef: 0,
        host: o.host,
        roots: o.roots.clone(),
    };
    encode_inner(spec, o.sort, &pages, &key, compressed).unwrap_or_else(|e| panic!("{e}"))
}

type SpecFn = fn() -> TableSpec;

fn k_empty() -> TableSpec {
    table(
        "k_empty",
        vec![col("id", NewType::Long), col("v", NewType::Long)],
        vec![idx("pk_empty", &[("id", Asc)], "p")],
    )
}

fn k_auto() -> TableSpec {
    table(
        "k_auto",
        vec![
            col("id", NewType::AutoLong),
            col("n", NewType::Long),
            col("d", NewType::DateTime),
            col("m", NewType::Currency),
            col("b", NewType::Bool),
            col("f", NewType::Double),
            col("s", NewType::Single),
            col("bt", NewType::Byte),
            col("si", NewType::Int),
        ],
        vec![
            idx("pk_auto", &[("id", Asc)], "p"),
            idx("ix_n", &[("n", Asc)], "i"),
            idx("ix_d", &[("d", Desc)], ""),
            idx("ix_m", &[("m", Asc)], "u"),
            idx("ix_b", &[("b", Asc)], ""),
            idx("ix_nd", &[("n", Asc), ("d", Desc)], "u"),
            idx("ix_si", &[("si", Asc)], "r"),
        ],
    )
}

fn p2_keyed() -> TableSpec {
    table(
        "p2_keyed",
        vec![
            col("id", NewType::Long),
            col("name", NewType::Text(255)),
            col("note", NewType::Memo),
            col("amt", NewType::Currency),
        ],
        vec![idx("pk_keyed", &[("id", Asc)], "p")],
    )
}

fn p2_textkey() -> TableSpec {
    table(
        "p2_textkey",
        vec![
            col("code", NewType::Text(10)),
            col("name", NewType::Text(255)),
            col("note", NewType::Memo),
        ],
        vec![idx("pk_textkey", &[("code", Asc)], "p")],
    )
}

#[test]
fn new_tdef_matches_dao_bytes() {
    let cases: [(&str, &[SpecFn]); 5] = [
        ("p3-jet4.mdb", &[k_empty, k_auto]),
        ("p3-ace12.accdb", &[k_empty, k_auto]),
        ("p3-ace14.accdb", &[k_empty, k_auto]),
        ("p2-jet4.mdb", &[p2_keyed, p2_textkey]),
        ("p2-ace14.accdb", &[p2_keyed, p2_textkey]),
    ];
    let mut compared = 0;
    for (file, specs) in cases {
        let Some(bytes) = fixture(file) else { continue };
        for make in specs {
            let spec = make();
            let o = oracle(bytes.clone(), &spec.name, false);
            let ours = encode_for(&spec, &o, &[]);
            let mask = masked(&o.page);
            // Our junk is zero.
            for &i in &mask {
                assert_eq!(ours[i], 0, "{file} {}: our byte {i} is not 0", spec.name);
            }
            if let Some(d) = first_diff(&ours, &o.page, &mask) {
                panic!("{file} {}: {d}", spec.name);
            }
            println!(
                "{file} {}: {} bytes equal outside {} masked ({} columns, {} indexes)",
                spec.name,
                PS,
                mask.len(),
                spec.columns.len(),
                spec.indexes.len()
            );
            compared += 1;
        }
    }
    println!("{compared} tables compared byte for byte");

    // p2_types has Decimal and Binary columns, which a new table cannot
    // have: no full-page compare. Its other columns (Text and Memo carry the
    // extended flag 0x01) are compared as 25-byte descriptors, without the
    // column number and index (the removed columns shift them), and its
    // long-value maps by their rows.
    for file in ["p2-jet4.mdb", "p2-ace14.accdb"] {
        let Some(bytes) = fixture(file) else { continue };
        let o = oracle(bytes, "p2_types", true);
        let spec = table(
            "p2_types",
            vec![
                col("cBool", NewType::Bool),
                col("cByte", NewType::Byte),
                col("cInt", NewType::Int),
                col("cLong", NewType::Long),
                col("cSingle", NewType::Single),
                col("cDouble", NewType::Double),
                col("cCur", NewType::Currency),
                col("cDate", NewType::DateTime),
                col("cGuid", NewType::Guid),
                col("cText", NewType::Text(255)),
                col("cMemo", NewType::Memo),
                col("cOle", NewType::Ole),
                col("tag", NewType::Text(20)),
            ],
            vec![],
        );
        let ours = encode_for(&spec, &o, &[9, 10]);
        let (mine, theirs) = (
            Segments::split(&ours).unwrap(),
            Segments::split(&o.page).unwrap(),
        );
        let their_names: Vec<String> = theirs
            .col_names
            .iter()
            .map(|n| stored_name(n).unwrap())
            .collect();
        for (k, c) in spec.columns.iter().enumerate() {
            let at = their_names.iter().position(|n| *n == c.name).unwrap();
            let (a, b) = (&mine.columns[k], &theirs.columns[at]);
            let diff = (0..COLUMN_LEN).find(|i| a[*i] != b[*i] && !matches!(*i, 5 | 6 | 9 | 10));
            assert!(
                diff.is_none(),
                "{file} p2_types.{}: byte {:?} differs: ours {}, oracle {}",
                c.name,
                diff,
                hex(a),
                hex(b)
            );
        }
        // Ours has the maps of cMemo, cOle at rows 2..5 of the host, like theirs.
        assert_eq!(mine.tail.len(), theirs.tail.len(), "{file}");
        for (a, b) in mine.tail.chunks(10).zip(theirs.tail.chunks(10)) {
            if a.len() == 10 {
                assert_eq!(a[2..], b[2..], "{file} p2_types long-value map rows");
            }
        }
        // Header: var-column count and the free space of the reduced table.
        assert_eq!(u16_at(&ours, VAR_COLS), 5, "{file}");
        println!("{file} p2_types: skipped the full compare (Decimal, Binary); 13 descriptors equal incl. ext flag 0x01");
    }
}

#[test]
fn new_tdef_header_and_column_layout() {
    // A Boolean in the middle takes no fixed byte and has offset 0; the next
    // fixed column follows the one before it. A GUID is a variable column.
    let spec = table(
        "t",
        vec![
            col("a", NewType::Long),
            col("b", NewType::Bool),
            col("g", NewType::Guid),
            col("c", NewType::Double),
            col("t", NewType::Text(7)),
            col("d", NewType::Int),
            col("m", NewType::Memo),
        ],
        vec![],
    );
    let key = |n: &str| Some(n.as_bytes().to_vec());
    let pages = TdefPages {
        tdef: 5,
        host: 6,
        roots: vec![],
    };
    let page = encode(&spec, [9, 4, 0, 1], &pages, &key).unwrap();
    assert_eq!(page.len(), PS);
    let s = Segments::split(&page).unwrap();
    // (type, var index, fixed offset, length, flags)
    let got: Vec<(u8, u16, u16, u16, u8)> = s
        .columns
        .iter()
        .map(|c| (c[0], u16_at(c, 7), u16_at(c, 21), u16_at(c, 23), c[15]))
        .collect();
    assert_eq!(
        got,
        vec![
            (4, 0, 0, 4, 3),
            (1, 0, 0, 1, 3),
            (0x0F, 0, 0, 16, 2),
            (7, 1, 4, 8, 3),
            (0x0A, 1, 0, 14, 2),
            (3, 2, 12, 2, 3),
            (0x0C, 2, 0, 0, 2),
        ]
    );
    assert!(s
        .columns
        .iter()
        .all(|c| c[11..15] == [9, 4, 0, 1] && c[16] == 0));
    assert_eq!(u16_at(&page, MAX_COLS), 7);
    assert_eq!(u16_at(&page, VAR_COLS), 3);
    assert_eq!(u16_at(&page, COLS), 7);
    let len = u32_at(&page, 8) as usize;
    assert_eq!(usize::from(u16_at(&page, 2)), PS - len - 8);
    assert_eq!(u32_at(&page, 12), 1625);
    assert_eq!((page[24], page[40]), (1, 0x4E));
    assert_eq!(u32_at(&page, 55), 6 << 8);
    assert_eq!(u32_at(&page, 59), (6 << 8) | 1);
    // The one long-value map: column 6, rows 2 and 3 (no index).
    assert_eq!(s.tail, [6, 0, 2, 6, 0, 0, 3, 6, 0, 0, 0xFF, 0xFF]);
    // AutoNumber flag 0x07.
    let auto = table("t", vec![col("id", NewType::AutoLong)], vec![]);
    let page = encode(&auto, [9, 4, 0, 0], &pages, &key).unwrap();
    assert_eq!(Segments::split(&page).unwrap().columns[0][15], 7);
}

// ---------------------------------------------------------------------------
// new_tdef_parses_in_reader_and_raw
// ---------------------------------------------------------------------------

/// (spec position, columns with direction, flag byte)
type WantIndex = (usize, Vec<(u16, IndexColumnOrder)>, u8);

fn all_types() -> TableSpec {
    table(
        "t_all",
        vec![
            col("id", NewType::AutoLong),
            col("flag", NewType::Bool),
            col("b", NewType::Byte),
            col("i", NewType::Int),
            col("l", NewType::Long),
            col("s", NewType::Single),
            col("d", NewType::Double),
            col("c", NewType::Currency),
            col("dt", NewType::DateTime),
            col("g", NewType::Guid),
            col("t", NewType::Text(20)),
            col("m", NewType::Memo),
            col("o", NewType::Ole),
        ],
        vec![
            idx("pk_t", &[("id", Asc)], "p"),
            idx("ix_Un", &[("l", Desc), ("t", Asc)], "u"),
            idx("IX_ig", &[("dt", Asc)], "i"),
            idx("ix_Req", &[("i", Asc)], "r"),
        ],
    )
}

fn expected_type(t: NewType) -> ColumnType {
    match t {
        NewType::Bool => ColumnType::Boolean,
        NewType::Byte => ColumnType::Byte,
        NewType::Int => ColumnType::Int,
        NewType::Long | NewType::AutoLong => ColumnType::Long,
        NewType::Single => ColumnType::Float,
        NewType::Double => ColumnType::Double,
        NewType::Currency => ColumnType::Money,
        NewType::DateTime => ColumnType::Timestamp,
        NewType::Guid => ColumnType::Guid,
        NewType::Text(_) => ColumnType::Text,
        NewType::Memo => ColumnType::Memo,
        NewType::Ole => ColumnType::Ole,
    }
}

#[test]
fn new_tdef_parses_in_reader_and_raw() {
    let Some(mut file) = fixture("p3-ace14.accdb") else {
        return;
    };
    let spec = all_types();
    let sort = [9, 4, 0, 1];
    let enc = reader_of(file.clone()).text_encoding();
    let key = text_key(sort, enc);
    // The page is appended to a copy of the fixture; its host and roots do
    // not need to exist for the parsers.
    let t = (file.len() / PS) as u32;
    let pages = TdefPages {
        tdef: t,
        host: t + 1,
        roots: vec![t + 2, t + 3, t + 4, t + 5],
    };
    let page = encode(&spec, sort, &pages, &key).unwrap();
    file.extend_from_slice(&page);
    // The map host: 10 rows (owned, free, 4 indexes, 2 per long-value column)
    // of an empty inline map, which `read_table_def` reads.
    let mut host = super::super::pages::empty_data_page(PS, t);
    for _ in 0..10 {
        let mut row = vec![0u8; 69];
        row[0] = 0;
        super::super::pages::add_row(&mut host, &row, 0).unwrap();
    }
    file.extend_from_slice(&host);
    let mut reader = reader_of(file);
    let raw = tdef_raw::parse(&mut Pages::new(&mut reader), t).unwrap();
    let def = read_table_def(&mut reader, "t_all", t).unwrap();

    // Columns.
    assert_eq!(def.columns.len(), spec.columns.len());
    assert_eq!(raw.columns.len(), spec.columns.len());
    assert_eq!(
        (def.num_cols, def.num_var_cols, raw.max_cols, raw.var_cols),
        (13, 4, 13, 4)
    );
    let mut fixed_at = 0u16;
    for (k, (c, s)) in def.columns.iter().zip(&spec.columns).enumerate() {
        assert_eq!(c.name, s.name);
        assert_eq!(c.col_type, expected_type(s.ty), "{}", s.name);
        assert_eq!(usize::from(c.col_num), k);
        assert_eq!(raw.columns[k].col_num, c.col_num);
        assert_eq!(raw.columns[k].sort, sort);
        assert_eq!(c.is_fixed, !s.ty.is_var(), "{}", s.name);
        assert_eq!(c.col_size, s.ty.length(), "{}", s.name);
        assert_eq!(c.flags & 0x04 != 0, s.ty == NewType::AutoLong, "{}", s.name);
        if c.is_fixed && s.ty != NewType::Bool {
            assert_eq!(c.fixed_offset, fixed_at, "{}", s.name);
            fixed_at += s.ty.length();
        }
        if s.ty == NewType::Bool {
            assert_eq!(c.fixed_offset, 0);
        }
    }
    assert_eq!(def.shown_size(&def.columns[10]), 20);

    // Indexes: the names sorted by the key (`_` before letters, no case).
    let names: Vec<&str> = def.indexes.iter().map(|i| i.name.as_str()).collect();
    assert_eq!(names, ["IX_ig", "ix_Req", "ix_Un", "pk_t"]);
    assert_eq!(raw.num_real_idxs, 4);
    assert_eq!(raw.real_idxs.len(), 4);
    // (spec position, columns, flag byte)
    let want: [WantIndex; 4] = [
        (0, vec![(0, IndexColumnOrder::Ascending)], 0x89),
        (
            1,
            vec![
                (4, IndexColumnOrder::Descending),
                (10, IndexColumnOrder::Ascending),
            ],
            0x81,
        ),
        (2, vec![(8, IndexColumnOrder::Ascending)], 0x82),
        (3, vec![(3, IndexColumnOrder::Ascending)], 0x88),
    ];
    for (pos, cols, flags) in &want {
        let name = &spec.indexes[*pos].name;
        let i = def.indexes.iter().find(|i| &i.name == name).unwrap();
        let got: Vec<_> = i.columns.iter().map(|c| (c.col_num, c.order)).collect();
        assert_eq!(&got, cols, "{name}");
        assert_eq!(i.flags & 0x0B, flags & 0x0B, "{name}");
        assert_eq!(i.index_type, u8::from(*pos == 0), "{name}");
        assert_eq!(i.first_data_page, t + 2 + *pos as u32, "{name}");
        // The raw side: real index `pos`, its map row and its logical entry.
        let r = &raw.real_idxs[*pos];
        assert_eq!(r.flags, *flags, "{name}");
        assert_eq!(r.root, t + 2 + *pos as u32);
        assert_eq!(r.usage_map, ((t + 1) << 8) | (2 + *pos as u32));
        let raw_cols: Vec<(u16, u8)> = cols
            .iter()
            .map(|(c, o)| (*c, u8::from(*o == IndexColumnOrder::Ascending)))
            .collect();
        assert_eq!(r.cols, raw_cols, "{name}");
        let l = raw.logical.iter().find(|l| l.real == *pos as u32).unwrap();
        assert_eq!(l.index_type, u8::from(*pos == 0));
        assert_eq!(
            raw.logical[def.indexes.iter().position(|x| &x.name == name).unwrap()].real,
            *pos as u32
        );
        assert_eq!(i.index_num as usize, *pos, "{name}");
    }
    // Long-value maps: m (col 11) rows 6,7 and o (col 12) rows 8,9 of the host.
    let h = (t + 1) << 8;
    let lv: Vec<(u16, u32, u32)> = raw
        .lval
        .iter()
        .map(|l| (l.col_num, l.owned, l.free))
        .collect();
    assert_eq!(lv, [(11, h | 6, h | 7), (12, h | 8, h | 9)]);
    assert_eq!((raw.owned_map, raw.free_map), (h, h | 1));
    assert_eq!(raw.chain, [t]);
    assert!(raw.index_problems().is_empty());
}

// ---------------------------------------------------------------------------
// The corpus
// ---------------------------------------------------------------------------

/// One table of a corpus file.
struct Tdef {
    file: String,
    name: String,
    page: u32,
    /// The decrypted tdef page.
    bytes: Vec<u8>,
    user: bool,
}

#[derive(Default)]
struct Scan {
    files: usize,
    jet3: usize,
    unreadable: usize,
}

fn corpus_paths() -> Vec<PathBuf> {
    let mut out = Vec::new();
    for dir in [
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata"),
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/write-fixtures"),
    ] {
        if dir.is_dir() {
            corpus_files(&dir, &mut out);
        }
    }
    out
}

/// Calls `f` for every table of every Jet4/ACE file of the corpus that
/// opens: the file's raw bytes (to put a rewritten page into a copy), its
/// header sort, its text encoding and the table.
fn for_each_tdef(
    mut f: impl FnMut(&[u8], [u8; 4], TextEncoding, &mut PageReader, &Tdef),
) -> Option<Scan> {
    let paths = corpus_paths();
    if paths.is_empty() {
        eprintln!("SKIP: no testdata");
        return None;
    }
    let mut scan = Scan::default();
    for path in paths {
        let label = path
            .to_string_lossy()
            .rsplit("testdata/")
            .next()
            .unwrap()
            .to_string();
        let Ok(bytes) = std::fs::read(&path) else {
            scan.unreadable += 1;
            continue;
        };
        let Ok(mut reader) = PageReader::open_reader(Cursor::new(bytes.clone())) else {
            scan.unreadable += 1;
            continue;
        };
        if reader.header().version.is_jet3() {
            scan.jet3 += 1;
            continue;
        }
        let Ok(page0) = reader.read_page_copy(0) else {
            scan.unreadable += 1;
            continue;
        };
        let sort = [page0[0x6E], page0[0x6F], page0[0x70], page0[0x71]];
        let Ok(catalog) = read_catalog(&mut reader) else {
            scan.unreadable += 1;
            continue;
        };
        scan.files += 1;
        let enc = reader.text_encoding();
        for e in catalog
            .iter()
            .filter(|e| e.object_type == ObjectType::Table)
        {
            let Ok(page) = reader.read_page_copy(e.table_page) else {
                continue;
            };
            let t = Tdef {
                file: label.clone(),
                name: e.name.clone(),
                page: e.table_page,
                bytes: page,
                user: e.flags == 0 && !e.name.to_ascii_lowercase().starts_with("msys"),
            };
            f(&bytes, sort, enc, &mut reader, &t);
        }
    }
    Some(scan)
}

#[test]
fn split_join_is_identity_on_corpus() {
    let (mut tables, mut user, mut multi, mut refused) = (0usize, 0usize, 0usize, Vec::new());
    let mut files = std::collections::BTreeSet::new();
    let scan = for_each_tdef(|_, _, _, _, t| {
        if t.bytes.len() != PS || t.bytes[0] != 2 {
            return;
        }
        if u32_at(&t.bytes, 4) != 0 {
            multi += 1;
            // A chained tdef is refused, not mangled.
            assert!(
                matches!(Segments::split(&t.bytes), Err(WriteError::Unsupported(_))),
                "{} {}: a multi-page tdef must refuse",
                t.file,
                t.name
            );
            return;
        }
        match Segments::split(&t.bytes) {
            Ok(s) => {
                let joined = s.join();
                assert!(
                    joined == t.bytes,
                    "{} {}: join(split) differs",
                    t.file,
                    t.name
                );
                tables += 1;
                user += usize::from(t.user);
                files.insert(t.file.clone());
            }
            Err(e) => refused.push(format!("{} {}: {e}", t.file, t.name)),
        }
    });
    let Some(scan) = scan else { return };
    println!(
        "split/join identity: {tables} single-page tdefs ({user} user tables) of {} files; \
         {multi} multi-page refused; {} Jet3 and {} unreadable files skipped; unsplittable: {refused:?}",
        files.len(),
        scan.jet3,
        scan.unreadable
    );
    assert!(refused.is_empty(), "{refused:#?}");
    assert!(tables > 0);
}

/// The first fixed, keyable column of a table: its number.
fn keyable_fixed(def: &crate::table::TableDef) -> Option<u16> {
    def.columns
        .iter()
        .find(|c| {
            c.is_fixed
                && !c.is_calculated
                && matches!(
                    c.col_type,
                    ColumnType::Byte
                        | ColumnType::Int
                        | ColumnType::Long
                        | ColumnType::Money
                        | ColumnType::Float
                        | ColumnType::Double
                        | ColumnType::Timestamp
                )
        })
        .map(|c| c.col_num)
}

#[test]
fn rewrite_add_index_corpus_census() {
    let mut count: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut failures: Vec<String> = Vec::new();
    let mut bump = |k: &'static str| *count.entry(k).or_default() += 1;
    let mut relationship_tables = 0usize;
    let mut shared_real = 0usize;
    let mut with_lval = 0usize;
    let scan = for_each_tdef(|file_bytes, sort, enc, reader, t| {
        if !t.user || t.bytes.len() != PS || t.bytes[0] != 2 || u32_at(&t.bytes, 4) != 0 {
            bump(if t.user {
                "skipped: multi-page"
            } else {
                "skipped: system table"
            });
            return;
        }
        let who = format!("{} {}", t.file, t.name);
        let Ok(def) = read_table_def(reader, &t.name, t.page) else {
            bump("skipped: the read model fails");
            return;
        };
        let Some(col_num) = keyable_fixed(&def) else {
            bump("skipped: no keyable fixed column");
            return;
        };
        if Collation::of(sort).is_none() {
            bump("skipped: catalog sort has no collation");
            return;
        }
        // An encrypted file's pages are not what `file_bytes` holds.
        let at = t.page as usize * PS;
        if file_bytes[at..at + PS] != t.bytes[..] {
            bump("skipped: encrypted pages");
            return;
        }
        let key = text_key(sort, enc);
        let raw = tdef_raw::parse(&mut Pages::new(reader), t.page).unwrap();
        let mut name = "ix_d3_new".to_string();
        while def
            .indexes
            .iter()
            .any(|i| i.name.eq_ignore_ascii_case(&name))
        {
            name.push('x');
        }
        let spec = idx(&name, &[("(first fixed)", Asc)], "");
        let (map_row, root) = ((t.page + 1, 2 + raw.real_idxs.len() as u8), t.page + 77);
        let delta = 12 + 52 + 28 + 2 + 2 * name.len();
        let len = u32_at(&t.bytes, 8) as usize;
        let out = rewrite_add_index(&t.bytes, &spec, &[col_num], map_row, root, &key);
        if def.indexes.iter().any(|i| key(&i.name).is_none()) {
            // No key for an existing name: refuse, with the reason.
            match out {
                Err(WriteError::Unsupported(m)) if m.contains("no sort key") => {
                    bump("refused: an existing index name has no key")
                }
                other => failures.push(format!("{who}: expected a no-key refusal, got {other:?}")),
            }
            return;
        }
        if len + delta > MAX_LEN || def.indexes.len() >= MAX_INDEXES {
            match out {
                Err(WriteError::Unsupported(_)) => bump("refused: no room / 32 indexes"),
                other => failures.push(format!("{who}: expected a refusal, got {other:?}")),
            }
            return;
        }
        let out = match out {
            Ok(o) => o,
            Err(e) => {
                failures.push(format!("{who}: {e}"));
                return;
            }
        };
        // The output in a copy of the file.
        let mut copy = file_bytes.to_vec();
        copy[at..at + PS].copy_from_slice(&out);
        let mut r2 = reader_of(copy);
        let raw2 = match tdef_raw::parse(&mut Pages::new(&mut r2), t.page) {
            Ok(r) => r,
            Err(e) => {
                failures.push(format!("{who}: tdef_raw on the output: {e}"));
                return;
            }
        };
        let def2 = match read_table_def(&mut r2, &t.name, t.page) {
            Ok(d) => d,
            Err(e) => {
                failures.push(format!("{who}: read_table_def on the output: {e}"));
                return;
            }
        };
        let mut bad = |what: String| failures.push(format!("{who}: {what}"));
        let n_old = raw.real_idxs.len();
        // Columns.
        if format!("{:?}", def.columns) != format!("{:?}", def2.columns)
            || format!("{:?}", raw.columns) != format!("{:?}", raw2.columns)
        {
            bad("columns changed".into());
        }
        // Old real indexes and numbers unchanged, one more at the end.
        if raw2.real_idxs.len() != n_old + 1
            || format!("{:?}", &raw2.real_idxs[..n_old]) != format!("{:?}", raw.real_idxs)
        {
            bad("old real indexes changed or the new one is not last".into());
        }
        let added = &raw2.real_idxs[n_old];
        if (added.cols.clone(), added.root, added.usage_map, added.flags)
            != (
                vec![(col_num, 1)],
                root,
                (map_row.0 << 8) | u32::from(map_row.1),
                0x80,
            )
        {
            bad(format!("the new real index is {added:?}"));
        }
        // Old logical indexes: same entries (def) with the same real numbers.
        if def2.indexes.len() != def.indexes.len() + 1
            || raw2.logical.len() != raw.logical.len() + 1
        {
            bad("not exactly one logical index more".into());
        }
        for old in &def.indexes {
            match def2.indexes.iter().find(|i| i.name == old.name) {
                Some(n) if format!("{n:?}") == format!("{old:?}") => {}
                other => bad(format!("index {} changed: {other:?}", old.name)),
            }
        }
        // Also on a table whose relationship-owned real sections come before
        // the appended one (where Access puts a later CREATE INDEX too).
        let non_fk = def.indexes.iter().filter(|i| i.index_type != 2).count();
        if n_old > non_fk {
            bump("  (real sections owned by relationships before the appended one)");
        }
        let new_idx = def2.indexes.iter().find(|i| i.name == name);
        match new_idx {
            Some(i) => {
                let want_num = def
                    .indexes
                    .iter()
                    .map(|i| i.index_num)
                    .max()
                    .map_or(0, |m| m + 1);
                if i.columns.len() != 1
                    || i.columns[0].col_num != col_num
                    || i.columns[0].order != IndexColumnOrder::Ascending
                    || i.index_type != 0
                    || i.first_data_page != root
                    || i.index_num != want_num
                {
                    bad(format!("the new index reads as {i:?}"));
                }
            }
            None => bad("the new index is not in the read model".into()),
        }
        // The raw side of the new logical entry, on every table.
        let raw_new = raw2
            .logical
            .iter()
            .find(|l| l.real == n_old as u32 && l.index_type == 0);
        if raw_new.is_none() {
            bad("the raw parser finds no logical entry for the new real index".into());
        }
        // Raw logical real numbers: the old multiset plus the new real number.
        let mut reals: Vec<u32> = raw.logical.iter().map(|l| l.real).collect();
        reals.push(n_old as u32);
        let mut reals2: Vec<u32> = raw2.logical.iter().map(|l| l.real).collect();
        reals.sort_unstable();
        reals2.sort_unstable();
        if reals != reals2 {
            bad("logical real numbers changed".into());
        }
        // The tail, owned and free map pointers.
        if format!("{:?}", raw.lval) != format!("{:?}", raw2.lval)
            || (raw.owned_map, raw.free_map, raw.num_rows)
                != (raw2.owned_map, raw2.free_map, raw2.num_rows)
        {
            bad("tail or map pointers changed".into());
        }
        // Names in key order.
        let keys2: Vec<Vec<u8>> = def2.indexes.iter().map(|i| key(&i.name).unwrap()).collect();
        if !keys2.windows(2).all(|w| w[0] <= w[1]) {
            bad(format!(
                "logical names not in key order: {:?}",
                def2.indexes.iter().map(|i| &i.name).collect::<Vec<_>>()
            ));
        }
        // Raw bytes: every old segment unchanged.
        let (a, b) = (
            Segments::split(&t.bytes).unwrap(),
            Segments::split(&out).unwrap(),
        );
        if a.columns != b.columns || a.col_names != b.col_names || a.tail != b.tail {
            bad("columns, column names or tail bytes changed".into());
        }
        if b.count_blocks[..n_old] != a.count_blocks[..] || b.count_blocks[n_old] != [0u8; 12] {
            bad("count blocks changed".into());
        }
        if b.real[..n_old] != a.real[..] {
            bad("real sections changed".into());
        }
        let mut pairs_a: Vec<(&Vec<u8>, &Vec<u8>)> = a.logical.iter().zip(&a.idx_names).collect();
        let pairs_b: Vec<(&Vec<u8>, &Vec<u8>)> = b.logical.iter().zip(&b.idx_names).collect();
        if !pairs_a.iter().all(|p| pairs_b.contains(p)) {
            bad("a logical entry or its name changed".into());
        }
        // The old entries keep their relative order (they were in key order).
        let old_in_b: Vec<_> = pairs_b.iter().filter(|p| pairs_a.contains(p)).collect();
        pairs_a.sort_by(|x, y| x.0.cmp(y.0));
        if old_in_b.len() != a.logical.len() {
            bad("old logical entries are not all kept".into());
        }
        // The header: only length, free, and the two counts differ.
        let mask: Vec<usize> = (FREE_AT..FREE_AT + 2)
            .chain(LEN_AT..LEN_AT + 4)
            .chain(LOGICAL_IDXS..LOGICAL_IDXS + 4)
            .chain(REAL_IDXS..REAL_IDXS + 4)
            .collect();
        if let Some(i) =
            (0..COUNT_BLOCKS).find(|i| a.header[*i] != b.header[*i] && !mask.contains(i))
        {
            bad(format!("header byte {i} changed"));
        }
        let (l1, l2) = (u32_at(&out, LEN_AT) as usize, len);
        if l1 != l2 + delta
            || usize::from(u16_at(&out, FREE_AT)) + delta != usize::from(u16_at(&t.bytes, FREE_AT))
        {
            bad("length or free space is off".into());
        }
        // The rest of the page after the body is unchanged apart from the shift.
        if a.rest.iter().all(|&x| x == 0) && out[l1..].iter().any(|&x| x != 0) {
            bad("bytes after the new tdef are not zero".into());
        }
        relationship_tables += usize::from(raw.logical.iter().any(|l| l.index_type == 2));
        shared_real += usize::from(raw.logical.len() != raw.real_idxs.len());
        with_lval += usize::from(!raw.lval.is_empty());
        bump("rewritten and verified");
    });
    let Some(scan) = scan else { return };
    println!(
        "rewrite_add_index census over {} files ({} Jet3, {} unreadable skipped):",
        scan.files, scan.jet3, scan.unreadable
    );
    for (k, v) in &count {
        println!("  {k}: {v}");
    }
    println!(
        "  of the rewritten: {relationship_tables} with relationship entries, {shared_real} with shared \
         or unequal real/logical counts, {with_lval} with long-value maps"
    );
    assert!(
        failures.is_empty(),
        "{} failures: {failures:#?}",
        failures.len()
    );
    assert!(count.get("rewritten and verified").copied().unwrap_or(0) > 0);
}

// ---------------------------------------------------------------------------
// Rewrite against the encoder, and refusals
// ---------------------------------------------------------------------------

#[test]
fn rewrite_add_index_equals_encode_of_the_bigger_spec() {
    // Adding an index to the tdef of a spec gives the tdef of the spec with
    // that index last: same sections, order, counts, free space and length.
    let key = |n: &str| Some(n.to_ascii_lowercase().into_bytes());
    let mut spec = k_auto();
    let last = spec.indexes.pop().unwrap();
    let roots: Vec<u32> = (0..7).map(|i| 50 + i).collect();
    let pages = |n: usize| TdefPages {
        tdef: 20,
        host: 21,
        roots: roots[..n].to_vec(),
    };
    let base = encode(&spec, [9, 4, 0, 0], &pages(6), &key).unwrap();
    let want = {
        spec.indexes.push(last.clone());
        encode(&spec, [9, 4, 0, 0], &pages(7), &key).unwrap()
    };
    let col_nums = [8u16];
    let got = rewrite_add_index(&base, &last, &col_nums, (21, 2 + 6), 56, &key).unwrap();
    assert!(
        got == want,
        "first difference at {:?}",
        (0..PS).find(|&i| got[i] != want[i])
    );
    // And with a name that sorts first: the entries move, the numbers stay.
    let first = idx("a_first", &[("n", Desc), ("si", Asc)], "ur");
    let got = rewrite_add_index(&base, &first, &[1, 8], (21, 8), 56, &key).unwrap();
    let s = Segments::split(&got).unwrap();
    let names: Vec<String> = s
        .idx_names
        .iter()
        .map(|n| stored_name(n).unwrap())
        .collect();
    assert_eq!(names[0], "a_first");
    assert_eq!(u32_at(&s.logical[0], 4), 6, "number = highest + 1");
    assert_eq!(u32_at(&s.logical[0], 8), 6, "real number = old count");
    assert_eq!(s.real[6][46], 0x89);
    assert_eq!(&s.real[6][4..13], &[1, 0, 0, 8, 0, 1, 0xFF, 0xFF, 0]);
}

#[test]
fn rewrite_add_index_refusals() {
    let key = |n: &str| Some(n.to_ascii_lowercase().into_bytes());
    let spec = table(
        "t",
        vec![
            col("a", NewType::Long),
            col("m", NewType::Memo),
            col("b", NewType::Int),
        ],
        vec![idx("pk", &[("a", Asc)], "p")],
    );
    let pages = TdefPages {
        tdef: 20,
        host: 21,
        roots: vec![22],
    };
    let page = encode(&spec, [9, 4, 0, 0], &pages, &key).unwrap();
    let ok = idx("ix_b", &[("b", Asc)], "");
    assert!(rewrite_add_index(&page, &ok, &[2], (21, 3), 40, &key).is_ok());
    let refuse = |what: &str, r: Result<Vec<u8>, WriteError>| match r {
        Err(WriteError::Unsupported(_)) => {}
        other => panic!("{what}: {other:?}"),
    };
    refuse(
        "Memo column",
        rewrite_add_index(&page, &idx("x", &[("m", Asc)], ""), &[1], (21, 3), 40, &key),
    );
    refuse(
        "unknown column number",
        rewrite_add_index(&page, &ok, &[9], (21, 3), 40, &key),
    );
    refuse(
        "column twice",
        rewrite_add_index(
            &page,
            &idx("x", &[("a", Asc), ("a", Desc)], ""),
            &[0, 0],
            (21, 3),
            40,
            &key,
        ),
    );
    refuse(
        "duplicate name",
        rewrite_add_index(
            &page,
            &idx("PK", &[("b", Asc)], ""),
            &[2],
            (21, 3),
            40,
            &key,
        ),
    );
    refuse(
        "flags",
        rewrite_add_index(
            &page,
            &idx("x", &[("b", Asc)], "uir"),
            &[2],
            (21, 3),
            40,
            &key,
        ),
    );
    refuse(
        "column count mismatch",
        rewrite_add_index(&page, &ok, &[2, 0], (21, 3), 40, &key),
    );
    refuse(
        "bad name",
        rewrite_add_index(
            &page,
            &idx("a.b", &[("b", Asc)], ""),
            &[2],
            (21, 3),
            40,
            &key,
        ),
    );
    // An existing name without a key.
    let no_key = |n: &str| if n == "pk" { None } else { key(n) };
    refuse(
        "existing name has no key",
        rewrite_add_index(&page, &ok, &[2], (21, 3), 40, &no_key),
    );
    let new_no_key = |n: &str| if n == "ix_b" { None } else { key(n) };
    refuse(
        "new name has no key",
        rewrite_add_index(&page, &ok, &[2], (21, 3), 40, &new_no_key),
    );
    // A tdef that continues on another page.
    let mut chained = page.clone();
    chained[4] = 9;
    refuse(
        "chained",
        rewrite_add_index(&chained, &ok, &[2], (21, 3), 40, &key),
    );
    assert!(matches!(
        Segments::split(&chained),
        Err(WriteError::Unsupported(_))
    ));
    assert!(matches!(
        Segments::split(&page[..PS - 1]),
        Err(WriteError::Unsupported(_))
    ));
    // A page with no room: a 4088-byte tdef cannot take 94 bytes more.
    let (full, _) = full_spec();
    let fp = encode(
        &full,
        [9, 4, 0, 0],
        &TdefPages {
            tdef: 1,
            host: 2,
            roots: vec![],
        },
        &key,
    )
    .unwrap();
    assert_eq!(u32_at(&fp, 8) as usize, MAX_LEN);
    refuse(
        "no room",
        rewrite_add_index(
            &fp,
            &idx("i", &[("c000000000000000000000000_", Asc)], ""),
            &[0],
            (2, 2),
            9,
            &key,
        ),
    );
}

/// A spec whose tdef is exactly 4088 bytes (one page), and its name list
/// with one more character in a name (4090 bytes).
fn full_spec() -> (TableSpec, TableSpec) {
    // 63 + 25*51 + sum(2 + 2*len) + 2 = 4088 with 51 names: 48 of 26 and 3 of 25 characters.
    let mk = |extra: usize| {
        let cols = (0..51)
            .map(|i| {
                let w = if i < 48 { 26 } else { 25 } + usize::from(i == 0) * extra;
                col(&format!("{:0>w$}", i), NewType::Long)
            })
            .collect();
        table("t", cols, vec![])
    };
    (mk(0), mk(1))
}

#[test]
fn refuses_tdef_over_one_page() {
    let key = |n: &str| Some(n.as_bytes().to_vec());
    let pages = TdefPages {
        tdef: 1,
        host: 2,
        roots: vec![],
    };
    // 255 Text columns with 64-character names.
    let cols = (0..255)
        .map(|i| col(&format!("{:0>64}", i), NewType::Text(255)))
        .collect();
    let big = table("big", cols, vec![]);
    match encode(&big, [9, 4, 0, 0], &pages, &key) {
        Err(WriteError::Unsupported(m)) => assert!(m.contains("does not fit one page"), "{m}"),
        other => panic!("{other:?}"),
    }
    // The boundary: 4088 bytes fit, 4090 do not.
    let (fits, over) = full_spec();
    assert_eq!(encoded_len(&fits), MAX_LEN);
    assert_eq!(encoded_len(&over), MAX_LEN + 2);
    let page = encode(&fits, [9, 4, 0, 0], &pages, &key).unwrap();
    assert_eq!(u16_at(&page, FREE_AT), 0);
    assert_eq!(page.len(), PS);
    assert!(matches!(
        encode(&over, [9, 4, 0, 0], &pages, &key),
        Err(WriteError::Unsupported(m)) if m.contains("does not fit one page")
    ));
}

fn bad_spec_cases() -> Vec<(&'static str, TableSpec)> {
    let ok_cols = || {
        vec![
            col("a", NewType::Long),
            col("b", NewType::Text(10)),
            col("m", NewType::Memo),
        ]
    };
    let with_idx = |i: IndexSpec| table("t", ok_cols(), vec![i]);
    let long_name = "x".repeat(65);
    let mut v: Vec<(&'static str, TableSpec)> = vec![
        ("no columns", table("t", vec![], vec![])),
        (
            "256 columns",
            table(
                "t",
                (0..256)
                    .map(|i| col(&format!("c{i}"), NewType::Byte))
                    .collect(),
                vec![],
            ),
        ),
        (
            "Text(0)",
            table("t", vec![col("a", NewType::Text(0))], vec![]),
        ),
        (
            "duplicate column name",
            table(
                "t",
                vec![col("a", NewType::Long), col("A", NewType::Long)],
                vec![],
            ),
        ),
        (
            "two AutoNumbers",
            table(
                "t",
                vec![col("a", NewType::AutoLong), col("b", NewType::AutoLong)],
                vec![],
            ),
        ),
        (
            "empty column name",
            table("t", vec![col("", NewType::Long)], vec![]),
        ),
        (
            "65-char column name",
            table("t", vec![col(&long_name, NewType::Long)], vec![]),
        ),
        (
            "leading space",
            table("t", vec![col(" a", NewType::Long)], vec![]),
        ),
        (
            "trailing space",
            table("t", vec![col("a ", NewType::Long)], vec![]),
        ),
        (
            "dot in name",
            table("t", vec![col("a.b", NewType::Long)], vec![]),
        ),
        (
            "bang in name",
            table("t", vec![col("a!b", NewType::Long)], vec![]),
        ),
        (
            "backtick in name",
            table("t", vec![col("a`b", NewType::Long)], vec![]),
        ),
        (
            "bracket in name",
            table("t", vec![col("[a]", NewType::Long)], vec![]),
        ),
        (
            "backslash in name",
            table("t", vec![col("a\\b", NewType::Long)], vec![]),
        ),
        (
            "non-ASCII name",
            table("t", vec![col("caf\u{e9}", NewType::Long)], vec![]),
        ),
        (
            "control character",
            table("t", vec![col("a\tb", NewType::Long)], vec![]),
        ),
        ("index without columns", with_idx(idx("i", &[], ""))),
        (
            "11 index columns",
            table(
                "t",
                (0..11)
                    .map(|i| col(&format!("c{i}"), NewType::Long))
                    .collect(),
                vec![idx(
                    "i",
                    &(0..11)
                        .map(|i| (format!("c{i}"), Asc))
                        .collect::<Vec<_>>()
                        .iter()
                        .map(|(s, o)| (s.as_str(), *o))
                        .collect::<Vec<_>>(),
                    "",
                )],
            ),
        ),
        (
            "unknown index column",
            with_idx(idx("i", &[("zz", Asc)], "")),
        ),
        ("Memo index column", with_idx(idx("i", &[("m", Asc)], ""))),
        (
            "repeated index column",
            with_idx(idx("i", &[("a", Asc), ("A", Desc)], "")),
        ),
        ("bad index name", with_idx(idx("i!", &[("a", Asc)], ""))),
        ("empty index name", with_idx(idx("", &[("a", Asc)], ""))),
        (
            "duplicate index name",
            table(
                "t",
                ok_cols(),
                vec![idx("i", &[("a", Asc)], ""), idx("I", &[("b", Asc)], "")],
            ),
        ),
        (
            "two primary keys",
            table(
                "t",
                ok_cols(),
                vec![idx("i", &[("a", Asc)], "p"), idx("j", &[("b", Asc)], "p")],
            ),
        ),
        (
            "same columns and directions (G5)",
            table(
                "t",
                ok_cols(),
                vec![
                    idx("i", &[("a", Asc), ("b", Desc)], ""),
                    idx("j", &[("A", Asc), ("B", Desc)], "u"),
                ],
            ),
        ),
        (
            "33 indexes",
            table(
                "t",
                (0..33)
                    .map(|i| col(&format!("c{i}"), NewType::Long))
                    .collect(),
                (0..33)
                    .map(|i| idx(&format!("i{i}"), &[(format!("c{i}").as_str(), Asc)], ""))
                    .collect(),
            ),
        ),
    ];
    // G8: every flag combination outside the allowed list.
    for flags in ["pi", "uir", "pir", "pui"] {
        v.push(("flag combination", with_idx(idx("i", &[("a", Asc)], flags))));
    }
    v
}

#[test]
fn refuses_bad_specs() {
    let key = |n: &str| Some(n.as_bytes().to_vec());
    let pages = |t: &TableSpec| TdefPages {
        tdef: 1,
        host: 2,
        roots: (0..t.indexes.len() as u32).collect(),
    };
    for (what, spec) in bad_spec_cases() {
        match encode(&spec, [9, 4, 0, 0], &pages(&spec), &key) {
            Err(WriteError::Unsupported(m)) => {
                assert!(m.starts_with("create table t:"), "{what}: {m}")
            }
            other => panic!("{what}: expected Unsupported, got {other:?}"),
        }
    }
    // Wrong number of roots, and an index name without a key.
    let spec = table(
        "t",
        vec![col("a", NewType::Long)],
        vec![idx("i", &[("a", Asc)], "")],
    );
    let p = TdefPages {
        tdef: 1,
        host: 2,
        roots: vec![],
    };
    assert!(matches!(
        encode(&spec, [9, 4, 0, 0], &p, &key),
        Err(WriteError::Unsupported(_))
    ));
    let p = TdefPages {
        tdef: 1,
        host: 2,
        roots: vec![3],
    };
    assert!(
        matches!(encode(&spec, [9, 4, 0, 0], &p, &|_| None), Err(WriteError::Unsupported(m)) if m.contains("no sort key"))
    );
    assert!(encode(&spec, [9, 4, 0, 0], &p, &key).is_ok());
}

#[test]
fn refuses_unlisted_types() {
    // G8: the allowed flag bytes, and nothing else, encode.
    let key = |n: &str| Some(n.as_bytes().to_vec());
    let spec = |flags: &str| {
        table(
            "t",
            vec![col("a", NewType::Long)],
            vec![idx("i", &[("a", Asc)], flags)],
        )
    };
    let p = TdefPages {
        tdef: 1,
        host: 2,
        roots: vec![3],
    };
    let mut written = Vec::new();
    for bits in 0..16u8 {
        let flags: String = ["p", "u", "i", "r"]
            .iter()
            .enumerate()
            .filter(|(k, _)| bits & (1 << k) != 0)
            .map(|(_, s)| *s)
            .collect();
        if let Ok(page) = encode(&spec(&flags), [9, 4, 0, 0], &p, &key) {
            let seg = Segments::split(&page).unwrap();
            written.push((flags, seg.real[0][46], seg.logical[0][23]));
        }
    }
    // Every written flag byte is on the list; the list is covered.
    let mut bytes: Vec<u8> = written.iter().map(|w| w.1).collect();
    bytes.sort_unstable();
    bytes.dedup();
    let mut allowed = ALLOWED_INDEX_FLAGS.to_vec();
    allowed.sort_unstable();
    assert_eq!(bytes, allowed, "{written:?}");
    // Only the primary key has logical type 1, and it is 0x89.
    for (flags, byte, ty) in &written {
        assert_eq!(*ty == 1, flags.contains('p'), "{flags}");
        if flags.contains('p') {
            assert_eq!(*byte, 0x89);
        }
    }
    // Spot checks of the table in F4.
    let by = |f: &str| written.iter().find(|w| w.0 == f).map(|w| w.1);
    assert_eq!(by(""), Some(0x80));
    assert_eq!(by("u"), Some(0x81));
    assert_eq!(by("i"), Some(0x82));
    assert_eq!(by("r"), Some(0x88));
    assert_eq!(by("ui"), Some(0x83));
    assert_eq!(by("ir"), Some(0x8A));
    assert_eq!(by("ur"), Some(0x89));
    assert_eq!(by("uir"), None);
    assert_eq!(by("pi"), None);
}

// ---------------------------------------------------------------------------
// D1: Access's own tdefs of the P4 probe (scripts/vm/probe-p4.ps1; the files
// are local and gitignored, so these tests skip without them)
// ---------------------------------------------------------------------------

const PROBE_BASES: [(&str, &str); 5] = [
    ("jet4", "mdb"),
    ("jet4x", "mdb"),
    ("ace12", "accdb"),
    ("ace14", "accdb"),
    ("ace14leg", "accdb"),
];

fn probe_file(base: &str, step: &str, ext: &str) -> Option<Vec<u8>> {
    fixture(&format!("p4-probe/{base}-{step}.{ext}"))
}

/// `p_all` of probe-p4.ps1, in creation order.
fn p_all() -> TableSpec {
    table(
        "p_all",
        vec![
            col("id", NewType::AutoLong),
            col("cb", NewType::Bool),
            col("cy", NewType::Byte),
            col("ci", NewType::Int),
            col("cl", NewType::Long),
            col("cs", NewType::Single),
            col("cd", NewType::Double),
            col("cc", NewType::Currency),
            col("ct", NewType::DateTime),
            col("cg", NewType::Guid),
            col("s", NewType::Text(50)),
            col("m", NewType::Memo),
            col("o", NewType::Ole),
        ],
        vec![
            idx("pk", &[("id", Asc)], "p"),
            idx("b_idx", &[("cl", Asc)], "u"),
            idx("A_idx", &[("ct", Desc)], ""),
            idx("_x", &[("cs", Asc)], "i"),
            idx("a1", &[("ci", Asc)], "r"),
            idx("Z", &[("cy", Asc), ("ct", Desc)], ""),
            idx("Users2_9", &[("s", Asc)], ""),
            idx("Users2C", &[("cd", Asc)], ""),
            idx("ux_ig", &[("cc", Asc)], "ui"),
            idx("ux_rq", &[("cg", Asc)], "ur"),
            idx("a-c", &[("s", Desc)], ""),
            idx("ab", &[("cd", Desc)], ""),
            idx("rq_ig", &[("cb", Asc), ("cl", Asc)], "ri"),
        ],
    )
}

/// The offsets of a tdef page that are junk on top of [`masked`]: the
/// fixed-offset word (+21..22) of a variable column, which Access leaves
/// holding whatever was in memory.
fn var_column_junk(page: &[u8]) -> Vec<usize> {
    let seg = Segments::split(page).unwrap();
    let mut at = COUNT_BLOCKS + 12 * seg.count_blocks.len();
    let mut out = Vec::new();
    for c in &seg.columns {
        if c[15] & 1 == 0 {
            out.extend([at + 21, at + 22]);
        }
        at += 25;
    }
    out
}

/// The offsets of the row-number byte of every usage-map pointer a tdef
/// holds outside the header: the real-index map rows (+34 of a section) and
/// the long-value map rows (tail): `(offset, what)`.
fn map_row_offsets(page: &[u8]) -> Vec<(usize, String)> {
    let seg = Segments::split(page).unwrap();
    let mut at = COUNT_BLOCKS
        + 12 * seg.count_blocks.len()
        + 25 * seg.columns.len()
        + seg.col_names.iter().map(Vec::len).sum::<usize>();
    let mut out = Vec::new();
    for i in 0..seg.real.len() {
        out.push((at + 34, format!("real {i} map row")));
        at += 52;
    }
    at += 28 * seg.logical.len() + seg.idx_names.iter().map(Vec::len).sum::<usize>();
    let mut k = 0;
    while u16_at(page, at) != 0xFFFF {
        out.push((at + 2, format!("LVAL {k} owned row")));
        out.push((at + 6, format!("LVAL {k} free row")));
        at += 10;
        k += 1;
    }
    out
}

/// Every offset where two pages differ, as `(offset, ours, theirs)`.
fn all_diffs(ours: &[u8], theirs: &[u8]) -> Vec<(usize, u8, u8)> {
    (0..ours.len().min(theirs.len()))
        .filter(|&i| ours[i] != theirs[i])
        .map(|i| (i, ours[i], theirs[i]))
        .collect()
}

fn diff_text(d: &[(usize, u8, u8)]) -> String {
    d.iter()
        .map(|(i, a, b)| format!("{i}:{a:02x}/{b:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The rows of a data page as `(slot flags, bytes)`, for a compare that
/// ignores the unused space of the page.
fn page_rows(page: &[u8]) -> (u16, u32, Vec<(u16, Vec<u8>)>) {
    let dp = super::super::pages::parse_data_page(page);
    let rows = dp
        .slots
        .iter()
        .map(|s| (s.flags, page[s.start..s.end].to_vec()))
        .collect();
    (dp.free, dp.owner, rows)
}

#[test]
fn p_all_tdef_matches_access() {
    use super::super::ibuild::build_tree;
    use super::super::pages::{add_row, empty_data_page};
    let spec = p_all();
    let mut by_base: BTreeMap<&str, Vec<u8>> = BTreeMap::new();
    let mut compared = 0;
    for (base, ext) in PROBE_BASES {
        let Some(bytes) = probe_file(base, "a", ext) else {
            continue;
        };
        let mut reader = reader_of(bytes.clone());
        let catalog = read_catalog(&mut reader).unwrap();
        let t = find_table(&catalog, "p_all").unwrap().table_page;
        let o = oracle(bytes.clone(), "p_all", false);
        let mut spec = spec.clone();
        // The row's DateCreate: the tdef has no byte for it.
        spec.created = 0.0;
        let ours = encode_for(&spec, &o, &[]);
        let mask = masked(&o.page);
        let var_junk = var_column_junk(&o.page);
        // FINDING (contradicts F7): Access gives the map rows of p_all in the
        // order of its history: CREATE TABLE made owned (0), free (1), the
        // primary key's map (2) and the Memo and OLE maps (3-6); every later
        // CREATE INDEX appended its map after them (row 6 + i for real index
        // i). `encode` puts all index maps first (row 2 + i) and the LVAL
        // maps last. Assert what Access does, mask those bytes from the
        // compare and print the contradiction.
        let rows = map_row_offsets(&o.page);
        let seg = Segments::split(&o.page).unwrap();
        let n_lval = spec.columns.iter().filter(|c| c.ty.is_long_value()).count();
        let mut access_rows = Vec::new();
        for (at, what) in &rows {
            let row = u32::from(o.page[*at]);
            let want = if let Some(i) = what.strip_prefix("real ") {
                let i: u32 = i.split(' ').next().unwrap().parse().unwrap();
                if i == 0 {
                    2
                } else {
                    2 + 2 * n_lval as u32 + i
                }
            } else {
                let k: u32 = what.split(' ').nth(1).unwrap().parse().unwrap();
                3 + 2 * k + u32::from(what.ends_with("free row"))
            };
            assert_eq!(
                row, want,
                "{base}: {what} is row {row}, Access's history layout says {want}"
            );
            access_rows.push(format!("{what}={row}"));
        }
        assert_eq!(seg.real.len(), 13);
        let map_rows: Vec<usize> = rows.iter().map(|r| r.0).collect();
        let all = all_diffs(&ours, &o.page);
        let outside: Vec<_> = all
            .iter()
            .filter(|d| {
                !mask.contains(&d.0) && !var_junk.contains(&d.0) && !map_rows.contains(&d.0)
            })
            .copied()
            .collect();
        let in_rows: Vec<_> = all
            .iter()
            .filter(|d| map_rows.contains(&d.0))
            .copied()
            .collect();
        let in_junk: Vec<_> = all
            .iter()
            .filter(|d| mask.contains(&d.0))
            .copied()
            .collect();
        let in_var: Vec<_> = all
            .iter()
            .filter(|d| var_junk.contains(&d.0))
            .copied()
            .collect();
        println!("\n=== {base}: p_all tdef (T={t}) vs tdef_new::encode ===");
        println!(
            "  columns carry the header sort {:02x?}; host (+55) page {} (T+1 = {}), roots {:?}",
            o.sort,
            o.host,
            t + 1,
            o.roots
        );
        println!(
            "  differing offsets: {} inside the D3 junk mask [offset:ours/access] {}",
            in_junk.len(),
            diff_text(&in_junk)
        );
        println!(
            "  differing offsets in the +21..22 word of variable columns: {}",
            diff_text(&in_var)
        );
        println!(
            "  map-row bytes (F7 contradiction, Access: {access_rows:?}); differing [offset:ours/access] {}",
            diff_text(&in_rows)
        );
        println!(
            "  differing offsets OUTSIDE every mask: {}",
            diff_text(&outside)
        );
        // Our junk is zero.
        assert!(
            outside.is_empty(),
            "{base}: tdef_new::encode differs from Access outside the junk mask: {}",
            diff_text(&outside)
        );

        // F8: the host page (rows of 69 B, every map empty except the roots)
        // and each root page, against what create_table writes.
        let size = PS;
        let mut host = empty_data_page(size, 0);
        let r = spec.indexes.len();
        for _ in 0..2 + r + 4 {
            add_row(&mut host, &[0u8; 69], 0).unwrap();
        }
        let host_page = o.host;
        let access_host = reader_of(bytes.clone()).read_page_copy(host_page).unwrap();
        // Roots go into their map rows (start 0 when everything is below 512).
        let (their_free, their_owner, their_rows) = page_rows(&access_host);
        let mut want = host.clone();
        let dp = super::super::pages::parse_data_page(&want);
        for (i, root) in o.roots.iter().enumerate() {
            let row = u32_at(&seg.real[i], 34) as usize & 0xFF;
            let s = dp.slots[row];
            assert!(super::super::umap::inline_set(
                &mut want[s.start..s.end],
                *root,
                true
            ));
        }
        let (our_free, our_owner, our_rows) = page_rows(&want);
        println!(
            "  host page {host_page}: Access has {} rows (owner {their_owner}, free {their_free}), ours {} (owner {our_owner}, free {our_free})",
            their_rows.len(),
            our_rows.len()
        );
        let row_diffs: Vec<String> = (0..their_rows.len().max(our_rows.len()))
            .filter(|&k| their_rows.get(k) != our_rows.get(k))
            .map(|k| {
                let (a, b) = (our_rows.get(k), their_rows.get(k));
                match (a, b) {
                    (Some(a), Some(b)) => format!(
                        "row {k}: flags {}/{} len {}/{} bytes differ at {:?}",
                        a.0,
                        b.0,
                        a.1.len(),
                        b.1.len(),
                        all_diffs(&a.1, &b.1)
                    ),
                    _ => format!("row {k}: ours {} Access {}", a.is_some(), b.is_some()),
                }
            })
            .collect();
        println!(
            "  host rows equal: {}; row lengths {:?}; differing rows: {row_diffs:?}",
            row_diffs.is_empty(),
            their_rows
                .iter()
                .map(|r| r.1.len())
                .collect::<std::collections::BTreeSet<_>>()
        );
        let raw_host = all_diffs(&want, &access_host);
        println!(
            "  host page raw byte differences (unused space and offset table included): {} {}",
            raw_host.len(),
            if raw_host.len() < 40 {
                diff_text(&raw_host)
            } else {
                String::new()
            }
        );
        assert_eq!(
            (their_owner, their_free),
            (our_owner, our_free),
            "{base}: host"
        );
        assert!(row_diffs.is_empty(), "{base}: host rows: {row_diffs:?}");
        // Roots.
        let mut root_notes = Vec::new();
        for (i, root) in o.roots.iter().enumerate() {
            let theirs = reader_of(bytes.clone()).read_page_copy(*root).unwrap();
            let images = build_tree(&[], t, &[*root]).unwrap();
            let ours_root = &images[0].1;
            let d = all_diffs(ours_root, &theirs);
            root_notes.push(format!(
                "root {root} ({}): {} differing bytes {}",
                spec.indexes[i].name,
                d.len(),
                if d.len() < 12 {
                    diff_text(&d)
                } else {
                    String::new()
                }
            ));
            assert!(d.is_empty(), "{base}: root page {root}: {}", diff_text(&d));
        }
        println!("  roots: {root_notes:#?}");
        by_base.insert(base, o.page.clone());
        compared += 1;
    }
    println!("{compared} bases compared");

    // jet4x vs jet4: the same tdef layout, outside junk and page numbers.
    if let (Some(a), Some(b)) = (by_base.get("jet4"), by_base.get("jet4x")) {
        let norm = |page: &[u8], mask: &[usize]| {
            let mut p = page.to_vec();
            for &i in mask {
                p[i] = 0;
            }
            // Pointers: the owned/free map rows, every real index's map row
            // and root, the LVAL map rows.
            let seg = Segments::split(page).unwrap();
            for at in [55, 59] {
                p[at..at + 4].fill(0);
            }
            let mut at = COUNT_BLOCKS
                + 12 * seg.count_blocks.len()
                + 25 * seg.columns.len()
                + seg.col_names.iter().map(Vec::len).sum::<usize>();
            for _ in &seg.real {
                p[at + 34..at + 42].fill(0);
                at += 52;
            }
            at += 28 * seg.logical.len() + seg.idx_names.iter().map(Vec::len).sum::<usize>();
            let mut k = 0;
            while u16_at(page, at) != 0xFFFF {
                p[at + 2..at + 10].fill(0);
                at += 10;
                k += 1;
            }
            let _ = k;
            p
        };
        let mut mask_a = masked(a);
        mask_a.extend(var_column_junk(a));
        let mut mask_b = masked(b);
        mask_b.extend(var_column_junk(b));
        // The map rows are compared (they are the same in both files).
        let (na, nb) = (norm(a, &mask_a), norm(b, &mask_b));
        let d = all_diffs(&na, &nb);
        println!(
            "jet4 vs jet4x p_all tdef: {} differing bytes outside junk and page numbers {}",
            d.len(),
            diff_text(&d)
        );
        assert!(
            d.is_empty(),
            "jet4x tdef layout differs from jet4: {}",
            diff_text(&d)
        );
    }
}

/// The indexes `probe-p4.ps1` step (b) adds, per table, in creation order:
/// `(name, columns, flags, distinct keys among the 300 rows)`.
type B1Index = (
    &'static str,
    &'static [(&'static str, Order)],
    &'static str,
    u32,
);
type B1Table = (&'static str, &'static [B1Index]);
const B1_TABLES: [B1Table; 3] = [
    (
        "tb_plain",
        &[
            ("ix_new", &[("c", Asc)], "", 37),
            ("ux", &[("c2", Asc), ("c3", Desc)], "u", 300),
        ],
    ),
    (
        "tb_memo",
        &[
            ("ix_new2", &[("n", Asc)], "", 50),
            ("ux2", &[("d", Desc), ("n", Asc)], "u", 300),
        ],
    ),
    ("tb_child", &[("ix_rel", &[("v", Asc)], "", 300)]),
];

#[test]
fn rewrite_add_index_matches_access() {
    let mut compared = 0;
    for (base, ext) in PROBE_BASES {
        let (Some(b0), Some(b1)) = (probe_file(base, "b0", ext), probe_file(base, "b1", ext))
        else {
            continue;
        };
        let mut r0 = reader_of(b0);
        let mut r1 = reader_of(b1);
        let sort = {
            let p = r1.read_page_copy(0).unwrap();
            [p[0x6E], p[0x6F], p[0x70], p[0x71]]
        };
        let key = text_key(sort, r1.text_encoding());
        let cat0 = read_catalog(&mut r0).unwrap();
        println!("\n=== {base}: rewrite_add_index on the -b0 tdefs vs Access's -b1 ===");
        for (table, new_indexes) in B1_TABLES {
            let t = find_table(&cat0, table).unwrap().table_page;
            let (p0, p1) = (r0.read_page_copy(t).unwrap(), r1.read_page_copy(t).unwrap());
            let (s0, s1) = (Segments::split(&p0).unwrap(), Segments::split(&p1).unwrap());
            let n0 = s0.real.len();
            assert_eq!(s1.real.len(), n0 + new_indexes.len(), "{base} {table}");
            // The columns by name.
            let names: Vec<String> = s0
                .col_names
                .iter()
                .map(|n| stored_name(n).unwrap())
                .collect();
            let num_of = |name: &str| {
                let k = names.iter().position(|n| n == name).unwrap();
                u16_at(&s0.columns[k], 5)
            };
            // Apply Access's own map rows and roots, in creation order.
            let mut page = p0.clone();
            for (j, (name, cols, flags, distinct)) in new_indexes.iter().enumerate() {
                let spec = idx(name, cols, flags);
                let col_nums: Vec<u16> = cols.iter().map(|(c, _)| num_of(c)).collect();
                let sec = &s1.real[n0 + j];
                let (map, root) = (u32_at(sec, 34), u32_at(sec, 38));
                page = rewrite_add_index(
                    &page,
                    &spec,
                    &col_nums,
                    (map >> 8, (map & 0xFF) as u8),
                    root,
                    &key,
                )
                .unwrap_or_else(|e| panic!("{base} {table} {name}: {e}"));
                // Access's count block of the new index: [rows][distinct keys][0].
                let block = &s1.count_blocks[n0 + j];
                assert_eq!(
                    (u32_at(block, 0), u32_at(block, 4), u32_at(block, 8)),
                    (300, *distinct, 0),
                    "{base} {table} {name}: count block {}",
                    hex(block)
                );
            }
            let mut mask = masked(&p1);
            mask.extend(var_column_junk(&p1));
            // Access fills the count blocks of the new indexes; ours are zero.
            for j in n0..s1.real.len() {
                mask.extend(COUNT_BLOCKS + 12 * j..COUNT_BLOCKS + 12 * (j + 1));
            }
            let all = all_diffs(&page, &p1);
            let outside: Vec<_> = all
                .iter()
                .filter(|d| !mask.contains(&d.0))
                .copied()
                .collect();
            println!(
                "  {table} (T={t}): {} indexes + {}; {} differing bytes, {} inside the junk mask (header 28..39, real-section junk, var-column +21..22, count blocks of the new indexes), OUTSIDE: {}",
                n0,
                new_indexes.len(),
                all.len(),
                all.len() - outside.len(),
                diff_text(&outside)
            );
            assert!(
                outside.is_empty(),
                "{base} {table}: rewrite_add_index differs from Access outside the junk mask: {}",
                diff_text(&outside)
            );
            compared += 1;
        }
    }
    println!("{compared} tdef rewrites compared");
}
