//! Value encoders: the exact inverses of the decoders of the read path
//! (`data.rs` `stored_value` and `read_variable_value`, `money.rs`,
//! `encoding.rs`), so that `decode(encode(v)) == v` and, for a stored value,
//! `encode(decode(b)) == b`.
//!
//! A value is refused, never rounded or clamped.

use super::rows::Encoded;
use super::WriteError;
use crate::data::Value;
use crate::format::ColumnType;
use crate::table::ColumnDef;
use crate::timestamp;

/// The most bytes of a Memo or OLE payload (the 30 bits of the length in the
/// descriptor of a long value).
const MAX_LONG: usize = 0x3FFF_FFFF;

/// Fraction digits of a Currency value.
const MONEY_SCALE: usize = 4;

/// What `value` becomes in the row for the column `col`.
///
/// Refuses a value that is not of the type of the column, one the type
/// cannot hold, and a column of a type that is not written (BigInt,
/// DateTimeExtended, Unknown, Complex). NULL is `Encoded::Null` for a type
/// that is written.
#[cfg_attr(not(test), expect(dead_code))]
pub(super) fn encode(col: &ColumnDef, value: &Value) -> Result<Encoded, WriteError> {
    let refuse = |why: String| {
        Err(WriteError::Unsupported(format!(
            "column {}: {why}",
            col.name
        )))
    };
    let wrap = |r: Result<Encoded, String>| r.or_else(refuse);
    let ty = col.col_type;
    if !is_written(ty) {
        return refuse(format!("{ty:?} columns are not written"));
    }
    if matches!(value, Value::Null) {
        return Ok(Encoded::Null);
    }
    wrap(match (ty, value) {
        (ColumnType::Boolean, Value::Bool(b)) => Ok(Encoded::Bool(*b)),
        (ColumnType::Byte, Value::Byte(v)) => Ok(Encoded::Fixed(vec![*v])),
        (ColumnType::Int, Value::Int(v)) => Ok(Encoded::Fixed(v.to_le_bytes().to_vec())),
        (ColumnType::Long, Value::Long(v)) => Ok(Encoded::Fixed(v.to_le_bytes().to_vec())),
        (ColumnType::Float, Value::Float(v)) if v.is_finite() => {
            Ok(Encoded::Fixed(v.to_le_bytes().to_vec()))
        }
        (ColumnType::Double, Value::Double(v)) if v.is_finite() => {
            Ok(Encoded::Fixed(v.to_le_bytes().to_vec()))
        }
        (ColumnType::Float, Value::Float(_)) | (ColumnType::Double, Value::Double(_)) => {
            Err("a floating-point value must be finite".into())
        }
        (ColumnType::Timestamp, Value::Timestamp(ts)) => {
            if !is_stored_date(*ts) {
                return refuse(format!("{ts} is not a date of the years 100 to 9999"));
            }
            Ok(Encoded::Fixed(ts.to_le_bytes().to_vec()))
        }
        (ColumnType::Money, Value::Money(s)) => {
            money_raw(s).map(|raw| Encoded::Fixed(raw.to_le_bytes().to_vec()))
        }
        (ColumnType::Numeric, Value::Numeric(s)) => {
            numeric_bytes(s, col.scale, Some(col.precision)).map(|b| Encoded::Fixed(b.to_vec()))
        }
        (ColumnType::Guid, Value::Guid(s)) => guid_bytes(s).map(|b| Encoded::Fixed(b.to_vec())),
        (ColumnType::Text, Value::Text(s)) => {
            let units = s.encode_utf16().count();
            let max = usize::from(col.col_size) / 2;
            if units > max {
                return refuse(format!("{units} characters in a column of {max}"));
            }
            utf16_bytes(s).map(Encoded::Var)
        }
        (ColumnType::Memo, Value::Text(s)) => utf16_bytes(s).and_then(|b| long_payload(b, "text")),
        (ColumnType::Binary, Value::Binary(b)) => {
            if b.len() > usize::from(col.col_size) {
                return refuse(format!("{} bytes in a column of {}", b.len(), col.col_size));
            }
            Ok(Encoded::Var(b.clone()))
        }
        (ColumnType::Ole, Value::Binary(b)) => long_payload(b.clone(), "data"),
        _ => Err(format!(
            "a {ty:?} column does not take {}",
            variant_name(value)
        )),
    })
}

/// Whether columns of `ty` can be written.
fn is_written(ty: ColumnType) -> bool {
    matches!(
        ty,
        ColumnType::Boolean
            | ColumnType::Byte
            | ColumnType::Int
            | ColumnType::Long
            | ColumnType::Float
            | ColumnType::Double
            | ColumnType::Money
            | ColumnType::Timestamp
            | ColumnType::Guid
            | ColumnType::Numeric
            | ColumnType::Text
            | ColumnType::Binary
            | ColumnType::Memo
            | ColumnType::Ole
    )
}

fn variant_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "NULL",
        Value::Bool(_) => "a Boolean",
        Value::Byte(_) => "a Byte",
        Value::Int(_) => "an Int",
        Value::Long(_) => "a Long",
        Value::BigInt(_) => "a BigInt",
        Value::Float(_) => "a Float",
        Value::Double(_) => "a Double",
        Value::Text(_) => "text",
        Value::Binary(_) => "binary data",
        Value::Money(_) => "a Currency value",
        Value::Numeric(_) => "a Decimal value",
        Value::Timestamp(_) => "a Date/Time",
        Value::Guid(_) => "a GUID",
        Value::DateTimeExtended(_) => "a DateTimeExtended",
    }
}

/// Whether the decoder reads `ts` as the date it is: a date of the years 100
/// to 9999. Anything else it reads as the epoch (`timestamp.rs`), which is
/// the date of `|ts|` under a second only.
fn is_stored_date(ts: f64) -> bool {
    timestamp::timestamp_to_parts(ts) != (1899, 12, 30, 0, 0, 0) || ts.abs() < 1.0
}

/// UTF-16LE of `s`, uncompressed. A text that starts with U+FEFF would start
/// with `FF FE`, the mark of compressed text, and decode as garbage
/// (`encoding.rs` `decode_text`).
fn utf16_bytes(s: &str) -> Result<Vec<u8>, String> {
    if s.starts_with('\u{FEFF}') {
        return Err("a text may not start with U+FEFF, it would be read as compressed".into());
    }
    Ok(s.encode_utf16().flat_map(u16::to_le_bytes).collect())
}

fn long_payload(bytes: Vec<u8>, what: &str) -> Result<Encoded, String> {
    check_long_len(bytes.len(), what)?;
    Ok(Encoded::Long(bytes))
}

fn check_long_len(len: usize, what: &str) -> Result<(), String> {
    if len > MAX_LONG {
        return Err(format!(
            "{len} bytes of {what}, over the {MAX_LONG} of a long value"
        ));
    }
    Ok(())
}

/// `s` as its sign, the digits of its integer part and those of its
/// fraction. Both parts have digits, and the fraction is there only with a
/// point; there is no `+` and no exponent.
fn split_decimal(s: &str) -> Result<(bool, &str, &str), String> {
    let bad = || format!("{s:?} is not a decimal number");
    let (negative, unsigned) = match s.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, s),
    };
    let (int, frac) = unsigned.split_once('.').unwrap_or((unsigned, ""));
    let digits = |d: &str| d.bytes().all(|b| b.is_ascii_digit());
    if int.is_empty()
        || !digits(int)
        || !digits(frac)
        || (frac.is_empty() && unsigned.contains('.'))
    {
        return Err(bad());
    }
    Ok((negative, int, frac))
}

/// The digits of `s` with `scale` fraction digits, as an integer, and its
/// sign; the fraction is padded with zeros, never cut.
fn scaled_digits(s: &str, scale: usize) -> Result<(bool, u128), String> {
    let (negative, int, frac) = split_decimal(s)?;
    if frac.len() > scale {
        return Err(format!(
            "{s:?} has {} fraction digits, the column has {scale}",
            frac.len()
        ));
    }
    let digits = format!("{int}{frac}{}", "0".repeat(scale - frac.len()));
    let value = digits
        .parse::<u128>()
        .map_err(|_| format!("{s:?} is too large"))?;
    Ok((negative, value))
}

/// The Currency `s` (at most 4 fraction digits) as the i64 of ten
/// thousandths that `money_to_string` reads.
pub(super) fn money_raw(s: &str) -> Result<i64, String> {
    let (negative, value) = scaled_digits(s, MONEY_SCALE)?;
    let raw = i128::try_from(value).map_err(|_| format!("{s:?} is too large"))?;
    i64::try_from(if negative { -raw } else { raw })
        .map_err(|_| format!("{s:?} is outside the range of Currency"))
}

/// The 17 bytes of the Decimal `s` of a column with `scale` fraction
/// digits (`money.rs` `numeric_to_string` reads them): the sign, 0x80 for a
/// negative value and 0x00 otherwise (zero is never negative), then the
/// unscaled integer as a big-endian u128 whose four 4-byte groups are each
/// stored little-endian. With `precision`, the digits of the integer may not
/// exceed it.
pub(super) fn numeric_bytes(s: &str, scale: u8, precision: Option<u8>) -> Result<[u8; 17], String> {
    let (negative, value) = scaled_digits(s, usize::from(scale))?;
    if let Some(precision) = precision {
        let digits = value.to_string().len();
        if digits > usize::from(precision) {
            return Err(format!(
                "{s:?} has {digits} digits at scale {scale}, the column has precision {precision}"
            ));
        }
    }
    let be = value.to_be_bytes();
    let mut out = [0u8; 17];
    out[0] = if negative && value != 0 { 0x80 } else { 0x00 };
    for group in 0..4 {
        for k in 0..4 {
            out[1 + group * 4 + k] = be[group * 4 + 3 - k];
        }
    }
    Ok(out)
}

/// The 16 bytes of the GUID `s`, `{XXXXXXXX-XXXX-XXXX-XXXX-XXXXXXXXXXXX}` in
/// either case: the first three groups are stored byte-swapped
/// (`data.rs` `format_guid`).
pub(super) fn guid_bytes(s: &str) -> Result<[u8; 16], String> {
    let bad = || format!("{s:?} is not a GUID like {{XXXXXXXX-XXXX-XXXX-XXXX-XXXXXXXXXXXX}}");
    let b = s.as_bytes();
    if b.len() != 38 || b[0] != b'{' || b[37] != b'}' {
        return Err(bad());
    }
    if [9, 14, 19, 24].iter().any(|&i| b[i] != b'-') {
        return Err(bad());
    }
    let hex: Vec<u8> = b[1..37].iter().copied().filter(|&c| c != b'-').collect();
    let h = hex_bytes(&hex).ok_or_else(bad)?;
    if h.len() != 16 {
        return Err(bad());
    }
    Ok([
        h[3], h[2], h[1], h[0], h[5], h[4], h[7], h[6], h[8], h[9], h[10], h[11], h[12], h[13],
        h[14], h[15],
    ])
}

/// The bytes of the hex digits `digits`, in either case; `None` for an odd
/// number of them or a character that is not one.
pub(super) fn hex_bytes(digits: &[u8]) -> Option<Vec<u8>> {
    if !digits.len().is_multiple_of(2) {
        return None;
    }
    let nibble = |c: u8| char::from(c).to_digit(16).map(|d| d as u8);
    digits
        .chunks_exact(2)
        .map(|p| Some(nibble(p[0])? << 4 | nibble(p[1])?))
        .collect()
}

/// The values of the corpus, for the tests of the encoders and of the text
/// form.
#[cfg(test)]
pub(super) mod corpus {
    use std::collections::HashMap;
    use std::io::Cursor;
    use std::path::PathBuf;

    use super::super::rows::tests_rows::for_each_table;
    use super::*;
    use crate::data::row_values_of;
    use crate::file::PageReader;

    /// Calls `f` with the column, the decoded non-NULL value and, for a
    /// fixed column, its stored bytes, for every column of the types that
    /// are written, except Boolean, in every live row of the save-eligible
    /// corpus files.
    pub fn for_each_value(mut f: impl FnMut(&ColumnDef, &Value, Option<&[u8]>)) {
        let mut open: Option<(PathBuf, PageReader)> = None;
        for_each_table(|_, t| {
            if open.as_ref().map(|(p, _)| p) != Some(&t.path) {
                let bytes = std::fs::read(&t.path).unwrap();
                open = Some((
                    t.path.clone(),
                    PageReader::open_reader(Cursor::new(bytes)).unwrap(),
                ));
            }
            let reader = &mut open.as_mut().unwrap().1;
            let wanted: Vec<bool> = t
                .def
                .columns
                .iter()
                .map(|c| is_written(c.col_type) && c.col_type != ColumnType::Boolean)
                .collect();
            if !wanted.contains(&true) {
                return;
            }
            for row in &t.rows {
                let Some(values) = row_values_of(reader, row, &t.def, &HashMap::new()) else {
                    continue;
                };
                for ((col, value), &wanted) in t.def.columns.iter().zip(&values).zip(&wanted) {
                    if !wanted || col.is_calculated || matches!(value, Value::Null) {
                        continue;
                    }
                    let stored = col.is_fixed.then(|| {
                        let start = 2 + usize::from(col.fixed_offset);
                        &row[start..start + col.col_type.fixed_size().unwrap()]
                    });
                    f(col, value, stored);
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::corpus::for_each_value;
    use super::*;
    use crate::money;

    fn column(col_type: ColumnType, col_size: u16) -> ColumnDef {
        ColumnDef {
            name: "c".to_string(),
            col_type,
            col_num: 0,
            var_col_num: 0,
            fixed_offset: 0,
            col_size,
            flags: 0,
            is_fixed: col_type.fixed_size().is_some(),
            scale: 0,
            precision: 0,
            is_calculated: false,
            display_index: 0,
            complex_id: None,
        }
    }

    fn decimal_column(precision: u8, scale: u8) -> ColumnDef {
        ColumnDef {
            precision,
            scale,
            ..column(ColumnType::Numeric, 17)
        }
    }

    fn refusal(col: &ColumnDef, v: &Value) -> String {
        match encode(col, v) {
            Err(WriteError::Unsupported(why)) => why,
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    /// Whether the encoder has to refuse the stored `v`: the decoder can
    /// give these for a broken file, and no valid value has them.
    fn is_unwritable(col: &ColumnDef, v: &Value) -> bool {
        match v {
            Value::Float(x) => !x.is_finite(),
            Value::Double(x) => !x.is_finite(),
            Value::Timestamp(ts) => !is_stored_date(*ts),
            Value::Numeric(s) => numeric_bytes(s, col.scale, Some(col.precision)).is_err(),
            _ => false,
        }
    }

    #[test]
    fn encode_matches_stored_fixed_bytes() {
        let mut checked: BTreeMap<String, usize> = BTreeMap::new();
        let mut unwritable: BTreeMap<String, usize> = BTreeMap::new();
        let mut failures = Vec::new();
        for_each_value(|col, v, stored| {
            let Some(stored) = stored else { return };
            let kind = format!("{:?}", col.col_type);
            match encode(col, v) {
                Ok(Encoded::Fixed(b)) if b == stored => *checked.entry(kind).or_default() += 1,
                Err(_) if is_unwritable(col, v) => *unwritable.entry(kind).or_default() += 1,
                other => {
                    if failures.len() < 10 {
                        failures.push(format!("{} {v:?}: {stored:02x?} -> {other:?}", col.name));
                    }
                }
            }
        });
        println!("encoded back identically: {checked:?}");
        println!("refused as unwritable: {unwritable:?}");
        assert!(failures.is_empty(), "{failures:#?}");
        for kind in [
            "Byte",
            "Int",
            "Long",
            "Double",
            "Money",
            "Timestamp",
            "Guid",
        ] {
            assert!(checked.get(kind).copied().unwrap_or(0) > 100, "{kind}");
        }
    }

    #[test]
    fn encode_integers_and_floats() {
        let b = |t, v: &Value| encode(&column(t, 0), v).unwrap();
        assert_eq!(
            b(ColumnType::Byte, &Value::Byte(255)),
            Encoded::Fixed(vec![255])
        );
        assert_eq!(
            b(ColumnType::Int, &Value::Int(-2)),
            Encoded::Fixed(vec![0xFE, 0xFF])
        );
        assert_eq!(
            b(ColumnType::Long, &Value::Long(0x0102_0304)),
            Encoded::Fixed(vec![4, 3, 2, 1])
        );
        assert_eq!(
            b(ColumnType::Float, &Value::Float(1.5)),
            Encoded::Fixed(1.5f32.to_le_bytes().to_vec())
        );
        assert_eq!(
            b(ColumnType::Double, &Value::Double(-0.25)),
            Encoded::Fixed((-0.25f64).to_le_bytes().to_vec())
        );
        assert_eq!(
            b(ColumnType::Boolean, &Value::Bool(true)),
            Encoded::Bool(true)
        );
        assert_eq!(b(ColumnType::Long, &Value::Null), Encoded::Null);
    }

    #[test]
    fn encode_money_is_ten_thousandths() {
        let col = column(ColumnType::Money, 8);
        for s in [
            "12345.6789",
            "-0.0005",
            "0.0000",
            "922337203685477.5807",
            "-922337203685477.5808",
        ] {
            let Encoded::Fixed(b) = encode(&col, &Value::Money(s.into())).unwrap() else {
                panic!()
            };
            assert_eq!(money::money_to_string(&b.try_into().unwrap()), s);
        }
    }

    #[test]
    fn encode_currency_five_decimals_refused() {
        let col = column(ColumnType::Money, 8);
        assert!(refusal(&col, &Value::Money("1.00000".into())).contains("5 fraction digits"));
        assert!(refusal(&col, &Value::Money("922337203685477.5808".into())).contains("range"));
        assert!(refusal(&col, &Value::Money("-922337203685477.5809".into())).contains("range"));
        assert!(refusal(&col, &Value::Money("1e3".into())).contains("not a decimal"));
    }

    #[test]
    fn encode_decimal_precision_overflow_refused() {
        let col = decimal_column(5, 2);
        let ok = encode(&col, &Value::Numeric("999.99".into()));
        assert!(matches!(ok, Ok(Encoded::Fixed(_))), "{ok:?}");
        assert!(refusal(&col, &Value::Numeric("1000.00".into())).contains("precision 5"));
        assert!(refusal(&col, &Value::Numeric("1.234".into())).contains("fraction digits"));
        assert!(refusal(&col, &Value::Numeric("1.".into())).contains("not a decimal"));
    }

    #[test]
    fn encode_decimal_bytes_are_swapped_groups() {
        // 0x0102030405060708090A0B0C0D0E0F10 as a big-endian u128, in four
        // groups each stored little-endian, with a negative sign.
        let value: u128 = 0x0102_0304_0506_0708_090A_0B0C_0D0E_0F10;
        let col = decimal_column(38, 0);
        let Encoded::Fixed(b) = encode(&col, &Value::Numeric(format!("-{value}"))).unwrap() else {
            panic!()
        };
        assert_eq!(
            b,
            [0x80, 4, 3, 2, 1, 8, 7, 6, 5, 0x0C, 0x0B, 0x0A, 9, 0x10, 0x0F, 0x0E, 0x0D]
        );
        let back = money::numeric_to_string(&b.try_into().unwrap(), 0);
        assert_eq!(back, format!("-{value}"));
    }

    #[test]
    fn decimal_zero_has_positive_sign() {
        for (s, scale) in [("0", 0), ("-0", 0), ("-0.00", 2), ("-0.000", 3)] {
            let col = decimal_column(10, scale);
            let Encoded::Fixed(b) = encode(&col, &Value::Numeric(s.into())).unwrap() else {
                panic!()
            };
            assert_eq!(b, vec![0u8; 17], "{s}");
        }
        let col = decimal_column(10, 2);
        let Encoded::Fixed(b) = encode(&col, &Value::Numeric("-0.01".into())).unwrap() else {
            panic!()
        };
        assert_eq!(b[0], 0x80);
    }

    #[test]
    fn encode_nan_and_infinity_refused() {
        for v in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(refusal(&column(ColumnType::Double, 8), &Value::Double(v)).contains("finite"));
            assert!(
                refusal(&column(ColumnType::Float, 4), &Value::Float(v as f32)).contains("finite")
            );
            assert!(
                refusal(&column(ColumnType::Timestamp, 8), &Value::Timestamp(v))
                    .contains("years 100 to 9999")
            );
        }
    }

    #[test]
    fn encode_timestamp_range_is_the_years_100_to_9999() {
        let col = column(ColumnType::Timestamp, 8);
        for ts in [-657_434.0, 0.0, -1.25, 2_958_465.0, 2_958_465.499, -0.0] {
            assert!(encode(&col, &Value::Timestamp(ts)).is_ok(), "{ts}");
        }
        // Year 10000 and the day before 0100-01-01.
        for ts in [2_958_466.0, -657_435.0, 1e300] {
            assert!(refusal(&col, &Value::Timestamp(ts)).contains("years 100 to 9999"));
        }
    }

    #[test]
    fn encode_guid_is_mixed_endian() {
        let col = column(ColumnType::Guid, 16);
        let Encoded::Fixed(b) = encode(
            &col,
            &Value::Guid("{00112233-4455-6677-8899-aabbccddeeff}".into()),
        )
        .unwrap() else {
            panic!()
        };
        assert_eq!(
            b,
            [
                0x33, 0x22, 0x11, 0x00, 0x55, 0x44, 0x77, 0x66, 0x88, 0x99, 0xAA, 0xBB, 0xCC, 0xDD,
                0xEE, 0xFF
            ]
        );
        assert_eq!(
            crate::data::format_guid(&b),
            "{00112233-4455-6677-8899-AABBCCDDEEFF}"
        );
    }

    #[test]
    fn encode_bad_guid_refused() {
        let col = column(ColumnType::Guid, 16);
        for s in [
            "",
            "00112233-4455-6677-8899-AABBCCDDEEFF",
            "{00112233-4455-6677-8899-AABBCCDDEEF}",
            "{00112233-4455-6677-8899-AABBCCDDEEFG}",
            "{0011223-34455-6677-8899-AABBCCDDEEFF}",
            "{00112233-4455-6677-8899-AABBCCDDEEFF-}",
        ] {
            assert!(
                refusal(&col, &Value::Guid(s.into())).contains("not a GUID"),
                "{s}"
            );
        }
    }

    #[test]
    fn encode_text_is_uncompressed_utf16() {
        let col = column(ColumnType::Text, 510);
        let Encoded::Var(b) = encode(&col, &Value::Text("Aé😀".into())).unwrap() else {
            panic!()
        };
        assert_eq!(b, [0x41, 0, 0xE9, 0, 0x3D, 0xD8, 0x00, 0xDE]);
        assert!(!b.starts_with(&[0xFF, 0xFE]));
        let back = crate::encoding::decode_text(&b, crate::encoding::TextEncoding::Unicode);
        assert_eq!(back.unwrap(), "Aé😀");
        assert_eq!(
            encode(&col, &Value::Text(String::new())).unwrap(),
            Encoded::Var(Vec::new())
        );
    }

    #[test]
    fn encode_text_256_chars_in_text_255_refused() {
        // Text(255) is 255 characters, 510 bytes.
        let col = column(ColumnType::Text, 510);
        assert!(encode(&col, &Value::Text("x".repeat(255))).is_ok());
        assert!(refusal(&col, &Value::Text("x".repeat(256))).contains("256 characters"));
        // The limit counts UTF-16 units: an emoji is two.
        let wide = format!("{}😀", "x".repeat(254));
        assert!(refusal(&col, &Value::Text(wide)).contains("256 characters"));
    }

    #[test]
    fn encode_refuses_leading_bom() {
        let bom = Value::Text("\u{FEFF}abc".into());
        assert!(refusal(&column(ColumnType::Text, 510), &bom).contains("U+FEFF"));
        assert!(refusal(&column(ColumnType::Memo, 0), &bom).contains("U+FEFF"));
        // Only the first unit matters.
        let col = column(ColumnType::Text, 510);
        assert!(encode(&col, &Value::Text("a\u{FEFF}".into())).is_ok());
    }

    #[test]
    fn encode_binary_is_limited_by_the_column() {
        let col = column(ColumnType::Binary, 4);
        assert_eq!(
            encode(&col, &Value::Binary(vec![1, 2, 3, 4])).unwrap(),
            Encoded::Var(vec![1, 2, 3, 4])
        );
        assert!(refusal(&col, &Value::Binary(vec![0; 5])).contains("5 bytes in a column of 4"));
    }

    #[test]
    fn encode_memo_and_ole_are_long_values() {
        assert_eq!(
            encode(&column(ColumnType::Memo, 0), &Value::Text("hi".into())).unwrap(),
            Encoded::Long(vec![b'h', 0, b'i', 0])
        );
        assert_eq!(
            encode(&column(ColumnType::Ole, 0), &Value::Binary(vec![9, 8])).unwrap(),
            Encoded::Long(vec![9, 8])
        );
    }

    #[test]
    fn encode_long_value_limit() {
        assert!(check_long_len(MAX_LONG, "data").is_ok());
        let err = check_long_len(MAX_LONG + 1, "data").unwrap_err();
        assert!(err.contains("1073741824 bytes of data"), "{err}");
    }

    #[test]
    fn value_variant_must_match_type() {
        let cases: Vec<(ColumnType, Value)> = vec![
            (ColumnType::Byte, Value::Int(1)),
            (ColumnType::Int, Value::Long(1)),
            (ColumnType::Long, Value::Int(1)),
            (ColumnType::Long, Value::Text("1".into())),
            (ColumnType::Float, Value::Double(1.0)),
            (ColumnType::Double, Value::Float(1.0)),
            (ColumnType::Money, Value::Numeric("1.0000".into())),
            (ColumnType::Numeric, Value::Money("1.0000".into())),
            (ColumnType::Timestamp, Value::Double(1.0)),
            (ColumnType::Guid, Value::Text("{}".into())),
            (ColumnType::Text, Value::Binary(vec![])),
            (ColumnType::Memo, Value::Binary(vec![])),
            (ColumnType::Binary, Value::Text("a".into())),
            (ColumnType::Ole, Value::Text("a".into())),
            (ColumnType::Boolean, Value::Byte(1)),
            (ColumnType::Text, Value::Bool(true)),
        ];
        for (ty, v) in cases {
            let why = refusal(&column(ty, 255), &v);
            assert!(why.contains("does not take"), "{ty:?} {v:?}: {why}");
        }
    }

    #[test]
    fn encode_refuses_types_outside_the_allowlist() {
        for (ty, v) in [
            (ColumnType::BigInt, Value::BigInt(1)),
            (
                ColumnType::DateTimeExtended,
                Value::DateTimeExtended("2021-06-14 22:45:12.3456789".into()),
            ),
            (ColumnType::Unknown(0x77), Value::Binary(vec![1])),
            (ColumnType::ComplexType, Value::Long(1)),
            // NULL included.
            (ColumnType::BigInt, Value::Null),
        ] {
            assert!(
                refusal(&column(ty, 8), &v).contains("not written"),
                "{ty:?}"
            );
        }
    }
}
