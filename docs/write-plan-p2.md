---
contract-version: 6
parent: docs/write-plan.md (phase P2)
---
# Phase P2 — row encoders, insert/delete on unindexed tables, non-key updates, `jetdb edit`

## Context
P1 finished on 2026-12-10 (qa-gate GREEN, `docs/vm-runs/2026-12-10-p1-verify.md`). It delivered:
- `WriteSession` with an undo-logged overlay (savepoint scopes);
- an append-only allocator with owned and free-space map writers, including inline→reference promotion;
- `save`/`save_to`, which run fsck and `gate` on the exact serialized bytes.

P2 is the first phase that writes rows:
- encoders for the allowlisted column types, plus long-value storage (memo/OLE);
- insert and delete on tables with no index at all;
- updates of non-indexed columns on any table, keeping the row's position stable;
- a library API, and a CLI slice `jetdb edit` (user decisions 2026-12-10: first use = CLI edits; input = `--set COL=VAL` / `--where COL=VAL` flags with `--expect`/`--dry-run`).

P2 also removes the P1 blocker: the gate refuses the whole table on any touched page (`fsck.rs:1184-1189`), so a write to any table carrying an inherited `IndexKeyUnchecked` refuses. That covers every text-keyed table and MSysObjects. It also lifts the P1 refusal of global-map growth.

Execution follows the P1 model: worktree `/Users/mikhail/Documents/code/jetdb-write`, branch `feat/write`, one Sonnet builder (`claude-run --role build`) per bead, I review and commit per bead.

Design evidence (corpus census by the planner, 2026-12-10, read-only):
- **Fixed Booleans take no fixed byte.** In 617,886 live rows the fixed area = max(offset+size) over non-Boolean fixed columns, including all 75 rows in tables whose highest fixed offset is a Boolean. In 202 of 231 tdefs a Boolean shares its offset with another column. Jackcess reserves a byte; Access does not.
- **A row's column count is the tdef max-columns field (+41), not num_cols.** 618,811 rows match; 8 older rows carry fewer.
- **Access stubs keep the old row length.** 739 of 1,123 stubs are longer than 4 bytes, all still holding the old row's bytes after the pointer.
- **Index-finding details with live-row counts need no normalizing in P2:** live counts change only on insert/delete, allowed only on tables with no index at all, which have no index findings.

## Glossary (terms used below)
- **fsck / finding / fingerprint:** `write::fsck` walks a file strictly and returns findings (kind, severity, object, page, detail). A finding's fingerprint = all those fields; "inherited" = the same fingerprint is already in the source report.
- **gate:** `fsck::gate(out_report, source_report, touched)` decides whether a save may publish: no new findings, and each inherited finding passes only by the rules in Semantics 1.
- **touched:** every page key in the session overlay, i.e. every page written (even with identical bytes) or appended. Not "pages whose bytes differ".
- **object pages / co-hosting:** fsck attributes pages to a table (tdef chain, data/LVAL pages, the pages hosting its usage-map rows). Two tables are co-hosted when their usage-map rows live on the same host page.
- **owned / free maps:** the tdef's owned-pages usage map (+55) and free-space usage map (+59).
- **slot flags:** 0 = live row; 0x4000 = stub (row moved; the first 4 bytes hold the target pg_row); 0x8000 = moved target; 0xC000 = deleted. `header slot` = the slot an index entry points at (a plain row or a stub); `data row` = the bytes the header resolves to.
- **save-eligible:** a corpus file `WriteSession::from_bytes` accepts (cohort allowed, fsck clean enough for the gate).
- **corpus:** the repo's `testdata/` Access files. **golden-0j:** the read-behavior golden master (`scripts/golden-0j.sh`). **Jackcess:** the Java reference library whose write behavior is followed where Access is silent.
- **Execution order:** follow the DAG, not the bead numbers.

## Review contract
- **Goal:** `WriteSession::{table_def, rows, insert, update, delete}` plus `jetdb edit`, producing outputs that:
  - pass strict fsck and the rescoped gate;
  - Access 2010 opens without repair, reads the written values, reaches moved rows through their indexes, and can mutate and compact afterwards.
- **Invariants (parent):**
  - I1: the source is never modified.
  - I2: a refusal is a typed error, and a failed call leaves the session byte-identical.
  - I3: fsck and the gate run on the emitted bytes before byte 1.
  - I4: golden-0j is unchanged, with and without the feature (CLI too).
  - I5: Access 2010 opens and mutates the outputs.
- **P2-local invariants:**
  - L3, row identity: a live row's header slot (`RowId` = page + slot) never moves or changes number. Slots are never reused. An index entry that points at it stays valid.
  - L4, index safety: an inherited index-scoped finding passes only if:
    - the index's scope pages (tree, its map's bitmap pages, tdef chain) are untouched and equal in source and output;
    - its root is equal;
    - the digest of {header pg_row → raw key-column bytes} over the live rows is identical and present.
  - L5: insert and delete only touch tables with 0 real and 0 logical indexes.
  - L6: an update keeps the raw bytes of every column it does not set, and every byte that belongs to no live column, byte for byte (raw splice over the old row). Rows we write decode, in both decoders, to the values given.
  - L7: after every operation, the tdef row count equals the live rows.
- **Non-goals (P2):**
  - inserts or deletes on indexed tables, and key updates (P3a/P3b);
  - AutoNumber assignment (P3a);
  - evaluating DefaultValue or ValidationRule (refused instead);
  - writing compressed Unicode;
  - reclaiming space: no page compaction, no deletion of orphaned LVAL rows;
  - reusing free pages;
  - wasm or CLI write in wasm (P8);
  - ACE15+.
- **Decisions (do not relitigate):**
  - Update is a raw splice, not decode→re-encode.
  - Row bytes have ONE model, `RawRow` = the positional parts `crack` finds; `set` is the only column-aware writer. Layout correctness is held by the byte oracle `raw_row(r).to_bytes() == r` on 100% of corpus rows plus `set_changes_only_its_bytes`, not by prose rules.
  - Text and memo are always written as uncompressed UTF-16LE.
  - Booleans take 0 fixed bytes.
  - A row's column count is tdef +41.
  - Growth is never done in place: a row that grows moves to a 0x8000 target, and its header slot becomes a 0x4000 stub (Jackcess `TableImpl.updateRow`).
  - Delete flags both the stub and its target.
  - Old LVAL rows are left orphaned (Jackcess).
  - Full pages are removed from the free-space map (Jackcess `TableImpl.findFreeRowSpace`).
  - Global-map growth is done the way Access does it (lift the P1 refusal).
  - The CLI feature `write` is default-off.
  - CLI shape (user decision): `--set COL=VAL` / `--where COL=VAL` flags, `--expect`, `--dry-run`.
  - No generation counter or `TableHandle`: a `RowId` is re-validated on every call, and slots are never reused.
- **Open / challenge:**
  - gate rescoping (Semantics 1);
  - the Bool-only-table pad (Open question 3);
  - refusing omitted DefaultValue columns (Open question 1).
- **Blast radius:**
  - `write/`: `fsck.rs` (Finding, report, gate), `fsck/indexes.rs` (scope + digest), `rows.rs`, `pages.rs`, `lval.rs`, `umap.rs`, `tdef_raw.rs`, `session.rs`, plus new `encode.rs`, `text.rs`, `edit.rs`, `mod.rs`.
  - Outside `write/`:
    - `data.rs` gets a pub(crate) `row_values_of` factored out of `row_values`, with read behavior unchanged, and `read_lval_data` becomes pub(crate) (visibility only);
    - `csv.rs` makes `plain_value` pub(crate);
    - `file.rs`: the P1 `expect(dead_code)` attributes on the overlay primitives are removed (B6);
    - `write/tests.rs`: existing `Finding`/`FsckReport` literals gain the new fields (B2).
  - `jetdb-cli` (feature + `edit.rs` + main dispatch + CliError), CI, `quality-check.sh`, VM scripts, docs EN+JA.
- **Actor census:**
  - The session is the only writer of the overlay and output.
  - `jetdb edit` writes only new files; an existing dest needs `--force`, and dest == source refuses.
  - Access is the actor after save (the VM gate covers it).
- **Cohorts:** Jet4, ACE12, ACE14 share one encoder (`caps.rs`), positively marked by the version byte. VM coverage: Jet4 + ACE14 for every scenario, ACE12 for one insert file.
- **Conserved resources:**
  - pages, as P1 defines them;
  - row slots: at most 255 per page, never reused, free space = lowest start − (14 + 2·rows);
  - live-row count in the tdef.
- **Destructive actions:**
  - Update and delete apply to the in-memory copy only. They take explicit `RowId`s. **Valid id** (F2): a slot on a type-0x01 page that is in the table's owned map with owner = its tdef, whose flags are 0, or 0x4000 resolving to a 0x8000 slot on an owned page of the same table. Anything else (a 0x8000 target id, a deleted slot, a foreign page, out of range), a duplicate id, or an empty list refuses at call time, and nothing changes.
  - CLI: `--expect` defaults to 1 for update and delete; target set = rows whose `value_text` equals every `--where` (positive inclusion, never all-minus). `--where COL=<null token>` matches NULL only, never a zero-length string.
  - `--dry-run` runs the operation and the full gate, then writes nothing.
  - Publishing never replaces a file without `--force`; the source is never written.

## API sketch
```rust
// write/mod.rs
pub use edit::RowId;
pub use text::{parse_value, value_text};
pub use fsck::IndexScope;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RowId { pub page: u32, pub row: u8 }     // header slot; a stub for a moved row

impl WriteSession {
    /// The table as the session sees it now (overlay included). Local tables only.
    pub fn table_def(&mut self, table: &str) -> Result<TableDef, WriteError>;
    /// Live rows in (page, slot) order of their header slots, values in
    /// TableDef.columns order, read through pending edits; moved rows under their stub id.
    pub fn rows(&mut self, table: &str) -> Result<Vec<(RowId, Vec<Value>)>, WriteError>;
    /// One row; omitted columns are Null (Bool: false). One staged step.
    pub fn insert(&mut self, table: &str, values: &[(&str, Value)]) -> Result<RowId, WriteError>;
    /// Sets `set` on every id (all-or-nothing); returns ids.len().
    pub fn update(&mut self, table: &str, ids: &[RowId], set: &[(&str, Value)]) -> Result<usize, WriteError>;
    pub fn delete(&mut self, table: &str, ids: &[RowId]) -> Result<usize, WriteError>;
}
// write/text.rs: the text form `jetdb export` prints (defaults)
pub fn parse_value(col: &ColumnDef, text: &str) -> Result<Value, WriteError>;
pub fn value_text(v: &Value) -> Option<String>;      // None for Null; = csv::plain_value(default opts)

// write/fsck.rs (pub, feature-gated, unreleased → field additions OK)
pub struct Finding { ..., pub index: Option<u16> }   // Some(i) for every index_finding
pub struct IndexScope { pub root: u32, pub pages: BTreeSet<u32>, pub digest: Option<[u8; 32]> }
pub struct FsckReport { ..., pub index_scopes: BTreeMap<(String, u16), IndexScope> }

// crate-private
rows.rs:   // ONE row model = the positional parts `crack` already finds (rows.rs:56-115); no column knowledge.
           pub(super) struct RawRow { col_count: u16, head: Vec<u8> /* row[2..first var start | mask start]: fixed area incl. unknown bytes */,
                                      vars: Vec<Vec<u8>> /* by var index, row's own var_count */, gap: Vec<u8> /* row[eod..offset table] */,
                                      mask: Vec<u8>, has_var: bool }
           pub(super) fn raw_row(row: &[u8], has_var_cols: bool) -> Result<RawRow, Defect>;   // built on crack
           impl RawRow { pub(super) fn to_bytes(&self) -> Vec<u8>;                           // exact inverse of raw_row
                         pub(super) fn set(&mut self, col: &ColumnDef, v: Encoded) -> Result<(), WriteError>; // the ONLY column-aware writer
                         pub(super) fn empty(def: &TableDef, max_cols: u16, var_cols: u16) -> Result<RawRow, WriteError>; // insert base
                         pub(super) fn pad_to(&mut self, len: usize); }                       // grows `gap` (or head end when !has_var)
encode.rs: pub(super) fn encode(col: &ColumnDef, v: &Value) -> Result<Encoded, WriteError>; // Fixed|Var|Long|Bool
pages.rs:  pub(super) fn add_row(page: &mut [u8], row: &[u8], flags: u16) -> Result<u8, WriteError>;
           pub(super) fn set_flags(page: &mut [u8], row: u8, flags: u16);
           pub(super) fn overwrite_row(page: &mut [u8], row: u8, bytes: &[u8]);   // same span, padded by caller
lval.rs:   pub(super) fn write(s: &mut WriteSession, maps: LvalMaps, data: &[u8]) -> Result<[u8; 12], WriteError>; // descriptor (+inline data)
umap.rs:   pub(super) fn grow_global(page1: &mut [u8], n: u32) -> Result<(), WriteError>;   // Access-style
session.rs: fn place_row(&mut self, owned: u32, free: u32, owner: u32, len: usize, new_page: impl Fn) -> Result<u32, WriteError>;
            fn map_remove(&mut self, pg_row: u32, n: u32) -> Result<(), WriteError>;
data.rs:   pub(crate) fn row_values_of(reader, row: &[u8], table, calculated) -> Option<Vec<Value>>;
csv.rs:    pub(crate) fn plain_value(...)
```
**CLI** (feature `write` in jetdb-cli: `write = ["jetdb/write"]`, default off):
```
jetdb edit IN -o OUT [--force] [--null STR] insert -t TABLE --set COL=VAL...
jetdb edit IN -o OUT [--force] [--null STR] update -t TABLE --where COL=VAL... --set COL=VAL... [--expect N] [--dry-run]
jetdb edit IN -o OUT [--force] [--null STR] delete -t TABLE --where COL=VAL... [--expect N] [--dry-run]
```
- `-o` is required unless `--dry-run`.
- `COL=VAL` splits at the first `=`; an argument with no `=` is a usage error (exit 2, clap-style).
- Table and column names match exactly (case-sensitive, as `find_table`, `catalog.rs:139-149`). An unknown table or column, a column given twice in `--set` (or twice in the library `values`/`set`), and `insert`/`update` with no `--set` all refuse with a typed error naming the argument (library: `WriteError::Unsupported`; CLI exit 1, nothing written).
- `--null` defaults to "", as in export, so `COL=` means NULL. To write a zero-length string, choose another token (e.g. `--null '\N'`); this is refused when AllowZeroLength is not yes.
- `--where`: equality on `value_text(stored) == VAL`, exact and case-sensitive. VAL equal to the null token matches **only** NULL (`value_text` None), never a zero-length string; to match "" use a different null token. Floats, dates and binary match on the exact text `jetdb export` prints (copy it from export). Several `--where` are ANDed. Update and delete need at least one.
- `--expect N`: N ≥ 1, default 1; `--expect 0` is a usage error. A mismatch reports "N rows match, expected M; nothing written" and exits 1.
- `--dry-run` is accepted on all three subcommands; it runs the op and the full gate in memory, writes nothing, and ignores `-o`/`--force` (no dest checks).
- System and hidden tables are refused at the CLI boundary. The session core does not refuse them: P7a needs MSysAccessStorage.
- Success prints `inserted 1 row` / `updated N rows` / `deleted N rows` → OUT (dry-run: `would …`).
- `From<WriteError> for CliError`: `Refused` lists up to 5 findings (kind object page: detail).

## Semantics decisions (evidence)
1. **Gate rescoping (the P2 blocker).**
   - **Rule:** `Finding.index = Some(i)` is set by `index_finding` (`fsck/indexes.rs:99-108`), which every index finding goes through. Such a finding passes iff:
     - it is inherited (exact fingerprint);
     - its severity is not Error;
     - `index_scopes[(o,i)]` exists in both reports;
     - root and pages are equal in both;
     - pages ∩ touched = ∅;
     - `src.digest == out.digest` and `src.digest.is_some()`.

     Findings without an index keep the P1 rules (`fsck.rs:1201-1210`).
   - **Scope:** tdef chain ∪ the pages of the index's usage map (`TableInfo.index_pages`, `fsck.rs:796`) ∪ that map's 0x05 pages (`register_map`, `fsck.rs:605-612`).
     - The **host page is excluded**: a growth update rewrites only the owned-map row span (`session.rs:387-431`), and fsck recomputes `IndexPagesMismatch` and `IndexRootNotInMap` (Errors) on the output.
     - P2 updates never write the tdef, so including the tdef chain costs nothing and protects the index definition.
     - Indexes at i ≥ `MAX_INDEXES` get no scope, so they fail closed.
   - **Digest:** sha256 over owned pages ascending, then slots ascending, for slots flagged 0 or 0x4000. Each live row is resolved through `entry_target` (`indexes.rs:423-451`). For each row: `ptr u32 LE` (the header slot), then per key column `rows::key_columns` raw (`rows.rs:180-215`): Null→`[0]`, Bool→`[1,b]`, Bytes→`[2,len u16,bytes]`.
     - Order is stable under moves: a target slot (0x8000) is never a header, so the stream is keyed by header slots, which L3 keeps fixed.
     - An unresolvable row or a key_columns error gives `None`, which refuses.
   - **Counts in details** (`indexes.rs:301`, `:543`): left as they are. P2 changes the live count only on tables with 0 real indexes, which have no index findings. Updates keep `entries` and `live`, so fingerprints are stable. P3a must revisit (Open question 6).
   - **Inherited non-index findings** (`RowCountMismatch` at `fsck.rs:1119-1132`, `PageLeak` attached by owner field at `fsck.rs:896-912`) keep the whole-table rule, so writes to those tables refuse. The session pre-checks `source_report` for the target table and refuses early, naming them. A non-index finding on a **different** table co-hosted on a map host page this op rewrites (`add_host`, `fsck.rs:579-584`) is not pre-checked: it refuses at save / `--dry-run` time (fail-closed, documented in the error text and `docs/lib.md`).
   - **Gate tests must assert the refusal reason**: each B2 "refused" test asserts the refused list contains the inherited index finding (not only some new Error), and a direct unit test shows the digest changes when one pointer or one key byte changes (F10).
2. **Fixed Boolean: 0 bytes.** Census above. Bool-only tables: Sports.accdb `zz~_AlwaysOpen` rows are 5 bytes with a 2-byte fixed area (2 rows; cause unknown). Insert into a table with no non-Boolean column refuses; update (raw splice keeps the existing fixed area) and delete are allowed.
3. **Row bytes: one positional model, held by a byte oracle** (root-cause fix after R3; see "Root cause of review non-convergence").
   - **Model = `RawRow`, the parts `crack` already finds** (`rows.rs:56-115`), with no column knowledge: `col_count` (u16 at 0); `head` = `row[2 .. first var offset]` (or `row[2 .. mask start]` without var columns) — the whole fixed area, gaps, deleted fixed columns and the unexplained Bool-only area included; `vars[k]` = `row[off[k] .. off[k+1]]` for the row's own `var_count`; `eod = off[var_count]`; `gap` = `row[eod .. offset table]` (Jackcess pad, or anything Access left); `mask` = the last `ceil(col_count/8)` bytes. `has_var` = any column `!is_fixed` — the readers' rule (`data.rs:400`, `rows.rs:152`).
   - **`raw_row` validates what `crack` does not** (R4-F1): with var columns, `2 <= off[0] <= table_start`, else a `RowDecode` Defect (typed refusal, never a panic on a hostile row).
   - **`to_bytes` is the exact inverse:** `[col_count][head][vars…][gap][eod][off[var_count−1..0]][var_count][mask]` (offsets reversed as stored), or `[col_count][head][mask]` without var columns. `eod` is always the end of the last var slot, before `gap` — by construction, not by a rule.
   - **Oracle (the acceptance test for layout, not the prose):** `raw_row(r).to_bytes() == r` byte-identical for **100%** of live rows (flag 0 and 0x8000 targets) of every save-eligible Jet4/ACE corpus table. No floor, no mismatch classes; any failure is a P2 blocker to fix in `raw_row`.
   - **`set(col, encoded)` is the only column-aware writer** (update and insert both go through it):
     - Boolean → mask bit only (occupies no fixed bytes; sharing an offset with another column is normal, 202/231 tdefs).
     - `col.is_fixed` → overwrite `head[fixed_offset .. fixed_offset+len]`; NULL → zeros + mask bit clear. The area is chosen by `is_fixed`, as the readers do (`rows.rs:166-171`, `data.rs:853-857`); a type/`is_fixed` mismatch (fixed-flag Text/Binary, numeric stored as variable) refuses.
     - `!col.is_fixed` → replace `vars[var_col_num]`; NULL → empty slot + mask bit clear.
     - **Short rows** (written before columns were added; the 8-row cohort): a set column with `col_num >= row col_count`, `var_col_num >= row var_count`, or a fixed range past `head`'s end **refuses** (no row widening in P2).
   - **Insert** = `RawRow::empty(def)`: `col_count` = tdef max-cols (+41), `head` = zeros of max(offset+len) over non-Boolean fixed columns, `vars` = tdef +43 empty slots, empty `gap`, zero mask; then `set` per given column. Refuse when `has_var` disagrees with tdef `var_cols > 0`, any `col_num >= max_cols`, or two non-Boolean fixed ranges overlap. This forward step is checked by `insert_layout_matches_access_rows` (Access row lengths).
   - **Pad:** `pad_to(old_len)` grows `gap` (or the end of `head` without var columns) so an in-place rewrite keeps the slot span (Jackcess `padRowBuffer`).
   - Max row 4060 bytes (Jackcess `Jet4Format.defineMaxRowSize`).
4. **Update = `raw_row(old data row)` → `set` each given column → `pad_to(old len)` if it fits in place** (the target row if the slot is a stub). Every byte `set` does not target — other columns, compressed text, LVAL descriptors, calculated payloads, deleted columns, unknown bytes, `gap` — is carried by `RawRow` unchanged, so the index digest is preserved (Jackcess `keepRawVarValues`).
5. **Value encoders** (write/encode.rs, inverse of `data.rs:913-956`, `money.rs:7-41`, `data.rs:1324`):

   | Type | Encoding | Range / rule |
   |---|---|---|
   | Byte | 1 byte | 0..=255 |
   | Int | 2 LE | i16 |
   | Long | 4 LE | i32 |
   | Single | f32 LE | finite only |
   | Double | f64 LE | finite only |
   | Currency | i64 LE ×10⁴ | ≤4 fraction digits, i64 range |
   | Decimal | 17 bytes: sign 0x80/0x00, then a u128 as four LE-swapped 4-byte groups | digits ≤ precision, fraction ≤ scale; no rounding |
   | DateTime | f64 days since 1899-12-30 | before the epoch: days − frac (`timestamp.rs:43-62` convention); years 100–9999 |
   | GUID | mixed-endian 16 bytes | |
   | Text | UTF-16LE uncompressed | UTF-16 units ≤ col_size/2 |
   | Binary | raw bytes | ≤ col_size |
   | Memo | UTF-16LE uncompressed, as a long value | ≤ 0x3FFFFFFF bytes |
   | OLE | raw bytes, as a long value | ≤ 0x3FFFFFFF bytes |
   | Bool | mask bit | |

   - Uncompressed is always valid: decoding is per value by the `FF FE` marker (`encoding.rs:69-114`), not by column flag. **Exception (F1):** a Text/Memo value whose first UTF-16 unit is U+FEFF would encode to `FF FE …` and decode as compressed garbage, so it refuses (`Unsupported`).
   - Decimal zero always encodes with sign 0x00 (no negative zero, F16).
   - The Value variant must match the column type, else `Unsupported`.
6. **Long values** (Jackcess `LongValueColumnImpl.writeLongValue`, Jet4 constants):

   | Kind | When | Layout |
   |---|---|---|
   | Inline `0x80` | len ≤ 64 | `[len\|0x80<<24][0][0][data]` |
   | Single page `0x40` | len ≤ 4076 | one row = the value; descriptor `[len\|0x40<<24][pg_row][0]` |
   | Multi-page `0x00` | longer | chunk rows `[next pg_row][≤4072 bytes]`, last next = 0 |

   - Insert and update use the same long-value path (an update that sets a Memo/OLE writes a new long value and splices the new descriptor).
   - We inline iff len ≤ 64, then refuse a row over 4060 (`ponytail:` Jackcess's remaining-row-budget rule not ported; port it if a real table hits the limit).
   - **Pages:** placement is the same as rows (Semantics 7), on the column's own maps (tdef LVAL list, `tdef_raw.rs` `RawLval`). A new page is `[01 01 free "LVAL" 0u32 0u16]` (Jackcess `writeLongValueHeader`), allocated via `alloc_page(content, [owned, free if ≠0])`. A column with no LVAL map entry, or owned == 0, refuses non-inline values; free == 0 means placement by the page header only. fsck checks LVAL pages are in the column map (`LvalPageNotInMap`).
   - **Old LVAL rows** on update or delete are left orphaned (Jackcess never frees them; corpus already holds ~223 unreferenced LVAL chains; Access tolerates them; fsck does not walk unreferenced LVAL rows). `ponytail:` file grows by the old LVAL size until Compact.
7. **Placement** (Jackcess `TableImpl.findFreeRowSpace` / `rowFitsOnDataPage`):
   - Candidate = the highest page in the owned map that is also in the free map; when the tdef free pointer (+59) is 0, candidate = the highest owned page.
   - **No candidate** (empty owned map, e.g. a table that never had a row, or an empty free map): append a new page directly.
   - **Candidate fails its check** (not type 0x01, or owner ≠ this tdef / "LVAL" for long values): refuse (`Unsupported`), never append around it (F8).
   - It fits iff free ≥ len + 2 and rows < 255.
   - Else: remove the candidate from the free map (when there; new `map_remove`: inline `inline_set(..,false)` at `umap.rs:136`, reference clears the 0x05 bit), then `append_empty_data_page` (`session.rs:341`, its `expect(dead_code)` removed).
   - **Brief rule (F7):** any writer re-reads a map row (`map_row`) and page 1 after every `alloc_page`, never holding a page copy or `(start, end)` span across an allocation (global growth moves every page-1 row; `reference_add` already does this, `session.rs:399-403`).
   - Only that one candidate is checked, as in Jackcess.
   - `add_row` puts the row below the lowest start, appends the slot, and updates free and the row count (Jackcess `addDataPageRow`).
8. **Delete:**
   - The header slot gets flags 0xC000; row bytes are kept; page free space is unchanged.
   - If the header is a stub, its target is set to 0xC000 too (Jackcess flags only the header; our fsck would then report `TargetWithoutStub`, `fsck.rs:1101-1110`; corpus has 1,124 0x4000-only = 1,124 0x8000-only slots and 0 such Errors).
   - tdef num_rows −1 (tdef +16); LVAL untouched.
9. **Update placement** (Jackcess `TableImpl.updateRow`):
   - New length ≤ data row length: overwrite in place, padded.
   - Else: place the new row (it may land on the header's page) with flag 0x8000.
     - Header was a plain row: its bytes become `[target pg_row u32 LE]` + zeros for the rest, span kept, flags 0x4000. A header under 4 bytes refuses.
     - Header was already a stub: rewrite the pointer and set the old target to 0xC000.
   - The header slot never moves (L3); index entries point at it (`indexes.rs:436-445`).
   - Access stubs keep the old tail bytes; Jackcess zero-fills. We zero-fill (one constant in `edit.rs`); if the B9 VM run shows Access rejecting it, switch that constant to keep-old-bytes and rerun B9.
   - The plain reader still sees moved rows, at the target, because it skips only 0x4000 (`data.rs:428-436`).
10. **Global-map growth** (lifts the P1 refusal, `umap.rs:159-165`). Allocating n ≥ coverage on an inline map with start 0:
    1. new coverage = round_up(n+1, 32);
    2. k = new_cov/8 − (len−5) bytes;
    3. row 0 = old bytes ++ `[0xFF; k]` (padding past the file is free: corpus fact, all 102 maps), written at its new start (old start − k), then bit n cleared;
    4. on page 1, **every** slot (row 0 included) gets offset −k; every other row's bytes move down by k unchanged; free −k (F6).
    - Refused when page-1 free < k + 64 (keep a 64-byte reserve so Access can still grow the map itself, F15), any page-1 slot is flagged or broken, or start ≠ 0.
    - Matches the VM record: row 377 → 385 bytes, row 1 bytes identical, only its offset moved (`docs/vm-runs/2026-12-10-p1-verify.md`, format notes §Global map sizing).
11. **Read-through for the CLI:**
    - `rows()` walks the strict slot model: flag 0 rows, and stubs resolved to their targets, as `fsck.rs:1030-1100` does.
    - Decodes with `data::row_values_of`, split out of `row_values` (`data.rs:475`) with no behavior change, passing calculated types from `calculated_column_types_in`. A row the strict walk counts as live but `row_values_of` returns None for → typed error (never a silent skip, which would hide rows from `--where`/`--expect`, F14). Reuse `fsck`'s slot walk if its signature fits rather than writing a third copy.
    - Pending overlay edits are visible because every page read goes through `PageReader::read_page`.

## Refusals (checked before staging, each a typed `Unsupported` naming table and column)
| Guard | Detection | insert | update | delete |
|---|---|---|---|---|
| Any real or logical index (incl. enforced-relationship FK) | `RawTdef.real_idxs`/`logical` non-empty | refuse | — | refuse |
| Set column in any real index | col_num ∈ ∪ `real_idxs[*].cols` (not `TableDef.indexes`, which misses FK-only real indexes) | — | refuse | — |
| Enforced relationship | implied: FK columns and the referenced PK are always in a real index (135/0 corpus), so non-key updates cannot violate RI or trigger cascades | refuse (indexed) | allowed for non-key columns | refuse (indexed) |
| Inherited non-index finding on the table | `source_report`, object == table, index None | refuse | refuse | refuse |
| Linked table | not `ObjectType::Table` (`catalog.rs:137-147`); linked entry of that name → specific message | refuse | refuse | refuse |
| Data macros | `CatalogEntry.lv_extra.is_some()` | refuse | refuse | refuse |
| Table ValidationRule | Default prop map `ValidationRule` non-empty | refuse | refuse | refuse |
| Column ValidationRule | Column map `ValidationRule` | refuse if any column has one | refuse setting it | — |
| LvProp unparseable | `entry_properties` Err → refuse (not the read path's `unwrap_or_default`) | refuse | refuse | refuse |
| Replication | hidden column named `s_GUID`/`s_Lineage`/`s_Generation` | refuse | refuse | refuse |
| AutoNumber | `ColumnDef::is_auto_number` (`table.rs:168`) | refuse if table has one | refuse setting it | — |
| Complex | `complex_id.is_some()` | refuse if table has one | refuse setting it | refuse if table has one (flat child rows would orphan, R2-F2) |
| Calculated | `is_calculated` | refuse if table has one | refuse if table has one (stale cache) | — |
| AppendOnly | Column map `AppendOnly` = true | refuse if table has one | refuse setting it | — |
| Hyperlink | `column_flags::HYPERLINK` (0x80) | refuse setting it (an unset hyperlink column is written NULL; the table is not refused) | refuse setting it | — |
| Type / `is_fixed` mismatch | fixed-flag Text/Binary; numeric stored as variable (F3) | refuse if table has one | refuse setting it | — |
| Var-table rule mismatch | `(var_cols > 0) != any(!is_fixed)`, or `col_num >= max_cols` (F4) | refuse | refuse | — |
| Leading U+FEFF | Text/Memo value whose first unit is 0xFEFF (F1) | refuse | refuse | — |
| Bad arguments | unknown table/column, duplicate column in set/values, empty set (F12) | refuse | refuse | refuse (unknown table) |
| Invalid `RowId` | not a valid id per Review contract (F2) | — | refuse | refuse |
| Type outside allowlist | BigInt, DateTimeExtended, Unknown, Complex | refuse setting it | refuse setting it | — |
| Required | Column map `Required` = true (NULLABLE flag unreliable, `ddl/mod.rs:93`) | must be given, non-null | refuse NULL | — |
| DefaultValue | Column map `DefaultValue` present | must be given (message shows the default) | — | — |
| AllowZeroLength | not explicitly true | refuse "" for Text/Memo | refuse "" | — |
| Bool-only table | no non-Boolean column | refuse | — | — |
| Row size | `to_bytes().len()` > 4060 | refuse | refuse | — |
| Short row | set column past the row's own `col_count` / `var_count` / `head` | — | refuse | — |

## Tasks (beads; each named test must FAIL without its code)
**Rule for every brief:** a `pub(crate)`/`pub(super)` item whose only callers are tests carries `#[cfg_attr(not(test), expect(dead_code))]` until its first non-test caller lands. B6 removes the one on `append_empty_data_page` (`session.rs:337-340`). Every brief demands the exact test/clippy commands + their output in the report.

**B-1 (S): plan into the repo.** Copy this plan with its review verdict to `docs/write-plan-p2.md` and commit it.

**B0 (S): CLI feature wiring.** Depends on B-1.
- `jetdb-cli/Cargo.toml`: `[features] write = ["jetdb/write"]`, default off.
- `quality-check.sh`: the golden "with" leg builds `-p jetdb-cli --features write` (replacing `jetdb/write` at :228); add `cargo test -p jetdb-cli --features write` and clippy `-p jetdb-cli --all-targets --features write -D warnings`.
- `ci.yml`: the same at :235 and the test/clippy jobs. `docs/ci.md` + `docs/ci.ja.md`.
- Done-check: quality-check shows both golden legs PASS; `grep -c "jetdb-cli --features write" .github/workflows/ci.yml` ≥ 2.

**B1 (M, VM): P2 fixtures.** Depends on B-1; parallel lane.
- `scripts/vm/make-p2-fixtures.ps1` on copies of `V2003/testV2003.mdb` (Jet4) and `V2010/testV2010.accdb` (ACE14), with DAO TableDef/CreateField (DAO-SQL has no DECIMAL):
  - `p2_types`, no index: cBool, cByte, cInt, cLong, cSingle, cDouble, cCur, cDate, cGuid, cDec(18,4), cText TEXT(255), cMemo, cBin BINARY(16), cOle, tag TEXT(20); 3 seed rows.
  - `p2_keyed`: id LONG PK, name TEXT(255), note MEMO, amt CURRENCY; 60 rows with 200-char names (pages nearly full).
  - `p2_textkey`: code TEXT(10) PK, name TEXT(255), note MEMO; 40 rows (inherited `IndexKeyUnchecked`).
  - `p2_empty`, no index: n LONG, s TEXT(50); 0 rows (insert into a table with no data page).
  - No compact.
- Outputs to `crates/jetdb/tests/write-fixtures/p2-jet4.mdb` and `p2-ace14.accdb`, outside `testdata/` (golden manifest and fsck baseline unaffected).
- Test `p2_fixtures_open_and_select`: from_bytes Ok; versions Jet4 / ACE14; `p2_types` has 0 real and 0 logical indexes; `p2_textkey` carries only index findings; `p2_keyed` data pages have < 200 bytes free.
- Done-check: `strings -el` and `strings` on both files contain no VM user or machine name.

**B2 (M): gate rescoping.** Depends on B0. Files: `fsck.rs`, `fsck/indexes.rs`, `write/tests.rs` (its `Finding {`/`FsckReport {` literals at :645, :655, :723 gain the new fields), gate doc. Tests on `V2010/testV2010.accdb` Table1 (PK on Text A, index B; the test asserts it carries only index findings), byte edits via `reader.write_page`:
- `gate_index_finding_passes_non_key_byte_change` (E, Long, fixed offset). Teeth: P1 rule refuses.
- `gate_index_finding_refused_on_key_byte_change` (a byte of B): digest differs.
- `gate_index_finding_refused_when_index_page_touched`: byte-identical rewrite of a tree page.
- `gate_index_finding_refused_when_row_flagged_deleted`: digest ptr set changes.
- `gate_index_finding_refused_without_digest`: synthetic report, `digest: None`.
- `index_scope_excludes_host_and_includes_tdef`.
- `index_digest_changes_on_one_pointer_or_key_byte` (direct unit test, F10). Every "refused" test asserts the refused list holds the inherited `IndexKeyUnchecked` (not only a new Error).
- `fsck_baseline` unchanged; existing gate tests pass.
- Done-check: `cargo test -p jetdb --features write gate fsck`.

**B3 (M): `RawRow` model, byte oracle, `set`, read helper.** Depends on B0. Files: `tdef_raw.rs` (`max_cols` +41), `rows.rs` (`RawRow` on top of `crack`), `data.rs` (`row_values_of`).
- **`raw_row_roundtrip_is_byte_identical` (THE layout oracle, written first):** every live row (flag 0 and 0x8000) of every save-eligible Jet4/ACE corpus table: `raw_row(r).to_bytes() == r`, 100%, no floor. Prints the row count per cohort. Teeth: `eod` written after `gap`, offsets not reversed, or `head` cut at the computed fixed length each fail it.
- `set_changes_only_its_bytes`: for every live corpus row and every allowlisted live column of its table, `set` that column to its own current value gives byte-identical output; `set` to a different value changes only that column's fixed range or var slot (plus the offsets after it) and its mask bit — every other byte of `head`, `vars`, `gap`, `mask` identical. Covers deleted columns, fixed-area gaps, the Bool-only area, and Booleans sharing an offset.
- `set_refuses_short_row_columns`: a set column beyond the row's own `col_count` / `var_count` / `head` length refuses (synthetic short row, and a corpus row from the 8-row cohort if save-eligible).
- `set_places_by_is_fixed` and `refuses_type_fixed_mismatch` (synthetic `ColumnDef`s).
- `pad_keeps_eod_before_gap`: `pad_to(len + 7)` on a row whose last var column is Text → `crack` gives the unpadded `eod`, decoded text exact.
- `raw_row_rejects_first_offset_below_2` and `raw_row_rejects_first_offset_past_table` (synthetic rows → Defect, no panic; R4-F1).
- `insert_layout_matches_access_rows`: selection = corpus rows with `col_count == max_cols`, empty `gap`, and `head.len()` == the computed fixed length (max(offset+len) over non-Boolean fixed columns). For those, `RawRow::empty` + `set` of each column's own value gives exactly `r` (covers the 75 Bool-highest rows). Rows with a longer `head` (bytes left by deleted fixed columns, or the unexplained census remainder) are **excluded and counted**: the test prints included/excluded per cohort and asserts included ≥ 99% of the `col_count == max_cols`, empty-`gap` rows (the census predicts ~99.85%); the builder reports the measured number and I set the floor in review. `empty` keeps the computed rule for new rows (what Access writes for a fresh table; B9's Access open + values check confirms it). Teeth: reserving 1 Bool byte fails (R4-F2).
- `empty_refuses_var_rule_mismatch_and_overlap` (non-Boolean overlap refuses, Boolean sharing an offset does not), `bool_only_table_insert_refused`, `row_over_4060_refused`.
- 0j untouched (the `data.rs` split).
- Done-check: `cargo test -p jetdb --features write raw_row set_ pad_ insert_layout empty_` + `cargo test -p jetdb`.

**B4 (M): encoders and text.** Depends on B3. Files: new `encode.rs`, `text.rs`; `csv.rs` (`plain_value` pub(crate)).
- `encode_matches_stored_fixed_bytes`: every corpus fixed value of an allowlisted type, `encode(decode(b)) == b`.
- `text_roundtrip_corpus_values`: `parse_value(col, value_text(v)) == v`; Timestamp compared at second rounding.
- `text_is_written_uncompressed`.
- One test per limit: Text 256 chars in Text(255), Byte 256, Int 32768, Currency 5 decimals, Decimal precision overflow, NaN/inf, year 10000, bad GUID, odd hex.
- `value_variant_must_match_type`; `encode_refuses_leading_bom` (F1); `decimal_zero_has_positive_sign` (F16).
- Done-check: `cargo test -p jetdb --features write encode text_ decimal`.

**B7 (M): global-map growth.** Depends on B0. Files: `umap.rs`, `session.rs` (`clear_global`).
- `global_map_grows_like_access`: `testIndexCodesV2007` (1 page headroom), append past coverage. Row 0 len +4, row 1 bytes identical, offsets −4, padding bits free, fsck + gate clean.
- `global_growth_refused_when_page1_full` (incl. the 64-byte reserve), `global_growth_fault_restores_state`, `map_row_on_page1_reread_after_growth` (a usage map hosted on page 1 stays correct across growth, F7).
- **Intended test delta:** P1 `append_beyond_global_coverage_rolls_back` becomes `append_beyond_global_coverage_grows`.
- Done-check: `cargo test -p jetdb --features write global alloc`.

**B5 (M): page, LVAL and map-remove writers.** Depends on B4 and B7 (both edit `session.rs`; B7 first). Files: `pages.rs`, `lval.rs`, `umap.rs`, `session.rs` (`place_row`, `map_remove`), `data.rs` (`read_lval_data` → `pub(crate)`, visibility only, for the round-trip test).
- `place_row_appends_when_no_candidate` and `place_row_refuses_foreign_candidate` (F8).
- `add_row_keeps_free_space_formula` (`parse_data_page.computed_free == free`).
- `add_row_refuses_256th_row_and_overfull`.
- `lval_thresholds_64_65_4076_4077_and_3x4072`: each written then checked by `lval::check` + `read_lval_data`, bytes equal.
- `lval_pages_in_column_maps_only`.
- `map_remove_inline_and_reference`.
- `place_row_removes_full_page_from_free_map`: direct bit assert (fsck only checks free ⊆ owned).
- `lval_multi_page_fault_at_every_step_restores_state`.
- Done-check: `cargo test -p jetdb --features write lval add_row place_row map_remove`.

**B6 (L): insert, update, delete, rows, guards.** Depends on B1, B2, B5, B7. Files: new `edit.rs`, `session.rs`, `mod.rs`, `file.rs` (remove the `expect(dead_code)` on `begin/commit/rollback/write_page/append_page`, `file.rs:772-884`, once they have a non-test caller). Every test ends with `save_to` (fsck + gate) and a byte-identical rollback check where it applies.
- `insert_into_empty_table_appends_first_page` (`p2_empty`, both fixtures).
- `insert_after_delete_appends_new_slot` (L3, R2-F1): delete a row, insert onto the same page; the old slot stays 0xC000 with bytes and offset unchanged, the new row gets slot = old row count, and the pre-delete `RowId` is refused afterwards. Teeth: an `add_row` that reuses a deleted slot fails it.
- `relationship_columns_are_real_indexed` (R2-F2, written first in B6): over the corpus, every column on either side of an MSysRelationships row is in some `real_idxs[*].cols` of its table. It is the named guard for the "Enforced relationship" refusal row; if it fails, that row becomes "refuse update and delete on any table in a relationship".
- `refuses_target_slot_rowid`, `refuses_deleted_rowid`, `refuses_foreign_page_rowid` (F2).
- `refuses_unknown_or_duplicate_column_and_empty_set` (F12).
- `rows_errors_on_undecodable_live_row` (F14).
- Insert/delete on `p2_types` (both fixtures) and corpus `delTestV2003` / `delTestV2007` (ACE12): `insert_every_allowlisted_type_roundtrips`; `insert_300_small_rows_spills_past_255_limit`; `insert_fills_page_then_appends`; `delete_flags_slot_keeps_bytes_and_free`; `tdef_row_count_tracks_inserts_and_deletes` (teeth: drop the +16 write → new `RowCountMismatch` refuses).
- Update on `p2_keyed`, `p2_textkey`, corpus testV2010 Table1 (C–I): `update_non_key_keeps_rowid_and_index_digest`; `update_grow_moves_row_behind_stub`; `update_moved_row_again_deletes_old_target`; `update_shrink_pads_in_place` (asserts the decoded value is exact and the span is unchanged); `delete_moved_row_flags_stub_and_target`; `update_growth_on_cohosted_indexed_table_passes_gate` (asserts the co-hosting).
- `rows_lists_moved_row_under_header_id`.
- `update_msys_access_storage_lv_passes_gate`: forward check for P7a (asserts the selection).
- One test per row of the Refusals table, `refuses_<guard>`.
- `ops_fault_at_every_write_step_restore_state`, including a 2nd op on dirty pages.
- `stale_or_duplicate_rowid_refused`.
- Done-check: `cargo test -p jetdb --features write edit_ refuses_ update_ insert_ delete_`.

**B8 (M): CLI `edit`.** Depends on B6, B0. Files: `jetdb-cli/src/edit.rs`, `main.rs` (dispatch + `From<WriteError>`, `#[cfg(feature="write")]`), `tests/cli_edit.rs` (`#![cfg(feature="write")]`, `skip_if_missing!`).
- `edit_insert_then_export_shows_row`; `edit_update_where_matches_export_text` (export → `--where` round trip); `edit_delete_expect_mismatch_writes_nothing` (exit 1, OUT absent); `edit_dry_run_writes_nothing_and_runs_gate`; `edit_refuses_existing_out_without_force`; `edit_force_onto_input_is_dest_is_source`; `edit_null_token_and_empty_string`; `edit_refuses_system_table`; `edit_refusal_message_names_guard`; `edit_usage_errors` (no `=`, `--expect 0`, missing `--set`, missing `--where` → exit 2/1, nothing written); `edit_unknown_and_duplicate_column`; `edit_where_null_token_matches_null_not_empty`; `edit_dry_run_on_insert`.
- Done-check: `cargo test -p jetdb-cli --features write edit` + golden both ways.

**B9 (M, VM): VM verify.** Depends on B8.
- `#[ignore] emit_p2_vm_outputs` → `target/vm-p2/` through `save()`:
  - `jet4-insert.mdb`, `ace14-insert.accdb`: `p2_types` all types; memo and OLE inline/single/multi-page; 300 small rows; deletes of ours and of seed rows;
  - `ace12-insert.accdb` (delTestV2007), plus one growth update that moves a row behind a stub on the same table (ACE12 move coverage, F13);
  - insert into `p2_empty` in both insert files;
  - `jet4-update.mdb`, `ace14-update.accdb`: p2_keyed + p2_textkey growth moves, a re-move, a shrink, a delete of a moved row, Table1 non-key updates;
  - `*-grow.*`: one 2.5 MB OLE insert → multi-page chain + global-map growth;
  - one ACE14 update produced by the `jetdb edit` binary;
  - `<file>.values.tsv`: `value|count|absent|seek`, table, key column, key, column, type, expected (big LVAL as `sha256:`);
  - `sha256.txt`.
- `verify.ps1` gains: typed values check (Text/Memo exact, Binary/OLE by SHA256); **DAO Seek through every index** for each updated or moved key → same row; values check before mutation and after CompactDatabase; **Access-side update and delete of a row jetdb moved**, on top of existing Mutate + p1_probe.
- `examples/fsck` on the mutated files: 0 Errors.
- Report: `docs/vm-runs/<date>-p2-verify.md`.

**B10 (S): docs and qa-gate.** Depends on B9.
- `docs/cli.md` / `.ja.md`: `### edit` after `### macro`.
- `crates/jetdb/src/lib_doc.md` == `docs/lib.md` (sync test `lib.rs:98`), `docs/lib.ja.md`: write API.
- Format notes: fixed Bool 0 bytes; col_count = tdef+41; stub form + Access keeps old length; delete of moved rows; LVAL thresholds + page header; free-map removal; global growth implemented.
- Phase log in `docs/write-plan.md`.
- Run qa-gate.

## DAG
```
B-1 → B0 ─┬─ B2 ──────────────────────┐
          ├─ B3 → B4 ──┐               │
          ├─ B7 ───────┴─ B5 ──────────┤
B-1 → B1 (VM) ─────────────────────────┴─ B6 → B8 → B9 (VM) → B10
```
B2 touches only fsck files. B6 is the only bead touching `edit.rs` and the session's public API.

## Obligation + failure matrix
| Slice | Must check | Can go wrong | Failure signs | Blocks | Review | inspected |
|---|---|---|---|---|---|---|
| gate (fsck.rs:1164-1220) | index rule fail-closed; non-index rule unchanged | admits a key change; rejects legit updates | B2 teeth; gate refusals in B6 | save | codex terra (code) | y |
| index checks (fsck/indexes.rs:99-320, 423-451) | every index finding gets `index`; digest over header slots | finding without `index` stays table-scoped; digest order unstable under moves | B2 tests | B2 | review | y |
| rows (rows.rs:56-215) | `raw_row`/`to_bytes` byte inverse; `set` touches only its bytes; Bool 0 bytes; col_count +41 | misaligned fixed area; lost non-column bytes; eod/pad | `raw_row_roundtrip_is_byte_identical`, `set_changes_only_its_bytes` | B3 | review | y |
| read path (data.rs:416-452, 475-540) | `row_values_of` split keeps behavior | 0j drift | golden both ways | B3 | review | y |
| encoders (data.rs:913-956, money.rs:7-41, data.rs:1324, timestamp.rs:29-62) | byte-exact inverses | sign/endianness; pre-1899 dates | B4 corpus test; VM values | B4 | review | y |
| data pages (pages.rs:60-111) | free formula, 255 limit, slot order | overlapping rows; u8 overflow | fsck `DataPageFreeSpace`/`RowOffsetInvalid` | B5 | review | y |
| LVAL (lval.rs, Jackcess writeLongValue) | thresholds, column maps, LVAL tag | chain length off by 4; wrong map | `LvalLength`/`LvalPageNotInMap` | B5 | review | partial |
| maps (umap.rs:115-251, session.rs:324-431) | remove; global growth | page-1 repack breaks row 1 | fsck; VM grow file | B5, B7 | review | y |
| guards (prop.rs:15-104, catalog.rs:14-42, table.rs:146-176) | every refusal detected from parsed data | missed property → semantic divergence | refuses_* tests; VM Access mutation | B6 | review | y |
| relationships | FK ⇒ real index | non-key update violates RI | `relationship_columns_are_real_indexed` corpus test (B6, run first) | B6 | review | n → test |
| CLI (main.rs:46-160, export.rs, csv.rs:195-246) | where/set text form; null token; expect default | wrong rows matched | cli_edit tests | B8 | review | y |
| CI / golden (golden-0j.sh:56-75, quality-check.sh:221-235) | CLI feature in both legs | `edit` never compiled in CI | grep; CI log | B0 | — | y |
| VM (verify.ps1) | Seek through indexes, values, Access edits a moved row | Access repairs; index → stub link broken | report FAIL | B9 | — | partial |
| fixtures | scrubbed; outside testdata | privacy leak; golden drift | strings check | B1 | review | n (new) |
| money / UI | N/A: no money path, no UI | — | — | — | — | — |

## Invariant → guard map
| Invariant | Test | Prod runtime guard |
|---|---|---|
| I1–I3 | P1 suite stays green | P1 guards unchanged |
| I4 read unchanged | golden-0j both ways (CLI `--features write`); `cargo test -p jetdb` | `row_values_of` split behavior-preserving; `plain_value` visibility only |
| I5 Access | B9 report (values, Seek, Access edit of a moved row, compact) | cohort allowlist |
| L3 RowId stable | `update_grow_moves_row_behind_stub`, `rows_lists_moved_row_under_header_id`, `insert_after_delete_appends_new_slot` | move never touches header slot number; slots never reused |
| L4 index safety | B2 teeth | gate index rule + digest; session refuses setting indexed columns |
| L5 insert/delete only on unindexed tables | `refuses_indexed_insert`, digest teeth | session guard; gate digest (ptr set) |
| L6 raw splice / decode = given | `raw_row_roundtrip_is_byte_identical`, `set_changes_only_its_bytes`, B4 corpus tests; B6 round trips | output fsck decodes every row strictly |
| L7 row count | `tdef_row_count_tracks_*` | gate refuses a new `RowCountMismatch` |

## Pre-mortem
1. **Reassembly alters untouched bytes** → legit updates refuse or keys change. Guard: B3 raw-bytes identity over corpus; gate digest.
2. **Bool byte wrong** shifts rows. Guard: B3 census test on 75 Bool-highest rows; VM values.
3. **Grown row overwrites header without stub** → index entries break. Guard: `IndexRowPointer` on output; VM Seek.
4. **Re-moved row leaves old target 0x8000.** Guard: `TargetWithoutStub` Error; dedicated test.
5. **Delete of moved row leaves target live.** Guard: same fsck check; dedicated test.
6. **256th row on a page** overflows u8 pg_row. Guard: `add_row` limit + 300-row test.
7. **LVAL chain off by 4**, or LVAL written into the table's owned map. Guard: `lval::check`; owner roles.
8. **Stale `Pages` cache** inside one op → lost update. Guard: writers read via `reader.read_page_copy` only; multi-id update on one page test.
9. **Page-1 repack corrupts row 1.** Guard: `global_map_grows_like_access` asserts row 1 bytes; fsck roles; VM grow file.
10. **Free map keeps full pages / loses pages with space.** Guard: direct bit assert; Jackcess parity; Access mutation on same table in B9.
11. **Missed guard** (Required, DefaultValue, ValidationRule, macros) writes rows Access would reject. Guard: `refuses_*` per row; unparseable LvProp refuses.
12. **CLI `--where` matches too many rows.** Guard: expect default 1; dry-run.
13. **CLI overwrites its input.** Guard: `DestIsSource`; no replace without `--force`.
14. **Fixture leaks VM identity.** Guard: B1 strings check.
15. **Index digest misses a key change in a moved row.** Guard: digest resolves stubs via `entry_target`; B2 teeth on moved row (B6).
16. **Access rejects a long stub with zero tail.** Guard: VM update of moved row + compact; tail switchable to Access form.
17. **Fault mid multi-page LVAL write** leaves appended pages. Guard: staged scope; fault test every step.
18. **Gate admits an index finding whose index a future phase rebuilt.** Guard: scope pages include the tree → any index write refuses. P3a revisits.

## Open questions (defaults)
1. Literal DefaultValue evaluation: **refuse** an omitted defaulted column (testV2010 Table1 C has `DefaultValue "0"`; CLI user passes it explicitly). Lift by evaluating numeric and quoted-string literals.
2. Mark orphaned LVAL rows deleted: **no** (Jackcess); Compact reclaims.
3. Bool-only tables (unexplained 2-byte fixed area, 2 corpus rows): **refuse insert**.
4. Hidden and system tables: refused at CLI, allowed in library for non-key updates (P7a).
5. CLI feature default: **off**.
6. Index findings with counts in detail, once P3a inserts into indexed tables: P3a normalizes the fingerprint or rebuilds the index.
7. Calculated-column tables: updates **refused** (cache staleness), even for unused columns.

## Roadmap P2 items moved or dropped
- **Generation and `TableHandle`:** dropped; `RowId` re-validated per call, slots never reused.
- **Encoders "next to their decoders in data.rs":** moved to `write/encode.rs` (small upstream rebase surface); B4 corpus round trip pins encode to decode.
- **"Refuse tables in enforced relationships":** narrowed; non-key updates allowed (RI columns always indexed); insert/delete refused by index rule.
- **Added:** global-map growth (P1 open question 1), CLI slice, VM-built fixtures.

## Sizes (fleet focused clock)
12 beads: S×3 (B-1, B0, B10), M×8 (B1+VM, B2, B3, B4, B5, B7, B8, B9+VM), L×1 (B6). ~4–6 focused fleet-days + two VM runs (B1, B9); medium confidence.

## Verification (last step: qa-gate)
- **Every bead:** `cargo test -p jetdb --features write`; `cargo test -p jetdb`; `cargo test -p jetdb-cli --features write`; clippy `-D warnings` with and without features; `scripts/quality-check.sh`.
- **golden-0j both ways:**
  - `cargo build --release -p jetdb-cli && bash scripts/golden-0j.sh target/release/jetdb target/g0 && bash scripts/golden-0j.sh --check target/g0`
  - `cargo build --release -p jetdb-cli --features write && bash scripts/golden-0j.sh target/release/jetdb target/g1 && bash scripts/golden-0j.sh --check target/g1`
- **Code review:** codex terra review on the branch diff before B9.
- **qa-gate (run and observe):**
  1. B9 outputs, through `save()` and the `jetdb edit` binary.
  2. `examples/fsck` on them: 0 Errors, gate passes.
  3. `scripts/vm/vmrun.sh scripts/vm/verify.ps1` for Jet4 + ACE14 (+ ACE12 insert): DAO open, per-row values, Seek through every index, Access-side update and delete of a jetdb-moved row, Mutate + p1_probe, CompactDatabase, values and counts again.
  4. `examples/fsck` on the mutated files: 0 Errors.
  5. sha-bound report in `docs/vm-runs/`.
  - UI / visual steps: N/A (CLI and library).
- quality-check green.

## Review verdict
- **verdict: CONDITIONAL — reframe gate found 0 P0, 2 narrow P1s; both folded into v6, not re-gated.** User decides at ExitPlanMode (approve = override with these folds as known risk; or Simplify scope: drop updates from P2).
- gated-by: fresh `claude-run --role review` Sonnet runs, no history (R2, R3, reframe gate R4).
- contract-version: 6. date: 2026-12-10. comprehension-probe: 1 gap fixed (Glossary: "touched"). open P2 backlog: none (all R1 P2s folded).
- **R4 reframe gate (fresh Sonnet, v5):** 0 P0, 2 P1: F1 `raw_row` panics on `off[0] < 2` (crack does not check it) → explicit Defect + 2 tests; F2 `insert_layout_matches_access_rows` selection ambiguous for longer heads → exclusion rule `head.len()` == computed, counted and floored. Neither is the omitted-rule class: the positional claims all held against `rows.rs`/`data.rs`. Trend 7 → 2 → 3 → 2 P1, findings narrowing from layout rules to one bounds check and one test selection.
- **Root cause of review non-convergence (census of 12 P1s):** input-domain class (5, R1 only, closed); invariant-without-test class (2, R2 only, closed); **row-byte-layout class (5: R1-F3, R1-F4, R3-F1/F2/F3), the only one still producing.** Mechanism: the writer was a second, column-keyed model in prose (`Layout`/`RawCell`/`assemble`), while the reader `crack` (`rows.rs:56-115`) is positional and column-agnostic; every rule the prose omitted (is_fixed placement, var-table rule, Bool overlap, non-column bytes, eod vs pad) surfaced as a finding, and the B3 oracle (decoded values + a byte-identity floor) could not catch any of them. **Chokepoint fix (v5):** one model `RawRow` = `crack`'s positional parts; `to_bytes` its exact inverse; `set` the only column-aware writer; oracle = byte identity on 100% of corpus rows + `set_changes_only_its_bytes`; short rows refuse. The five findings become properties of the model or failures of the oracle.
- **R3 (fresh Sonnet, v3):** 0 P0, 3 P1, all row-encoder precision: F1 Boolean overlap exemption; F2 splice must keep non-column bytes (deleted columns, fixed gaps, Bool-only area); F3 `eod` before pad. All folded into v4 with tests (`bool_sharing_offset_with_long_is_not_an_overlap`, `splice_keeps_non_column_bytes`, `assemble_pad_keeps_eod_before_pad`).
- Trend: R1 7 P1 → R2 2 P1 → R3 3 P1; each round a finer class, no relitigation, no stuck tension.
- **R2 (fresh Sonnet, v2):** 0 P0, 2 P1: F1 no test for "slots never reused" → `insert_after_delete_appends_new_slot`; F2 delete on complex-column tables + unverified RI premise → refuse delete on complex tables + `relationship_columns_are_real_indexed` corpus test. Both folded into v3.
- **R1 (2026-12-10, high-stakes arm, all `claude-run --role review`, sandboxed, read-only):**
  - Opus generic: 0 P0, 3 P1 (F1 leading U+FEFF; F2 RowId validity; F3 cells by `is_fixed`), 13 P2 (F4–F16).
  - Sonnet Feasibility: PASS; warnings: `read_lval_data` private, `file.rs` dead_code expects, U+FEFF (= F1).
  - Sonnet Completeness: FAIL, 4 blocking: CLI input validation; insert into empty table / zero free map; `write/tests.rs` literals; NULL vs "" in `--where`.
  - Sonnet Scope & Alignment: PASS.
  - Comprehension probe: paraphrase matched; 1 misreading that matters ("touched" read as bytes-differ) → Glossary added; other guesses answered inline (Bool-only update/delete, deleted columns, LVAL on update, hyperlink, float `--where`, stub tail, dry-run, DAG order).
  - Adjudication: all accepted, none rejected (citations checked by the reviewers against code). P1s and every P2 folded into v2 except F9 (documented as save-time refusal instead of an extended pre-check) and F14's walker sharing (made "reuse if it fits").
