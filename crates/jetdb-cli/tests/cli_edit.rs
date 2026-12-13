#![cfg(feature = "write")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const FIXTURES: [&str; 2] = ["p2-jet4.mdb", "p2-ace14.accdb"];

fn fixture(name: &str) -> Option<PathBuf> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../jetdb/tests/write-fixtures")
        .join(name);
    path.exists().then_some(path)
}

/// Run `$body` once per fixture, with its path and a fresh scratch directory;
/// skip a fixture that is missing.
macro_rules! each_fixture {
    ($test:expr, |$src:ident, $dir:ident| $body:block) => {
        for name in FIXTURES {
            let Some($src) = fixture(name) else {
                eprintln!("SKIP: write fixture not found: {name}");
                continue;
            };
            let $dir = scratch($test, name);
            $body
        }
    };
}

/// An empty directory of this test, under the target directory.
fn scratch(test: &str, fixture: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("cli_edit-{test}-{fixture}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn run(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_jetdb"))
        .args(args)
        .output()
        .expect("failed to run jetdb")
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn s(p: &Path) -> &str {
    p.to_str().unwrap()
}

/// `jetdb edit SRC -o OUT ARGS...`
fn edit(src: &Path, out: &Path, args: &[&str]) -> Output {
    let mut all = vec!["edit", s(src), "-o", s(out)];
    all.extend_from_slice(args);
    run(&all)
}

fn ok(o: &Output) -> String {
    assert!(
        o.status.success(),
        "should succeed, stderr: {}",
        text(&o.stderr)
    );
    text(&o.stdout)
}

/// The exit code and stderr of a run that must have failed with `code`.
fn failed(o: &Output, code: i32) -> String {
    assert_eq!(
        o.status.code(),
        Some(code),
        "stdout: {} stderr: {}",
        text(&o.stdout),
        text(&o.stderr)
    );
    text(&o.stderr)
}

fn export(path: &Path, table: &str) -> String {
    ok(&run(&["export", s(path), table]))
}

/// The fields of one CSV line, unquoted.
fn fields(line: &str) -> Vec<String> {
    let mut out = vec![String::new()];
    let mut quoted = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted && chars.peek() == Some(&'"') => {
                chars.next();
                out.last_mut().unwrap().push('"');
            }
            '"' => quoted = !quoted,
            ',' if !quoted => out.push(String::new()),
            c => out.last_mut().unwrap().push(c),
        }
    }
    out
}

/// The export of `table` as header names and rows of fields.
fn table_rows(path: &Path, table: &str) -> (Vec<String>, Vec<Vec<String>>) {
    let out = export(path, table);
    let mut lines = out.lines();
    let header = fields(lines.next().unwrap());
    (header, lines.map(fields).collect())
}

fn column(header: &[String], name: &str) -> usize {
    header.iter().position(|h| h == name).unwrap()
}

#[test]
fn edit_insert_then_export_shows_row() {
    each_fixture!("insert", |src, dir| {
        let before = fs::read(&src).unwrap();
        let out = dir.join("out.mdb");
        let o = edit(
            &src,
            &out,
            &[
                "insert",
                "-t",
                "p2_empty",
                "--set",
                "n=7",
                "--set",
                "s=hello, world",
            ],
        );
        let stdout = ok(&o);
        assert!(
            stdout.starts_with("inserted 1 row") && stdout.contains(s(&out)),
            "{stdout}"
        );
        let (_, rows) = table_rows(&out, "p2_empty");
        assert_eq!(
            rows,
            vec![vec!["7".to_string(), "hello, world".to_string()]]
        );

        // A table with rows: the old rows stay, the new one is added with the
        // columns not set empty.
        let out2 = dir.join("out2.mdb");
        ok(&edit(
            &src,
            &out2,
            &[
                "insert",
                "-t",
                "p2_types",
                "--set",
                "tag=fresh",
                "--set",
                "cInt=42",
            ],
        ));
        let (header, rows) = table_rows(&out2, "p2_types");
        assert_eq!(rows.len(), 4);
        let last = rows.last().unwrap();
        assert_eq!(last[column(&header, "tag")], "fresh");
        assert_eq!(last[column(&header, "cInt")], "42");
        assert_eq!(last[column(&header, "cLong")], "");
        assert_eq!(
            fs::read(&src).unwrap(),
            before,
            "the source is never written"
        );
    });
}

#[test]
fn edit_update_where_matches_export_text() {
    each_fixture!("update", |src, dir| {
        let (header, rows) = table_rows(&src, "p2_types");
        let seed1 = rows
            .iter()
            .find(|r| r[column(&header, "tag")] == "seed1")
            .unwrap()
            .clone();
        // The text export prints for each kind of value is the text --where
        // takes back, including floats, dates, GUIDs and decimals.
        for col in [
            "cSingle", "cDouble", "cCur", "cDate", "cGuid", "cDec", "cText", "cBool",
        ] {
            let want = &seed1[column(&header, col)];
            let out = dir.join(format!("{col}.mdb"));
            let o = edit(
                &src,
                &out,
                &[
                    "update",
                    "-t",
                    "p2_types",
                    "--where",
                    &format!("{col}={want}"),
                    "--where",
                    "tag=seed1",
                    "--set",
                    "cInt=99",
                ],
            );
            let stdout = ok(&o);
            assert!(stdout.starts_with("updated 1 row"), "{col}: {stdout}");
            let (h, after) = table_rows(&out, "p2_types");
            let changed: Vec<&Vec<String>> = after
                .iter()
                .filter(|r| r[column(&h, "cInt")] == "99")
                .collect();
            assert_eq!(changed.len(), 1, "{col}");
            assert_eq!(changed[0][column(&h, "tag")], "seed1", "{col}");
            // Nothing else about the row changed.
            for c in 0..header.len() {
                if header[c] != "cInt" {
                    assert_eq!(changed[0][c], seed1[c], "{col}: column {}", header[c]);
                }
            }
        }
        // Several --where are ANDed: one that does not hold matches nothing.
        let out = dir.join("and.mdb");
        let o = edit(
            &src,
            &out,
            &[
                "update",
                "-t",
                "p2_types",
                "--where",
                "tag=seed1",
                "--where",
                "cInt=5",
                "--set",
                "cLong=1",
            ],
        );
        assert!(failed(&o, 1).contains("0 rows match, expected 1; nothing written"));
        assert!(!out.exists());
    });
}

#[test]
fn edit_delete_expect_mismatch_writes_nothing() {
    each_fixture!("delete", |src, dir| {
        // Two rows have a NULL cInt: the default --expect 1 is a mismatch.
        let out = dir.join("out.mdb");
        let o = edit(
            &src,
            &out,
            &["delete", "-t", "p2_types", "--where", "cInt="],
        );
        let err = failed(&o, 1);
        assert!(
            err.starts_with("jetdb: ") && err.contains("2 rows match, expected 1; nothing written"),
            "{err}"
        );
        assert!(!out.exists(), "nothing is written on a mismatch");
        assert_eq!(
            fs::read_dir(&dir).unwrap().count(),
            0,
            "no temporary file left"
        );

        let o = edit(
            &src,
            &out,
            &[
                "delete", "-t", "p2_types", "--where", "cInt=", "--expect", "3",
            ],
        );
        assert!(failed(&o, 1).contains("2 rows match, expected 3; nothing written"));
        assert!(!out.exists());

        // The right count deletes.
        let o = edit(
            &src,
            &out,
            &[
                "delete", "-t", "p2_types", "--where", "cInt=", "--expect", "2",
            ],
        );
        let stdout = ok(&o);
        assert!(stdout.starts_with("deleted 2 rows"), "{stdout}");
        let (header, rows) = table_rows(&out, "p2_types");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0][column(&header, "tag")], "seed1");
    });
}

#[test]
fn edit_dry_run_writes_nothing_and_runs_gate() {
    each_fixture!("dry_run", |src, dir| {
        let before = fs::read(&src).unwrap();
        let out = dir.join("out.mdb");
        let o = run(&[
            "edit",
            s(&src),
            "-o",
            s(&out),
            "update",
            "-t",
            "p2_types",
            "--where",
            "tag=seed1",
            "--set",
            "cInt=5",
            "--dry-run",
        ]);
        let stdout = ok(&o);
        assert!(stdout.starts_with("would update 1 row"), "{stdout}");
        assert!(!out.exists());
        let o = run(&[
            "edit",
            s(&src),
            "delete",
            "-t",
            "p2_types",
            "--where",
            "tag=seed2",
            "--dry-run",
        ]);
        assert!(ok(&o).starts_with("would delete 1 row"));
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);

        // The dry run ignores -o and --force: an existing OUT is left alone.
        fs::write(&out, b"keep").unwrap();
        let o = run(&[
            "edit",
            s(&src),
            "-o",
            s(&out),
            "delete",
            "-t",
            "p2_types",
            "--where",
            "tag=seed2",
            "--dry-run",
        ]);
        ok(&o);
        assert_eq!(fs::read(&out).unwrap(), b"keep");

        // The operation really runs: what it refuses, a dry run refuses.
        let o = run(&[
            "edit",
            s(&src),
            "update",
            "-t",
            "p2_types",
            "--where",
            "tag=nope",
            "--set",
            "cInt=5",
            "--dry-run",
        ]);
        assert!(failed(&o, 1).contains("0 rows match, expected 1"));
        let o = run(&[
            "edit",
            s(&src),
            "insert",
            "-t",
            "p2_textkey",
            "--set",
            "code=Q100",
            "--dry-run",
        ]);
        // B7: the numeric-keyed p2_keyed is allowed; so is (P3b T6) the
        // text-keyed p2_textkey, whose keys are built now.
        assert!(ok(&o).starts_with("would insert 1 row"));
        // A code outside the proven set (U+3005) still refuses, naming the
        // index, as the real run does.
        let o = run(&[
            "edit",
            s(&src),
            "insert",
            "-t",
            "p2_textkey",
            "--set",
            "code=\u{3005}1",
            "--dry-run",
        ]);
        let err = failed(&o, 1);
        assert!(err.contains("p2_textkey") && err.contains("index"), "{err}");

        // So does the save check: a database that carries a finding in its
        // own table is refused by a dry run as by a save.
        let bad = dir.join("bad.mdb");
        fs::write(&bad, corrupt_row_count(&before, &src, "p2_empty")).unwrap();
        let o = run(&[
            "edit",
            s(&bad),
            "insert",
            "-t",
            "p2_empty",
            "--set",
            "n=1",
            "--dry-run",
        ]);
        let err = failed(&o, 1);
        assert!(
            err.contains("RowCountMismatch") && err.contains("p2_empty"),
            "{err}"
        );
        assert_eq!(fs::read(&src).unwrap(), before);
    });
}

/// `bytes` with the row count of the table definition of `table` made wrong,
/// a finding of the source that no save gets past.
fn corrupt_row_count(bytes: &[u8], path: &Path, table: &str) -> Vec<u8> {
    let mut reader = jetdb::PageReader::open(path).unwrap();
    let page = jetdb::find_table(&jetdb::read_catalog(&mut reader).unwrap(), table)
        .unwrap()
        .table_page as usize
        * 4096;
    let mut bytes = bytes.to_vec();
    bytes[page + 16..page + 20].copy_from_slice(&99u32.to_le_bytes());
    bytes
}

#[test]
fn edit_dry_run_on_insert() {
    each_fixture!("dry_insert", |src, dir| {
        let o = run(&[
            "edit",
            s(&src),
            "insert",
            "-t",
            "p2_empty",
            "--set",
            "n=1",
            "--dry-run",
        ]);
        let stdout = ok(&o);
        assert!(stdout.starts_with("would insert 1 row"), "{stdout}");
        assert!(!stdout.contains('\u{2192}'));
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        // No -o and no --dry-run is a usage error.
        let o = run(&["edit", s(&src), "insert", "-t", "p2_empty", "--set", "n=1"]);
        assert!(failed(&o, 2).contains("--output"));
    });
}

#[test]
fn edit_refuses_existing_out_without_force() {
    each_fixture!("existing", |src, dir| {
        let out = dir.join("out.mdb");
        fs::write(&out, b"precious").unwrap();
        let o = edit(&src, &out, &["insert", "-t", "p2_empty", "--set", "n=1"]);
        let err = failed(&o, 1);
        assert!(err.contains("exists") && err.contains("--force"), "{err}");
        assert_eq!(fs::read(&out).unwrap(), b"precious");

        // --force replaces it.
        let o = edit(
            &src,
            &out,
            &["--force", "insert", "-t", "p2_empty", "--set", "n=1"],
        );
        ok(&o);
        let (_, rows) = table_rows(&out, "p2_empty");
        assert_eq!(rows.len(), 1);
    });
}

#[test]
fn edit_force_onto_input_is_dest_is_source() {
    each_fixture!("force_input", |src, dir| {
        // The input is a copy, so that a failure cannot damage the fixture.
        let copy = dir.join("in.mdb");
        fs::copy(&src, &copy).unwrap();
        let before = fs::read(&copy).unwrap();
        for out in [copy.clone(), dir.join(".").join("in.mdb")] {
            let o = run(&[
                "edit",
                s(&copy),
                "-o",
                s(&out),
                "--force",
                "insert",
                "-t",
                "p2_empty",
                "--set",
                "n=1",
            ]);
            let err = failed(&o, 1);
            assert!(err.contains("is the input file"), "{err}");
            assert_eq!(fs::read(&copy).unwrap(), before);
        }
        // Without --force it refuses as an existing file.
        let o = run(&[
            "edit",
            s(&copy),
            "-o",
            s(&copy),
            "insert",
            "-t",
            "p2_empty",
            "--set",
            "n=1",
        ]);
        failed(&o, 1);
        assert_eq!(fs::read(&copy).unwrap(), before);
        assert_eq!(
            fs::read_dir(&dir).unwrap().count(),
            1,
            "no temporary file left"
        );
    });
}

#[test]
fn edit_null_token_and_empty_string() {
    each_fixture!("null_token", |src, dir| {
        // By default `COL=` is NULL: the export prints it empty, and a row
        // with a NULL s is what --where s= finds (next test).
        let out = dir.join("a.mdb");
        ok(&edit(
            &src,
            &out,
            &["insert", "-t", "p2_empty", "--set", "n=1", "--set", "s="],
        ));
        let (_, rows) = table_rows(&out, "p2_empty");
        assert_eq!(rows, vec![vec!["1".to_string(), String::new()]]);

        // With another token, that token is NULL.
        let out = dir.join("b.mdb");
        ok(&edit(
            &src,
            &out,
            &[
                "--null", "NULL", "insert", "-t", "p2_empty", "--set", "n=2", "--set", "s=NULL",
            ],
        ));
        let (_, rows) = table_rows(&out, "p2_empty");
        assert_eq!(rows, vec![vec!["2".to_string(), String::new()]]);

        // ... and `COL=` is a zero-length string, which p2_empty.s does not
        // allow (AllowZeroLength is off), so it is refused, not stored as NULL.
        let out = dir.join("c.mdb");
        let o = edit(
            &src,
            &out,
            &[
                "--null", "NULL", "insert", "-t", "p2_empty", "--set", "n=3", "--set", "s=",
            ],
        );
        let err = failed(&o, 1);
        assert!(
            err.contains("column s") && err.contains("zero-length"),
            "{err}"
        );
        assert!(!out.exists());

        // A column that is not text has no zero-length string at all.
        let o = edit(
            &src,
            &out,
            &["--null", "NULL", "insert", "-t", "p2_empty", "--set", "n="],
        );
        assert!(failed(&o, 1).contains("column n"));
    });
}

#[test]
fn edit_where_null_token_matches_null_not_empty() {
    each_fixture!("where_null", |src, dir| {
        let step1 = dir.join("step1.mdb");
        ok(&edit(
            &src,
            &step1,
            &["insert", "-t", "p2_empty", "--set", "n=1", "--set", "s="],
        ));
        let step2 = dir.join("step2.mdb");
        ok(&run(&[
            "edit",
            s(&step1),
            "-o",
            s(&step2),
            "insert",
            "-t",
            "p2_empty",
            "--set",
            "n=2",
            "--set",
            "s=abc",
        ]));

        // The null token (default "") finds the NULL row only.
        let out = dir.join("null.mdb");
        let stdout = ok(&edit(
            &step2,
            &out,
            &["delete", "-t", "p2_empty", "--where", "s="],
        ));
        assert!(stdout.starts_with("deleted 1 row"), "{stdout}");
        let (_, left) = table_rows(&out, "p2_empty");
        assert_eq!(left, vec![vec!["2".to_string(), "abc".to_string()]]);

        // With another token, `s=` is the zero-length string, which no row
        // has: it matches the NULL row no more than the "abc" row.
        let out = dir.join("none.mdb");
        let o = edit(
            &step2,
            &out,
            &[
                "--null", "NULL", "delete", "-t", "p2_empty", "--where", "s=", "--expect", "1",
            ],
        );
        assert!(failed(&o, 1).contains("0 rows match, expected 1; nothing written"));
        assert!(!out.exists());

        // The token itself finds the NULL row, `abc` the other.
        let out = dir.join("token.mdb");
        ok(&edit(
            &step2,
            &out,
            &[
                "--null", "NULL", "delete", "-t", "p2_empty", "--where", "s=NULL",
            ],
        ));
        let (_, left) = table_rows(&out, "p2_empty");
        assert_eq!(left[0][0], "2");
        let out = dir.join("abc.mdb");
        ok(&edit(
            &step2,
            &out,
            &["delete", "-t", "p2_empty", "--where", "s=abc"],
        ));
        let (_, left) = table_rows(&out, "p2_empty");
        assert_eq!(left[0][0], "1");
    });
}

#[test]
fn edit_refuses_system_table() {
    each_fixture!("system", |src, dir| {
        let out = dir.join("out.mdb");
        for (table, col) in [
            ("MSysObjects", "Name"),
            ("MSysACEs", "ACM"),
            ("MSysRelationships", "ccolumn"),
        ] {
            // P3b: the keys of MSysObjects encode now; the table stays closed.
            let set = format!("{col}=1");
            let o = edit(&src, &out, &["insert", "-t", table, "--set", &set]);
            let err = failed(&o, 1);
            assert!(err.contains(table) && err.contains("system"), "{err}");
            let o = edit(&src, &out, &["delete", "-t", table, "--where", "Id=1"]);
            let err = failed(&o, 1);
            assert!(err.contains(table) && err.contains("system"), "{err}");
            let o = run(&[
                "edit",
                s(&src),
                "update",
                "-t",
                table,
                "--where",
                "Id=1",
                "--set",
                "Id=2",
                "--dry-run",
            ]);
            assert!(failed(&o, 1).contains("system"));
        }
        assert!(!out.exists());
    });
}

#[test]
fn edit_refusal_message_names_guard() {
    each_fixture!("guard", |src, dir| {
        let out = dir.join("out.mdb");
        // The key column of a text-keyed table (P3b T6: keyable now, so a
        // free code goes through; a code outside the proven set is refused
        // at the call, and the library names the index).
        let o = edit(
            &src,
            &out,
            &[
                "update",
                "-t",
                "p2_textkey",
                "--where",
                "code=K001",
                "--set",
                "code=\u{3005}999",
            ],
        );
        let err = failed(&o, 1);
        assert!(
            err.starts_with("jetdb: ") && err.contains("p2_textkey") && err.contains("index"),
            "{err}"
        );
        assert!(!out.exists());
        ok(&edit(
            &src,
            &out,
            &[
                "update",
                "-t",
                "p2_textkey",
                "--where",
                "code=K001",
                "--set",
                "code=K999",
            ],
        ));
        let (_, rows) = table_rows(&out, "p2_textkey");
        assert!(rows.iter().any(|r| r[0] == "K999") && !rows.iter().any(|r| r[0] == "K001"));
        fs::remove_file(&out).unwrap();
        // A database that carries a finding in the table is refused at the
        // operation, naming the finding.
        let bad = dir.join("bad.mdb");
        fs::write(
            &bad,
            corrupt_row_count(&fs::read(&src).unwrap(), &src, "p2_empty"),
        )
        .unwrap();
        let o = edit(&bad, &out, &["insert", "-t", "p2_empty", "--set", "n=1"]);
        let err = failed(&o, 1);
        assert!(err.starts_with("jetdb: "), "{err}");
        assert!(
            err.contains("RowCountMismatch") && err.contains("p2_empty"),
            "{err}"
        );
        assert!(!out.exists());
    });
}

#[test]
fn edit_usage_errors() {
    each_fixture!("usage", |src, dir| {
        let out = dir.join("out.mdb");
        let n = |extra: &[&str]| {
            let mut a = vec!["insert", "-t", "p2_empty"];
            a.extend_from_slice(extra);
            edit(&src, &out, &a)
        };
        // No `=`: a usage error of the parser.
        let err = failed(&n(&["--set", "n"]), 2);
        assert!(err.contains("COL=VAL"), "{err}");
        let err = failed(
            &edit(&src, &out, &["delete", "-t", "p2_empty", "--where", "n"]),
            2,
        );
        assert!(err.contains("COL=VAL"), "{err}");
        // --expect 0.
        let o = edit(
            &src,
            &out,
            &[
                "delete", "-t", "p2_empty", "--where", "n=1", "--expect", "0",
            ],
        );
        assert!(failed(&o, 2).contains("--expect"));
        // The first `=` splits: the value keeps the rest.
        let o = edit(
            &src,
            &out,
            &["insert", "-t", "p2_empty", "--set", "n=1", "--set", "s=a=b"],
        );
        ok(&o);
        let (_, rows) = table_rows(&out, "p2_empty");
        assert_eq!(rows[0][1], "a=b");
        fs::remove_file(&out).unwrap();
        // No --set / no --where: a typed error, exit 1.
        let err = failed(&n(&[]), 1);
        assert!(err.starts_with("jetdb: ") && err.contains("--set"), "{err}");
        let o = edit(
            &src,
            &out,
            &["update", "-t", "p2_types", "--where", "tag=seed1"],
        );
        assert!(failed(&o, 1).contains("--set"));
        let o = edit(&src, &out, &["update", "-t", "p2_types", "--set", "cInt=1"]);
        assert!(failed(&o, 1).contains("--where"));
        let o = edit(&src, &out, &["delete", "-t", "p2_types"]);
        assert!(failed(&o, 1).contains("--where"));
        // No -o without --dry-run.
        let o = run(&["edit", s(&src), "insert", "-t", "p2_empty", "--set", "n=1"]);
        failed(&o, 2);
        assert!(!out.exists());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
    });
}

#[test]
fn edit_unknown_and_duplicate_column() {
    each_fixture!("columns", |src, dir| {
        let out = dir.join("out.mdb");
        let o = edit(&src, &out, &["insert", "-t", "p2_empty", "--set", "zz=1"]);
        let err = failed(&o, 1);
        assert!(
            err.contains("unknown column 'zz'") && err.contains("p2_empty"),
            "{err}"
        );
        // Names are case-sensitive.
        let o = edit(&src, &out, &["insert", "-t", "p2_empty", "--set", "N=1"]);
        assert!(failed(&o, 1).contains("unknown column 'N'"));
        let o = edit(&src, &out, &["insert", "-t", "P2_EMPTY", "--set", "n=1"]);
        assert!(failed(&o, 1).contains("unknown table 'P2_EMPTY'"));
        let o = edit(
            &src,
            &out,
            &[
                "update", "-t", "p2_types", "--where", "zz=1", "--set", "cInt=1",
            ],
        );
        assert!(failed(&o, 1).contains("unknown column 'zz'"));
        let o = edit(
            &src,
            &out,
            &["insert", "-t", "p2_empty", "--set", "n=1", "--set", "n=2"],
        );
        let err = failed(&o, 1);
        assert!(err.contains("column 'n' is given twice"), "{err}");
        assert!(!out.exists());
    });
}

const KEYED_FIXTURES: [&str; 2] = ["p3-jet4.mdb", "p3-ace14.accdb"];

/// Like `each_fixture!`, over the P3 fixtures (keyed tables).
macro_rules! each_keyed_fixture {
    ($test:expr, |$src:ident, $dir:ident| $body:block) => {
        for name in KEYED_FIXTURES {
            let Some($src) = fixture(name) else {
                eprintln!("SKIP: write fixture not found: {name}");
                continue;
            };
            let $dir = scratch($test, name);
            $body
        }
    };
}

#[test]
fn edit_insert_into_autonumber_table_omits_id() {
    each_keyed_fixture!("autonumber", |src, dir| {
        let (header, before) = table_rows(&src, "k_auto");
        let id = column(&header, "id");
        let counter = before
            .iter()
            .map(|r| r[id].parse::<i64>().unwrap())
            .max()
            .unwrap();
        // `si` is in a Required index, `m` in a unique one: both are given.
        let out = dir.join("out.mdb");
        let o = edit(
            &src,
            &out,
            &[
                "insert", "-t", "k_auto", "--set", "n=500", "--set", "m=99.5", "--set", "si=7",
            ],
        );
        let stdout = ok(&o);
        assert!(stdout.starts_with("inserted 1 row"), "{stdout}");
        let (_, rows) = table_rows(&out, "k_auto");
        assert_eq!(rows.len(), before.len() + 1);
        assert_eq!(&rows[..before.len()], &before[..], "old rows are unchanged");
        let new = rows.last().unwrap();
        assert_eq!(new[id], (counter + 1).to_string());
        assert_eq!(new[column(&header, "n")], "500");
        assert_eq!(new[column(&header, "m")], "99.5000");

        // The counter moved: a second insert, on the output, gets the next number.
        let out2 = dir.join("out2.mdb");
        ok(&edit(
            &out,
            &out2,
            &[
                "insert", "-t", "k_auto", "--set", "n=501", "--set", "m=100.5", "--set", "si=8",
            ],
        ));
        let (_, rows) = table_rows(&out2, "k_auto");
        assert_eq!(rows.last().unwrap()[id], (counter + 2).to_string());

        // A value for the AutoNumber column is refused, nothing written.
        let out3 = dir.join("out3.mdb");
        let o = edit(
            &src,
            &out3,
            &[
                "insert", "-t", "k_auto", "--set", "id=900", "--set", "m=98.5", "--set", "si=7",
            ],
        );
        let err = failed(&o, 1);
        assert!(err.contains("AutoNumber"), "{err}");
        assert!(!out3.exists());
    });
}

#[test]
fn edit_duplicate_key_exits_1_writes_nothing() {
    each_keyed_fixture!("duplicate", |src, dir| {
        let out = dir.join("out.mdb");
        // A unique index: m = 2.5 is held by row 2.
        let o = edit(
            &src,
            &out,
            &[
                "insert", "-t", "k_auto", "--set", "n=500", "--set", "m=2.5", "--set", "si=7",
            ],
        );
        let err = failed(&o, 1);
        assert!(
            err.starts_with("jetdb: ")
                && err.contains("key violation")
                && err.contains("ix_m")
                && err.contains("k_auto"),
            "{err}"
        );
        // A primary key.
        let o = edit(
            &src,
            &out,
            &[
                "insert",
                "-t",
                "k_guid",
                "--set",
                "g={00001EEF-1234-4321-8000-000000002501}",
                "--set",
                "v=99",
            ],
        );
        let err = failed(&o, 1);
        assert!(
            err.contains("key violation") && err.contains("pk_guid"),
            "{err}"
        );
        // A NULL in a Required index column.
        let o = edit(
            &src,
            &out,
            &[
                "insert", "-t", "k_auto", "--set", "n=500", "--set", "m=99.5",
            ],
        );
        let err = failed(&o, 1);
        assert!(
            err.contains("key violation") && err.contains("ix_si") && err.contains("NULL"),
            "{err}"
        );
        // An update into a duplicate.
        let o = edit(
            &src,
            &out,
            &[
                "update", "-t", "k_auto", "--where", "id=3", "--set", "m=2.5",
            ],
        );
        assert!(failed(&o, 1).contains("ix_m"));
        assert!(!out.exists(), "no output file");
        assert_eq!(
            fs::read_dir(&dir).unwrap().count(),
            0,
            "no temporary file left"
        );
    });
}

#[test]
fn edit_delete_on_keyed_table() {
    each_keyed_fixture!("keyed_delete", |src, dir| {
        let (header, before) = table_rows(&src, "k_auto");
        let id = column(&header, "id");
        let out = dir.join("out.mdb");
        let o = edit(&src, &out, &["delete", "-t", "k_auto", "--where", "id=7"]);
        let stdout = ok(&o);
        assert!(stdout.starts_with("deleted 1 row"), "{stdout}");
        let (_, rows) = table_rows(&out, "k_auto");
        assert_eq!(rows.len(), before.len() - 1);
        assert!(rows.iter().all(|r| r[id] != "7"));
        let kept: Vec<&Vec<String>> = before.iter().filter(|r| r[id] != "7").collect();
        assert_eq!(rows.iter().collect::<Vec<_>>(), kept);

        // The output is a database jetdb reads and edits again; the index
        // keys of the deleted row are free.
        let out2 = dir.join("out2.mdb");
        let m7 = &before.iter().find(|r| r[id] == "7").unwrap()[column(&header, "m")];
        ok(&edit(
            &out,
            &out2,
            &[
                "insert",
                "-t",
                "k_auto",
                "--set",
                &format!("m={m7}"),
                "--set",
                "si=7",
            ],
        ));
        let (_, rows) = table_rows(&out2, "k_auto");
        assert_eq!(rows.len(), before.len());
        let o = run(&["schema", s(&out2)]);
        assert!(ok(&o).contains("pk_auto"));
    });
}

#[test]
fn edit_update_key_column() {
    each_keyed_fixture!("key_update", |src, dir| {
        let (header, before) = table_rows(&src, "k_auto");
        let id = column(&header, "id");
        let m = column(&header, "m");
        // `m` is in the unique index ix_m.
        let out = dir.join("out.mdb");
        let o = edit(
            &src,
            &out,
            &[
                "update", "-t", "k_auto", "--where", "id=3", "--set", "m=77.5",
            ],
        );
        let stdout = ok(&o);
        assert!(stdout.starts_with("updated 1 row"), "{stdout}");
        let (_, rows) = table_rows(&out, "k_auto");
        assert_eq!(rows.len(), before.len());
        for (b, a) in before.iter().zip(&rows) {
            if b[id] == "3" {
                assert_eq!(a[m], "77.5000");
                for c in 0..header.len() {
                    if c != m {
                        assert_eq!(a[c], b[c], "column {}", header[c]);
                    }
                }
            } else {
                assert_eq!(a, b);
            }
        }
        // The new key is held: a second row cannot take it.
        let out2 = dir.join("out2.mdb");
        let o = edit(
            &out,
            &out2,
            &[
                "update", "-t", "k_auto", "--where", "id=4", "--set", "m=77.5",
            ],
        );
        assert!(failed(&o, 1).contains("ix_m"));
        // The old key is free.
        ok(&edit(
            &out,
            &out2,
            &[
                "update", "-t", "k_auto", "--where", "id=4", "--set", "m=3.75",
            ],
        ));
    });
}

#[test]
fn edit_text_keyed_table_inserts_and_refuses_unproven_unit() {
    each_fixture!("text_keyed", |src, dir| {
        let out = dir.join("out.mdb");
        // P3b T6: the Text keys of p2_textkey are built, so insert, delete and
        // a key update go through and the output reads back.
        ok(&edit(
            &src,
            &out,
            &["insert", "-t", "p2_textkey", "--set", "code=ZZZ"],
        ));
        let (_, rows) = table_rows(&out, "p2_textkey");
        assert!(rows.iter().any(|r| r[0] == "ZZZ"));
        let before = rows.len();
        // A case twin of a live code is a duplicate key, nothing is written.
        let out2 = dir.join("out2.mdb");
        let o = edit(
            &out,
            &out2,
            &["insert", "-t", "p2_textkey", "--set", "code=zzz"],
        );
        let err = failed(&o, 1);
        assert!(
            err.contains("p2_textkey") && err.contains("already held"),
            "{err}"
        );
        assert!(!out2.exists());
        ok(&edit(
            &out,
            &out2,
            &["delete", "-t", "p2_textkey", "--where", "code=K001"],
        ));
        assert_eq!(table_rows(&out2, "p2_textkey").1.len(), before - 1);
        // The twin that still refuses: a code outside the proven set (U+3005,
        // a context mark, in both collations).
        let out3 = dir.join("out3.mdb");
        let o = edit(
            &src,
            &out3,
            &["insert", "-t", "p2_textkey", "--set", "code=\u{3005}1"],
        );
        let err = failed(&o, 1);
        assert!(
            err.starts_with("jetdb: ") && err.contains("p2_textkey") && err.contains("index"),
            "{err}"
        );
        assert!(!out3.exists());
    });
}
