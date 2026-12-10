//! Check Access databases with the strict consistency checker.
//!
//! `cargo run -p jetdb --features write --example fsck -- <file>...`
//!
//! Prints every finding, the counts per severity, whether the file may be
//! saved, the lengths of rows 0 and 1 of page 1 and the coverage of the global
//! usage map. Exits non-zero when a file does not open or has an Error finding.

use std::process::ExitCode;

use jetdb::write::{fsck, Severity};
use jetdb::PageReader;

fn main() -> ExitCode {
    let files: Vec<String> = std::env::args().skip(1).collect();
    if files.is_empty() {
        eprintln!("usage: fsck <file>...");
        return ExitCode::from(2);
    }
    let mut failed = false;
    for path in &files {
        println!("== {path}");
        match check(path) {
            Ok(errors) => failed |= errors > 0,
            Err(e) => {
                println!("cannot check: {e}");
                failed = true;
            }
        }
    }
    if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// Print the report of `path`; returns the number of Error findings.
fn check(path: &str) -> Result<usize, Box<dyn std::error::Error>> {
    let mut reader = PageReader::open(path)?;
    let report = fsck(&mut reader)?;
    let mut counts = [0usize; 3];
    for f in &report.findings {
        let i = match f.severity {
            Severity::Error => 0,
            Severity::Warning => 1,
            Severity::Unchecked => 2,
        };
        counts[i] += 1;
        println!(
            "{:?} {:?} object={} page={} {}",
            f.severity,
            f.kind,
            f.object.as_deref().unwrap_or("-"),
            f.page.map_or("-".into(), |p| p.to_string()),
            f.detail
        );
    }
    println!(
        "errors={} warnings={} unchecked={} save_eligible={}",
        counts[0], counts[1], counts[2], report.save_eligible
    );

    let pages = reader.page_count();
    if reader.header().version.is_jet3() {
        println!("page 1 rows and global map: not shown for Jet3; file pages={pages}");
        return Ok(counts[0]);
    }
    let page = reader.read_page_copy(1)?;
    let rows = row_lengths(&page);
    println!(
        "page1 row0 len={} row1 len={}",
        rows.first().map_or("-".into(), |l| l.to_string()),
        rows.get(1).map_or("-".into(), |l| l.to_string())
    );
    // Row 0 of page 1 is the global map `[0][start u32][bitmap]`.
    match global_map(&page) {
        Some((start, covered)) => println!(
            "global map start={start} covers={covered} pages (up to page {}); file pages={pages}",
            start + covered
        ),
        None => println!("global map: row 0 of page 1 is not an inline map; file pages={pages}"),
    }
    Ok(counts[0])
}

/// Byte lengths of the rows of a Jet4/ACE data page, in row order.
fn row_lengths(page: &[u8]) -> Vec<usize> {
    let n = u16::from_le_bytes([page[12], page[13]]) as usize;
    let mut prev = page.len();
    (0..n)
        .map(|i| {
            let start =
                (u16::from_le_bytes([page[14 + 2 * i], page[15 + 2 * i]]) & 0x1FFF) as usize;
            let len = prev.saturating_sub(start);
            prev = prev.min(start);
            len
        })
        .collect()
}

/// `(start page, pages covered)` of the inline global map in row 0.
fn global_map(page: &[u8]) -> Option<(u32, u32)> {
    let end = page.len();
    let start = (u16::from_le_bytes([page[14], page[15]]) & 0x1FFF) as usize;
    let row = page.get(start..end)?;
    if row.len() < 5 || row[0] != 0 {
        return None;
    }
    let first = u32::from_le_bytes([row[1], row[2], row[3], row[4]]);
    Some((first, (row.len() as u32 - 5) * 8))
}
