---
contract-version: 2
parent: docs/write-plan.md (phase P1)
---
# Phase P1 — overlay, snapshot, append-only allocator, usage-map writers, save protocol

## Context
The PC phase finished on 2026-12-09 (`9728f70` on `feat/write`): the strict fsck and `gate` exist, with 0 Errors on 103 corpus files. The roadmap (docs/write-plan.md v4, approved) says P1 comes next and gets its own plan and plan-review before any code. P1 is the first phase that changes bytes. It adds:
- a write session working on a private in-memory copy of the source;
- page writes through an undo-logged overlay in `PageReader`;
- a page allocator with usage-map writers;
- a save path that emits only bytes that pass fsck and the gate.

P1 adds no row, schema or index writes; those are P2 and later. Its only end-to-end driver is "append one empty data page to a table", which is what P2's inserts will call. The output is proven by fsck plus MS Access 2010 on the VM.

Execution: work in the `/Users/mikhail/Documents/code/jetdb-write` worktree on `feat/write`. Each bead goes to a Sonnet subagent whose brief carries runnable checks; I review every result and commit it per bead. The first step after approval copies this plan to `docs/write-plan-p1.md` in the repo, with the review verdict included, and commits it.

## Review contract
- **Goal:** a `WriteSession` that:
  - holds a private in-memory snapshot of the source;
  - takes page writes through an undo-logged overlay in `PageReader`;
  - can give a table a new empty data page. That updates its owned and free-space maps, promotes an inline map to a reference map when needed, and updates the global map;
  - saves only bytes that pass strict fsck and the gate.
- **Invariants (parent 1–5):**
  - I1: the source is never modified, and edits to it after open cannot reach the output.
  - I2: a refusal is a typed error, and a failed staged call leaves the session byte-for-byte as it was before the call.
  - I3: the exact bytes that get emitted pass fsck and the gate before byte 1 is written.
  - I4: read behavior is unchanged (golden-0j green with and without `write`).
  - I5: Access 2010 opens P1 outputs and can mutate them (VM).
- **P1-local invariants:**
  - L1: every page in `[src_pages, page_count)` lives in the overlay.
  - L2: `page_buf` (the 1-page cache) only ever holds snapshot bytes.
- **Non-goals:**
  - `free_page` (moved to P3a, its first caller).
  - Reusing free pages.
  - Growing or promoting the global map.
  - The generation counter and `TableHandle` (moved to P2, their first consumer).
  - Write support in jetdb-wasm (P8).
  - Re-hashing the snapshot at save (it is in-process memory that no other actor can write).
- **Decisions:**
  - The snapshot is an owned `Vec<u8>` behind `Cursor`. Ceiling (`ponytail:`): RAM is about 2–3× the file size at save, and files are at most 2 GiB (`MAX_PAGES`, fsck.rs:157).
  - The allocator only appends, as Jackcess does (`PageChannel.allocateNewPage` never reuses pages).
  - Save runs fsck on the serialized `Vec` itself, not on the overlay view. This is stronger than roadmap step (c) and closes the gap between gate and serialize.
  - The path API exists only under `cfg(any(unix, windows))`. WASI and the browser get `from_bytes` and `save_to`.
  - The cohort allowlist is Jet4, ACE12 and ACE14, the cohorts Access 2010 proved at P0V.
- **Open / challenge:**
  - global-map growth (Semantics 2);
  - the leak gate rule (Gate);
  - how coarsely the gate taints objects (Open question 3).
- **Blast radius:**
  - `file.rs`: `PageReader` gets overlay fields under cfg, plus changes to `read_page`, `page_count` and `file_size`, and a new `mask_header`.
  - `write/`: `mod.rs`, `session.rs` (new), `caps.rs` (new), `umap.rs` (additive), and the `gate` rule in `fsck.rs`.
  - `examples/fsck.rs` (new, `required-features = ["write"]`).
  - CI: `ci.yml` and `quality-check.sh`.
  - VM: `scripts/vm/verify.ps1` (new).
  - Docs: format notes and the phase log.
- **Actor census:** the session is the only writer of the overlay and the output.
  - Access or a sync tool may write the source during the copy (detected) or after open (isolated by the snapshot).
  - Access holding the dest open is caught by the lock-file refusal. On Windows it also shows up as a sharing violation, surfaced as `Io`.
- **Cohorts:** `caps::cohort(JetVersion)` returns Ok for Jet4, ACE12 and ACE14, and `Unsupported` for Jet3, ACE15, ACE16 and ACE17.
- **Conserved resource:** pages.
  - An appended page is either Data(t), in t's owned map and in its free map when that pointer is non-zero, or MapPage(t), type 0x05.
  - Its global bit is cleared.
  - fsck's page partition enforces this.
- **Destructive actions:** publishing the output is the only one.
  - Without `overwrite`, publish uses `hard_link`, which fails if the dest exists, so nothing is ever replaced.
  - `overwrite=true` uses `rename`. It is refused when the dest is an alias of the source.
  - The temp file is created with `create_new` and removed on every error path.

## API sketch
```rust
// file.rs, all #[cfg(feature = "write")]
#[derive(Default)] pub(crate) struct Overlay {
    pages: HashMap<u32, Vec<u8>>,          // decrypted; page 0 in header-decrypted form
    appended: u32, depth: u32,             // depth>0 = staging scope open
    undo: Vec<(u32, Option<Vec<u8>>)>, undo_seen: HashSet<u32>, undo_appended: u32,
    #[cfg(test)] fail_after: Option<u32>,  // fault injection
}
// PageReader { ..., #[cfg(feature="write")] overlay: Overlay }
pub fn read_page(&mut self, page: u32) -> Result<&[u8], FileError> {
    #[cfg(feature = "write")]
    if self.overlay.pages.contains_key(&page) { return Ok(&self.overlay.pages[&page]); } // BEFORE the page-0 short-circuit
    if page == 0 { ... }                    // unchanged; then cache; source bound = src page count
}
pub fn page_count(&self) -> u32           // src_pages + overlay.appended
pub(crate) fn file_size(&self) -> u64     // src size + appended*4096 (fsck's size check uses this)
pub(crate) fn begin(&mut self); fn commit(&mut self); fn rollback(&mut self);   // nested begin joins outer
pub(crate) fn write_page(&mut self, page: u32, bytes: Vec<u8>) -> Result<(), FileError>; // undo on first touch
pub(crate) fn append_page(&mut self, bytes: Vec<u8>) -> Result<u32, FileError>;           // refuses > MAX_PAGES
pub(crate) fn dirty_pages(&self) -> BTreeSet<u32>;   // == touched (appended included by L1)
pub(crate) fn in_scope(&self) -> bool;
pub(crate) fn is_plain(&self) -> bool;               // db_key == 0 && encryption.is_none()
pub(crate) fn mask_header(page0: &mut [u8], v: JetVersion)  // = decrypt_header (RC4 symmetric), file.rs:190
#[cfg(test)] pub(crate) fn raw_overlay_insert(&mut self, page: u32, bytes: Vec<u8>); // bypass test only

// write/mod.rs
#[derive(Debug)] #[non_exhaustive] pub enum WriteError {
    File(FileError), Io(std::io::Error), Unsupported(String), SourceChanged,
    Locked(PathBuf), DestIsSource, DestExists, Refused(Vec<Finding>) }   // + Display, Error, From

// write/session.rs
pub struct WriteSession { reader: PageReader, source: Option<SourceId>, source_report: FsckReport }
impl WriteSession {
    #[cfg(any(unix, windows))] pub fn open(path: impl AsRef<Path>) -> Result<Self, WriteError>;
    pub fn from_bytes(bytes: Vec<u8>) -> Result<Self, WriteError>;
    #[cfg(any(unix, windows))] pub fn save(&mut self, dest: impl AsRef<Path>, overwrite: bool) -> Result<(), WriteError>;
    pub fn save_to(&mut self, out: &mut impl Write) -> Result<(), WriteError>; // gate before byte 1; sink non-atomic (documented)
    pub(crate) fn staged<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T, WriteError>) -> Result<T, WriteError>;
    pub(crate) fn alloc_page(&mut self, content: Vec<u8>, maps: &[u32 /*pg_row*/]) -> Result<u32, WriteError>; // staged
    pub(crate) fn append_empty_data_page(&mut self, table: &str) -> Result<u32, WriteError>; // P1 driver; P2 reuses
}
fn snapshot(r: &mut (impl Read + Seek)) -> Result<Vec<u8>, WriteError>; // read+sha256, seek 0, re-hash same handle, compare
pub(crate) fn serialize(reader: &mut PageReader) -> Result<Vec<u8>, WriteError>; // refuses !is_plain; page 0 via mask_header
// write/umap.rs (pure, next to the decoder)
pub(super) fn inline_set(row: &mut [u8], page: u32, on: bool) -> bool;          // false = out of range
pub(super) fn promote_to_reference(row: &mut [u8], pages: &BTreeSet<u32>) -> Result<(), WriteError>; // same row length
// write/caps.rs
pub(crate) enum Cohort { Jet4, Ace12, Ace14 }
pub(crate) fn cohort(v: JetVersion) -> Result<Cohort, WriteError>;
```
- **open:**
  1. Refuse if a sibling lock file exists: `.ldb` for .mdb, `.laccdb` for .accdb.
  2. `File::open` and read the metadata as m1. Refuse before allocating if the size is over `MAX_PAGES*4096`.
  3. Require `metadata.is_file()`, which refuses a FIFO or a device. Take `snapshot(&mut file)`: it reads through `.take(MAX_PAGES*4096 + 1)`, refuses anything longer, and hashes exactly the bytes that went into the Vec (Sonnet P1-8). Then read the metadata again as m2. A hash, length or mtime mismatch gives `SourceChanged`.
  4. Drop the handle, so no handle lingers on Windows.
  5. Record `SourceId`: the canonical path and, on unix, `(dev, ino)` from `MetadataExt`.
  6. Continue as `from_bytes`.
- **from_bytes:**
  1. `PageReader::open_reader(Cursor::new(bytes))`. `PasswordRequired` maps to `Unsupported("Office encryption")`.
  2. Refuse Jet3, then `db_key != 0`, then any cohort `caps::cohort` rejects.
  3. Run fsck, then `gate(&src, &src, &∅)`. If either fails (`!save_eligible`, any Error, or an object-less finding the gate never admits, such as a future `UnknownPageType`), refuse with `Refused`, because no save from this source could ever pass (Sonnet P1-9).
  4. Store the report as `source_report`.
- **save_to:**
  1. Refuse if a staging scope is open.
  2. `bytes = serialize()`.
  3. `out_report = fsck(open_reader(Cursor(bytes.clone())))`.
  4. `gate(&out_report, &source_report, &reader.dirty_pages())`.
  5. `out.write_all(&bytes)`.
- **save:**
  1. With `overwrite`, refuse `DestIsSource` when the dest is the source. On unix that means a matching `(dev, ino)`. Otherwise compare the canonical dest, or `canonical(parent)/name` if the dest does not exist yet, with the source. If this check cannot run, refuse (fail-closed).
  2. Refuse if the dest's lock file exists.
  3. Run the save_to steps 1–4: serialize, fsck and gate.
  4. Create a sibling temp file `.{name}.{i}.jetdb-tmp` with `create_new` (i in 0..100). On unix, open it with mode = the source's permission bits (`OpenOptionsExt::mode`), or with the existing dest's bits when overwriting, so the output is never more permissive than its input (Sonnet P0-1). Write it, then `sync_all`. A panic between create and publish can leave the temp file behind (`ponytail:` no Drop guard; add one if that is ever seen).
  5. Publish:
     - with `overwrite`, `rename`;
     - otherwise `hard_link(tmp, dest)`, where `AlreadyExists` gives `DestExists`, then `remove_file(tmp)`.
  6. On unix, fsync the parent directory.
  7. Any error after step 4 removes the temp file.
  8. Without `overwrite` the alias check is not needed: `hard_link` fails on any existing name, including a symlink or hardlink to the source.

## Semantics decisions (evidence)
1. **Appended data page** is `[0x01, 0x01, free=4082 u16, tdef u32, 0u32, rows=0 u16, zeros…]`.
   - It goes into the owned map (+55), and into the free-space map (+59) when that pointer is non-zero.
   - Source: Jackcess `TableImpl.newDataPage` (TableImpl.java:2789-2803) and its `_ownedPages`/`_freeSpacePages.addPageNumber` calls. fsck computes free space = 4096−14 for 0 rows.
2. **Global map** (page 1 row 0; a set bit means free).
   - The append takes page `n = page_count`.
   - If n is in range (`start ≤ n < start+8·len`), clear bit n. All 102 inline maps have every padding bit in `[pc, coverage)` set (probe, 2026-12-09), so this is required; otherwise fsck reports `OwnedPageFree`.
   - If n is out of range, return `Unsupported("global usage map growth")`, and the staged op rolls back.
   - Why refuse:
     - Jackcess treats out-of-range global pages as "on", which means **free** (`PageChannel.initialize`), and promotes the map on an out-of-range allocation.
     - The format note "beyond range = allocated" is unverified, because every corpus map covers its file. B6 corrects the note.
   - **Known ceiling:** Access sizes the row to the file, rounded up to 32 pages with a minimum of 512. Headroom is 1–28 pages on the 16 files with more than 512 pages; testIndexCodesV2007 has 1.
   - The VM run records how Access grows page 1.
   - A type-1 global map is already refused at open (`save_eligible=false`).
3. **Adding a page to an owner map** works for any map type, through its pg_row. The row is rewritten in place at the same length, so the host page's free space does not change.
   - Inline, page in range: set the bit.
   - Inline, page out of range: **always promote** (Sonnet P0-2, option b). The row becomes `[0x01, 0…]` at the same length, and the old pages plus n are re-added through the reference path below. This also covers an empty inline map.
     - P1 drops Jackcess's alternative of moving the start page (`moveToNewStartPage`). fsck does not check start alignment (umap.rs:60), and the VM would not prove that path.
     - Promotion is a layout Access itself produces for large tables, and the VM proves it.
     - Revisit when: P2's VM runs show promotion bloat (one extra 0x05 page per promoted map). Move-start then needs `start % 8 == 0` (all 128 non-zero corpus starts are multiples of 8), an fsck check and a VM variant.
   - Reference: slot `i = n / 32736`.
     - If `i ≥ (len−1)/4`, return `Unsupported`.
     - If the slot is 0, append a new `[0x05, 0x01, 0, 0, zeros]` page through `append_page` and clear only its global bit. That page goes into no owned map, so the recursion is one level deep.
     - Then set the bit at byte `4 + bit/8`.
   - Free-space maps can also be reference type (7 in the corpus) and use the same routine.
   - Order inside one staged scope: append the data page, clear its global bit, add it to the owned map (which may append a map page at n+1), then add it to the free map (which may append another map page).
4. **Owner fields:** a data page carries its tdef page. A 0x05 page has no owner. Page 1 keeps owner 1; only the bits of row 0 ever change.
5. **Page 1 row 1** is usage-map-shaped and referenced by no tdef. P1 leaves it untouched, as Jackcess does. The VM run records whether Access changes it.
6. **Serialization:** pages from 1 up are emitted raw. That is correct because `db_key==0` and Office encryption are refused at open, and `serialize` checks `is_plain()` again at runtime. Page 0 is the decrypted form with `mask_header` applied over `0x18..0x18+128`.
7. **Lock files:** `.ldb` or `.laccdb` with the same stem in the same directory. Checked for the source at open and for the dest at save. The error says that a stale lock file left by a crashed Access can be deleted.

## Gate rule for object-less inherited findings (decided)
An object-less finding passes only when all of these hold:
- `severity == Warning`;
- `kind == PageLeak`;
- it names a page p (`page == Some(p)`);
- the same full fingerprint is in the source report;
- `p ∉ touched`.

Why this is safe:
- `touched` is every overlay key, so any write to p refuses, even a byte-identical one.
- The allocator never writes below `src_pages` except to page 1, map-host rows and existing 0x05 pages of a map being edited. All of those are owned or hosted, never leaks.
- A leak's detail embeds its page type, so an untouched page reproduces the fingerprint exactly.

Why an allowlist and not "any object-less finding with a page": the broader rule would also admit an object-less `Page0Encrypted` and any future object-less kind.

**Owed bypass test** `save_refuses_raw_overlay_write_without_bookkeeping`:
- (a) calcFieldTestV2010: `raw_overlay_insert` a byte-identical copy of a `Table1` data page (that table has an inherited `RowCountMismatch`), skipping the undo and scope path. `save_to` must return `Refused` containing that finding.
- (b) testOleV2007: the same with its single leaked page.
- Teeth: both saves would pass if `touched` came from undo-log or allocator bookkeeping instead of overlay keys.

## Tasks (beads; each named test must fail without its code)
**B-1: plan into the repo (S).** Copy this plan, with its review verdict, to `docs/write-plan-p1.md` and commit it.

**B0: wire `--features write` (S).** No dependency.
- `quality-check.sh` gets:
  - test and clippy with the feature (`-D warnings`);
  - wasm32-wasip1 lib tests with the feature (if wasmtime is too slow, build plus the lib tests without the corpus test);
  - a wasm32-unknown-unknown build with the feature;
  - golden-0j capture plus `--check` for a CLI built without and with `jetdb/write`.
- `ci.yml` gets the same in the clippy, test (3-OS matrix), wasm-test and wasm-browser jobs. The msrv job gets `cargo check --features write`. A golden-0j job runs on ubuntu.
- The doc step (`RUSTDOCFLAGS=-D warnings cargo doc`) also runs with `--features write`.
- Update `docs/ci.md` and `docs/ci.ja.md` (AGENTS.md: EN+JA pairs) for the new steps (Sonnet P1-10).
- Done-check: quality-check shows the feature runs, and `grep -c features .github/workflows/ci.yml` ≥ 5.

**Rule for every bead's brief (Sonnet P1-4):** a `pub(crate)` item whose only caller is tests carries `#[cfg_attr(not(test), expect(dead_code))]` until its first non-test caller lands. `append_empty_data_page` keeps it until P2. B4 removes the existing one on `gate` (fsck.rs:1172), because once `save_to` calls it, `unfulfilled_lint_expectations` would fail clippy.

**B1: overlay, undo and serialize (M).** Depends on B0. Touches file.rs and session.rs (`serialize` only).
- Tests:
  - `overlay_read_after_write_skips_cache`
  - `overlay_serves_page0` (teeth: the order of the short-circuit)
  - `append_grows_page_count_and_file_size` (`read_page(n+1)` must give `PageOutOfRange`)
  - `rollback_restores_dirty_bytes_and_appended_count`
  - `nested_begin_joins_outer`
  - `serialize_every_page_through_overlay_is_byte_identical`: every plain Jet4/ACE corpus file, with a floor per cohort
  - `serialize_emits_overlay_mutation_at_exact_offset`: flip one byte on page 0 (outside the masked header) and one on page k in the overlay. The output must differ from the source at exactly those two offsets. This is what gives the identity test teeth (Sonnet P1-6).
  - `serialize_reencrypts_page0_header`
  - The auto-trait test (file.rs:949) must still compile.
- Done-check: `cargo test -p jetdb --features write overlay serialize` and `cargo test -p jetdb`.

**B2: session open, snapshot, refusals, caps (M).** Depends on B1. Touches session.rs, caps.rs and mod.rs.
- Tests:
  - `open_refuses_jet3`
  - `open_refuses_office_encryption` (db2007-enc.accdb)
  - `open_refuses_db_key`: synthetic. Without the explicit check this returns `Refused`, not `Unsupported`.
  - `open_refuses_ace16_cohort` (bigIntTestV2016)
  - `open_rejects_unknown_version_byte`
  - `open_refuses_lock_file_ldb_and_laccdb`
  - `open_refuses_ref_global_map` (testRefGlobalV2000)
  - `snapshot_detects_change_between_passes`: a `Read+Seek` wrapper that flips a byte after the first EOF; runs on wasm too
  - `session_isolates_source_edits_after_open`
  - `source_hash_unchanged_by_session`
- Done-check: `cargo test -p jetdb --features write session`.

**B3: allocator and usage-map writers (M).** Depends on B2. Touches umap.rs and session.rs.
- Pure tests:
  - `inline_set_in_range`
  - `inline_out_of_range_promotes` (also for an empty inline map)
  - `promote_keeps_row_length_and_pages`
  - `global_clear_in_range`
  - `global_out_of_range_refused`
- Integration tests, each followed by fsck and the gate:
  - `append_empty_data_page_clean`: one Jet4 and one ACE fixture. The table must have no inherited finding on any object that shares its map host page, and the test asserts that selection.
  - `append_promotes_owned_map`: controlPropertyTestV2000 plus one ACE candidate from propertyIdTestV2007, testIndexCodesV2010 or macroGeneratedTestV2010. Assert the map is inline before and reference after, at the same length, with the 0x05 page at n+1. If no clean co-hosted table exists, assert that output findings ⊆ source findings with no Error, and say so in the test.
  - `append_beyond_global_coverage_rolls_back`: testIndexCodesV2007. The first append succeeds, the second returns `Unsupported`, and the state equals the state after the first.
  - `alloc_fault_at_every_write_step_restores_state`: covers the promotion path.
  - `second_alloc_fault_restores_dirty_state`
  - `append_into_existing_reference_free_map` and `append_into_existing_reference_owned_map`: corpus files whose maps are already reference type (7 free, 3 owned). Cover both an existing 0x05 page and the slot-0 branch that allocates a new 0x05 page. Each is checked by fsck, the gate, and fault injection after the pointer write and after the bitmap write, which must roll back byte-identically. (codex P1-2)
- `append_empty_data_page_clean` and the promote test assert directly that the new page's bit is set in the table's free-space map when the +59 pointer is non-zero, because fsck only checks free ⊆ owned (Sonnet P1-5).
- Teeth:
  - Drop the global clear and fsck reports `OwnedPageFree`.
  - Drop the free-map add and the direct bit assertion fails.
  - Drop the owner add and a new `PageLeak` makes the gate refuse.
- Done-check: `cargo test -p jetdb --features write alloc umap`.

**B4: gate rule and save protocol (M).** Depends on B2; the gate part can start right after B0. Touches fsck.rs (`gate` and its doc) and session.rs.
- Tests:
  - `gate_leak_passes_when_page_untouched`
  - `gate_leak_refused_when_page_touched`
  - `gate_objectless_non_leak_refused` (update the old test "object-less never passes")
  - the bypass test above
  - `untouched_save_is_byte_identical`: the floor includes the 6 savable leak files, asserted by name (testV2000, testV2003, controlPropertyTestV2007, calcFieldTestV2010, odbcLinkerTestV2007, testOleV2007). extDateTestV2019 is ACE17 and refused at open (Sonnet P1-3).
  - `save_preserves_source_mode` (unix): 0600 source → 0600 output; overwrite keeps the dest's mode
  - `save_output_report_matches_reopened_bytes`
  - `save_refuses_existing_dest`
  - `save_overwrite_replaces`
  - `save_refuses_dest_alias_of_source`: the same path, plus symlink and hardlink on unix only, all with overwrite
  - `save_refuses_dest_lock_file`
  - `save_failure_leaves_no_tmp_and_session_usable`: overwrite onto an existing directory fails after the temp file exists, on all three OSes
  - `save_refused_while_scope_open`
- Path tests are under `cfg(any(unix, windows))` and run on the 3-OS CI matrix.
- Done-check: `cargo test -p jetdb --features write gate save`.

**B5: VM verify (M).** Depends on B3 and B4. Needs the user to run `lean-ctx allow prlctl`.
- An `#[ignore]` test `emit_p1_vm_outputs` saves to `CARGO_MANIFEST_DIR/../../target/vm-p1/` (anchored, not cwd-relative), through `save()`:
  - `jet4-append.mdb`
  - `ace-append.accdb`
  - `jet4-promote.mdb`
  - `ace-promote.accdb`
  - `sha256.txt`
- A new `crates/jetdb/examples/fsck.rs` (the repo root has no `examples/`), declared in `crates/jetdb/Cargo.toml` as an explicit `[[example]] name = "fsck"` with `required-features = ["write"]`, so that a plain `cargo test` still builds (codex P1-1). It prints the findings, the lengths of page-1 rows 0 and 1, and the global coverage. It exits non-zero on any Error.
- A new minimal `scripts/vm/verify.ps1 -Dir`, following probe.ps1, does this for each file:
  1. Copy it to `C:\jetdb-vm\p1` and record `Get-FileHash`.
  2. Open it with DAO.DBEngine.120 and take per-table row counts.
  3. Mutate it:
     - The table P1 appended to: insert enough rows to fill the appended page and spill past it, then delete half. This uses DAO recordset AddNew/Delete with values built from the table's own field types; if that table can't take inserts (required fields, for instance), the test fixture picks a table that can (Sonnet P1-7).
     - Also `CREATE TABLE p1_probe` with 200 inserts of TEXT(255), forcing new pages and map growth, then delete 100.
  4. Copy the mutated file back.
  5. Run `CompactDatabase` last, reopen, and check that the counts are equal.
- On the Mac, run `examples/fsck` on the mutated files: 0 Errors.
- The report goes to `docs/vm-runs/<date>-p1-verify.md`: input and output sha256, commit sha, Access build, and page-1 row lengths before and after.

**B6: qa-gate and docs (S).** Depends on B5.
- Format notes:
  - correct the beyond-range semantics;
  - add the 32-page row sizing;
  - add page-1 row 1;
  - add inline maps with start ≠ 0;
  - add reference owned and free maps;
  - add the promotion threshold.
- Add a phase-log entry to docs/write-plan.md.
- Run qa-gate (see Verification below).

DAG: B-1 → B0 → B1 → B2 → B3 → B4 → B5 → B6. B3 and B4 both edit session.rs, so they run serially (Sonnet). B4's gate-rule part, in fsck.rs only, may run in parallel after B0 as its own lane.

## Obligation + failure matrix
| Slice | Must check | Can go wrong | Failure signs | Blocks | Review | inspected |
|---|---|---|---|---|---|---|
| overlay (file.rs:434-651) | overlay is checked before page 0 and the cache | stale cache, page-0 bypass | B1 tests, 0j | B1 | code review | y |
| page 0 / crypto (file.rs:161-205) | `mask_header` is symmetric; plain files only | plaintext output of an encrypted DB | round-trip test, db_key test | serialize guard | review | y |
| global map (fsck.rs:187, probe) | clear the bit in range, refuse beyond | page left free, so Access reuses it | `OwnedPageFree`, VM | B3 | review | y |
| owner maps (umap.rs, Jackcess UsageMap) | in range: set bit; out of range: promote (no move-start in P1) | half-done promotion, bits ≥ page_count | fsck `UsageMapInvalid` | staged scope | review | y |
| gate (fsck.rs:1176) | leak allowlist; touched = overlay keys | admits too much | gate unit tests + bypass test | save | codex | y |
| save / publish | no-replace, alias check, temp cleanup | source clobbered, partial dest | path tests, 3-OS CI | B4 | review | n (new code) |
| snapshot | 2-pass hash on one handle | snapshot with mixed content | wrapper test | open | review | n (new code) |
| CI (ci.yml, quality-check.sh) | the feature runs everywhere | feature code never built | grep, CI log | B0 | — | y |
| wasm (jetdb-wasm) | untouched in P1 | build breaks under the feature | wasm32 build step | B0 | — | n |
| VM (vmrun.sh, probe.ps1) | 32-bit PowerShell, ForceDisable | Access repairs the output | report FAIL | B5 | — | y |
| money / UI | N/A: no money path, no UI | — | — | — | — | — |

## Invariant → guard map
| Invariant | Test | Prod runtime guard |
|---|---|---|
| I1 source untouched and isolated | change-between-passes, edits-after-open, source-hash and alias tests | snapshot + 2-pass hash; lock-file refusal; alias refusal (overwrite); hard_link no-replace |
| I2 typed refusal + rollback | refusal tests; fault injection including a 2nd call | cohort and encryption checks at open; `staged` rollback; save refused while a scope is open |
| I3 fsck before byte 1 | bypass test; reopened-bytes test | fsck + gate on the serialized `Vec`; touched = overlay keys |
| I4 read behavior unchanged | 0j with and without the feature; `cargo test -p jetdb` | overlay fields and branch under `cfg(feature="write")` |
| I5 Access opens and mutates | verify.ps1 report | cohort allowlist = VM-proven cohorts |
| L1 / L2 | append and read tests | appended pages exist only through `append_page`; the cache is filled only from the source |

## Pre-mortem
1. **Stale 1-page cache:** the overlay is checked first, and the cache only holds snapshot bytes (L2).
2. **Page-0 short-circuit:** the overlay check sits above the `page == 0` branch, and a test covers it.
3. **Gap between gate and serialize (TOCTOU):** fsck runs on the exact `Vec` that gets emitted, and `&mut self` rules out interleaving.
4. **Undo misses allocator state:** the allocator is stateless; the free set is derived from page 1 through the overlay. Undo covers page prior states plus the appended count, and the generation counter moves to P2.
4b. **Output more permissive than the source:** the temp file is created with the source's mode (unix), and a test covers it.
5. **Half-applied promotion:** the whole of `alloc_page` runs in one scope, and fault injection hits every write.
6. **Page 1 changed but not in touched:** there is no separate list, because touched = overlay keys. Page 1 belongs to no object in `object_pages`.
7. **Reused page with stale bytes:** pages are never reused, and every allocation writes a full page.
8. **Appended page beyond global coverage:** refused and rolled back, tested on a file with 1 page of headroom.
9. **Windows rename:** `rename` is used only for overwrite. No-replace uses `hard_link`, which works on NTFS and gives `Io` on FAT/SMB (documented). A hardlink alias goes undetected on Windows; a `ponytail:` comment records this, and overwrite=false is safe.
10. **wasm break:** the path API is under cfg, and CI builds wasm32-unknown-unknown and tests wasip1 with the feature.
11. **Drift in feature-off builds:** everything is cfg'd, and 0j runs twice.
12. **Fixture tainted by a shared host page:** 120 of 2011 tables share a map host page, 90 of them with MSysObjects, which carries `IndexKeyUnchecked`. The tests assert their fixture selection.
13. **Access rejects the empty page:** the VM step catches it; the page matches Jackcess `newDataPage`.
14. **Panic inside a scope:** `depth > 0` makes save refuse.

## Open questions (defaults)
1. **Global-map growth:** P1 refuses; P2 implements Access-style growth once B5 has recorded how Access does it.
2. **ACE15 (2013):** refused (no corpus file, and not proven at P0V).
3. **P2 blocker:** the gate taints a whole object when any of its pages is touched. `IndexKeyUnchecked` sits on every table with a text key and on MSysObjects, so P2 writes to those tables will be refused. Default: the P2 plan decides on per-finding scoping.
4. **Free-space-map bit for an empty page:** yes, as Jackcess does; the VM run confirms.
5. **Save after the source changed:** allowed, since the snapshot isolates the output.

## Roadmap P1 items moved or dropped (one-line reasons)
- **Generation and handles:** moved to P2; nothing in P1 reads them.
- **Reusing free pages first:** dropped; Jackcess never reuses pages, and reuse adds the stale-page risk.
- **`free_page`:** moved to P3a, its first caller.
- **Re-hash at save:** dropped; the snapshot is in process memory.
- **Save inside a staging scope:** not needed until P3a, when the index rebuild mutates during save.
- **Added:** B0 (CI wiring) and B5's verify.ps1, which P0V owed.

## Sizes
8 beads (B-1…B6), M–L overall, about 1.5–2.5 focused fleet-days, plus the user's VM step in B5 (`lean-ctx allow prlctl`).

## Verification (last step: qa-gate)
- **Every bead:**
  - `cargo test -p jetdb --features write`
  - `cargo test -p jetdb`
  - clippy with and without the feature
  - `scripts/quality-check.sh`
- **qa-gate (run and observe):**
  1. Produce the B5 outputs through `save()`.
  2. Run `examples/fsck` on them: 0 Errors and the gate passes.
  3. Run `verify.ps1` on the VM for one Jet4 .mdb and one ACE12/14 .accdb, each in the append and promote variants: DAO open, counts, Access-side mutation, our fsck on the mutated files, CompactDatabase last.
  4. Write the sha-bound report to docs/vm-runs/.
  - UI and visual steps: N/A (library only).
- **golden-0j with and without the feature:** `cargo build --release -p jetdb-cli [--features jetdb/write] && bash scripts/golden-0j.sh target/release/jetdb target/golden-0j-now && bash scripts/golden-0j.sh --check target/golden-0j-now`.

## Review verdict
- **Verdict: NO-BLOCKERS** (2026-12-10, contract-version 2).
- **R1** (parallel, read-only):
  - codex gpt-5.6-terra high: NO-P0 with 2 P1s:
    - P1-1 `[[example]]` required-features;
    - P1-2 reference-map writer tests.
  - blind Sonnet: BLOCKERS, 2 P0s and 7 P1s:
    - P0-1 output file mode;
    - P0-2 move-start underspecified → dropped, always promote;
    - P1-3 6 savable leak files, not 7;
    - P1-4 dead_code expect;
    - P1-5 free-map bit teeth;
    - P1-6 overlay-mutation teeth;
    - P1-7 VM mutates the appended table;
    - P1-8 snapshot bound;
    - P1-9 `gate(src,src,∅)` at open;
    - P1-10 docs/ci EN+JA, doc step, example path, anchored output dir.
  - All folded into v2, each tagged inline.
- **R2:** fresh codex gpt-5.6-terra high on v2: "No new P0/P1 found. Folded fixes consistent with current checker/code." → NO-BLOCKERS.
- **Accepted residual risks:**
  - No Drop guard for the temp file (`ponytail:`).
  - A Windows hardlink alias goes undetected (safe with overwrite=false).
  - `hard_link` fails on FAT/SMB (documented).
  - Global-map growth is refused until P2.

## qa-gate evidence (2026-12-10)
- **Overall verdict: GREEN on unix/macOS for the library + Access 2010 oracle. Two items are UNVERIFIED, listed below.**
- **0r plan-review receipt:** `## Review verdict` above: NO-BLOCKERS, contract-version 2. Gated by codex terra (R1, R2) and a blind Sonnet review (R1).
- **0j behavior preservation:** `scripts/quality-check.sh` step 8 Golden PASS, without and with `write`. The manifest matches, so the intended-delta list is empty for read behavior (I4).
- **Live run (terminal state = Access opens, mutates and compacts jetdb's output; fsck stays clean):**
  - `emit_p1_vm_outputs` → 4 files through `save()`.
  - `verify.ps1` on Access 2010: RESULT PASS ×4. Mutated row counts are equal after CompactDatabase.
  - Rows land on the appended pages: 3, 40, 18 and 10.
  - `examples/fsck` on the mutated files: 0 Errors, 0 Warnings.
  - Report: `docs/vm-runs/2026-12-10-p1-verify.md`. After the savepoint fix (09ef5a1) the re-emitted outputs are byte-identical (SHA256 unchanged), so the evidence still holds at HEAD.
- **Unit and teeth:**
  - `cargo test -p jetdb --features write`: 1057 passed. `cargo test -p jetdb`: 928 passed.
  - clippy is clean with and without the feature (`-D warnings`).
  - The per-bead mutation teeth checks are recorded in each bead's report.
  - The savepoint test fails without the fix.
- **Code review:** codex terra on b151631..HEAD found 1 P2 (nested `staged` rollback), fixed in 09ef5a1.
- **Intended test delta:** `gate(&with_orphan, &with_orphan, &none).is_err()` was removed from `write/tests.rs`. The gate rule now admits untouched inherited leaks. It is replaced by `gate_leak_passes_when_page_untouched` and `gate_leak_refused_when_page_touched`.
- **Self-audit:** no new suppressions. The only `expect(dead_code)` left marks functions whose first non-test caller is P2. Prints exist only in the example and the ignored emit test.
- **N/A:** UI/visual judges (library, no UI); effect-authority census (the session is the only writer, a single process); fair-share (no allocator between cohorts); monitor mode (no deployed service).
- **UNVERIFIED:**
  - Windows path API (`save`, alias check, rename-onto-directory failure). Blocked: no Windows CI runner on the fork. Check: `cargo test -p jetdb --features write save_` on Windows.
  - wasip1 test execution. Blocked: wasmtime is not installed. Check: `cargo test --target wasm32-wasip1 -p jetdb --features write` with wasmtime as the runner.
