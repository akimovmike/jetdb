// Port of `writeNonNullIndexTextValue` and everything it calls in Jackcess's
// `GeneralLegacyIndexCodes.java`, plus the surrogate handlers of
// `GeneralIndexCodes.java`, and the descending flip of `IndexData.java`.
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

//! The text-key encoder (docs/write-plan-p3b.md, F1-F4, Semantics 1 and 3, X9).
//!
//! `encode_text` writes everything of a non-null Text key *after* the flag
//! byte (the caller writes `0x7F`/`0x80`): the inline codes, `END_TEXT`, the
//! optional sections, and the closing `0x00`. Each census-A parameter the
//! output depends on is passed to a `report` callback at the point it is
//! used, so the one admission chokepoint (`keys::encode`, T3) can bound it.
//!
//! Java `byte` arithmetic is kept: the P modifier wraps (`wrapping_add`).

use std::borrow::Cow;

use super::{Code, Table};
use crate::encoding::TextEncoding;
use crate::write::keys::Collation;

/// Why a text value has no key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct KeyError(pub String);

/// The census-A parameters the encoder reports (docs/write-plan-p3b.md, X9).
/// `EntryLen` and `Composite` are reported by the caller, not here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Param {
    /// A1/A10/A12: every UTF-16 unit looked up (the value is the unit).
    Unit,
    /// A2/A3: `charOffset` of a unit that writes an extra code.
    IOffset,
    /// A3: length of the extra-code stream after the trailing trim.
    ExtraLen,
    /// A3: how a P modifier lands: 0 = new prefix byte at offset 0 of an
    /// empty stream, 1 = adds to an existing last byte, 2 = adds to a fill
    /// byte (the last byte of the stream is a 0x02 placeholder). Reported a
    /// second time as 3 when the addition wraps the byte to 0x00: the only way
    /// a 0x00 gets into the extra codes, and so the only way one ascending key
    /// becomes a proper prefix of another (F6). Kept out of the proven set.
    PCase,
    /// A4: position written in an unprintable code.
    UPos,
    /// A4: number of unprintable codes.
    UCount,
    /// A5: number of chars on the crazy path (before the CODE_2 trim).
    ZRun,
    /// A6: bit 1 extra codes, 2 crazy codes, 4 unprintable codes, 8 every
    /// crazy code trimmed away.
    Sections,
    /// A9: reported by the caller.
    EntryLen,
    /// A13: reported by the caller.
    Composite,
    /// A9: reported by the caller: 1 when the whole entry is over 510 bytes
    /// and is cut to 508 bytes and a digest (F21), else 0.
    Truncated,
    /// A2: reported before each extra or unprintable code: how many places
    /// its position (the fill before an extra code, the unprintable position)
    /// is from the one Jackcess's count gives (one place per unit, one extra
    /// char per unit with extra bytes; see `advance` for ours). 0 keys the
    /// value the way Jackcess does.
    Positions,
}

const END_TEXT: u8 = 0x01;
const END_EXTRA_TEXT: u8 = 0x00;
/// Value of a char with no extra code, in the extra-code stream.
const INTERNATIONAL_EXTRA_PLACEHOLDER: u8 = 0x02;
const UNPRINTABLE_COUNT_START: i64 = 7;
const UNPRINTABLE_COUNT_MULTIPLIER: i64 = 4;
const UNPRINTABLE_OFFSET_FLAGS: i64 = 0x8000;
const UNPRINTABLE_MIDFIX: u8 = 0x06;
const CRAZY_CODE_START: u8 = 0x80;
const CRAZY_CODE_2: u8 = 0x03;
const CRAZY_CODES_SUFFIX_START: u8 = 0xFF;
const CRAZY_CODES_SUFFIX_MIDFIX: u8 = 0x02;
const CRAZY_CODES_SUFFIX_SEPARATOR: u8 = 0xFF;
const CRAZY_CODES_SUFFIX_REPEAT: u8 = 0x80;
const CRAZY_CODES_PER_SUFFIX_REPEAT: usize = 7;
const CRAZY_CODES_UNPRINT_SUFFIX: u8 = 0xFF;
/// `MAX_TEXT_INDEX_CHAR_LENGTH`: 255 * 2 bytes / 2 bytes per unit.
const MAX_TEXT_INDEX_CHAR_LENGTH: usize = 255;

// GeneralIndexCodes.java:27-130, the surrogate weights of the General sort.
const HIGH_SURROGATE_PLANE2_START: u16 = 0xD840;
const HIGH_SURROGATE_UNWEIGHTED_START: u16 = 0xD880;
const HIGH_SURROGATE_HIGH_PLANES_START: u16 = 0xDB80;
const HIGH_SURROGATE_PLANE1_OFFSET: i32 = -10238;
const HIGH_SURROGATE_PLANE2_OFFSET: i32 = 9666;
const HIGH_SURROGATE_HIGH_PLANES_OFFSET: i32 = 9090;
const SURROGATE_EXTRA_BYTE: u8 = 0x3F;
const HIGH_SURROGATE_EXTRA_BYTE: u8 = 0x3E;

/// The code of one unit under a collation: the first-256 table, the ext
/// table, or for a surrogate the legacy "ignored" / General's computed
/// handler. A malformed table is an `Err`.
///
/// A General surrogate handler (type SURROGATE in the Java) has inline bytes,
/// one extra byte and nothing else, which the encoder treats exactly like an
/// `I` handler, so it is returned as `Code::Intl`.
pub(crate) fn handler_for(coll: Collation, unit: u16) -> Result<Cow<'static, Code>, KeyError> {
    let (first, ext) = match coll {
        Collation::GenLegacy => (Table::LegacyFirst, Table::LegacyExt),
        Collation::General => (Table::GeneralFirst, Table::GeneralExt),
    };
    let c = u32::from(unit);
    if (0xD800..=0xDFFF).contains(&unit) {
        return Ok(match coll {
            Collation::GenLegacy => Cow::Owned(Code::Ignored),
            Collation::General => Cow::Owned(general_surrogate(unit)),
        });
    }
    let table = if c < 0x100 { first } else { ext };
    match table.code(c) {
        Ok(Some(code)) => Ok(Cow::Borrowed(code)),
        Ok(None) => Err(KeyError(format!("no index code for U+{unit:04X}"))),
        Err(e) => Err(KeyError(e)),
    }
}

/// `GeneralIndexCodes.getSurrogateCharHandler` and the handlers it returns.
fn general_surrogate(unit: u16) -> Code {
    let c = i32::from(unit);
    let (idx, extra) = if (0xDC00..=0xDFFF).contains(&unit) {
        // low surrogate: piecewise over its position in the 1024-char block
        let char_offset = (c - 0xDC00) % 1024;
        let idx_offset = if char_offset < 8 {
            9992
        } else if char_offset < 8 + 254 {
            9990
        } else if char_offset < 8 + 254 + 254 {
            9988
        } else if char_offset < 8 + 254 + 254 + 254 {
            9986
        } else {
            9984
        };
        (c - idx_offset, SURROGATE_EXTRA_BYTE)
    } else if unit < HIGH_SURROGATE_PLANE2_START {
        (c + HIGH_SURROGATE_PLANE1_OFFSET, SURROGATE_EXTRA_BYTE)
    } else if unit < HIGH_SURROGATE_UNWEIGHTED_START {
        (c + HIGH_SURROGATE_PLANE2_OFFSET, HIGH_SURROGATE_EXTRA_BYTE)
    } else if unit < HIGH_SURROGATE_HIGH_PLANES_START {
        return Code::Ignored;
    } else {
        (
            c + HIGH_SURROGATE_HIGH_PLANES_OFFSET,
            HIGH_SURROGATE_EXTRA_BYTE,
        )
    };
    // `toInlineBytes`: big-endian, `(byte)` casts keep the low 8 bits
    Code::Intl {
        inline: vec![(idx >> 8) as u8, idx as u8],
        extra: vec![extra],
    }
}

/// `ExtraCodesStream`: the extra-code bytes plus the char count and the
/// length of an "unprintable prefix".
#[derive(Default)]
struct ExtraCodes {
    bytes: Vec<u8>,
    num_chars: usize,
    unprintable_prefix_len: usize,
    /// The last byte of `bytes` is a 0x02 placeholder (maybe modified by P).
    last_is_fill: bool,
}

/// What a handler offers (the getters of the Java `CharHandler`).
struct CodeParts<'a> {
    inline: Option<&'a [u8]>,
    extra: Option<&'a [u8]>,
    modifier: u8,
    unprint: Option<&'a [u8]>,
    crazy_flag: u8,
}

impl<'a> CodeParts<'a> {
    fn of(code: &'a Code) -> Self {
        let mut p = CodeParts {
            inline: None,
            extra: None,
            modifier: 0,
            unprint: None,
            crazy_flag: 0,
        };
        match code {
            Code::Simple { inline } => p.inline = Some(inline),
            Code::Intl { inline, extra } => {
                p.inline = Some(inline);
                p.extra = Some(extra);
            }
            Code::Unprint { unprintable } => p.unprint = Some(unprintable),
            Code::UnprintExt { extra_modifier } => p.modifier = *extra_modifier,
            Code::IntlExt {
                inline,
                extra,
                crazy_flag,
            } => {
                p.inline = Some(inline);
                p.extra = extra.as_deref();
                p.crazy_flag = *crazy_flag;
            }
            Code::Ignored => {}
        }
        p
    }
}

/// `usize` to a report value, saturating.
/// How far an inline code moves Access's two positions: `(elements,
/// words)`. Extra codes are placed by element, unprintable codes by word;
/// Jackcess moves both by one per unit. A General element is 2 bytes, or 4
/// when it starts with 0xFD; a word is 2 bytes. A GenLegacy letter byte
/// (0x38..0x70) followed by another letter byte (0x30..0x80) is a 1-byte
/// element, any other byte starts a 2-byte one, and a word is an element.
/// Fitted on Access's keys of every swept unit; the GenLegacy byte ranges
/// are not the only ones that fit, and only proven units reach the encoder.
fn advance(coll: Collation, inline: &[u8]) -> (usize, usize) {
    let (mut elements, mut i) = (0, 0);
    while i < inline.len() {
        i += match coll {
            Collation::General if inline[i] == 0xFD => 4,
            Collation::General => 2,
            Collation::GenLegacy => {
                let letter = (0x38..0x70).contains(&inline[i]);
                match inline.get(i + 1) {
                    Some(next) if !(letter && (0x30..0x80).contains(next)) => 2,
                    _ => 1,
                }
            }
        };
        elements += 1;
    }
    let words = match coll {
        Collation::General => inline.len().div_ceil(2),
        Collation::GenLegacy => elements,
    };
    (elements.max(1), words.max(1))
}

fn rv(v: usize) -> u32 {
    u32::try_from(v).unwrap_or(u32::MAX)
}

/// Drop trailing bytes in `min..=max` (`ByteStream.trimTrailing`, unsigned).
fn trim_trailing(bytes: &mut Vec<u8>, min: u8, max: u8) {
    while let Some(&b) = bytes.last() {
        if (min..=max).contains(&b) {
            bytes.pop();
        } else {
            break;
        }
    }
}

/// Append the key of a non-null Text value, after the flag byte the caller
/// wrote, through the closing `0x00` (F1-F4). `units` are the stored UTF-16
/// units; this cuts them to 255 and drops trailing U+0020 itself.
///
/// Descending (`IndexData` `flipBytes` over `prevLength`, which is the length
/// after the flag): a `0x00` is appended, every byte written by this call is
/// flipped, and an unflipped `0x00` is appended. An empty value is `01 00`
/// ascending and `FE FF 00` descending (flag not included).
///
/// Every census-A parameter used is passed to `report` as it is used; an
/// `Err` from `report` aborts, with `out` restored to its length at entry.
pub(crate) fn encode_text(
    units: &[u16],
    coll: Collation,
    ascending: bool,
    report: &mut dyn FnMut(Param, u32) -> Result<(), KeyError>,
    out: &mut Vec<u8>,
) -> Result<(), KeyError> {
    let start = out.len();
    let r = encode_body(units, coll, ascending, report, out, start);
    if r.is_err() {
        out.truncate(start);
    }
    r
}

fn encode_body(
    units: &[u16],
    coll: Collation,
    ascending: bool,
    report: &mut dyn FnMut(Param, u32) -> Result<(), KeyError>,
    out: &mut Vec<u8>,
    start: usize,
) -> Result<(), KeyError> {
    // `toIndexCharSequence` (:701-725): cut to 255 units first (a surrogate
    // pair may be split), then drop trailing U+0020.
    let mut len = units.len().min(MAX_TEXT_INDEX_CHAR_LENGTH);
    while len > 0 && units[len - 1] == 0x20 {
        len -= 1;
    }
    let units = &units[..len];

    let mut extra_codes: Option<ExtraCodes> = None;
    let mut unprintable_codes: Option<Vec<u8>> = None;
    let mut unprintable_count = 0usize;
    let mut crazy_codes: Option<Vec<u8>> = None;
    let mut char_offset = 0usize;
    let mut word_offset = 0usize;
    // Jackcess's offsets: one place per unit with inline codes, one extra
    // char per unit with extra bytes. `Param::Positions` is how far a code's
    // position is from the one these give.
    let mut jack_offset = 0usize;
    let mut jack_chars = 0usize;

    for &unit in units {
        report(Param::Unit, u32::from(unit))?;
        let code = handler_for(coll, unit)?;
        let cur_char_offset = char_offset;
        let cur_word_offset = word_offset;

        // the pieces of the handler (`getInlineBytes`, `getExtraBytes`,
        // `getExtraByteModifier`, `getUnprintableBytes`, `getCrazyFlag`)
        let CodeParts {
            inline,
            extra: bytes,
            modifier,
            unprint,
            crazy_flag,
        } = CodeParts::of(&code);

        // only chars with inline codes advance the charOffset, by their
        // elements (an expansion such as U+00DF "ss" has two), and the
        // unprintable position by their words
        let (elements, words) = inline.map_or((0, 0), |i| advance(coll, i));
        let cur_jack_offset = jack_offset;
        if let Some(inline) = inline {
            // write the "inline" codes immediately
            out.extend_from_slice(inline);
            char_offset += elements;
            word_offset += words;
            jack_offset += 1;
        }

        if bytes.is_some() || modifier != 0 {
            let ex = extra_codes.get_or_insert_with(ExtraCodes::default);
            // X9: the fill before this code, ours against Jackcess's
            let fill = cur_char_offset.saturating_sub(ex.num_chars);
            let jack_fill = cur_jack_offset.saturating_sub(jack_chars);
            report(Param::Positions, rv(fill.abs_diff(jack_fill)))?;
            jack_chars = jack_chars.max(cur_jack_offset) + usize::from(bytes.is_some());
            write_extra_codes(cur_char_offset, bytes, modifier, ex, report)?;
        }

        if let Some(unprint) = unprint {
            let codes = unprintable_codes.get_or_insert_with(Vec::new);
            // X9: the unprintable position, ours against Jackcess's (the
            // extra stream length is the same in both)
            let num_chars = extra_codes.as_ref().map_or(0, |ex| ex.num_chars);
            let ours = cur_word_offset as i64 - num_chars as i64;
            let jack = cur_jack_offset as i64 - jack_chars as i64;
            report(Param::Positions, rv(ours.abs_diff(jack) as usize))?;
            write_unprintable_codes(
                cur_word_offset,
                unprint,
                codes,
                extra_codes.as_ref(),
                report,
            )?;
            unprintable_count += 1;
        }

        if crazy_flag != 0 {
            crazy_codes.get_or_insert_with(Vec::new).push(crazy_flag);
        }
    }

    // write end text flag
    out.push(END_TEXT);

    // `trimExtraCodes(extraCodes, 0, 2)`
    let mut has_extra_codes = false;
    if let Some(ex) = extra_codes.as_mut() {
        trim_trailing(&mut ex.bytes, 0, INTERNATIONAL_EXTRA_PLACEHOLDER);
        has_extra_codes = !ex.bytes.is_empty();
        // X9: the extra stream length, after the trim
        report(Param::ExtraLen, rv(ex.bytes.len()))?;
    }
    let has_unprintable_codes = unprintable_codes.is_some();
    let has_crazy_codes = crazy_codes.is_some();

    // X9: which sections exist. "Every crazy code trimmed" is a section bit
    // of its own (the suffix is written even then, :861-863).
    let crazy_kept = crazy_codes.as_ref().map_or(0, |c| {
        let mut kept = c.len();
        while kept > 0 && c[kept - 1] == CRAZY_CODE_2 {
            kept -= 1;
        }
        kept
    });
    let mut sections = 0u32;
    if has_extra_codes {
        sections |= 1;
    }
    if has_crazy_codes {
        sections |= 2;
    }
    if has_unprintable_codes {
        sections |= 4;
    }
    if has_crazy_codes && crazy_kept == 0 {
        sections |= 8;
    }
    report(Param::Sections, sections)?;

    if has_extra_codes || has_unprintable_codes || has_crazy_codes {
        // we write all the international extra bytes first
        if let (true, Some(ex)) = (has_extra_codes, extra_codes.as_ref()) {
            out.extend_from_slice(&ex.bytes);
        }

        if has_crazy_codes || has_unprintable_codes {
            // write 2 more end flags
            out.push(END_TEXT);
            out.push(END_TEXT);

            // next come the crazy flags
            if let Some(crazy) = crazy_codes.as_ref() {
                write_crazy_codes(crazy, crazy_kept, out, report)?;

                // if we are writing unprintable codes after this, tack on
                // another code
                if has_unprintable_codes {
                    out.push(CRAZY_CODES_UNPRINT_SUFFIX);
                }
            }

            // then we write all the unprintable extra bytes
            if let Some(unprint) = unprintable_codes.as_ref() {
                // X9: number of unprintable codes
                report(Param::UCount, rv(unprintable_count))?;
                // write another end flag
                out.push(END_TEXT);
                out.extend_from_slice(unprint);
            }
        }
    }

    // handle descending order by inverting the bytes: the end byte is written
    // before flipping, and another one after
    if !ascending {
        out.push(END_EXTRA_TEXT);
        for b in &mut out[start..] {
            *b = !*b;
        }
    }
    out.push(END_EXTRA_TEXT);
    Ok(())
}

/// `writeExtraCodes` (:730-768).
fn write_extra_codes(
    char_offset: usize,
    bytes: Option<&[u8]>,
    extra_code_modifier: u8,
    extra_codes: &mut ExtraCodes,
    report: &mut dyn FnMut(Param, u32) -> Result<(), KeyError>,
) -> Result<(), KeyError> {
    // X9: the offset at which this unit writes (or modifies) an extra code;
    // it also sets the length of the placeholder gap below
    report(Param::IOffset, rv(char_offset))?;

    // we fill in a placeholder value for any chars w/out extra codes
    let num_chars = extra_codes.num_chars;
    if num_chars < char_offset {
        let fill_chars = char_offset - num_chars;
        extra_codes.bytes.extend(std::iter::repeat_n(
            INTERNATIONAL_EXTRA_PLACEHOLDER,
            fill_chars,
        ));
        extra_codes.num_chars += fill_chars;
        extra_codes.last_is_fill = true;
    }

    if let Some(bytes) = bytes {
        // write the actual extra codes and update the number of chars: one
        // per byte, since a table code holds one extra byte per sort element
        // it covers (Jackcess counts one per unit, which Access does not)
        extra_codes.bytes.extend_from_slice(bytes);
        extra_codes.num_chars += bytes.len();
        extra_codes.last_is_fill = false;
    } else {
        // extra code modifiers modify the existing extra code bytes and do
        // not count as additional extra code chars
        match extra_codes.bytes.last_mut() {
            Some(last_byte) => {
                // X9: P case 1 = a real extra byte, 2 = a fill byte
                let case = if extra_codes.last_is_fill { 2 } else { 1 };
                report(Param::PCase, case)?;
                // the modifier is added to the last extra code written; a
                // Java `byte +=` wraps
                *last_byte = last_byte.wrapping_add(extra_code_modifier);
                if *last_byte == 0 {
                    report(Param::PCase, 3)?;
                }
            }
            None => {
                // X9: P case 0 = no previous extra code
                report(Param::PCase, 0)?;
                // there is no previous extra code, add a new code (but keep
                // track of this "unprintable code" prefix)
                extra_codes.bytes.push(extra_code_modifier);
                extra_codes.unprintable_prefix_len = 1;
            }
        }
    }
    Ok(())
}

/// `writeUnprintableCodes` (:791-821).
fn write_unprintable_codes(
    char_offset: usize,
    bytes: &[u8],
    unprintable_codes: &mut Vec<u8>,
    extra_codes: Option<&ExtraCodes>,
    report: &mut dyn FnMut(Param, u32) -> Result<(), KeyError>,
) -> Result<(), KeyError> {
    // the offset is calculated from the number of bytes in the "extra codes"
    // part of the entry (even if none is written in the end), as the stream
    // stands *now*, before later extras and before the trailing trim
    let mut unprint_char_offset = char_offset as i64;
    if let Some(ex) = extra_codes {
        // we need to account for some extra codes which have not been written
        // yet. additionally, any unprintable bytes added to the beginning of
        // the extra codes are ignored.
        unprint_char_offset = ex.bytes.len() as i64 + (char_offset as i64 - ex.num_chars as i64)
            - ex.unprintable_prefix_len as i64;
    }
    // X9: the position written in the code
    let pos = u32::try_from(unprint_char_offset)
        .map_err(|_| KeyError("negative unprintable position".to_string()))?;
    report(Param::UPos, pos)?;

    // we write a whacky combo of bytes for each unprintable char which
    // includes a funky offset and extra char itself
    let offset = (UNPRINTABLE_COUNT_START + UNPRINTABLE_COUNT_MULTIPLIER * unprint_char_offset)
        | UNPRINTABLE_OFFSET_FLAGS;

    // write offset as big-endian short
    unprintable_codes.push(((offset >> 8) & 0xFF) as u8);
    unprintable_codes.push((offset & 0xFF) as u8);

    unprintable_codes.push(UNPRINTABLE_MIDFIX);
    unprintable_codes.extend_from_slice(bytes);
    Ok(())
}

/// `writeCrazyCodes` and its suffix (:826-889). `kept` is the length of
/// `crazy_codes` after trimming trailing CODE_2 flags.
fn write_crazy_codes(
    crazy_codes: &[u8],
    kept: usize,
    out: &mut Vec<u8>,
    report: &mut dyn FnMut(Param, u32) -> Result<(), KeyError>,
) -> Result<(), KeyError> {
    // the suffix length depends on how many chars took the crazy path, which
    // is the code count before any trimming
    let num_crazy_chars = crazy_codes.len();
    // X9: the crazy run length
    report(Param::ZRun, rv(num_crazy_chars))?;

    // CRAZY_CODE_2 flags at the end are ignored (`kept` already excludes them)
    if kept > 0 {
        // the crazy codes get encoded into 6 bit sequences where each code is
        // 2 bits (where the first 2 bits in the byte are a common prefix).
        let mut cur_byte = CRAZY_CODE_START;
        let mut idx = 0usize;
        for &flag in &crazy_codes[..kept] {
            let next_byte = flag << ((2 - idx) * 2);
            cur_byte |= next_byte;

            idx += 1;
            if idx == 3 {
                // write current byte and reset
                out.push(cur_byte);
                cur_byte = CRAZY_CODE_START;
                idx = 0;
            }
        }

        // write last byte
        if idx > 0 {
            out.push(cur_byte);
        }
    }

    // write crazy code suffix (note, we write this even if all the codes are
    // trimmed)
    let num_repeats = num_crazy_chars.div_ceil(CRAZY_CODES_PER_SUFFIX_REPEAT);
    out.push(CRAZY_CODES_SUFFIX_START);
    out.push(CRAZY_CODES_SUFFIX_MIDFIX);
    out.extend(std::iter::repeat_n(CRAZY_CODES_SUFFIX_REPEAT, num_repeats));
    out.push(CRAZY_CODES_SUFFIX_SEPARATOR);
    out.extend(std::iter::repeat_n(CRAZY_CODES_SUFFIX_REPEAT, num_repeats));
    Ok(())
}

/// Decode the stored bytes of a Text value to UTF-16 units, strictly (F15,
/// E2): Jet4/ACE only, UTF-16LE or compressed (`FF FE` header, `0x00` toggles
/// between compressed and uncompressed segments, starting compressed).
///
/// `encoding::decode_text` is not used: its `decompress_text` silently drops
/// a dangling byte of an uncompressed segment, and its UTF-16 decode rejects
/// a lone surrogate, which the key path keeps (the stored units are what the
/// table sees). Here an odd length, or an uncompressed segment of odd length,
/// is an `Err`. Segments end at every `0x00` byte, as in Jackcess's
/// `decodeTextValue`, so an uncompressed pair `xx 00` is an odd segment: an
/// `Err`, not a guess.
pub(crate) fn units_from_raw(raw: &[u8], enc: TextEncoding) -> Result<Vec<u16>, KeyError> {
    if enc.is_jet3() {
        return Err(KeyError("Jet3 text has no key".to_string()));
    }
    if raw.len() > 1 && raw[0] == 0xFF && raw[1] == 0xFE {
        let mut units = Vec::with_capacity(raw.len());
        let mut compressed = true;
        let mut seg_start = 2;
        for i in 2..=raw.len() {
            if i == raw.len() || raw[i] == 0x00 {
                let seg = &raw[seg_start..i];
                if compressed {
                    units.extend(seg.iter().map(|&b| u16::from(b)));
                } else {
                    if !seg.len().is_multiple_of(2) {
                        return Err(KeyError(
                            "odd-length uncompressed segment in compressed text".to_string(),
                        ));
                    }
                    units.extend(
                        seg.chunks_exact(2)
                            .map(|c| u16::from_le_bytes([c[0], c[1]])),
                    );
                }
                compressed = !compressed;
                seg_start = i + 1;
            }
        }
        return Ok(units);
    }
    if !raw.len().is_multiple_of(2) {
        return Err(KeyError("odd-length UTF-16 text".to_string()));
    }
    Ok(raw
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use Collation::{GenLegacy, General};

    fn u(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    /// The bytes after the flag, accept-all callback.
    fn enc_units(units: &[u16], coll: Collation, asc: bool) -> Vec<u8> {
        let mut out = Vec::new();
        encode_text(units, coll, asc, &mut |_, _| Ok(()), &mut out).expect("encodes");
        out
    }

    fn key(s: &str, coll: Collation) -> Vec<u8> {
        enc_units(&u(s), coll, true)
    }

    fn code(coll: Collation, unit: u16) -> Code {
        handler_for(coll, unit).expect("table").into_owned()
    }

    fn simple(inline: &[u8]) -> Code {
        Code::Simple {
            inline: inline.to_vec(),
        }
    }

    fn intl(inline: &[u8], extra: &[u8]) -> Code {
        Code::Intl {
            inline: inline.to_vec(),
            extra: extra.to_vec(),
        }
    }

    // Table lines used below (line = char + 1 in a first-256 table; in an ext
    // table line = char - 0x100 + 1, so U+0186 is line 135):
    //   genleg: 'a'/'A' S4A, ' ' S7, 'b' S4C, 'é'/'É' I51,E, U+0001 U3,
    //           U+0186 I4D,7D, U+0254 I4D,7B, U+02B9 PC, U+3041 Z7F02,,1,
    //           U+3042 Z7F02,, (flag CODE_2), U+304C Z7F0A,3,
    //   gen:    'a'/'A' SE02, 'é'/'É' IE21,E, U+0186 IE0A,7D, U+0254 IE0A,7B,
    //           U+0385 I75301,20C, U+1116 SC6FF (= C6 FF), U+1D9A IE21,FE,
    //           U+0592 P04, U+0593 P05, U+00AD X, U+0001 U3.
    // `table_lines_match_derivations` pins these.
    #[test]
    fn table_lines_match_derivations() {
        assert_eq!(code(GenLegacy, 0x61), simple(&[0x4A]));
        assert_eq!(code(GenLegacy, 0x41), simple(&[0x4A]));
        assert_eq!(code(GenLegacy, 0x62), simple(&[0x4C]));
        assert_eq!(code(GenLegacy, 0x20), simple(&[0x07]));
        assert_eq!(code(GenLegacy, 0xE9), intl(&[0x51], &[0x0E]));
        assert_eq!(code(GenLegacy, 0xC9), intl(&[0x51], &[0x0E]));
        assert_eq!(code(GenLegacy, 0x186), intl(&[0x4D], &[0x7D]));
        assert_eq!(code(GenLegacy, 0x254), intl(&[0x4D], &[0x7B]));
        assert_eq!(
            code(GenLegacy, 0x2B9),
            Code::UnprintExt {
                extra_modifier: 0x0C
            }
        );
        assert_eq!(
            code(GenLegacy, 1),
            Code::Unprint {
                unprintable: vec![3]
            }
        );
        assert_eq!(
            code(GenLegacy, 0x3041),
            Code::IntlExt {
                inline: vec![0x7F, 0x02],
                extra: None,
                crazy_flag: 0x02
            }
        );
        assert_eq!(
            code(GenLegacy, 0x3042),
            Code::IntlExt {
                inline: vec![0x7F, 0x02],
                extra: None,
                crazy_flag: 0x03
            }
        );
        assert_eq!(
            code(GenLegacy, 0x304C),
            Code::IntlExt {
                inline: vec![0x7F, 0x0A],
                extra: Some(vec![0x03]),
                crazy_flag: 0x03
            }
        );
        assert_eq!(code(General, 0x61), simple(&[0x0E, 0x02]));
        assert_eq!(code(General, 0xE9), intl(&[0x0E, 0x21], &[0x0E]));
        assert_eq!(code(General, 0x186), intl(&[0x0E, 0x0A], &[0x7D]));
        assert_eq!(code(General, 0x254), intl(&[0x0E, 0x0A], &[0x7B]));
        assert_eq!(
            code(General, 0x385),
            intl(&[0x07, 0x53, 0x01], &[0x02, 0x0C])
        );
        assert_eq!(code(General, 0x1116), simple(&[0xC6, 0xFF]));
        assert_eq!(code(General, 0x1D9A), intl(&[0x0E, 0x21], &[0xFE]));
        assert_eq!(code(General, 0x592), Code::UnprintExt { extra_modifier: 4 });
        assert_eq!(code(General, 0x593), Code::UnprintExt { extra_modifier: 5 });
        assert_eq!(code(General, 0xAD), Code::Ignored);
    }

    #[test]
    fn collate_empty_and_trailing_spaces() {
        // empty: END_TEXT 01, then (asc) 00; (desc) 00 pushed, [01 00]
        // flipped to [FE FF], then an unflipped 00 (IndexData.flipBytes over
        // the bytes after the flag). The Java wins over any other reading:
        // `7F 01 00` / `80 FE FF 00` including the flag, as Semantics 1 says.
        assert_eq!(enc_units(&[], GenLegacy, true), [0x01, 0x00]);
        assert_eq!(enc_units(&[], GenLegacy, false), [0xFE, 0xFF, 0x00]);
        assert_eq!(enc_units(&[], General, true), [0x01, 0x00]);
        assert_eq!(enc_units(&[], General, false), [0xFE, 0xFF, 0x00]);
        // only spaces = empty
        assert_eq!(key("   ", GenLegacy), [0x01, 0x00]);
        // "a" = 4A, END 01, 00; trailing spaces dropped
        assert_eq!(key("a", GenLegacy), [0x4A, 0x01, 0x00]);
        assert_eq!(key("a   ", GenLegacy), [0x4A, 0x01, 0x00]);
        // an inner space is kept: a 4A, ' ' 07, b 4C
        assert_eq!(key("a b ", GenLegacy), [0x4A, 0x07, 0x4C, 0x01, 0x00]);
        // General: 'a' = 0E 02
        assert_eq!(key("a ", General), [0x0E, 0x02, 0x01, 0x00]);
        // a leading space is not trimmed
        assert_eq!(key(" a", GenLegacy), [0x07, 0x4A, 0x01, 0x00]);
    }

    #[test]
    fn collate_descending_flip_boundaries() {
        // "a" desc: body [4A 01] + 00 -> flip [B5 FE FF], then 00
        assert_eq!(
            enc_units(&u("a"), GenLegacy, false),
            [0xB5, 0xFE, 0xFF, 0x00]
        );
        // General U+1116 = SC6FF -> C6 FF (an even-length field: no 0 restored).
        // body [C6 FF 01] + 00 -> flip [39 00 FE FF], then 00: FF becomes 00
        // and the pushed 00 becomes FF
        assert_eq!(
            enc_units(&[0x1116], General, false),
            [0x39, 0x00, 0xFE, 0xFF, 0x00]
        );
        // one Z char (U+3041, Z7F02,,1, crazy flag 02) in genleg:
        //   inline 7F 02, END 01, [no extras], 01 01, crazy byte
        //   80|02<<4 = A0, suffix FF 02 80 FF 80 (1 repeat), then 00
        let asc = [
            0x7F, 0x02, 0x01, 0x01, 0x01, 0xA0, 0xFF, 0x02, 0x80, 0xFF, 0x80, 0x00,
        ];
        assert_eq!(enc_units(&[0x3041], GenLegacy, true), asc);
        // desc: the ascending body without its last 00, plus the 00 pushed
        // before the flip, all flipped: 7F->80 02->FD 01->FE A0->5F FF->00
        // 80->7F, and the pushed 00 -> FF; then an unflipped 00
        let desc = [
            0x80, 0xFD, 0xFE, 0xFE, 0xFE, 0x5F, 0x00, 0xFD, 0x7F, 0x00, 0x7F, 0xFF, 0x00,
        ];
        assert_eq!(enc_units(&[0x3041], GenLegacy, false), desc);
        // the flag the caller wrote is untouched, as are bytes before it
        let mut out = vec![0x55, 0x80];
        encode_text(&[0x3041], GenLegacy, false, &mut |_, _| Ok(()), &mut out).unwrap();
        assert_eq!(&out[..2], [0x55, 0x80]);
        assert_eq!(&out[2..], desc);
    }

    #[test]
    fn collate_case_and_accent_collapse() {
        for coll in [GenLegacy, General] {
            assert_eq!(key("A", coll), key("a", coll));
            assert_eq!(key("É", coll), key("é", coll));
            assert_eq!(key("ÀbC", coll), key("àBc", coll));
        }
        // "é" genleg: inline 51, END 01, extras [0E], 00
        assert_eq!(key("é", GenLegacy), [0x51, 0x01, 0x0E, 0x00]);
        // F5: U+0186 (I4D,7D) and U+0254 (I4D,7B) differ in the extra byte
        assert_eq!(key("\u{186}", GenLegacy), [0x4D, 0x01, 0x7D, 0x00]);
        assert_eq!(key("\u{254}", GenLegacy), [0x4D, 0x01, 0x7B, 0x00]);
        assert_ne!(key("\u{186}", GenLegacy), key("\u{254}", GenLegacy));
        // General: IE0A,7D vs IE0A,7B
        assert_eq!(key("\u{186}", General), [0x0E, 0x0A, 0x01, 0x7D, 0x00]);
        assert_ne!(key("\u{186}", General), key("\u{254}", General));
    }

    #[test]
    fn collate_extra_codes_fill_and_trim() {
        // "éa": é (I51,E) at offset 0 -> extras [0E]; a (S4A) none.
        // inline 51 4A, END 01, extras 0E, 00
        assert_eq!(key("éa", GenLegacy), [0x51, 0x4A, 0x01, 0x0E, 0x00]);
        // "aé": a is offset 0; é at offset 1 -> one fill 02 first, then 0E
        assert_eq!(key("aé", GenLegacy), [0x4A, 0x51, 0x01, 0x02, 0x0E, 0x00]);
        // "aéa": the last a gets no placeholder (nothing follows to fill for)
        assert_eq!(
            key("aéa", GenLegacy),
            [0x4A, 0x51, 0x4A, 0x01, 0x02, 0x0E, 0x00]
        );
        // trim: General I U+1D9A (extra FE) then P U+0592 (+04): FE+04 wraps to
        // 02, a trailing byte <= 02, trimmed; the stream is then empty, so no
        // extras section at all. inline 0E 21, END 01, 00
        assert_eq!(
            enc_units(&[0x1D9A, 0x592], General, true),
            [0x0E, 0x21, 0x01, 0x00]
        );
        // fill + trim: a (0E 02), I at offset 1 -> [02 FE], P04 -> [02 02]:
        // all trimmed
        assert_eq!(
            enc_units(&[0x61, 0x1D9A, 0x592], General, true),
            [0x0E, 0x02, 0x0E, 0x21, 0x01, 0x00]
        );
        // FE+05 = 03 is kept: inline 0E 21, 01, extras 03, 00
        assert_eq!(
            enc_units(&[0x1D9A, 0x593], General, true),
            [0x0E, 0x21, 0x01, 0x03, 0x00]
        );
        // an interior 02 is kept (only the tail is trimmed): U+0385 extras
        // [02 0C], 'a' none: inline 07 53 01 0E 02, 01, 02 0C, 00
        assert_eq!(
            enc_units(&[0x385, 0x61], General, true),
            [0x07, 0x53, 0x01, 0x0E, 0x02, 0x01, 0x02, 0x0C, 0x00]
        );
    }

    #[test]
    fn collate_extra_code_modifier_wraps() {
        // I U+1D9A (extra FE) + P U+0593 (+05): 0xFE + 5 = 0x103 -> 0x03 in a
        // Java byte. Must not panic in a debug build.
        assert_eq!(
            enc_units(&[0x1D9A, 0x593], General, true),
            [0x0E, 0x21, 0x01, 0x03, 0x00]
        );
        // two P in a row: FE + 05 + 05 = 08 (wrapped once)
        assert_eq!(
            enc_units(&[0x1D9A, 0x593, 0x593], General, true),
            [0x0E, 0x21, 0x01, 0x08, 0x00]
        );
        // desc: [0E 21 01 03] + 00 -> flipped [F1 DE FE FC FF] + 00
        assert_eq!(
            enc_units(&[0x1D9A, 0x593], General, false),
            [0xF1, 0xDE, 0xFE, 0xFC, 0xFF, 0x00]
        );
    }

    /// Access's own keys (pair rows of the p3b fixtures, ascending): a
    /// multi-element code moves the extra and unprintable positions once per
    /// element, and General's `FD` codes move only the unprintable one.
    #[test]
    fn collate_positions_count_sort_elements() {
        let hex = |s: &str| -> Vec<u8> {
            s.split(' ')
                .map(|b| u8::from_str_radix(b, 16).unwrap())
                .collect()
        };
        for (coll, units, access) in [
            // U+00DF "ss": two elements, two positions
            (
                GenLegacy,
                [0x00DF, 0x00E9, 0x0001],
                "6B 6B 51 01 02 02 0E 01 01 01 80 13 06 03 00",
            ),
            (
                General,
                [0x00DF, 0x00E9, 0x0001],
                "0E 91 0E 91 0E 21 01 02 02 0E 01 01 01 80 13 06 03 00",
            ),
            // a 4-byte FD element: one extra position, two unprintable ones
            (
                General,
                [0x4DB5, 0x00E9, 0x0001],
                "FD FF A8 E9 0E 21 01 02 0E 01 01 01 80 13 06 03 00",
            ),
            // two elements with one extra byte: one placeholder after it
            (
                General,
                [0xFBEA, 0x00E9, 0x0001],
                "29 D7 29 0B 0E 21 01 D6 02 0E 01 01 01 80 13 06 03 00",
            ),
        ] {
            assert_eq!(
                enc_units(&units, coll, true),
                hex(access),
                "{coll:?} {units:04X?}"
            );
        }
    }

    #[test]
    fn collate_unprintable_offset() {
        // U+0001 = U3: code bytes [03]; each code is (7+4*pos)|0x8000 BE, 06, 03.
        // sections layout after END: [extras] 01 01 [crazy] 01 codes.
        // (a) U alone: no extras -> pos = charOffset = 0 -> 80 07
        assert_eq!(
            key("\u{1}", GenLegacy),
            [0x01, 0x01, 0x01, 0x01, 0x80, 0x07, 0x06, 0x03, 0x00]
        );
        // (b) after S: "a" then U, no extras -> pos = charOffset 1 -> 7+4 = 0B
        assert_eq!(
            key("a\u{1}", GenLegacy),
            [0x4A, 0x01, 0x01, 0x01, 0x01, 0x80, 0x0B, 0x06, 0x03, 0x00]
        );
        // (c) after I: "é" then U: extras [0E] (len 1) + (1 - 1) - 0 = pos 1
        assert_eq!(
            key("é\u{1}", GenLegacy),
            [0x51, 0x01, 0x0E, 0x01, 0x01, 0x01, 0x80, 0x0B, 0x06, 0x03, 0x00]
        );
        // (c2) a 2-byte extra: General U+0385 (extras 02 0C) then U: pos =
        // 2 + (1 - 1) - 0 = 2 -> 7+8 = 0F (not charOffset 1, which is 0B)
        assert_eq!(
            enc_units(&[0x385, 0x01], General, true),
            [0x07, 0x53, 0x01, 0x01, 0x02, 0x0C, 0x01, 0x01, 0x01, 0x80, 0x0F, 0x06, 0x03, 0x00]
        );
        // (d) after a P start: U+02B9 (PC) at offset 0, empty stream -> the
        // extra stream is [0C] with prefixLen 1; U: pos = 1 + (0-0) - 1 = 0
        assert_eq!(
            key("\u{2B9}\u{1}", GenLegacy),
            [0x01, 0x0C, 0x01, 0x01, 0x01, 0x80, 0x07, 0x06, 0x03, 0x00]
        );
        // (e) after a P at offset > 0: "a" P -> fill [02] + 0C = [0E];
        // U: pos = 1 + (1 - 1) - 0 = 1 -> 0B
        assert_eq!(
            key("a\u{2B9}\u{1}", GenLegacy),
            [0x4A, 0x01, 0x0E, 0x01, 0x01, 0x01, 0x80, 0x0B, 0x06, 0x03, 0x00]
        );
        // (f) U then a later I: the position is taken when U is processed
        // (no extras yet -> pos 0), not after é adds its extra
        assert_eq!(
            key("\u{1}é", GenLegacy),
            [0x51, 0x01, 0x0E, 0x01, 0x01, 0x01, 0x80, 0x07, 0x06, 0x03, 0x00]
        );
        // two unprintables: second at the same position (no inline between):
        // 80 07 06 03 80 07 06 04 (U+0002 = U4)
        assert_eq!(
            key("\u{1}\u{2}", GenLegacy),
            [0x01, 0x01, 0x01, 0x01, 0x80, 0x07, 0x06, 0x03, 0x80, 0x07, 0x06, 0x04, 0x00]
        );
    }

    #[test]
    fn collate_crazy_codes_and_suffix() {
        let z1 = |n: usize| enc_units(&vec![0x3041; n], GenLegacy, true);
        // inline of each Z: 7F 02, then END 01 01 01, then the crazy bytes
        // (3 flags per byte, 80 | f0<<4 | f1<<2 | f2, flag 02), then the
        // suffix FF 02 80^r FF 80^r with r = ceil(n/7), then 00.
        let head = |n: usize| {
            let mut v = Vec::new();
            for _ in 0..n {
                v.extend([0x7F, 0x02]);
            }
            v.extend([0x01, 0x01, 0x01]);
            v
        };
        let suffix = |r: usize| {
            let mut v = vec![0xFF, 0x02];
            v.extend(vec![0x80; r]);
            v.push(0xFF);
            v.extend(vec![0x80; r]);
            v.push(0x00);
            v
        };
        // 1 Z: A0 (80|02<<4); r = 1
        let mut e = head(1);
        e.push(0xA0);
        e.extend(suffix(1));
        assert_eq!(z1(1), e);
        // 3 Z: AA (80|20|08|02); r = 1
        let mut e = head(3);
        e.push(0xAA);
        e.extend(suffix(1));
        assert_eq!(z1(3), e);
        // 7 Z: AA AA A0; r = (7+6)/7 = 1
        let mut e = head(7);
        e.extend([0xAA, 0xAA, 0xA0]);
        e.extend(suffix(1));
        assert_eq!(z1(7), e);
        // 8 Z: AA AA A8 (80|20|08); r = (8+6)/7 = 2
        let mut e = head(8);
        e.extend([0xAA, 0xAA, 0xA8]);
        e.extend(suffix(2));
        assert_eq!(z1(8), e);
        // 15 Z: AA x5; r = 21/7 = 3
        let mut e = head(15);
        e.extend([0xAA; 5]);
        e.extend(suffix(3));
        assert_eq!(z1(15), e);

        // trailing CODE_2 (03) flags are trimmed: U+3041 (02) U+3042 (03)
        // -> [02 03] -> [02] -> A0; the suffix counts both chars (r = 1)
        let mut e = vec![0x7F, 0x02, 0x7F, 0x02, 0x01, 0x01, 0x01, 0xA0];
        e.extend(suffix(1));
        assert_eq!(enc_units(&[0x3041, 0x3042], GenLegacy, true), e);
        // a 03 first is not trimmed: [03 02] -> 80|30|08 = B8
        let mut e = vec![0x7F, 0x02, 0x7F, 0x02, 0x01, 0x01, 0x01, 0xB8];
        e.extend(suffix(1));
        assert_eq!(enc_units(&[0x3042, 0x3041], GenLegacy, true), e);
        // all trimmed: no crazy byte, but the suffix is still written
        let mut e = vec![0x7F, 0x02, 0x01, 0x01, 0x01];
        e.extend(suffix(1));
        assert_eq!(enc_units(&[0x3042], GenLegacy, true), e);
        // Z with an extra byte (U+304C Z7F0A,3,): extras [03] (kept), flag 03
        // (trimmed)
        let mut e = vec![0x7F, 0x0A, 0x01, 0x03, 0x01, 0x01];
        e.extend(suffix(1));
        assert_eq!(enc_units(&[0x304C], GenLegacy, true), e);
        // FF before the unprintables: Z (02) then U+0001: crazy A0, suffix,
        // FF, END 01, then code with pos = charOffset 1 -> 80 0B 06 03
        let mut e = vec![
            0x7F, 0x02, 0x01, 0x01, 0x01, 0xA0, 0xFF, 0x02, 0x80, 0xFF, 0x80,
        ];
        e.extend([0xFF, 0x01, 0x80, 0x0B, 0x06, 0x03, 0x00]);
        assert_eq!(enc_units(&[0x3041, 0x01], GenLegacy, true), e);
    }

    #[test]
    fn collate_general_surrogates_legacy_ignores() {
        // legacy: every surrogate is Ignored (no inline, no extra)
        for unit in [
            0xD800u16, 0xD83D, 0xD880, 0xDB80, 0xDBFF, 0xDC00, 0xDE00, 0xDFFF,
        ] {
            assert_eq!(code(GenLegacy, unit), Code::Ignored, "U+{unit:04X}");
        }
        let smiley = [0xD83D, 0xDE00];
        assert_eq!(enc_units(&smiley, GenLegacy, true), [0x01, 0x00]);
        assert_eq!(
            enc_units(&[0x61, 0xD83D, 0xDE00, 0x62], GenLegacy, true),
            key("ab", GenLegacy)
        );
        // General, by the formulas (GeneralIndexCodes.java):
        //   plane1 high (< D840): c - 10238; extra 3F
        //     D83D = 55357 - 10238 = 45119 = B0 3F
        //   low: off = (c - DC00) % 1024, band offsets 9992/9990/9988/9986/9984
        //     DE00: off 512 < 516 -> 9988: 56832 - 9988 = 46844 = B6 FC; extra 3F
        assert_eq!(code(General, 0xD83D), intl(&[0xB0, 0x3F], &[0x3F]));
        assert_eq!(code(General, 0xDE00), intl(&[0xB6, 0xFC], &[0x3F]));
        // plane2 high: D840 + 9666 = 65026 = FE 02; extra 3E
        assert_eq!(code(General, 0xD840), intl(&[0xFE, 0x02], &[0x3E]));
        assert_eq!(code(General, 0xD87F), intl(&[0xFE, 0x41], &[0x3E]));
        // D880..DB7F: ignored
        assert_eq!(code(General, 0xD880), Code::Ignored);
        assert_eq!(code(General, 0xDB7F), Code::Ignored);
        // high planes: DB80 + 9090 = 65282 = FF 02; DBFF -> 65409 = FF 81; 3E
        assert_eq!(code(General, 0xDB80), intl(&[0xFF, 0x02], &[0x3E]));
        assert_eq!(code(General, 0xDBFF), intl(&[0xFF, 0x81], &[0x3E]));
        // low band edges: DC00 off 0 -> 9992: 56320-9992 = 46328 = B4 F8;
        // DC08 off 8 -> 9990: 56328-9990 = 46338 = B5 02;
        // DFFF off 1023 -> 9984: 57343-9984 = 47359 = B8 FF
        assert_eq!(code(General, 0xDC00), intl(&[0xB4, 0xF8], &[0x3F]));
        assert_eq!(code(General, 0xDC08), intl(&[0xB5, 0x02], &[0x3F]));
        assert_eq!(code(General, 0xDFFF), intl(&[0xB8, 0xFF], &[0x3F]));
        // the pair: inline B0 3F B6 FC, END 01, extras [3F 3F], 00
        assert_eq!(
            enc_units(&smiley, General, true),
            [0xB0, 0x3F, 0xB6, 0xFC, 0x01, 0x3F, 0x3F, 0x00]
        );
    }

    #[test]
    fn collate_ignored_only_equals_empty() {
        // genleg U+0000 is X (line 1); gen U+00AD is X; genleg ext U+01F6 is
        // line 247 = X
        assert_eq!(code(GenLegacy, 0), Code::Ignored);
        assert_eq!(code(GenLegacy, 0x1F6), Code::Ignored);
        assert_eq!(code(General, 0xAD), Code::Ignored);
        assert_eq!(
            enc_units(&[0], GenLegacy, true),
            enc_units(&[], GenLegacy, true)
        );
        assert_eq!(
            enc_units(&[0x1F6, 0], GenLegacy, false),
            enc_units(&[], GenLegacy, false)
        );
        assert_eq!(enc_units(&[0xAD], General, true), [0x01, 0x00]);
        // an ignored unit between others changes nothing, and does not
        // advance charOffset: a X é = a é
        assert_eq!(
            enc_units(&[0x61, 0, 0xE9], GenLegacy, true),
            key("aé", GenLegacy)
        );
        // but a trailing space after ignored units is still trimmed only when
        // last: [X ' '] = empty
        assert_eq!(enc_units(&[0, 0x20], GenLegacy, true), [0x01, 0x00]);
    }

    #[test]
    fn collate_strips_trailing_spaces_after_truncation() {
        let a254 = vec![0x61u16; 254];
        let want = key(&"a".repeat(254), GenLegacy);
        // 254 a + 46 spaces: cut to 255 = 254 a + ' ', then the space goes
        let mut v = a254.clone();
        v.extend(vec![0x20; 46]);
        assert_eq!(v.len(), 300);
        assert_eq!(enc_units(&v, GenLegacy, true), want);
        // 254 a + ' ' + 45 b: the cut ends in a space (b's are past 255):
        // trimmed after the cut. (Trimming first would keep the space.)
        let mut v = a254.clone();
        v.push(0x20);
        v.extend(vec![0x62; 45]);
        assert_eq!(enc_units(&v, GenLegacy, true), want);
        // 300 a: cut to 255 a
        let mut e = vec![0x4A; 255];
        e.extend([0x01, 0x00]);
        assert_eq!(enc_units(&vec![0x61; 300], GenLegacy, true), e);
        // a pair straddling unit 255 is split: unit 254 is the high half
        let mut v = vec![0x61u16; 254];
        v.extend([0xD83D, 0xDE00]);
        assert_eq!(enc_units(&v, GenLegacy, true), want);
        // General keeps the high half: 254 x (0E 02), B0 3F, END, 254 fills
        // 02, extra 3F, 00
        let mut vg = vec![0x61u16; 254];
        vg.extend([0xD83D, 0xDE00]);
        let mut e = Vec::new();
        for _ in 0..254 {
            e.extend([0x0E, 0x02]);
        }
        e.extend([0xB0, 0x3F, 0x01]);
        e.extend(vec![0x02; 254]);
        e.extend([0x3F, 0x00]);
        assert_eq!(enc_units(&vg, General, true), e);
    }

    #[test]
    fn collate_strict_decode_rejects_odd_length() {
        let uni = TextEncoding::Unicode;
        assert_eq!(units_from_raw(&[], uni), Ok(vec![]));
        assert_eq!(
            units_from_raw(&[0x41, 0x00, 0x42, 0x00], uni),
            Ok(vec![0x41, 0x42])
        );
        // odd length
        assert!(units_from_raw(&[0x41], uni).is_err());
        assert!(units_from_raw(&[0x41, 0x00, 0x42], uni).is_err());
        // a lone surrogate is the stored unit, not an error
        assert_eq!(units_from_raw(&[0x00, 0xD8], uni), Ok(vec![0xD800]));
        // compressed: header only = empty; "AB"
        assert_eq!(units_from_raw(&[0xFF, 0xFE], uni), Ok(vec![]));
        assert_eq!(
            units_from_raw(&[0xFF, 0xFE, 0x41, 0x42], uni),
            Ok(vec![0x41, 0x42])
        );
        // compressed bytes >= 0x80 are Latin-1 units
        assert_eq!(units_from_raw(&[0xFF, 0xFE, 0xE9], uni), Ok(vec![0xE9]));
        // mixed: "A" 00 [E5 65] 00 "C" -> 0041 65E5 0043
        assert_eq!(
            units_from_raw(&[0xFF, 0xFE, 0x41, 0x00, 0xE5, 0x65, 0x00, 0x43], uni),
            Ok(vec![0x41, 0x65E5, 0x43])
        );
        // a dangling byte of an uncompressed segment: the read path drops it
        // silently; here it is an Err
        assert!(units_from_raw(&[0xFF, 0xFE, 0x00, 0xAB], uni).is_err());
        assert!(units_from_raw(&[0xFF, 0xFE, 0x41, 0x00, 0xE5, 0x65, 0x66], uni).is_err());
        // an uncompressed pair "xx 00" splits at the 00: odd segment -> Err
        assert!(units_from_raw(&[0xFF, 0xFE, 0x00, 0xE5, 0x00, 0x43], uni).is_err());
        // Jet3 has no key
        assert!(units_from_raw(&[0x41], TextEncoding::Jet3 { code_page: 1252 }).is_err());
    }

    fn reports(units: &[u16], coll: Collation) -> Vec<(Param, u32)> {
        let mut got = Vec::new();
        let mut out = Vec::new();
        encode_text(
            units,
            coll,
            true,
            &mut |p, v| {
                got.push((p, v));
                Ok(())
            },
            &mut out,
        )
        .unwrap();
        got
    }

    #[test]
    fn encoder_reports_params() {
        use Param::*;
        // genleg: é (I, extra 0E) | U+02B9 (P, PC) | U+0001 (U) | U+3041 (Z,
        // flag 02, no extra) | U+304C (Z, extra 03, flag 03)
        //  é:      Unit E9; every unit takes one place, as in Jackcess, so
        //          Positions is 0 throughout; extra at charOffset 0 -> IOffset 0;
        //  P:      Unit 2B9; offset 1 -> IOffset 1; the last byte is a real
        //          one (0E) -> PCase 1; 0E+0C = 1A
        //  U:      Unit 1; extras len 1 + (1-1) - 0 -> UPos 1
        //  Z 3041: Unit 3041; no extra written (extra None) -> no IOffset
        //  Z 304C: Unit 304C; offset 2 -> IOffset 2; gap 1 fill [1A 02], then
        //          03: [1A 02 03]
        //  end:    ExtraLen 3 (03 is > 02, nothing trimmed); Sections 1|2|4 =
        //          7 (crazy [02 03] keeps 1 after the trim); ZRun 2; UCount 1
        let units = [0xE9, 0x2B9, 0x01, 0x3041, 0x304C];
        assert_eq!(
            reports(&units, GenLegacy),
            vec![
                (Unit, 0xE9),
                (Positions, 0),
                (IOffset, 0),
                (Unit, 0x2B9),
                (Positions, 0),
                (IOffset, 1),
                (PCase, 1),
                (Unit, 1),
                (Positions, 0),
                (UPos, 1),
                (Unit, 0x3041),
                (Unit, 0x304C),
                (Positions, 0),
                (IOffset, 2),
                (ExtraLen, 3),
                (Sections, 7),
                (ZRun, 2),
                (UCount, 1),
            ]
        );
        // EntryLen and Composite belong to the caller (T3), never to this fn
        for v in [&units[..], &[0x61][..], &[0x3042][..]] {
            for coll in [GenLegacy, General] {
                assert!(!reports(v, coll)
                    .iter()
                    .any(|&(p, _)| p == EntryLen || p == Composite));
            }
        }
        // Positions: how far the code after `unit` (é's extra, or U+0001's
        // unprintable) is from Jackcess's place; a unit with nothing placed
        // after it reports nothing. U+00DF has two elements and no extra
        // byte; U+4DB5 (General) one 4-byte element of two words.
        for (coll, unit, next, places) in [
            (GenLegacy, 0x61, 0xE9, 0),
            (GenLegacy, 0xDF, 0xE9, 1),
            (General, 0xDF, 0xE9, 1),
            (General, 0x4DB5, 0xE9, 0),
            (General, 0x4DB5, 0x01, 1),
        ] {
            assert!(!reports(&[unit], coll).iter().any(|&(p, _)| p == Positions));
            let got: Vec<u32> = reports(&[unit, next], coll)
                .iter()
                .filter(|&&(p, _)| p == Positions)
                .map(|&(_, v)| v)
                .collect();
            assert_eq!(got, vec![places], "{coll:?} U+{unit:04X}");
        }
        // The rest leave Positions out.
        let reports_np = |units: &[u16], coll| {
            let mut r = reports(units, coll);
            r.retain(|&(p, _)| p != Positions);
            r
        };
        // PCase 0: a P alone (General U+0593 = P05) -> prefix byte
        assert_eq!(
            reports_np(&[0x593], General),
            vec![
                (Unit, 0x593),
                (IOffset, 0),
                (PCase, 0),
                (ExtraLen, 1),
                (Sections, 1)
            ]
        );
        // PCase 2: 'a' then P: fill byte at offset 1
        assert_eq!(
            reports_np(&[0x61, 0x593], General),
            vec![
                (Unit, 0x61),
                (Unit, 0x593),
                (IOffset, 1),
                (PCase, 2),
                (ExtraLen, 1),
                (Sections, 1)
            ]
        );
        // extras that trim to nothing: ExtraLen 0, no section
        assert_eq!(
            reports_np(&[0x1D9A, 0x592], General),
            vec![
                (Unit, 0x1D9A),
                (IOffset, 0),
                (Unit, 0x592),
                (IOffset, 1),
                (PCase, 1),
                (ExtraLen, 0),
                (Sections, 0)
            ]
        );
        // crazy all trimmed: Sections 2|8 = 10, ZRun 1, no extras at all
        assert_eq!(
            reports_np(&[0x3042], GenLegacy),
            vec![(Unit, 0x3042), (Sections, 10), (ZRun, 1)]
        );
        // trailing spaces are cut before any report: only the section mask
        assert_eq!(reports_np(&[0x20, 0x20], GenLegacy), vec![(Sections, 0)]);

        // an Err from report aborts and restores `out`
        let mut out = vec![0x7F];
        let mut seen = 0;
        let r = encode_text(
            &units,
            GenLegacy,
            true,
            &mut |p, _| {
                seen += 1;
                if p == UPos {
                    Err(KeyError("UPos too big".to_string()))
                } else {
                    Ok(())
                }
            },
            &mut out,
        );
        assert_eq!(r, Err(KeyError("UPos too big".to_string())));
        assert_eq!(out, [0x7F]);
        assert_eq!(seen, 10); // stopped at the UPos report, nothing after it
    }

    // -- property: no key is a proper prefix of another (F6) ---------------

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            // xorshift64*
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    /// Units of a collation grouped by what stresses the encoder.
    struct Pools {
        inline01: Vec<u16>,
        inline_edge: Vec<u16>,
        wrap_i: Vec<u16>,
        p: Vec<u16>,
        u: Vec<u16>,
        z: Vec<u16>,
        i: Vec<u16>,
        s: Vec<u16>,
        surr: Vec<u16>,
    }

    fn pools(coll: Collation) -> Pools {
        let mut p = Pools {
            inline01: vec![],
            inline_edge: vec![],
            wrap_i: vec![],
            p: vec![],
            u: vec![],
            z: vec![],
            i: vec![],
            s: vec![],
            surr: vec![],
        };
        for unit in 0..=0xFFFFu16 {
            let code = handler_for(coll, unit).expect("table");
            let (inline, extra): (&[u8], &[u8]) = match &*code {
                Code::Simple { inline } => (inline, &[]),
                Code::Intl { inline, extra } => (inline, extra),
                Code::IntlExt { inline, extra, .. } => (inline, extra.as_deref().unwrap_or(&[])),
                _ => (&[], &[]),
            };
            if inline.contains(&0x01) {
                p.inline01.push(unit);
            }
            if inline.contains(&0x00) || inline.contains(&0xFF) {
                p.inline_edge.push(unit);
            }
            if extra.last().is_some_and(|&b| b >= 0xF0) {
                p.wrap_i.push(unit);
            }
            match &*code {
                Code::UnprintExt { .. } => p.p.push(unit),
                Code::Unprint { .. } => p.u.push(unit),
                Code::IntlExt { .. } => p.z.push(unit),
                Code::Intl { .. } if (0xD800..0xE000).contains(&unit) => p.surr.push(unit),
                Code::Intl { .. } => p.i.push(unit),
                Code::Simple { .. } if unit < 0x100 => p.s.push(unit),
                _ => {}
            }
        }
        p
    }

    fn random_unit(rng: &mut Rng, p: &Pools) -> u16 {
        let pick = |rng: &mut Rng, v: &Vec<u16>, dflt: u16| {
            if v.is_empty() {
                dflt
            } else {
                v[rng.below(v.len())]
            }
        };
        match rng.below(16) {
            0 | 1 => 0x20,
            2 | 3 => pick(rng, &p.inline01, 0x61),
            4 => pick(rng, &p.inline_edge, 0x61),
            5 | 6 => pick(rng, &p.wrap_i, 0x61),
            7 | 8 => pick(rng, &p.p, 0x61),
            9 => pick(rng, &p.u, 0x61),
            10 => pick(rng, &p.z, 0x61),
            11 => pick(rng, &p.i, 0x61),
            12 => pick(rng, &p.surr, 0x61),
            _ => pick(rng, &p.s, 0x61),
        }
    }

    /// The F6 pairs found by T1: (collation, shorter value, longer value),
    /// each a proper-prefix pair of ascending keys.
    ///
    /// Mechanism (GenLegacy): P U+0302 (+0x10) then P U+20E1 (+0xF0) at offset
    /// 0 of an empty extra stream: the first writes the prefix byte 10, the
    /// second wraps it to 00 (0x10 + 0xF0 = 0x100); then I U+00AA (I4A,3)
    /// appends 03: the extras are [00 03], and the key is `4A 01 00 03 00`.
    /// "A" (S4A) is `4A 01 00`: a proper prefix of it. General: P U+030D (+03)
    /// and P U+1DFE (+FD) wrap the same way; I U+00AA is IE02,3, so
    /// `0E 02 01 00 03 00` extends "A" = `0E 02 01 00`. No table extra code
    /// holds a 0x00 byte and no inline code starts with one, so a P wrap is the
    /// only source of such pairs: it is reported as `PCase` 3 and kept out of
    /// the proven set.
    const F6_PAIRS: [(Collation, &[u16], &[u16]); 2] = [
        (GenLegacy, &[0x0041], &[0x0302, 0x20E1, 0x00AA]),
        (General, &[0x0041], &[0x030D, 0x1DFE, 0x00AA]),
    ];

    /// The bytes after the flag, or `None` when the value reports `PCase` 3
    /// (what the production limits refuse).
    fn enc_admitted(units: &[u16], coll: Collation, asc: bool) -> Option<Vec<u8>> {
        let mut out = Vec::new();
        let mut reject = |p: Param, v: u32| {
            if p == Param::PCase && v == 3 {
                Err(KeyError("P wrap to 00".to_string()))
            } else {
                Ok(())
            }
        };
        encode_text(units, coll, asc, &mut reject, &mut out).ok()?;
        Some(out)
    }

    #[test]
    fn p_wrap_to_zero_reports_pcase_3() {
        for (coll, short, long) in F6_PAIRS {
            let (a, b) = (enc_units(short, coll, true), enc_units(long, coll, true));
            assert!(a.len() < b.len() && b.starts_with(&a), "{coll:?}: the pair");
            assert!(enc_admitted(short, coll, true).is_some(), "{coll:?}");
            for asc in [true, false] {
                assert_eq!(enc_admitted(long, coll, asc), None, "{coll:?} asc={asc}");
            }
        }
        // a P that does not wrap to 00 is not case 3: General U+1D9A (extra
        // FE) + P U+0592 (+04) wraps to 02
        assert!(enc_admitted(&[0x1D9A, 0x0592, 0x61], General, true).is_some());
    }

    #[test]
    fn text_key_is_never_a_proper_prefix() {
        for coll in [GenLegacy, General] {
            let p = pools(coll);
            for ascending in [true, false] {
                let mut rng =
                    Rng(0x9E37_79B9_7F4A_7C15 ^ (ascending as u64) ^ ((coll as u64) << 8));
                let mut keys: Vec<(Vec<u8>, Vec<u16>)> = Vec::new();
                for _ in 0..150_000 {
                    let len = rng.below(9);
                    let units: Vec<u16> = (0..len).map(|_| random_unit(&mut rng, &p)).collect();
                    if let Some(k) = enc_admitted(&units, coll, ascending) {
                        keys.push((k, units));
                    }
                }
                keys.sort();
                keys.dedup_by(|a, b| a.0 == b.0);
                for w in keys.windows(2) {
                    assert!(
                        !w[1].0.starts_with(&w[0].0),
                        "{coll:?} asc={ascending}: key {:02X?} of {:04X?} is a proper \
                         prefix of {:02X?} of {:04X?}",
                        w[0].0,
                        w[0].1,
                        w[1].0,
                        w[1].1
                    );
                }
            }
        }
    }
}
