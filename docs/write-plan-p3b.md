# Phase P3b: text index keys (General legacy + General sort orders)

---
contract-version: 6.2
parent: docs/write-plan.md (phase P3b); previous phase: docs/write-plan-p3a.md (program DAG at its end)
---

## Context
P3a (head `ec80774`, pushed; CI run 48950742340 green on all 12 jobs, `--features write` tests included on Windows, macOS and wasip1) opened insert, delete and key update on tables whose every index has fixed-size keys, with a bulk index rebuild at save.

Text-keyed indexes are still refused, because `KeyType::of` has no Text arm (`write/keys.rs:26`). As a result:
- fsck reports each such index as `IndexKeyUnchecked` (865 of the 1 036 unchecked indexes in the corpus have Text as their reason);
- `keyable` (`write/session.rs:606-666`) refuses insert, delete and key update on any user table with a Text key, which covers most tables with a natural key;
- P4 (DDL) cannot insert MSysObjects rows, because its `ParentIdName` index is (Long, Text).

**A gap in the shipped P3a head (found in review, F12):** `write/` has no system-table guard. System tables whose indexes are all fixed-size, or that have no index (MSysACEs, MSysComplexColumns, MSysNavPaneGroups, MSysNameMap…), accept insert and delete today. Bead T-0 closes this first.

P3b adds Text keys for **General legacy** (sort order 1033, version 0) and **General** (1033, version 1). It does this by porting Jackcess `GeneralLegacyIndexCodes` and `GeneralIndexCodes` (Apache-2.0; the crate is MIT OR Apache-2.0). With that in place:
- the checker key-compares those indexes;
- P3a's rebuild covers text-keyed user tables;
- system tables are refused by name and flag, not by the accident of unkeyable keys.

Execution follows the P3a model:
- worktree `/Users/mikhail/Documents/code/jetdb-write`, branch `feat/write`;
- one Sonnet builder per bead (`claude-run --role build`), and the orchestrator reviews and commits each bead;
- heavy suites run on nocct, and VM runs go through `scripts/vm/vmrun.sh`.

### Design evidence (2026-12-12)
Sources:
- the Jackcess copy in `~/.claude/paused-results/2026-12-12-p3b-jackcess/`;
- the planner's corpus scans: the prebuilt `examples/fsck` over `testdata`, plus raw tdef scans with `python3 -I`;
- plan-review round 1: the Opus reviewer's table and flag scans, and the Completeness reviewer's read of `edit.rs`.

Bead T2/T3 tests re-measure everything below, and their numbers win.

**Key layout and behavior (Jackcess source):**

| # | Fact | Source |
|---|---|---|
| F1 | A non-null Text key is: flag (0x7F ascending / 0x80 descending), then the inline code bytes for each UTF-16 unit, then `0x01` (END_TEXT), then optional trailing sections, then `0x00`. A null key is the flag only (0x00 / 0xFF), as for numeric keys | `IndexData.writeValue` ~:1770; `GeneralLegacyIndexCodes.java:573-699` |
| F2 | The trailing sections, in order: (1) international extra codes, with placeholder 0x02 for each character that has none and trailing bytes in 0x00..=0x02 trimmed; the P (UnprintExt) modifier is added to the last extra byte **with wrap-around** (Java `byte +=`); (2) only if crazy or unprintable codes exist: `01 01`, then the crazy codes (2-bit packed, trailing CODE_2 trimmed), then the suffix `FF 02 80ⁿ FF 80ⁿ` with n = ⌈chars/7⌉ in the copy, then `FF` if unprintables follow; (3) `01` + the unprintable codes (`(7+4·pos)\|0x8000` big-endian, `06`, code) | :645-683, :730-889 |
| F3 | Descending: append `0x00`, flip every byte written for the value (not the flag), then append `0x00` | :685-698 |
| F4 | The value is cut to 255 UTF-16 units, then trailing U+0020 are dropped. A Text column is at most 255 characters, so only the trailing-space drop applies to it | :701-725 |
| F5 | Case **mostly** collapses: 'A' = 'a' (genleg `S4A`, gen `SE02`), 'É' = 'é'. But 117 (legacy) and 162 (General) upper/lower BMP pairs map to different codes (e.g. U+0186 vs U+0254). Uniqueness is therefore "equal keys", which folds case for most letters, not all. Access treats key-equal twins as a unique violation (Jackcess `IndexData.isUnique` note) | `index_codes_*.txt` (Opus scan) |
| F6 | Prefix-freeness: inline codes are **not** all ≥ 0x02 (9 ext_gen entries contain 0x01, e.g. U+0385, U+10D0), and descending keys contain 0x00 from flipped `FF` bytes; the extra+P wrap can also produce 0x00. The claim that a Text key is never a proper prefix of another (needed by P3a's `(key, ptr)` order, `btree.rs:43-45`) is therefore an **unproven property**, guarded by the property test and the sweep ordering check, not by a delimiter argument. Note: Jackcess orders entries as (key bytes, shorter first) then row id (`IndexData.java:139-160, 2314-2339`), the same tuple order as P3a's `Entry::order` (`btree.rs:43-45`, `ibuild.rs:143`). Tuple order and `key‖ptr` byte order differ only for a prefix pair. **If the property test or the sweep finds a prefix pair, T4 stops:** a VM fixture holding that pair decides Access's order, and the order code follows it; until then the pair's values are outside the proven set (R4-2) | Opus scan of tables; R4-2 |
| F7 | Class counts. First 256 genleg: 134 S, 59 I, 62 U, 1 X. First 256 gen: 133 S, 92 I, 29 U, 2 X. Ext genleg: 41 641 S, 1 792 I, 306 P, 37 U, 276 Z, 19 180 X. Ext gen: 48 515 S, 8 871 I, 459 P, 22 U, 294 Z, 5 071 X. `G`/`Q` never occur. An ext table has 63 232 lines = U+0100..U+FFFF minus the 2 048 surrogates. General legacy ignores surrogates (copy); General weights them by formula | `cut -c1`; `GeneralIndexCodes.java` |
| F8 | `res.json` holds blob SHAs for the **tables only** (they match), none for the `.java` files. The copy's code differs from what we know of stock Jackcess: the ⌈n/7⌉ crazy suffix (`GeneralLegacyIndexCodes.java:858-877`), legacy `IGNORED_SURROGATES`, the four-run General surrogate formula (`GeneralIndexCodes.java:35-111`), a "collation variant" comment in `writeSortOrder`, the long-key truncation (F21). `IndexData.flipBytes` is in the copy (:1528); `ByteUtil.trimTrailing` is not **T0 result (2026-12-12): the Java copy is byte-identical to upstream jahlborn/jackcess `be0a213`, so these are upstream behavior, not divergences.** | read of the copy; round-1 review |

**Corpus census and code facts:**

| # | Fact | Source |
|---|---|---|
| F9 | Sort order is per column: descriptor bytes 11-12 (u16 LE, LCID), byte 13 (collation variant per the copy; 0 everywhere in the corpus), byte 14 (version). The corpus holds only (1033,0), (1033,1) and (1041,0). Jet4: (1033,0) 939 columns, (1041,0) 284. ACE12: (1033,0) 794, (1041,0) 171. ACE14: (1033,1) 652, (1033,0) 252, (1041,0) 91 | planner + Opus tdef scans; `ColumnImpl.java:2272-2277` |
| F10 | Real indexes with a Text column. Jet4: 308 × 1033/v0 (34 files), 76 × 1041. ACE12: 223 × 1033/v0 (24 files), 36 × 1041. ACE14: 187 × 1033/v1 (18 files), 49 × 1033/v0 (2 files), 20 × 1041. No index mixes two collations. **ACE14 holds legacy columns too, so the collation is chosen per column, never per cohort** | planner scan |
| F11 | Unchecked reasons today: Text 865, Binary 103, ComplexType 48, Memo 9 (Jackcess `Table11*` test tables + `formPropTest` MSysSQLComments), Numeric 8, DateTimeExtended 2, unknown 1 | `examples/fsck` over the corpus |
| F12 | **No system-table guard, and some system tables are writable now.** `refuse_table` (`edit.rs:171-247`) has no system check. MSysACEs (`tests_edit.rs:1324-1341`: no index findings), MSysComplexColumns and MSysNavPaneGroups* have only Long keys; MSysNameMap, MSysAccessObjects and MSysIMEXSpecs have no index. All are keyable at `ec80774` | round-1 Opus; `tests_edit.rs:1336-1341` |
| F13 | `CatalogEntry::is_system()` (`catalog.rs:32`) tests only flag `0x8000_0000` (`format.rs:619`). Many MSys tables lack it: MSysAccessStorage, MSysNavPane*, MSysNameMap are `0xA`; MSysResources `0x4000A`; MSysAccessObjects, MSysAccessXML, MSysModules(2), MSysIMEX*, MSysCmdbars, MSysSQLComments `0x2`; MSysCompactError `0x0` | round-1 Opus flag scan |
| F14 | fsck turns a row-key `Err` into "unkeyed" → an `IndexKeyUnchecked` **Unchecked** finding, never an Error (`fsck/indexes.rs:417-445`, :519-539). `keyable` refuses a table with any index finding (`session.rs:612-642`), so an unkeyed row closes the table to key writes | code |
| F15 | `Value::Text` is a Rust `String`, so the writer never produces an unpaired surrogate. Existing rows may hold one: `decode_text` then fails, which is an `Err`. `decompress_text` (`encoding.rs`) silently drops a dangling odd byte — a guessed string, which the key path must not use | `encoding.rs:69`; round-1 Opus |
| F16 | `KeyColumn` is built at `fsck/indexes.rs:617`, `ibuild.rs:78`, `edit.rs:657`, `tests_index.rs:1676`. `KeyType::of` is also called at `session.rs:660` (keyable) and `tests_index.rs:2680` | round-1 reviews |
| F17 | **`Table::check_keys` pre-filter** (`edit.rs:757-789`): for a unique index it skips any live row whose first key column's **raw bytes** match no new row's, before encoding. Correct only while equal keys imply equal raw bytes. For Text, "abc"/"ABC" and compressed/uncompressed copies of one string have equal keys but different raw bytes → a duplicate would ship into a unique Text index | `edit.rs:734-799` |
| F18 | `fsck_baseline.txt` lines are (file, severity, kind, object, page) with no reason text | round-1 Opus |
| F19 | Fixed-length Text columns exist (`fixedTextTestV2000`); they are read as `col_size` bytes including padding (`rows.rs:464`) | round-1 Opus |
| F21 | **Long-key truncation in the copy:** `IndexData.createEntryBytes` (:1441) calls `truncateEntryBytes` (:1450-1467): a whole composite entry over `MAX_KEY_LENGTH` = 510 bytes (:99) is cut to 508 bytes, and bytes 508-509 become a CRC-16 digest (`KEY_DIGEST_TABLE`) of the discarded bytes except the last. `docs/write-format-notes.md:86` notes the same, unverified. A 255-character General value (2-byte inline codes + END + sections) exceeds 510, so the path is reachable | round-2 review; read of the copy |
| F22 | `Table::checked_indexes` (`edit.rs:632-640`) skips indexes that are neither unique nor no-nulls, and `check_keys` encodes only unique ones; so no existing call-time path encodes a plain non-unique index | round-2 review |
| F20 | The corpus holds Jackcess's own key test files: `testIndexCodes*`, `indexTest*`, `compIndexTest*`, `bigIndexTest*` (V2000-V2010), `testUnicodeCompV2003.mdb` | `ls testdata` |

## Root-cause census (v5, after 3 review rounds)
Review rounds 1-3 raised 9 P0/P1 that fall into two classes. Each round named one more case by hand. The census below enumerates both surfaces from code, so the plan's proof and guards derive from it.

**Census A: what the encoder's output depends on** (`GeneralLegacyIndexCodes.java:573-889`, `GeneralIndexCodes.java:27-130`, `IndexData.java:1441-1467, 1620-1634`; rows A3, A4, A6, A7, A9-A13 corrected/added by the census fresh-eyes run, 2026-12-12). 13 dependencies:

| # | Output part | Depends on | Range (≤255 units) | Proof family (T5) |
|---|---|---|---|---|
| A1 | inline bytes | the unit alone (low table, ext table, or surrogate formula) | per collation 256 + 63 232 + 2 048 = 65 536 units; inline 1..8 B, may contain 0x01 / 0xFF | one row per unit |
| A2 | `charOffset` | count of earlier units with inline bytes (X units have none) | 0..255 | covered via A3/A4 with X units interleaved |
| A3 | extra codes | I **and Z** units' extra bytes (1..3 B; some ≤0x02, colliding with fill/trim) at `charOffset`; 0x02 fill for the gap **first** (`:735-740`); then a P modifier adds (wrap) to the last byte, which may be a fill byte (P at offset > 0, no earlier extras); only at offset 0 with an empty stream does P write a prefix byte and set `prefixLen=1` (`:752-766`); trailing 0x00-0x02 trimmed after the loop | gap 0..254; extra length 0..~765 | I at every offset 0..254; I-runs 1..64; Z-with-extras; extras ≤0x02 at the end (trim) and inside; X between I; P after wrap-prone I; P at offset 0; P at offset > 0 with no earlier extras |
| A4 | unprintable codes | `(7+4·pos)\|0x8000` BE, `06`, 1-byte code; `pos = extraLen + (charOffset−numChars) − prefixLen` with `extraLen` taken **when the U unit is processed** (before later extras and the trim), or `charOffset` with no extras | pos 0..~765 | U at every position 1..254; U after I-runs; U after P at offset 0 and > 0; U then later I; U count 1..N to 510 B |
| A5 | crazy codes | Z flags packed 3/byte, trailing CODE_2 trimmed; suffix repeats ⌈numZ/7⌉ | numZ 0..255, repeats 0..37 | Z runs 1..255 (repeats 1..37), all-CODE_2 runs, Z then U |
| A6 | section layout | which of {extra, crazy, unprintable} exist: extra **after** the trim (`:645-646`); crazy true even when every code was trimmed (`:648, :863`) | 8 combinations + "crazy all trimmed" | each combination, asc + desc; extras that trim to nothing |
| A7 | string cut | 255 UTF-16 units (may split a surrogate pair, `:710-712`), then trailing U+0020 dropped | — | trailing spaces; a pair straddling unit 255 (Memo-only in practice: a Text column is ≤255 units, non-goal; kept as a unit test) |
| A8 | descending | flip of everything after the flag, 0x00 before/after | — | every family above in the desc index too |
| A9 | entry truncation | whole composite entry (all column flags, null flags, other columns) > 510 B → 508 B + CRC-16 (init 0, poly 0x8005, over bytes 508..len−1, stored BE), before the row pointer (`IndexData.java:1441-1472`) | entry 0..~2 000 B | long single-column rows; long (Long, Text) composite rows; pairs equal up to byte 508 |
| A10 | surrogates | General: high U+D800-D87F / DB80-DBFF per-run offset + extra 0x3f/0x3e (`GeneralIndexCodes.java:40-44`); **high U+D880-DB7F ignored (X)** (`:105-107`); low: five weight bands (`:76-90`); per unit, no neighbor dependence. Legacy: all ignored | 2 048 units | every unit at least once, in pairs |
| A11 | table choice | the column's own sort order (`IndexData.java:1620-1645`). The format enters only when the stored value is 0 (→ format default, `ColumnImpl.java:2215-2242`) or the descriptor is 2 bytes (Jet3); X2 admits only an explicit (1033, 0, 0/1), so for admitted columns the format is not an input | GenLegacy / General | per-cohort corpus 100% (plumbing); `collation_requires_explicit_1033` (value 0 → None) |
| A12 | units from raw bytes | column encoding; Jet4+ compressed vs UTF-16LE storage (`rows.rs` `key_columns` returns raw var bytes); strict decode | odd length, lone surrogate, dangling byte | `unkeyable_value_is_unchecked_not_error`; compressed + uncompressed copies of each sweep value (Access writes compressed; we write UTF-16, `encode.rs:141`) |
| A13 | entry assembly | null → null flag only; empty → flag 01 00; composite = concatenation per column with each column's own direction (`IndexData.java:1404-1439, 1772-1777`) | — | null / empty / composite rows in `t_text` |

**Census B: every writer/checker site that uses key bytes** (`write/*.rs`, ctx_search of `KeyType::of`, `KeyColumn {`, `keys::encode`, `key_columns(`; B9-B17 added by the census fresh-eyes run). 17 sites, 2 broken by Text (B2, B7), the rest hold or are rewired through `key_column`:

| # | Site | Use | P3a fixed-key assumption it relies on | P3b disposition |
|---|---|---|---|---|
| B1 | `edit.rs:632-657` `checked_indexes` | builds `KeyColumn` for unique / no-null indexes | — (skips non-unique: R2-B2) | `key_column`; Sem 6 adds a pass over all indexes |
| B2 | `edit.rs:757-789` `check_keys` pre-filter | skips live rows on first-column raw bytes | **key is a bijection of raw bytes** | breaks for Text → X7 / Sem 8 |
| B3 | `edit.rs:349` `assign_auto` | AutoNumber Long | — | none |
| B4 | `ibuild.rs:58-139` `index_entries` | builds + encodes every row (rebuild) | — | `key_column` |
| B5 | `fsck/indexes.rs:597-659` `key_plan`/`row_key` | builds + encodes (checker) | — | `key_column` |
| B6 | `fsck/indexes.rs:116-177` `index_digests` | hashes raw key bytes (key-dirty) | raw equal ⇒ key equal | holds (Text only over-rebuilds) |
| B7 | `session.rs:606-666` `keyable` | `KeyType::of` gate | **"unkeyable ⇒ refused" stood in for a system-table guard** | breaks once Text keys → T-0 |
| B8 | `fsck/indexes.rs:360-481` unique check | output gate over tree keys, adjacent entries, indexes with flag 0x01 only | — | backstop for flag-0x01 indexes: a B2 miss fails at save (`IndexUnique`). **Not** a backstop if a primary-key real index lacks 0x01 (`edit.rs:640` treats PK as unique via the logical index): T3 `pk_real_index_unique_flag_census` records it; X7 in `check_keys` is the primary guard either way |
| B9 | `rows.rs:518-561` `key_columns` | raw key-column bytes (Text: raw var bytes, maybe compressed) | "fixed-size" (doc comment) | `key_column` decodes strictly per A12 before `encode_text`; doc fixed |
| B10 | `keys.rs:26-154` `KeyType`, `size()`, `encode_column` length check `:97` | key type + fixed-length check | **key is fixed-size** | E3: Text arm skips the size check |
| B11 | `fsck/indexes.rs:417-435` `want != e.key` + `:550-568` `checked` | checker compare, scope flag | — | part of B5; circular for Access-equality (same encoder), hence the proven set (X1 row) |
| B12 | `ibuild.rs:143`, `btree.rs:43-45, 390-399`, `fsck/indexes.rs:~462` | `(key, ptr)` tuple order | key prefix-free | Jackcess uses the same order; prefix pair → T4 stop (F6, R4-2) |
| B13 | `ibuild.rs:154-260` `prefix_len`, `Fill`, `pack_nodes` | page packing | short keys | holds, fail-closed: an entry that does not fit / `< 3` per node is `Err` (`ibuild.rs:188, 248`); ≤510 B keys fit ≥7 per page. T6 `text_pk_insert_grows_levels` uses 400-510 B keys |
| B14 | `edit.rs:516-526` `plan_update` / `in_real_index` | decides when `require_keyable` + `check_keys` run | — | holds: column-number based, type-independent |
| B15 | `session.rs:496-560` `rebuild_indexes` | re-encodes **every** row of a key-dirty index, old rows too | — | holds: an old row outside the proven set is an unkeyed row in the source fsck → `IndexKeyUnchecked` → `keyable` refuses the table (F14, `session.rs:612-628`); test `old_row_outside_proven_set_refuses_table` (T6) |
| B16 | `rows.rs` `null_columns` (`ibuild.rs:123-127`, `fsck/indexes.rs`) | entry presence | — | holds: empty string is not null (A13) |
| B17 | `encode.rs:141` `utf16_bytes` | new rows always uncompressed UTF-16 | — | the concrete raw-different / key-equal pair behind B2: `refuses_compressed_vs_uncompressed_twin` |

**Mechanism:**
- **Encoder side** (R1-B3, R1-B4, R2-B1, R3-1, R3-2): v1 modelled proof per *unit* and per *cohort*. The output is a function of the unit *sequence* through A2-A6 and A9, which depend on position, count and length. The cohort is not an input at all (A11). Each round found one parameter that model lacked.
- **Writer side** (R1-A1/A2, R1-Completeness #1, R2-B2): Text breaks two P3a assumptions (B2, B7). No P3a site was audited for them before planning.

**Fix at one chokepoint:**
- **Encoder:** admission moves *into* `keys::encode`. Every byte from B1/B2, B4 and B5 passes through it, so no builder can skip it. Its limits are the census A rows. Each A row has one `Param` variant, one `proven.rs` limit and one T5 family. A test fails if `encode_text` names a `Param` with no limit.
- **The cohort dimension is dropped** (A11): no proven pairs, no cohort threading.
- **Writer:** the two broken assumptions (B2, B7) each get an explicit guard (X7, X6/T-0). B8 stays the backstop.

## Glossary
P3a's glossary carries over (real/logical index, keyable, key-dirty, rebuild, save scope, gate, touched, finding, golden-0j: a golden-master capture proving the read path unchanged). New terms:
- **Cohort:** the file format: Jet4 (`.mdb` 2000-2003), ACE12 (`.accdb` 2007), ACE14 (`.accdb` 2010+). Jet3 is refused by the writer.
- **Collation:** `GenLegacy` (1033 / variant 0 / v0) or `General` (1033 / 0 / v1), read for each Text column from its descriptor (F9). Any other value means no collation, so no key.
- **Handler classes** (first letter of a table line): S = Simple (inline code only), I = International (inline + extra code), U = Unprintable, P = UnprintableExt (an extra-code modifier), Z = "crazy" (inline + 2-bit crazy code), X = Ignored (contributes nothing).
- **Sweep:** a VM fixture table holding one Access-written row per character, plus combination rows. Access's own index entries are the oracle for every line of the tables.
- **Proven set:** per collation, the limits in `collate/proven.rs`: one per census A parameter (unit set; I offset; extra length; U position and count; Z run; section combination; entry length / truncation), each the range on which corpus + sweep keys matched Access byte for byte. **Always on**, checked inside `keys::encode`: a value outside any limit is unkeyable.
- **Unkeyable value:** a value the encoder returns `Err` for: an undecodable or odd-length text, a unit outside the proven set, or a shape outside the structural limits. Error type: `KeyError` (string reason naming column and unit), mapped to `IndexKeyUnchecked` in fsck and `WriteError::Unsupported` in the writer.
- **Save-eligible:** a file the writer may save (Jet4/ACE, strict fsck clean apart from Unchecked findings), as defined in P3a.

## Review contract
- **Goal:** Text keys byte-equal to Access for GenLegacy and General. Then:
  - fsck key-compares those indexes, with 0 mismatches on the corpus;
  - insert, delete and key update open on user tables whose Text index columns have a collation, for values inside the proven set;
  - outputs pass strict fsck + gate;
  - Access 2010 opens them without repair, Seeks every Text key, and its Compact rebuild yields keys our fsck accepts;
  - system tables (flag or `MSys` name) refuse insert, delete and key update — from the first bead on.
- **Invariants:** P3a's I1-I5 and K1-K6 hold unchanged; D1-D10 are not reopened. New:
  - **X1, keys equal Access's:** for every column with a collation, our key bytes equal Access's for every value we key. Keys are produced only inside the proven set; everything else is unkeyable (X3).
  - **X2, collation per column, positively identified:** a Text key uses the table its own descriptor names: LCID 1033, variant byte 0, version 0 or 1. Anything else → no collation: the index stays Unchecked and writes refuse. No fallback to a DB or cohort default.
  - **X3, unkeyable fails closed:** an unkeyable value → `Err`. fsck reports `IndexKeyUnchecked` (F14), never a guessed key and never a new Error. The writer refuses the table (keyable) or the call (Semantics 6) with an error naming the column and the reason. The key path decodes text strictly (an odd-length compressed or UTF-16 value is unkeyable).
  - **X4, no new corpus Error:** the `fsck_baseline` delta may only remove Text Unchecked lines. Any new Error stops the bead and the port gets fixed; the baseline is never blessed to hide one.
  - **X5, writer ⊆ checker:** writer and checker build every `KeyColumn` through one `keys::key_column(col, raw_col, def)` (census B1, B4, B5, and `keyable` B7) and use one encoder, `keys::encode` (D5's shared primitives). No cohort is threaded: the encoder's table choice depends on the sort order only (census A11).
  - **X6, system tables stay closed:** insert, delete and key update refuse on every table with the SYSTEM flag **or** a name starting with `MSys` (ASCII case-insensitive), until P4. Non-key update (P2/P7a) is unchanged.
  - **X9, one admission chokepoint (v5):** admission lives **inside `keys::encode`**, the one function every key byte of census B1/B2, B4 and B5 passes through; no builder can call the text encoder around it. As `encode_text` runs it reports each census A parameter it uses (`Param::{Unit, IOffset, ExtraLen, PCase, UPos, UCount, ZRun, Sections, EntryLen, Composite}`) and `keys::encode` returns `Err` if any value lies outside that collation's limit in `proven.rs`. One A row = one `Param` = one limit = one T5 family. Test `every_encoder_parameter_has_a_limit` fails if `encode_text` reports a `Param` with no limit, and a source-scan test fails if any position- or count-dependent expression in `encode_text` is not next to a `Param` report.
  - **X8, long keys fail closed until proven:** a composite entry longer than 510 bytes is unkeyable (`Err("key longer than 510 bytes, truncation not proven")`) unless the F21 truncation is proven for that collation by corpus or sweep rows; then it is truncated exactly as F21. Never an untruncated over-length key.
  - **X7, uniqueness by encoded key only:** no duplicate check may skip a row on raw-byte inequality of a column whose key is not a bijection of its bytes (Text).
- **Non-goals:**
  - Memo keys (F11: only Jackcess test tables and one MSysSQLComments index; they would need long-value reads in `key_columns`);
  - sort order 1041 and every other non-1033 order (F10: 132 writable-cohort indexes stay Unchecked and refused);
  - General97 and Jet3;
  - Binary, Numeric, Complex and DateTimeExtended keys;
  - ACE15+;
  - writes to system tables, and P4 itself;
  - collation-aware reading (the read path never uses indexes);
  - wasm write (P8).
- **Decisions (do not relitigate):**
  - **E1:** port Jackcess's structure as is (handler classes, sections, trimming). Embed the four tables with `include_str!` and parse each once into a `OnceLock` (parse failure → `Err`, not panic). No code generation. `ponytail:` about 800 KB of text in the `write` build; compact it in P8 if wasm size matters.
  - **E2:** encode from UTF-16 units: strict decode of the raw bytes with the column's `def.text_encoding`, then `.encode_utf16()`. A decode error is an unkeyable value (X3). The encoding reaches the encoder through `KeyColumn` (`KeyType::Text { coll, enc }`), set by `key_column`.
  - **E3:** `KeyType::Text { coll: Collation, enc: TextEncoding }`. `encode_column` skips the fixed-size check for Text. The builders and `KeyType::of` call sites (F16) go through `keys::key_column`.
  - **E4:** uniqueness = equality of encoded keys (P3a's K4 is unchanged): case-folded for most letters (F5) and trailing-space-insensitive (F4). The T5 probes record what Access does. If Access accepts a twin, we over-refuse (fail-closed) and record it.
  - **E5 (amended in v2, F13):** the system-table marker is `CatalogEntry::is_system()` **or** a name starting with `MSys` (ASCII case-insensitive). Both are positive markers stamped by Access; `is_system()` alone misses 15+ MSys tables.
- **Open / challenge:**
  - whether ACE12 and Jet4 tables made by Access 2010 get v0 or v1 (T5 records it; it decides which fixture sweeps which collation);
  - whether Access keys one sort order identically in every file format (Jackcess assumes so, census A11; T3's 100% per cohort tests it);
  - whether the corpus exercises U, P, Z and surrogates at all (T3 prints coverage; the sweep fills the gaps);
  - whether Access truncates long keys as F21 says (X8 refuses them until T4 proves it);
  - licence metadata: Apache-2.0-only code under a crate declared `MIT OR Apache-2.0` (asked of the user at PR time; T0 adds headers + NOTICE either way).
- **Blast radius:**
  - new `write/collate/`: `mod.rs`, four `.txt` tables, `NOTICE`, a generated proven-set data file;
  - changed: `write/keys.rs`, `write/tdef_raw.rs` (`RawColumn.sort`), `write/fsck/indexes.rs` (`key_plan`), `write/ibuild.rs`, `write/edit.rs` (system guard, `check_keys`), `write/session.rs`;
  - `crates/jetdb/tests/fsck_baseline.txt`, tests, the CLI error text, docs EN+JA, the README license note, `scripts/vm/`;
  - read path untouched (golden-0j stays empty).
- **Actor census:** the session is the only writer; after save, Access is the actor (VM T8). Writer entry points that can touch a system table: insert, delete, update (`edit.rs` `refuse_table` + update planning) — all three get the X6 guard in T-0.
- **Cohort markers:** the collation comes only from the column's own descriptor bytes (X2); the proven set narrows on top of it, never replaces it.
- **Conserved resources:** unchanged from P3a (pages, row slots, AutoNumber counter, unique-key space). Text keys are longer, so trees grow more pages. P3a's `alloc_page` path and the page-1 global-map growth refusal cover this.
- **Destructive actions:** none new. Delete on text-keyed tables follows P3a's semantics; T-0 removes delete on system tables.

## Semantics
1. **Encoding** (`collate::encode_text(units, coll, ascending, out) -> Result<(), KeyError>`), F1-F4:
   - flag (written by `keys::encode_column`), then the inline codes, END_TEXT and the sections;
   - the P modifier uses `wrapping_add` (Java byte arithmetic);
   - descending appends 0x00, flips every byte after the flag, then appends 0x00 unflipped;
   - empty string → `7F 01 00` ascending, `80 FE FF 00` descending.
2. **Sort order:**
   - `RawColumn` gains `sort: [u8; 4]` = descriptor bytes 11-14;
   - `Collation::of(sort)`: LCID 1033 + variant 0 + version 0 → GenLegacy, version 1 → General, else None;
   - for a column with no collation, the `key_plan` reason reads `Text column, sort order N/var/v`.
3. **Tables:**
   - line *i* of a first-256 table is char *i*;
   - line *j* of an ext table is char `0x100 + j`, counting with D800-DFFF skipped;
   - `Handler = Simple | Intl | Unprint | UnprintExt | IntlExt | Ignored`;
   - General adds the computed surrogate arms; legacy maps surrogates to Ignored. Both are hypotheses until the sweep proves them (open question 6).
4. **Checker:** `key_plan` uses `key_column`. A Text column with a collation is key-compared like any other type. An encoder `Err` counts as unkeyed (F14).
5. **Keyable:** `keyable` accepts a Text column iff its collation is Some, `proven.rs` has a non-empty set for that collation, and the source has no index finding on the table (the existing `session.rs:612-642` rule, which an unkeyed row already trips).
6. **Call-time encode:** before staging, insert and key update run a separate pass, `Table::encode_all_keys(rows)`, over **every real index** of the table (not `checked_indexes`, which skips non-unique ones, F22) for the planned rows. An `Err` refuses at the call with `Unsupported`, the session left byte-identical, never at save.
9. **Long keys (X8):** `keys::encode` measures the whole composite entry. Over 510 bytes: `Err` while `proven.rs` says truncation is unproven for the collation; once proven, `truncate_entry` (port of F21, with `KEY_DIGEST_TABLE`) cuts it. The same function serves writer and checker (X5).
7. **System tables (T-0):** `Table::load` (`edit.rs:114`) records `is_system = entry.is_system() || name.to_ascii_lowercase().starts_with("msys")`. `refuse_table` refuses Insert and Delete on it, and update refuses setting any index column on it, with `Unsupported("… is a system table, which is not written until DDL support")`. A non-key update keeps the P2 path.
8. **`check_keys` pre-filter (X7):** the first-column raw-byte skip applies only when the index's first column is a fixed-size type. For a Text first column every live row is encoded and compared (`ponytail:` O(rows × key cost) per call; cache encoded keys per session if bulk inserts get slow).

## Beads
**Rule for every brief** (as in P3a):
- test filters go after `--`;
- `#[cfg_attr(not(test), expect(dead_code))]` until the first non-test caller lands;
- the report quotes the exact commands and their output: `cargo test -p jetdb --features write -- <filters>`, `cargo test -p jetdb`, clippy with and without the `write` feature;
- a `fit C?/X?/V?` line;
- every named test must fail without its code;
- the orchestrator runs heavy suites on nocct.

**T-1 (S): plan into the repo.**
- Copy this plan with its `## Review verdict` to `docs/write-plan-p3b.md` and commit it.

**T-0 (S): system-table guard (Semantics 7, X6).** Depends on T-1. Closes the F12 gap in the shipped head before any key work.
- Files: `edit.rs` (`Table::load`, `refuse_table`, update planning), tests.
- Tests:
  - `system_table_marker_census`: over the corpus, every catalog table with the SYSTEM flag or an `MSys` name is marked; prints the flag/name split (F13 expected);
  - `refuses_system_table_insert_delete_key_update`: MSysACEs, MSysComplexColumns, MSysNavPaneGroups, MSysNameMap (no index), MSysObjects, MSysAccessStorage, MSysRelationships;
  - `system_table_non_key_update_still_allowed` (P2's `update_msys_access_storage_lv_passes_gate` stays green);
  - the builder reports by name every existing test that wrote a system table and now refuses.
- Done-check: `cargo test -p jetdb --features write -- system_table`, plus the full `cargo test -p jetdb --features write`.

**T0 (S): vendor the tables, pin the Java, licence.**
- Files: `write/collate/{index_codes_genleg.txt, index_codes_gen.txt, index_codes_ext_genleg.txt, index_codes_ext_gen.txt, NOTICE}`; a README EN+JA licence note ("`write/collate` is Apache-2.0, from Jackcess").
- Provenance:
  - `git hash-object` of each table must equal the blob SHA in `res.json`;
  - fetch upstream `GeneralLegacyIndexCodes.java`, `GeneralIndexCodes.java`, `IndexData.java` and `ByteUtil.java` from jahlborn/jackcess at a pinned commit; diff against the copy; record every code divergence (F8) in NOTICE as a **hypothesis** with the sweep row that decides it; pin `trimTrailing`'s exact meaning;
  - NOTICE records the SHAs and the upstream commit.
- Test `collate_tables_parse_with_expected_classes`: line counts 256 / 63 232, and the per-class counts equal F7 (all four tables).
- Done-check: `cargo test -p jetdb --features write -- collate_tables`.

**T1 (M): port the encoder.** Depends on T0.
- File: `write/collate/mod.rs`, with an Apache-2.0 header. Port the upstream behavior where T0 found a divergence, unless the copy's version is the one the sweep later proves; keep the other variant behind a test-only switch so T4 can compare both against the sweep.
- **Owns `Param` reporting (X9):** `encode_text` reports every census A parameter it uses through a `&mut dyn FnMut(Param, u32) -> Result<(), KeyError>` callback; T1 tests it with an accept-all callback. Mapping census row → `Param`: A1, A10, A12 → `Unit`; A2, A3 offset → `IOffset`; A3 length → `ExtraLen`; A3 P cases → `PCase`; A4 → `UPos`, `UCount`; A5 → `ZRun`; A6 → `Sections`; A9 → `EntryLen`, `Composite`; A7, A8, A11, A13 have no free parameter (fixed rules, covered by unit tests + sweep asc/desc).
- Tests. Vectors are hand-derived from the Java; the oracle is T3/T4.
  - `collate_ext_table_skips_surrogate_block`: U+E000 maps to the right line, and U+D7FF to the line before it;
  - `collate_empty_and_trailing_spaces`;
  - `collate_descending_flip_boundaries`;
  - `collate_case_and_accent_collapse` (plus one F5 non-collapsing pair, U+0186/U+0254);
  - `collate_extra_codes_fill_and_trim`: "éa", "aé", "aéa";
  - `collate_extra_code_modifier_wraps`: an I unit with extra 0xFE followed by a P unit (no panic, wrapped byte);
  - `collate_unprintable_offset`: a U character after S and I characters, and after an UnprintExt start;
  - `collate_crazy_codes_and_suffix`: 1, 3, 7, 8 and 15 Z characters; trailing CODE_2 trim; `FF` before unprintables;
  - `collate_general_surrogates_legacy_ignores`;
  - `collate_ignored_only_equals_empty`;
  - `collate_strips_trailing_spaces_after_truncation`;
  - `collate_strict_decode_rejects_odd_length`;
  - `text_key_is_never_a_proper_prefix` (property over random unit strings, biased to the 0x01-bearing units and to I+P wraps, asc and desc; F6).
- Done-check: `cargo test -p jetdb --features write -- collate_ text_key_is_never`.

**T2 (S): read sort orders from the tdef.** Depends on T-1; runs in parallel with T0 and T1.
- Files: `tdef_raw.rs` (`RawColumn.sort`), `keys.rs` (`Collation::of`).
- Tests:
  - `tdef_raw_reads_sort_order`: an ACE14 1033/v1 column, an ACE14 1033/v0 column, and a 1041 column of a `vba*` file;
  - `collation_requires_variant_zero`: a synthetic `[0x09,0x04,0x01,0x01]` → None;
  - `collation_requires_explicit_1033`: a stored sort value of 0 (format default, census A11) → None;
  - `text_sort_order_census`: every save-eligible corpus Text and Memo column is in {(1033,0,0), (1033,0,1), (1041,0,0)}; counts per cohort are printed (F9 numbers expected).
- Done-check: `cargo test -p jetdb --features write -- tdef_raw_reads_sort collation_requires text_sort_order`.

**T3 (M): text keys in fsck — the oracle.** Depends on T1 and T2.
- Files: `keys.rs` (Text arm, `key_column`), `fsck/indexes.rs` (`key_plan`), the call-site swaps in `ibuild.rs`, `edit.rs` and `session.rs`, and `fsck_baseline.txt` (null/empty delta only, below). `keyable` **still refuses Text** through an explicit arm until T6.
- **Owns the X9 limit check:** `keys::encode` passes `encode_text` a callback that checks each `Param` against the collation's limits; T3 ships the production **empty** limit set (every Text key `Err`) and the `#[cfg(test)]` everything-proven set. T4 only fills `proven.rs`.
- Tests:
  - `text_keys_match_corpus`:
    - every index whose Text columns have a collation is key-compared, with 0 `IndexKeyMismatch` and 0 unkeyed rows (100% per (cohort, collation));
    - index and entry counts are printed;
    - floors: ≥ 300 Jet4, ≥ 200 ACE12, ≥ 40 ACE14-legacy and ≥ 170 ACE14-General indexes checked. Teeth: without the Text arm they stay Unchecked, so the floors fail.
  - `text_keys_discriminate_collations`: forcing the General tables onto legacy columns (and the reverse) gives > 0 mismatches;
  - `text_keys_of_unknown_sort_order_stay_unchecked`: a 1041 index, a Memo index, and a synthetic variant-1 column stay Unchecked;
  - `unkeyable_value_is_unchecked_not_error`: a scratch copy with an unpaired surrogate, and one with an odd-length compressed value, in a keyed row gives `IndexKeyUnchecked`, not an Error;
  - `fixed_length_text_keys`: `fixedTextTestV2000`'s Text indexes match, or fixed-length Text columns are refused with a named reason;
  - `pk_real_index_unique_flag_census`: over the corpus, prints whether each primary-key real index carries flag 0x01 (census B8);
  - `long_keys_unkeyable_until_proven`: a synthetic 255-char General value (> 510 bytes) is `Err`, and every corpus entry over 510 bytes is reported unkeyable (Unchecked), never a mismatch; their count is printed (corpus rows over 510 bytes do not count against "0 unkeyed" — they are listed separately);
  - `text_key_coverage_census`: per collation, the distinct units per class (S/I/U/P/Z/X/surrogate) the corpus exercises, the max Z run, and the longest key. This output feeds T4.
- `fsck_baseline` at T3: with the empty production set, a Text index with ≥1 unkeyed row keeps its one `IndexKeyUnchecked` line at the index root (same tuple, `fsck/indexes.rs:509-539`). **Only** Text indexes whose every entry is null-keyed, or that hold nothing, become checked and lose their line. The builder lists each removed line with that reason; any other change stops the bead.
- Until T4 commits `proven.rs`, production builds use an empty proven set (every Text key unkeyable), and only in-crate `#[cfg(test)]` code sees a test-only "everything proven" set. So T3's oracle tests above are **in-crate unit tests** (`write/fsck/tests_*.rs`), not `tests/` integration tests, which link the lib without `cfg(test)` (R4-1). The `fsck_baseline` delta and X4 check move to T4, after `proven.rs` lands; at T3 the baseline must stay byte-identical.
- Done-check: `cargo test -p jetdb --features write -- text_keys text_key_coverage unkeyable fixed_length long_keys fsck`.

**T5 (M, VM): P3b fixtures built by Access.** Depends on T0 (the vendored tables; R4-3) and T2 (`RawColumn.sort` for the sort-order assertion; R5-1). Parallel VM lane, started right after T0. `sweep-rows.py` reads the committed `write/collate/index_codes_*.txt`, never the paused-results copy.
- `scripts/vm/make-p3b-fixtures.ps1` builds `crates/jetdb/tests/write-fixtures/p3b-{jet4.mdb, ace12.accdb, ace14.accdb}`, starting from copies of the P3a fixture bases.
- **Per collation:** the script records the sort-order bytes Access gave each file. Each of GenLegacy and General needs one sweep file; if no default database gets one, the script makes a second database with the other "New database sort order" setting (`Application.SetOption "New Database Sort Order"`). A collation with no sweep file gets an empty proven set (all its keys unkeyable). The other cohorts get `t_text` only (plumbing, census A11).
- **`t_sweep`:** seq Long PK, `s` Text(255) with one ascending and one descending non-unique index.
  - One row per BMP unit that the tables classify (skip U+0000; record what DAO refuses — refused units are unproven).
  - Combination rows covering every failure surface: S+I+U+P orders, 1..15 Z characters, Z followed by U, U after P, I+P wrap units, ignored-only strings, trailing spaces, the empty string.
  - **Parameter families (X9):** the "Proof family" column of census A, one family per row, generated by `scripts/vm/sweep-rows.py` from that table (not written by hand): I at every offset 0..254; I-runs 1..64; Z-with-extras; extras ≤0x02 at the end and inside; X between I; P after wrap-prone I units; P at offset 0; P at offset > 0 with no earlier extras; U at every position 1..254; U after I-runs and after both P cases; U then later I; U counts until the key passes 510 bytes; Z runs 1..255 (suffix repeats 1..37); all-CODE_2 Z runs; Z then U; each of the 8 section combinations plus extras that trim to nothing; trailing spaces. Every family goes into both the ascending and the descending index (A8). About 3 000 rows per collation. A second table `t_sweep2` (Long, Text) composite unique index carries the A9 composite long rows.
  - **A12 storage:** the sweep table is written by DAO, so Access chooses compressed storage; `t_text` also gets copies written as uncompressed UTF-16 (Unicode compression off on a twin column), so both raw forms of the same value are checked.
  - Long rows for F21: 255-character CJK, accented, Z-heavy and U-heavy values, at least 20 per collation over 510 encoded bytes, plus pairs that share the first 508 key bytes and differ after (digest discrimination).
  - Surrogates: all 1 024 high and 1 024 low units at least once each, in valid pairs (A1, A10), in both sweep files.
  - About 63 000 rows, in batches. If it is too slow, sample every Nth unit per class, with N recorded; units not sampled are unproven.
- **`t_text`:** a Text PK; a (Long, Text) unique index shaped like ParentIdName; an IGNORE_NULLS Text index; a non-unique index holding case twins; rows enough for a level-2 root.
- **Probes:** a unique "abc" then "ABC", and "abc" then "abc  ", each recording `accepted` or the DAO error text.
- Test `p3b_fixtures_open_and_select`: versions, row counts, the recorded probe constants, and sort orders.
- Done-check: the P2/P3a UTF-16LE + latin-1 privacy scan (no VM user or machine name).

**T4 (S…L, discovery, timeboxed): triage, proven set, kill gate.** Depends on T3 and T5.
- `text_keys_match_sweep`: the corpus oracle over the p3b fixtures.
- Classify every mismatch by failure surface and fix the port; decide each T0 hypothesis (F8) by its sweep rows.
- **Admission (X9):** the `Param` check in `keys::encode` + `proven.rs` limits per census A row, regenerated from the matching corpus + sweep rows. Tests: `proven_set_regenerates_from_fixtures`; `every_encoder_parameter_has_a_limit`; `encoder_params_are_reported` (the source scan); `value_outside_limits_is_unkeyable` (one case per `Param`, e.g. a U past the max proven position → `Err("UPos 300, more than proven")`); `rebuild_refuses_value_outside_limits` (B4 path: refused at the call, never keyed).
- **Proven set:** generate `collate/proven.rs` with one limit per `Param` (T1 mapping) per collation, from the corpus + sweep rows that matched with 0 mismatches. Units sampled out, refused by DAO, or mismatching are outside `Unit`. Tests `proven_set_regenerates_from_fixtures` (committed file equals one regenerated from the fixtures), `unproven_unit_is_unchecked_not_error`.
- **Prefix detector (F6, R4-2):** test `no_key_is_a_proper_prefix_of_its_successor` over the sorted corpus + sweep keys per index. A hit stops T4 (VM fixture decides Access's order). The tuple order rests on Jackcess's order, not on observed Access behavior.
- **Baseline + X4 (moved from T3, R4-1):** with `proven.rs` in place, the `fsck_baseline` delta: 1033 Text Unchecked lines vanish, nothing else changes, 0 new Errors. The reason text of every remaining and removed Unchecked line goes to a side log keyed by the baseline tuple (F18), attached to the report.
- **Kill gate:** if T1 + T3 + T4 run past about 1 fleet-week (clock starts at T1) without 100% on the units the sweep covers: stop fixing, commit the proven set as it stands (mismatching units out), and record the rest as a follow-up.
- **Truncation (X8, F21):** port `truncate_entry` + `KEY_DIGEST_TABLE`, test-only until proven. Compare it against every over-510 entry of the corpus and the sweep's 255-character rows (asc + desc). All match → `proven.rs` marks truncation proven for that collation and test `long_key_truncation_matches_access` holds; any mismatch → truncation stays unproven and over-long keys stay unkeyable.
- Done-check: `cargo test -p jetdb --features write -- text_keys sweep unproven proven_set no_key_is_a_proper fsck`.

**T6 (L): open writes on text-keyed tables.** Depends on T-0, T3, T4 and T5.
- Files: `session.rs` (`keyable`), `edit.rs` (Semantics 6 and 8), tests.
- **Intended flips** (the builder confirms these and reports any others by name):
  - `tests_keyed.rs:758` `refuses_text_keyed_insert`;
  - `tests_edit.rs:1654` `index_refusal_follows_keyable`;
  - `tests_edit.rs:2163` `setting_indexed_column_follows_keyable`;
  - `tests_fixtures.rs:62-71` (the p2_textkey findings);
  - `tests_index.rs:697` `text_keys_are_unchecked_per_index`;
  - `tests_rebuild.rs:619` `rebuild_refuses_key_dirty_text_index`;
  - `cli_edit.rs:1018` `edit_text_keyed_table_still_refuses_insert` and the other `cli_edit.rs` index-message assertions.
  - Each flipped test keeps a twin that still refuses, on a Memo or 1041 index.
- New tests:
  - `insert_into_text_keyed_table_saves_and_index_equals_rows` (p2_textkey and `t_text`, all cohorts);
  - `delete_from_text_keyed_table`;
  - `update_text_key_rebuilds_only_that_table`;
  - `text_pk_insert_grows_levels`;
  - `refuses_case_only_duplicate_in_unique_text_index`;
  - `refuses_compressed_vs_uncompressed_twin` (a live row stored compressed, a new equal value; F17);
  - `refuses_text_twin_in_non_first_column` (the (Long, Text) index of `t_text`);
  - `trailing_space_duplicate_follows_probe` (reads T5's constant);
  - `refuses_memo_and_unknown_sort_order_keys`;
  - `old_row_outside_proven_set_refuses_table` (census B15);
  - `refuses_case_only_duplicate_in_text_pk` (the PK path of census B8);
  - `refuses_unproven_unit_at_call`: insert and key update with an unproven unit (and with an over-510 value while truncation is unproven) into a **non-unique** Text index → `Unsupported` at the call, session byte-identical (Semantics 6, F22);
  - `system_tables_stay_refused_with_text_keys` (T-0's test, rerun on MSysObjects/MSysAccessStorage now that their keys encode);
  - `key_violation_leaves_session_byte_identical` (text);
  - `ops_fault_at_every_write_step_restore_state` (extended to text).
- Every success test ends with `save_to`, then fsck + gate pass with every rebuilt Text index `checked`, then a reopen through the read API.
- Done-check: `cargo test -p jetdb --features write -- text_ refuses_ system_table insert_ delete_ update_ key_violation ops_fault trailing_space`, plus the full `cargo test -p jetdb --features write`.

**T7 (S): CLI and docs.** Depends on T6.
- `cli_edit.rs` tests: `edit_insert_into_text_keyed_table`, `edit_case_duplicate_exits_1_writes_nothing`, `edit_insert_into_msys_refused`.
- Docs: `docs/cli.md` + `.ja.md` (text-keyed tables; uniqueness = equal keys, case-folded for most letters, trailing spaces ignored; 1041, Memo and unproven characters refused; system tables refused), and `lib_doc.md` == `docs/lib.md` + `docs/lib.ja.md`.
- Done-check: `cargo test -p jetdb-cli --features write -- edit`, plus golden-0j with and without the `write` feature.

**T8 (M, VM): VM verify.** Depends on T7.
- `#[ignore] emit_p3b_vm_outputs` writes to `target/vm-p3b/` through `save()`:
  - inserts, deletes and key updates on `t_text` and `t_sweep` with characters from every class;
  - one ACE14 file made by the `jetdb edit` binary;
  - a 90%-delete shrink copy;
  - `values.tsv` + `sha256.txt`.
- Extend `verify-p3.ps1`:
  - **Seek every key of every unique Text index.** Access encodes the search value itself, so a hit proves its bytes equal ours;
  - a `.Index` scan of every Text index, MoveFirst→EOF, equals Access's `ORDER BY` of the same columns (also the ordering check for F6);
  - Access-side insert of a fresh character sweep plus 200 deletes; then our fsck key-compares every entry Access wrote (Access as the encoder oracle);
  - CompactDatabase, then every check again, plus fsck on the compacted file: 0 Errors and every 1033 Text index `checked`.
- Report: `docs/vm-runs/<date>-p3b-verify.md`.

**T9 (S): format notes, phase log, qa-gate.** Depends on T8.
- Format notes: the Text key layout (F1-F6), the per-column collation incl. the variant byte, 1041 and Memo out, the system-table marker, the probe results, the proven set and its limits.
- Capability-matrix line.
- P4 note: "MSysObjects writes need 1033 collations; 1041 databases stay refused; P4 lifts the X6 guard per table".
- Run qa-gate.

## DAG
```
T-1 ─┬─ T-0 (system guard) ─────────────────────────┐
     ├─ T0 ─┬─ T1 ──────┐                           │
     │      └───────────┼─ T5 (VM lane) ─┐          │
     └─ T2 ─────────────┴─ T3 ───────────┴─ T4 ─────┴─ T6 ─ T7 ─ T8 (VM) ─ T9 (qa-gate)
```
(T5 depends on T0 and T2.)
- Serial executor, plus the VM lane. Order: T-1, **T-0** (closes the shipped gap first), T0, T2; start T5 on the VM; then T1, T3. T4 runs once T5 lands; then T6, T7, T8, T9. If T5 is late, the executor waits after T3; no bead invents a substitute fixture.
- File ownership:
  - T-0 owns the system guard in `edit.rs` (load + refuse paths only);
  - T1 owns `collate/` (T4 adds `proven.rs`);
  - T2 owns `tdef_raw.rs`;
  - T3 owns `keys.rs` (incl. the X9 limit check), `fsck/indexes.rs` and the T3 baseline delta, and makes only the call-site swaps elsewhere; T4 owns `proven.rs` and the full baseline delta;
  - T6 owns `session.rs` and `edit.rs` (`check_keys`, call-time encode).

## Obligation + failure matrix
| Slice | Must check | Can go wrong | Caught by | Bead | inspected |
|---|---|---|---|---|---|
| Tables (`collate/*.txt`) | exact Jackcess blobs; line → char map | an off-by-one over the surrogate gap shifts every char ≥ U+E000 | SHA check; `collate_ext_table_skips_surrogate_block`; per-unit sweep asc + desc | T0, T1, T4 | y (F7 counts) |
| Java provenance | copy vs upstream code | ported logic nobody verified | upstream diff → hypotheses decided by sweep rows | T0, T4 | y (F8) |
| Extra-code trimming + wrap | `trimTrailing(0, 2)`; byte wrap | trims inside; debug-build panic | ByteUtil fetch; `collate_extra_codes_fill_and_trim`; `collate_extra_code_modifier_wraps` | T0, T1 | partial (ByteUtil missing) |
| Unprintable offset | `pos` = extra length + unfilled chars − UnprintExt prefix | comment disagrees with code | `collate_unprintable_offset`; sweep U-after-I / P-prefix rows | T1, T4 | y (:791-821) |
| Crazy codes | packing, CODE_2 trim, suffix repeats | suffix rule differs upstream | `collate_crazy_codes_and_suffix`; sweep 1..15 Z rows; Z-run limit in proven set | T1, T4 | y (:826-889) |
| Descending | flip boundaries | flag or final 0x00 flipped | `collate_descending_flip_boundaries`; corpus `*_desc`; sweep desc index | T1, T3 | y (:685-698) |
| Prefix-freeness | no key a proper prefix of another | btree order wrong for 0x01-bearing units | property test; T8 `.Index` scan vs ORDER BY | T1, T8 | partial (F6) |
| Collation choice | per column, variant byte | per-cohort choice mis-keys 49 ACE14-legacy indexes; variant ≠ 0 keyed | `text_keys_discriminate_collations`; `collation_requires_variant_zero` | T2, T3 | y (F9, F10) |
| Cohort plumbing | same sort order keyed the same in every format (A11) | Access differs per format | T3 100% per cohort; `t_text` in every cohort | T3, T5 | y (`IndexData.java:1620-1634`) |
| Admission surface ⊆ proof surface | every census A parameter bounded by sweep evidence, at the one chokepoint | a U at an unswept position / long extra stream / long Z run keyed with a formula Access doesn't use; output fsck is circular | X9 check in `keys::encode`; census A families in T5; `every_encoder_parameter_has_a_limit`; `encoder_params_are_reported`; `value_outside_limits_is_unkeyable` | T1, T4, T5 | y (census A) |
| Unknown sort order | 1041 / 0 / other version | guessed key | `text_keys_of_unknown_sort_order_stay_unchecked`; `refuses_memo_and_unknown_sort_order_keys` | T3, T6 | y (F9) |
| Unkeyable value | Err → Unchecked; strict decode | new corpus Error; guessed string keyed | `unkeyable_value_is_unchecked_not_error`; `collate_strict_decode_rejects_odd_length`; Semantics 6 | T1, T3, T6 | y (F14, F15) |
| Uniqueness | case, trailing-space, compressed twins; non-first column | duplicate shipped through the raw-byte pre-filter | Semantics 8; `refuses_case_only_…`, `refuses_compressed_vs_uncompressed_twin`, `refuses_text_twin_in_non_first_column`; probes; VM Seek | T5, T6, T8 | y (F17) |
| System tables | refuse I/D/key U by flag or name | MSys tables writable now (F12) or after keys land | `system_table_marker_census`; `refuses_system_table_…`; `system_tables_stay_refused_with_text_keys` | T-0, T6 | y (F12, F13) |
| Fixed-length Text | padding in key | mismatch or wrong key | `fixed_length_text_keys` | T3 | n (F19) |
| Key length (F21) | entries > 510 bytes truncated + digest exactly as Access | untruncated or wrongly digested key shipped; the output fsck can't see it (same encoder) | X8 refuse-until-proven; `long_keys_unkeyable_until_proven`; `long_key_truncation_matches_access` over corpus + sweep long rows; T8 Seek | T3, T4, T5 | y (`IndexData.java:1441-1467`) |
| Call-time refusal | every index encoded before staging | unproven unit in a non-unique index staged, fails at save | `Table::encode_all_keys`; `refuses_unproven_unit_at_call` (non-unique) | T6 | y (F22) |
| golden-0j | read path unchanged | — | golden both ways | every bead | y |
| VM | Access ordering, Seek, Compact | Access repair prompt; Seek misses | T8 report | T8 | partial |

## Invariant → guard map
| Invariant | Test | Prod runtime guard |
|---|---|---|
| X1 | `text_keys_match_corpus`, `text_keys_match_sweep`, T8 Seek + post-Compact fsck | proven set in the encoder. The output fsck compare uses the same encoder, so it is **not** evidence of Access-equality (circular); the only runtime evidence is the source-index compare, and an empty table has none — hence the proven set |
| X2 | `tdef_raw_reads_sort_order`, `collation_requires_variant_zero`, `text_keys_of_unknown_sort_order_stay_unchecked`, `text_keys_discriminate_collations` | `Collation::of` returns None → no key |
| X3 | `unkeyable_value_is_unchecked_not_error`, `collate_strict_decode_rejects_odd_length`, `refuses_unproven_unit_at_call` | encoder `Err` → Unchecked / refusal |
| X4 | T3 baseline delta (0 new Errors) | — |
| X5 | the call-site swap (one `key_column`) | shared encoder |
| X6 | `system_table_marker_census`, `refuses_system_table_insert_delete_key_update`, `system_table_non_key_update_still_allowed` | flag-or-name refusal in `refuse_table` / update |
| X9 | `every_encoder_parameter_has_a_limit`, `encoder_params_are_reported`, `value_outside_limits_is_unkeyable`, `rebuild_refuses_value_outside_limits`, `proven_set_regenerates_from_fixtures` | `Param` limit check inside `keys::encode` |
| X8 | `long_keys_unkeyable_until_proven`, `long_key_truncation_matches_access` | length check in `keys::encode` → `Err` until `proven.rs` marks truncation proven |
| X7 | `refuses_compressed_vs_uncompressed_twin`, `refuses_text_twin_in_non_first_column`, `refuses_case_only_duplicate_in_unique_text_index` | Semantics 8 in `check_keys`; gate re-checks uniqueness on save (P3a K4) |
| P3a K1-K6 | the P3a suites stay green | unchanged |

## Pre-mortem (lessons run forward)
1. **One wrong table line silently mis-sorts** → corpus 100% + per-unit sweep; the always-on proven set keeps unswept units out.
2. **The copied Java was edited** (F8) → upstream diff at a pinned commit; divergences are hypotheses decided by sweep rows.
3. **The corpus never exercises U/P/Z/surrogates** → T3 coverage census; the sweep fills the gaps; uncovered units fall outside the proven set.
4. **Access treats case twins as distinct** → T5 probe; we over-refuse (fail-closed) and record it.
5. **System tables writable** — already true for some at `ec80774` (F12) → T-0 lands first, marker = flag or name.
6. **Long Text keys** → over 510 bytes Access truncates + digests (F21): X8 refuses until the sweep proves the port; past that, P3a's `build_refuses_entry_longer_than_page` still guards the page.
7. **Opening Text keys changes which P2 updates are key updates** → T6 runs the full P2/P3a suite; inventory of flips.
8. **Sweep fixture too slow in the VM** → batches; sampling fallback with recorded N; unsampled units unproven.
9. **800 KB of embedded tables bloats builds** → `write` feature only; P8 revisits.
10. **A duplicate check optimised on raw bytes** (F17) → X7 + Semantics 8; grep the writer for other raw-byte comparisons of key columns in T6.

## Open questions (defaults)
1. Memo keys: **out** (F11). Revisit when a real user table needs one.
2. Sort order 1041 and others: **out**. Consequence for P4: databases created under a Japanese locale cannot get DDL (their system tables are 1041).
3. Sort value 0 / variant ≠ 0: **refuse** (none in the corpus).
4. System tables: **refuse** insert, delete and key update (flag or `MSys` name). P4 lifts this per table.
5. Embedding: **`include_str!` + `OnceLock`**; revisit in P8.
6. Surrogates — General's formula and legacy's "ignore": **keyed only if the T5 sweep proves them**; otherwise outside the proven set.
7. Sweep size: **all classified BMP units**; every-Nth fallback.
8. Licence metadata of the crate (Apache-2.0 port inside `MIT OR Apache-2.0`): **ask the user at PR time**; T0 ships headers + NOTICE + README note.

## Sizes (fleet focused clock)
- 12 beads: S×6 (T-1, T-0, T0, T2, T7, T9), M×5 (T1, T3, T5+VM, T8+VM, T4 if clean), L×1 (T6). T4 is discovery and can grow to L.
- Clean oracle: about **3-5 focused fleet-days**, medium confidence. With discovery hits: up to about 1.5 fleet-weeks, capped by the kill gate.
- Calendar extras: two VM runs (T5, T8) in the shared queue.

## Verification (last step: qa-gate)
- **Every bead:** `cargo test -p jetdb --features write`, `cargo test -p jetdb`, `cargo test -p jetdb-cli --features write`, clippy `-D warnings` with and without `write`, golden-0j with and without `write`; `scripts/quality-check.sh` on nocct at T6 and T9.
- **CI:** push only with the user's OK; the P3b tests must be green on all jobs.
- **Code review:** codex terra + Opus `claude-run` arm on the branch diff before T8.
- **qa-gate:**
  - 0r: this plan's receipt;
  - 0j: golden-0j unchanged;
  - live drive: the `jetdb edit` binary on text-keyed fixtures (insert, case-twin refusal, MSys refusal), and `examples/fsck` on the outputs (0 Errors, every rebuilt Text index `checked`);
  - the T8 VM report;
  - UI steps: N/A (library + CLI).

## Disclosures
- Planner (`claude-run --role plan`, Opus) exited rc 3 (tree-changed: `target/` only, from its cargo build). Its output was used rather than rerun.
- Corpus counts F9-F11 are the planner's scans with a possibly stale `examples/fsck`; F5-F8, F12, F13 counts are the round-1 Opus reviewer's scans. T-0/T0/T2/T3 re-measure them.
- Plan-review round 1 (2026-12-12): Opus generic + Sonnet Feasibility/Completeness/Scope lenses + comprehension probe. Opus's final message held only a note; its full review was extracted from its run log.

## Round-1 adjudication (v1 → v2)
| Finding | Source | Verdict | Where |
|---|---|---|---|
| `check_keys` raw-byte pre-filter ships Text duplicates | Completeness #1 (BLOCKING→P0) | accepted, verified `edit.rs:757-789` | F17, X7, Sem 8, T6 tests |
| Text encoding never reaches the encoder | Completeness #2, Opus C12 | accepted (P1) | E2, E3 |
| `is_system()` misses most MSys tables | Opus A1 (P0) | accepted, verified `format.rs:619`; E5 amended | F13, X6, Sem 7 |
| System tables writable at `ec80774` | Opus A2 (P0) | accepted, verified `tests_edit.rs:1336-1341`; pre-existing in our phase → own early bead | F12, T-0 |
| Java not SHA-verifiable; legacy surrogates unproven | Opus B1 (P1) | accepted | F8, T0, OQ6 |
| Variant byte 13 ignored | Opus B2 (P1) | accepted | F9, X2, Sem 2, T2 |
| Per-(cohort, collation) proof not enforced | Opus B3 (P1) | accepted: proven-pair list | glossary, X1, Sem 5, T3, T5 |
| Unproven units keyed unless kill gate | Opus B4 (P1) | accepted: proven set always on + Z-run limit | glossary, T4 |
| F6, F8 flipBytes, F15 sites, F5 case, F7 gen counts, keyable mechanism, X1 circular guard, baseline reasons, strict decode, fixed-length Text, wrap-add | Opus C1-C11, Feasibility, Completeness | accepted (P2, folded) | F5-F8, F14-F19, T1, T3 |
| Licence SPDX | Opus C13 (P2) | escalated to the user at PR time | OQ8 |
| `cli_edit.rs:1018` flip missing | Feasibility | accepted | T6 |
| Class letters, cohort, kill-gate clock, error type undefined | Probe | accepted (text) | glossary, T4 |
| Scope | Scope lens | PASS | — |

## Round-2 adjudication (v2 → v3)
| Finding | Source | Verdict | Where |
|---|---|---|---|
| Copy truncates entries > 510 bytes to 508 + CRC digest; plan had no step, the output fsck can't see it | R2 B1 (P1) | accepted, verified `IndexData.java:1441-1467` | F21, X8, Sem 9, T3, T4, T5 long rows, matrix |
| Call-time encode would reuse `checked_indexes`, which skips non-unique indexes | R2 B2 (P1) | accepted, verified `edit.rs:632-640` | F22, Sem 6, T6 test |

## Round-3 adjudication (v3 → v4) — cap reached
| Finding | Source | Verdict | Where |
|---|---|---|---|
| Encoder has no cohort (`TableDef` carries none); pair gate would live in `keyable` only | R3-1 (P1) | accepted | X5 (cohort in `KeyType::Text`, `key_column` → None), T4 test, matrix |
| Proven set bounds units + Z run only; U position, extra-code length, mixes unbounded | R3-2 (P1) | accepted, fixed at one chokepoint | X9 `admit`, T5 parameter families, T4 tests |

**Class diagnosis.** Rounds 1-3 produced 6 P1/P0 of one class: *the encoder keys a wider surface than the proof covers* (B3 pairs, B4 units, R2-B1 length, R3-1 cohort, R3-2 shape). Each round named one more dimension by hand. v4 is **not** fresh-eyes gated (3-round cap). The user chose a root-cause census (2026-12-12) → v5.

## Census adjudication (v4 → v5)
| Item | Verdict | Where |
|---|---|---|
| Proven pairs (R1-B3) and cohort threading (R3-1) | **withdrawn**: both rest on my v1 X1 wording "per (cohort, collation)"; the encoder has no cohort input (census A11). Per-cohort corpus 100% kept as a plumbing check | X5, Sem 5, T3, T5, matrix |
| Admission as a separate `admit` call (v4 X9) | moved inside `keys::encode` (census B: the one function all key bytes pass) | X9 |
| Proof dimensions | taken from census A rows; families no reviewer named added: Z runs 16..255, 8 section combinations × asc/desc, X between I, P first, all 2 048 surrogate units | T5 |
| Writer assumptions | B2 and B7 were the only P3a sites relying on a fixed-key assumption Text breaks; B6 holds; B8 is the backstop | census B |

## Round-4 + census fresh-eyes adjudication (v5 → v6)
| Finding | Source | Verdict | Where |
|---|---|---|---|
| Test-only proven set invisible to `tests/` binaries; baseline delta unobservable at T3 | R4-1 (P1) | accepted | T3 note; baseline + X4 move to T4 |
| `(key, ptr)` tuple order ≠ `key‖ptr` byte order for prefix pairs; switch to bytes | R4-2 (P1) | **fix rejected, gap accepted**: Jackcess orders by tuple (`IndexData.java:139-160, 2314-2339`), same as P3a; a prefix pair stops T4 and a VM fixture decides | F6, B12 |
| T5 reads tables before T0 commits them | R4-3 (P1) | accepted | T5 deps, DAG |
| A1 low table missing; ranges (inline 1..8 B, extras to ~765 B) | census review | accepted | A1, A3, A4 |
| P at offset > 0 with no extras modifies a fill byte (verified `GeneralLegacyIndexCodes.java:735-766`); Z units with extras; extras ≤0x02 | census review | accepted | A3, `Param::PCase`, T5 |
| U `extraLen` timing; section presence after trim; crazy-all-trimmed | census review | accepted | A4, A6 |
| 255-unit cut splits a surrogate pair | census review | accepted (Memo-only in practice) | A7 |
| CRC details; composite entries | census review | accepted | A9, `Param::Composite`, `t_sweep2` |
| D880-DB7F ignored; five low bands | census review | accepted | A10 |
| Sort value 0 → format default | census review | accepted: X2 already refuses it (OQ3); test added | A11, T2 |
| Raw→units (compression) and entry assembly rows | census review | accepted | A12, A13, T5 |
| 9 missing B sites | census review | accepted; 7 hold or are rewired, none breaks a new invariant | B9-B17 |
| B8 backstop misses PK if its real index lacks flag 0x01 | census review | accepted: census test + PK duplicate test; X7 is the primary guard | B8, T3, T6 |
| Root cause: enforcement per caller, not a partial encoder | census review (independent) | **agrees with the v5 diagnosis** | X9 |

## Round-5 adjudication (v6 → v6.1)
| Finding | Source | Verdict | Where |
|---|---|---|---|
| T5's sort-order assertion needs T2's `RawColumn.sort` | R5-1 (P1, sequencing) | accepted: T5 depends on T2 | T5, DAG |

## Review verdict
- verdict: NO-BLOCKERS (with disclosure)
- gated-by: R5 fresh-eyes `claude-run --role review` Sonnet (no history), on contract-version 6. It found 1 P1, a dependency edge (R5-1), which was folded into v6.1 and not re-gated. Its other checks of the Java and repo claims passed.
- path: R1 (Opus + 3 Sonnet lenses + probe) → R2 → R3 (cap) → user chose root-cause census → census fresh-eyes (blind Sonnet, independent root cause agrees) → R4 → R5
- contract-version: 6.1 (approved by the user 2026-12-12); 6.2 = post-approval consistency fixes from an advisor pass (bead ownership of X9, the T3 baseline delta verified at `fsck/indexes.rs:509-539`, T4 prefix detector, T-0 first), not re-gated
- date: 2026-12-12
- comprehension-probe: R1, 4 gaps fixed (glossary)
- open P2 backlog: none recorded beyond R1 P2s folded

## Execution log
- **T0 (2026-12-12):** the Java copy is byte-identical to upstream Jackcess `be0a213`; F8's divergence hypotheses are void. `.gitattributes` keeps the tables out of EOL conversion (Windows checkouts).
- **T2 (2026-12-12):** census over the save-eligible corpus (system tables included): Jet4 (1033,0,0) 1093 / (1041,0,0) 405; ACE12 1018 / 231; ACE14 (1033,0,1) 832, (1033,0,0) 278, (1041,0,0) 121. Nothing outside the three sort orders.
- **T5 recipe (2026-12-12), from existing fixtures, no VM probe needed:** new tables in a DAO `dbVersion40` Jet4 file get (1033,0,0); in a copy of `testV2007` (1033,0,0); in a copy of `testV2010` (1033,0,1) (`p2-*`, `p3-*` fixtures). So the GenLegacy sweep goes into `p3b-jet4.mdb`, the General sweep into `p3b-ace14.accdb`.
- **F6 resolved (T1, 2026-12-12):** the property test found proper-prefix pairs of ascending keys, e.g. GenLegacy "A" = `4A 01 00` vs U+0302 U+20E1 U+00AA = `4A 01 00 03 00`. Every pair comes from a P modifier wrapping an extra-code byte to 0x00: no table extra code contains 0x00, no inline code starts with 0x00, the fill byte is 0x02, and the crazy / unprintable sections start with 0x01 and their entries with bytes ≥ 0x80. A random census without P units found 0 pairs (both collations, both directions); descending found 0 with P units too. **Decision:** the encoder reports a wrap to 0x00 as `PCase` 3, which the proven set never admits, so such values are unkeyable (fail-closed) and no keyed value forms a prefix pair. This replaces T4's "stop and decide Access's order by a VM fixture" for this class: tuple and byte order differ only when the longer key continues with a byte below the row pointer's first byte, which needs a second wrap and a file over ~4 MB. The property test runs with `PCase` 3 refused and finds no pair; T4's sweep detector still runs over corpus + sweep keys and stops on any pair of another class.
- **T3 (2026-12-12):** with every limit admitted (test only), the corpus keys of 829 Text indexes equal Access's (Jet4 GenLegacy 330, ACE12 GenLegacy 243, ACE14 GenLegacy 51, ACE14 General 205; ~1.08 M entries); keying with the other collation gives ~520 k mismatches. One corpus entry over 510 bytes (`testUnicodeCompV2003.mdb`, 685 bytes) equals our **untruncated** key. Every primary-key real index carries flag 0x01. Baseline: 315 lines removed (Text indexes with no non-null entry), none added.
- **T5 VM run (2026-12-12):** Jet4 (DAO 4.0) and ACE12 (copy of `testV2007`) are GenLegacy, ACE14 (copy of `testV2010`) General; Access refused no sweep row (72 706 + 70 legacy, 73 498 + 70 General). Probes, the same in every format: "abc"/"ABC", "abc"/"abc  " and ""/" " are duplicates of a unique Text index; U+0186/U+0254 are not (E4 holds). **The fixtures (38 MB) stay local by the user's decision** (gitignored): rebuild them with `scripts/vm/make-p3b-fixtures.ps1`; fixture tests skip without them, so CI does not regenerate `proven.rs`.
- **T4 (2026-12-12):** `collate/proven.rs` is generated from the corpus and the T5 sweeps. A unit gets in only if a matching key shows it both before an offset-dependent item and with none after it, and it is never alone in a differing key. Result: GenLegacy 3 994 units, General 2 663. Max limits: GenLegacy IOffset 252, UPos 254, ZRun 219; General IOffset 168, UPos 250; UCount 126. EntryLen stays ≤ 510.
  - **Sweep:** 886 keys differ from Access's. None of them can be keyed with the production table (`text_keys_match_sweep`). The classes found:
    - **(a) Context marks.** Access writes `FF FF` for iteration and prolonged-sound marks and similar units. GenLegacy: 0651 3005 3031 3032 309D 309E 30FC-30FE FE7C FE7D FF70. General: 3005 3031-3035 303B 309D 309E 30A0 30FC-30FE A015 FD24 FD6F FF70. Their key depends on the unit before them, which Jackcess does not model.
    - **(b) Expansion letters.** Access counts 01F2 (GenLegacy) and 00FE (General) as two characters, so every later unprintable position moves by one. This explains 276 `Urun-mixed` rows. Both letters lack before-item evidence and are out of the set.
    - **(c) Trailing codes.** General 06D6/06D7 get an extra trailing code, and 1DCA/1DFF (ignored) get `FE`.
    - **(d) Mixed rows.** The other General `combo:rand` rows each hold an out-of-set unit near the first difference, except one row. In that row the shift sits among in-set units 305A 306B 3225 31F1 31F7. Bead T5b (pair rows, below) attributes it.
  - **Truncation (F21):** unproven. 808 Jet4 and 1 668 ACE14 sweep entries equal the truncated form, but corpus `testUnicodeCompV2003.mdb` holds a 685-byte untruncated entry, and 84/103 long sweep entries already differ before byte 508. So no format-independent rule holds, and X8 keeps refusing entries over 510 bytes.
  - **Prefix detector:** the 2 hits are on `binIdxTestV2010.accdb` (a Binary index with no Text column), outside P3b, so T4 does not stop.
  - **PCase 3:** 0 rows in the corpus or the sweep.
  - **Baseline delta:** 419 Text `IndexKeyUnchecked` lines removed, none added.
- **T5b (2026-12-12, opened by T4):** the before-item rule leaves out common punctuation (`! " # $ % ) * + , . / : ; < = ? @ [ \ ] ^ \` { | }`) and most non-Latin units. The reason is sweep coverage, not an observed mismatch: the T5 sweep put each unit alone. Fix: `sweep-rows.py --pairs` writes one `t_pair` row per unit (and per surrogate pair), followed by U+00E9 and U+0001, which are proven in both collations. `add-p3b-pairs.ps1` adds that table to `p3b-jet4.mdb` and `p3b-ace14.accdb`. A differing pair row excludes its lead unit (`PAIR_REF`, `pair_lead`).
  - **Result (2026-12-13):** Access stored all 64 511 `t_pair` rows in both files and refused none. Proven units: GenLegacy 3 994 → 65 493, General 2 663 → 35 617. Max limits: GenLegacy IOffset 252, ExtraLen 253, UPos 254; General IOffset 168, ExtraLen 169, UPos 250. Baseline: 27 more Text `IndexKeyUnchecked` lines removed, none added.
  - **(e) `FD` units, General** (superseded by T4b: these are 4-byte sort elements, now keyed). In General, 28 893 lead units differ from Access. 28 287 of them are every ext-table unit with a 4-byte `FD xx yy zz` inline code. On these Access puts the next unprintable code one character later (`80 0F` → `80 13`); the extra codes are unchanged. Jackcess does not model this, so these units stay out of the set: they are refused, not keyed. This also explains row (d): 3225 is one of these units. The rest are expansion letters (Æ, ヿ, ㎠, …: Access counts 2-4 characters), the context marks of (a), and 0EC6-0ECB (Access fill `00` where we write `02`). GenLegacy has 41 such units, all expansion letters or context marks.
  - **U+FEFF:** Access stores a value that starts with U+FEFF uncompressed (`FF FE …`). Every reader, Jackcess included, takes those bytes for the compressed-text marker. The key path refuses the row, and the writer already refuses such values (`encode.rs`). `text_keys_match_sweep` checks that this is the only such row.
- **T6 (2026-12-13):** `keyable` accepts Text keys with a collation. `check_keys` encodes every real index for the new rows, so an unproven value is refused at the call (Semantics 6). It also skips the first-column raw-byte pre-filter when that column is Text (X7). Write tests: 1352 passed. Teeth:
  - with the pre-filter forced on, the case, PK and compressed twin tests fail;
  - with encoding moved back below the unique skip, or the non-unique skip restored in `checked_indexes`, `refuses_unproven_unit_at_call` fails.
  - **Finding:** the Access-written `t_text` rows are not keyable as shipped. 231 GenLegacy rows and 530 General rows hold ß (U+00DF) or other units outside the proven set, so the source fsck refuses the table. Tests start from a copy with those rows deleted and the file saved (`clean_t_text`).
- **T4b (2026-12-13, opened by T6):** ß, Æ, Œ, Þ, Ĳ, Ǉ, the ﬀ ligatures and the General multi-element codes (every 3-8 byte inline code, which includes T5b's "(e) FD units") are one encoder mismatch. Access advances the character position by the number of **sort elements** in a unit's inline code; Jackcess always advances it by 1. Over every swept unit the element count fits:
  - **General:** ⌈inline bytes / 2⌉;
  - **GenLegacy:** a letter byte followed by a letter byte is one 1-byte element, and any other byte starts a 2-byte element (several boundary choices tie on the data).
  - **I-class:** the extra code masks the shift until the element count exceeds the extra length.
  - **Out of scope:** the context marks (U+0651, U+3005, U+309D, U+30FC…, which Access keys as `FF FF`) and the X units that Access gives an extra byte are different classes.
  - **Result:** Access tracks two positions, both counted from the inline code.
    - Extra codes are placed by **element**, unprintable codes by **word**.
    - A General element is 2 bytes, or 4 when it starts with `FD`. A word is 2 bytes.
    - That explains T5b's "(e) `FD` units": an `FD` code is one element but two words, so it moves the unprintable code by one and leaves the extra codes alone.
    - In GenLegacy, a word is one element.
    - An extra code also counts one character per byte, because a table code holds one extra byte for each element it covers.
    - Code: `encode.rs` `advance()`. Test `collate_positions_count_sort_elements` pins four Access pair keys (ß in both collations, U+4DB5, U+FBEA); each differed before the fix.
  - **New `Param::Positions`:** reported before each extra or unprintable code, it is how many places that code sits from where Jackcess's count puts it (the fill before an extra code; the unprintable position). Jackcess counts one place per unit and one extra char per unit with extra bytes. Nothing else in the key depends on the count.
    - Two earlier versions over-refused. "The most places one unit moved", reported per unit and then before each code, put 6 `testIndexCodes*` Table14 indexes (17 800 rows each) back to Unchecked.
    - Their rows hold Ǆ (U+01C4, inline `4F 78`): 2 elements **and** 2 extra bytes. So `charOffset − numChars`, and every fill and unprintable position after it, is the same under both counts. The keys are identical, which is why these rows matched before and after T4b.
    - The data contradict the plan's "the element count is a function of the unit, `Unit` covers it". Two writers of General legacy disagree.
    - Access 2010 (all `p3b-jet4` / `p3b-ace12` pair and `t_text` rows) moves by element.
    - The corpus entry of `testUnicodeCompV2003.mdb` (a Jackcess test file, row U+0001..U+00FF) moves by one per unit, as Jackcess does. It first differs at Æ, and is 685 bytes and untruncated, which Access 2010 never writes. Whatever wrote it, Jet 4.0 or Jackcess, may have written other General-legacy files too.
    - So the generator cuts the GenLegacy limit to `Positions` 0. Admitted GenLegacy keys stay byte-identical to the pre-T4b encoder. A value is refused there only where the two counts place a code differently, e.g. ß, Æ, Œ followed by an extra or unprintable code: 28 `t_pair` and 112 `t_sweep` rows of `p3b-jet4`, none of `t_text`.
    - General is written only by ACE, so it gets the measured limit, 5.
    - **Known ceiling (General):** 28 862 units drift, all by 1 except a few by 2. They include every CJK ideograph U+3400-9FFF (a 4-byte `FD` element is 2 words; Jackcess counts 1) and the expansion letters. Ideographs drift only before an unprintable code. So a General value with more than 5 ideographs before a hyphen or apostrophe is refused at the call (fail-closed). Lifting this needs Access rows with longer drifts: a VM family "U after FD runs of 1..255" (T8), or the long rows once T4c counts truncated entries as evidence.
    - `value_outside_limits_is_unkeyable` builds the General case by repetition (copies of the first drifting unit, then é or U+0001); one unit cannot drift past the limit. T4c raised the limit to 63 (below).
    - Guard: `long_key_truncation_matches_access` now fails if a long entry that differs before byte 508 is refused only by its length. With the GenLegacy limit lifted, it fails on this row.
  - **Evidence:**
    - After the fix, `text_keys_match_sweep` finds 0 differing `t_text` rows in all three files.
    - The `t_pair` and `t_sweep` rows that still differ (jet4 13 + 14, ace14 27 + 22) all belong to the out-of-scope classes.
    - The combination rows of `t_sweep` already put weighted units away from the lead, and all of those rows match (GenLegacy: I 476, S 114; General: FD 667, I 504, S 129). So no VM family was needed.
    - Truncation (F21): ACE14 General 1 771 of 1 771 long entries now equal the truncated form (T4 had 1 668 of 1 771). Jet4 GenLegacy 892 of 893; the other one is the `testUnicodeCompV2003` entry. T4's "84 of 103 differ before byte 508" came from this encoder bug. Wiring truncation is bead **T4c**; production still refuses entries over 510 bytes, and the test pins the measured state.
  - **Proven set:** GenLegacy 65 521 units, `Positions` 0; General 35 617 → 64 479 units, `Positions` 5, IOffset 169.
    - 31 General units are out:
      - the context marks of (a);
      - 06D6/06D7, FD24/FD6F and A015;
      - 0EC6-0ECB (Access fills with `00`);
      - the X units to which Access adds an extra byte (0B3C/0B3D, 0B70, 0DCA, 0E4C, 1DCA, 1DFF).
    - Baseline: unchanged.
    - In the T6 tests, `scrub_t_text` now finds every `t_text` row keyable in all three files (before T4b, ß rows were outside the unit set).
- **T4c (2026-12-13): long keys (X8, F21).**
  - `keys::encode` reports a new `Param::Truncated` for each text collation of the entry: 1 when the whole entry is over 510 bytes, else 0. Where the proven set admits 1, the entry is cut to 508 bytes plus the 2-byte digest (`truncate_entry`, moved from the tests into `keys.rs`). Otherwise the call is refused (`key longer than 510 bytes, truncation not proven`). `EntryLen` and `Composite` are checked on the cut entry. An over-510 entry with no text column is refused as before.
  - Evidence: a corpus or fixture entry over 510 bytes whose cut form equals Access's stored entry counts as a matching key. Its parameters (from the full, uncut build) join the proven set with `Truncated` 1. A 16-bit digest could collide (1 in 65 536 per entry), and a limit value may rest on a single such entry; this risk is accepted.
  - Proven set: General `Truncated` {0, 1} (1 771 of 1 771 long ACE14 entries match). GenLegacy `Truncated` {0}: the generator forces it, because the `testUnicodeCompV2003` writer stores an entry over 510 bytes whole (685 bytes). Its limits grew only where the value already needs an over-510 entry: IOffset/ExtraLen 258, UCount/ZRun 255.
  - General limits from the long rows: IOffset 169 → 260, ExtraLen 169 → 256, UPos 250 → 255, UCount 126 → 255, ZRun 219 → 255, **`Positions` 5 → 63**. The CJK ceiling of T4b moves from 5 to 63 ideographs before a hyphen or apostrophe. Those drifts sit in the unprintable section, past byte 508, so the digest is their evidence.
  - Tests: `long_keys_unkeyable_until_proven`, `long_key_truncation_matches_access` (production output equals `truncate_entry` of the full key, asc and desc, exactly where the set admits 1), the `Truncated` case of `value_outside_limits_is_unkeyable`, and `refuses_unproven_unit_at_call` (General inserts and updates a 255-ideograph row, saves, and `verify_text` passes). AllProven test mode still refuses `Truncated` 1, so the scans keep their over-510 bucket.
  - Baseline unchanged; the write suite, clippy both ways and the CLI suite pass.
- **Code review before T8 (2026-12-13):** codex terra (`task`, high) and the Opus `claude-run` review arm on the production code of `ec80774..3012f7e`, one batch. The diff holds 137 000 lines of vendored tables, so terra ran as a scoped read-only `task` instead of `review`. Both found no defect. Opus checked `truncate_entry` and the key digest against `IndexData.java:1450-1488`, the crazy-code suffix, and the cut-then-trim of trailing spaces. One gap against X3: a refusal named the index but not the column. `Table::encode_key` now names the column whose value alone is unkeyable; `refuses_unproven_unit_at_call` checks it (fails without the change).
- **T8 (2026-12-13): VM verify, 5/5 PASS** ([vm-runs/2026-12-13-p3b-verify.md](vm-runs/2026-12-13-p3b-verify.md)).
  - `emit_p3b_vm_outputs` writes jet4-text, ace12-text, ace14-text, ace14-shrink and the `.values.tsv` of ace14-cli-text (made by `jetdb edit`). The outputs are byte-identical across emits. `check_p3b_vm_returns` runs fsck over what Access returns. `scripts/vm/verify-p3b.ps1` checks each file before and after Compact: values; a Seek of every key of every unique Text index (Access encodes the search value itself); the `.Index` scan of every Text index against Access's own `ORDER BY` (runs of equals from a `GROUP BY`); Access-side inserts of fresh values plus 200 random deletes per table.
  - Results: every Seek found its row (6 002 to 15 233 per file); text orders 31/31 before and after Compact; every Access insert succeeded and reads back. fsck of the 10 returned files (mutated and compacted): 0 Errors, all 62 Text indexes of the written tables key-compared. So every entry Access wrote, and every entry its Compact rebuilt, equals our encoder's key.
  - Runs 1 and 2 hit two faults in the check script, not in the files: culture-sensitive `IndexOf(string)` / `-ceq`, and a case-insensitive name clash (`$idcol` hid `$IDCOL`). Both are fixed. The report has the details.
  - Not covered: surrogate pairs in General columns, which no output holds because the encoder refuses every pair. A follow-up VM sweep would prove the high surrogates. The emitter deletes the fixture sweep rows outside the proven set (561 Jet4, 2 540 ACE14) before writing.
- **T9 (2026-12-13):** format notes ("Index key encoding — text"), the capability-matrix line and the P4 note in `write-plan.md`'s phase log. qa-gate:
  - 0r: `## Review verdict` above (NO-BLOCKERS with disclosure, contract 6.1/6.2).
  - Gates on nocct (claude-rust 1.97): fmt, clippy with and without `write` (lib + CLI), the four test suites, golden-0j captured and checked with and without `write` (1 190 files, manifest matches): all RC 0. `scripts/quality-check.sh`: Test (2 777), Clippy, Doc, Golden PASS; Wasm, Audit, Coverage and Complexity SKIPPED (tools missing in the container), so not run.
  - Live drive (`jetdb edit` through `cargo run --features write`) on the T8 outputs `jet4-text.mdb` (General legacy) and `ace14-text.accdb` (General): an insert into `t_text` reads back, a key update and a delete save, two case twins of the new value (`QA STRASSE ünïcode`, `qa straße ÜNÏCODE` on ACE14 where ß = ss) exit 1 with a key violation and write no file, delete on MSysObjects and MSysACEs exits 1 and writes no file. `examples/fsck` on the 6 outputs: 0 Errors, no `t_text` index Unchecked (the remaining Unchecked lines are the fixtures' own MSys, `t_pair` and `t_sweep2` rows outside the proven set).
  - **Finding of the drive:** the first value tried on Jet4, `qa Straße Ünïcode 9101`, was refused (`GenLegacy … Positions is 1, more than the proven 0`); `Straße`, `Straße x` and `Strasse-x` are accepted, `Straße-x`, `Straße's`, `Straße é` and `Æsop é` refused. This is the T4b General-legacy ceiling, working as designed (fail-closed), but the CLI and library docs described it as "a character not checked against Access"; they now name it.
  - After the doc edits, the four test suites and `cargo doc` with `-D warnings` (workspace, and `jetdb --features write`) ran again on the final tree: RC 0.
  - VM: T8 report. UI steps: N/A (library + CLI).
  - CI: after the push, run 49085176344 at `79a483a` passed all 13 jobs (Test on ubuntu, windows and macos, MSRV 1.87, Clippy, Doc, Audit, Coverage, Golden master, Wasm wasip1, unknown-unknown and package).
