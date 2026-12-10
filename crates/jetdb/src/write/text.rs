//! The text form of a value: what `jetdb export` prints for it by default,
//! and the reading of that text back into a value of a column.

use super::encode::{guid_bytes, hex_bytes, money_raw, numeric_bytes};
use super::WriteError;
use crate::csv::{self, CsvOptions};
use crate::data::{format_guid, Value};
use crate::format::ColumnType;
use crate::money;
use crate::table::ColumnDef;

/// The text of `value` as `jetdb export` writes it by default, without the
/// quotes of a CSV field; `None` for NULL, which the export leaves empty.
///
/// A Date/Time is written to the second.
pub fn value_text(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        other => Some(csv::plain_value(other, &CsvOptions::default())),
    }
}

/// The value of the column `col` that `text` is the text of, the inverse of
/// [`value_text`]. A Currency or Decimal value comes back with all its
/// fraction digits, as a column holds it.
///
/// Refuses a text that is not a value of the type of the column, one it
/// cannot hold, and a column of a type that is not written. The limits of the
/// column (length, precision) are those of the writer, not of this.
pub fn parse_value(col: &ColumnDef, text: &str) -> Result<Value, WriteError> {
    let ty = col.col_type;
    let bad = |why: String| {
        Err(WriteError::Unsupported(format!(
            "column {}: {why}",
            col.name
        )))
    };
    let number = |e: String| bad(format!("{text:?}: {e}"));
    match ty {
        ColumnType::Boolean => match text {
            "1" => Ok(Value::Bool(true)),
            "0" => Ok(Value::Bool(false)),
            t if t.eq_ignore_ascii_case("true") => Ok(Value::Bool(true)),
            t if t.eq_ignore_ascii_case("false") => Ok(Value::Bool(false)),
            _ => bad(format!(
                "{text:?} is not a Yes/No value (1, 0, TRUE, FALSE)"
            )),
        },
        ColumnType::Byte => text
            .parse()
            .map(Value::Byte)
            .or_else(|e| number(format!("not a Byte (0 to 255): {e}"))),
        ColumnType::Int => text
            .parse()
            .map(Value::Int)
            .or_else(|e| number(format!("not an Int (-32768 to 32767): {e}"))),
        ColumnType::Long => text
            .parse()
            .map(Value::Long)
            .or_else(|e| number(format!("not a Long: {e}"))),
        ColumnType::Float => match text.parse::<f32>() {
            Ok(v) if v.is_finite() => Ok(Value::Float(v)),
            _ => number("not a finite number".into()),
        },
        ColumnType::Double => match text.parse::<f64>() {
            Ok(v) if v.is_finite() => Ok(Value::Double(v)),
            _ => number("not a finite number".into()),
        },
        ColumnType::Money => match money_raw(text) {
            Ok(raw) => Ok(Value::Money(money::money_to_string(&raw.to_le_bytes()))),
            Err(e) => bad(e),
        },
        ColumnType::Numeric => match numeric_bytes(text, col.scale, None) {
            Ok(b) => Ok(Value::Numeric(money::numeric_to_string(&b, col.scale))),
            Err(e) => bad(e),
        },
        ColumnType::Timestamp => parse_timestamp(text).map(Value::Timestamp).or_else(bad),
        ColumnType::Guid => match guid_bytes(text) {
            Ok(b) => Ok(Value::Guid(format_guid(&b))),
            Err(e) => bad(e),
        },
        ColumnType::Text | ColumnType::Memo => Ok(Value::Text(text.to_string())),
        ColumnType::Binary | ColumnType::Ole => match hex_bytes(text.as_bytes()) {
            Some(b) => Ok(Value::Binary(b)),
            None => bad("binary data is an even number of hex digits".into()),
        },
        _ => bad(format!("{ty:?} columns are not written")),
    }
}

/// Days from 1970-01-01 to the Access epoch 1899-12-30, negated.
const UNIX_TO_ACCESS: i64 = 25_569;

/// The Access day of a civil date (proleptic Gregorian).
fn access_day(year: i64, month: i64, day: i64) -> i64 {
    // Days from civil, after Howard Hinnant.
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468 + UNIX_TO_ACCESS
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// The timestamp of `YYYY-MM-DD` or `YYYY-MM-DD HH:MM:SS`, in the years 100
/// to 9999. Before the epoch the time of day counts forward from the date,
/// so the value is the day minus the fraction (`timestamp.rs`).
fn parse_timestamp(text: &str) -> Result<f64, String> {
    let bad = || format!("{text:?} is not a date like 2003-01-31 or 2003-01-31 14:30:00");
    let (date, time) = match text.split_once(' ') {
        Some((d, t)) => (d, Some(t)),
        None => (text, None),
    };
    // Fields of exactly `lens` digits, split at `sep`.
    let fields = |s: &str, sep: char, lens: &[usize]| -> Option<Vec<i64>> {
        let parts: Vec<&str> = s.split(sep).collect();
        if parts.len() != lens.len() {
            return None;
        }
        parts
            .iter()
            .zip(lens)
            .map(|(p, &n)| {
                (p.len() == n && p.bytes().all(|b| b.is_ascii_digit()))
                    .then(|| p.parse().ok())
                    .flatten()
            })
            .collect()
    };
    let d = fields(date, '-', &[4, 2, 2]).ok_or_else(bad)?;
    let (year, month, day) = (d[0], d[1], d[2]);
    if !(100..=9999).contains(&year)
        || !(1..=12).contains(&month)
        || !(1..=days_in_month(year, month)).contains(&day)
    {
        return Err(format!("{text:?} is not a date of the years 100 to 9999"));
    }
    let secs = match time {
        None => 0,
        Some(t) => {
            let t = fields(t, ':', &[2, 2, 2]).ok_or_else(bad)?;
            if t[0] > 23 || t[1] > 59 || t[2] > 59 {
                return Err(format!("{text:?} is not a time of day"));
            }
            t[0] * 3600 + t[1] * 60 + t[2]
        }
    };
    let days = access_day(year, month, day);
    let frac = secs as f64 / 86_400.0;
    Ok(if days < 0 {
        days as f64 - frac
    } else {
        days as f64 + frac
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::super::encode::{corpus::for_each_value, encode};
    use super::super::rows::Encoded;
    use super::*;
    use crate::timestamp::timestamp_to_parts;

    fn column(col_type: ColumnType) -> ColumnDef {
        ColumnDef {
            name: "c".to_string(),
            col_type,
            col_num: 0,
            var_col_num: 0,
            fixed_offset: 0,
            col_size: 255,
            flags: 0,
            is_fixed: col_type.fixed_size().is_some(),
            scale: 0,
            precision: 0,
            is_calculated: false,
            display_index: 0,
            complex_id: None,
        }
    }

    fn parse_err(ty: ColumnType, text: &str) -> String {
        match parse_value(&column(ty), text) {
            Err(WriteError::Unsupported(why)) => why,
            other => panic!("{text:?}: expected a refusal, got {other:?}"),
        }
    }

    #[test]
    fn text_roundtrip_corpus_values() {
        let mut seen: BTreeMap<String, usize> = BTreeMap::new();
        let mut failures = Vec::new();
        for_each_value(|col, v, _| {
            // The decoder can give these for a broken file; they have no text
            // that reads back.
            let unreadable = match v {
                Value::Float(x) => !x.is_finite(),
                Value::Double(x) => !x.is_finite(),
                Value::Timestamp(ts) => {
                    timestamp_to_parts(*ts) == (1899, 12, 30, 0, 0, 0) && ts.abs() >= 1.0
                }
                _ => false,
            };
            if unreadable {
                return;
            }
            let text = value_text(v).expect("a non-NULL value has a text");
            let back = parse_value(col, &text);
            // A Date/Time is written to the second.
            let same = match (v, &back) {
                (Value::Timestamp(a), Ok(Value::Timestamp(b))) => {
                    timestamp_to_parts(*a) == timestamp_to_parts(*b)
                }
                (a, Ok(b)) => a == b,
                _ => false,
            };
            if same {
                *seen.entry(format!("{:?}", col.col_type)).or_default() += 1;
            } else if failures.len() < 10 {
                failures.push(format!("{:?} {v:?} -> {text:?} -> {back:?}", col.col_type));
            }
        });
        println!("round trips: {seen:?}");
        assert!(failures.is_empty(), "{failures:#?}");
        for kind in [
            "Byte",
            "Int",
            "Long",
            "Float",
            "Double",
            "Money",
            "Timestamp",
            "Guid",
            "Text",
            "Memo",
            "Binary",
        ] {
            assert!(seen.get(kind).copied().unwrap_or(0) > 20, "{kind}");
        }
    }

    #[test]
    fn text_is_written_uncompressed() {
        let col = column(ColumnType::Text);
        let v = parse_value(&col, "plain ASCII").unwrap();
        let Encoded::Var(b) = encode(&col, &v).unwrap() else {
            panic!()
        };
        let expected: Vec<u8> = "plain ASCII"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        assert_eq!(b, expected);
        assert_ne!(b[..2], [0xFF, 0xFE]);
        // A Memo takes the same bytes as a long value.
        let memo = column(ColumnType::Memo);
        assert_eq!(encode(&memo, &v).unwrap(), Encoded::Long(expected));
    }

    #[test]
    fn text_of_each_type_is_the_export_text() {
        assert_eq!(value_text(&Value::Null), None);
        assert_eq!(value_text(&Value::Bool(true)).as_deref(), Some("1"));
        assert_eq!(value_text(&Value::Bool(false)).as_deref(), Some("0"));
        assert_eq!(value_text(&Value::Long(-7)).as_deref(), Some("-7"));
        assert_eq!(value_text(&Value::Double(0.5)).as_deref(), Some("0.5"));
        assert_eq!(value_text(&Value::Text(String::new())).as_deref(), Some(""));
        assert_eq!(
            value_text(&Value::Binary(vec![0xCA, 0x0F])).as_deref(),
            Some("ca0f")
        );
        assert_eq!(
            value_text(&Value::Timestamp(37622.0)).as_deref(),
            Some("2003-01-01")
        );
        assert_eq!(
            value_text(&Value::Timestamp(37622.5)).as_deref(),
            Some("2003-01-01 12:00:00")
        );
        assert_eq!(
            value_text(&Value::Money("1.5000".into())).as_deref(),
            Some("1.5000")
        );
    }

    #[test]
    fn text_parse_timestamp_matches_the_decoder() {
        let ts = |s: &str| match parse_value(&column(ColumnType::Timestamp), s) {
            Ok(Value::Timestamp(t)) => t,
            other => panic!("{s}: {other:?}"),
        };
        assert_eq!(ts("1899-12-30"), 0.0);
        assert_eq!(ts("1970-01-01"), 25_569.0);
        assert_eq!(ts("2003-01-01 12:00:00"), 37_622.5);
        assert_eq!(ts("0100-01-01"), -657_434.0);
        assert_eq!(ts("9999-12-31"), 2_958_465.0);
        // Before the epoch the time of day counts forward (`timestamp.rs`).
        assert_eq!(ts("1899-12-29 06:00:00"), -1.25);
        assert_eq!(ts("1899-12-29"), -1.0);
        assert_eq!(ts("2000-02-29"), 36_585.0);
        // Every minute of a few days, in both directions, reads back.
        for base in ["1899-12-28", "1899-12-29", "1899-12-30", "1899-12-31"] {
            for h in [0, 1, 6, 12, 23] {
                for (m, s) in [(0, 0), (59, 59), (30, 1)] {
                    let text = format!("{base} {h:02}:{m:02}:{s:02}");
                    let t = ts(&text);
                    let (y, mo, d, hh, mm, ss) = timestamp_to_parts(t);
                    let shown = format!("{y:04}-{mo:02}-{d:02} {hh:02}:{mm:02}:{ss:02}");
                    assert_eq!(shown, text);
                    assert_eq!(
                        value_text(&Value::Timestamp(t)).unwrap(),
                        if (h, m, s) == (0, 0, 0) {
                            base.to_string()
                        } else {
                            text
                        }
                    );
                }
            }
        }
    }

    #[test]
    fn text_parse_year_10000_refused() {
        let why = parse_err(ColumnType::Timestamp, "10000-01-01");
        assert!(why.contains("not a date"), "{why}");
        for s in [
            "9999-13-01",
            "0099-12-31",
            "2001-02-29",
            "2001-04-31",
            "2001-01-01 24:00:00",
            "2001-01-01 12:60:00",
            "2001-1-1",
            "2001-01-01T12:00:00",
            "2001-01-01 12:00",
            "",
        ] {
            parse_err(ColumnType::Timestamp, s);
        }
    }

    #[test]
    fn text_parse_byte_256_refused() {
        assert_eq!(
            parse_value(&column(ColumnType::Byte), "255").unwrap(),
            Value::Byte(255)
        );
        assert!(parse_err(ColumnType::Byte, "256").contains("Byte"));
        assert!(parse_err(ColumnType::Byte, "-1").contains("Byte"));
        assert!(parse_err(ColumnType::Byte, "").contains("Byte"));
    }

    #[test]
    fn text_parse_int_32768_refused() {
        let col = column(ColumnType::Int);
        assert_eq!(parse_value(&col, "-32768").unwrap(), Value::Int(i16::MIN));
        assert_eq!(parse_value(&col, "32767").unwrap(), Value::Int(i16::MAX));
        assert!(parse_err(ColumnType::Int, "32768").contains("Int"));
        assert!(parse_err(ColumnType::Int, "-32769").contains("Int"));
        assert!(parse_err(ColumnType::Long, "2147483648").contains("Long"));
    }

    #[test]
    fn text_parse_nan_and_infinity_refused() {
        for ty in [ColumnType::Float, ColumnType::Double] {
            for s in ["NaN", "inf", "-inf", "infinity", "1e999", "x"] {
                assert!(parse_err(ty, s).contains("finite"), "{ty:?} {s}");
            }
        }
        assert_eq!(
            parse_value(&column(ColumnType::Double), "-1.5e3").unwrap(),
            Value::Double(-1500.0)
        );
    }

    #[test]
    fn text_parse_currency_five_decimals_refused() {
        let col = column(ColumnType::Money);
        assert!(parse_err(ColumnType::Money, "1.00000").contains("5 fraction digits"));
        // Fewer digits come back padded, as a column holds them.
        assert_eq!(
            parse_value(&col, "12.5").unwrap(),
            Value::Money("12.5000".into())
        );
        assert_eq!(
            parse_value(&col, "-3").unwrap(),
            Value::Money("-3.0000".into())
        );
    }

    #[test]
    fn text_parse_decimal_takes_the_scale_of_the_column() {
        let col = ColumnDef {
            scale: 3,
            precision: 10,
            ..column(ColumnType::Numeric)
        };
        assert_eq!(
            parse_value(&col, "1.5").unwrap(),
            Value::Numeric("1.500".into())
        );
        assert_eq!(
            parse_value(&col, "-0.001").unwrap(),
            Value::Numeric("-0.001".into())
        );
        assert_eq!(
            parse_value(&col, "-0").unwrap(),
            Value::Numeric("0.000".into())
        );
        assert!(parse_value(&col, "1.0005").is_err());
    }

    #[test]
    fn text_parse_bad_guid_refused() {
        for s in [
            "not a guid",
            "{0011223-34455-6677-8899-AABBCCDDEEFF}",
            "{00112233-4455-6677-8899-AABBCCDDEEFG}",
            "00112233-4455-6677-8899-AABBCCDDEEFF",
        ] {
            assert!(parse_err(ColumnType::Guid, s).contains("not a GUID"), "{s}");
        }
        assert_eq!(
            parse_value(
                &column(ColumnType::Guid),
                "{0a1b2c3d-4e5f-6071-8293-a4b5c6d7e8f9}"
            )
            .unwrap(),
            Value::Guid("{0A1B2C3D-4E5F-6071-8293-A4B5C6D7E8F9}".into())
        );
    }

    #[test]
    fn text_parse_odd_hex_refused() {
        for ty in [ColumnType::Binary, ColumnType::Ole] {
            assert!(parse_err(ty, "abc").contains("even number of hex digits"));
            assert!(parse_err(ty, "zz").contains("hex digits"));
            assert_eq!(parse_value(&column(ty), "").unwrap(), Value::Binary(vec![]));
            assert_eq!(
                parse_value(&column(ty), "00Ff").unwrap(),
                Value::Binary(vec![0, 255])
            );
        }
    }

    #[test]
    fn text_parse_boolean_and_types_outside_the_allowlist() {
        let col = column(ColumnType::Boolean);
        assert_eq!(parse_value(&col, "1").unwrap(), Value::Bool(true));
        assert_eq!(parse_value(&col, "FALSE").unwrap(), Value::Bool(false));
        assert!(parse_err(ColumnType::Boolean, "2").contains("Yes/No"));
        for ty in [
            ColumnType::BigInt,
            ColumnType::DateTimeExtended,
            ColumnType::Unknown(9),
            ColumnType::ComplexType,
        ] {
            assert!(parse_err(ty, "1").contains("not written"));
        }
    }
}
