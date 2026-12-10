//! Output files for the Access VM check (`scripts/vm/verify.ps1`): each is
//! the product of `append_empty_data_page` and `save`, written to
//! `target/vm-p1/`. Run with `--ignored`.

use std::fmt::Write as _;
use std::path::Path;

use sha2::{Digest, Sha256};

use super::WriteSession;

/// `(output, source fixture, table, pages the append must add at least)`.
const CASES: [(&str, &str, &str, u32); 4] = [
    (
        "jet4-append.mdb",
        "V2000/testPromotionV2000.mdb",
        "jobDB1",
        1,
    ),
    (
        "ace-append.accdb",
        "V2010/compIndexTestV2010.accdb",
        "Table1",
        1,
    ),
    (
        "jet4-promote.mdb",
        "V2000/controlPropertyTestV2000.mdb",
        "tblGenExport",
        2,
    ),
    (
        "ace-promote.accdb",
        "V2010/macroGeneratedTestV2010.accdb",
        "tblAudit",
        2,
    ),
];

fn sha256_hex(path: &Path) -> String {
    let bytes = std::fs::read(path).unwrap();
    Sha256::digest(bytes)
        .iter()
        .fold(String::new(), |mut s, b| {
            write!(s, "{b:02x}").unwrap();
            s
        })
}

#[test]
#[ignore = "writes target/vm-p1/ for the VM check"]
fn emit_p1_vm_outputs() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let out = root.join("../../target/vm-p1");
    // Outputs of an earlier run would make `save` without overwrite fail.
    if out.exists() {
        std::fs::remove_dir_all(&out).unwrap();
    }
    std::fs::create_dir_all(&out).unwrap();

    let mut sums = String::new();
    for (name, fixture, table, min_growth) in CASES {
        let src = root.join("../../testdata").join(fixture);
        let dest = out.join(name);
        let mut s = WriteSession::open(&src).unwrap_or_else(|e| panic!("{fixture}: {e}"));
        let n = s.reader.page_count();
        assert_eq!(s.append_empty_data_page(table).unwrap(), n, "{name}");
        let after = s.reader.page_count();
        assert!(after >= n + min_growth, "{name}: {n} -> {after} pages");
        if min_growth > 1 {
            // The owned map was promoted: its bitmap page follows the new page.
            assert_eq!(s.reader.read_page_copy(n + 1).unwrap()[0], 0x05, "{name}");
        }
        s.save(&dest, false)
            .unwrap_or_else(|e| panic!("{name}: {e}"));

        let reopened = WriteSession::open(&dest).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(reopened.reader.page_count(), after, "{name}");
        println!("{name}: {table}, pages {n} -> {after}");

        std::fs::write(out.join(format!("{name}.table.txt")), table).unwrap();
        writeln!(sums, "{}  {name}", sha256_hex(&dest)).unwrap();
        let fixture_name = Path::new(fixture).file_name().unwrap().to_string_lossy();
        writeln!(sums, "{}  {fixture_name}", sha256_hex(&src)).unwrap();
    }
    std::fs::write(out.join("sha256.txt"), sums).unwrap();
}
