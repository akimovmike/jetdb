//! Which database versions writing supports.

use crate::format::JetVersion;

use super::WriteError;

/// The versions whose files Access 2010 was shown to open and mutate after a
/// write (docs/write-plan-p1.md, cohorts).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Cohort {
    Jet4,
    Ace12,
    Ace14,
}

/// The cohort of `v`, or `Unsupported` for a version that writing does not
/// cover.
pub(crate) fn cohort(v: JetVersion) -> Result<Cohort, WriteError> {
    match v {
        JetVersion::Jet4 => Ok(Cohort::Jet4),
        JetVersion::Ace12 => Ok(Cohort::Ace12),
        JetVersion::Ace14 => Ok(Cohort::Ace14),
        JetVersion::Jet3 | JetVersion::Ace15 | JetVersion::Ace16 | JetVersion::Ace17 => {
            Err(WriteError::Unsupported(format!(
                "a {v:?} database (writing covers Jet4, ACE12 and ACE14)"
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cohort_allows_exactly_jet4_ace12_ace14() {
        assert_eq!(cohort(JetVersion::Jet4).unwrap(), Cohort::Jet4);
        assert_eq!(cohort(JetVersion::Ace12).unwrap(), Cohort::Ace12);
        assert_eq!(cohort(JetVersion::Ace14).unwrap(), Cohort::Ace14);
        for v in [
            JetVersion::Jet3,
            JetVersion::Ace15,
            JetVersion::Ace16,
            JetVersion::Ace17,
        ] {
            assert!(
                matches!(cohort(v), Err(WriteError::Unsupported(_))),
                "{v:?}"
            );
        }
    }
}
