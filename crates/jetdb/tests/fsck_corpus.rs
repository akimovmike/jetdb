//! fsck over every database of `testdata/` that opens without a password and
//! is Jet4 or ACE, checked against `fsck_baseline.txt` in both directions.
//!
//! Set `FSCK_BLESS=1` to rewrite the baseline from the current findings; the
//! reasons already written for `Error` lines are kept, new ones are marked
//! `TODO` and make the test fail until someone writes the reason.

#![cfg(feature = "write")]

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use jetdb::write::{fsck, Severity};
use jetdb::{JetVersion, PageReader};

const BASELINE: &str = "tests/fsck_baseline.txt";

/// Fewest files each cohort must have, so missing test data fails the test
/// instead of letting it pass on an empty corpus. Run
/// `scripts/fetch-testdata.sh` first.
const FLOORS: [(&str, usize); 4] = [("Jet4", 48), ("ACE12", 30), ("ACE14", 23), ("ACE16/17", 2)];

/// Files the corpus must actually open, whatever else is skipped.
const REQUIRED: [&str; 5] = [
    "V2003/testV2003.mdb",
    "V2000/testV2000.mdb",
    "V2000/test2V2000.mdb",
    "V2007/test2V2007.accdb",
    "V2000/testRefGlobalV2000.mdb",
];

fn testdata() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata")
}

fn collect(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .expect("read testdata")
        .map(|e| e.expect("dir entry").path())
        .collect();
    entries.sort();
    for p in entries {
        if p.is_dir() {
            collect(&p, out);
        } else if matches!(
            p.extension().and_then(|e| e.to_str()),
            Some("mdb" | "accdb")
        ) {
            out.push(p);
        }
    }
}

fn cohort(v: JetVersion) -> Option<&'static str> {
    match v {
        JetVersion::Jet4 => Some("Jet4"),
        JetVersion::Ace12 => Some("ACE12"),
        JetVersion::Ace14 => Some("ACE14"),
        JetVersion::Ace15 | JetVersion::Ace16 | JetVersion::Ace17 => Some("ACE16/17"),
        _ => None,
    }
}

fn severity_name(s: Severity) -> &'static str {
    match s {
        Severity::Error => "Error",
        Severity::Warning => "Warning",
        Severity::Unchecked => "Unchecked",
    }
}

fn read_baseline() -> BTreeMap<String, Option<String>> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(BASELINE);
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let mut out = BTreeMap::new();
    for line in text.lines() {
        if line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        let fields: Vec<&str> = line.split('\t').collect();
        assert!(
            fields.len() == 5 || fields.len() == 6,
            "baseline line needs 5 tab-separated fields and an optional # reason: {line:?}"
        );
        let key = fields[..5].join("\t");
        let reason = fields
            .get(5)
            .map(|r| r.trim_start_matches('#').trim().to_string());
        out.insert(key, reason);
    }
    out
}

#[test]
fn fsck_matches_baseline() {
    let root = testdata();
    let mut files = Vec::new();
    collect(&root, &mut files);

    let mut produced: BTreeSet<String> = BTreeSet::new();
    let mut cohorts: BTreeMap<&str, usize> = BTreeMap::new();
    let mut by_kind: BTreeMap<String, usize> = BTreeMap::new();
    let mut skipped = Vec::new();
    let mut opened: BTreeSet<String> = BTreeSet::new();
    let mut dump = String::new();
    let mut coverage: BTreeMap<&str, [u64; 7]> = BTreeMap::new();
    let mut unchecked_indexes: BTreeMap<(String, String), usize> = BTreeMap::new();
    for path in &files {
        let rel = path
            .strip_prefix(&root)
            .expect("under testdata")
            .to_string_lossy()
            .replace('\\', "/");
        let mut reader = match PageReader::open(path) {
            Ok(r) => r,
            Err(e) => {
                skipped.push(format!("{rel}: {e}"));
                continue;
            }
        };
        let Some(name) = cohort(reader.header().version) else {
            skipped.push(format!("{rel}: not Jet4 or ACE"));
            continue;
        };
        *cohorts.entry(name).or_default() += 1;
        opened.insert(rel.clone());
        let report = fsck(&mut reader).unwrap_or_else(|e| panic!("{rel}: fsck failed: {e}"));
        let st = &report.stats;
        let c = coverage.entry(name).or_default();
        for (slot, n) in c.iter_mut().zip([
            u64::from(st.indexes),
            u64::from(st.indexes_walked),
            u64::from(st.indexes_key_checked),
            u64::from(st.indexes_verified_empty),
            st.index_entries,
            st.index_entries_key_checked,
            1,
        ]) {
            *slot += n;
        }
        for f in &report.findings {
            if f.severity == Severity::Unchecked && format!("{:?}", f.kind).starts_with("Index") {
                // The reason is the part of the detail after "index N: ".
                let reason = f.detail.split_once(": ").map_or(&f.detail[..], |x| x.1);
                let reason = if reason.starts_with("the index ignores nulls") {
                    "cardinality of an index that ignores nulls".to_string()
                } else if reason.starts_with("keys are not checked") {
                    reason.to_string()
                } else {
                    reason
                        .split(|c: char| c.is_ascii_digit())
                        .next()
                        .unwrap_or("")
                        .to_string()
                };
                *unchecked_indexes
                    .entry((name.to_string(), format!("{:?}: {reason}", f.kind)))
                    .or_default() += 1;
            }
            let sev = severity_name(f.severity);
            *by_kind.entry(format!("{sev} {:?}", f.kind)).or_default() += 1;
            writeln!(
                dump,
                "{rel}\t{sev}\t{:?}\t{}\t{:?}\t{}",
                f.kind,
                f.object.as_deref().unwrap_or("-"),
                f.page,
                f.detail
            )
            .unwrap();
            produced.insert(format!(
                "{rel}\t{sev}\t{:?}\t{}\t{}",
                f.kind,
                f.object.as_deref().unwrap_or("-"),
                f.page.map_or("-".to_string(), |p| p.to_string()),
            ));
        }
    }

    if let Some(path) = std::env::var_os("FSCK_DUMP") {
        std::fs::write(path, dump).expect("write dump");
    }
    println!("fsck corpus: {cohorts:?}, skipped {}", skipped.len());
    for s in &skipped {
        println!("  skipped {s}");
    }
    println!("  index coverage per cohort: indexes, walked, keys compared, verified empty, entries, entries compared, files");
    for (name, c) in &coverage {
        println!("    {name}: {c:?}");
    }
    println!("  unchecked index findings per cohort:");
    for ((cohort, what), n) in &unchecked_indexes {
        println!("    {cohort:9} {n:5} {what}");
    }
    for (k, n) in &by_kind {
        println!("  {n:6} {k}");
    }

    let baseline = read_baseline();
    if std::env::var_os("FSCK_BLESS").is_some() {
        let mut text = String::from(
            "# file<TAB>severity<TAB>kind<TAB>object<TAB>page[<TAB># reason]\n\
             # Every Error line needs a reason; regenerate with FSCK_BLESS=1.\n",
        );
        for line in &produced {
            let reason = baseline.get(line).cloned().flatten();
            let is_error = line.split('\t').nth(1) == Some("Error");
            match (reason, is_error) {
                (Some(r), _) => writeln!(text, "{line}\t# {r}").unwrap(),
                (None, true) => writeln!(text, "{line}\t# TODO reason").unwrap(),
                (None, false) => writeln!(text, "{line}").unwrap(),
            }
        }
        std::fs::write(Path::new(env!("CARGO_MANIFEST_DIR")).join(BASELINE), text)
            .expect("write baseline");
    }

    for file in REQUIRED {
        assert!(
            opened.contains(file),
            "required corpus file {file} was not opened"
        );
    }
    for (name, floor) in FLOORS {
        let n = cohorts.get(name).copied().unwrap_or(0);
        assert!(
            n >= floor,
            "cohort {name} has {n} files, expected at least {floor}"
        );
    }
    let baseline = if std::env::var_os("FSCK_BLESS").is_some() {
        read_baseline()
    } else {
        baseline
    };
    let new: Vec<&String> = produced
        .iter()
        .filter(|l| !baseline.contains_key(*l))
        .collect();
    let gone: Vec<&String> = baseline.keys().filter(|l| !produced.contains(*l)).collect();
    let unexplained: Vec<&String> = baseline
        .iter()
        .filter(|(line, reason)| {
            line.split('\t').nth(1) == Some("Error")
                && reason
                    .as_deref()
                    .is_none_or(|r| r.is_empty() || r.starts_with("TODO"))
        })
        .map(|(line, _)| line)
        .collect();
    let mut msg = String::new();
    for (title, lines) in [
        ("findings not in the baseline", &new),
        ("baseline lines no longer produced", &gone),
        ("Error baseline lines without a reason", &unexplained),
    ] {
        if !lines.is_empty() {
            writeln!(msg, "{title} ({}):", lines.len()).unwrap();
            for l in lines.iter().take(60) {
                writeln!(msg, "  {l}").unwrap();
            }
        }
    }
    assert!(msg.is_empty(), "{msg}");
}
