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
- **Global map sizing (verified on Access 2010):** row 0 is inline with start 0 and covers the page count rounded up to a multiple of 32, at least 512 pages. When the file outgrows it, Access rewrites row 0 longer, keeping the old bitmap as its prefix (3009 pages → 3040 covered, row 377 → 385 bytes; 886 → 896, 113 → 117 bytes), and repacks page 1: row 0's offset moves down by the growth and row 1 moves with it. Headroom on the 16 corpus files over 512 pages is 1–28 pages. jetdb P1 refuses an allocation past the range (`Unsupported("global usage map growth")`); P2 can grow row 0 the same way.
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
- Leaf entry: key bytes + data page (3 bytes **BE**) + row (1 byte). Node entry: same + child page (4 bytes **BE**); a node entry equals the last entry of its child.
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
- GUID, Binary: Jackcess `writeGeneralBinaryEntry` (8-byte segments, a marker per segment) — marker bytes not yet copied; **derive before relying on it**.
- Numeric (Fixed/LegacyFixedPoint), ExtDateTime: not verified.

## Index key encoding — text (General collation)
Start flag, one inline code per character from per-character tables, end-of-text marker, then a trailing section of extra bytes (accents, case, specials). Key limit 510 bytes (truncated with a CRC digest). Jackcess `GeneralLegacyIndexCodes` (Jet4 "General legacy") and `GeneralIndexCodes` (ACE 2010+ "General"); other sort orders have their own tables. To be ported in P3b under `write/collate/` (Apache-2.0).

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
