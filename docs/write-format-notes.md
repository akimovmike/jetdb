# Jet4 / ACE on-disk format notes for writing

Facts the write path relies on beyond what the read code already decodes.
Page size 4096 (Jet4 and every ACE version). Little-endian unless marked BE.

Sources: mdbtools `HACKING.md`; Jackcess (Apache-2.0) `JetFormat.java`
(`Jet4Format`), `IndexData.java`, `IndexPageCache.java`, `UsageMap.java`,
`PageChannel.java`, `TableImpl.java`, `IndexCodes.java`. **Verified** = checked
on the test files in `testdata/` (V2003, V2007, V2010, V2019: 1347 data pages,
~2064 indexes, ~836k leaf entries) on 2026-12-03.

## Data page (type 0x01) — verified
| Offset | Field |
|---|---|
| 0 | 0x01 |
| 1 | 0x01 |
| 2..3 | free space (u16) |
| 4..7 | owning tdef page (u32) |
| 8..11 | unknown |
| 12..13 | row count (u16) |
| 14.. | row offset table, 2 bytes per row |

- Row offset entry: `& 0x1FFF` row start; flags in the top bits (corpus census: 0x4000-only 1124, 0x8000-only 1124, 0xC000 5066):
  - `0x4000` stub: the row holds a 4-byte `pg_row` to the moved row. Index entries point at the stub slot.
  - `0x8000` alone: the moved (overflow target) row — flagged like deleted so scans skip it; reached only through its stub.
  - `0xC000`: deleted.
  - The read crate names these `DELETE_FLAG = 0x4000`, `LOOKUP_FLAG = 0x8000` (`format.rs:549-551`); it reads correctly but the names don't match the meaning.
- Rows grow down from byte 4096; row 0 ends at 4096, row *i* ends at the start of row *i-1*. A deleted row keeps its slot and bytes.
- **Free space = (lowest row start) − (14 + 2·row count)**; matched the stored field on all 1347 pages.
- The owner field equals the tdef page on every owned page; on pages that hold usage-map rows it is 0 in Jackcess-created files.
- Row pointer (`pg_row`, 4 bytes): page in the upper 3 bytes (`ptr >> 8`), row in the low byte.

## Usage maps
- **LVAL pages are not in the table's owned map.** Each memo/OLE column has its own owned and free-space maps, listed in the tdef after the index names: `u16 col_num, owned pg_row, free pg_row` per column, ended by `0xFFFF` (free `pg_row` may be 0 in Jet4).
- tdef +55 → owned-pages map, tdef +59 → free-space-pages map; each a `pg_row` to a map row on a data page. In ACE files the free-space pointer may be 0 while the owned pointer is set.
- **Type 0 (inline):** `[0x00][start page u32][bitmap]`; bit *j* of byte *i* = page `start + 8i + j`. Bitmap length = row length − 5.
- **Type 1 (reference):** `[0x01][u32 page pointers...]`, up to (row length − 1)/4 pointers; pointer *i* covers pages `i·32736 ..`. Each points to a **type-0x05 page**: `[0x05][0x01][2 unused][bitmap 4092 bytes = 32736 bits]`.
- Inline maps may start at a page other than 0: all 128 non-zero starts in the corpus are multiples of 8.
- Reference maps occur on tables as well as on the global map: 3 owned-page and 7 free-space maps in the corpus are type 1.
- Inline→reference promotion (Jackcess `addOrRemovePageNumberOutsideRange`): when a page falls outside the inline range and moving the start page cannot absorb it. Exact capacity thresholds not confirmed. jetdb (P1) never moves the start: a page outside an inline table map always promotes it in place at the same row length (`[0x01, 0…]`, old pages re-added, a new 0x05 page per needed slot). **Access 2010 accepts promoted owned and free-space maps, keeps their 0x05 pages, and the maps stay consistent after Access writes to the table** (verified, `docs/vm-runs/2026-12-10-p1-verify.md`).
- **Global map (page 1, row 0): a set bit means the page is FREE** (verified; mdbtools wording suggests the opposite). Type-0x08 pages are always in the free set.
- **Global map range:** every corpus map covers its whole file, and on all 102 inline global maps every bit from the page count up to the end of the range is set (free). Jackcess treats pages beyond the range as free and promotes the map on an out-of-range allocation; the earlier note here ("beyond range = allocated") was never verified and is withdrawn. A new page inside the range must have its bit cleared, or fsck reports `OwnedPageFree`.
- **Global map sizing (verified on Access 2010):** row 0 is inline with start 0 and covers the page count rounded up to a multiple of 32, at least 512 pages. When the file outgrows it, Access rewrites row 0 longer, keeping the old bitmap as its prefix (3009 pages → 3040 covered, row 377 → 385 bytes; 886 → 896, 113 → 117 bytes), and repacks page 1: row 0's offset moves down by the growth and row 1 moves with it. Headroom on the 16 corpus files over 512 pages is 1–28 pages. jetdb P1 refused an allocation past the range; P2 grows row 0 the same way (`umap::grow_global`, verified on Access 2010).
- **Page 1 row 1** is usage-map shaped (often the same length as row 0) and referenced by no tdef. Access kept its bytes identical (only its offset moved) while growing row 0; jetdb never writes it.
- **New empty data page (Jackcess `newDataPage`):** `[0x01, 0x01, free = 4096 − 14 u16, tdef page u32, 0 u32, rows = 0 u16, zeros]`, added to the table's owned map and, when its pointer is non-zero, its free-space map. Access 2010 writes rows onto such a page (3–40 rows per file after the VM mutation, verified).
- Access files contain allocated-but-unowned pages (leaks) → a checker reports them as warnings, not errors.
- Unverified: real Access layout of a reference-type global map (`testRefGlobalV2000.mdb` page 1 row 0 is type 1 with 24 zero pointers and a trailing `80 ff ff ff`, read here as padding); Access's rule for adding/removing pages in a table's free-space map.

## Index pages — verified
Types: **0x03 node, 0x04 leaf**.
| Offset | Field |
|---|---|
| 0, 1 | type, 0x01 |
| 2..3 | free space |
| 4..7 | owner tdef page |
| 8..11 | unknown (stamp-like) |
| 12..15 | prev page |
| 16..19 | next page |
| 20..23 | child-tail page (nodes: rightmost child, which has no node entry) |
| 24..25 | prefix (compressed) byte count |
| 26 | level |
| 27..479 | entry mask (453 bytes) |
| 480 (0x1E0) | first entry |

- Mask: bit *b* (LSB-first from byte 27) set ⇔ an entry ends *b* bytes after 0x1E0; entry = `body[prev_b .. b]`.
- **Free space = 4096 − (0x1E0 + last set bit)**; bytes after the last entry are not always zero (don't require zero residue).
- Leaf entry: key bytes + data page (3 bytes **BE**) + row (1 byte). Node entry: same + child page (4 bytes **BE**); a node entry equals the last entry of its child in every corpus tree and in every tree Access builds or compacts. After Access deletes the last entry of a leaf it leaves the node entry as it was: above the new last entry of the child and still below the first entry after it (VM run 2026-12-11: 43 such entries in 6 files, each naming a row Access deleted). The checker accepts that (it only requires last of child ≤ node entry < first entry after the child); an index holding one is not `checked`, so a rebuilt index must have exact node entries.
- Prefix compression: first entry on a page is full; entries 2..n omit the first *prefix count* bytes. The count may be less than the true common prefix (even 0) → check `count ≤ common prefix`.
- Leaf chain: prev/next across the whole index, 0 at both ends.
- An index's usage map lists every page of its tree (nodes and leaves) — matched the walked trees.
- Observed in an IndexCodes test file: a node used as the tail (level 2) — Jackcess says only leaves can be tails. mdbtools says the root may be a data page (not seen).

## Index key encoding — non-text (verified on numeric/date/GUID/bool keys)
Per column: 1 flag byte, then the value if not null.
- Ascending: `0x7F` non-null, `0x00` null. Descending: `0x80` non-null, `0xFF` null. Null = flag only.
- Descending inverts every value byte after the flag.
- Byte: 1 byte as stored.
- Integer, Long, Currency, BigInt, complex autonumber: BE value with the sign bit flipped.
- Single, Double, DateTime: BE; non-negative → flip sign bit; negative → invert all bytes (descending: the opposite rule).
- Boolean: flag 0x7F + one value byte; ascending true = 0x00, false = 0xFF; descending swapped.
- GUID (derived from the corpus, byte-exact on all 160 entries of the 12 GUID-only indexes: `Table13`, `Table13_desc`, `Table4` of `testIndexCodes*` / `test*`, Jet4, ACE12, ACE14; test `guid_keys_match_corpus`): the row stores Data1..Data3 little-endian, the key has the canonical big-endian order, cut into two 8-byte segments: `flag, d[0..8], 0x09, d[8..16], 0x08`. Row bytes `8F A2 5F 07 A5 71 32 40 B2 73 54 19 F4 B0 7E 59` give `7F 07 5F A2 8F 71 A5 40 32 09 B2 73 54 19 F4 B0 7E 59 08`. Descending (`Table13_desc`, flag 0x80): every data byte and the last marker are inverted (`0xF7`), **the marker between the segments stays `0x09`**. A null GUID is the flag byte only, as for the other types (no null GUID in the corpus index entries). The 28 other corpus GUID indexes are `MSysAccessXML` (GUID + Text) and stay unchecked for their text column.
- Binary: Jackcess `writeGeneralBinaryEntry` (8-byte segments, a marker per segment). The GUID result above fits it (marker 0x09 = more follows, last marker = bytes in the segment); not derived for other lengths.
- Numeric (Fixed/LegacyFixedPoint), ExtDateTime: not verified.

## Index key encoding — text (General collation)
Ported in P3b from Jackcess `GeneralLegacyIndexCodes` / `GeneralIndexCodes` (`write/collate/`, Apache-2.0, see its `NOTICE`; the four tables are the Jackcess blobs, the Java is upstream `be0a213`). Plan and evidence: `write-plan-p3b.md` (F1-F22, execution log); VM check: `vm-runs/2026-12-13-p3b-verify.md`.

**Collation is per column.** Column descriptor bytes 11-12 = LCID (u16 LE), byte 13 = collation variant, byte 14 = version. Only an explicit (1033, 0, 0) = **General legacy** and (1033, 0, 1) = **General** have a key; anything else (1041 Japanese, a stored value 0 = "format default", a non-zero variant) has none: the index stays `IndexKeyUnchecked` and writes refuse. Never pick a collation from the file format: ACE14 files hold both (corpus: 832 General, 278 legacy columns). Access 2010 gives new tables (1033,0,0) in a DAO Jet4 file and in a copy of an ACE12 file, (1033,0,1) in an ACE14 copy. Memo keys are out (long-value reads).

**Layout of one Text column in an entry:**
- Flag `0x7F` ascending / `0x80` descending; null = flag only (`0x00` / `0xFF`); empty string = `7F 01 00` (desc `80 FE FF 00`).
- The value is cut to 255 UTF-16 units, then trailing U+0020 are dropped (so "abc" and "abc  " are one key).
- Per unit, its inline code (1-8 bytes) from the first-256 table or the ext table (line *j* = U+0100 + *j*, the surrogate block D800-DFFF skipped). Class letters: S inline only, I inline + extra code, U unprintable, P modifier of the last extra byte, Z inline + 2-bit "crazy" code, X ignored. General weights surrogates by formula; General legacy ignores them.
- `01` (end of text), then up to three sections: (1) extra codes, each placed at its character position with `02` fill for the gap, trailing bytes 00-02 trimmed, the P modifier added to the last byte with byte wrap-around; (2) if crazy or unprintable codes exist: `01 01`, the crazy codes packed 3 per byte (trailing CODE_2 trimmed), the suffix `FF 02 80ⁿ FF 80ⁿ` with n = ⌈Z chars/7⌉ (counted before the trim), `FF` if unprintables follow; (3) `01` + per unprintable `(7 + 4·pos) | 0x8000` big-endian, `06`, code. Then `00`.
- Descending: `00`, every byte after the flag inverted, then `00` uninverted.
- **Positions (not in Jackcess):** Access advances the character position by the number of **sort elements** in a unit's inline code, not by 1. Extra codes are placed by element, unprintable codes by 2-byte word. General: an element is 2 bytes, or 4 when it starts with `FD` (a CJK ideograph: 1 element, 2 words). General legacy: a letter byte (0x38-0x6F) followed by 0x30-0x7F, or any last byte, is a 1-byte element; any other byte starts a 2-byte one. Pinned by `collate_positions_count_sort_elements` (ß, U+4DB5, U+FBEA). The `testUnicodeCompV2003.mdb` entry (Jackcess-written or Jet 4.0) moves by one per unit instead, so General legacy admits only values where both counts agree.
- Case folds for most letters ("abc" = "ABC", "É" = "é"), not all (U+0186 / U+0254 differ). Access's unique check is key equality: the VM probes "abc"/"ABC", "abc"/"abc  " and ""/" " were refused as duplicates in every format, U+0186/U+0254 accepted.
- Not modelled (outside the proven set): context marks Access keys as `FF FF` from the previous unit (U+3005, U+309D, U+30FC, U+FF70, …), General expansion letters counted as 2-4 characters, a few units with an extra trailing byte (06D6/06D7, 0EC6-0ECB, 1DCA, …). A value starting with U+FEFF is stored uncompressed and misread by every reader as compressed: refused.

**Entry over 510 bytes:** cut to 508 bytes, bytes 508-509 = a 16-bit digest (Jackcess `KEY_DIGEST_TABLE`, start 0, high byte first) of the discarded bytes 508..len-1 (the very last byte does not feed it). All 1 771 long ACE14 General entries match; General legacy keeps refusing, since the `testUnicodeCompV2003` writer stored a 685-byte entry whole.

**Proven set (`collate/proven.rs`, generated, `PROVEN_BLESS=1`).** The encoder reports each parameter its output depends on; `keys::encode` refuses the value (unkeyable → `IndexKeyUnchecked` in fsck, `Unsupported` in the writer) if any is outside the limits measured on corpus + sweep keys that equal Access's byte for byte:

| Param | General legacy | General |
|---|---|---|
| Units | 65 521 (context marks out) | 64 479 (no high surrogate, so no surrogate pair; context marks and the classes above out) |
| IOffset / ExtraLen | 258 / 258 | 260 / 256 |
| UPos / UCount / ZRun | 254 / 255 / 255 | 255 / 255 / 255 |
| Positions (element vs Jackcess count) | 0 | 63 (≤ 63 ideographs before a hyphen or apostrophe) |
| Truncated | no (over 510 bytes refused) | yes |
| PCase 3 (P wraps an extra byte to 0x00, makes a proper-prefix key) | refused | refused |

**System tables** (writer guard, both collations): a table with catalog flag `0x80000000` **or** a name starting `MSys` (ASCII case-insensitive) refuses insert, delete and setting an index column; `is_system()` alone misses MSysAccessStorage, MSysNavPane*, MSysNameMap and others (flags `0x2` / `0xA`). P4 lifts this per table.

## tdef (Jet4) — offsets from the start of the tdef buffer
| Offset | Field |
|---|---|
| 4..7 | next tdef page (continuation chain) |
| 8..11 | tdef length |
| 16 | row count |
| 20 | autonumber (next value − 1; incremented on insert, never on delete) |
| 28 | complex autonumber (ACE) |
| 45..46 | column count |
| 47..50 | logical index count |
| 51..54 | real index count |
| 55 | owned-pages map `pg_row` |
| 59 | free-space-pages map `pg_row` |
| 63 | per-real-index count blocks, 12 bytes each |

- Count block: +0 u32 (mostly the live row count), +4 u32 (unique-entry count: incremented on unique add, never decremented; matched entries in ~99.6%), +8 always 0 seen. **Loose statistics — don't enforce.**
- Row count equals live rows in ~99.8% of files → enforce for our outputs, report for the corpus.
- Order after count blocks: 25-byte column entries, column names, 52-byte real-index sections, 28-byte logical-index sections, index names, LVAL column usage-map list.
- The read model keeps only as many real-index sections as there are non-FK logical indexes (`table.rs:327-333`); a checker must parse all `num_real_idxs` itself.
- Real-index section: +0..3 tag, +4..33 ten column slots (u16 column number, 0xFFFF unused, + 1 order byte), **+34 index usage-map `pg_row`**, **+38 root page**, +42..45 unknown, +46 flags, +47 unknown, +48..51 unknown.


## Rows as P2 writes them (2026-12-10)
Census by the P2 planner over the corpus (617 886 live rows), then written by `write/rows.rs`, `write/edit.rs`, `write/lval.rs`; Access 2010 checks in `docs/vm-runs/2026-12-10-p2-verify.md`.
- **A fixed Boolean takes no fixed byte.** The fixed area ends at max(offset + size) over the non-Boolean fixed columns, also in all 75 rows whose highest fixed offset is a Boolean; in 202 of 231 tdefs a Boolean shares its offset with another column. The value is the null-mask bit. (Jackcess reserves a byte; Access does not.) Tables with only Boolean columns have an unexplained 2-byte fixed area (Sports.accdb `zz~_AlwaysOpen`, 2 rows): jetdb refuses inserts there.
- **A row's column count is the tdef max-columns field (+41)**, not num_cols: 618 811 rows match, 8 older rows carry fewer (written before columns were added). jetdb refuses to set a column past a row's own column count, var count or fixed area.
- **Row bytes:** `[col_count u16][fixed area][var values][gap][eod u16][var offsets, last first][var_count u16][null mask]` (no var part when the table has no variable columns). `raw_row(r).to_bytes() == r` on 100% of 624 145 corpus rows; an update rewrites only the set column's bytes and keeps everything else, gap and unknown bytes included.
- **Growth moves the row** (Jackcess `updateRow`): the new row is placed with flag 0x8000, the old slot becomes a 0x4000 stub `[target pg_row]` and keeps its slot number, so index entries stay valid. A shrinking or same-size update is rewritten in place, padded to the old length. Access keeps the old row's bytes after the 4-byte pointer (739 of 1 123 corpus stubs are longer than 4 bytes); jetdb zero-fills them, and Access 2010 reads, edits, deletes and compacts such rows (verified on rows jetdb moved in Jet4 and ACE14 files, one of them moved by `jetdb edit`).
- **A moved row moved again:** the stub is repointed and the old target flagged 0xC000. **Deleting a moved row** flags both the stub and its target 0xC000 (Jackcess flags only the stub; the corpus has 1 124 stubs = 1 124 targets and no target without its stub).
- **Slots are never reused**: a deleted slot keeps its flags, offset and bytes; a new row gets slot = row count. At most 255 rows per page.
- **Placement** (Jackcess `findFreeRowSpace`): the candidate is the highest page in both the owned and the free-space map (the highest owned page when the free pointer is 0). A row fits when free ≥ len + 2 and rows < 255; otherwise the page leaves the free-space map and a new page is appended. Max row 4060 bytes.
- **Long values (Memo, OLE):** inline (`0x80`) up to 64 bytes, single page (`0x40`) up to 4076 bytes, otherwise a chain of rows `[next pg_row][≤ 4072 bytes]`, last next = 0. New LVAL pages are `[01 01 free "LVAL" 0 u32 0 u16]` on the column's own owned/free maps. **Each chain row gets a new page of its own, in the owned map and never in the free map, the short last row included:** Access keeps chain pages out of the free map (150 of 150 chain pages in an Access-mutated file), puts nothing else on them, and frees each page whole when it deletes the value. P2 put the short last row on a page left in the free map, so later values shared it; the D7 VM run (2026-12-13) showed Access deleting such a chain and reusing its tail page, which turned the memos of 4 live rows into `#`s after Compact. fsck reports a chain page with more than one live row as `LvalChainPageShared`, a Warning: a source that has one (an older writer's file) still saves when the save leaves that table alone, and the gate refuses a new one. Known limit: a single-page value may still be placed on a chain page that such a source keeps in the free map; the gate then refuses the save (no data is lost). Text and Memo are written as uncompressed UTF-16LE (a value starting with U+FEFF is refused: it would read as compressed). Old long values an update or delete no longer uses are left in the file (as Jackcess does); Compact reclaims them.
- **Global map growth:** implemented as Access does it (see Global map sizing); verified by the `*-grow` files of the P2 VM run (2.5 MB OLE value).

## Bookkeeping on insert/delete (Jackcess behaviour)
Data page free space, row count, offset table; owned and free-space maps; global map via allocate/deallocate; tdef row count and autonumber; index pages (rebuilt at save in this fork); owner tdef field on every new page.

## Corpus facts found by the PC-1 checker (2026-12-09, 103 Jet4/ACE files)
- **LVAL pages:** type 0x01, byte 1 0x01, but +4..7 hold ASCII `LVAL` (`0x4C41564C`), not the tdef page. Rows use the data-page offset table. A multi-page chunk row starts with the 4-byte next `pg_row` (0 = last); a single-page long value is the bare row.
- **Page 1** (global usage-map host) has owner field `1`.
- **Deleted slots:** raw `0xD000` = `0xC000` deleted + start `0x1000`. A deleted slot may be empty: its start equals the previous start (or 4096). The start field is 13 bits and can exceed the page size — bound it before slicing.
- **Page type 0x09** occurs in Jet4 and ACE files: byte 1 0x01, data-page layout, 264 of 271 `LVAL`-tagged, 267 of 271 free in the global map. Hypothesis: a freed former LVAL page. Never seen in a live role.
- **tdef row count lags system tables** Access writes: MSysACEs 61 vs 64 (testV2000), MSysQueries 82 vs 90 (queryTestV2000/V2003), MSysAccessStorage 221 vs 517 (controlPropertyTestV2007), and one user table (calcFieldTestV2010 `Table1` 3 vs 4).
- **Allocated but unowned pages are common:** 7 of 103 files, 1 446 pages. They include whole orphan tables (tdef + data + index pages, `odbcLinkerTestV2007` 127–133), ~223 LVAL chains in testV2000/V2003, and zeroed runs at the end of the file. Zeroing them changes no CLI output. Orphan tdef pages may be bare continuation pages whose header fields are garbage.
- **Global map** inline row = `[00][start u32][bits]`, set bit = free. All 102 inline maps in the corpus have start 0 and **set (free) bits past the file end** (bitmap padding, e.g. `adox_jet4.mdb`: 16 pages, free bits 16–511). fsck drops them; the P1 allocator must bound every free bit by `page_count`. `testRefGlobalV2000.mdb` has a type-1 row whose last pointer is `0xFFFFFF80` — layout not understood, reported Unchecked.

## Corpus facts found by the PC-2 checker (2026-12-09, same 103 files, 2 553 real indexes, 1.17 M leaf entries)
- **Real-index flag byte (+46):** seen 0x80, 0x81, 0x82, 0x83, 0x88, 0x89, 0x8A, 0x8B: bit 0x01 unique, 0x02 nulls are not indexed, 0x08 another property (required, per Jackcess); 0x80 is set in every index. All index tests were checked with `flags & 0x01` and `flags & 0x02`.
- **Column order byte:** 0x01 ascending, 0x00 descending (both occur; descending Long, Money, Int, Byte, Single, Double, DateTime and Boolean keys verified against the rows).
- **Tree shape:** every node page has a tail pointer (89 of 89), no leaf has one, levels count 0 at the leaves, leaf `prev`/`next` form one chain with 0 at both ends, the usage map of an index lists exactly the pages of its tree, and free space is `4096 - (0x1E0 + last entry end)` on every page (an empty root leaf: 3616). Byte 1 of an index page is 0x01 everywhere. One node is a tail (`testIndexCodesV2010`, level 2): the tail rule is "same level as the other children", not "a leaf".
- **Prefix counts:** 4 561 leaf pages carry one. 4 522 equal the true common prefix of the page; 39 are shorter. A count longer than the common prefix cannot be seen from the stored bytes alone (the entries after the first are stored without it): the checker sees such a page through its effects (entry order, node entry against the last entry of the child, the key against the row), and directly only when the count exceeds the first entry.
- **Numeric columns stored as variable columns:** in the system tables of many files a `Long` column (`Id`, `ParentId`, `_Data`, `GroupID`) has column flags 0x02 or 0x06 without the fixed bit, so its 4 bytes sit in the variable section. Keys read from either place agree.
- **Nulls in indexes that ignore them:** 8 indexes (`TableIgnoreNulls1/2` in `testIndexProperties` V2000, V2003, V2007, V2010) skip rows. In every one `entries + rows with ALL key columns null = live rows`; `TableIgnoreNulls1` has 11 rows, 1 with all key columns null and 6 with at least one, and 10 entries, so a skip of any-null rows is ruled out. The other 484 indexes with the flag have no row to skip.
- **Unique indexes allow repeated null keys:** `TableUnique1_temp` and `TableUnique2_temp` (`testIndexProperties`) hold equal adjacent keys `00` and `0000` (all columns null). Whether a key with one null column among non-null ones may repeat is not covered by the corpus; the checker lets any key with a null column repeat.

## Index layout census over walked live trees (B0, 2026-12-11)
Test `index_layout_census` walks every real index of the 100 save-eligible corpus files (2 484 trees: 7 015 leaves of which 582 are empty, 89 nodes) and asserts E1, E6, E7 on all of them (zero failures), and the E2 upper bound on leaves.
- **Prefix count of non-empty leaves** (`pc` against `min(cp(first, last full entry), shortest key)`): `pc == bound` on 4 522, `pc == 0` on 1 872, `0 < pc < bound` on 39 (Jet4 4, ACE12 3, ACE14 32). These supersede the planner's raw-page numbers (4 475 / 1 648 / 22): the shorter-than-bound pages are not confined to `macroGeneratedTestV2010.accdb`. Node pages: 20 at the bound, 69 with `pc == 0`, none in between.
- **E2 cannot be tested beyond that bound from stored bytes.** On a page of two or more entries the restored entries start with the first `pc` bytes of the first entry, so `cp(first, last) >= pc` holds for any `pc <= first entry length`, and a longer `pc` raises the restored key lengths with it. The assertion binds only on single-entry leaves and on a stored entry shorter than the pointer. A page with an over-long count is seen only through its effects (order, node entry against the last entry of the child, key against the row), as the PC-2 notes say.
- **E5:** 4 523 of 4 531 leaves with a successor have `next > page` (99.82%). The census asserts a floor of 99%.
- **E7:** 60 non-root leaf levels and 10 non-root node levels of more than one page are all chained left to right with 0 at both ends; the corpus has ten level-2 roots with a chained level 1.

## P3 fixtures built by Access (B1, 2026-12-11)
`scripts/vm/make-p3-fixtures.ps1` (Access 2010 DAO in the VM, no compact) built `crates/jetdb/tests/write-fixtures/p3-{jet4.mdb,ace12.accdb,ace14.accdb}` (sha256 `40d1692f…dd3d`, `a759b8f8…b5b5`, `9a33aed2…0342`). Test `p3_fixtures_open_and_select` checks them: zero findings on every `k_*` table, every `k_*` index `checked`, `k_wide` root at level ≥ 2.
- Tables: `k_auto_noidx` (Long AutoNumber, no index, 10 rows), `k_auto` (AutoNumber PK `pk_auto`; indexes on Long, DateTime, Currency, Boolean and Int columns: IGNORE_NULLS `ix_n`, descending `ix_d`, unique `ix_m`, unique composite `ix_nd` (n asc, d desc), Boolean `ix_b`, Required `ix_si` on `si`; unindexed Double, Single, Byte columns; 50 rows), `k_wide` (8 DOUBLE + 1 LONG composite PK, **3 000 rows** in random key order: enough for a level-2 root; the plan's 15 000 took too long in the VM), `k_empty` (LONG PK, 0 rows), `k_guid` (GUID PK, 30 rows), `k_guidauto` (GUID AutoNumber: `Attributes = 1`, DefaultValue `GenGUID()` stored in LvProp; DAO refuses `dbAutoIncrField` on a GUID), `k_random`, `k_rel_parent`/`k_rel_child` (enforced RI).
- **Unique indexes and nulls (VM probe, all three cohorts):** a unique index without IGNORE NULLS accepted a second row whose key is all null, and, on a unique `(x, y)`, a second row `(1, null)`. Access treats a null key column as distinct from every value, so neither repeat is a duplicate. This lifts the plan's fail-closed rules (K4, D6, OQ6) once B7 implements it.
- **Random AutoNumber has no known file marker.** DAO took `Attributes = 17` + `DefaultValue = "GenUniqueID()"` and echoed both back, yet the file holds no such property (the literal is nowhere in it), the column flags equal a plain AutoNumber's (0x07), and Access numbered the rows 1..5 with counter +20 = 5. tdef +32..+39 is not a candidate: corpus tdefs carry arbitrary bytes there. jetdb therefore cannot tell a Random AutoNumber from an incremental one; a real one (values spread over the i32 range) is refused by the counter-below-column-max rule. Revisit when: a Random AutoNumber built in the Access table designer is available to diff.
- Index properties as DAO reads them back: `Required = True` on `ix_si` and on the PK; `IgnoreNulls` only on `ix_n`.

## Index writer and AutoNumber as P3a writes them (2026-12-12)
Planner census over the corpus (E1–E9, `docs/write-plan-p3a.md`), re-run on walked live trees by `index_layout_census` (above), then written by `write/ibuild.rs` (`build_tree`, `index_entries`) and `write/session.rs` (`rebuild_indexes`, `free_page`); Access 2010 checks in `docs/vm-runs/2026-12-11-p3a-verify.md`.
- **Bulk rebuild at save, never in the session.** Every index whose digest (row pointers + key bytes) differs from the source is rebuilt from the table's live rows inside the save scope, written into the emitted bytes and rolled back. A non-key update keeps the digest and rebuilds nothing.
- **Page layout written:** bytes 8..11 = 0 (E1, 6 224 of 6 224 corpus pages); `pc = min(cp(first, last full entry), shortest key)` on leaves and nodes (E2: Access also writes shorter counts, even 0, and reads either); leaves packed until the next entry does not fit (E4: Access's own non-last leaves have median 9 free bytes); leaves get ascending page numbers in key order (E5); a node holds an entry for every child but the last, which is its tail (E6), each entry = the last entry of that child's subtree; every non-root level is chained prev/next with 0 at both ends, the root has neither (E7); the last two node pages of a level are rebalanced so none holds only a tail. Empty index = one root leaf, free 3 616.
- **Pages:** the root keeps its page number, so the tdef is not written; the other pages are the old tree's ascending, then pages appended through the allocator (cleared in the global map, added to the index's usage map, promoting it if needed). Surplus pages leave the index map and are set free in the global map; their bytes stay as they were (Jackcess `deallocatePage` behaviour). Access opened, mutated and compacted files with such pages (`*-shrink`: root level 2 → 1).
- **Access accepts packed trees:** 500 inserts and 200 deletes per table by Access on our full leaves split and merged without repair, and its scans after Compact match ours.
- **Stale node entries:** see Index pages above. A tree Access mutated may carry them; fsck accepts them, a rebuilt tree must not (`checked`).
- **IGNORE_NULLS is now checked:** an entry for a row whose key columns are all null is an Error, and `entries + all-null rows = live rows`. With the duplicate-pointer check that proves the entry set.
- **AutoNumber (Long):** tdef +20 holds the last assigned value (E8: equal to the column max in 66 corpus tables, above it in 4 after deletes, never below). jetdb assigns +20 + 1 and writes +20 with the row; delete never moves it. Access's own `AddNew` then gets our counter + 1 (VM). Refused: an explicit value, GUID (ReplicationID) AutoNumber, a column with a `DefaultValue`, a counter below the column max or past `i32::MAX - 1`. Random AutoNumber has no known file marker (B1 probe above); the below-max refusal is the only guard once its numbers pass the counter.
- **Count blocks** (tdef +63, 12 bytes per real index): not maintained by Access between compacts (E9: +0 ≠ row count in 971 of 2 167 blocks), left untouched by jetdb. P3a VM files (jet4-keys): Access's own inserts raise +4 by the distinct keys they add and leave +0 alone; Compact sets +0 to the live entries and +4 to the distinct keys (`docs/vm-runs/2026-12-11-p3a-verify.md`, Not covered).
- **Ordering and Seek as DAO shows them** (VM, P3a check script): an ascending Yes/No index lists Yes first (Yes = −1, key byte 0x00); −0.0 is its own Double key (Seek(+0) misses a row stored as −0.0); a Currency Seek needs a `Double` argument (a `Decimal` lands on a wrong row, a string fails with "Data type conversion error."), so the Currency extremes, which a double cannot hold, are sought with `<=` / `>=`.
- **Level 3** was not reached through Access: `k_wide` (81-byte entries) keeps a level-2 root at 8 000 rows; `build_three_levels_from_synthetic_entries` covers level 3 in tests only.

## tdef, map host and catalog rows as P4 writes them (2026-12-13)
`create_table` / `create_index` (`write/ddl.rs`, `write/tdef_new.rs`) copy the shape Access writes for DAO `CREATE TABLE` / `CREATE INDEX`. Facts F1-F11 of `docs/write-plan-p4.md`, as the probe `docs/vm-runs/2026-12-13-p4-probe.md` (§n below) and the P2/P3 fixtures confirm or correct them; offsets are in the tdef buffer.
- **Header (F1; fixtures `k_empty`, `p2_types`, `p2_keyed`, all three cohorts):** `[0..1]` = `02 01`, `[2..3]` free = 4096 − len − 8, `[8..11]` len, `[12..15]` 1625, `[24]` 0x01, `[40]` 0x4E, `[41]` max cols = `[45]` num cols, `[43]` var cols, `[47]` logical count, `[51]` real count, `[55]` owned map `pg_row` (host page, row 0), `[59]` free map (host, row 1). `[28..39]` hold junk Access never initialised (UTF-16 "15-0", `ff ff ff ff`, `24 3c 91 10 04`): P4 writes zeros.
- **Column (F2; `p2_types`, probe §5, §9):** 25 B, `[1..4]` 1625, `[11..14]` the page-0 header sort bytes (`09 04 00 01` ACE14 General; `09 04 00 00` Jet4, ACE12, ACE14 General legacy; confirmed on 8 of 8 probe files), `[16]` ext flags 0. A Boolean's fixed offset is 0 and takes no fixed byte. `[21..22]` of a **variable** column is junk on ACE (0x63 at tdef 516 and 540 of the probe's `p_all`), and Access rewrites it on `CREATE INDEX` (`0x0008` → `0x0400`; probe §6.1): P4 writes 0 on create, copies it on `create_index`.
- **Real index (F4; `k_auto`, probe §4):** 52 B, `[0..3]` 1923, `[34]` map `pg_row`, `[38]` root, `[46]` flags. Seen: **{0x80 plain, 0x81 unique, 0x82 IgnoreNulls, 0x83 unique+IgnoreNulls, 0x88 Required, 0x89 PK or unique+Required, 0x8A Required+IgnoreNulls}** and no other value (13 indexes x 5 bases). Real number = creation order. Unused column slots (`ff ff`) and bytes `[42..45]` are junk (zero in P4).
- **Logical entries (F5; probe §3):** 28 B, stored **sorted by the catalog collation's text key of the name** (`keys::encode`), `num` keeps creation order. Matches Access on 13 names x 5 bases (`ab` < `a-c`, `A_idx` < `a1`); not ordinal, not ASCII-uppercase. `create_index` inserts at the sorted place (15 of 15 tables, probe §6.1).
- **Count block (F6; probe §6.1, §13):** 12 B per real index, `[rows][distinct keys][0]`. A new empty table: all 0. `CREATE INDEX` over 300 rows: `300, 37`, `300, 300`, `300, 50`. P4 writes the same for `create_index`.
- **Map host (F7, F8; `p3-*` pages 34-35, probe §5):** data page, owner 0, bytes 8..11 zero, rows of **69 B** (`[00][start u32][64 B bitmap]`): owned 0, free 1, then one row per index (and 2 per Memo/OLE column). Byte-equal to Access's host and roots on 5 of 5 probe bases. Access's row order is history: for a table whose indexes came from later `CREATE INDEX`es, index i ≥ 1 is row `2 + 2·M + i` and each LVAL pair k rows `3 + 2k, 4 + 2k` (probe §5, §13). P4's `create_table` writes `2 + i` for all indexes of the spec and the LVAL maps after them. The host is the page at tdef `[55]`, T+1 only when pages are appended (Access reuses free pages; P4 appends).
- **Map start (G7; probe §8, big-jet4 T=5285, big-ace14, big-ace14leg):** 0 when every page is below 512; from 512 on `first page & !7` of the pages in that map (13 of 13 index maps on 3 files; `T & !7` fits 1 of 13); an empty map starts at 0. A table or tree straddling 512 is not measured and is refused.
- **create_index (G9; probe §6.2):** the new map row goes at the end of the page holding the owned map (row = the page's row count; existing rows keep their numbers); bits set for every page of the new tree, root first; the new real section, count block, logical entry and name are inserted, counts and free adjusted, all else unchanged (`rewrite_add_index` = Access outside junk on 15 of 15 tdefs). Full host page: not probed, refused.
- **Catalog rows (F9, F11; probe §2):** MSysObjects `Id` = tdef page, `ParentId` 251658241, Type 1, Flags 0, Owner = MSysDb's, LvProp and the other nullable columns NULL. MSysACEs: the `Tables` container's inheritable ACEs with the placeholder SID replaced by the owner, 2 rows (DAO Jet4) or 3 (ACE12/14 and Jet4 2002-03); derived == stored on 5 of 5 bases, also on a fresh Jet4 file with no user table.
- **Dates (probe §2, §6.3):** Access writes DateCreate ≠ DateUpdate (`p_all`: +0.3..5.4 s; only 10 of 78 fixture tables are equal) and **bumps the table's DateUpdate on every `CREATE INDEX`** (own MSysObjects row, in place; no other catalog row changes, the `Tables` container and MSysDb stay untouched). P4 has no clock: `create_table` writes DateCreate == DateUpdate == `TableSpec.created`, `create_index` leaves DateUpdate alone.
- **Not written (probe §10):** Access adds MSysNavPaneObjectIDs rows for the table when it first opens the file in the UI, without a repair; P4 writes none, nor column properties (LvProp NULL).
