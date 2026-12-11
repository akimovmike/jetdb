# Phase P3a: numeric index keys, bulk index rebuild at save, AutoNumber, unique/PK enforcement (+ program DAG P3b..P8)

---
contract-version: 3
parent: docs/write-plan.md (phase P3a, plus the program DAG for P3b..P8)
---

## Context
P2 finished on 2026-12-10 (`docs/vm-runs/2026-12-10-p2-verify.md`, head `0eb004e`). It delivered `WriteSession::{table_def, rows, insert, update, delete}`, `jetdb edit`, the per-index gate scope with key digest, and the `RawRow` byte model. Today any table with an index is closed to inserts and deletes:
- `refuse_table` refuses insert and delete on any table with a real or logical index (`edit.rs:157-167`).
- `plan_update` refuses setting a column that is in any real index (`edit.rs:362-373`).
- `refuse_set` refuses every AutoNumber column (`edit.rs:244-249`).

Most real user tables have a PK. Until P3a, jetdb can only update non-key columns on them.

P3a opens insert, delete and key-column update on tables where **every** real index is keyed only by allowlisted fixed-size types: Byte, Int, Long, Currency, Single, Double, DateTime, Boolean, and GUID once B0 proves its encoding. It adds:
- **Index maintenance by bulk rebuild at save time.** Rebuilt pages exist only in the emitted bytes, never in the session.
- **Long AutoNumber assignment**, using the tdef counter.
- **Unique, PK and Required checks** at call time.

Still refused: text-keyed indexes (P3b), enforced relationships (P5), and the rest of the P2 refusal table.

Execution follows the P2 model: worktree `/Users/mikhail/Documents/code/jetdb-write`, branch `feat/write`, one Sonnet builder per bead, and the orchestrator reviews and commits each bead.

### Design evidence: planner census, 2026-12-11
Method: read-only one-off `python3 -I -c` scans of the raw pages of every `testdata/V20*/**/*.*db` with page size 4096. The scans counted every page of type 0x03/0x04 whose byte 1 is 0x01, freed ones included: 6 145 non-empty leaves, 79 nodes and 538 empty leaves. Tdef pages are type 0x02. B0 re-runs the index facts over **walked live trees only** as an executable test; numbers that change there win.

| # | Fact | Count | Consequence |
|---|---|---|---|
| E1 | Index page bytes 8..11 are 0 | 6 224 / 6 224 pages | write 0 |
| E2 | Leaf prefix count `pc` is never longer than `min(cp(first full entry, last full entry), shortest key len)`. It equals that value on 4 475 leaves, is 0 on 1 648, and is non-zero but shorter on 22 (all in `V2010/macroGeneratedTestV2010.accdb`, e.g. page 197: pc 1, cp 4) | 6 145 non-empty leaves | Access accepts any `pc` up to that bound. We write `pc = min(cp(first,last), shortest key len)`; B0 asserts only the upper bound, on leaves |
| E3 | Leaves whose prefix count is 0 although the keys share a prefix | 1 291, in every cohort (e.g. `testIndexCodes*`, `indexTest*`; 5-byte Long keys sharing 4 bytes) | Access accepts both forms. We write E2's form, which is also what Jackcess does (`IndexData` data-page writer computes the prefix from the first and last entries; from training, not verified) |
| E4 | Non-last leaves are packed: free bytes min 0, p10 1, **median 9**, p90 950, max 2 303 (n = 4 474). Last leaves: median free 3 517 | — | bulk-load packs each leaf until the next entry does not fit. Same look as Access's own trees |
| E5 | The leaf chain runs in ascending page order | 4 466 of 4 474 `next > page` | give leaves ascending page numbers in key order |
| E6 | A node's tail pointer names a **separate** rightmost child (79 / 79). That child has no node entry and is never empty | 79 / 79 | node entries = every child except the last. Each node entry = the last entry of its child + child page (matches `btree.rs:337-381`) |
| E7 | Level-1 nodes under a level-2 root are chained by prev/next. Roots have neither. Leaves have tail 0 and level 0 | 6 683 leaves; 10 level-2 roots; 29 of 69 level-1 nodes chained, the 40 unchained are single level-1 roots | write the prev/next chain on every non-root level |
| E8 | tdef +20 = **last assigned** Long AutoNumber: equal to the column max | 66 tables | next value = +20 + 1, never decremented |
| E8b | tdef +20 > column max (rows were deleted) | 4 tables | — |
| E8c | tdef +20 < column max | 0 tables | refuse if ever seen |
| E8d | Tables with no rows (not compared) | 36 | — |
| E9 | tdef per-index count blocks are **not maintained**: +0 equals the row count in 1 196 blocks and differs in 971; +4 > +0 in 945 | — | leave the count blocks untouched (Decision D9) |

Facts carried from earlier phases:
- An IGNORE_NULLS index skips exactly the rows whose key columns are **all** null (8 of 8 non-trivial corpus indexes, `docs/write-format-notes.md` §PC-2).
- Unique indexes **may** repeat all-null keys. The only evidence is `TableUnique1_temp`/`TableUnique2_temp` (`docs/write-format-notes.md:140`). Their `_temp` names suggest Jackcess made them, and Jackcess skips the null check. The writer therefore does **not** rely on this until B1's VM probe shows that Access allows it (Semantics 9). The checker keeps accepting such repeats in existing files.
- No key column ever reaches a prefix ambiguity: each column group is self-delimiting through its flag byte (`keys.rs:77-119`). So no key is a proper prefix of another key of the same index, and byte order of `key‖ptr BE` equals `(key, ptr)` tuple order (`btree.rs:43-45`).

## Glossary
- **Real / logical index:** a real index is the B-tree and its tdef section (`RawRealIdx`, `tdef_raw.rs:34-41`). A logical index is the named index Access shows (PK, unique, FK). It points at a real index, and several logical indexes may share one real index.
- **Keyable table:** a table where every real index satisfies the allowlist in Semantics 1.
- **Key-dirty index:** at save time, its digest over the overlay differs from the source digest. The digest covers row pointers and raw key bytes (`index_digests`, `fsck/indexes.rs:115-172`).
- **Rebuild:** writing a key-dirty index's whole tree from the table's live rows, inside the save scope.
- **Save scope:** the staging scope `checked_output` opens around rebuild + serialize + fsck + gate. It is **always rolled back**.
- Earlier terms keep their P2 meaning: gate, touched, finding, fingerprint, inherited, header slot, golden-0j (see `docs/write-plan-p2.md` Glossary).

## Review contract
- **Goal:** insert, delete and key-column update on keyable tables, plus Long AutoNumber assignment and unique/PK/Required enforcement. Outputs must:
  - pass strict fsck and a gate that fully re-verifies every rebuilt index;
  - open in Access 2010 without repair for Jet4, ACE12 and ACE14;
  - Seek every key, scan each index in the same order as a sorted table scan, and assign the next AutoNumber as our counter + 1;
  - accept Access-side insert/delete on the same tables and survive Compact.
- **Invariants (parent):**
  - I1: the source is never modified.
  - I2: a refusal is a typed error, and the session stays byte-identical after a failed call **or a save of any outcome**.
  - I3: fsck and the gate run on the emitted bytes before byte 1.
  - I4: golden-0j is unchanged with and without `write` (CLI too).
  - I5: Access opens and mutates the outputs.
- **P3a-local invariants:**
  - **K1, index == rows:** every real index of every table in the output holds exactly the entries computed from that table's live rows. The entry is the encoded key + header-slot pointer, sorted, minus all-null rows when IGNORE_NULLS is set. Checked by fsck key compare + cardinality on the output.
  - **K2, a rebuilt index is fully verified:** for every rebuilt `(table, i)`:
    - no output finding with that index passes the gate, inherited or not;
    - the output `IndexScope.checked == true`: every entry was key-compared against its row, and the cardinality was proven exactly, or the index was verified empty;
    - otherwise the save refuses.
  - **K3, no stale index ships:** at save, every index of a table with a touched owned page whose digest changed is either rebuilt (keyable) or the save refuses with a typed error naming it.
  - **K4, uniqueness is checked before writing:** a unique or PK index never gets two equal keys from a jetdb call. The check runs before staging, so nothing is written.
    - Keys with null columns count as equal, both all-null and partially null (fail-closed, D6).
    - Exception: in an IGNORE_NULLS index, all-null rows hold no entry, so they cannot collide.
    - The all-null rule for non-IGNORE_NULLS unique indexes is lifted only if B1's VM probe shows that Access accepts two all-null rows.
  - **K5, AutoNumber counter:** after a call, tdef +20 is at least the maximum of the Long AutoNumber column. It grows only by assignment and never moves on delete.
  - **K6, pages conserved:** a rebuilt tree's pages are exactly its usage map. Pages beyond the old tree are allocated through `alloc_page`, which clears them in the global map. Surplus pages are removed from the index map and marked free in the global map. No new `PageLeak`.
- **Non-goals:**
  - text, memo, binary, decimal, BigInt and ExtDateTime keys (P3b; BigInt/ExtDate also need Access 2016+);
  - RI and cascade (P5);
  - GUID or Random AutoNumber assignment, and explicit AutoNumber values;
  - incremental B-tree split/merge;
  - maintaining tdef count blocks;
  - reusing free pages for rows;
  - index creation (P4);
  - wasm write (P8);
  - ACE15+.
- **Decisions (do not relitigate):**
  - **D1:** bulk rebuild at save, not incremental insert. Evidence:
    - the roadmap Architecture already chose it;
    - E4 shows Access's own trees are packed the way a bulk load packs them;
    - incremental maintenance means porting Jackcess `IndexPageCache` split/merge/prefix-update logic (from training, not verified) for no oracle gain;
    - rebuild is O(n log n) per key-dirty index per save.
  - **D2:** rebuilt pages exist only in the emitted bytes. `checked_output` opens a save scope, rebuilds, captures `touched`, serializes inside that one scope, runs fsck + gate, then **rolls back**, so the session never holds rebuilt pages (I2 holds for a successful save too). `serialize` keeps refusing any scope except the save's own.
  - **D3:** the rebuild trigger is digest inequality against the source digest, not a session flag. This is stateless, so an undo log can't desync it. Non-key updates (P2) keep their digest and are never rebuilt.
  - **D4:** reuse the old tree's pages. The root page number is kept (so the tdef real-index section is not written), other pages are assigned ascending (E5), extra pages are appended through `alloc_page`, and surplus pages are freed.
  - **D5:** entries are built from raw row bytes through `rows::key_columns` (`rows.rs:518`) + `keys::encode` (`keys.rs:123`). These are the same key primitives the checker uses (`fsck/indexes.rs:591-598`), so writer and checker cannot disagree on key bytes. Everything above the primitives stays independent: the checker keeps its own walk-side logic (entry → `resolve_entry` → `row_key`, duplicate pointers, cardinality), and the writer's `index_entries` (stub resolution, null skip, pointer choice) is never used by fsck. A bug in `index_entries` then shows up as a gate finding instead of being agreed with.
  - **D6:** unique keys containing only some null columns count as equal (refuse).
  - **D7:** Long AutoNumber only: next = tdef+20 + 1, written in the same staged step as the row. An explicit value, GUID AutoNumber and Random AutoNumber are refused.
  - **D8:** a table on either side of an RI relationship, or with an FK logical index, refuses insert, delete and key update.
  - **D9:** tdef count blocks are left untouched (E9).
  - **D10:** one page layout for leaves and nodes: E1, E2, E6, E7 + `docs/write-format-notes.md` §Index pages.
- **Open / challenge:**
  - D2's rollback-after-save, against the P1 "staging scope" save model;
  - D6's strictness;
  - freed-page content (OQ3);
  - whether node pages also get prefix compression (OQ7).
- **Blast radius:**
  - In `write/`: `keys.rs` (Guid arm of `KeyType::of`), new `ibuild.rs` (entries + page builder, writer-only), `fsck.rs` (gate signature, `IndexScope.checked` + `#[non_exhaustive]`), `fsck/indexes.rs` (IGNORE_NULLS rules, checked flag), `btree.rs` (node-chain record), `session.rs` (`checked_output`, `free_page`, `set_global_free`), `umap.rs` (global set bit), `edit.rs` (keyable predicate, enforcement, AutoNumber), `mod.rs` (`WriteError::KeyViolation`).
  - Test files whose callers change signature: `tests_gate.rs`, `tests.rs`, `tests_place.rs` (`gate` at :606, `serialize` at :140, :603), `tests_save.rs` (`serialize` comparisons at :127, :240, :352), `tests_edit.rs`.
  - `crates/jetdb/tests/fsck_baseline.txt` (intended delta: IGNORE_NULLS `IndexCardinalityUnchecked` lines disappear).
  - `crates/jetdb-cli/src/main.rs` (`From<WriteError>` mapping), `crates/jetdb-cli/tests/cli_edit.rs`, VM scripts, docs EN+JA, `.github/workflows/ci.yml` (C0).
  - Outside `write/`: none. The read path is unchanged, and golden-0j must stay empty.
- **Actor census:**
  - The session is the only writer.
  - Save is now a writer of transient pages (rebuild), always rolled back.
  - After save, Access is the actor: the VM gate covers Access-side insert/delete into tables whose indexes we rebuilt, AutoNumber continuation and Compact.
  - Other sessions and the source: unchanged from P1.
- **Cohorts:** Jet4, ACE12, ACE14 (`caps.rs:17-29`), one code path. VM covers all three for P3a: Jet4 + ACE14 for every scenario, ACE12 for one corpus table + one fixture insert.
- **Conserved resources:**
  - pages: each is exactly one of reserved, free, owned by one object, or meta; K6;
  - row slots (P2);
  - the AutoNumber counter (monotonic, K5);
  - unique-key space (K4);
  - **page-1 free bytes** (`GLOBAL_RESERVE = 64`, `umap.rs:174`). Global-map growth from appended index pages spends them. The loser is Access's own later global-map growth. The existing growth refusal fails closed, so no new guard is needed;
  - **file size**. Allocation is append-only, and freed index pages are never reused by jetdb. The loser is file-size headroom: a file grows across sessions until Access compacts it. This is accepted for P3a (non-goal: page reuse); B9 records the growth.
- **Destructive actions:**
  - Delete on indexed tables follows P2 semantics: explicit `RowId`s, `--expect` default 1, dry-run, an in-memory copy only.
  - New: delete removes index entries only through the rebuild. Rows a delete would orphan in an RI child are impossible, because RI tables are refused (D8).
  - Freeing surplus index pages happens only inside the emitted bytes. They are pages of the index being rebuilt, never pages of another object, guarded by "page ∈ old tree ∩ old index map".

## API sketch
```rust
// write/mod.rs
pub enum WriteError { …, /// A unique, primary-key or required index rejects the values.
    KeyViolation(String) }

// write/keys.rs
enum KeyType { …, Guid }                 // B0, only if the corpus census is byte-exact

// write/ibuild.rs (new, crate-private)
pub(super) struct IdxEntry { pub key: Vec<u8>, pub ptr: u32 }           // ptr = header-slot pg_row
/// Entries an index must hold, from the table's live rows (header slots, stubs resolved), sorted.
pub(super) fn index_entries(pc: &mut Pages, owned: &BTreeSet<u32>, def: &TableDef,
                            idx: &RawRealIdx) -> Result<Vec<IdxEntry>, String>;
/// Page images for a tree over `entries` on the given page numbers (root first, rest ascending).
pub(super) fn build_tree(entries: &[IdxEntry], owner: u32, page_numbers: &[u32])   // len == pages_needed(entries)
    -> Result<Vec<(u32, Vec<u8>)>, String>;
pub(super) fn pages_needed(entries: &[IdxEntry]) -> usize;               // pure packing pass

// write/fsck.rs
#[non_exhaustive]                                  // new: adding `checked` must not break literal construction again
pub struct IndexScope { …, pub checked: bool }    // definition: Semantics 7
pub(crate) fn gate(output, source, touched, rebuilt: &BTreeSet<(String, u16)>) -> Result<(), Vec<Finding>>;

// write/session.rs
fn checked_output(&mut self) -> Result<Vec<u8>, WriteError>;   // begin → rebuild → touched → serialize(own scope) → fsck → gate → rollback
fn rebuild_indexes(&mut self) -> Result<BTreeSet<(String, u16)>, WriteError>;
fn free_page(&mut self, n: u32, maps: &[u32]) -> Result<(), WriteError>;   // map_remove each + set global free bit
```
No new public `WriteSession` methods. `insert` now returns the `RowId`, as before. A caller who needs the assigned AutoNumber reads it back with `rows()`. CLI: no new flags. `jetdb edit insert` on an AutoNumber table omits that column.

## Semantics decisions (evidence)
1. **Keyable predicate** (`Table::keyable`, checked before staging for insert, delete and key update). It needs all of:
   - `raw.real_idxs.len()` ≤ `MAX_INDEXES` (`fsck/indexes.rs:25`);
   - every column of every real index resolves in `TableDef` and `KeyType::of` (`keys.rs:24-38`) is `Some` for it: Byte, Int, Long, Money, Float, Double, Timestamp, Boolean, plus Guid after B0. BigInt is excluded because its cohort is refused. Calculated columns are excluded (`fsck/indexes.rs:552`);
   - the source has **no** finding with `index = Some(_)` for this table, and every `source_report.index_scopes[(t, i)]` exists with `digest.is_some()` and its root an index page. An inherited index finding means we don't understand that index, so we refuse rather than "heal" it;
   - no logical index of type FK (`format::index_type::FOREIGN_KEY`, used in `table.rs:736`);
   - the table is not `from_table` or `to_table` of any relationship with `has_referential_integrity()` (`relationship.rs:43-45`). Read through `read_relationships_in` on the session catalog. Names are compared **case-insensitively**, as Access does.
   - **Fail-closed relationship read:** `read_relationships_in` only logs skipped rows (`result.warn_skipped`, `relationship.rs:86`, `data.rs:92`). The predicate therefore also requires 0 skipped rows: it reads MSysRelationships through `data::read_table_rows` itself and checks the skipped count. Otherwise every table refuses insert, delete and key update with `Unsupported("relationships could not all be read")`.

   Not keyable → insert, delete and key update refuse with `Unsupported`, naming the index and column. Non-key update keeps the P2 path.
2. **Entries** (`index_entries`, Jackcess `IndexData.prepareAddRow`/`addEntry`, from training, not verified):
   - walk owned pages ascending, slots flagged 0 or 0x4000, and resolve stubs as `resolve_entry` does (`fsck/indexes.rs:73-101`). The pointer is the **header slot** (P2 L3);
   - key = `keys::encode(cols, rows::key_columns(target_row, has_var, cols))`, with ascending order from the order byte (`fsck/indexes.rs:22`);
   - IGNORE_NULLS (flag 0x02) skips rows whose key columns are **all** null;
   - sort by `(key, ptr)`.

   `index_entries` is used by the writer and by B4's oracle test only. `check_index` keeps its own walk-side derivation (D5), so the gate is an independent check of the writer.
3. **Page builder** (`build_tree`):
   - **Header:** `[type, 0x01, free u16, owner tdef u32, 0 u32 (E1), prev u32, next u32, tail u32, pc u16, level u8, mask[453] @27, body @0x1E0]`. Free = 4096 − (0x1E0 + last entry end), with the rest of the body zeroed (`docs/write-format-notes.md` §Index pages; `btree.rs:75-173` parses exactly this).
   - **Leaf entry:** `key ‖ ptr>>8 as 3 bytes BE ‖ row u8`. **Node entry:** `key ‖ ptr (3 BE + 1) ‖ child u32 BE` = the last entry of that child (E6).
   - **Prefix:** first entry full; later entries drop `pc` bytes, with `pc = min(cp(first full entry, last full entry), shortest key len)` (E2), recomputed as entries are added.
   - **Mask:** for each entry, set bit *e* (byte 27 + e/8, bit e%8, LSB first), where *e* is the entry's **exclusive** end offset relative to 0x1E0. This is what the parser reads: `body[start..end]` (`btree.rs:93-125`).
   - **Packing:** greedy. Add the next entry while `first_len + Σ(len_i − pc) ≤ 3616` (4096 − 0x1E0) (E4).
   - **Levels and tails, per node page:** leaves are level 0. Each node **page** holds one entry for every child page it covers except its last child, which becomes that page's tail (E6). A node entry carries the last entry of its child's **whole subtree**: for a level ≥ 2 child, that is reached through the child's tail down to a leaf.
   - Greedy packing could leave the last node page of a level with only a tail and 0 entries, a shape not in the census. So the last two node pages of each level are **rebalanced** until each holds ≥ 1 entry.
   - The root has no prev/next. Every non-root level, leaves and nodes, is chained prev/next with 0 at both ends (E5, E7).
   - **Empty index:** a single root leaf with no entries, free 3616 (format notes §PC-2).
   - **Page numbers:** the root keeps the old root page (D4). The other pages take the old tree's pages ascending, then appended pages. Leaves come first, left to right (ascending page order, E5), then nodes bottom-up.
4. **Rebuild at save** (`rebuild_indexes`, inside the save scope):
   - **Selection:** for each table with an owned page in `dirty_pages` (`file.rs:766-768`), compute `index_digests` on the overlay and compare with `source_report.index_scopes`. The call passes exactly the inputs fsck passes (the same `TableDef` and owned-page set), so a P2 non-key update yields an identical digest.
   - A changed digest marks the index key-dirty. A `None` digest on either side marks it key-dirty only if the table is keyable. On a non-keyable table, `None` keeps the P2 rule: no rebuild, and the gate decides as in P2. This way P3a adds no new refusal to P2 non-key updates (B5 done-check runs the whole P2 save suite).
   - A key-dirty index of a non-keyable table → `Unsupported` naming it (K3; cannot happen through the API, but this is the chokepoint).
   - **Old tree:** `btree::walk` from the root. Any defect → refuse.
   - **Count:** `n = pages_needed(entries)`. Pages = `[root] ++ old_other_pages_ascending`. If more are needed, append via `alloc_page(content, [idx.usage_map])` (`session.rs:402-411`; clears the global bit, adds to the index map, promotes the map when needed). If fewer, `free_page(p, [idx.usage_map])` frees the surplus. The candidate set is guarded: `p ∈ old tree pages ∩ old index-map pages`.
   - **Write:** `reader.write_page` for each page image.
   - **tdef:** not written by rebuild (root kept; count blocks untouched, D9).
5. **Save scope** (D2):
   - `checked_output` becomes `begin(); rebuilt = rebuild_indexes(); touched = dirty_pages(); bytes = serialize(reader /* allows exactly 1 open scope, its own */); report = fsck(bytes); gate(report, source, touched, rebuilt); rollback();`.
   - `rollback()` runs on every path through a **scope guard** (a drop guard holding the reader). No `?` returns before it. On an error the guard rolls back, then the error is returned.
   - On a panic inside the rebuild, the guard's drop rolls back too, because unwinding runs it. Test: `save_rolls_back_on_rebuild_panic` (test-only panic hook in `rebuild_indexes`).
   - **`serialize` is no longer a valid output for a key-dirty session.** After P3a, `serialize(reader, 0)` on a session with key-dirty indexes emits stale indexes. Only `checked_output` (`save`/`save_to`) produces valid bytes, and the `serialize` doc comment says so.
   - P2 tests comparing `out == serialize(reader)` (`tests_save.rs:127, 240, 352`) stay valid for non-keyed tables. New keyed-table tests compare against `save_to` bytes.
   - `serialize` (`session.rs:671-675`) gets a `scopes_allowed: usize` argument. Public callers pass 0, so the existing guard and its test `serialize_refuses_an_open_scope_and_a_keyed_database` (`session.rs:830-848`) still hold.
   - Today `checked_output` writes nothing (`session.rs:168-174`). After this change the session's overlay is byte-identical before and after every save (test).
6. **Gate** (`fsck.rs:1225-1281`):
   - New `rebuilt` argument. For `(Some(o), Some(i))` with `(o, i) ∈ rebuilt`: never passes.
   - For each `k ∈ rebuilt`: `output.index_scopes[k].checked` must be true and the scope present, else push a synthesized `Error` finding of the new kind `IndexNotVerified`.
   - P2 rules are unchanged for indexes not in `rebuilt`. A touched table's non-rebuilt indexes still need an unchanged digest and untouched scope pages to pass an inherited finding. Keyable tables have none (Semantics 1), so this only matters for non-key updates as in P2.
7. **IGNORE_NULLS cardinality becomes checked** (fsck, `check_cardinality` `fsck/indexes.rs:670-711`):
   - **Entry rule:** in an IGNORE_NULLS index, an entry whose row has every key column null is an `IndexCardinality` Error. A count alone would pass a tree that wrongly holds an all-null row and is missing a non-null row.
   - **Count rule:** `entries + all_null == live` → no finding; otherwise `IndexCardinality` Error.
   - Together with the existing duplicate-pointer check, the two rules prove the entry set exactly.
   - Evidence: 8 of 8 non-trivial corpus indexes fit, and 484 have nothing to skip.
   - Baseline delta: the `IndexCardinalityUnchecked` lines (e.g. MSysRelationships pages 11–13 in `fsck_baseline.txt`) disappear. A new Error on any corpus file is a P3a blocker: fix the model, not the file.
   - **`checked` definition** (explicit, not "where `indexes_key_checked` is counted": that branch at `fsck/indexes.rs:434-439` ignores tree defects and Bad/Reported entries):
     `checked = tree.defects.is_empty() ∧ keyed == entries.len() ∧ mismatches == 0 ∧ cardinality exact (both rules above) ∧ node_chain_ok`, or the index is verified empty.
   - **`node_chain_ok`:** `btree::walk` records, per non-root level, whether the pages are chained prev/next left to right with 0 at both ends (E5, E7). Today the walker checks only the leaf chain.
     - For the corpus the record is informational: no new finding kind, so the baseline does not move.
     - For a rebuilt index, `checked` requires it.
     - Prefix form (E2) and packing (E4) stay B3-test-only: Access accepts other forms.
8. **P2 open question 6 (counts in finding details), answered.** No normalization is needed:
   - an index whose live set changed is key-dirty and therefore rebuilt;
   - rebuilt-index findings never pass (Semantics 6), so a count drift in a detail string can never be admitted;
   - indexes that are not rebuilt keep the same entries and live counts, hence identical fingerprints;
   - a keyable table carries no inherited index findings at all (Semantics 1).

   The tdef page, which is written on insert/delete (+16 count, +20 AutoNumber), is in every index's scope (`fsck.rs:123-127`). That is harmless: every index of a table with an insert/delete is rebuilt, because the pointer set changed.
9. **Uniqueness, PK, Required** (K4; Jackcess `IndexData.isUnique`, `shouldIgnoreNulls`, from training, not verified):
   - **Rules:**
     - unique = real flag 0x01 (format notes §PC-2), or the real index of a logical PK (type 1);
     - no null in any column of a PK index or of a real index with flag 0x08 (Required, per Jackcess; UNVERIFIED for Access);
     - Required column properties keep the P2 rule (`edit.rs` P2 refusal row "Required").
   - **Order inside `plan_insert`:** (1) assign the AutoNumber (Semantics 10), (2) build the new row bytes, (3) run the null checks and the unique check on those bytes. A null check run before (1) would refuse every AutoNumber-PK insert.
   - **Check:** for each unique index, encode the new key from the planned bytes. Compare it with the keys of every live row **outside the call's own id set** (one table walk, `edit.rs` `walk`). The old versions of rows being updated are excluded, so a legal shift (1→2, 2→3) or swap passes. The set's own new keys are then compared with each other.
   - **Nulls:** partially-null keys collide on equality (D6).
     - In an IGNORE_NULLS index, all-null rows are not indexed and never collide.
     - In a unique index **without** IGNORE_NULLS, all-null keys collide too (fail-closed, R2 F1). The rule is lifted to "never collide" only if B1's probe `unique_allnull_probe` records that Access accepted the second all-null row.
   - Violation → `WriteError::KeyViolation("table T index I: key (…) already held by row …")` before staging, so nothing changes.
   - `ponytail:` this is O(rows) per call. Cache key sets per session if bulk inserts get slow.
10. **AutoNumber** (E8; Jackcess `TableImpl` long AutoNumber handling, from training, not verified):
    - **Allowed:** exactly one column with `is_auto_number()` (`table.rs:168-176`) of type Long, with **no** `DefaultValue` column property. Random AutoNumber is stored as DefaultValue `GenUniqueID()` (UNVERIFIED, so B1's VM fixture confirms it), and any DefaultValue refuses.
    - **Insert:**
      - read tdef +20 (u32 LE, first tdef page);
      - refuse if `> i32::MAX - 1`, or if it is below the column's current maximum (E8c never seen: a positive consistency marker);
      - set the column to +20 + 1;
      - write +20 in the same staged step as the row and the +16 row count (`edit.rs:29`, `:676`).
    - **`refuse_table` change:** today `refuse_table(Op::Insert)` calls `refuse_set` on **every** column (`edit.rs:223-234`), so any AutoNumber table refuses insert. After B6, insert calls `refuse_set` only on the columns the caller **gives** a value for, and calls a separate `refuse_unassignable_auto` on the table for the rest. That check refuses GUID, Random, DefaultValue and a second AutoNumber.
    - **Refused:** a value given for an AutoNumber column (`refuse_set` keeps refusing it); a GUID AutoNumber (`AUTO_UUID`) table on insert (needs an RNG = a new dependency, YAGNI); a complex AutoNumber (+28; complex tables are refused already).
    - Delete never moves +20.
11. **Freed pages** (K6): `free_page` = `map_remove(map, n)` (`session.rs:517-543`) + a new `set_global_free(n)`, the inverse of `clear_global` (`session.rs:558-566`).
    - **Guards on `set_global_free`:** a typed error if the global map is not inline with start page 0, or if `n` is not covered by it or is ≥ `page_count`. It asserts that the bit was clear before it sets it.
    - **Guard on `free_page`:** asserts that `map_remove` actually removed `n` (today `map_remove` ignores an absent page).
    - Any guard failure refuses the save. Page content is kept: Jackcess `PageChannel.deallocatePage` only updates the global map (from training, not verified; OQ3). fsck ignores the content of free pages: no finding kind looks at them except `Type8PageNotFree` (`fsck.rs`, owned-page pass).

## Refusals: changes to the P2 table (`docs/write-plan-p2.md` §Refusals)
| Guard | Detection | insert | update | delete |
|---|---|---|---|---|
| Any index | **replaced** by "not keyable" (Semantics 1) | refuse if not keyable | setting a column in an index: refuse if not keyable | refuse if not keyable |
| RI relationship / FK logical index | Semantics 1 (D8) | refuse | refuse setting a column in an index | refuse |
| Inherited index finding on the table | `source_report`, object == table, index Some | refuse | refuse setting a key column (non-key update keeps the P2 digest rule) | refuse |
| Duplicate unique/PK key | Semantics 9 | `KeyViolation` | `KeyViolation` | — |
| NULL in a PK / Required-index column | Semantics 9 | `KeyViolation` | `KeyViolation` | — |
| AutoNumber | **changed**: Long + no DefaultValue → assigned; GUID or Random → refuse; explicit value → refuse | as stated | refuse setting it (unchanged) | — |
| AutoNumber counter overflow or below the column max | Semantics 10 | refuse | — | — |
| Key-dirty index of a non-keyable table at save | Semantics 4 (K3 chokepoint) | refuse at save | refuse at save | refuse at save |
| Rebuild rewrites a usage-map host page or page 1 that is in **another** table's scope, and that table has an inherited table-level finding | P2 gate rule (`fsck.rs:616-621`: map-host pages count as pages of every table whose map rows they host) | refuse at save (fail-closed, P2 gate unchanged) | same | same |

All other P2 rows are unchanged.

## Tasks (beads; each named test must FAIL without its code)
**Rule for every brief:**
- A crate-private item whose only callers are tests carries `#[cfg_attr(not(test), expect(dead_code))]` until its first non-test caller lands.
- **Test filters go after `--`.** `cargo test` takes only one bare filter, so `cargo test -p jetdb --features write a b` errors with `unexpected argument 'b'`. Write `cargo test -p jetdb --features write -- a b` (libtest accepts several filters). Every done-check below uses that form.
- The report includes the exact commands and their output: `cargo test -p jetdb --features write -- <filters>`, `cargo test -p jetdb`, `cargo clippy -p jetdb --all-targets --features write -- -D warnings`, `cargo clippy --all-targets -- -D warnings`.
- `fit C?/X?/V?` line per `~/.claude/docs/rules/agent-fit.md` (orchestrator rule, not in the repo) in every brief.

**C0 (S): make CI run on `feat/write`. User decision 2026-12-11: add a trigger.**
- Edit `ci.yml:3-7`: `push: branches: [main, 'feat/**']` + `workflow_dispatch:`. Cost: one 3-line divergence from upstream's `ci.yml`.
- Gain: every push runs the Windows, macOS, wasip1 and browser-wasm jobs (`ci.yml:49-55`, `:69-85`, `:94-114`). No PR is opened.
- It is a program-level bead (P8 depends on it). It is placed here only because it is cheap and independent.
- Done-check: `gh run list -R akimovmike/jetdb -b feat/write` shows a completed run.
- **Decoupled from P3a acceptance.** Red jobs on the first run are expected: the never-run Windows `save` path tests (P1) and the wasip1 `snapshot_detects_change_between_passes`. Each becomes its own **program-level fix bead** (a pre-existing P1/P2 defect, not P3a work).
  - No P3a bead, B9 included, waits on those fixes.
  - P3a's done bar does not include CI green. It requires only that CI ran and that the P3a-introduced tests are green on every job where the P1/P2 suites already pass.

**B-1 (S): plan into the repo.** Copy this plan with its review verdict to `docs/write-plan-p3a.md` and commit it.

**B0 (M): layout census test + GUID key encoding.** Depends on B-1. Files: `keys.rs` (`KeyType::of` Guid arm at `keys.rs:24`), new test `tests_index.rs::index_layout_census`.
- `index_layout_census`: over the walked live trees of every save-eligible corpus file, assert:
  - E1;
  - E2 **on leaves only, as an upper bound**: `pc ≤ min(cp(first, last), shortest key len)`. Print the counts of `pc ==` bound, `pc == 0` and `0 < pc <` bound (expect about 4 475 / 1 648 / 22). Node prefix counts are printed, not asserted;
  - E5 (count + floor printed), E6, E7, and node prev/next.
  - Print a per-cohort table. It is the oracle B3 builds against.
  - Teeth: the assertions run on mutated scratch copies and must fail. The mutations are: one leaf's `pc` set to bound + 1; a root given a prev pointer; a level-1 node chain broken; bytes 8..11 set non-zero.
- GUID: derive the encoding from corpus GUID-keyed indexes. Jackcess `writeGeneralBinaryEntry` is said to use 8-byte segments with a marker per segment (format notes, not copied yet).
  - `guid_keys_match_corpus`: every GUID-keyed corpus index key-compares clean once `KeyType::Guid` exists. Teeth: without the arm these indexes stay `IndexKeyUnchecked` and the test asserts they are now checked.
  - If the corpus holds fewer than 1 GUID-keyed index per cohort, or any mismatch: leave Guid out of `KeyType`, keep GUID keys refused, and record that in format notes. B1's fixture then supplies the oracle in a follow-up bead.
- `fsck_baseline` delta: GUID `IndexKeyUnchecked` lines disappear (listed in the report).
- Done-check: `cargo test -p jetdb --features write -- index_layout_census guid_keys keys::`.

**B1 (M, VM): P3a fixtures built by Access.** Depends on B-1; parallel lane, VM queue. `scripts/vm/make-p3-fixtures.ps1` on copies of `V2003/testV2003.mdb` (Jet4), `V2007/<ACE12 corpus file chosen by the script>` and `V2010/testV2010.accdb` (ACE14), via DAO TableDef/CreateField/CreateIndex. No compact.
- `k_auto_noidx`: id Long AutoNumber with **no index**, plus one TEXT column, 10 rows. With no index, P2's index refusal does not apply, so B6 can test AutoNumber insert end to end before B7.
- `k_auto`: id AutoNumber PK; n LONG with IGNORE_NULLS index; d DATETIME descending index; m CURRENCY unique; b BOOLEAN index; f DOUBLE, s SINGLE, by BYTE, i INT; composite index (n asc, d desc) unique; a Required index on i. 50 rows, some with all-null and some with partial-null composite keys.
- `k_wide`: composite PK of 8 DOUBLE + 1 LONG columns, 15 000 rows inserted in random key order. Sizing:
  - leaf entry = 8 × 9 + 5 + 4 = 81 B, so ≤ 44 per leaf and about 340+ leaves;
  - node entry = 85 B, so ≤ 42 per node and about 9 level-1 nodes;
  - so the root is at level 2 whatever the fill factor.
  - The script refuses to hand the fixture over unless `p3_fixtures_open_and_select` shows root level ≥ 2. If it does not, the script doubles the rows and rebuilds.
- `unique_allnull_probe` (VM script step, not a table kept in the fixture): on a scratch copy, create a unique index without IgnoreNulls on a nullable LONG, then `AddNew` two all-null rows.
  - Record `accepted` or the DAO error text in the B1 report.
  - Semantics 9 reads this result: refuse stays unless `accepted`.
  - `k_auto`'s seed data avoids repeated all-null keys in unique non-IgnoreNulls indexes, so the fixture builds either way.
- `k_empty`: LONG PK, 0 rows.
- `k_guid`: GUID PK (non-auto), 30 rows; the GUID key oracle if the corpus lacks one.
- `k_guidauto`: ReplicationID AutoNumber (refusal fixture).
- `k_random`: Long AutoNumber with Random new values. Records which property marks it (resolves Semantics 10's UNVERIFIED).
- `k_rel_parent` / `k_rel_child` with enforced RI (refusal fixture).
- Outputs: `crates/jetdb/tests/write-fixtures/p3-{jet4.mdb,ace12.accdb,ace14.accdb}`.
- `p3_fixtures_open_and_select`: `from_bytes` Ok; versions; `k_wide` PK root level ≥ 2; the property the script set on `k_random` is visible through `entry_properties`; no index findings on `k_*` tables except those of the refusal fixtures.
- Done-check: a UTF-16LE + latin-1 regex scan of the fixtures (macOS `strings` has no `-el`; reuse the P2 scan script approach) shows no VM user or machine name.

**B2 (M): fsck + gate for rebuilt indexes.** Depends on B-1. Files: `fsck.rs` (`IndexScope.checked` + `#[non_exhaustive]`, `gate(…, rebuilt)`, `FindingKind::IndexNotVerified`), `fsck/indexes.rs` (Semantics 7: entry rule, count rule, `checked` definition), `btree.rs` (`node_chain_ok` record), `tests_gate.rs`, `tests.rs` literals, `tests_place.rs:606` (`gate` call), `fsck_baseline.txt`.
- `ignore_nulls_all_null_rule_is_verified`: `testIndexProperties*` `TableIgnoreNulls1/2` have no finding and `checked == true`. Teeth: old code emits `IndexCardinalityUnchecked`.
- `ignore_nulls_wrong_count_is_error`: flag one all-null row's entry out via a byte edit → `IndexCardinality` Error.
- `ignore_nulls_all_null_entry_is_error`: a synthetic tree that holds an all-null row's entry and is missing one non-null row's entry (count unchanged) → `IndexCardinality` Error. Teeth: count-only code passes it. The entry rule lands in B2. This test lands in **B3**, whose builder makes the synthetic tree.
- `checked_false_on_tree_defect` and `checked_false_on_broken_node_chain` (scratch-copy mutations).
- `gate_refuses_inherited_finding_on_rebuilt_index`: synthetic reports, same fingerprint, `(t, i) ∈ rebuilt` → refused. Teeth: the P2 rule passes it.
- `gate_refuses_rebuilt_index_not_checked`: `checked: false` → `IndexNotVerified`.
- `gate_unchanged_for_non_rebuilt`: all P2 gate tests pass with `rebuilt = ∅`.
- `fsck_baseline`: intended delta only (IGNORE_NULLS Unchecked lines gone, 0 new Errors), listed per file in the report.
- Done-check: `cargo test -p jetdb --features write -- gate fsck ignore_nulls checked_false`.

**B3 (M): page builder.** Depends on B0. File: new `ibuild.rs` (`build_tree`, `pages_needed`).
- `rebuilt_tree_reproduces_access_entries` (THE layout oracle): for every key-walkable corpus index, take the entries `btree::walk` reads from Access's tree, `build_tree` them onto fresh page numbers in a scratch `PageReader` copy, and walk again. Require 0 defects, the identical `(key, ptr)` sequence, E2/E6/E7 rules on every page, and every non-last leaf too full for its successor's first entry. Teeth: free off by one, pc over all entries, tail with a node entry, missing node chain, unsorted leaves.
- `build_empty_index_is_empty_root_leaf` (free 3616), `build_single_leaf_has_no_chain`, `build_three_levels_from_synthetic_entries` (node entries carry the subtree-last entry at level ≥ 2).
- `build_rebalances_last_node_page`: leaf count = one more than a node page holds, so greedy packing would leave a 0-entry last node page. Every node page must hold ≥ 1 entry.
- `ignore_nulls_all_null_entry_is_error` (from B2, see there).
- `pages_needed_matches_build` (property over sizes 0..=20 000 synthetic entries).
- `build_refuses_entry_longer_than_page`.
- Done-check: `cargo test -p jetdb --features write -- ibuild rebuilt_tree build_ pages_needed ignore_nulls_all_null_entry`.

**B4 (M): entries from rows (writer side).** Depends on B0, B3. Files: `ibuild.rs` (`index_entries`). The checker is **not** changed (D5: its walk-side logic stays independent).
- `entries_from_rows_equal_access_entries`: for every corpus index that fsck key-checks today, `index_entries(rows)` == the walked Access entry sequence, 100%, no floor. Count printed per cohort. Teeth: target slot instead of stub pointer, skipping any-null instead of all-null, ignoring the order byte.
- `entries_point_at_header_slot_of_moved_row` (P2 fixture row moved behind a stub).
- `fsck_baseline` unchanged; 0j untouched.
- Done-check: `cargo test -p jetdb --features write -- entries_ fsck`.

**B5 (L): rebuild at save + save scope.** Depends on B1 (fixtures `k_auto`, `k_wide`), B2, B4. Files: `session.rs` (`checked_output` + scope guard, `rebuild_indexes`, `free_page`, `set_global_free`, `serialize(scopes_allowed)` + doc), `umap.rs` (global set bit), `tests_place.rs:140, :603` (`serialize` callers), `tests_save.rs` / new `tests_rebuild.rs`.
- Byte edits use a test-only `staged` raw insert into an indexed fixture table. The API still refuses until B7, so tests drive `pages::add_row` + tdef +16 directly.
- `save_rebuilds_only_key_dirty_indexes`: a non-key update on `p2_keyed` rebuilds nothing (P2 output bytes unchanged); a raw row add on `k_auto` rebuilds every index of `k_auto` only.
- `save_leaves_session_unchanged`: overlay pages + appended count are byte-identical before and after `save_to`, for both a passing and a refused save. Teeth: committing the rebuild.
- `rebuild_keeps_root_and_ascending_leaves`; `rebuild_grows_tree_appends_pages_into_index_map` (`k_wide` +2 000 rows, map promotion if hit); `rebuild_shrinks_tree_frees_surplus_pages` (delete 90% of `k_wide`: freed pages set in the global map, gone from the index map, 0 `PageLeak`).
- `rebuild_refuses_key_dirty_text_index` (K3: raw row add on `p2_textkey` → `Unsupported` naming the index, nothing written).
- `serialize_still_refuses_foreign_scope`.
- `rebuild_fault_at_every_write_step_restores_state`; `save_rolls_back_on_rebuild_panic`.
- `free_page_guards`: freeing a page absent from the map, or a page ≥ `page_count`, is a typed error.
- `p2_non_key_update_adds_no_refusal`: every P2 save test still passes, and no P2 non-keyable table becomes key-dirty.
- Done-check: `cargo test -p jetdb --features write -- rebuild save_ serialize free_page p2_non_key` **plus the whole P2 save + edit suite** (`cargo test -p jetdb --features write`).

**B6 (M): AutoNumber counter.** Depends on B-1, B1 (fixtures `k_auto_noidx`, `k_guidauto`, `k_random`). Files: `edit.rs` (tdef +20 read/write, assignment in `plan_insert`/`insert`, `refuse_table` change and `refuse_unassignable_auto` per Semantics 10).
- End-to-end inserts run on `k_auto_noidx` (no index, so no B7 dependency).
- `autonumber_assigns_counter_plus_one_and_writes_tdef`, `autonumber_not_moved_by_delete`, `autonumber_refuses_overflow`, `autonumber_refuses_counter_below_column_max` (synthetic tdef edit), `autonumber_refuses_explicit_value`, `autonumber_refuses_guid_and_random` (B1 fixtures), `autonumber_fault_restores_counter`.
- `tdef_autonumber_matches_corpus` (E8 as a test: counter ≥ column max on every corpus table with rows).
- Done-check: `cargo test -p jetdb --features write -- autonumber tdef_autonumber`.

**B7 (L): unlock insert/delete/key update on keyable tables.** Depends on B1, B5, B6. Files: `edit.rs` (`keyable`, Semantics 9, refusal rows), `mod.rs` (`KeyViolation`), `tests_edit.rs`.
- **Intended test delta:** the P2 tests asserting the index refusal on a numeric-keyed table flip to "allowed". Each keeps a text-keyed twin that still refuses. Known inventory (the builder confirms it and reports any others by name):
  - `tests_edit.rs`: `refuses_index` (:1636), the `refuse_table` tests at :1592-1612 and :1698;
  - `crates/jetdb-cli/tests/cli_edit.rs`: the "index" message assertions at :369 and :661.
- `insert_into_keyable_table_saves_and_index_equals_rows` (all three fixtures, every index of `k_auto`).
- `delete_from_keyable_table_removes_entries`.
- `update_key_column_rebuilds_only_that_tables_indexes`.
- `insert_into_empty_index` (`k_empty`).
- `insert_5000_into_k_wide_grows_levels`.
- `refuses_duplicate_pk`, `refuses_duplicate_unique_composite`, `allnull_unique_key_follows_probe` (refuses unless B1's probe recorded `accepted`; the test reads the recorded constant), `allows_repeated_all_null_in_ignore_nulls_unique`, `refuses_partial_null_unique_repeat` (D6), `refuses_null_in_pk`, `refuses_null_in_required_index`, `multi_id_update_refuses_internal_collision`, `multi_id_update_allows_key_shift` (1→2, 2→3 on a unique key), `autonumber_pk_insert_passes_null_check` (assignment comes before the PK null check).
- `refuses_rel_table_case_insensitive`; `refuses_all_when_relationships_unreadable` (a synthetic skipped MSysRelationships row).
- `refuses_rel_parent_and_child` (D8), `refuses_fk_logical_index`, `refuses_inherited_index_finding`, `refuses_text_keyed_insert`, `refuses_guid_key_if_b0_left_it_out`.
- `key_violation_leaves_session_byte_identical`.
- `ops_fault_at_every_write_step_restore_state` (extended to keyed tables).
- Every success test ends with `save_to` → fsck + gate green, and a reopen through the read API shows the rows.
- Done-check: `cargo test -p jetdb --features write -- edit_ refuses_ insert_ delete_ update_ autonumber multi_id allnull allows_ key_violation ops_fault`.

**B8 (S): CLI + docs.** Depends on B7.
- `main.rs` `From<WriteError>`: `KeyViolation` → exit 1 with its message.
- `tests/cli_edit.rs`: `edit_insert_into_autonumber_table_omits_id`, `edit_duplicate_key_exits_1_writes_nothing`, `edit_delete_on_keyed_table`, `edit_update_key_column`.
- `docs/cli.md` + `docs/cli.ja.md` (`### edit`: which tables now accept insert/delete; AutoNumber; key violations); `lib_doc.md` == `docs/lib.md` (sync test `lib.rs:98`) + `docs/lib.ja.md`.
- Done-check: `cargo test -p jetdb-cli --features write -- edit` + golden both ways.

**B9 (M, VM): VM verify.** Depends on B8. Does not wait on C0's fix beads (C0 is decoupled).
- **Outputs:** `#[ignore] emit_p3_vm_outputs` → `target/vm-p3/` through `save()`:
  - `jet4-keys.mdb`, `ace14-keys.accdb`: inserts into every `k_*` keyable table, deletes, key updates, `k_wide` grown to level 3 if reachable, else +5 000 rows; a 90% delete copy for shrink;
  - `ace12-keys.accdb`;
  - one ACE14 file made by the `jetdb edit` binary;
  - `<file>.values.tsv` + `sha256.txt`.
- **`scripts/vm/verify-p3.ps1`:**
  - typed values;
  - **for every index: a table-type recordset with `.Index` set, MoveFirst→EOF, equal to the table scan sorted by that index's columns** (null + descending rules);
  - **Seek every key** of every unique index;
  - Access `AddNew` on `k_auto` gets id == our counter + 1;
  - Access-side insert of 500 rows + delete of 200 rows on `k_auto` and `k_wide` (forces splits on our packed leaves);
  - CompactDatabase, then all checks again;
  - DAO reads the count blocks before/after Compact (input to OQ5).
- `examples/fsck` on the mutated and the compacted files: 0 Errors.
- Report: `docs/vm-runs/<date>-p3a-verify.md`.

**B10 (S): format notes, phase log, qa-gate.** Depends on B9.
- Format notes: E1–E9; index page writer; IGNORE_NULLS rule promoted to checked; GUID key (if derived); AutoNumber counter; freed-page handling; whatever B9 showed about count blocks after Compact.
- Phase log in `docs/write-plan.md`; capability-matrix note (numeric keys: Jet4, ACE12, ACE14).
- Run qa-gate.

## DAG
```
C0 (CI trigger) ── program-level fix beads (not on P3a's path)

B-1 ─┬─ B0 ─┬─ B3 ─ B4 ─┐
     │      └───────────┤
     ├─ B2 ─────────────┴─ B5 ─┐
     ├─ B1 (VM lane) ──┬───────┤(B1→B5)
     │                 └─ B6 ──┼─ B7 ─ B8 ─ B9 (VM) ─ B10 (qa-gate)
     └──────────────────(B1→B6)┘
```
- Edges: B1 → B5, B1 → B6, B1 → B7.
- Serial executor, one bead at a time. Order: B-1, C0, then B1 started on the VM at once. Then B0, B2, B3, B4 (none need B1), then B6, B5 (after B1 lands), then B7, B8, B9, B10.
- If B1 is late, the executor waits after B4; no bead invents a substitute fixture.
- File ownership: B2 touches the fsck files + `btree.rs`. B3 and B4 own `ibuild.rs`. B5 owns `session.rs`. B6 and B7 both edit `edit.rs` (B6 first).

## Obligation + failure matrix
| Slice | Must check | Can go wrong | Failure signs | Blocks | Review | inspected |
|---|---|---|---|---|---|---|
| keys (keys.rs:24, :77-123) | Guid encoding byte-exact | wrong segment marker | B0 corpus test | B0 | codex terra | y |
| page builder (new; btree.rs:75-173 is the parser it must satisfy) | E1–E7 | prefix too long; free off by one; tail duplicated; node chain missing | B3 oracle; fsck walk | B3 | review | y (parser) |
| entries (rows.rs:518, fsck/indexes.rs:73-101, :591-598) | header-slot ptr, all-null skip, order byte | pointer at target; any-null skip | B4 100% oracle | B4 | review | y |
| fsck rule (fsck/indexes.rs:670-711) | all-null rule; checked flag | new corpus Errors; checked set while keys unchecked | baseline delta; B2 tests | B2 | review | y |
| gate (fsck.rs:1225-1281) | rebuilt never inherits; checked required | inherited finding admitted on a rebuilt index | B2 teeth | save | codex terra | y |
| save scope (session.rs:168-174, 665-691; file.rs:766-806) | always rollback; serialize guard | rebuilt pages leak into session; partial serialize | `save_leaves_session_unchanged` | B5 | review | y |
| allocation (session.rs:402-411, 517-566) | grow via alloc_page; free surplus | leak; double-own; freeing another object's page | fsck accounting; candidate guard | B5 | review | y |
| enforcement (edit.rs:153-446) | keyable; unique; PK/Required nulls; RI | duplicate shipped; RI orphan | B7 refuses_*; VM Seek | B7 | review | y |
| AutoNumber (tdef +20; edit.rs:29, :676) | counter + 1; monotonic | collision with Access's next id | B6; VM AddNew | B6 | review | partial (offset from census + format notes) |
| relationships (relationship.rs:43-45, 65-104) | both sides refused | non-enforced misread as enforced (over-refusal only) | B7 test | B7 | review | y |
| CI (ci.yml:3-7, 49-114) | Windows + wasm run | hidden Windows/wasm failures | first run red | C0 | user decision | y |
| golden-0j | read path unchanged | — | golden both ways | every bead | — | y |
| VM | Access ordering, splits, compact | Access repairs; Seek misses | report FAIL | B9 | — | partial |
| money / UI | N/A: Currency keys are data, not a payment path; no UI | — | — | — | — | — |

## Invariant → guard map
| Invariant | Test | Prod runtime guard |
|---|---|---|
| I1–I3 | P1/P2 suites green | unchanged |
| I2 (save) | `save_leaves_session_unchanged` | `checked_output` always rolls back |
| I4 | golden-0j both ways | no read-path edits |
| I5 | B9 report | cohort allowlist |
| K1 index == rows | B3 + B4 corpus oracles; B7 round trips | fsck key compare + cardinality on the output (gate) |
| K2 rebuilt fully verified | `gate_refuses_inherited_finding_on_rebuilt_index`, `gate_refuses_rebuilt_index_not_checked` | gate `rebuilt` rule + `IndexNotVerified` |
| K3 no stale index | `rebuild_refuses_key_dirty_text_index` | digest comparison in `rebuild_indexes` |
| K4 uniqueness | `refuses_duplicate_*`, `refuses_partial_null_unique_repeat` | pre-staging check; fsck `repeated_key` on the output as a backstop |
| K5 AutoNumber | `autonumber_*`, `tdef_autonumber_matches_corpus` | overflow / below-max refusal; written in the same staged step |
| K6 pages | `rebuild_grows…`, `rebuild_shrinks…` | `alloc_page`/`free_page` with the candidate guard; fsck accounting |

## Pre-mortem (lessons L-rows run forward; failure surfaces opened above)
1. **Prefix count off by the pointer bytes** → Access misreads entries. Guard: E2 cap at the shortest key; B3 oracle; VM index scan.
2. **Packed leaves make Access fail on its next insert** (no free room to split into). Guard: B9 Access-side 500 inserts + Compact. Fallback: one `ponytail:` fill constant (e.g. 90%).
3. **Rebuilt pages persist in the session** → a second save double-counts, or reads drift. Guard: D2 rollback + test.
4. **Digest equal but index stale** (key bytes the digest misses). Guard: the digest hashes exactly `key_columns` (`fsck/indexes.rs:175-195`), the same input as entries; fsck key compare on the output.
5. **Freed page still listed by another map** (shared host or wrong map). Guard: candidate = old tree ∩ old index map; fsck `OwnedPageFree`.
6. **Gate admits an inherited finding on a rebuilt index**, because the scope pages happen to be untouched (rebuild wrote identical bytes onto the same pages). Guard: the explicit `rebuilt` set, not a touched-pages inference.
7. **The IGNORE_NULLS rule change makes corpus Errors.** Guard: B2 baseline delta must show 0 new Errors, otherwise stop and fix the model.
8. **AutoNumber collides with Access's own next id.** Guard: VM AddNew check; counter written in the same step.
9. **Unique check reads stale rows within a multi-id update.** Guard: the check runs on the planned new bytes for all ids plus the other rows.
10. **A relationship row is skipped silently** (`read_relationships_in` only warns) → an RI table is read as keyable. Guard: the keyable predicate requires 0 skipped MSysRelationships rows, else every table refuses. Names compare case-insensitively. The FK logical-index refusal is a second line of defense.
11. **GUID encoding guessed.** Guard: B0 byte-exact over the corpus, or GUID stays refused.
12. **Level-2/3 trees** hit an untested node path. Guard: `k_wide` fixture at level ≥ 2; synthetic 3-level test.
13. **Windows path / wasm failures surface late.** Guard: C0 first; reds become program-level fix beads, tracked outside P3a.
14. **Writer and checker agree on a wrong entry set.** This would happen if the checker derived its expectation from the writer's `index_entries`. Guard: D5 keeps the checker's walk-side derivation independent, and the IGNORE_NULLS entry rule (Semantics 7) catches a wrong skip.
15. **0-entry node page** from greedy packing on a level's last page. Guard: rebalance (Semantics 3) + `build_rebalances_last_node_page`.
16. **Panic during save leaves rebuilt pages in the session.** Guard: drop-guard rollback + `save_rolls_back_on_rebuild_panic`.

## Open questions (defaults)
1. CI: **decided 2026-12-11 by the user: add a trigger** (C0).
2. Explicit AutoNumber values on insert: **refuse**. Lift by updating +20 to max(+20, value) once the VM confirms Access does the same.
3. Freed index page content: **keep bytes**; B9 shrink file + Compact checks it. Zero-fill if Access complains.
4. Required-index flag 0x08: **treat as no-null** (fail-closed). B1 records which DAO property sets it.
5. Count blocks: **untouched** (E9). Revisit if B9 shows Access's query results depend on them.
6. Partial-null unique keys: **collide** (D6). Lift if a VM insert of such a pair succeeds in Access. All-null keys in a unique index without IgnoreNulls: **collide** until B1's `unique_allnull_probe` says Access accepts them (R2 F1).
7. Node prefix compression: **same rule as leaves**. Census: nodes with ≥ 2 entries show 20 eq / 32 lt. If B9 shows a problem, switch to pc = 0 on nodes (one constant).
8. GUID AutoNumber: **refuse** (needs an RNG dependency). Revisit on user demand.

## Sizes (fleet focused clock)
- 13 beads (C0, B-1, B0–B10): S×4 (C0, B-1, B8, B10), M×7 (B0, B1+VM, B2, B3, B4, B6, B9+VM), L×2 (B5, B7).
- About **2–3 focused fleet-days**, medium confidence.
- Calendar extras: two VM runs (B1, B9), the C0 user decision, and possibly 1–3 CI fix beads after C0's first run.

## Verification (last step: qa-gate)
- **Every bead:** `cargo test -p jetdb --features write`; `cargo test -p jetdb`; `cargo test -p jetdb-cli --features write`; clippy `-D warnings` with and without features; `scripts/quality-check.sh`; golden-0j both ways (commands as in `docs/write-plan-p2.md` §Verification).
- **CI** (after C0): CI ran on `feat/write`. The P3a-introduced tests are green on every job where the P1/P2 suites already pass. Pre-existing reds are tracked as program-level fix beads and are not a P3a bar.
- **Code review:** codex terra on the branch diff before B9.
- **qa-gate** (run and observe):
  1. B9 outputs through `save()` and the `jetdb edit` binary;
  2. `examples/fsck`: 0 Errors, and every rebuilt index is `checked`;
  3. `scripts/vm/vmrun.sh scripts/vm/verify-p3.ps1` for Jet4, ACE12 and ACE14: values, index-order scans == sorted table scans for every index, Seek every unique key, AutoNumber continuation, Access-side insert/delete, Compact, all checks again;
  4. fsck on the mutated and compacted files: 0 Errors;
  5. sha-bound report in `docs/vm-runs/`.
  - UI/visual steps: N/A (library + CLI).

---

# Program DAG: P3b, P4, P5, P6, P7a, P7b, P7c, P7d, P8
Each phase gets its own plan + plan-review when it comes up. Not beaded here.

```
P2 ✓ ─┬─ P3a ─ P3b ─┬─ P4 ─ P5
      │             └─ P7b ─ P7c ─ P7d
      ├─ P7a (kill gate) ──┘ (P7b needs P7a's findings + P3b)
P1 ✓ ─┴─ P6
P8: slices after each shipped phase (CLI/docs per phase; wasm write once)
```
- **Parallel now:** P6 and P7a in their own worktrees and branches alongside P3a. They depend only on P1/P2.
  - P6 adds a template module + caps.
  - P7a is mostly VM work plus non-key updates on MSysAccessStorage (`update_msys_access_storage_lv_passes_gate` already exists from P2 B6).
  - Shared hot files to watch: `session.rs`, `edit.rs`, `fsck.rs` (the `gate` signature) and `crates/jetdb/tests/fsck_baseline.txt` (all P3a-owned). P6/P7a briefs must not edit them, or must rebase after P3a's B2/B5/B7.
- **VM:** one queue for all lanes (lock in `scripts/vm/vmrun.sh`).
- **Serial:** P3a → P3b → P4 → P5; P7a + P3b → P7b → P7c → P7d.

**P3b: text keys (General collation).**
- **Goal:** encode Text keys for Jet4 "General legacy" and ACE "General" sort orders. P3a's rebuild then covers text-keyed tables and system tables (MSysObjects `ParentIdName`, MSysAccessStorage, MSysRelationships; P0.5 log).
- **Builds on:** `keys.rs`, P3a's `ibuild.rs`/gate/save scope unchanged, and the fsck key compare, which turns 881 `IndexKeyUnchecked` Text indexes into checked ones.
- **Port:** Jackcess `GeneralLegacyIndexCodes` / `GeneralIndexCodes` into `write/collate/` with Apache-2.0 headers + NOTICE (roadmap decision).
- **Main risk:** per-character tables, the trailing accent/case sections and 510-byte truncation. One wrong table entry silently mis-sorts.
- **Oracle and kill gate:** byte-equal keys on **100%** of the corpus text index entries per cohort, plus a VM index-order scan of non-ASCII fixtures. Under 100% after ~1 fleet-week → narrow the allowlist to the characters proven (e.g. ASCII) instead of stopping.
- **Size:** 1–2 fleet-weeks, discovery-driven.

**P4: DDL (create table, add index).**
- **Goal:** write a new tdef (columns, real/logical index sections, LVAL map list), the MSysObjects row (Id, ParentId, Name, Type, Owner, DateCreate/Update, LvProp), MSysACEs rows, and create an index on an existing table through P3a's bulk build.
- **Depends on:** P3b, because MSysObjects inserts hit `ParentIdName` (Text).
- **Builds on:** `tdef_raw.rs` (parser to invert), P2 row writers, P3a builder, P6 templates as clean bases.
- **Main risk:** LvProp/property blobs and MSysObjects fields Access checks at open, which can trigger a "repair" prompt.
- **Oracle:** VM TableDefs/Fields/Indexes match a DAO-created twin; Access-side mutation; Compact.
- **Size:** L (8–10 beads, ~1–3 fleet-days).

**P5: relationships + RI/cascade.**
- **Goal:** MSysRelationships rows + FK logical indexes in both tdefs, with index-ownership accounting. Create validates existing data. Edit = delete + recreate in one transaction. jetdb mutations enforce RI and cascade update/delete per grbit (`relationship.rs:50-58`). This lifts P3a's D8 refusal.
- **Depends on:** P4 (tdef writer), P3b (Text keys in MSysRelationships).
- **Main risk:** cascade closure across cycles and composite/null keys, and divergence from Access semantics.
- **Oracle:** jetdb's cascade result == Access's cascade result on the same fixture; a DAO orphan insert fails.
- **Size:** M–L (5–7 beads).

**P6: new DB from templates.**
- **Goal:** create an empty Jet4/ACE12/ACE14 database from a VM-generated, scrubbed template per cohort (generator committed).
- **Depends on:** P1 only, so it can run **now**, parallel with P3a.
- **Builds on:** `WriteSession::from_bytes`, `save`, the P2 fixture-generation pattern (`make-p2-*.ps1`) and its `strings` privacy check.
- **Main risk:** leaking owner SID/user/machine identity, and summary/path properties.
- **Oracle:** VM open + Access-side mutation + Compact per cohort.
- **Size:** M (2–3 beads).

**P7a: form spike (edit an existing form property).**
- **Goal:** change one property of an existing MSysAccessStorage form through P2's non-key LVAL update. VM single-property SaveAsText/LoadFromText differencing learns the `B` field, trailers and DirData/DirDataCopy rules.
- **Depends on:** P2 only; can run **now**.
- **Kill gate:** no repair-free open + Access re-save within ~1 fleet-week → stop forms and report.
- **Main risk:** opaque Blob checksums or duplicated copies that must agree.
- **Size:** M–L (3–5 beads).

**P7b: clone a form.**
- **Goal:** new form = copy of an existing form's storage + a new MSysObjects row (type −32768) + a DirData entry, GUIDs regenerated per P7a.
- **Depends on:** P7a findings + P3b (text-keyed MSysAccessStorage/MSysObjects inserts).
- **Main risk:** cross-references inside the storage tree that still name the original.
- **Oracle:** Access opens both forms independently; editing the clone leaves the original unchanged.
- **Size:** L (4–6 beads).

**P7c: form from scratch.**
- **Goal:** the fixed initial contract in `docs/write-plan.md`: single form, Detail section, listed controls, no code.
- **Builds on:** P7b serialization + Access-generated reference defaults.
- **Kill gate:** contract not met within ~1 fleet-week after P7b.
- **Main risk:** Blob/TypeInfo/printer defaults.
- **Oracle:** normalized SaveAsText equals an Access-built twin.
- **Size:** 1–2 fleet-weeks.

**P7d: code-behind.**
- **Goal:** MS-OVBA compression, VBA project rewrite, invalidate the `_VBA_PROJECT` p-code cache.
- **Kill gate at start:** a VBA project rewrite must compile in Access within the spike.
- **Builds on:** the read-side `vba.rs` decompressor (invert it).
- **Main risk:** p-code/version caches Access trusts over source.
- **Oracle:** the module compiles, and an event fires in a VM run with code enabled for that fixture only.
- **Size:** 1–2 fleet-weeks.

**P8: CLI / wasm / docs.**
- **Goal:** per shipped phase, CLI surface + EN/JA docs. That is P3a's B8 for P3a; P4 adds `jetdb ddl`-style subcommands; P6 adds `jetdb new`. Once: wasm write (bytes out of `Cursor<Vec<u8>>`; jetdb-wasm cache clear on generation, `jetdb-wasm/src/lib.rs:30-36`).
- **Depends on:** C0, because the wasm tests have never run.
- **Main risk:** wasm caches serving stale catalogs after a write.
- **Size:** M per shipped phase; wasm write M once.

**Program size:** P3a about 2–3 fleet-days. P3b 1–2 fleet-weeks. P4 + P5 about 1 fleet-week. P6 about 0.5 fleet-day. P7a–P7d 3–6 fleet-weeks (discovery-driven, three kill gates). Remaining program total ≈ **5–9 fleet-weeks**, plus VM queue time and user decisions (C0, kill-gate calls).

## Round-1 adjudication (v1 → v2)
R1 used blind Opus (generic) + 3 Sonnet lenses (Feasibility, Completeness, Scope) + a comprehension probe. All runs were `claude-run --role review` with rc 0. No P0. Each finding was checked against the code before admission.

| Finding | Source | Verdict | Fold |
|---|---|---|---|
| B1 fixtures used by B5/B6 but no DAG edge | Opus F1, Feasibility #1 | accepted | edges B1→B5/B6; `k_auto_noidx` fixture; DAG + order |
| IGNORE_NULLS count-only rule can pass a wrong set | Opus F2 | accepted | Semantics 7 entry rule + test |
| B0 asserts `pc ∈ {0, cp}`; 22 corpus leaves are shorter | Opus F3, Feasibility #2 (verified: `V2010/macroGeneratedTestV2010.accdb` p197) | accepted | E2 restated; B0 asserts an upper bound on leaves |
| Node rule stated per level, subtree-last, 0-entry last node page | Opus F4 | accepted | Semantics 3 + `build_rebalances_last_node_page` |
| Checker sharing `index_entries` loses independence | Opus F5 | accepted (does not relitigate D5: primitives still shared) | D5 clarified; B4 writer-only |
| `refuse_table(Insert)` refuses every AutoNumber; null check before assignment | Opus F6 (verified `edit.rs:223-234`) | accepted | Semantics 9 order; Semantics 10 `refuse_table` change |
| `checked` defined by a counter branch | Opus F7 | accepted | explicit definition |
| Relationship read skips rows silently; case-sensitive names | Opus F8 (verified `relationship.rs:86`) | accepted | Semantics 1 + 2 tests |
| `set_global_free` / `map_remove` silent no-ops | Opus F9 | accepted | Semantics 11 guards + test |
| Map-host page rewrite refuses for another table's inherited finding | Opus F10 | accepted | Refusals row (fail-closed) |
| Page-1 bytes + file size not named as conserved | Opus F11 | accepted | Conserved resources |
| Node chain unchecked by the walker | Opus F12 (verified: only the leaf chain is checked) | accepted | `node_chain_ok` in `checked` |
| `IndexScope` not `#[non_exhaustive]` | Opus F13 | accepted | API sketch |
| `?` before rollback; panic | Opus F14 | accepted | scope guard + panic test |
| `serialize` emits stale indexes for a key-dirty session | Opus F15 | accepted | Semantics 5 doc note |
| Digest inputs / `None` digest could add refusals | Opus F16 | accepted | Semantics 4 + full P2 suite in B5 |
| Hot files missing `fsck.rs`, baseline | Opus F17 | accepted | Program DAG |
| Citation slips | Opus F18, Feasibility | accepted | fixed |
| `tests_place.rs` callers of `gate`/`serialize` missing | Completeness #1 | accepted | B2/B5 file lists, blast radius |
| Multi-id key shift falsely refused | Completeness | accepted | Semantics 9 + test |
| No inventory of P2 tests that flip | Completeness | accepted | B7 inventory |
| C0 + CI fix beads gate B9 and the P3a bar | Scope #1 | accepted in part. The user chose the trigger (2026-12-11), so C0 stays as requested work, but it is decoupled | C0, B9, DAG, Verification |
| Mask end inclusive/exclusive; page order | Probe | accepted | Semantics 3 cites `btree.rs:93-125` |

Probe paraphrase matched the intent; no misreading changes what gets built.

## Round-2 adjudication (v2 → v3)
R2 (fresh Sonnet, rc 0) found 2 P1s and no P0. Both were accepted.

| Finding | Verdict | Fold |
|---|---|---|
| F1: "unique indexes repeat all-null keys" rests on 2 `_temp` tables (verified `write-format-notes.md:140`); a wrong rule fails open | accepted | K4, Semantics 9, OQ6: all-null keys collide in unique non-IGNORE_NULLS indexes; B1 `unique_allnull_probe` can lift it; B7 tests |
| F2: `k_wide` (2 DOUBLE + LONG, 15 000 rows) probably stays at level 1 (about 112 leaves fit one node) | accepted | B1: 8 DOUBLE + LONG key, sizing shown, script asserts level ≥ 2 |

## Round-3 adjudication (v3 → v3.1)
R3 (fresh Sonnet, rc 0) found 1 P1 and no P0. The reviewer explicitly re-checked the page parser, the walker's subtree-last rule, scope rollback, the session state and the IGNORE_NULLS evidence, and found them consistent.

| Finding | Verdict | Fold |
|---|---|---|
| R3-1: done-checks pass several bare test filters; `cargo test` rejects the 2nd (`unexpected argument`) | accepted (verified: `cargo test -p jetdb --features write --lib -- zz_a zz_b` runs) | "Rule for every brief" + every done-check now puts the filters after `--`; the filter lists were widened to cover each bead's named tests |
| (own find) B1's `strings -el` does not exist on macOS | fixed | UTF-16LE + latin-1 scan |

## Review verdict
- verdict: NO-BLOCKERS (at the 3-round cap; see note)
- gated-by: R3, a fresh `claude-run --role review` Sonnet run with no history (rc 0): 0 P0. Its single P1 was mechanical (test-command syntax, no design content). It was folded and verified by running the corrected command. It was not re-gated by a 4th round, per the plan-review 3-round cap.
- rounds: R1 Opus + 3 Sonnet lenses (0 P0, 10 P1-equivalent, all folded) → R2 Sonnet (2 P1, folded) → R3 Sonnet (1 mechanical P1, folded).
- contract-version: 3
- date: 2026-12-11
- comprehension-probe: 1 gap fixed (mask end semantics) (trial to 2027-01-15)
- open P2 backlog: none. Every R1 P2 was folded.
- disclosure: the planner run (`claude-run --role plan`) exited rc 3 (tree-changed: `target/`, a build directory; `git status` clean apart from `.serena/`). Its output was used rather than rerun.

## Amendments after B1 (2026-12-11)
- **Semantics 9 / K4 / D6 / OQ6:** B1's probe recorded `accepted` for both a repeated all-null key and a repeated partial-null key in a unique index without IGNORE NULLS, on Jet4, ACE12 and ACE14. B7 therefore lets keys with a null column repeat: only keys with no null column can collide. PK and Required-index columns still refuse nulls. The checker follows (B7): fsck's `repeated_key` passes a repeat whose rows have a null key column, so a rebuilt unique index holding one is still `checked` and passes the gate.
- **Semantics 10 (Random AutoNumber):** the DAO-built `k_random` stored no `DefaultValue`, has the same column flags as an incremental AutoNumber, and Access numbered it 1..5. No file marker for Random is known (`docs/write-format-notes.md` §P3 fixtures). B6 keeps refusing an AutoNumber column with any `DefaultValue` and relies on the counter-below-column-max refusal to stop a real Random table. `autonumber_refuses_guid_and_random` becomes `autonumber_refuses_guid_and_random_like`: a GUID AutoNumber (`k_guidauto`) and a table whose column max exceeds the counter.
- **B1:** `k_wide` has 3 000 rows, not 15 000; `p3_fixtures_open_and_select` asserts its root level ≥ 2 on every cohort.

## Amendments after B9 (2026-12-12)
- **E6 / D10 / Semantics 7:** after Access's own deletes, a node entry can stay **above** the last entry of its child (and below the first entry after it). fsck of the Access-mutated B9 outputs raised `IndexNodeEntry` Errors for these, which would have made every table Access had deleted from refuse key edits. The walker now accepts last of child ≤ node entry < first entry after the child, counts the entries above as `stale_separators`, and `checked` requires zero of them, so a rebuilt index still has exact node entries (K2 unchanged). Evidence: all 43 such entries in the 6 mutated files name a row Access deleted. Tests: `node_entry_below_the_last_entry_of_its_child`, `node_entry_not_below_the_first_entry_after_its_child`, `stale_node_entry_is_no_finding_but_not_checked`, `stale_node_entry_keeps_table_keyable_and_rebuild_makes_it_exact`.
- **B9 check script:** expected Yes/No order puts Yes first (Access stores Yes as −1); Currency keys are sought as `Double` (a `Decimal` or `CurrencyWrapper` lands on a wrong row), the Currency extremes with `<=`/`>=`; −0.0 is built from its bits; ORDER_MUT compares with the indexes Access rebuilt in Compact. Details in `docs/vm-runs/2026-12-11-p3a-verify.md`.
