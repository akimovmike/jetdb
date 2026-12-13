//! The proven set (X9): per collation, the values of each census-A parameter
//! on which the encoder's keys were compared with Access's, byte for byte.
//! `keys::encode` passes every parameter the text encoder reports, plus the
//! whole-entry ones, to [`admit`]; a value outside the set makes the text
//! value unkeyable.
//!
//! The two tables between the `BEGIN GENERATED` and `END GENERATED` lines are
//! written by the test `proven_set_regenerates_from_fixtures`
//! (`write/tests_proven.rs`), never by hand: it scans the Access-written text
//! indexes of the save-eligible corpus (`testdata/`) and of the P3b sweep
//! fixtures (`crates/jetdb/tests/write-fixtures/p3b-*`), encodes every key
//! with every parameter admitted, and keeps the values reported while
//! encoding the keys that equal Access's entry. `PROVEN_BLESS=1` rewrites the
//! region and prints that it did; without it the test fails on any difference.
//!
//! Two kinds of limit: a **set** (sorted inclusive ranges: `Unit`, `Sections`,
//! `PCase`, `Truncated`) and a **max** (`IOffset`, `ExtraLen`, `UPos`,
//! `UCount`, `ZRun`, `EntryLen`, `Composite`, `Positions`): every value from
//! the smallest one the parameter can take up to the limit was observed, a
//! contiguous prefix and not the largest value seen. A parameter nothing
//! proved has an empty set. `PCase` 3 (a P modifier wrapped an extra byte to
//! 0x00, F6) is never in a set. `Truncated` 1 (an entry over 510 bytes, cut
//! as F21 says, X8) is in the set of a collation only where every entry over
//! 510 bytes Access stored equals the cut form.
//!
//! Tests can switch the table on the current thread: [`all_proven`] admits
//! everything except an entry over 510 bytes, [`nothing_proven`] admits
//! nothing, [`production`] is the generated table again.

use super::{KeyError, Param};
use crate::write::keys::Collation;

/// The proven values of one parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Limit {
    /// Sorted, non-overlapping inclusive ranges; empty = nothing proven.
    Set(&'static [(u32, u32)]),
    /// Every value up to and including this one (from the smallest value the
    /// parameter can take).
    Max(u32),
}

impl Limit {
    fn admits(self, v: u32) -> bool {
        match self {
            Limit::Set(ranges) => ranges.iter().any(|&(lo, hi)| (lo..=hi).contains(&v)),
            Limit::Max(max) => v <= max,
        }
    }
}

/// `(parameter, limit)`, one entry per parameter.
type Limits = &'static [(Param, Limit)];

// BEGIN GENERATED
// Inputs: the Access-written text indexes of the save-eligible corpus (testdata/, the
// files `tests_rows::eligible` accepts) and of the fixtures p3b-jet4.mdb, p3b-ace12.accdb
// and p3b-ace14.accdb (crates/jetdb/tests/write-fixtures/), ascending and descending.
// Unit: seen in a matching key before an offset-dependent item and in one without, and
// never alone (or leading a t_pair row) in a differing key. Matching keys per collation: GenLegacy 1112405, General 559655.
/// General legacy (1033 / 0 / v0).
#[rustfmt::skip]
const GEN_LEGACY: Limits = &[
    (Param::Unit, Limit::Set(&[(1, 1616), (1618, 3659), (3661, 12292), (12294, 12336), (12339, 12444), (12447, 12539), (12543, 65147), (65150, 65278), (65280, 65391), (65393, 65535)])),
    (Param::IOffset, Limit::Max(258)),
    (Param::ExtraLen, Limit::Max(258)),
    (Param::PCase, Limit::Set(&[(0, 2)])),
    (Param::UPos, Limit::Max(254)),
    (Param::UCount, Limit::Max(255)),
    (Param::ZRun, Limit::Max(255)),
    (Param::Sections, Limit::Set(&[(0, 7), (10, 11), (14, 15)])),
    (Param::EntryLen, Limit::Max(510)),
    (Param::Composite, Limit::Max(2)),
    (Param::Positions, Limit::Max(0)),
    (Param::Truncated, Limit::Set(&[(0, 0)])),
];
/// General (1033 / 0 / v1).
#[rustfmt::skip]
const GENERAL: Limits = &[
    (Param::Unit, Limit::Set(&[(1, 1749), (1752, 2875), (2878, 2927), (2929, 3529), (3531, 3659), (3661, 3781), (3783, 3783), (3788, 7625), (7627, 7678), (7680, 12292), (12294, 12336), (12342, 12346), (12348, 12444), (12447, 12447), (12449, 12539), (12543, 40980), (40982, 55295), (56320, 64803), (64805, 64878), (64880, 65278), (65280, 65391), (65393, 65535)])),
    (Param::IOffset, Limit::Max(260)),
    (Param::ExtraLen, Limit::Max(256)),
    (Param::PCase, Limit::Set(&[(0, 2)])),
    (Param::UPos, Limit::Max(255)),
    (Param::UCount, Limit::Max(255)),
    (Param::ZRun, Limit::Max(255)),
    (Param::Sections, Limit::Set(&[(0, 7), (10, 11), (14, 15)])),
    (Param::EntryLen, Limit::Max(510)),
    (Param::Composite, Limit::Max(2)),
    (Param::Positions, Limit::Max(63)),
    (Param::Truncated, Limit::Set(&[(0, 1)])),
];
// END GENERATED

fn limits(coll: Collation) -> Limits {
    match coll {
        Collation::GenLegacy => GEN_LEGACY,
        Collation::General => GENERAL,
    }
}

/// The limits of `coll`, for the tests that check the table itself.
#[cfg(test)]
pub(crate) fn limits_of(coll: Collation) -> Limits {
    limits(coll)
}

/// Which table `admit` uses on this thread.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    /// The generated table above (the default).
    Production,
    /// Everything but an entry over 510 bytes.
    AllProven,
    /// An empty table.
    Nothing,
}

#[cfg(test)]
thread_local! {
    static MODE: std::cell::Cell<Mode> = const { std::cell::Cell::new(Mode::Production) };
    static RECORDER: std::cell::RefCell<Option<Recorded>> = const { std::cell::RefCell::new(None) };
}

/// What `admit` saw while a [`record`] closure ran.
#[cfg(test)]
#[derive(Debug, Default, Clone)]
pub(crate) struct Recorded {
    /// Every `(collation, parameter, value)` reported, in order.
    pub params: Vec<(Collation, Param, u32)>,
    /// The first value `admit` refused.
    pub refused: Option<(Collation, Param, u32)>,
}

/// Run `f` and return what `admit` was asked, whatever the mode. Nested
/// calls are not supported.
#[cfg(test)]
pub(crate) fn record<T>(f: impl FnOnce() -> T) -> (T, Recorded) {
    RECORDER.with(|r| *r.borrow_mut() = Some(Recorded::default()));
    let out = f();
    let rec = RECORDER.with(|r| r.borrow_mut().take()).unwrap_or_default();
    (out, rec)
}

#[cfg(test)]
pub(crate) fn mode() -> Mode {
    MODE.with(|c| c.get())
}

/// Run `f` with `Mode` `m` on this thread. Nests; restores the previous mode
/// afterwards, also on a panic.
#[cfg(test)]
pub(crate) fn with_mode<T>(m: Mode, f: impl FnOnce() -> T) -> T {
    struct Restore(Mode);
    impl Drop for Restore {
        fn drop(&mut self) {
            MODE.with(|c| c.set(self.0));
        }
    }
    let _restore = Restore(MODE.with(|c| c.replace(m)));
    f()
}

/// Run `f` with every parameter admitted on this thread, except an entry
/// longer than 510 bytes.
#[cfg(test)]
pub(crate) fn all_proven<T>(f: impl FnOnce() -> T) -> T {
    with_mode(Mode::AllProven, f)
}

/// Run `f` with the generated table on this thread.
#[cfg(test)]
pub(crate) fn production<T>(f: impl FnOnce() -> T) -> T {
    with_mode(Mode::Production, f)
}

/// Run `f` with an empty table on this thread: every Text key is unkeyable.
#[cfg(test)]
pub(crate) fn nothing_proven<T>(f: impl FnOnce() -> T) -> T {
    with_mode(Mode::Nothing, f)
}

/// Whether the value `v` of parameter `p` is inside the proven set of `coll`.
pub(crate) fn admit(coll: Collation, p: Param, v: u32) -> Result<(), KeyError> {
    let verdict = decide(coll, p, v);
    #[cfg(test)]
    RECORDER.with(|r| {
        if let Some(rec) = r.borrow_mut().as_mut() {
            rec.params.push((coll, p, v));
            if verdict.is_err() && rec.refused.is_none() {
                rec.refused = Some((coll, p, v));
            }
        }
    });
    verdict
}

fn decide(coll: Collation, p: Param, v: u32) -> Result<(), KeyError> {
    #[cfg(test)]
    match mode() {
        Mode::AllProven => {
            // An entry over 510 bytes stays out, so the scans compare it
            // whole and cut on their own (X8).
            return if p == Param::Truncated && v == 1 {
                Err(KeyError(
                    "key longer than 510 bytes, truncation not proven".to_string(),
                ))
            } else {
                Ok(())
            };
        }
        Mode::Nothing => {
            return Err(KeyError(format!(
                "{coll:?} text keys are not proven yet ({p:?} {v})"
            )));
        }
        Mode::Production => {}
    }
    match limits(coll).iter().find(|(q, _)| *q == p) {
        None => Err(KeyError(format!(
            "{coll:?} text keys are not proven yet ({p:?} {v})"
        ))),
        Some(&(_, limit)) if !limit.admits(v) => Err(KeyError(match limit {
            Limit::Max(max) => {
                format!("{coll:?} text key parameter {p:?} is {v}, more than the proven {max}")
            }
            Limit::Set(_) => {
                format!("{coll:?} text key parameter {p:?} is {v}, outside the proven set")
            }
        })),
        Some(_) => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Disposition (a): the table is generated now; the body runs with the
    // empty table the test was written for.
    #[test]
    fn production_table_admits_nothing() {
        nothing_proven(|| {
            for coll in [Collation::GenLegacy, Collation::General] {
                let e = admit(coll, Param::Unit, 65).expect_err("empty table");
                assert!(e.0.contains("not proven yet"), "{}", e.0);
            }
        });
    }

    #[test]
    fn all_proven_admits_all_but_long_entries_and_restores() {
        nothing_proven(|| {
            all_proven(|| {
                assert!(admit(Collation::General, Param::Unit, 0xFFFF).is_ok());
                assert!(admit(Collation::General, Param::EntryLen, 510).is_ok());
                assert!(admit(Collation::General, Param::Truncated, 0).is_ok());
                assert!(admit(Collation::General, Param::Truncated, 1).is_err());
                all_proven(|| assert!(admit(Collation::GenLegacy, Param::UPos, 9).is_ok()));
                assert!(admit(Collation::GenLegacy, Param::UPos, 9).is_ok());
            });
            assert!(admit(Collation::General, Param::Unit, 65).is_err());
        });
    }

    #[test]
    fn limits_admit_sets_and_prefixes() {
        let set = Limit::Set(&[(1, 5), (9, 9)]);
        assert!(set.admits(1) && set.admits(5) && set.admits(9));
        assert!(!set.admits(0) && !set.admits(6) && !set.admits(8) && !set.admits(10));
        assert!(!Limit::Set(&[]).admits(0));
        let max = Limit::Max(3);
        assert!(max.admits(0) && max.admits(3) && !max.admits(4));
    }

    #[test]
    fn record_sees_refused_values() {
        let (r, rec) = nothing_proven(|| record(|| admit(Collation::General, Param::ZRun, 4)));
        assert!(r.is_err());
        assert_eq!(rec.params, [(Collation::General, Param::ZRun, 4)]);
        assert_eq!(rec.refused, Some((Collation::General, Param::ZRun, 4)));
        let (r, rec) = all_proven(|| record(|| admit(Collation::General, Param::ZRun, 4)));
        assert!(r.is_ok() && rec.refused.is_none());
    }
}
