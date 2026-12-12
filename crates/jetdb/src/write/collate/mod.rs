// Port of the index-code table parsing and the text-key encoder of Jackcess's
// `GeneralLegacyIndexCodes.java` (and `GeneralIndexCodes.java`) and the table
// files they read; the encoder is in `encode.rs`.
//
// Copyright (c) 2008 Health Market Science, Inc. (GeneralLegacyIndexCodes.java)
// Copyright (c) 2011 James Ahlborn (GeneralIndexCodes.java)
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.
//
// Derived from https://github.com/jahlborn/jackcess at commit
// be0a2139b087a227d14cafd4ea231306a5a3a862; see NOTICE in this directory.

//! Text index-code tables of Jackcess (docs/write-plan-p3b.md, F7, E1).
//!
//! Four tables are embedded unmodified: the first 256 chars and the rest of the
//! BMP ("ext") for the legacy collation (General Legacy) and for the General
//! collation. This module parses them; `encode` holds the text-key encoder built
//! on them.

#![cfg_attr(not(test), expect(dead_code))]

use std::sync::OnceLock;

mod encode;
pub(super) mod proven;

#[cfg(test)]
pub(super) use encode::handler_for;
pub(super) use encode::{encode_text, units_from_raw, KeyError, Param};

const GENLEG: &str = include_str!("index_codes_genleg.txt");
const GEN: &str = include_str!("index_codes_gen.txt");
const EXT_GENLEG: &str = include_str!("index_codes_ext_genleg.txt");
const EXT_GEN: &str = include_str!("index_codes_ext_gen.txt");

/// Chars in a first-256 table.
const FIRST_LEN: usize = 256;
/// Chars in an ext table: U+0100..=U+FFFF without the 2 048 surrogates.
const EXT_LEN: usize = 0x1_0000 - 0x100 - 0x800;

/// Handler class of a char: the first letter of its table line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Handler {
    /// `S`: simple.
    Simple,
    /// `I`: international.
    Intl,
    /// `U`: unprintable.
    Unprint,
    /// `P`: unprintable, extended.
    UnprintExt,
    /// `Z`: international, extended ("crazy").
    IntlExt,
    /// `X`: ignored.
    Ignored,
}

/// One parsed table line (the code bytes of its handler class).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Code {
    Simple {
        inline: Vec<u8>,
    },
    Intl {
        inline: Vec<u8>,
        extra: Vec<u8>,
    },
    Unprint {
        unprintable: Vec<u8>,
    },
    UnprintExt {
        extra_modifier: u8,
    },
    IntlExt {
        inline: Vec<u8>,
        extra: Option<Vec<u8>>,
        /// `CRAZY_CODE_1` (0x02) if the third field is `1`, else `CRAZY_CODE_2` (0x03).
        crazy_flag: u8,
    },
    Ignored,
}

impl Code {
    pub(crate) fn handler(&self) -> Handler {
        match self {
            Code::Simple { .. } => Handler::Simple,
            Code::Intl { .. } => Handler::Intl,
            Code::Unprint { .. } => Handler::Unprint,
            Code::UnprintExt { .. } => Handler::UnprintExt,
            Code::IntlExt { .. } => Handler::IntlExt,
            Code::Ignored => Handler::Ignored,
        }
    }
}

/// Which of the four tables.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Table {
    LegacyFirst,
    GeneralFirst,
    LegacyExt,
    GeneralExt,
}

impl Table {
    fn text(self) -> &'static str {
        match self {
            Table::LegacyFirst => GENLEG,
            Table::GeneralFirst => GEN,
            Table::LegacyExt => EXT_GENLEG,
            Table::GeneralExt => EXT_GEN,
        }
    }

    fn expected_len(self) -> usize {
        match self {
            Table::LegacyFirst | Table::GeneralFirst => FIRST_LEN,
            Table::LegacyExt | Table::GeneralExt => EXT_LEN,
        }
    }

    fn slot(self) -> &'static OnceLock<Result<Vec<Code>, String>> {
        static GENLEG_CODES: OnceLock<Result<Vec<Code>, String>> = OnceLock::new();
        static GEN_CODES: OnceLock<Result<Vec<Code>, String>> = OnceLock::new();
        static EXT_GENLEG_CODES: OnceLock<Result<Vec<Code>, String>> = OnceLock::new();
        static EXT_GEN_CODES: OnceLock<Result<Vec<Code>, String>> = OnceLock::new();
        match self {
            Table::LegacyFirst => &GENLEG_CODES,
            Table::GeneralFirst => &GEN_CODES,
            Table::LegacyExt => &EXT_GENLEG_CODES,
            Table::GeneralExt => &EXT_GEN_CODES,
        }
    }

    /// The parsed table, parsed once. A malformed table is an `Err`.
    pub(crate) fn codes(self) -> Result<&'static [Code], String> {
        match self
            .slot()
            .get_or_init(|| parse_table(self.text(), self.expected_len()))
        {
            Ok(v) => Ok(v),
            Err(e) => Err(e.clone()),
        }
    }

    /// The code of a char, or `Ok(None)` for a char the table does not hold
    /// (a surrogate, or a char outside this table's range).
    pub(crate) fn code(self, c: u32) -> Result<Option<&'static Code>, String> {
        let codes = self.codes()?;
        let idx = match self {
            Table::LegacyFirst | Table::GeneralFirst => (c < 0x100).then_some(c as usize),
            Table::LegacyExt | Table::GeneralExt => ext_line(c),
        };
        Ok(idx.and_then(|i| codes.get(i)))
    }
}

/// Line of an ext table holding char `c`: char `0x100 + j` is line `j`, with
/// the surrogate block U+D800..=U+DFFF skipped.
fn ext_line(c: u32) -> Option<usize> {
    match c {
        0x100..=0xD7FF => Some((c - 0x100) as usize),
        0xE000..=0xFFFF => Some((c - 0x100 - 0x800) as usize),
        _ => None,
    }
}

fn parse_table(text: &str, expected: usize) -> Result<Vec<Code>, String> {
    let mut out = Vec::with_capacity(expected);
    for (i, line) in text.lines().enumerate() {
        out.push(parse_line(line).map_err(|e| format!("index codes line {}: {e}", i + 1))?);
    }
    if out.len() != expected {
        return Err(format!(
            "index codes table has {} lines, expected {expected}",
            out.len()
        ));
    }
    Ok(out)
}

/// Port of `parseCodes` and the `parseXxxCodes` of the Java: the first char is
/// the handler class, the rest comma-separated hex fields.
fn parse_line(line: &str) -> Result<Code, String> {
    let mut chars = line.chars();
    let class = chars.next().ok_or("empty line")?;
    let fields: Vec<&str> = chars.as_str().split(',').collect();
    let one_field = |what: &str| -> Result<&str, String> {
        match fields.as_slice() {
            [f] => Ok(f),
            _ => Err(format!("{what}: expected 1 field, got {}", fields.len())),
        }
    };
    match class {
        'S' => Ok(Code::Simple {
            inline: hex_bytes(one_field("S")?, true)?.unwrap_or_default(),
        }),
        'I' => match fields.as_slice() {
            [inline, extra] => Ok(Code::Intl {
                inline: hex_bytes(inline, true)?.unwrap_or_default(),
                extra: hex_bytes(extra, true)?.unwrap_or_default(),
            }),
            _ => Err(format!("I: expected 2 fields, got {}", fields.len())),
        },
        'U' => Ok(Code::Unprint {
            unprintable: hex_bytes(one_field("U")?, true)?.unwrap_or_default(),
        }),
        'P' => {
            let bytes = hex_bytes(one_field("P")?, true)?.unwrap_or_default();
            match bytes.as_slice() {
                [b] => Ok(Code::UnprintExt { extra_modifier: *b }),
                _ => Err(format!("P: expected 1 byte, got {}", bytes.len())),
            }
        }
        'Z' => match fields.as_slice() {
            [inline, extra, flag] => Ok(Code::IntlExt {
                inline: hex_bytes(inline, true)?.unwrap_or_default(),
                extra: hex_bytes(extra, false)?,
                crazy_flag: if *flag == "1" { 0x02 } else { 0x03 },
            }),
            _ => Err(format!("Z: expected 3 fields, got {}", fields.len())),
        },
        'X' => Ok(Code::Ignored),
        other => Err(format!("unknown handler class {other:?}")),
    }
}

/// Port of `codesToBytes`: a hex string, a stripped leading 0 restored.
/// An empty string is `Err` if `required`, else `None`.
fn hex_bytes(s: &str, required: bool) -> Result<Option<Vec<u8>>, String> {
    if s.is_empty() {
        return if required {
            Err("empty code bytes".to_string())
        } else {
            Ok(None)
        };
    }
    let padded;
    let s = if !s.len().is_multiple_of(2) {
        padded = format!("0{s}");
        padded.as_str()
    } else {
        s
    };
    let mut out = Vec::with_capacity(s.len() / 2);
    for pair in s.as_bytes().chunks(2) {
        let hi = hex_digit(pair[0])?;
        let lo = hex_digit(pair[1])?;
        out.push(hi << 4 | lo);
    }
    Ok(Some(out))
}

fn hex_digit(b: u8) -> Result<u8, String> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(format!("bad hex digit {:?}", b as char)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha1::{Digest, Sha1};

    fn git_blob_sha1(bytes: &[u8]) -> String {
        let mut h = Sha1::new();
        h.update(format!("blob {}\0", bytes.len()).as_bytes());
        h.update(bytes);
        h.finalize().iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn collate_tables_match_upstream_sha() {
        let expected = [
            (GENLEG, "485e1cb4f638d9ec9d4f415817bd3e9ffb77662f"),
            (GEN, "76117e1a1c5aa4fafee2e15e7c8b6683281c9e0a"),
            (EXT_GENLEG, "6ba29d86439c3b71f2f49ec720d50ba7cbcd1c18"),
            (EXT_GEN, "3bb99c0039214968e16e86f49c588e7491174c81"),
        ];
        for (text, sha) in expected {
            assert_eq!(git_blob_sha1(text.as_bytes()), sha);
        }
    }

    /// Counts per class, in the order S, I, U, P, Z, X.
    fn counts(t: Table) -> (usize, [usize; 6]) {
        let codes = t.codes().expect("table parses");
        let mut n = [0usize; 6];
        for c in codes {
            n[match c.handler() {
                Handler::Simple => 0,
                Handler::Intl => 1,
                Handler::Unprint => 2,
                Handler::UnprintExt => 3,
                Handler::IntlExt => 4,
                Handler::Ignored => 5,
            }] += 1;
        }
        (codes.len(), n)
    }

    #[test]
    fn collate_tables_parse_with_expected_classes() {
        assert_eq!(counts(Table::LegacyFirst), (256, [134, 59, 62, 0, 0, 1]));
        assert_eq!(counts(Table::GeneralFirst), (256, [133, 92, 29, 0, 0, 2]));
        assert_eq!(
            counts(Table::LegacyExt),
            (63_232, [41_641, 1_792, 37, 306, 276, 19_180])
        );
        assert_eq!(
            counts(Table::GeneralExt),
            (63_232, [48_515, 8_871, 22, 459, 294, 5_071])
        );
    }

    #[test]
    fn collate_ext_table_skips_surrogate_block() {
        assert_eq!(ext_line(0xD7FF), Some(0xD6FF));
        assert_eq!(ext_line(0xE000), Some(0xD700));
        assert_eq!(ext_line(0xFFFF), Some(EXT_LEN - 1));
        assert_eq!(ext_line(0x100), Some(0));
        assert_eq!(ext_line(0xD800), None);
        assert_eq!(ext_line(0xDFFF), None);
        for t in [Table::LegacyExt, Table::GeneralExt] {
            let lo = t.code(0xD7FF).unwrap().expect("U+D7FF");
            let hi = t.code(0xE000).unwrap().expect("U+E000");
            let codes = t.codes().unwrap();
            assert!(std::ptr::eq(lo, &codes[0xD6FF]));
            assert!(std::ptr::eq(hi, &codes[0xD700]));
            assert!(t.code(0xD800).unwrap().is_none());
        }
    }

    #[test]
    fn collate_malformed_lines_are_errors() {
        assert!(parse_line("").is_err());
        assert!(parse_line("Q1").is_err());
        assert!(parse_line("S").is_err());
        assert!(parse_line("SZZ").is_err());
        assert!(parse_line("I4A").is_err());
        assert!(parse_line("P0102").is_err());
        assert!(parse_line("Z7F02,").is_err());
        assert!(parse_table("S1\n", 2).is_err());
        assert_eq!(parse_line("X"), Ok(Code::Ignored));
        // a stripped leading 0 is restored
        assert_eq!(
            parse_line("U3"),
            Ok(Code::Unprint {
                unprintable: vec![3]
            })
        );
    }
}
