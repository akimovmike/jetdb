//! The proven set: the generator of `collate/proven.rs`, the checks
//! that every encoder parameter is bounded at the one chokepoint, the prefix
//! detector (F6) and the truncation comparison (X8, F21).

use std::collections::{BTreeMap, BTreeSet};
use std::io::Cursor;
use std::path::{Path, PathBuf};

use super::super::btree;
use super::super::collate::{self, proven, Code, Param};
use super::super::pages::{Pages, PAGE_SIZE};
use super::super::rows;
use super::super::tests::run_all;
use super::super::{FindingKind, Severity};
use super::tests_text_keys::{
    all_files_scan, coll_name, corpus_scan, fixture_scan, for_each_table_of, p3b_fixture_paths,
    pidx, scratch_dir, skip_if_missing, truncate_entry, Evidence, Obs, ALL_PARAMS,
};
use super::*;
use crate::file::PageReader;
use crate::format::JetVersion;

const BEGIN: &str = "// BEGIN GENERATED";
const END: &str = "// END GENERATED";
const COLLS: [Collation; 2] = [Collation::GenLegacy, Collation::General];

// ---- deriving the limits ----

/// A derived limit.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Derived {
    Set(Vec<(u32, u32)>),
    Max(u32),
}

/// The smallest value `p` can take.
fn start_of(p: Param) -> u32 {
    match p {
        Param::Unit | Param::IOffset | Param::ExtraLen | Param::PCase | Param::UPos => 0,
        Param::Sections => 0,
        Param::Positions | Param::Truncated => 0,
        Param::UCount | Param::ZRun | Param::Composite => 1,
        // flag + END_TEXT + closing 0x00
        Param::EntryLen => 3,
    }
}

fn is_max_kind(p: Param) -> bool {
    !matches!(
        p,
        Param::Unit | Param::Sections | Param::PCase | Param::Truncated
    )
}

fn ranges(vals: impl Iterator<Item = u32>) -> Vec<(u32, u32)> {
    let mut out: Vec<(u32, u32)> = Vec::new();
    for v in vals {
        match out.last_mut() {
            Some(last) if last.1 + 1 == v => last.1 = v,
            _ => out.push((v, v)),
        }
    }
    out
}

/// The limits of one collation from what matching keys reported.
fn derive(obs: &Obs, alone_mismatch: &BTreeSet<u32>) -> (Vec<(Param, Derived)>, Vec<String>) {
    let mut notes = Vec::new();
    let mut out = Vec::new();
    for p in ALL_PARAMS {
        let seen = obs.values(p);
        let d = match p {
            Param::Unit => {
                let ok = (0..=0xFFFFu32).filter(|&u| {
                    obs.unit_ex.get(u as usize).copied().unwrap_or(false)
                        && obs.unit_tail.get(u as usize).copied().unwrap_or(false)
                        && !alone_mismatch.contains(&u)
                });
                Derived::Set(ranges(ok))
            }
            Param::PCase => Derived::Set(ranges(seen.iter().copied().filter(|&v| v != 3))),
            Param::Sections | Param::Truncated => Derived::Set(ranges(seen.iter().copied())),
            _ => {
                let start = start_of(p);
                let mut max: Option<u32> = None;
                let mut next = start;
                for &v in &seen {
                    if v == next {
                        max = Some(v);
                        next += 1;
                    }
                }
                let beyond: Vec<u32> = seen.iter().copied().filter(|&v| v > next).collect();
                if !beyond.is_empty() {
                    notes.push(format!(
                        "{p:?}: limit {max:?} (every value from {start}); first gap {next}; seen \
                         beyond the gap: {:?}",
                        ranges(beyond.iter().copied())
                    ));
                }
                match max {
                    Some(m) => Derived::Max(m),
                    None => Derived::Set(Vec::new()),
                }
            }
        };
        out.push((p, d));
    }
    (out, notes)
}

fn render_set(r: &[(u32, u32)]) -> String {
    if r.is_empty() {
        return "&[]".to_string();
    }
    format!(
        "&[{}]",
        r.iter()
            .map(|(a, b)| format!("({a}, {b})"))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

fn render(limits: &[(&str, Vec<(Param, Derived)>)], keys: &BTreeMap<&str, u64>) -> String {
    let mut s = String::new();
    s += "// Inputs: the Access-written text indexes of the save-eligible corpus (testdata/, the\n";
    s += "// files `tests_rows::eligible` accepts) and of the fixtures p3b-jet4.mdb, p3b-ace12.accdb\n";
    s += "// and p3b-ace14.accdb (crates/jetdb/tests/write-fixtures/), ascending and descending.\n";
    s +=
        "// Unit: seen in a matching key before an offset-dependent item and in one without, and\n";
    s += "// never alone (or leading a t_pair row) in a differing key. Matching keys per collation: ";
    s += &keys
        .iter()
        .map(|(k, v)| format!("{k} {v}"))
        .collect::<Vec<_>>()
        .join(", ");
    s += ".\n";
    for (coll, name, doc) in [
        ("GenLegacy", "GEN_LEGACY", "General legacy (1033 / 0 / v0)."),
        ("General", "GENERAL", "General (1033 / 0 / v1)."),
    ] {
        let l = &limits
            .iter()
            .find(|(c, _)| *c == coll)
            .expect("collation")
            .1;
        s += &format!("/// {doc}\n#[rustfmt::skip]\nconst {name}: Limits = &[\n");
        for (p, d) in l {
            let lim = match d {
                Derived::Set(r) => format!("Limit::Set({})", render_set(r)),
                Derived::Max(m) => format!("Limit::Max({m})"),
            };
            s += &format!("    (Param::{p:?}, {lim}),\n");
        }
        s += "];\n";
    }
    s
}

fn region(text: &str) -> &str {
    let a = text.find(BEGIN).expect("BEGIN GENERATED") + BEGIN.len() + 1;
    let b = text.find(END).expect("END GENERATED");
    &text[a..b]
}

const COMMITTED: &str = include_str!("collate/proven.rs");

fn evidence() -> Evidence {
    let mut ev = Evidence::default();
    ev.merge(&corpus_scan().ev);
    if p3b_fixture_paths().len() == 3 {
        ev.merge(&fixture_scan().ev);
    }
    ev
}

type DerivedAll = (Vec<(&'static str, Vec<(Param, Derived)>)>, Vec<String>);

fn derive_all(ev: &Evidence) -> DerivedAll {
    let empty = BTreeSet::new();
    let mut out = Vec::new();
    let mut notes = Vec::new();
    for c in COLLS {
        let name = coll_name(c);
        let obs = ev.matched.get(name).expect("evidence for the collation");
        let (mut l, n) = derive(obs, ev.mismatch_units.get(name).unwrap_or(&empty));
        notes.extend(n.into_iter().map(|x| format!("{name}: {x}")));
        if c == Collation::GenLegacy {
            // Access 2010 moves positions by sort element in General legacy too,
            // but the corpus entry of testUnicodeCompV2003.mdb (U+0001..U+00FF,
            // not written by Access 2010: 685 bytes, untruncated) moves them by
            // one per unit, as Jackcess does. Both engines write this sort
            // order, so a value is proven only where the two counts put every
            // extra and unprintable code at the same place.
            // The same entry is 685 bytes and stored whole: its writer does
            // not cut long entries (F21), so neither is truncation proven.
            for (p, d) in &mut l {
                if *p == Param::Positions {
                    *d = Derived::Max(0);
                }
                if *p == Param::Truncated {
                    *d = Derived::Set(vec![(0, 0)]);
                }
            }
            notes.push(format!(
                "{name}: Positions cut to 0 (two writers disagree above 0), Truncated to 0 \
                 (one of them stores entries over 510 bytes whole)"
            ));
        }
        out.push((name, l));
    }
    (out, notes)
}

fn print_limits(limits: &[(&str, Vec<(Param, Derived)>)]) {
    for (c, l) in limits {
        println!("proven set, {c}:");
        for (p, d) in l {
            match d {
                Derived::Max(m) => println!("  {p:?}: max {m} (every value from {})", start_of(*p)),
                Derived::Set(r) if *p == Param::Unit => {
                    let n: u32 = r.iter().map(|(a, b)| b - a + 1).sum();
                    println!("  {p:?}: set of {n} units in {} ranges", r.len());
                }
                Derived::Set(r) => println!("  {p:?}: set {}", render_set(r)),
            }
        }
    }
}

#[test]
fn proven_set_regenerates_from_fixtures() {
    if p3b_fixture_paths().len() < 3 {
        eprintln!(
            "SKIP: P3b fixtures not found: the proven set could not be regenerated, the \
             committed collate/proven.rs is not checked"
        );
        return;
    }
    let ev = evidence();
    let (limits, notes) = derive_all(&ev);
    print_limits(&limits);
    println!("gaps that cut a limit short:");
    for n in &notes {
        println!("  {n}");
    }
    // Removed units, listed.
    for c in COLLS {
        let name = coll_name(c);
        let alone = ev.mismatch_units.get(name).cloned().unwrap_or_default();
        let multi = ev
            .mismatch_units_multi
            .get(name)
            .cloned()
            .unwrap_or_default();
        let obs = &ev.matched[name];
        let in_set = |u: u32| {
            obs.unit_ex.get(u as usize).copied().unwrap_or(false)
                && obs.unit_tail.get(u as usize).copied().unwrap_or(false)
                && !alone.contains(&u)
        };
        let removed_multi: Vec<u32> = multi.iter().copied().filter(|&u| !in_set(u)).collect();
        println!(
            "{name}: units removed after a one-unit key differed from Access ({}): {}",
            alone.len(),
            alone
                .iter()
                .map(|u| format!("{u:04X}"))
                .collect::<Vec<_>>()
                .join(" ")
        );
        println!(
            "{name}: units of longer differing keys ({}), of which outside the set ({}): {}",
            multi.len(),
            removed_multi.len(),
            removed_multi
                .iter()
                .take(80)
                .map(|u| format!("{u:04X}"))
                .collect::<Vec<_>>()
                .join(" ")
        );
        let seen = obs.values(Param::Unit).len();
        let kept = if let Some((_, Derived::Set(r))) = limits
            .iter()
            .find(|(c, _)| *c == name)
            .and_then(|(_, l)| l.iter().find(|(p, _)| *p == Param::Unit))
        {
            r.iter().map(|(a, b)| b - a + 1).sum::<u32>()
        } else {
            0
        };
        println!("{name}: units in a matching key {seen}, in the proven set {kept}");
    }
    let keys: BTreeMap<&str, u64> = ev.matched.iter().map(|(k, v)| (*k, v.keys)).collect();
    let text = render(&limits, &keys);
    if std::env::var_os("PROVEN_BLESS").is_some() {
        let old = COMMITTED;
        let a = old.find(BEGIN).expect("BEGIN") + BEGIN.len() + 1;
        let b = old.find(END).expect("END");
        let new = format!("{}{}{}", &old[..a], text, &old[b..]);
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/write/collate/proven.rs");
        std::fs::write(&path, new).expect("write proven.rs");
        println!("PROVEN_BLESS: rewrote {}", path.display());
        return;
    }
    assert_eq!(
        region(COMMITTED),
        text,
        "collate/proven.rs is not what the fixtures give; rerun with PROVEN_BLESS=1"
    );
}

// ---- every parameter has a limit ----

#[test]
fn every_encoder_parameter_has_a_limit() {
    for (i, p) in ALL_PARAMS.iter().enumerate() {
        assert_eq!(pidx(*p), i);
    }
    let have_evidence = p3b_fixture_paths().len() == 3;
    for c in COLLS {
        let limits = proven::limits_of(c);
        for p in ALL_PARAMS {
            let n = limits.iter().filter(|(q, _)| *q == p).count();
            assert_eq!(n, 1, "{c:?} {p:?}: {n} limits");
            let (_, lim) = limits.iter().find(|(q, _)| *q == p).expect("limit");
            let empty = matches!(lim, proven::Limit::Set(r) if r.is_empty());
            if empty {
                println!("every_encoder_parameter_has_a_limit: {c:?} {p:?} has an empty set");
            }
            if empty && have_evidence {
                let reported = evidence()
                    .matched
                    .get(coll_name(c))
                    .is_some_and(|o| !o.values(p).is_empty());
                assert!(
                    !reported,
                    "{c:?} {p:?}: empty set but a matching key reported it"
                );
            }
            if is_max_kind(p) {
                assert!(
                    matches!(lim, proven::Limit::Max(_) | proven::Limit::Set(_)),
                    "{c:?} {p:?}"
                );
            }
        }
    }
    // PCase 3 is never admitted (F6).
    for c in COLLS {
        assert!(proven::production(|| proven::admit(c, Param::PCase, 3)).is_err());
    }
}

// ---- the source scan ----

const ENCODE_SRC: &str = include_str!("collate/encode.rs");
const KEYS_SRC: &str = include_str!("keys.rs");

/// `(line pattern, parameter, window in lines)`: every code line of the
/// source holding the pattern must have a `report(Param::X` / `admit(.., Param::X`
/// line within the window. Patterns are the expressions that use a position,
/// a count or a length.
const ENCODE_RULES: &[(&str, &str, usize)] = &[
    ("handler_for(coll, unit)", "Unit", 3),
    ("let jack_fill", "Positions", 1),
    ("let jack = cur_jack_offset", "Positions", 1),
    ("let fill_chars", "IOffset", 8),
    ("ex.bytes.is_empty()", "ExtraLen", 3),
    ("sections |=", "Sections", 14),
    ("wrapping_add(extra_code_modifier)", "PCase", 4),
    ("extra_codes.bytes.push(extra_code_modifier)", "PCase", 4),
    ("let pos = u32::try_from(unprint_char_offset)", "UPos", 3),
    (
        "UNPRINTABLE_COUNT_MULTIPLIER * unprint_char_offset",
        "UPos",
        6,
    ),
    ("out.extend_from_slice(unprint)", "UCount", 4),
    ("let num_crazy_chars", "ZRun", 3),
    ("div_ceil(CRAZY_CODES_PER_SUFFIX_REPEAT)", "ZRun", 30),
];
const KEYS_RULES: &[(&str, &str, usize)] = &[
    ("out.len() > MAX_KEY_LENGTH", "Truncated", 8),
    ("out = truncate_entry(&out)", "Truncated", 4),
    ("out.len() as u32", "EntryLen", 0),
    ("cols.len() as u32", "Composite", 2),
];

/// Lines of `src` before its test module.
fn production_code(src: &str) -> Vec<&str> {
    src.lines()
        .take_while(|l| !l.starts_with("#[cfg(test)]") || l.contains("fn "))
        .take_while(|l| *l != "mod tests {")
        .collect()
}

fn check_source(src: &str, rules: &[(&str, &str, usize)], all: &[&str]) -> Result<(), String> {
    let lines: Vec<&str> = src
        .lines()
        .scan(false, |stop, l| {
            if l == "#[cfg(test)]" {
                *stop = true;
            }
            (!*stop).then_some(l)
        })
        .collect();
    let mut errors = Vec::new();
    for p in all {
        let n = lines
            .iter()
            .filter(|l| {
                l.contains(&format!("Param::{p}"))
                    && (l.contains("report(") || l.contains("admit("))
            })
            .count();
        if n == 0 {
            errors.push(format!("no report of Param::{p}"));
        }
    }
    for (pat, p, window) in rules {
        let mut uses = 0;
        for (i, l) in lines.iter().enumerate() {
            if l.trim_start().starts_with("//") || !l.contains(pat) {
                continue;
            }
            uses += 1;
            let lo = i.saturating_sub(*window);
            let hi = (i + window + 1).min(lines.len());
            let near = lines[lo..hi].iter().any(|x| {
                x.contains(&format!("Param::{p}"))
                    && (x.contains("report(") || x.contains("admit("))
            });
            if !near {
                errors.push(format!(
                    "line {}: `{}` uses a {p} but no report of Param::{p} is within {window} lines",
                    i + 1,
                    l.trim()
                ));
            }
        }
        if uses == 0 {
            errors.push(format!(
                "pattern `{pat}` matches no line (the rule is stale)"
            ));
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("\n"))
    }
}

#[test]
fn encoder_params_are_reported() {
    let _ = production_code(ENCODE_SRC);
    check_source(
        ENCODE_SRC,
        ENCODE_RULES,
        &[
            "Unit",
            "IOffset",
            "ExtraLen",
            "PCase",
            "UPos",
            "UCount",
            "ZRun",
            "Sections",
            "Positions",
        ],
    )
    .unwrap_or_else(|e| panic!("encode.rs: {e}"));
    check_source(
        KEYS_SRC,
        KEYS_RULES,
        &["EntryLen", "Composite", "Truncated"],
    )
    .unwrap_or_else(|e| panic!("keys.rs: {e}"));
}

/// Teeth: with any one report line removed, the scan fails.
#[test]
fn encoder_params_scan_fails_without_a_report() {
    let mut n = 0;
    for (src, rules, all) in [
        (
            ENCODE_SRC,
            ENCODE_RULES,
            &[
                "Unit",
                "IOffset",
                "ExtraLen",
                "PCase",
                "UPos",
                "UCount",
                "ZRun",
                "Sections",
                "Positions",
            ][..],
        ),
        (
            KEYS_SRC,
            KEYS_RULES,
            &["EntryLen", "Composite", "Truncated"][..],
        ),
    ] {
        let lines: Vec<&str> = src.lines().collect();
        for (i, l) in lines.iter().enumerate() {
            let is_report = l.contains("Param::")
                && (l.contains("report(") || l.contains("admit("))
                && !l.trim_start().starts_with("//");
            if !is_report || src.lines().take(i).any(|x| x == "#[cfg(test)]") {
                continue;
            }
            let cut: String = lines
                .iter()
                .enumerate()
                .filter(|(j, _)| *j != i)
                .map(|(_, x)| format!("{x}\n"))
                .collect();
            let r = check_source(&cut, rules, all);
            // Some parameters are reported at two lines (PCase): the scan may
            // still pass if the other one is in the window.
            if let Err(e) = r {
                n += 1;
                if n == 1 {
                    println!(
                        "encoder_params_scan_fails_without_a_report, e.g. deleting `{}`: {}",
                        l.trim(),
                        e
                    );
                }
            }
        }
    }
    assert!(n >= 8, "only {n} deletions fail the scan");
}

// ---- values past the limits ----

fn utf16(units: &[u16]) -> Vec<u8> {
    units.iter().flat_map(|u| u.to_le_bytes()).collect()
}

fn text_col(coll: Collation, asc: bool) -> KeyColumn {
    KeyColumn {
        ty: KeyType::Text {
            coll,
            enc: TextEncoding::Unicode,
        },
        ascending: asc,
    }
}

fn unit_ok(c: Collation, u: u32) -> bool {
    match proven::limits_of(c).iter().find(|(p, _)| *p == Param::Unit) {
        Some((_, proven::Limit::Set(r))) => r.iter().any(|&(a, b)| (a..=b).contains(&u)),
        _ => false,
    }
}

/// The most places a code (é's extra, U+0001's unprintable) placed after `k`
/// copies of `u` sits from Jackcess's place, with the value.
fn drift(c: Collation, u: u32, k: usize) -> Vec<(u32, Vec<u16>)> {
    [0xE9u16, 0x01]
        .into_iter()
        .map(|next| {
            let mut v = vec![u as u16; k];
            v.push(next);
            let mut most = 0;
            let _ = collate::encode_text(
                &v,
                c,
                true,
                &mut |p, x| {
                    if p == Param::Positions {
                        most = most.max(x);
                    }
                    Ok(())
                },
                &mut Vec::new(),
            );
            (most, v)
        })
        .collect()
}

/// Whether codes placed after `u` sit where Jackcess puts them, so values
/// built from it stay clear of the `Positions` limit.
fn places_ok(c: Collation, u: u32) -> bool {
    drift(c, u, 1).iter().all(|(d, _)| *d == 0)
}

/// A run of `u` then a code it moves past the `Positions` limit, if any.
fn places_after(c: Collation, u: u32) -> Option<Vec<u16>> {
    let lim = match max_of(c, Param::Positions) {
        Some(proven::Limit::Max(m)) => m,
        _ => 0,
    };
    (1..=255).find_map(|k| {
        drift(c, u, k)
            .into_iter()
            .find(|(d, _)| *d > lim)
            .map(|(_, v)| v)
    })
}

/// Units of a class inside the proven unit set (and `Positions` limit), for
/// building values.
fn pool(c: Collation, pick: impl Fn(&Code) -> bool) -> Vec<u16> {
    (0x80u32..0xFFFF)
        .filter(|u| !(0xD800..=0xDFFF).contains(u) && unit_ok(c, *u) && places_ok(c, *u))
        .filter(|&u| collate::handler_for(c, u as u16).is_ok_and(|code| pick(&code)))
        .map(|u| u as u16)
        .collect()
}

fn max_of(c: Collation, p: Param) -> Option<proven::Limit> {
    proven::limits_of(c)
        .iter()
        .find(|(q, _)| *q == p)
        .map(|(_, l)| *l)
}

#[test]
fn value_outside_limits_is_unkeyable() {
    let a = 0x61u16;
    let mut built = 0;
    for c in COLLS {
        let i1 = pool(
            c,
            |k| matches!(k, Code::Intl { extra, .. } if extra.len() == 1 && extra[0] > 2),
        );
        let u = pool(c, |k| matches!(k, Code::Unprint { .. }));
        let z1 = pool(c, |k| {
            matches!(
                k,
                Code::IntlExt {
                    extra: None,
                    crazy_flag: 2,
                    ..
                }
            )
        });
        let z2 = pool(c, |k| {
            matches!(
                k,
                Code::IntlExt {
                    extra: None,
                    crazy_flag: 3,
                    ..
                }
            )
        });
        let pm = pool(c, |k| matches!(k, Code::UnprintExt { .. }));
        let (i1, u, z1, z2) = (i1[0], u[0], z1[0], z2[0]);
        let key = |units: &[u16], asc: bool| {
            proven::production(|| encode(&[text_col(c, asc)], &[Raw::Bytes(&utf16(units))]))
        };
        for asc in [true, false] {
            // The base values are inside the proven set.
            for v in [vec![a], vec![a, i1], vec![u], vec![z1], vec![a, u]] {
                key(&v, asc).unwrap_or_else(|e| panic!("{c:?} base value {v:?}: {e}"));
            }
            let mut cases: Vec<(Param, Option<Vec<u16>>)> = Vec::new();
            // Unit: the first unit outside the set that is not a surrogate.
            cases.push((
                Param::Unit,
                (0u32..=0xFFFF)
                    .find(|u| !unit_ok(c, *u) && !(0xD800..=0xDFFF).contains(u))
                    .map(|u| vec![u as u16]),
            ));
            let past = |p: Param| match max_of(c, p) {
                Some(proven::Limit::Max(m)) => Some(m as usize + 1),
                _ => None,
            };
            cases.push((
                Param::IOffset,
                past(Param::IOffset).filter(|&n| n <= 254).map(|n| {
                    let mut v = vec![a; n];
                    v.push(i1);
                    v
                }),
            ));
            // An extra stream of exactly n bytes from 3-, 2- and 1-byte codes (so
            // the offsets stay inside the IOffset limit).
            let extra_pool = |len: usize| {
                pool(
                    c,
                    |k| matches!(k, Code::Intl { extra, .. } if extra.len() == len && extra.iter().all(|&b| b > 2)),
                )
            };
            let (e3, e2) = (extra_pool(3), extra_pool(2));
            cases.push((
                Param::ExtraLen,
                past(Param::ExtraLen).and_then(|n| {
                    let ioffset_max = match max_of(c, Param::IOffset) {
                        Some(proven::Limit::Max(m)) => m as usize,
                        _ => 0,
                    };
                    let mut v = Vec::new();
                    let mut rem = n;
                    while rem >= 3 && !e3.is_empty() {
                        v.push(e3[0]);
                        rem -= 3;
                    }
                    if rem == 2 && !e2.is_empty() {
                        v.push(e2[0]);
                        rem = 0;
                    }
                    v.extend(std::iter::repeat_n(i1, rem));
                    // Only if no IOffset limit trips first.
                    (v.len() <= 254 && v.len() <= ioffset_max + 1).then_some(v)
                }),
            ));
            // PCase 3: a P modifier that wraps an extra byte to 0x00.
            let wrap = {
                let mut found = None;
                'f: for &iu in &pool(
                    c,
                    |k| matches!(k, Code::Intl { extra, .. } if extra.len() == 1),
                ) {
                    let Ok(ic) = collate::handler_for(c, iu) else {
                        continue;
                    };
                    let Code::Intl { extra, .. } = &*ic else {
                        continue;
                    };
                    for &pu in &pm {
                        let Ok(pc) = collate::handler_for(c, pu) else {
                            continue;
                        };
                        let Code::UnprintExt { extra_modifier } = &*pc else {
                            continue;
                        };
                        if extra[0].wrapping_add(*extra_modifier) == 0 {
                            found = Some(vec![iu, pu]);
                            break 'f;
                        }
                    }
                }
                found
            };
            cases.push((Param::PCase, wrap));
            // Positions: a unit of the set that moves the code after it off
            // Jackcess's place by more than allowed.
            cases.push((
                Param::Positions,
                (0x80u32..0xFFFF)
                    .filter(|&u| !(0xD800..=0xDFFF).contains(&u) && unit_ok(c, u))
                    .find_map(|u| places_after(c, u)),
            ));
            cases.push((
                Param::UPos,
                past(Param::UPos).filter(|&n| n <= 254).map(|n| {
                    let mut v = vec![a; n];
                    v.push(u);
                    v
                }),
            ));
            cases.push((
                Param::UCount,
                past(Param::UCount)
                    .filter(|&n| n <= 255)
                    .map(|n| vec![u; n]),
            ));
            cases.push((
                Param::ZRun,
                past(Param::ZRun).filter(|&n| n <= 255).map(|n| vec![z1; n]),
            ));
            cases.push((Param::Sections, {
                (0u32..16)
                    .filter(|m| m & 8 == 0 || m & 2 != 0)
                    .find(|m| !matches!(max_of(c, Param::Sections), Some(proven::Limit::Set(r)) if r.iter().any(|&(x, y)| (x..=y).contains(m))))
                    .and_then(|m| {
                        let mut v = Vec::new();
                        if m & 1 != 0 {
                            v.push(i1);
                        }
                        if m & 8 != 0 {
                            v.push(z2);
                        } else if m & 2 != 0 {
                            v.push(z1);
                        }
                        if m & 4 != 0 {
                            v.push(u);
                        }
                        (!v.is_empty() || m == 0).then_some(v)
                    })
            }));
            for (p, v) in cases {
                match v {
                    Some(v) => {
                        let e = key(&v, asc).expect_err(&format!("{c:?} {p:?} {asc}: keyed"));
                        assert!(e.contains(&format!("{p:?}")), "{c:?} {p:?} {asc}: {e}");
                        built += 1;
                        if asc {
                            println!("value_outside_limits_is_unkeyable: {c:?} {p:?}: {e}");
                        }
                    }
                    None => {
                        if asc {
                            println!(
                                "value_outside_limits_is_unkeyable: {c:?} {p:?}: no value past the \
                                 limit can be built (the limit reaches what the encoder can produce)"
                            );
                        }
                    }
                }
            }
            // Entry length and composite width, through keys::encode.
            if let Some(proven::Limit::Max(m)) = max_of(c, Param::EntryLen) {
                let n = m as usize + 1 - 3;
                if m < 510 {
                    let e = key(&vec![a; n], asc).expect_err("entry past the limit");
                    assert!(e.contains("EntryLen"), "{e}");
                    built += 1;
                    if asc {
                        println!("value_outside_limits_is_unkeyable: {c:?} EntryLen: {e}");
                    }
                }
            }
            // Truncated: an entry over 510 bytes, refused unless the set holds 1.
            let long: Vec<u16> = (0..255).map(|i| 0x4E00 + i).collect();
            let cut_proven = matches!(max_of(c, Param::Truncated),
                Some(proven::Limit::Set(r)) if r.iter().any(|&(x, y)| (x..=y).contains(&1)));
            match key(&long, asc) {
                Err(e) => {
                    assert!(!cut_proven, "{c:?} {asc}: {e}");
                    assert!(
                        e.contains("Truncated") && e.contains("510"),
                        "{c:?} {asc}: {e}"
                    );
                    built += 1;
                    if asc {
                        println!("value_outside_limits_is_unkeyable: {c:?} Truncated: {e}");
                    }
                }
                Ok(k) => {
                    assert!(cut_proven, "{c:?} {asc}: keyed over 510");
                    assert_eq!(k.len(), 510, "{c:?} {asc}");
                }
            }
            let e =
                proven::all_proven(|| encode(&[text_col(c, asc)], &[Raw::Bytes(&utf16(&long))]))
                    .expect_err("over 510");
            assert!(e.contains("longer than 510 bytes"), "{e}");
            if let Some(proven::Limit::Max(m)) = max_of(c, Param::Composite) {
                let cols = vec![text_col(c, asc); m as usize + 1];
                let one = utf16(&[a]);
                let vals = vec![Raw::Bytes(&one); cols.len()];
                let e = proven::production(|| encode(&cols, &vals));
                match e {
                    Err(e) => {
                        assert!(e.contains("Composite") || e.contains("EntryLen"), "{e}");
                        built += 1;
                    }
                    Ok(_) => panic!("{c:?}: {} text columns keyed", cols.len()),
                }
            }
        }
    }
    assert!(built > 0);
}

// ---- a scratch copy of a fixture ----

struct Target {
    path: PathBuf,
    table: String,
    index: usize,
    root: u32,
    at: usize,
    len: usize,
}

/// The first even-length value of `t_text` column `s` that the index
/// `pk_text` holds, in `p3b-ace14.accdb` (General: every Access-written row of it keys).
fn fixture_target() -> Option<Target> {
    let path = p3b_fixture_paths()
        .into_iter()
        .find(|p| p.ends_with("p3b-ace14.accdb"))?;
    let mut found: Option<Target> = None;
    for_each_table_of(std::slice::from_ref(&path), &mut |_, t| {
        if found.is_some() || t.def.name != "t_text" {
            return;
        }
        let mut r = PageReader::open(&t.path).expect("open");
        for (i, idx) in t.raw.real_idxs.iter().enumerate() {
            if found.is_some() || idx.cols.len() != 1 {
                continue;
            }
            let Some(col) = t.def.columns.iter().find(|c| c.col_num == idx.cols[0].0) else {
                continue;
            };
            if col.name != "s" {
                continue;
            }
            let has_var = t.def.columns.iter().any(|c| !c.is_fixed);
            let mut pc = Pages::new(&mut r);
            let tree = btree::walk(&mut pc, &mut BTreeSet::new(), idx.root);
            for &leaf in &tree.leaves {
                let ip = btree::parse_page(&pc.get(leaf).expect("leaf").bytes);
                for e in &ip.entries {
                    let Ok(row) = pc.row(e.ptr()) else { continue };
                    if row.slot.flags != 0 {
                        continue;
                    }
                    let Ok(raw) = rows::key_columns(row.bytes(), has_var, &[col]) else {
                        continue;
                    };
                    let Raw::Bytes(b) = raw[0] else { continue };
                    if b.len() >= 6 && b.len() % 2 == 0 && found.is_none() {
                        let off = b.as_ptr() as usize - row.bytes().as_ptr() as usize;
                        found = Some(Target {
                            path: t.path.clone(),
                            table: t.def.name.clone(),
                            index: i,
                            root: idx.root,
                            at: (e.ptr() >> 8) as usize * PAGE_SIZE + row.slot.start + off,
                            len: b.len(),
                        });
                    }
                }
            }
        }
    });
    found
}

/// A unit outside the proven set of `GenLegacy`, not a surrogate.
fn unproven_unit() -> u16 {
    (0u32..=0xFFFF)
        .find(|u| !unit_ok(Collation::General, *u) && !(0xD800..=0xDFFF).contains(u))
        .expect("a unit outside the set") as u16
}

/// The fixture bytes with the target's value set to `[unit, 'A', ...]` as
/// plain UTF-16LE.
fn scratch_with_unit(t: &Target, unit: u16) -> Vec<u8> {
    let mut bytes = std::fs::read(&t.path).expect("read fixture");
    let mut units = vec![unit];
    units.extend(std::iter::repeat_n(0x41u16, t.len / 2 - 1));
    let new = utf16(&units);
    assert_eq!(new.len(), t.len);
    bytes[t.at..t.at + t.len].copy_from_slice(&new);
    bytes
}

#[test]
fn unproven_unit_is_unchecked_not_error() {
    skip_if_missing!();
    let t = fixture_target().expect("a t_text value in p3b-ace14.accdb");
    let unit = unproven_unit();
    let before_bytes = std::fs::read(&t.path).expect("read");
    let before = run_all(&before_bytes);
    let after = run_all(&scratch_with_unit(&t, unit));
    let f = after.findings.iter().find(|f| {
        f.kind == FindingKind::IndexKeyUnchecked
            && f.object.as_deref() == Some(t.table.as_str())
            && f.index == Some(t.index as u16)
            && f.page == Some(t.root)
    });
    let f = f.unwrap_or_else(|| panic!("no Unchecked for {} index {}", t.table, t.index));
    assert_eq!(f.severity, Severity::Unchecked);
    assert!(f.detail.contains("could not be keyed"), "{}", f.detail);
    assert!(f.detail.contains("Unit"), "{}", f.detail);
    let errs = |r: &crate::write::FsckReport| -> BTreeSet<String> {
        r.findings
            .iter()
            .filter(|f| f.severity == Severity::Error)
            .map(|f| format!("{:?} {:?} {:?} {:?}", f.kind, f.object, f.page, f.index))
            .collect()
    };
    let (eb, ea) = (errs(&before), errs(&after));
    let new: Vec<&String> = ea.difference(&eb).collect();
    assert!(
        new.iter().all(|e| !e.starts_with("Index")),
        "new index errors {new:?}"
    );
    println!(
        "unproven_unit_is_unchecked_not_error: unit {unit:04X} in {} index {}: {}; new Errors: {new:?}",
        t.table, t.index, f.detail
    );
}

#[test]
fn rebuild_refuses_value_outside_limits() {
    skip_if_missing!();
    let t = fixture_target().expect("a t_text value in p3b-ace14.accdb");
    let unit = unproven_unit();
    let bytes = scratch_with_unit(&t, unit);
    let path = scratch_dir().join("scratch-unproven.accdb");
    std::fs::write(&path, &bytes).expect("write scratch");
    let mut done = false;
    for_each_table_of(std::slice::from_ref(&path), &mut |_, tbl| {
        if tbl.def.name != "t_text" {
            return;
        }
        let owned: BTreeSet<u32> = tbl.def.data_pages.iter().copied().collect();
        let mut r = PageReader::open_reader(Cursor::new(bytes.clone())).expect("open");
        let mut pc = Pages::new(&mut r);
        let idx = &tbl.raw.real_idxs[t.index];
        let e = super::super::ibuild::index_entries(&mut pc, &owned, &tbl.def, &tbl.raw, idx)
            .expect_err("a value outside the proven set is refused at the rebuild");
        assert!(e.contains("Unit"), "{e}");
        println!("rebuild_refuses_value_outside_limits: {e}");
        done = true;
    });
    assert!(done);
    // The untouched fixture rebuilds.
    let orig = std::fs::read(&t.path).expect("read");
    let mut ok = false;
    for_each_table_of(std::slice::from_ref(&t.path), &mut |_, tbl| {
        if tbl.def.name != "t_text" {
            return;
        }
        let owned: BTreeSet<u32> = tbl.def.data_pages.iter().copied().collect();
        let mut r = PageReader::open_reader(Cursor::new(orig.clone())).expect("open");
        let mut pc = Pages::new(&mut r);
        let idx = &tbl.raw.real_idxs[t.index];
        // Not the production table: the fixture's own text holds units the
        // proven set leaves out.
        ok = proven::all_proven(|| {
            super::super::ibuild::index_entries(&mut pc, &owned, &tbl.def, &tbl.raw, idx).is_ok()
        });
    });
    assert!(
        ok,
        "the untouched fixture's pk_text rebuilds with every parameter admitted"
    );
    let _ = std::fs::remove_file(path);
}

// ---- the prefix detector (F6) ----

#[test]
fn no_key_is_a_proper_prefix_of_its_successor() {
    let mut files = Vec::new();
    super::tests_text_keys::collect_corpus_files(&mut files);
    files.extend(p3b_fixture_paths());
    let (mut indexes, mut entries) = (0u64, 0u64);
    let mut hits: Vec<String> = Vec::new();
    for_each_table_of(&files, &mut |_, t| {
        let Ok(mut r) = PageReader::open(&t.path) else {
            return;
        };
        for (i, idx) in t.raw.real_idxs.iter().enumerate() {
            let mut pc = Pages::new(&mut r);
            if !matches!(pc.page_type(idx.root), Ok(3 | 4)) {
                continue;
            }
            let tree = btree::walk(&mut pc, &mut BTreeSet::new(), idx.root);
            if !tree.defects.is_empty() {
                continue;
            }
            indexes += 1;
            let mut prev: Option<Vec<u8>> = None;
            for &leaf in &tree.leaves {
                let Ok(page) = pc.get(leaf) else { continue };
                for e in &btree::parse_page(&page.bytes).entries {
                    entries += 1;
                    if let Some(p) = &prev {
                        if p.len() < e.key.len() && e.key.starts_with(p) {
                            let has_text = idx.cols.iter().any(|&(n, _)| {
                                t.def.columns.iter().any(|c| {
                                    c.col_num == n && c.col_type == crate::format::ColumnType::Text
                                })
                            });
                            hits.push(format!(
                                "{} {} index {i} [{}]: {:?} is a proper prefix of its successor {:?}",
                                t.file,
                                t.def.name,
                                if has_text { "Text column" } else { "no Text column" },
                                p.iter().map(|b| format!("{b:02X}")).collect::<String>(),
                                e.key.iter().map(|b| format!("{b:02X}")).collect::<String>()
                            ));
                        }
                    }
                    prev = Some(e.key.clone());
                }
            }
        }
    });
    println!(
        "no_key_is_a_proper_prefix_of_its_successor: {indexes} indexes, {entries} entries in \
         {} files, {} hits",
        files.len(),
        hits.len()
    );
    for h in hits.iter().take(20) {
        println!("  {h}");
    }
    // A pair in an index with no Text column (an empty Binary value) is another
    // class; it is printed and reported. It shows Access putting the shorter
    // key first, the (key, row pointer) tuple order of P3a and Jackcess.
    let text_hits: Vec<&String> = hits
        .iter()
        .filter(|h| h.contains("[Text column]"))
        .collect();
    assert!(
        text_hits.is_empty(),
        "{} prefix pairs in Text indexes: {text_hits:#?}",
        text_hits.len()
    );
}

// ---- truncation (X8, F21) ----

#[test]
fn long_key_truncation_matches_access() {
    // Entries whose untruncated key is over 510 bytes, in the corpus (every
    // Jet4/ACE file) and the fixtures, against what Access stored.
    let mut recs: Vec<&super::tests_text_keys::TruncRec> = all_files_scan()
        .idxs
        .iter()
        .flat_map(|x| &x.trunc)
        .collect();
    let have_fixtures = p3b_fixture_paths().len() == 3;
    if have_fixtures {
        recs.extend(fixture_scan().idxs.iter().flat_map(|x| &x.trunc));
    } else {
        eprintln!("SKIP: P3b fixtures not found: truncation is checked against the corpus only");
    }
    #[derive(Default)]
    struct Row {
        over: u64,
        eq_full: u64,
        eq_trunc: u64,
        neither: u64,
        /// Of `neither`: the keys already differ inside the first 508 bytes,
        /// so they are mismatches of the key itself, not of the truncation.
        neither_early: u64,
    }
    let mut table: BTreeMap<(String, &str), Row> = BTreeMap::new();
    let mut examples: Vec<String> = Vec::new();
    for r in &recs {
        let e = table
            .entry((r.cohort.clone(), coll_name(r.coll)))
            .or_default();
        e.over += 1;
        if r.eq_full {
            e.eq_full += 1;
        } else if r.eq_trunc {
            e.eq_trunc += 1;
        } else {
            e.neither += 1;
            e.neither_early += u64::from(r.common < 508);
        }
        if !r.eq_trunc && examples.len() < 12 {
            examples.push(format!(
                "{} {} index {} [{}]: {} units, untruncated key {} bytes, Access's entry {} bytes, \
                 common prefix {}, equals untruncated {}, equals truncated {}",
                r.file,
                r.table,
                r.index,
                r.dir,
                r.units.iter().map(Vec::len).sum::<usize>(),
                r.full_len,
                r.access_len,
                r.common,
                r.eq_full,
                r.eq_trunc
            ));
        }
    }
    println!(
        "long_key_truncation_matches_access: entries over 510 bytes per (file format, collation):"
    );
    for ((fmt, coll), r) in &table {
        println!(
            "  {fmt} {coll}: over 510 {}, equal to the untruncated key {}, equal to the truncated \
             key {}, neither {} (of which the key already differs before byte 508: {})",
            r.over, r.eq_full, r.eq_trunc, r.neither, r.neither_early
        );
    }
    for e in &examples {
        println!("  not the truncated form: {e}");
    }
    // An entry that differs before byte 508 is a mismatch of the key itself,
    // which length alone must not be what refuses: the production limits
    // other than EntryLen refuse it too (T4b: the testUnicodeCompV2003.mdb
    // entry, refused by Positions).
    for r in recs
        .iter()
        .filter(|r| !r.eq_full && !r.eq_trunc && r.common < 508)
    {
        let refused = r.units.iter().any(|u| {
            proven::production(|| {
                collate::encode_text(
                    u,
                    r.coll,
                    r.dir == "asc",
                    &mut |p, v| {
                        if p == Param::EntryLen {
                            Ok(())
                        } else {
                            proven::admit(r.coll, p, v)
                        }
                    },
                    &mut Vec::new(),
                )
            })
            .is_err()
        });
        assert!(
            refused,
            "{} {} index {} [{}]: differs from Access at byte {} but only its length refuses it",
            r.file, r.table, r.index, r.dir, r.common
        );
    }
    // Truncation is proven for a collation only if every over-510 entry of
    // every format equals the truncated form.
    for c in COLLS {
        let name = coll_name(c);
        let rows: Vec<&Row> = table
            .iter()
            .filter(|((_, k), _)| *k == name)
            .map(|(_, r)| r)
            .collect();
        let proven_trunc = !rows.is_empty() && rows.iter().all(|r| r.eq_trunc == r.over);
        println!("long_key_truncation_matches_access: {name}: truncation proven: {proven_trunc}");
        // Production cuts an entry over 510 bytes exactly when the proven set
        // admits `Truncated` 1, and then as `truncate_entry` does.
        let long: Vec<u16> = (0..255).map(|i| 0x4E00 + i).collect();
        let bytes = utf16(&long);
        let cut_admitted = proven::production(|| proven::admit(c, Param::Truncated, 1)).is_ok();
        for asc in [true, false] {
            let col = text_col(c, asc);
            match proven::production(|| encode(&[col], &[Raw::Bytes(&bytes)])) {
                Ok(k) => {
                    assert!(cut_admitted, "{name}: keyed over 510");
                    let mut full = Vec::new();
                    proven::all_proven(|| encode_column(&mut full, col, Raw::Bytes(&bytes)))
                        .unwrap();
                    assert!(full.len() > 510);
                    assert_eq!(k, truncate_entry(&full), "{name} {asc}");
                }
                Err(e) => {
                    assert!(!cut_admitted, "{name}: {e}");
                    assert!(e.contains("truncation not proven"), "{e}");
                }
            }
        }
        let e = proven::all_proven(|| encode(&[text_col(c, true)], &[Raw::Bytes(&bytes)]))
            .expect_err("over 510 is unkeyable");
        assert!(e.contains("longer than 510 bytes"), "{e}");
        // Measured with the fixtures (T4b): General (ACE14 only) 1771 of 1771
        // truncated; General legacy 892 of 893, the other being the corpus
        // entry stored whole (685 bytes) by a writer that does not cut. The
        // proven set admits the cut exactly where the data prove it.
        if have_fixtures {
            assert_eq!(
                proven_trunc,
                c == Collation::General,
                "{name}: truncation proven"
            );
            assert_eq!(
                cut_admitted, proven_trunc,
                "{name}: proven.rs against the data"
            );
        }
    }
    if have_fixtures {
        assert!(!recs.is_empty(), "no entry over 510 bytes found");
    }
    let _ = (JetVersion::Jet4, truncate_entry(&[0u8; 3]));
}

// ---- the baseline delta (X4) and the side log ----

/// `(file, table, index, page, detail)` of every `IndexKeyUnchecked` finding
/// of every Jet4/ACE file of the corpus, under the table in force.
type Unchecked = (String, String, Option<u16>, Option<u32>, String);

fn unchecked_lines() -> Vec<Unchecked> {
    let mut files = Vec::new();
    super::tests_text_keys::collect_corpus_files(&mut files);
    let mut out = Vec::new();
    for path in files {
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let Ok(r) = PageReader::open_reader(Cursor::new(bytes.clone())) else {
            continue;
        };
        if r.header().version.is_jet3() {
            continue;
        }
        let rep = run_all(&bytes);
        let name = path
            .to_string_lossy()
            .rsplit("testdata/")
            .next()
            .unwrap_or("")
            .to_string();
        for f in &rep.findings {
            if f.kind == FindingKind::IndexKeyUnchecked {
                out.push((
                    name.clone(),
                    f.object.clone().unwrap_or_default(),
                    f.index,
                    f.page,
                    f.detail.clone(),
                ));
            }
        }
    }
    out
}

fn reason_of(detail: &str) -> String {
    let mut s = String::new();
    let mut digits = false;
    for c in detail.chars() {
        if c.is_ascii_digit() {
            if !digits {
                s.push('N');
            }
            digits = true;
        } else {
            digits = false;
            s.push(c);
        }
    }
    s
}

#[test]
fn baseline_delta_is_text_unchecked_only() {
    let before = proven::nothing_proven(unchecked_lines);
    let after = proven::production(unchecked_lines);
    let key = |l: &Unchecked| (l.0.clone(), l.1.clone(), l.2, l.3);
    let b: BTreeSet<_> = before.iter().map(key).collect();
    let a: BTreeSet<_> = after.iter().map(key).collect();
    let added: Vec<_> = a.difference(&b).collect();
    assert!(added.is_empty(), "lines added by the proven set: {added:?}");
    let mut removed_reasons: BTreeMap<String, u64> = BTreeMap::new();
    for l in before.iter().filter(|l| !a.contains(&key(l))) {
        let text = l.4.contains("Text column")
            || l.4.contains("not proven yet")
            || l.4.contains("text key");
        assert!(text, "a removed line that is not a Text line: {l:?}");
        *removed_reasons.entry(reason_of(&l.4)).or_default() += 1;
    }
    let removed: u64 = removed_reasons.values().sum();
    println!(
        "baseline_delta_is_text_unchecked_only: before {} IndexKeyUnchecked lines, after {}, \
         removed {removed}, added 0",
        before.len(),
        after.len()
    );
    for (r, n) in &removed_reasons {
        println!("  removed x{n}: {r}");
    }
    assert!(removed > 0, "the proven set removed no line");
    // The side log: every remaining line with its reason, counts per reason.
    let mut log = String::new();
    let mut per: BTreeMap<String, u64> = BTreeMap::new();
    for l in &after {
        log += &format!(
            "{}\t{}\tindex {:?}\tpage {:?}\t{}\n",
            l.0, l.1, l.2, l.3, l.4
        );
        *per.entry(reason_of(&l.4)).or_default() += 1;
    }
    let _ = std::fs::write(scratch_dir().join("unchecked-remaining.log"), log);
    println!("remaining IndexKeyUnchecked lines per reason:");
    let mut v: Vec<_> = per.into_iter().collect();
    v.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
    for (r, n) in v {
        println!("  x{n}: {r}");
    }
}
