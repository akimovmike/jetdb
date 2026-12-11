//! Teeth for the save path: what the gate lets through, byte-identity of an
//! untouched save, and the publish protocol of `save` on real files.

use std::collections::BTreeSet;
#[cfg(any(unix, windows))]
use std::path::PathBuf;

use super::super::tests::load;
use super::super::{FindingKind, WriteError};
use super::tests::corpus;
use super::{serialize, WriteSession};

fn open(name: &str) -> WriteSession {
    WriteSession::from_bytes(load(name)).unwrap_or_else(|e| panic!("{name}: {e}"))
}

fn save_bytes(s: &mut WriteSession) -> Result<Vec<u8>, WriteError> {
    let mut out = Vec::new();
    s.save_to(&mut out)?;
    Ok(out)
}

fn refused(r: Result<Vec<u8>, WriteError>) -> Vec<super::super::Finding> {
    match r {
        Err(WriteError::Refused(f)) => f,
        Err(e) => panic!("expected Refused, got {e}"),
        Ok(_) => panic!("expected Refused, got output"),
    }
}

/// A copy of page `p` put in the overlay the way a write that skips the
/// undo log and the scope would.
fn raw_touch(s: &mut WriteSession, p: u32) {
    let bytes = s.reader.read_page_copy(p).unwrap();
    s.reader.raw_overlay_insert(p, bytes);
}

// -- the gate through save_to ------------------------------------------------

/// A write that skips the bookkeeping must still taint what it touches:
/// `touched` is every overlay key, not an undo or allocator list.
#[test]
fn save_refuses_raw_overlay_write_without_bookkeeping() {
    // (a) Table1 carries an inherited RowCountMismatch; one of its data pages
    // is rewritten with identical bytes.
    let mut s = open("V2010/calcFieldTestV2010.accdb");
    let inherited = s
        .source_report
        .findings
        .iter()
        .find(|f| f.kind == FindingKind::RowCountMismatch && f.object.as_deref() == Some("Table1"))
        .expect("Table1 has no RowCountMismatch")
        .clone();
    assert!(save_bytes(&mut s).is_ok());
    let page = s.source_report.object_pages["Table1"]
        .iter()
        .copied()
        .find(|&p| s.reader.read_page(p).unwrap()[0] == 0x01)
        .expect("Table1 has no data page");
    raw_touch(&mut s, page);
    assert!(s.reader.dirty_pages().contains(&page));
    assert!(refused(save_bytes(&mut s)).contains(&inherited));

    // (b) The single leaked page of testOleV2007.
    let mut s = open("V2007/testOleV2007.accdb");
    let leaks: Vec<_> = s
        .source_report
        .findings
        .iter()
        .filter(|f| f.kind == FindingKind::PageLeak)
        .cloned()
        .collect();
    assert_eq!(leaks.len(), 1, "{leaks:#?}");
    assert!(save_bytes(&mut s).is_ok());
    raw_touch(&mut s, leaks[0].page.unwrap());
    assert_eq!(refused(save_bytes(&mut s)), leaks);
}

#[test]
fn untouched_save_is_byte_identical() {
    const LEAK_FILES: [&str; 6] = [
        "testV2000.mdb",
        "testV2003.mdb",
        "controlPropertyTestV2007.accdb",
        "calcFieldTestV2010.accdb",
        "odbcLinkerTestV2007.accdb",
        "testOleV2007.accdb",
    ];
    let mut files = Vec::new();
    corpus(
        &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata"),
        &mut files,
    );
    let mut saved = BTreeSet::new();
    for path in files {
        let bytes = std::fs::read(&path).unwrap();
        let Ok(mut s) = WriteSession::from_bytes(bytes.clone()) else {
            continue;
        };
        let out = save_bytes(&mut s).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        assert!(
            out == bytes,
            "{}: output differs from the source",
            path.display()
        );
        saved.insert(path.file_name().unwrap().to_str().unwrap().to_string());
    }
    for name in LEAK_FILES {
        assert!(saved.contains(name), "{name} is not among the saved files");
    }
    assert!(saved.len() >= 95, "only {} savable files", saved.len());
}

#[test]
fn save_output_report_matches_reopened_bytes() {
    use super::super::fsck::gate;
    for (file, append) in [
        ("V2003/testV2003.mdb", None),
        ("V2000/testPromotionV2000.mdb", Some("jobDB1")),
        ("V2007/testV2007.accdb", Some("Table3")),
    ] {
        let mut s = open(file);
        if let Some(table) = append {
            s.append_empty_data_page(table).unwrap();
        }
        let out = save_bytes(&mut s).unwrap();
        assert!(out == serialize(&mut s.reader, 0).unwrap(), "{file}");
        let report = super::super::fsck(&mut super::super::tests::reader(out)).unwrap();
        let dirty = s.reader.dirty_pages();
        assert!(
            gate(&report, &s.source_report, &dirty, &BTreeSet::new()).is_ok(),
            "{file}"
        );
        if append.is_none() {
            assert_eq!(report.findings, s.source_report.findings, "{file}");
        }
    }
}

#[test]
fn save_after_append_passes_gate() {
    let mut s = open("V2000/testPromotionV2000.mdb");
    let pages = s.reader.page_count();
    let n = s.append_empty_data_page("jobDB1").unwrap();
    let out = save_bytes(&mut s).unwrap();
    assert_eq!(out.len(), (pages as usize + 1) * 4096);
    let mut again = WriteSession::from_bytes(out).unwrap();
    assert_eq!(again.reader.page_count(), n + 1);
    // Clean on reopening: no finding the source did not have.
    let report = super::super::fsck(&mut again.reader).unwrap();
    assert!(report
        .findings
        .iter()
        .all(|f| s.source_report.findings.contains(f)));
}

#[test]
fn save_refused_while_scope_open() {
    let mut s = open("V2003/testV2003.mdb");
    s.reader.begin();
    assert!(matches!(
        save_bytes(&mut s),
        Err(WriteError::Unsupported(_))
    ));
    #[cfg(any(unix, windows))]
    {
        let dir = tmp_dir("scope");
        let dest = dir.join("out.mdb");
        assert!(matches!(
            s.save(&dest, false),
            Err(WriteError::Unsupported(_))
        ));
        assert!(!dest.exists());
        assert_eq!(leftovers(&dir), Vec::<String>::new());
        std::fs::remove_dir_all(&dir).unwrap();
    }
    s.reader.rollback();
    assert!(save_bytes(&mut s).is_ok());
}

// -- save on real files ------------------------------------------------------

#[cfg(any(unix, windows))]
fn tmp_dir(name: &str) -> PathBuf {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/tmp")
        .join(format!("save-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Names of the temporary files left in `dir`.
#[cfg(any(unix, windows))]
fn leftovers(dir: &std::path::Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".jetdb-tmp"))
        .collect()
}

/// A session opened from a copy of `fixture` at `dir/name`.
#[cfg(any(unix, windows))]
fn open_at(dir: &std::path::Path, name: &str, fixture: &str) -> (WriteSession, PathBuf) {
    let path = dir.join(name);
    std::fs::write(&path, load(fixture)).unwrap();
    (WriteSession::open(&path).unwrap(), path)
}

#[cfg(any(unix, windows))]
const CLEAN: &str = "V2000/testPromotionV2000.mdb";

#[cfg(any(unix, windows))]
#[test]
fn save_refuses_existing_dest() {
    let dir = tmp_dir("exists");
    let (mut s, _) = open_at(&dir, "a.mdb", CLEAN);
    let dest = dir.join("b.mdb");
    std::fs::write(&dest, b"mine").unwrap();
    assert!(matches!(s.save(&dest, false), Err(WriteError::DestExists)));
    assert_eq!(std::fs::read(&dest).unwrap(), b"mine");
    assert_eq!(leftovers(&dir), Vec::<String>::new());
    // A fresh name works, and publishes the checked bytes.
    let fresh = dir.join("c.mdb");
    s.save(&fresh, false).unwrap();
    assert!(std::fs::read(&fresh).unwrap() == load(CLEAN));
    assert_eq!(leftovers(&dir), Vec::<String>::new());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[cfg(any(unix, windows))]
#[test]
fn save_overwrite_replaces() {
    let dir = tmp_dir("overwrite");
    let (mut s, source) = open_at(&dir, "a.mdb", CLEAN);
    s.append_empty_data_page("jobDB1").unwrap();
    let dest = dir.join("b.mdb");
    std::fs::write(&dest, b"old").unwrap();
    s.save(&dest, true).unwrap();
    let out = std::fs::read(&dest).unwrap();
    assert!(out == serialize(&mut s.reader, 0).unwrap());
    assert_eq!(out.len(), load(CLEAN).len() + 4096);
    assert!(std::fs::read(&source).unwrap() == load(CLEAN));
    assert_eq!(leftovers(&dir), Vec::<String>::new());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[cfg(any(unix, windows))]
#[test]
fn save_refuses_dest_alias_of_source() {
    let dir = tmp_dir("alias");
    let (mut s, source) = open_at(&dir, "a.mdb", CLEAN);
    let mut aliases = vec![source.clone()];
    #[cfg(unix)]
    {
        let (link, hard) = (dir.join("link.mdb"), dir.join("hard.mdb"));
        std::os::unix::fs::symlink(&source, &link).unwrap();
        std::fs::hard_link(&source, &hard).unwrap();
        aliases.extend([link, hard]);
    }
    for alias in &aliases {
        assert!(
            matches!(s.save(alias, true), Err(WriteError::DestIsSource)),
            "{}",
            alias.display()
        );
        // Without overwrite the no-replace publish refuses any existing name.
        assert!(
            matches!(s.save(alias, false), Err(WriteError::DestExists)),
            "{}",
            alias.display()
        );
    }
    assert!(std::fs::read(&source).unwrap() == load(CLEAN));
    assert_eq!(leftovers(&dir), Vec::<String>::new());
    // The source is gone: its path is still the source, though it does not exist.
    std::fs::remove_file(&source).unwrap();
    assert!(matches!(
        s.save(&source, true),
        Err(WriteError::DestIsSource)
    ));
    assert!(!source.exists());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[cfg(any(unix, windows))]
#[test]
fn save_refuses_dest_lock_file() {
    let dir = tmp_dir("lock");
    let (mut s, _) = open_at(&dir, "a.mdb", CLEAN);
    for (dest, lock) in [("o.mdb", "o.ldb"), ("o.accdb", "o.laccdb")] {
        let (dest, lock) = (dir.join(dest), dir.join(lock));
        std::fs::write(&lock, b"").unwrap();
        for overwrite in [false, true] {
            match s.save(&dest, overwrite) {
                Err(WriteError::Locked(p)) => assert_eq!(p, lock),
                _ => panic!("{}: expected Locked", dest.display()),
            }
            assert!(!dest.exists());
        }
        std::fs::remove_file(&lock).unwrap();
        s.save(&dest, false).unwrap();
    }
    assert_eq!(leftovers(&dir), Vec::<String>::new());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[cfg(unix)]
#[test]
fn save_preserves_source_mode() {
    use std::os::unix::fs::PermissionsExt;
    let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    let set = |p: &std::path::Path, m| {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap()
    };
    let dir = tmp_dir("mode");
    let path = dir.join("a.mdb");
    std::fs::write(&path, load(CLEAN)).unwrap();
    set(&path, 0o600);
    let mut s = WriteSession::open(&path).unwrap();
    let fresh = dir.join("b.mdb");
    s.save(&fresh, false).unwrap();
    assert_eq!(mode(&fresh), 0o600);
    // A replaced file keeps its own mode, not the source's.
    let dest = dir.join("c.mdb");
    std::fs::write(&dest, b"old").unwrap();
    set(&dest, 0o640);
    s.save(&dest, true).unwrap();
    assert_eq!(mode(&dest), 0o640);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[cfg(any(unix, windows))]
#[test]
fn save_failure_leaves_no_tmp_and_session_usable() {
    let dir = tmp_dir("failure");
    let (mut s, _) = open_at(&dir, "a.mdb", CLEAN);
    // The rename onto a directory fails after the temporary file exists.
    let target = dir.join("target.mdb");
    std::fs::create_dir(&target).unwrap();
    assert!(matches!(s.save(&target, true), Err(WriteError::Io(_))));
    assert!(target.is_dir());
    assert_eq!(leftovers(&dir), Vec::<String>::new());
    assert!(matches!(
        s.save(&target, false),
        Err(WriteError::DestExists)
    ));
    assert_eq!(leftovers(&dir), Vec::<String>::new());
    // The session is unchanged and saves to a good path.
    s.append_empty_data_page("jobDB1").unwrap();
    let good = dir.join("good.mdb");
    s.save(&good, false).unwrap();
    assert!(std::fs::read(&good).unwrap() == serialize(&mut s.reader, 0).unwrap());
    assert_eq!(leftovers(&dir), Vec::<String>::new());
    std::fs::remove_dir_all(&dir).unwrap();
}
