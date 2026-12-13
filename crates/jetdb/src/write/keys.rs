//! Index keys of the fixed-size column types, encoded from the raw bytes a
//! row stores (never from a decoded `Value`, so the checker and the later
//! writer agree on every byte). Format: docs/write-format-notes.md, "Index
//! key encoding — non-text".
//!
//! Text keys (General legacy and General collations only) are encoded by
//! `collate::encode_text` from the UTF-16 units of the stored value. Every
//! text byte passes through [`encode`], which checks each census-A parameter
//! the text encoder reports against `collate::proven` (X9) and refuses a
//! composite entry over 510 bytes (X8); a value that fails is an `Err`, never
//! a guessed key. Every [`KeyColumn`] is built by [`key_column`] (X5).
//! Binary, decimal, memo and extended date-time keys are not encoded here, and
//! the checker reports them as unchecked.

use super::collate::{self, proven, KeyError, Param};
use super::tdef_raw::{RawColumn, RawTdef};
use crate::encoding::TextEncoding;
use crate::format::ColumnType;
use crate::table::ColumnDef;

/// The column types whose keys are encoded here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum KeyType {
    Byte,
    Int,
    Long,
    Money,
    BigInt,
    Float,
    Double,
    Timestamp,
    Boolean,
    Guid,
    /// Text of a column with a collation (E3): variable-length, keyed from
    /// the UTF-16 units of the stored value decoded with `enc`.
    Text {
        coll: Collation,
        enc: TextEncoding,
    },
}

impl KeyType {
    /// The key type of a column type that has a sort-order-free key. Text has
    /// no key type of its own: its sort order is a property of the column
    /// (see [`key_column`]).
    pub fn of(ty: &ColumnType) -> Option<Self> {
        Some(match ty {
            ColumnType::Byte => Self::Byte,
            ColumnType::Int => Self::Int,
            ColumnType::Long => Self::Long,
            ColumnType::Money => Self::Money,
            ColumnType::BigInt => Self::BigInt,
            ColumnType::Float => Self::Float,
            ColumnType::Double => Self::Double,
            ColumnType::Timestamp => Self::Timestamp,
            ColumnType::Boolean => Self::Boolean,
            ColumnType::Guid => Self::Guid,
            _ => return None,
        })
    }

    /// Bytes of the value in a row; a boolean lives in the null mask. Text is
    /// variable-length and has no fixed size (0, never checked).
    pub fn size(self) -> usize {
        match self {
            Self::Boolean | Self::Text { .. } => 0,
            Self::Byte => 1,
            Self::Int => 2,
            Self::Long | Self::Float => 4,
            Self::Money | Self::BigInt | Self::Double | Self::Timestamp => 8,
            Self::Guid => 16,
        }
    }
}

/// The collation a Text column's own sort order names (X2): LCID 1033, variant
/// byte 0, version 0 or 1. Nothing else has a collation here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Collation {
    /// 1033, variant 0, version 0.
    GenLegacy,
    /// 1033, variant 0, version 1.
    General,
}

impl Collation {
    /// From `RawColumn::sort` (LCID u16 LE, variant, version). A positive
    /// match only: a stored value of 0 (which Jackcess replaces by the
    /// format default), another LCID, a variant other than 0 or another
    /// version is `None`, with no fallback.
    pub fn of(sort: [u8; 4]) -> Option<Self> {
        match sort {
            [0x09, 0x04, 0, 0] => Some(Self::GenLegacy),
            [0x09, 0x04, 0, 1] => Some(Self::General),
            _ => None,
        }
    }
}

/// One column of an index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct KeyColumn {
    pub ty: KeyType,
    pub ascending: bool,
}

/// The key column of an index column, from the column definition and the
/// raw descriptor (X5: the one place a `KeyColumn` is built). `Err` is the
/// reason the keys of this column are not encoded.
pub(super) fn key_column(
    col: &ColumnDef,
    raw: &RawColumn,
    enc: TextEncoding,
    order: u8,
) -> Result<KeyColumn, String> {
    if col.is_calculated {
        return Err("calculated column".to_string());
    }
    let ty = match col.col_type {
        ColumnType::Memo => return Err("Memo column".to_string()),
        ColumnType::Text => {
            // Jet3 stores a 2-byte sort order and a code page, not units.
            if enc.is_jet3() {
                return Err("Text column of a Jet3 file".to_string());
            }
            match Collation::of(raw.sort) {
                Some(coll) => KeyType::Text { coll, enc },
                None => {
                    return Err(format!(
                        "Text column, sort order {}/{}/v{}",
                        u16::from_le_bytes([raw.sort[0], raw.sort[1]]),
                        raw.sort[2],
                        raw.sort[3]
                    ))
                }
            }
        }
        ref other => KeyType::of(other).ok_or_else(|| format!("{other:?} column"))?,
    };
    Ok(KeyColumn {
        ty,
        ascending: order & 1 != 0,
    })
}

/// The raw descriptor of column `col_num`, or the reason there is none.
pub(super) fn raw_column(raw: &RawTdef, col_num: u16) -> Result<&RawColumn, String> {
    raw.columns
        .iter()
        .find(|c| c.col_num == col_num)
        .ok_or_else(|| format!("column {col_num} has no raw descriptor"))
}

/// The raw content of one column of a row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Raw<'a> {
    Null,
    /// A boolean, which a row keeps as a bit of the null mask.
    Boolean(bool),
    /// The little-endian bytes as stored in the row.
    Bytes(&'a [u8]),
}

const ASC_NOT_NULL: u8 = 0x7F;
const ASC_NULL: u8 = 0x00;
const DESC_NOT_NULL: u8 = 0x80;
const DESC_NULL: u8 = 0xFF;
const ASC_TRUE: u8 = 0x00;
const ASC_FALSE: u8 = 0xFF;
/// A GUID key is two 8-byte segments: the first is followed by this marker
/// ("more follows"), the second by its length, 8.
const GUID_MORE: u8 = 0x09;
const GUID_LAST: u8 = 0x08;

/// Whether a surrogate unit of `units` has no partner: a high one not followed
/// by a low one, or a low one not preceded by a high one.
fn has_unpaired_surrogate(units: &[u16]) -> bool {
    let mut i = 0;
    while i < units.len() {
        match units[i] {
            0xD800..=0xDBFF => {
                if !matches!(units.get(i + 1), Some(0xDC00..=0xDFFF)) {
                    return true;
                }
                i += 1;
            }
            0xDC00..=0xDFFF => return true,
            _ => {}
        }
        i += 1;
    }
    false
}

/// Longest composite entry Access stores (`IndexData.MAX_KEY_LENGTH`); a
/// longer one is cut to its first 508 bytes and a 2-byte digest (F21), for a
/// collation whose proven set admits `Param::Truncated` 1 (X8).
pub(super) const MAX_KEY_LENGTH: usize = 510;
pub(super) const KEPT_KEY_LENGTH: usize = MAX_KEY_LENGTH - 2;
const KEY_DIGEST_POLY: u32 = 0x8005;

/// `createKeyDigestTable` (`IndexData.java:1476-1488`): the MSB-first CRC-16
/// step for `KEY_DIGEST_POLY`, with the register kept byte-swapped.
pub(super) fn key_digest_table() -> &'static [u16; 256] {
    static T: std::sync::OnceLock<[u16; 256]> = std::sync::OnceLock::new();
    T.get_or_init(|| {
        let mut table = [0u16; 256];
        for (i, slot) in table.iter_mut().enumerate() {
            let mut reg = (i as u32) << 8;
            for _ in 0..8 {
                reg = ((reg << 1) & 0xFFFF)
                    ^ if reg & 0x8000 != 0 {
                        KEY_DIGEST_POLY
                    } else {
                        0
                    };
            }
            *slot = (((reg & 0xFF) << 8) | (reg >> 8)) as u16;
        }
        table
    })
}

/// `truncateEntryBytes` (`IndexData.java:1450-1468`): an entry over 510 bytes
/// keeps its first 508, and bytes 508-509 become the digest of bytes
/// 508..len-1 (the very last byte does not feed it), high byte first.
pub(super) fn truncate_entry(entry: &[u8]) -> Vec<u8> {
    if entry.len() <= MAX_KEY_LENGTH {
        return entry.to_vec();
    }
    let table = key_digest_table();
    let mut digest: u32 = 0;
    for &b in &entry[KEPT_KEY_LENGTH..entry.len() - 1] {
        digest =
            ((digest >> 8) ^ u32::from(table[(digest & 0xFF) as usize]) ^ u32::from(b)) & 0xFFFF;
    }
    let mut out = entry[..MAX_KEY_LENGTH].to_vec();
    out[KEPT_KEY_LENGTH] = (digest >> 8) as u8;
    out[KEPT_KEY_LENGTH + 1] = digest as u8;
    out
}

/// Append the key of one column to `out`.
fn encode_column(out: &mut Vec<u8>, col: KeyColumn, raw: Raw) -> Result<(), String> {
    let (not_null, null) = if col.ascending {
        (ASC_NOT_NULL, ASC_NULL)
    } else {
        (DESC_NOT_NULL, DESC_NULL)
    };
    let value = match (raw, col.ty) {
        (Raw::Null, _) => {
            out.push(null);
            return Ok(());
        }
        (Raw::Boolean(v), KeyType::Boolean) => vec![if v { ASC_TRUE } else { ASC_FALSE }],
        (Raw::Bytes(b), KeyType::Text { coll, enc }) => {
            // Variable length: no size check. Strict decode; an odd length
            // or a dangling byte is an unkeyable value (X3).
            let units =
                collate::units_from_raw(b, enc).map_err(|e| format!("Text column: {}", e.0))?;
            // The decode above keeps a lone surrogate as the stored unit;
            // what Access keys it as is not known, so it is unkeyable.
            if has_unpaired_surrogate(&units) {
                return Err("Text column: text holds an unpaired surrogate".to_string());
            }
            out.push(not_null);
            let mut report = |p: Param, v: u32| proven::admit(coll, p, v);
            return collate::encode_text(&units, coll, col.ascending, &mut report, out)
                .map_err(|e: KeyError| format!("Text column: {}", e.0));
        }
        (Raw::Bytes(b), ty) if ty != KeyType::Boolean => {
            if b.len() != ty.size() {
                return Err(format!(
                    "{ty:?} value is {} bytes, expected {}",
                    b.len(),
                    ty.size()
                ));
            }
            if ty == KeyType::Guid {
                // The row keeps the first three fields little-endian; the
                // key has the canonical (big-endian) order, cut into two
                // segments with a marker after each.
                let mut v = Vec::with_capacity(18);
                v.extend(b[0..4].iter().rev());
                v.extend(b[4..6].iter().rev());
                v.extend(b[6..8].iter().rev());
                v.push(GUID_MORE);
                v.extend_from_slice(&b[8..16]);
                v.push(GUID_LAST);
                out.push(not_null);
                if col.ascending {
                    out.extend_from_slice(&v);
                } else {
                    // Descending inverts every byte after the flag except
                    // the marker between the segments (corpus: `Table13_desc`
                    // of `testIndexCodes*`).
                    let at = out.len() + 8;
                    out.extend(v.iter().map(|x| !x));
                    out[at] = GUID_MORE;
                }
                return Ok(());
            }
            let mut v: Vec<u8> = b.iter().rev().copied().collect();
            match ty {
                KeyType::Int | KeyType::Long | KeyType::Money | KeyType::BigInt => v[0] ^= 0x80,
                KeyType::Float | KeyType::Double | KeyType::Timestamp => {
                    if v[0] & 0x80 == 0 {
                        v[0] ^= 0x80;
                    } else {
                        v.iter_mut().for_each(|x| *x = !*x);
                    }
                }
                _ => {}
            }
            v
        }
        (raw, ty) => return Err(format!("{raw:?} is not a value of a {ty:?} column")),
    };
    out.push(not_null);
    if col.ascending {
        out.extend_from_slice(&value);
    } else {
        out.extend(value.iter().map(|b| !b));
    }
    Ok(())
}

/// The key bytes of a row: one `(flag, value)` group per column.
pub(super) fn encode(cols: &[KeyColumn], values: &[Raw]) -> Result<Vec<u8>, String> {
    if cols.len() != values.len() {
        return Err(format!(
            "{} values for an index of {} columns",
            values.len(),
            cols.len()
        ));
    }
    let mut out = Vec::new();
    for (&col, &raw) in cols.iter().zip(values) {
        encode_column(&mut out, col, raw)?;
    }
    // The whole-entry parameters (A9, A13), once per key and collation, when a
    // Text column holds a value (a null is a flag only and needs no proof).
    let mut colls: Vec<Collation> = Vec::new();
    for (col, raw) in cols.iter().zip(values) {
        if let (KeyType::Text { coll, .. }, false) = (col.ty, matches!(raw, Raw::Null)) {
            if !colls.contains(&coll) {
                colls.push(coll);
            }
        }
    }
    let over = out.len() > MAX_KEY_LENGTH;
    if over && colls.is_empty() {
        return Err("key longer than 510 bytes".to_string());
    }
    for &coll in &colls {
        proven::admit(coll, Param::Truncated, u32::from(over))
            .map_err(|e| format!("key longer than 510 bytes, truncation not proven: {}", e.0))?;
    }
    if over {
        out = truncate_entry(&out);
    }
    for &coll in &colls {
        proven::admit(coll, Param::EntryLen, out.len() as u32).map_err(|e| e.0)?;
        proven::admit(coll, Param::Composite, cols.len() as u32).map_err(|e| e.0)?;
    }
    Ok(out)
}

#[cfg(test)]
#[path = "tests_proven.rs"]
mod tests_proven;
#[cfg(test)]
#[path = "tests_text_keys.rs"]
mod tests_text_keys;

#[cfg(test)]
mod tests {
    use super::*;

    const fn col(ty: KeyType, ascending: bool) -> KeyColumn {
        KeyColumn { ty, ascending }
    }

    fn one(ty: KeyType, ascending: bool, raw: Raw) -> Vec<u8> {
        encode(&[col(ty, ascending)], &[raw]).expect("encode")
    }

    #[test]
    fn integers_flip_the_sign_bit() {
        let k = |v: i32| one(KeyType::Long, true, Raw::Bytes(&v.to_le_bytes()));
        assert_eq!(k(0), [0x7F, 0x80, 0, 0, 0]);
        assert_eq!(k(-1), [0x7F, 0x7F, 0xFF, 0xFF, 0xFF]);
        assert_eq!(k(i32::MIN), [0x7F, 0, 0, 0, 0]);
        assert!(k(-5) < k(-4) && k(-1) < k(0) && k(0) < k(1));
        assert_eq!(
            one(KeyType::Int, true, Raw::Bytes(&300i16.to_le_bytes())),
            [0x7F, 0x81, 0x2C]
        );
        assert_eq!(one(KeyType::Byte, true, Raw::Bytes(&[200])), [0x7F, 200]);
        assert_eq!(
            one(KeyType::Money, true, Raw::Bytes(&(-1i64).to_le_bytes())),
            [0x7F, 0x7F, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]
        );
    }

    #[test]
    fn floats_follow_the_sign_rule() {
        let k = |v: f64| one(KeyType::Double, true, Raw::Bytes(&v.to_le_bytes()));
        assert_eq!(k(1.0), [0x7F, 0xBF, 0xF0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(
            k(-1.0),
            [0x7F, 0x40, 0x0F, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]
        );
        // Zero keeps the sign it has in the row: -0.0 sorts below +0.0.
        assert_eq!(k(0.0), [0x7F, 0x80, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(
            k(-0.0),
            [0x7F, 0x7F, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]
        );
        assert!(k(-0.0) < k(0.0) && k(-2.5) < k(-1.5) && k(1.5) < k(2.5));
        // A NaN is keyed by its bits; the sign rule applies as for any value.
        let nan = f64::from_bits(0x7FF8_0000_0000_0000);
        assert_eq!(k(nan), [0x7F, 0xFF, 0xF8, 0, 0, 0, 0, 0, 0]);
        let neg_nan = f64::from_bits(0xFFF8_0000_0000_0000);
        assert_eq!(
            k(neg_nan),
            [0x7F, 0x00, 0x07, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]
        );
        let s = one(KeyType::Float, true, Raw::Bytes(&(-1.0f32).to_le_bytes()));
        assert_eq!(s, [0x7F, 0x40, 0x7F, 0xFF, 0xFF]);
        assert_eq!(
            one(KeyType::Timestamp, true, Raw::Bytes(&2.0f64.to_le_bytes())),
            [0x7F, 0xC0, 0, 0, 0, 0, 0, 0, 0]
        );
    }

    #[test]
    fn nulls_are_a_flag_only() {
        assert_eq!(one(KeyType::Long, true, Raw::Null), [0x00]);
        assert_eq!(one(KeyType::Long, false, Raw::Null), [0xFF]);
        assert_eq!(one(KeyType::Boolean, true, Raw::Null), [0x00]);
    }

    #[test]
    fn descending_inverts_the_value_and_the_flags() {
        assert_eq!(
            one(KeyType::Long, false, Raw::Bytes(&1i32.to_le_bytes())),
            [0x80, 0x7F, 0xFF, 0xFF, 0xFE]
        );
        let k = |v: f64| one(KeyType::Double, false, Raw::Bytes(&v.to_le_bytes()));
        let asc = |v: f64| one(KeyType::Double, true, Raw::Bytes(&v.to_le_bytes()));
        for v in [-3.5, -0.0, 0.0, 7.25] {
            let inverted: Vec<u8> = asc(v)[1..].iter().map(|b| !b).collect();
            assert_eq!(k(v)[0], 0x80);
            assert_eq!(k(v)[1..], inverted[..]);
        }
        assert!(k(1.0) > k(2.0));
    }

    #[test]
    fn guids_are_two_marked_segments_in_canonical_order() {
        // {075FA28F-71A5-4032-B273-5419F4B07E59}, as a row stores it.
        let row = [
            0x8F, 0xA2, 0x5F, 0x07, 0xA5, 0x71, 0x32, 0x40, 0xB2, 0x73, 0x54, 0x19, 0xF4, 0xB0,
            0x7E, 0x59,
        ];
        let asc = one(KeyType::Guid, true, Raw::Bytes(&row));
        assert_eq!(
            asc,
            [
                0x7F, 0x07, 0x5F, 0xA2, 0x8F, 0x71, 0xA5, 0x40, 0x32, 0x09, 0xB2, 0x73, 0x54, 0x19,
                0xF4, 0xB0, 0x7E, 0x59, 0x08
            ]
        );
        let desc = one(KeyType::Guid, false, Raw::Bytes(&row));
        assert_eq!(desc[0], 0x80);
        assert_eq!(desc[9], 0x09, "the marker between the segments is kept");
        assert_eq!(desc[18], 0xF7);
        assert!(asc[1..9].iter().zip(&desc[1..9]).all(|(a, d)| *a == !*d));
        assert!(asc[10..18]
            .iter()
            .zip(&desc[10..18])
            .all(|(a, d)| *a == !*d));
        assert_eq!(one(KeyType::Guid, true, Raw::Null), [0x00]);
        assert_eq!(one(KeyType::Guid, false, Raw::Null), [0xFF]);
        assert!(encode(&[col(KeyType::Guid, true)], &[Raw::Bytes(&row[..15])]).is_err());
    }

    #[test]
    fn booleans_come_from_the_null_mask() {
        assert_eq!(
            one(KeyType::Boolean, true, Raw::Boolean(true)),
            [0x7F, 0x00]
        );
        assert_eq!(
            one(KeyType::Boolean, true, Raw::Boolean(false)),
            [0x7F, 0xFF]
        );
        assert_eq!(
            one(KeyType::Boolean, false, Raw::Boolean(true)),
            [0x80, 0xFF]
        );
        assert_eq!(
            one(KeyType::Boolean, false, Raw::Boolean(false)),
            [0x80, 0x00]
        );
    }

    #[test]
    fn columns_are_concatenated_with_their_own_order() {
        let cols = [
            col(KeyType::Byte, true),
            col(KeyType::Int, false),
            col(KeyType::Long, true),
        ];
        let key = encode(
            &cols,
            &[
                Raw::Bytes(&[9]),
                Raw::Null,
                Raw::Bytes(&(-2i32).to_le_bytes()),
            ],
        )
        .expect("encode");
        assert_eq!(key, [0x7F, 9, 0xFF, 0x7F, 0x7F, 0xFF, 0xFF, 0xFE]);
    }

    #[test]
    fn a_value_of_the_wrong_size_or_kind_is_refused() {
        assert!(encode(&[col(KeyType::Long, true)], &[Raw::Bytes(&[1, 2])]).is_err());
        assert!(encode(&[col(KeyType::Long, true)], &[Raw::Boolean(true)]).is_err());
        assert!(encode(&[col(KeyType::Boolean, true)], &[Raw::Bytes(&[0])]).is_err());
        assert!(encode(&[col(KeyType::Long, true)], &[]).is_err());
    }

    #[test]
    fn collation_requires_variant_zero() {
        assert_eq!(Collation::of([0x09, 0x04, 0x01, 0x01]), None);
        assert_eq!(
            Collation::of([0x09, 0x04, 0, 0]),
            Some(Collation::GenLegacy)
        );
        assert_eq!(Collation::of([0x09, 0x04, 0, 1]), Some(Collation::General));
        assert_eq!(Collation::of([0x11, 0x04, 0, 0]), None);
        assert_eq!(Collation::of([0x09, 0x04, 0, 2]), None);
    }

    /// A stored value of 0 is the format default for Jackcess; here it is no
    /// collation at all (X2, census A11).
    #[test]
    fn collation_requires_explicit_1033() {
        assert_eq!(Collation::of([0, 0, 0, 0]), None);
        assert_eq!(Collation::of([0, 0, 0, 1]), None);
    }
}
