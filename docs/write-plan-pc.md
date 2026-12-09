---
contract-version: 4
parent: docs/write-plan.md (phase PC)
---
# Phase PC — strict consistency checker (fsck) and index reader

## Review contract
- **Goal:** a read-only, strict checker `jetdb::write::fsck` that reports every structural inconsistency of a Jet4/ACE file as typed findings, plus a pure `gate` that decides whether an output may be saved (parent invariant 3). Green (no `Error`) on every eligible test database.
- **Invariants:** (1) fsck never mutates the reader's file or overlay; (2) `Error` only for properties real Access files always satisfy (verified on the corpus) — loose statistics (row count, index count blocks, leaks) are `Warning` in a report; (3) any check that can't run (unsupported type, text key, unknown page type, undecodable object) is `Unchecked`, never silently passed; (4) fsck does its own strict traversal of raw page bytes — it never relies on lenient read-path behavior (`TableRows` skipping rows, LVAL failures read as `Null`); (5) read behavior of the existing crate unchanged (golden-0j `--check` green, with and without `--features write`); (6) bounded on hostile input: every walk tracks visited pages and is capped by `page_count`.
- **Non-goals:** writing anything; text (collation) key verification (P3b); GUID/Binary/Numeric/ExtDateTime key verification until encodings are derived; row encoders and decode→encode round trip (P2); Jet3; files that need a password (skipped).
- **Decisions already made:** parent plan v4 decisions; module under `crates/jetdb/src/write/` behind cargo feature `write`; format facts per `docs/write-format-notes.md`.
- **Open / challenge:** reference-type global map layout (`testRefGlobalV2000.mdb`); whether IGNORE_NULLS means all-null or any-null key (8 indexes with entries ≠ live rows decide it). **Answered by PC-2 (2026-12-09):** all-null — in all 8, entries + all-null rows == live rows; any-null is ruled out. Cardinality stays Unchecked until P3a adds the rule with Access-made fixtures for each null pattern.
- **Blast radius:** additive — new `write/` module, `pub mod write` (cfg feature) in lib.rs, `[features] write = []`. fsck parses tdef raw bytes itself (`write/tdef_raw.rs`) for what the read model drops (all `num_real_idxs` real-index sections, per-column LVAL usage maps, free-space map pointer, tdef chain), so table.rs stays unchanged. Does **not** reuse `catalog::read_catalog` (it drops undecodable MSysObjects rows, `catalog.rs:49-57`): fsck reads MSysObjects (tdef page 2) with its own strict row walk. Reuses `table::read_table_def` (column types/order only), `map` bitmap decoding, `PageReader::read_page_copy`.
- **Actor census / cohorts / conserved resource:** N/A — read-only checker. **Destructive actions:** none.

## API
```rust
pub fn fsck(reader: &mut PageReader) -> Result<FsckReport, FileError>;
pub struct FsckReport { pub findings: Vec<Finding>, pub stats: FsckStats,
    pub save_eligible: bool,                        // false: file-level Unchecked (e.g. global map)
    pub object_pages: BTreeMap<String, BTreeSet<u32>> }  // every page each object owns or hosts
pub struct Finding { pub severity: Severity, pub kind: FindingKind, pub object: Option<String>, pub page: Option<u32>, pub detail: String }
pub enum Severity { Error, Warning, Unchecked }
/// Save gate (used by P1): Ok only if output.save_eligible, the output report
/// has no Error, and every Warning/Unchecked in it is inherited — same
/// fingerprint (severity, kind, object, page, detail) in the source report,
/// attached to an object, and none of that object's pages (object_pages in
/// either report) is in `touched`. Object-less Warning/Unchecked never pass.
pub(crate) fn gate(output: &FsckReport, source: &FsckReport, touched: &BTreeSet<u32>) -> Result<(), Vec<Finding>>;
```
- `touched` is never caller bookkeeping: P1's save path builds it itself from the overlay's authoritative state (every dirty page number ∪ every appended page) at gate time, and `gate` is `pub(crate)` so nothing outside the save path can hand it a smaller set. P1 owes a test that mutates a warned object's page while its own touched-page tracking is bypassed and asserts the save is refused.
- `FileError` only when the file can't be checked at all (header, page 0, catalog unreadable). A failure inside one object (bad tdef, `PageOutOfRange`, usage-map type 2) becomes an `Error` finding for that object and checking continues.
- Findings capped at 10 000 (then one `Error` "too many findings").

- **Open for P1 (found by PC-1, 2026-12-09):** 7 corpus files carry object-less `PageLeak` Warnings (orphan pages, see the format notes), so the gate as written refuses every save from them. Proposed P1 rule, to be reviewed with the P1 plan: an inherited object-less finding passes only if it names a page and that page ∉ `touched`. It is safe because the P1 allocator reuses only pages the global map marks free, and leaked pages are allocated, so the save never writes them.

## PC-1 — pages, tables, rows (first dispatch)
1. **File:** size is a multiple of 4096 (else Error). **Page 0:** re-parse the header from the bytes `read_page(0)` returns (P1 makes that the overlay view), never from `PageReader::header()` cached at open: signature, version is Jet4/ACE, `DbHeader::from_page0` on those (already header-decrypted) bytes yields the same version/format/page size as at open, `db_key == 0` and no Office encryption info (else `Unchecked` + `save_eligible = false` — write refuses these files anyway); any mismatch → Error. Page census: type byte of every page 1..page_count.
2. **Global map** (page 1 row 0): inline type → free set. Reference type or unparsed → one `Unchecked`, `save_eligible = false` (gate rejects unconditionally).
3. **Strict catalog:** MSysObjects rows read with the strict row walk (step 6); every live row must decode (Id, ParentId, Name, Type, Flags), else Error; table entries seed the tdef traversal.
4. **Raw tdef** (`write/tdef_raw.rs`): tdef chain (+4 next) with visited set; header counts; all `num_real_idxs` real-index sections (10 column slots by `col_num`, +34 usage-map `pg_row`, +38 root, +46 flags) with the logical→real mapping; owned map (+55), free-space map (+59, may be 0); the per-LVAL-column usage-map list after the index names (`u16 col_num, owned pg_row, free pg_row`, ended by `0xFFFF`; free `pg_row` may be 0). Unparseable → Error for the table.
5. **Page roles.** Exclusive owner per page: `Tdef(t)` (tdef chain), `Data(t)` (owned map), `Lval(t,col)` (column owned map), `Index(t,real_idx)` (index usage map), `MapPage(o)` (type-0x05 pages of any reference map). Additive roles: `MapHost` (data page holding a usage-map row), `FreeMap(t)`. Errors: two exclusive owners on one page; owned page marked free in the global map; page type wrong for its role (Data/Lval/MapHost 0x01, Index 0x03/0x04, MapPage 0x05, Tdef 0x02); free-space-map page ∉ owned map. Warning: allocated page with no role (leak). Type 0x08 pages: must be free, else Error.
6. **Data pages** (every 0x01 page with a role): byte 1 == 0x01; owner field == table's tdef page (MapHost pages: 0 or tdef, Warning otherwise); stored free space == computed; row offsets within [14+2n, 4096], descending, non-overlapping.
7. **Strict row walk** (own slot map, not `TableRows`). Row flags: `0x4000` stub = 4-byte `pg_row` to the moved row; `0x8000` = overflow target or deleted; `0xC000` = deleted. Checks: each stub's target is a `0x8000` row on a page of the same table; each target has exactly one stub. Decode each live row (normal or via stub) strictly — any decode error → Error. (Catalog uses this walk too, step 3.) Tdef row count ≠ live rows → Warning.
8. **LVAL chains** from raw row bytes for memo/OLE columns: inline / single-page / multi-page per type bits; every page reached ∈ that column's `Lval` map (Error otherwise); visited set (cycle → Error); chain terminates; total length == header length.

## PC-2 — index B-trees (second dispatch, after PC-1 green)
1. Read-only B-tree reader `write/btree.rs` per real index: root (+38) 0x03/0x04, else `Unchecked` for that index (mdbtools says a root may be a data page; not seen — becomes Error once Access-made small/empty-index fixtures show it never happens); walk with visited set, depth ≤ 16, pages ≤ page_count; decode mask, prefix compression, leaf/node entries, child pointers, tail pointer.
2. **Structure checks:** levels consistent; stored free space == computed; prefix count ≤ common prefix; entries strictly ascending (key + row pointer); node entry == last entry of its child; leaf chain prev/next consistent and complete; walked page set == index usage-map set.
3. **Entries ↔ rows:** every leaf row pointer names a live row slot (a stub slot counts — index entries point at stubs, not targets); entry count == live rows for indexes without IGNORE_NULLS; IGNORE_NULLS indexes → cardinality `Unchecked` (object marked, so the gate blocks saves touching that table) until fixtures with each null pattern (none, single-null per position, all-null) fix the rule. UNIQUE indexes: no two adjacent entries with equal key bytes (non-null).
4. **Key correctness** for indexes whose columns are all Byte, Integer, Long, Currency, BigInt, Single, Double, DateTime, Boolean: re-encode from the **raw column bytes** of the row (not `Value`) per the notes, compare with the leaf key → Error on mismatch. Encoder lives in `write/keys.rs` and becomes P3a's encoder. Edge cases tested: −0.0, NaN, null, Boolean from the null mask, descending, multi-column mixed order. Calculated columns and all other types → `Unchecked` per index.

## Corpus test
`crates/jetdb/tests/fsck_corpus.rs` (`--features write`): every `.mdb/.accdb` under testdata that opens without a password and is Jet4/ACE.
- **Floors:** asserts a minimum file count per cohort (Jet4, ACE12, ACE14, ACE16/17) so missing testdata fails instead of passing empty.
- **Baseline:** `crates/jetdb/tests/fsck_baseline.txt`, one line per finding (`file  severity  kind  object  page`). The test fails on any finding not in the baseline and on any baseline line no longer produced. Baseline may hold Warnings and Unchecked freely; each `Error` line needs a reason comment (e.g. Jackcess-created fixture). An unexplained Error on an Access-written file means **our model is wrong**: fix fsck, not the file.
- Seed the expected Warnings from the known drift: tdef row count in 7 tables (calcFieldTestV2010, testV2003, queryTestV2003, controlPropertyTestV2007, testV2000, …) and the leak clusters (calcFieldTestV2010, macroTestV2003, extDateTestV2019).
- Must run on the files the prototypes crashed on (`testV2003`, `testV2000`, `test2V2000`, `test2V2007`, `testRefGlobalV2000`, the RC4-encrypted ones that open without a password).
- Prints a summary: files per cohort, findings by severity/kind.

## Verification
- `cargo test -p jetdb --features write` green incl. corpus test; `cargo test -p jetdb` (no feature) green.
- **Teeth** (each: fixture copy in memory via `PageReader::open_reader(Cursor<Vec<u8>>)`; assert baseline clean, then after corruption exactly the expected `FindingKind` as Error): global-map bit on an owned page; data-page free space; data-page owner field; row offset overlap; stub retargeted to another table's page; second stub to the same target; tdef row count (→ Warning only); LVAL chain pointer to another column's page; LVAL cycle; double owner; leaf entry dropped (rewrite mask); two equal-length leaf entries swapped; leaf prev/next broken; node entry ≠ child's last entry; prefix count > common prefix; usage-map bit removed from an index page; one numeric key byte changed; file truncated to a non-multiple of 4096; page-0 signature byte changed and page-0 version byte changed (PC-1 has no overlay, so page 0 can't change after open: the page-0 check is a separate function over a `&[u8]` page plus the open-time header, and its teeth feed it corrupted copies of `read_page(0)`); B-tree child pointer cycle; catalog row corrupted so the lenient reader would drop it.
- **Flip sweep:** on one small fixture, 2 000 seeded single-byte flips; each must give a non-clean report or leave catalog + decoded rows identical (no panic, no hang).
- `gate` unit tests: inherited Warning passes; new Warning, new Unchecked, object-less finding, `save_eligible = false`, or inherited finding on an object with a touched page fails.
- `cargo clippy --all-targets --features write -- -D warnings`; `scripts/quality-check.sh`.
- golden-0j: `bash scripts/golden-0j.sh target/release/jetdb target/golden-0j-now && bash scripts/golden-0j.sh --check target/golden-0j-now`.

## Sizes
PC-1: M (~4–6 beads). PC-2: L (~4–6 beads). Prototypes in `target/proto/` (acct.py, idx.py, kt.py) are reference only, not committed.

## Review log
- R1 (2026-12-03): codex terra high — PC-01 save gate needs no-Unchecked, PC-02 own strict row/LVAL walk, PC-03 row count is a Warning, PC-04 unresolved formats → Unchecked, PC-05 index slots by `col_num`, PC-06 bounded walks; blind Sonnet — F1 (P0) LVAL pages live in per-column usage maps, F2 page roles, F3 row-flag model (0x4000 stub / 0x8000 target / 0xC000 deleted; `format.rs:549-551` names differ), F4 index entries point at stubs, F5 gate vs inherited leaks, F6 = PC-02, F7 `table.rs:327-333` truncates real-index sections → raw tdef parse, F8 per-object failures as findings, F9 floors + baseline, F10 teeth by exact kind + flip sweep, F11 keys from raw bytes, F12 UNIQUE/file size/root type, F13 = PC-06. All folded into v2.
- R2 (2026-12-03): fresh codex terra high on v2 — PC-01 (P0) gate can't map pages to objects, global-map Unchecked must block → `object_pages`, `save_eligible`, full fingerprint; PC-02 `read_catalog` drops rows → strict MSysObjects walk; PC-03 IGNORE_NULLS cardinality → Unchecked until fixtures; PC-04 data-page index root → Unchecked. All folded into v3.
- R3 (2026-12-09): fresh codex terra high on v3 — P0-1 gate trusted caller-supplied `touched` → `touched` built by the save path from overlay dirty ∪ appended pages, `gate` `pub(crate)`, P1 bypass test; P0-2 no page-0 validation though P1 makes page 0 writable → step 1 re-parses page 0 from `read_page(0)` + page-0 teeth. Both folded into v4.

## Review verdict
- verdict: NO-P0 after fold — hard cap reached (3/3 rounds); R3's 2 P0 folded into v4 and checked by a narrow fold-verification (fresh codex terra high, not a discovery round): P0-1 RESOLVED, P0-2 RESOLVED, no new P0
- gated-by: fresh codex `task --fresh` gpt-5.6-terra high (R3)
- contract-version: 4
- date: 2026-12-09
- comprehension-probe: not run for this sub-plan
- open P2 backlog: none
