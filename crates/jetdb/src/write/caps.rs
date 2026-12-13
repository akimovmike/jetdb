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

/// The DDL rows (create_table, create_index): the cohort, the header sort
/// order bytes (LCID, variant, version) and whether the new pages are from
/// page 512 on (`big`: create_table `T..=T+1+R`, create_index the tree
/// pages). The map start from page 512 on is measured for both (create
/// table: probe section 8; create index: `p4_bigindex_census`). Allowed
/// exactly:
///
/// - Jet4, `09 04 00 00` (1033/0/0), small and big;
/// - ACE12, `09 04 00 00`, small only;
/// - ACE14, `09 04 00 01` (1033/0/1, General), small and big;
/// - ACE14, `09 04 00 00` (1033/0/0, General legacy), small and big.
///
/// Each row is enabled by the P4 VM verify (the D7 report,
/// docs/vm-runs/…-p4-verify.md, written later); a row with no PASS there is
/// removed. `Err` names the refused row.
pub(crate) fn ddl(cohort: Cohort, header_sort: [u8; 4], big: bool) -> Result<(), String> {
    let allowed = match (cohort, header_sort) {
        (Cohort::Jet4, [0x09, 0x04, 0x00, 0x00]) => true,
        (Cohort::Ace12, [0x09, 0x04, 0x00, 0x00]) => !big,
        (Cohort::Ace14, [0x09, 0x04, 0x00, 0x01]) => true,
        (Cohort::Ace14, [0x09, 0x04, 0x00, 0x00]) => true,
        _ => false,
    };
    if allowed {
        return Ok(());
    }
    let [a, b, c, d] = header_sort;
    Err(format!(
        "no DDL row for {cohort:?}, sort order {}/{c}/{d}, {} pages (rows: Jet4 1033/0/0; ACE12 1033/0/0 below page 512; ACE14 1033/0/1 and 1033/0/0)",
        u16::from_le_bytes([a, b]),
        if big { "from-512" } else { "below-512" },
    ))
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

    #[test]
    fn ddl_allows_exactly_the_listed_rows() {
        let g0 = [0x09, 0x04, 0x00, 0x00];
        let g1 = [0x09, 0x04, 0x00, 0x01];
        for big in [false, true] {
            assert!(ddl(Cohort::Jet4, g0, big).is_ok());
            assert!(ddl(Cohort::Ace14, g1, big).is_ok());
            assert!(ddl(Cohort::Ace14, g0, big).is_ok());
        }
        assert!(ddl(Cohort::Ace12, g0, false).is_ok());

        let m = ddl(Cohort::Ace12, g0, true).unwrap_err();
        assert!(
            m.contains("Ace12") && m.contains("1033/0/0") && m.contains("from-512"),
            "{m}"
        );
        for big in [false, true] {
            assert!(ddl(Cohort::Jet4, g1, big).is_err());
            assert!(ddl(Cohort::Ace12, g1, big).is_err());
            for cohort in [Cohort::Jet4, Cohort::Ace12, Cohort::Ace14] {
                for sort in [[0x11, 0x04, 0x00, 0x00], [0x11, 0x04, 0x00, 0x01]] {
                    let m = ddl(cohort, sort, big).unwrap_err();
                    assert!(m.contains("1041/"), "{m}");
                }
                assert!(ddl(cohort, [0x09, 0x04, 0x01, 0x00], big).is_err());
            }
        }
    }
}
