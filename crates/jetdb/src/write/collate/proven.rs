//! The proven set (X9): per collation, the largest value of each census-A
//! parameter on which the encoder's keys were compared with Access's, byte
//! for byte. `keys::encode` passes every parameter the text encoder reports,
//! plus the whole-entry ones, to [`admit`]; a value without a limit, or above
//! it, makes the text value unkeyable.
//!
//! Production table: **empty** until bead T4 fills it from the corpus and the
//! sweep fixtures, so every Text key is an `Err`. Tests can switch the table
//! to "everything proven" with [`all_proven`]; an entry over 510 bytes (X8) is
//! never admitted.

use super::{KeyError, Param};
use crate::write::keys::Collation;

/// `(parameter, largest proven value)`.
type Limits = &'static [(Param, u32)];

/// General legacy (1033 / 0 / v0).
const GEN_LEGACY: Limits = &[];
/// General (1033 / 0 / v1).
const GENERAL: Limits = &[];

fn limits(coll: Collation) -> Limits {
    match coll {
        Collation::GenLegacy => GEN_LEGACY,
        Collation::General => GENERAL,
    }
}

/// Longest entry the test switch still admits (X8).
#[cfg(test)]
const MAX_ENTRY_LEN: u32 = 510;

#[cfg(test)]
thread_local! {
    static ALL_PROVEN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run `f` with every parameter admitted on this thread, except an entry
/// longer than 510 bytes. Nests; restores the previous state afterwards,
/// also on a panic.
#[cfg(test)]
pub(crate) fn all_proven<T>(f: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            ALL_PROVEN.with(|c| c.set(self.0));
        }
    }
    let _restore = Restore(ALL_PROVEN.with(|c| c.replace(true)));
    f()
}

/// Run `f` with the production table on this thread, inside `all_proven`.
#[cfg(test)]
pub(crate) fn production<T>(f: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            ALL_PROVEN.with(|c| c.set(self.0));
        }
    }
    let _restore = Restore(ALL_PROVEN.with(|c| c.replace(false)));
    f()
}

/// Whether the value `v` of parameter `p` is inside the proven set of `coll`.
pub(crate) fn admit(coll: Collation, p: Param, v: u32) -> Result<(), KeyError> {
    #[cfg(test)]
    if ALL_PROVEN.with(|c| c.get()) {
        return if p == Param::EntryLen && v > MAX_ENTRY_LEN {
            Err(KeyError(
                "key longer than 510 bytes, truncation not proven".to_string(),
            ))
        } else {
            Ok(())
        };
    }
    match limits(coll).iter().find(|(q, _)| *q == p) {
        None => Err(KeyError(format!(
            "{coll:?} text keys are not proven yet ({p:?} {v})"
        ))),
        Some(&(_, max)) if v > max => Err(KeyError(format!(
            "{coll:?} text key parameter {p:?} is {v}, more than the proven {max}"
        ))),
        Some(_) => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn production_table_admits_nothing() {
        for coll in [Collation::GenLegacy, Collation::General] {
            let e = admit(coll, Param::Unit, 65).expect_err("empty table");
            assert!(e.0.contains("not proven yet"), "{}", e.0);
        }
    }

    #[test]
    fn all_proven_admits_all_but_long_entries_and_restores() {
        all_proven(|| {
            assert!(admit(Collation::General, Param::Unit, 0xFFFF).is_ok());
            assert!(admit(Collation::General, Param::EntryLen, 510).is_ok());
            assert!(admit(Collation::General, Param::EntryLen, 511).is_err());
            all_proven(|| assert!(admit(Collation::GenLegacy, Param::UPos, 9).is_ok()));
            assert!(admit(Collation::GenLegacy, Param::UPos, 9).is_ok());
        });
        assert!(admit(Collation::General, Param::Unit, 65).is_err());
    }
}
