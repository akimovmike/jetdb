# Phase P5 plan: relationships, referential integrity (RI), cascade

**Bottom line:** split P5 into **P5a** and **P5b**, and do **P5a first**.

- **P5a** (RI + cascade over existing relationships) writes no catalog rows. It lifts the refusal that blocks every real database that has an enforced relationship. The corpus already holds cascade-delete and cascade-update relationships in all three cohorts (`indexTestV2003/2007/2010`), so P5a can be proven without catalog writes.
- **P5b** (create / delete / edit a relationship) reuses P5a's RI checker to validate existing data. It also needs a byte oracle that the corpus only partly holds. It ships behind its own VM kill gates.

---
contract-version: 4 (v3 + R3 fold: Malformed never Error, synthetic closure tests + skip counter, batch delete refuse-by-default, strict counterpart scan)
parent: docs/write-plan.md (phase P5); previous phase: docs/write-plan-p4.md
---

## Context

P4 is closed (`f07b173`). Today `keyable_with` refuses insert, delete and key update on any table that has a foreign-key (FK) logical entry, or that is either side of a relationship enforcing RI. An unreadable MSysRelationships row makes every table refuse (`session.rs:740-792`). A non-key update is allowed today only because of a premise: every RI column sits in a real index (`tests_edit.rs:27-103`, `edit.rs:1241-1243`).

### Scope decision

| Candidate | Decision | Why |
|---|---|---|
| **P5a**: RI enforcement on insert, key update and delete for user tables in **existing** relationships. Explicit opt-in cascade delete / cascade update, with closure, cycles, composite keys, NULLs and a report of what cascaded. Strict relationship model. New fsck orphan check + gate rule | **IN, first** | No catalog writes. Oracles exist in 3 cohorts (F12). Lifts the refusal users hit. P5b's "create checks for no orphans" reuses its checker. |
| **P5b**: create a relationship (MSysRelationships rows, MSysObjects Type 8 row + ACEs, FK logical entries in both tdefs, a new child real index when needed); delete it; edit = delete + recreate in one staged scope | **IN, second, behind V1 kill gates K-B1 (create) and K-B2 (delete)** | Needs byte facts the corpus only partly holds (the `.rX` naming, the Type 8 Id rule, composite rows, whether an index is reused, what delete drops) → VM probe V1(b). |
| Cascade-to-null (Jackcess `0x2000`, inferred), "inherited" `0x4`, unknown grbit bits | **refused** | Unproven. |
| Not-enforced (`0x2`) relationships | P5a: no RI work (ignored, as today). P5b create: **refused** | Nothing to enforce; no value for the phase goals. |
| Join-type bits `0x0100_0000` / `0x0200_0000` | P5a: allowed (they do not change RI). P5b create: refused unless V1 shows they change nothing else | They only affect the UI join type. |
| 1:1 (`0x1`) | P5a: allowed when V1(a) confirms the same RI and the child FK has a unique index. P5b: refused by default | Low demand. |
| CLI | **No new flag.** `jetdb edit delete/update` calls the non-cascading API, so it never cascades silently; a cascade-needing operation fails with the relationship error and the hint "cascade needs the library `delete_cascade`". `--cascade` belongs to P8 | Keeps the existing `--expect N` meaning (named rows only). |
| Drop table with relationships, relationships to linked tables, system-table relationships (NavPane, F20) | **refused** | Out of scope. X6 already refuses system tables. |

### Design evidence (2026-12-13, measured by the planner unless marked inferred)

Sources:
- `target/release/jetdb export/schema` on the corpus and the fixtures;
- raw tdef bytes via `od -t x1` (Jet4 pages are not RC4-encrypted beyond page 0).

| # | Fact | Source |
|---|---|---|
| F1 | **MSysRelationships has the same schema in Jet4, ACE12 and ACE14:**<br>columns in order: szRelationship T255, grbit Long, ccolumn Long, icolumn Long, szObject T255, szColumn T255, szReferencedObject T255, szReferencedColumn T255;<br>indexes: szObject, szReferencedObject, szRelationship, all Text, IGNORE_NULLS.<br>szObject = child (referencing), szReferencedObject = parent. | `schema -T MSysRelationships` on `indexTestV2003.mdb`, `indexTestV2007.accdb`, `indexTestV2010.accdb`, `p3-ace14.accdb` |
| F2 | One row per column pair. The corpus has **single-column relationships only** (ccolumn = 1, icolumn = 0 on every row). Composite layout (ccolumn = n, icolumn = 0..n-1) is **inferred** → V1(b). | `export MSysRelationships` on all `testdata/V2*` + write fixtures |
| F3 | **grbit values seen:**<br>0 (p3 `fk_rel`, made by SQL `CONSTRAINT … FOREIGN KEY`, `make-p3-fixtures.ps1:69`);<br>2 (`linkerTestV2007` Table1Table2);<br>256 cascade update (`indexTest*` Table3Table1);<br>4096 cascade delete (Table2Table1);<br>4352 both (system NavPane relationships, ~20 files).<br>Never seen: 0x1, 0x2000, join bits. Their meanings are **inferred** from DAO/Jackcess constants. | same export |
| F4 | **A relationship has an MSysObjects row:**<br>Type 8, ParentId 251658243 (the "Relationships" container, Type 3), Name = szRelationship, Flags 0, Owner = the user tables' owner.<br>Id = 0x8000_0000 + n: −2147483648 (p3-jet4), −2147483639 (p3-ace14), −2147483636 / −2147483635 (two consecutive in `indexTestV2010`).<br>The n allocation rule is **inferred** (next free non-table id?) → V1(b). | `export MSysObjects` |
| F5 | **MSysACEs of a Type 8 row** = the Relationships container's ACEs with the inheritable placeholder replaced, FInheritable 0. `indexTestV2010`: container `6f4c 983294 inh=1`, …; each relationship gets `6e49 983294`, long-SID 1048575, `6f49 1048575`. `p3-ace14`: same pattern (`fd90 983294`, …). Same rule as P4 F11 with the other container (**inferred** generalisation; P5b-1 pins it). | `export MSysACEs` |
| F6 | **FK logical entry (28 B, type 2):**<br>`1625 \| num u32 \| real u32 \| side u8 (1 = parent, 2 = child) \| other side's logical num u32 \| other side's tdef page u32 \| cascade_update u8 \| cascade_delete u8 \| 0x02 \| 00000000`.<br>The two sides point at each other: child num 2 ↔ parent num 2, child num 3 ↔ Table3 num 2, p3 child num 1 ↔ parent num 1. | `p3-jet4` pages 39/42; `indexTestV2003` pages 24/27/33 |
| F7 | **Names:** the child entry is named after the relationship (`fk_rel`, `Table2Table1`). The parent entry gets a generated name `.rB` (p3 `k_rel_parent`) or `.rC` (indexTest Table2 **and** Table3), so the letter is not a per-database counter. Rule **unknown** → V1(b). | same pages |
| F8 | **The child gets its own real index on the FK columns**, flags 0x80 (plain), appended in creation order: p3 `k_rel_child` real 1 (pid); indexTest Table1 reals 2 and 3 (otherfk1, otherfk2). Whether Access reuses an existing matching index → V1(b). | same pages |
| F9 | **The parent's FK entry shares the parent's PK real index** (flags 0x89); no new real index on the parent. | p3 page 39 real 0; indexTest pages 27/33 real 1 |
| F10 | **The cascade bytes are written on both sides** and match grbit: Table2Table1 dels = 1 in Table1 and Table2; Table3Table1 ups = 1 in Table1 and Table3; `fk_rel` 0/0. The census (P5a-1) pins this on every file. | same pages |
| F11 | Logical entries and names are sorted by the name's collation key: `.rB` < `pk_relp`; `id` < `PrimaryKey` < `Table2Table1` < `Table3Table1`. `num` keeps creation order (P4 F5 holds for type 2). | same pages |
| F12 | **RI oracles already in the corpus, 0 orphans, no NULL FK:**<br>indexTest Jet4 / ACE12 / ACE14: Table1 (4 rows, ids 0..3, otherfk1 ∈ {0,1,1,2} → Table2.id {0,1,2}, cascade delete; otherfk2 ∈ {10,11,11,13} → Table3.id {10..13}, cascade update; Table3 id 12 has no child);<br>p3 jet4 / ace12 / ace14: `k_rel_child.pid` (10 rows, values 1..5) → `k_rel_parent.id` 1..5, grbit 0. | export |
| F13 | Code: the RI refusal is `keyable_with` (`session.rs:743-766`). Insert (`edit.rs:1124-1131`), delete (`:1171-1173`) and key update (`:1238-1243`) are the three row writers that check `keyable`. A non-key update skips it. | opened |
| F14 | `read_relationships_in` (`relationship.rs:72-93, 139-200`) ignores ccolumn/icolumn, groups rows by name and keeps the first row's flags/tables with only a `log::warn`. RI must not run on that model. | opened |
| F15 | The gate (`fsck.rs:1247-1320`) passes an object-owned inherited finding only when the object is untouched. So a per-orphan finding on the child table would block **any** edit of a child that already had an orphan. A kind-specific rule is needed (like P4's `LvalChainPageShared`, "a save may not add one"). | opened |
| F16 | `WriteError` is `#[non_exhaustive]` (`write/mod.rs:35-56`), so a new variant is additive. | opened |
| F17 | `check_keys` scans every live row of the table per call (`edit.rs:754-775`). An RI scan of the other table costs the same per call. | opened |
| F18 | `insert_internal` + `DdlToken` + `SysTable` (`ddl.rs:33-38`, `edit.rs:1107-1131`) are the only route to system-table inserts. P5b extends `SysTable` with Relationships and adds an internal **delete** (none exists today). | opened |
| F19 | The system NavPane relationships (4352) join system tables only; X6 refuses those (`edit.rs:633-643`). | export + opened |
| F20 | The non-enforced `linkerTestV2007` Table1Table2 (0x2) has no index on Table1.Field1 (`tests_edit.rs:32-35`), so the "RI column ⇒ real index" premise holds only for enforced relationships. | opened |

## Glossary

P1-P4 terms carry over: keyable, rebuild, save scope, gate, inherited, proven set, `DdlToken`, golden-0j, `fit C/X/V`. New:

- **Pointers for readers new to the program:** "program 1-5" = the invariants in `docs/write-plan.md`; I/K/X/Y rows = `write-plan-p3a.md` / `-p3b.md` / `-p4.md` (X6 = system tables refuse public writes, X7 = name equality by encoded text key); `fit C/X/V` = Clarity / Complexity / Verifiability 1-3 per bead; golden-0j = the read-path golden master (`scripts/golden-0j.sh`), which must match its manifest with and without `write`; nocct = the remote box that runs the heavy suites; `1033/0/0` = header sort bytes LCID 1033, variant 0, version 0 (General legacy), `1033/0/1` = General; `big` = a page at or past 512; a junk mask = byte offsets Access leaves uninitialised, skipped in byte compares; terra / Opus / sol = the review models; a bead = one work unit.
- **Rel model:** `write/rel.rs` `Rel { name, child, parent, pairs: Vec<(child_col, parent_col)> ordered by icolumn, grbit, child_fk: logical num, parent_fk: logical num }`. Built from the raw MSysRelationships rows and cross-checked against both tdefs' type-2 entries.
- **Admitted relationship:** a Rel that P5a enforces (the R1 allowlist in Semantics 1).
- **Parent key / child key:** the tuple of the pair's columns on each side. A child key **is checked** only when every column is non-NULL (default; V1(a) decides).
- **Key equality:** equal `keys::encode` bytes per column, ascending, under the **parent** column's sort order. This is the comparison Jet's index lookup makes (Text: case- and width-folded, X7).
- **Closure:** the set of `(table, RowId, change)` reached from the named rows through relationships that cascade.
- **CascadeReport:** `{ named: usize, cascaded: BTreeMap<String /*table*/, usize>, rows: Vec<(String, RowId)> }`.
- **Orphan:** a checked child key with no parent row of an equal key.

## Review contract

- **Goal P5a:** jetdb insert, key update and delete on user tables in admitted relationships behave like Jet 4 / ACE under Access 2010:
  - an orphan-making change refuses with `WriteError::Relationship`, and nothing changes;
  - `delete_cascade` / `update_cascade` apply exactly the closure Access would;
  - a non-cascading `delete` / `update` that would cascade refuses;
  - the output passes strict fsck + gate, including the new orphan check;
  - the jetdb result of an operation list equals Access's result on the same fixture (row sets, normalised);
  - Access 2010 DAO on the VM then refuses an orphan insert (3201), cascades through rows jetdb wrote, and Compacts and opens the file.
- **Goal P5b:** `create_relationship(&RelSpec)`, `delete_relationship(name)` and `replace_relationship(name, &RelSpec)` write what DAO `CreateRelation` / `Relations.Delete` write (byte-equal outside a junk mask). Access 2010 lists the relationship in `Relations` with the intended Fields/Attributes, enforces it, cascades through it, deletes and recreates it, Compacts, and opens the file without repair.
- **Invariants:** program 1-5; P1-P3b I1-I5, K1-K6, X1-X9; P4 Y1-Y8. New:
  - **R1 admitted-only.** An RI-affecting row change (insert, delete, key update, an update setting an R5 RI column) on a table in an enforced relationship runs only when **every** enforced relationship touching that table is admitted; other non-key updates are unaffected (Semantics 8, X1):
    - both sides are local user tables;
    - grbit ⊆ {0x1 (after V1), 0x100, 0x1000, join bits};
    - the MSysRelationships rows are consistent (same grbit and tables, ccolumn = row count, icolumn a permutation of 0..n-1);
    - both tdefs carry the FK entries F6 describes, pointing at each other, with cascade bytes = grbit;
    - every pair has an encodable key type and the same sort bytes on both sides;
    - the parent columns are exactly the column set of a unique real index;
    - MSysRelationships has 0 skipped rows.
    
    - every type-2 (FK) logical entry on either tdef maps to exactly one admitted enforced Rel, and every admitted Rel to exactly one entry per side (a bijection): an entry with no row, a 0x2 row with FK entries, or two entries claiming one Rel refuse. The shared raw-tdef model (`tdef_raw.rs` `RawLogicalIdx`) is extended with the F6 fields (side, other num, other page, cascade bytes), not re-parsed in `rel.rs`; a multi-page tdef refuses;
    - pair types are identical `ColumnType` (only AutoNumber Long ≡ Long), with equal sort bytes;
    - 1:1 (0x1): the child FK columns are also exactly a unique real index;
    - `caps::relationships(cohort, header_sort)` admits the cohort; `admitted_for` calls it, and the refusal names the row;
    - the strict `rel.rs` reader maps every MSysRelationships row (a NULL / empty name, table or column row refuses, unlike `relationship_row`'s silent `filter_map`); an inconsistent Rel makes every table named in any of its rows refuse.

    Anything else refuses (`Unsupported`, naming the relationship).
  - **R2 no new orphan.** After every public call, no admitted relationship has an orphan that was not there before the call. The runtime check is a delta over the keys the call touched (child keys written, parent keys removed or changed), run before commit inside the staged scope; fsck `RelationshipOrphan` + the gate rule re-check the whole file at save. An update that leaves an inherited orphan's FK unchanged adds no orphan and passes.
  - **R3 positive scope for destructive cascades.** `delete_cascade` deletes exactly `named ∪ closure`, computed before staging and returned as `CascadeReport`. After applying, assert that the rows that disappeared == that set (debug **and** release). `delete` / `update` never cascade.
  - **R4 all-or-nothing.** A cascade runs in one `staged` scope. Any refusal (a no-cascade relationship met inside the closure, a `KeyViolation` from a cascaded key, a conflicting key target) rolls everything back.
  - **R5 non-key update premise guarded at runtime.** RI columns of a table = the union of the raw `szColumn` / `szReferencedColumn` of every enforced MSysRelationships row naming it (admitted or not) and its real-index columns. Setting any of them takes the RI path; on a table with a non-admitted enforced Rel it refuses (no bypass through a non-key update).
  - **R6 (P5b) catalog consistency.** Every relationship that exists after a P5b call has its rows, its Type 8 row + ACEs and both FK entries; none survives half-deleted. `verify_output` extends to relationships (re-read on the saved bytes).
  - **R8 cascade passes every per-table refusal.** At plan time, every table in the closure runs `Table::load`, `refuse_table`, `require_keyable`, and `refuse_set` for the columns the cascade writes, exactly as a direct call on that table would (validation rules, data macros, linked, system, replication, complex). Any refusal refuses the whole cascade before staging.
  - **R7 (P5b) index ownership.** A real index is removed only if no logical entry (FK or user) refers to it after the delete. Shared real indexes stay (F9: the parent PK always stays).
- **Non-goals:** the CLI cascade flag (P8); cascade-to-null; RI over linked tables; drop table/column; relationships on 1041 catalogs or on tables whose keys are outside the proven set; validation rules / data macros (refused as before).
- **Decisions:**
  - D1: split P5a → P5b.
  - D2: explicit cascade API; `delete` / `update` refuse a cascade.
  - D3: key equality = parent-collation key bytes.
  - D4: orphan check = Warning + "may not add" gate rule.
  - D5: no CLI change.
  - D6: P5a's strict model sits in `write/rel.rs`; the public reader stays unchanged (0j).
  - D7: per-call O(rows) RI scan with a `ponytail:` ceiling. A key-set cache invalidated by generation only if B5's perf test shows a need.
- **Open / challenge:** OQ1-OQ8 below.
- **Blast radius:**
  - `write/session.rs` `keyable_with` (the refusal becomes the R1 allowlist);
  - `write/edit.rs` insert/update/delete + new cascade entry points;
  - new `write/rel.rs`, `write/cascade.rs`;
  - `write/fsck.rs` (2 kinds + gate rule) and `crates/jetdb/tests/fsck_baseline.txt`;
  - `write/mod.rs` (variant);
  - `write/caps.rs` (`caps::relationships`);
  - P5b: `ddl.rs`, `tdef_new.rs`, `edit.rs` (internal delete);
  - docs `lib.md` / `lib.ja.md` / `lib_doc.md`, format notes, `cli.md` / `cli.ja.md` (error text only);
  - `scripts/vm/{probe,verify}-p5*.ps1`.
  
  Read path (`relationship.rs`, `table.rs`) untouched.
- **Actor census: who writes MSysRelationships / FK entries.** Today: nobody in jetdb; Access on the output. P5b: `create_relationship` / `delete_relationship` / `replace_relationship` only, via `DdlToken`. Public insert/delete into MSysRelationships, MSysObjects and MSysACEs stays refused (X6). `create_index` keeps every existing type-2 entry and real section (P4 D5); P5b adds a test that `create_index` on a P5b-created relationship table keeps the cross-pointers.
- **Actor census: row writers RI must mediate:**
  1. `insert` (child side: parent must exist; parent side: free, unless 1:1 → the child unique index already enforces it);
  2. `delete` (parent side);
  3. key `update` (child FK change; parent key change);
  4. non-key `update` (R5 guard);
  5. `jetdb edit` CLI (through 1-4);
  6. `insert_internal` (system rows; assert the target is in no enforced relationship);
  7. `create_table` (new table, no relationship);
  8. `create_index` (no row change);
  9. the cascade engine itself (internal delete/update that re-run keyable + `check_keys` per touched table);
  10. P5b create (reads only; the orphan check);
  11. Access after save (VM).
- **Cohort markers:**
  - `caps::relationships(cohort, header_sort)`: P5a rows Jet4 1033/0/0, ACE12 1033/0/0, ACE14 1033/0/1 and 1033/0/0, each enabled only after a VM PASS. Sequencing (X2): P5a-3 adds `caps::relationships` with every public row **disabled** plus a `#[cfg(test)]` override that admits all four rows, so the P5a-3/-4/-5 tests run before the VM; P5a-6 flips the public rows after its VM PASS, and `relationships_caps_exact_rows` (P5a-6) pins the final rows and that the override is test-only.
  - `caps::relationships_ddl(cohort, header_sort, big)`: P5b, the same keying as `caps::ddl`.
  - 1041 / other → refuse.
- **Conserved resources:**
  - pages (a cascade delete flags rows and keeps their LVAL in place, as P2 delete; the rebuild at save frees surplus index pages);
  - row counts (tdef `num_rows` adjusted per table by the closure counts);
  - AutoNumber counters unchanged by a cascade;
  - P5b: host-page map rows (a new child real index takes one map row; delete frees it per V1);
  - the MSysObjects non-table Id space (F4).
- **Destructive actions with positive scope:**
  - `delete_cascade`: exactly the rows of the closure through admitted cascade-delete relationships from the named ids. Dry run: `delete_cascade_plan`. Refuses when the closure meets a non-cascade relationship with children outside the set.
  - `update_cascade`: rewrites only the child FK columns of rows whose child key equals the old parent key, transitively.
  - P5b `delete_relationship`: exactly that relationship's rows, its Type 8 row + its ACE rows (ObjectId = its Id), its two FK entries, and the child real index **only** when R7 allows.
  - No data rows are touched by a P5b call.

## Semantics

1. **Admission (R1).** `keyable_with(.., relationship_rules = true)` no longer refuses on a type-2 entry or an RI flag. It calls `rel::admitted_for(table)`, which returns the admitted Rels touching the table, or `Err(why)` naming the first non-admitted one. A non-enforced (0x2) Rel is ignored, as today. A skipped MSysRelationships row → every table refuses (unchanged).
2. **Counterpart scans are strict.** Every RI read of the other table (the parent on a child insert or FK update, the children on a parent delete or key update, and every closure level) loads it with `Table::load` and walks its rows with the strict walk `check_keys` uses: an unreadable or skipped row, a row whose key cannot be encoded, or a counterpart table with non-index findings → `Unsupported` naming the table, never a shorter row set. Test: `damaged_counterpart_refuses` (a child table with a skipped row: `delete(parent)` refuses).
2b. **Check a child key.** NULL in any pair column → not checked (default; OQ2/V1(a)). Otherwise encode under the parent sort and look it up in the parent's live rows as the session sees them, including rows inserted or deleted earlier in the same call. An encoding refusal (outside the proven set) → `Unsupported`.
3. **insert(child):** every checked child key has a parent, else `WriteError::Relationship { relationship, table, detail }`. `insert(parent)`: no RI work.
4. **update:**
   - A child FK change → like insert.
   - A parent referenced-key change while children with the old key exist:
     - no cascade → `Relationship`;
     - cascade-update → `update` refuses "would cascade; use update_cascade".
   - A case-only Text change (equal key bytes) changes no key → no cascade needed. Whether Access rewrites the children's text anyway → V1(a) OQ4; default: children unchanged.
5. **delete(parent) with children:**
   - no cascade → `Relationship`;
   - cascade → `delete` refuses "would cascade N rows in T; use delete_cascade".
6. **`delete_cascade(table, ids) -> CascadeReport`:**
   - BFS over admitted cascade-delete Rels from the named rows, with a visited set keyed by (table, RowId) (handles self-reference, diamond and cycle);
   - every non-cascade Rel whose parent rows are in the set must have all its children inside the set, else `Relationship`;
   - every touched table must be keyable;
   - stage the deletes per table (the existing delete body without the top-level refusal), adjust row counts, run the R2 check, run the R3 assert, commit.
   
   `delete_cascade_plan` = the same without staging; it returns a `CascadePlan` (per table, the canonical `RowId`s: a row's header slot, so a moved row is one id). `delete_cascade(table, ids, &plan)` takes that plan and refuses with nothing changed if the closure it computes differs (the caller's bound on a destructive scope, like `expect_rows`). R3 is measured from the rows the apply flagged deleted per table plus the tdef row-count deltas, never a full-table diff. Children are found per level through one hash of child keys per Rel per call (O(rows) per level, not parents × children).
   - Plain `delete` with several ids where a named parent has a child also named in the call, a self-referencing row deleted with itself as its only child, and a self-referencing insert whose FK equals its own new key: **refuse by default** (use `delete_cascade`, or two calls) until V1(a) records what Access does; these ops are in the V1(a) op list and in the K-A switch list, and a switch flips only on the recorded Access result.
7. **`update_cascade(table, ids, set) -> CascadeReport`:**
   - the closure maps (child table, RowId) → new FK values: the parent's new referenced values, written as the parent's new stored values (OQ4);
   - it recurses when the rewritten child columns are referenced by a further cascade-update Rel;
   - a row targeted twice with different values → `Unsupported("conflicting cascade")`;
   - `check_keys` runs per touched table on the rewritten rows (a cascade can create a duplicate → `KeyViolation`, everything rolls back);
   - a non-cascade Rel met → `Relationship`.
8. **Save:** every touched table's owned pages are dirty → `rebuild_indexes` already picks them (C1). fsck adds:
   - `RelationshipOrphan` (Warning; object = child, detail = relationship + count of orphan rows per key; one finding per (rel, key));
   - `RelationshipUnchecked` (Unchecked; a Rel fsck cannot model: unknown bits, unencodable key, inconsistent rows);
   - `RelationshipMalformed` (Warning, never Error: FK entries do not match the rows. A field file outside the corpus may carry one, and an Error would refuse every save of that file, contradicting X1; it follows the X1 inherited-same-relationship gate rule. Test: `rel_malformed_on_untouched_table_does_not_block_save`).
   
   One `RelationshipOrphan` finding per relationship (object = child, detail = relationship name, orphan row count, first 5 orphan keys), so a damaged file cannot flood `MAX_FINDINGS`. System relationships (either side a system table) and non-enforced (0x2) ones are skipped: no finding of any kind, so `fsck_baseline.txt` changes only for real orphans.

   **Non-admitted enforced relationships (X1).** A table in one refuses only RI-affecting writes: insert, delete, key update, and any update setting an R5 RI column. A non-key update of other columns passes, as today. `RelationshipUnchecked` and `RelationshipMalformed` are left out of `non_index_findings`, like `RelationshipOrphan`, so they do not make `refuse_table` refuse the whole table. Their gate rule: an output finding passes if the source has the same kind for the same relationship, whether or not the table was touched; a new one refuses. Tests: `nonkey_update_on_unadmitted_rel_table_passes` (non-RI column, saves), `ri_write_on_unadmitted_rel_table_refused`, `rel_unchecked_inherited_passes_gate`, `rel_unchecked_added_refused`.

   Gate rule for `RelationshipOrphan`: it passes if the source has a finding for the same relationship with an orphan count ≥ the output's, whether or not the object was touched. `Table::load`'s `non_index_findings` leaves out `RelationshipOrphan` (it would otherwise make `refuse_table` refuse every write to the child, even the delete that repairs it); R2's delta check covers that table instead. Test: `delete_orphan_child_repairs` (a child with an inherited orphan: deleting the orphan row saves, the finding drops; inserting a new orphan refuses). Every other new kind follows the existing rules.
9. **P5b create:**
   - validate the spec: name rules OQ6; both tables local, user, keyable-rebuildable; the pairs exist; types match (Long↔Long incl. AutoNumber Long; Text↔Text with equal sort; sizes per OQ7); the parent columns = exactly a unique real index's column set; no existing relationship with the same name (case-insensitive) or the same Type 8 name; the existing data has 0 orphans; both tdefs stay single-page;
   - then in one staged scope: MSysRelationships rows (icolumn order), MSysObjects Type 8 row + ACEs (`DdlToken`), the child real index if V1 says one is needed (built at save like `create_index`), the FK entries on both sides (F6, names F7, sorted F11).
   
   `RelSpec.created: f64` is required (Access date for DateCreate = DateUpdate; the library reads no clock, as P4 G6). Owner = the MSysDb Owner (P4 F10), admitted only on a positive per-file marker: every existing Type 8 row's Owner and ACEs equal the F4/F5 derivation (zero Type 8 rows: the container + placeholder markers alone, as P4 Y3); V1(b) adds a base whose tables have different owners to pin the rule; otherwise refuse.
   DDL state: `WriteSession.ddl` gains relationship deltas (per table: FK entries added or removed, the child real index added); they are written only after the `staged` call returned Ok (P4 Y8), the new child index joins the save's `rebuilt` set (Y5), and `verify_output` checks them. Tests: `rel_ddl_rolls_back_each_step` for create, delete and replace (pages and `ddl` equal the pre-call state after each fault; a follow-up valid call + save passes).
   Delete: the reverse, applying R7. Replace = delete + create in one scope; if the create fails, the delete is rolled back too.

## Beads

Every bead brief demands the exact test/build command and its output in the report. Golden-0j is re-run at every orchestrator nocct gate (default + `write`).

| Bead | What | Files (lane) | Tests (names) | Done-check | Size | fit |
|---|---|---|---|---|---|---|
| **P5-00** | **CI fix first (CI run 49157983419 red at `f07b173`).** Clippy on stable Rust 1.100.1 flags `needless_range_loop` at `write/tdef_new.rs:821`; our gates run 1.97 and missed it. Rewrite the loop as a zip of `col_nums` with `idx.cols`, then pad the unused slots. Add a `clippy-stable` step to the nocct gate script (`rustup run stable` in the container, or a `rust:latest` image) so newer lints are caught before a push. Then commit; push `feat/write` only after the user's explicit OK, asked separately before the push (not implied by plan approval); watch CI until green. | `write/tdef_new.rs`, scratchpad gate script | existing `tdef_new` tests | stable clippy `-D warnings` with and without `write` clean + CI run green | S | C3 X1 V3 |
| **P5-0** | Golden-0j on pre-change code (HEAD after P5-00) + plan commit | docs only | — | nocct gate: `golden-0j: matches manifest` both ways | S | C3 X1 V3 |
| **P5-V1** | **VM probe, first, in parallel with P5a-1.**<br>(a) RI zoo fixtures `p5-{jet4,ace12,ace14}` via DAO: no-cascade, cascade delete/update, 3-level chain, diamond, self-ref, a cycle (record whether Access lets you create it), composite (Long+Text) with partial NULLs, Text FK with case/width/accent/trailing-space variants, 1:1, cascade into a no-cascade grandchild, a multi-page Memo in a cascaded child.<br>An op list (~40 ops), each in `BeginTrans … Rollback` on a fresh copy, records error number or resulting row sets → `p5-ri-oracle.tsv` (**committed**, small text) + `docs/vm-runs/…-p5-probe.md`.<br>(b) catalog diff on copies of a base: DAO `CreateRelation` single / composite / each grbit / with an existing plain and unique index on the child FK / two relationships on one parent / self-ref / SQL `CONSTRAINT`. Then `Relations.Delete`, then recreate. Snapshots base / after-create / after-delete / after-recreate. Mac census of changed pages, all system tables (MSysObjects, MSysACEs, MSysRelationships, MSysNavPane*, others), tdef bytes, page 0.<br>Each base uses the P4 style: baseline census, DAO-hidden tables. | `scripts/vm/make-p5-fixtures.ps1`, `probe-p5.ps1`, `docs/vm-runs/`, fixtures gitignored except the TSV | `p5_probe_census` (in `tests_rel.rs`, P5b-1 lane) | `vmrun.sh probe-p5.ps1` EXITCODE 0 + report | M | C2 X2 V3 |
| **P5a-1** | Strict Rel model + census: `rel.rs` reads the raw rows (ccolumn/icolumn), cross-checks the F6 entries both sides, admission predicate (R1, no enforcement yet: `keyable` still refuses) | `write/rel.rs` (new), `write/mod.rs` (mod line), `write/tests_rel.rs` (new) | `fk_entries_match_msysrelationships_census` (every corpus + fixture Rel: side bytes 1/2, cross nums/pages, cascade bytes == grbit, F11 order); `rel_rows_consistency_census`; `rel_refuses_inconsistent_rows` (synthetic: flags differ, icolumn gap, missing FK entry); `rel_names_case_insensitive` | `cargo test -p jetdb --features write -- rel::` + full lib+write | M | C3 X2 V3 |
| **P5a-2** | RI checker + fsck kinds + gate rule + baseline | `write/rel.rs` (checker fns), `write/fsck.rs`, `write/fsck/` if split, `tests/fsck_baseline.txt`, `write/tests_rel.rs` | `orphan_check_corpus_zero` (F12 files: 0 orphans); `orphan_synthetic_detected` (byte-patch a child FK → finding); `orphan_inherited_passes_when_not_grown`; `orphan_added_refused` (TEETH: fails without the gate rule); `orphan_count_grown_refused`; `rel_unchecked_for_1041`; `text_fk_equality_by_key` (case variant = match) | `cargo test … --features write -- fsck rel::` + `fsck_matches_baseline` | M | C2 X2 V3 |
| **P5a-3** | Enforcement without cascade: lift the refusal via R1, `WriteError::Relationship`, R5 guard, `delete` / `update` refuse a cascade, `insert_internal` assert | `write/session.rs` (`keyable_with`), `write/edit.rs`, `write/mod.rs`, `write/tests_rel_edit.rs` (new) | On p3 fixtures + indexTest copies: `child_insert_orphan_refused`, `child_insert_null_fk_ok`, `child_insert_existing_parent_ok`, `parent_delete_with_children_refused_no_cascade`, `parent_delete_childless_ok` (Table3 id 12), `delete_refuses_cascade_needed`, `update_refuses_cascade_needed`, `child_fk_update_missing_parent_refused`, `nonkey_update_of_rel_col_takes_rel_path` (R5 TEETH), `unadmitted_flag_refuses` (0x2000 synthetic), `failed_call_byte_identical`, `jetdb_sample_two_rels_one_child` (`testdata/jetdb-sample.accdb`), `jet3_relationships_refused` (`nwind.mdb`), `nonkey_update_fk_with_unadmitted_rel_refused` (R5), `type2_entry_without_row_refused`, `child_with_validation_rule_refuses_cascade` (R8); the old `refuses_rel_table_case_insensitive` re-pointed | `cargo test … --features write -- rel_edit` + full lib+write + `-p jetdb-cli --features write` | M | C3 X2 V3 |
| **P5a-4** | Cascade engine + plans + CascadeReport | `write/cascade.rs` (new), `write/edit.rs` (internal delete/update bodies split out), `write/session.rs` (pub fns), `write/tests_cascade.rs` (new) | `cascade_delete_indextest_*` (3 cohorts), `cascade_update_indextest_*`, `cascade_multi_level`, `cascade_diamond_once`, `cascade_self_ref_subtree`, `cascade_cycle_terminates`, `cascade_meets_no_cascade_refused`, `cascade_update_dup_key_rolls_back`, `cascade_conflict_refused`, `cascade_plan_equals_apply` (R3), `cascade_fault_everywhere` (reuse `fault_everywhere`), `cascade_lval_child_saves` (multi-page Memo), `cascade_perf_bound` (5k parents × 20k children under a stated limit), `cascade_update_child_fk_in_child_pk`, `delete_cascade_plan_mismatch_refused` | `cargo test … --features write -- cascade` + full | M-L | C2 X3 V3 |
| **P5a-5** | Oracle replay + caps rows + docs: replay `p5-ri-oracle.tsv` on the p5 fixtures through the API, compare outcome classes (OK + row set / refused) exactly; `caps::relationships`; lib.md/ja + lib_doc.md section "Relationships"; format notes; cli.md/ja error line | `write/tests_rel_oracle.rs` (new), `write/caps.rs`, docs | `ri_oracle_replay_{jet4,ace12,ace14}`, `relationships_caps_exact_rows`, doc tests | `cargo test … -- rel_oracle caps` + `scripts/quality-check.sh` | M | C3 X2 V3 |
| **P5a-6** | **VM verify P5a.** Emitter `emit_p5a_vm_outputs`: on p5 fixtures + indexTest V2003/2007/2010 copies, jetdb inserts children/parents, cascade-deletes and cascade-updates through Access-written rows, and also writes rows that Access will mutate. Writes `.expect.tsv` + `.base`. `verify-p5a.ps1`: rows == expect; DAO orphan insert → 3201; Access deletes jetdb-written parents → cascades into jetdb-written children and vice versa; Access cascade update; the **same op list run by Access on a pristine copy == jetdb output** (normalised row sets); Compact; `Access.Application` open (AutomationSecurity 3). Mac: fsck on returned copies, no finding count grew | `write/tests_vm.rs`, `scripts/vm/verify-p5a.ps1`, `docs/vm-runs/` | `emit_p5a_vm_outputs` (ignored test), `check_p5a_vm_returns` | VM RESULT PASS on all outputs before + after Compact; report sha-bound | M | C2 X2 V2 |
| **P5b-1** | Catalog-shape census from V1(b): byte oracles (F6 both sides incl. composite, `.rX` rule, child real-index rule, Type 8 Id rule, ACE derivation, composite rows) | `write/tests_rel.rs` | `p5_probe_census`, `rel_aces_derive_from_relationships_container` (corpus + fixtures), `type8_id_rule` | `cargo test … -- p5_probe_census` | S-M | C3 X1 V3 |
| **P5b-2** | tdef writer: add/remove a type-2 entry (+ optional child real section + map row + root) on a single-page tdef; keep every other segment (extends `tdef_new` `rewrite_add_index`) | `write/tdef_new.rs`, `write/tests_tdef_new.rs` | `add_fk_entry_matches_access_bytes` (byte-equal vs the V1 after-create tdefs, outside the mask), `remove_fk_entry_matches_access_bytes` (vs after-delete), `fk_rewrite_corpus_identity` (split/join identity), `create_index_keeps_fk_entries` | `cargo test … -- tdef_new` | M | C2 X3 V3 |
| **P5b-3** | `create_relationship`: validation (Semantics 9), internal insert into MSysRelationships (+ `SysTable::Relationships`), Type 8 row + ACEs, `verify_output` for Rels, `caps::relationships_ddl` | `write/ddl.rs` (+ maybe `write/ddl_rel.rs`), `write/edit.rs` (SysTable), `write/caps.rs`, `write/tests_rel_ddl.rs` (new) | `create_rel_matches_dao` (whole-file catalog diff vs V1 after-create), `create_rel_refuses_{type_mismatch,nonunique_parent,orphans,dup_name,multi_page_tdef,unlisted_caps,0x2000}`, `create_rel_then_enforced` (P5a in the same session), `create_rel_then_cascade` | `cargo test … -- rel_ddl` + full | M-L | C2 X3 V3 |
| **P5b-4** | `delete_relationship` + `replace_relationship`, internal system delete (`DdlToken`), R7 | `write/ddl.rs`, `write/edit.rs` (internal delete), `write/tests_rel_ddl.rs` | `delete_rel_matches_dao`, `delete_rel_keeps_shared_index` (child FK on a column with a user index; parent PK), `replace_rel_atomic` (fault in the create → the delete rolled back), `delete_rel_frees_map_row_per_v1` | `cargo test … -- rel_ddl` + full | M | C2 X3 V3 |
| **P5b-5** | VM verify P5b: DAO `Relations` (Attributes, Fields, Table/ForeignTable), orphan insert 3201, Access cascades through our relationship, Access deletes our relationship and recreates its own, jetdb deletes an Access-made one; Compact; Access open | `write/tests_vm.rs`, `scripts/vm/verify-p5b.ps1` | `emit_p5b_vm_outputs`, `check_p5b_vm_returns` | VM PASS all outputs | M | C2 X2 V2 |
| **P5-Z** | Phase log + qa-gate bundle | docs | — | qa-gate (Verification) | S | C3 X1 V3 |

**Closure tests without fixtures (R3 F2).** The corpus holds only single-column, single-parent relationships, so P5a-4's topology tests (`cascade_multi_level`, `cascade_diamond_once`, `cascade_self_ref_subtree`, `cascade_cycle_terminates`, composite / NULL) run on **synthetic** relationship graphs: in-memory tables built by `create_table` + rows in a session on a p3 fixture copy, with the `Rel` model constructed directly in the test (no catalog write), so they never skip. The V1(a) fixtures add the Access-made versions in P5a-5's oracle replay. Every P5 fixture test that can skip counts its runs, and the nocct gate asserts the count of non-skipped P5 fixture tests (a skipped TEETH test is a red gate, not a green one).

**Builder briefs** add the mandatory stall rule ("never end your turn while your own background job runs"). Fixtures stay gitignored except `p5-ri-oracle.tsv`; tests skip without them (`skip_if_missing!` style).

## DAG

```
P5-00 (CI fix, push) ─ P5-0 ─┬─ P5-V1 (VM) ───────────────┬──────────────┐
      └─ P5a-1 ── P5a-2 ── P5a-3 ── P5a-4 ── P5a-5 ── P5a-6 (VM) ── [P5a closed: phase log, caps on]
                                   (V1(a) needed by P5a-5; P5a-3/-4 use F12 oracles + synthetic graphs meanwhile)
P5-V1(b) ── K-B1 ── P5b-1 ── P5b-2 ── P5b-3 ── K-B2 ── P5b-4 ── P5b-5 (VM) ── P5-Z (qa-gate)
                         (P5b-3 also needs P5a-2 orphan checker)
```

- P5b-1 can run alongside P5a-3/-4 (disjoint lanes: `tests_rel.rs` census section vs `edit.rs` / `cascade.rs`).
- P5b-2 is parallel to P5a-5.
- Serial on `edit.rs`: P5a-3 → P5a-4 → P5b-3 → P5b-4.
- One VM queue: V1 → P5a-6 → P5b-5.

**File ownership:**
- `rel.rs`: P5a-1/2.
- `session.rs`: P5a-3/4.
- `cascade.rs`: P5a-4.
- `fsck.rs` + baseline: P5a-2 only.
- `tdef_new.rs`: P5b-2.
- `ddl.rs`: P5b-3/4.
- `caps.rs`: P5a-3 (function, rows off, test override), P5a-6 (rows on), P5b-3 (`relationships_ddl`).
- docs: P5a-5, P5b-3 (lib docs), P5-Z (phase log).

## Kill gates (V1)

- **K-A (P5a, partial only).** If V1(a) shows a rule we cannot state deterministically, the sub-case is refused, not P5a: composite partial-NULL, Text case/width cascade rewriting, cycles, 1:1. P5a stops entirely only if Access's single-column Long cascade delete/update differs from closure semantics. Then replan.
- **K-B1 (create).** Creating a relationship touches anything outside {MSysRelationships, MSysObjects Type 8 row, MSysACEs rows of that Id, the two tdefs, the new child real index's root + map row, the global/usage maps for those pages}. Or the `.rX` name / Type 8 Id rule is not reproducible from the file. → P5b deferred: P5 ships as P5a, phase log says so, replan P5b with a 2nd probe.
- **K-B2 (delete).** `Relations.Delete` renumbers other real/logical indexes, moves map rows, or leaves state we cannot model. → `delete_relationship` / `replace_relationship` refuse; P5b ships create only (a deviation from the program row "edit = delete+recreate", logged).

- **Partial outcomes are contract amendments, not passes.** Any sub-case K-A refuses, and any P5b part K-B1/K-B2 cuts, is recorded in the `write-plan.md` phase log as a deviation from the P5 row, with the roadmap row left open for it; P5-Z may report P5 closed only for what shipped and lists the rest as deferred. P5a-3/-4 build every V1(a) sub-case (composite partial NULL, Text case cascade, cycles, 1:1) behind a refuse-by-default switch, so a K-A outcome flips a switch rather than reworking code.

## Obligation + failure matrix

| Slice | Must check | Can go wrong | Failure sign | Blocks | Review | inspected |
|---|---|---|---|---|---|---|
| admission (`session.rs:740-792`) | R1 allowlist replaces the refusal | an unknown grbit admitted; a table with a non-admitted Rel admitted because another Rel is admitted | `unadmitted_flag_refuses` | P5a-3 | terra+Opus | y |
| rel model (`relationship.rs:139-200` vs new `rel.rs`) | strict rows, icolumn order | the public reader's first-row-wins hides an inconsistent row | `rel_refuses_inconsistent_rows` | P5a-1 | review | y |
| FK entries (tdef bytes F6) | cross-pointers, cascade bytes | side byte misread (1/2), stale pointer after Compact renumbering (P4 log) | census | P5a-1 | review | y (raw dump) |
| insert/update/delete (`edit.rs:1118-1295`) | RI on all 3 + R5 | non-key update of an RI column slips past (premise only covers enforced, F20) | R5 TEETH test | P5a-3 | review | y |
| cascade closure | positive scope | diamond double-delete → row count off; self-ref loop; delete leaves an orphan in a no-cascade grandchild | `cascade_*`, R3 assert | P5a-4 | terra+Opus | n (new code) |
| row counts (`add_row_count`) | per table | count adjusted for the named table only | `RowCountMismatch` fsck | P5a-4 | review | y (`edit.rs:1214`) |
| index rebuild (`session.rs:496-619`) | every cascaded table rebuilt | a cascaded table not keyable → save refuses late | refuse at plan time | P5a-4 | review | y |
| LVAL of deleted children | P2 behaviour kept | Access frees a shared chain page (P4 bug class) | VM Compact + fsck `LvalChainPageShared` | P5a-6 | review | y (P4 log) |
| text key equality (`keys::encode`) | parent sort | child/parent sort bytes differ; values outside the proven set | `text_fk_equality_by_key`, refusal | P5a-2 | review | n |
| fsck + gate (`fsck.rs:1247-1320`) | orphan rule | inherited orphan blocks unrelated edits / a new orphan passes | `orphan_*` tests | P5a-2 | terra+Opus | y |
| MSysRelationships writes (P5b) | text keys 1033 | internal insert bypasses X6 wrongly / public path opens | `public_insert_msysrelationships_refused` | P5b-3 | review | y (`ddl.rs:33-38`) |
| Type 8 row + ACEs | F4/F5 rule | Id collision, wrong container | `type8_id_rule`, `verify_output` | P5b-3 | review | n |
| tdef rewrite (P5b) | single-page, name order | a real section placed wrong (P4 1de3a98 class) | byte-equal vs V1 | P5b-2 | review | n |
| delete rel / R7 | shared indexes kept | the parent PK or a user index dropped | `delete_rel_keeps_shared_index` | P5b-4 | terra+Opus | n |
| API / docs | EN+JA, lib_doc sync | drift | doc tests, `docs_lib_md_is_the_crate_documentation` | P5a-5 | — | y (P4 log) |
| CLI edit | no silent cascade | the CLI calls the cascade API | `cli_delete_on_cascade_parent_refuses` | P5a-3 | — | y (`jetdb-cli/src/edit.rs:160-175`) |
| perf / hot loop | per-call scan | N inserts × M parent rows quadratic | `cascade_perf_bound` | P5a-4 | — | y (F17) |
| security / VM | fixture code never runs | VBA on open | AutomationSecurity 3 | — | — | y (P4) |
| money / UI | N/A | — | — | — | — | — |

## Invariant → guard map

| Invariant | Test | Prod runtime guard |
|---|---|---|
| R1 admitted-only | `unadmitted_flag_refuses`, `rel_refuses_inconsistent_rows`, `refuses_all_when_relationships_unreadable` (kept) | `rel::admitted_for` inside `keyable` before staging |
| R2 no new orphan | `child_insert_orphan_refused`, `orphan_added_refused` | post-apply orphan check inside the staged scope (error → rollback) + fsck/gate at save |
| R3 positive cascade scope | `cascade_plan_equals_apply`, `cascade_diamond_once` | assert after apply: rows gone == planned set (release too) → `Unsupported` + rollback |
| R4 all-or-nothing | `cascade_fault_everywhere`, `cascade_update_dup_key_rolls_back` | one `staged` scope per call |
| R5 RI columns from the model | `nonkey_update_of_rel_col_takes_rel_path` | update plan checks set ∩ RI cols |
| R6 catalog consistency (P5b) | `create_rel_matches_dao`, `replace_rel_atomic` | `verify_output` on the saved bytes + `RelationshipMalformed` |
| R7 index ownership | `delete_rel_keeps_shared_index` | delete computes the remaining refs before removing a real section |
| program 1-5, P1-P4 invariants | existing suites + golden-0j | unchanged |

## Pre-mortem (lessons run forward)

1. **The P4 bug class: Access mutates our rows and exposes a latent bug.**
   - P5a-6 makes Access cascade-delete children jetdb wrote, incl. multi-page Memo children;
   - jetdb cascades through Access-written rows;
   - Compact, then our fsck on the returns.
2. **The "premise" refusal rots.** R5 replaces the index premise with the model; `relationship_columns_are_real_indexed` stays as a census.
3. **Stale cross-pointers.** P4 found that Compact renumbers real indexes. The census runs on Access-compacted returns too (P5a-6 / P5b-5 `check_*_returns`).
4. **Silent destructive scope.** The CLI default path cannot cascade. The cascade API is separate, dry-run first, report returned, R3 assert.
5. **A gate that is too strict or too loose.** An inherited orphan in a real user DB must not brick edits (count rule). A new one must refuse (TEETH test).
6. **Hot loop.** Per-call parent scans are O(N). `ponytail:` comment + perf test; add a generation-keyed key-set cache only if the bound fails.
7. **Text equality.** Case/width folding mismatch → the V1(a) Text rows decide; values outside the proven set refuse.
8. **Cycle / self-ref infinite loop.** Visited set + conflict refusal; tests.
9. **VM fragility (P4 log: hangs, disk).** Probe and verify in small batches; the one-queue lock; disk check before the VM run.
10. **Junk bytes in FK entries.** The census pins every byte of the type-2 entries in the corpus. A mask only where variance is shown.

## Open questions (defaults)

1. **OQ1** Is the cascade API name / shape fine (`delete_cascade`, `update_cascade`, `*_plan`)? Default: yes.
2. **OQ2** Composite FK with some NULL parts: checked or skipped? Default: skipped (any NULL) until V1(a).
3. **OQ3** Cycles: does Access allow creating them; how does it cascade? Default: P5a walks them with a visited set; P5b create refuses a relationship that closes a cascade cycle.
4. **OQ4** Text cascade update: are children written with the parent's new exact text, including a case-only change? Default: exact parent text; case-only = no cascade.
5. **OQ5** 1:1 (0x1): admitted in P5a? Default: yes if V1(a) shows plain RI semantics.
6. **OQ6** Relationship name rules (length, chars, uniqueness vs other Type 8 names, vs tables?). Default: P4 name rules + case-insensitive unique among Type 8 rows.
7. **OQ7** Type match: Text sizes may differ? Byte/Int vs Long? Default: same `ColumnType`; Text any size, equal sort; numeric exact type, AutoNumber Long ≡ Long.
8. **OQ8** Does Access reuse an existing child index matching the FK columns? Default: always create a new plain real section (F8) unless V1(b) shows reuse.
9. Licence / push: the user decides; every push, P5-00's included, is asked first.

## Sizes (fleet focused clock)

- P5a: 6 beads + V1, **M-L ≈ 1-2 fleet-days** focused.
- P5b: 5 beads, **L ≈ 1-3 fleet-days**.
- Total ~12-13 beads, above the program row's 5-7, which is why the split is proposed.
- Calendar adds VM runs (3 queue slots, each a few hours given the P4 VM speed) and user decisions on OQ1/OQ4 if the defaults are challenged.

## Verification (last step: qa-gate)

- **Every bead:** nocct gate: fmt, clippy with and without `write`, `cargo test -p jetdb`, `-p jetdb --features write` (incl. `fsck_matches_baseline`), `-p jetdb-cli --features write`, golden-0j both ways.
- **Close of P5a and of P5b:** code review (codex terra + the Opus `claude-run` arm) on the range, folded before the VM verify.
- **qa-gate (P5-Z):**
  - **0r:** this plan's `## Review verdict`.
  - **0j:** golden-0j match, default and `write`.
  - **Run-and-observe on the public API:** `emit_p5a/p5b_vm_outputs`; `jetdb schema` shows relationships on the outputs; `export` shows the cascaded row sets; `examples/fsck` shows 0 Errors.
  - **CLI:** `jetdb edit delete` on a cascade parent refuses with the relationship message, and writes no output.
  - **VM:** reports for P5a and P5b, sha-bound; `check_*_returns` show 0 Errors and no finding count grew.
  - **Oracle:** `ri_oracle_replay_*` green.
  - **UI / visual judges:** N/A (no UI).
  - **CLI cascade flag:** N/A (P8).
- **Disclosures to carry:**
  - Windows path tests and wasip1 run only in CI;
  - Access 2016+ untested;
  - fixtures local except the oracle TSV.

## Facts I verified (planner, this session)

- **MSysRelationships schema + 3 Text IGNORE_NULLS indexes**, identical in Jet4 / ACE12 / ACE14 + the p3 fixture: `jetdb schema -T MSysRelationships` (F1).
- **Every corpus and fixture MSysRelationships row**, i.e. the grbit set {0, 2, 256, 4096, 4352} and ccolumn = 1 / icolumn = 0 throughout: `jetdb export` over `testdata/V2*` + write-fixtures (F2, F3).
- **Type 8 MSysObjects rows** under container 251658243 and their ACEs: `export MSysObjects/MSysACEs` on `p3-jet4`, `p3-ace14`, `indexTestV2010` (F4, F5).
- **FK entry layout, side bytes 1/2, cross-pointers, cascade bytes on both sides, `.rB` / `.rC` names, the child's new plain real index, the parent sharing its PK real**: `od` of `p3-jet4.mdb` pages 39/42 and `indexTestV2003.mdb` pages 24/27/33 (F6-F11).
- **0 orphans, no NULL FK** in indexTest ×3 and p3 ×3 (F12).
- **Code:**
  - `session.rs:540-800` (rebuild selection, `keyable_with` refusal, `relationships()` skipped-row check);
  - `relationship.rs:1-200` (flags, reader ignores ccolumn/icolumn, first-row-wins);
  - `edit.rs:1107-1330` (insert/delete/update call sites, staged scopes, delete keeps LVAL) and `:754-775` (`check_keys` scans all rows);
  - `fsck.rs:30-110, 1215-1320` (kinds, gate rules);
  - `write/mod.rs:30-60` (`WriteError` non_exhaustive);
  - `tdef_raw.rs:20-90`; `tests_ddl.rs:470-640` (type-2 census branch);
  - `tests_edit.rs:27-103` (premise test);
  - `jetdb-cli/src/edit.rs` (`--expect`, `--dry-run`, delete/update via `matching_rows`);
  - `scripts/vm/make-p3-fixtures.ps1:68-69` (fixture relationship made by SQL CONSTRAINT).

**Inferred, not measured:**
- composite row layout;
- grbit meanings for 0x1, 0x2000 and the join bits;
- the Type 8 Id allocation rule;
- the `.rX` naming rule;
- the ACE rule for Type 8 rows (pattern matches; P5b-1 pins it);
- whether Access reuses an existing child index.

All of these go to V1(b).

## Disclosures
- Planner: `claude-run --role plan` (headless Opus, fresh context) exited rc 3 (tree-changed: `target/` only, from its own cargo build). Its output was used and not rerun, as in P3b and P4. The orchestrator spot-checked `session.rs:738-768` (the refusal) and the MSysRelationships rows of `indexTestV2003` and `p3-jet4`.

## Plan-review log
- **R1** (2026-12-13; Sonnet `claude-run --role review` + codex sol `high` task + cold comprehension probe, batch `20261213-232453-46556`). No P0.
  - Accepted and folded into v2: Sonnet F1 (inherited orphan would brick the child via `refuse_table`, verified `edit.rs:176-185`, `:926-932` → `non_index_findings` exempts `RelationshipOrphan`, delta check, repair test), F2 = sol P5-02 (type-2 entry ↔ Rel bijection, shared raw-tdef model), F3 (R8: cascade runs every per-table refusal), F4 (R5 from raw rows ∪ index membership), F5 (push is a separate user question); sol P5-01 (partial outcomes are contract amendments), P5-03 (1:1 child unique), P5-04 (Type 8 time, owner, per-file marker), P5-05 (relationship DDL state + rollback tests); P2s folded where cheap: F6 (batch / self-ref / unchanged-orphan semantics, delta R2), F7 (`delete_cascade` takes the plan; R3 measurement; canonical `RowId`), F8 (hash per level), F9 (one finding per relationship; system and 0x2 skipped), F10 (strict reader), F11 (caps inside `admitted_for`), F12 (identical types), F13 = sol P5-06 (4 rows, verified; jetdb-sample, Jet3 tests), F14 (refuse-by-default switches), F15 (child FK in child PK test).
  - Comprehension probe: paraphrase matched the intent; jargon gaps fixed by the pointers line in the Glossary.
- **R2** (2026-12-13; fresh Sonnet `claude-run --role review`, batch `20261213-233653-71050`, $0.42). Paraphrase accurate; it re-ran F1-F12 and the actor census. No P0. Two P1, both accepted and folded into v3: **X1** (`RelationshipUnchecked` / `Malformed` on the child would make `refuse_table` refuse every write, incl. non-key updates that work today → behaviour stated, both kinds exempt from `non_index_findings` with an inherited-same-relationship gate rule, 4 tests); **X2** (`caps::relationships` created in P5a-5 but needed by P5a-3 → created in P5a-3 rows off + test override, flipped in P5a-6).
- **R3** (2026-12-13; fresh Sonnet, batch `20261213-234022-75623`, $0.49). Paraphrase accurate; it re-verified the refusal site, `check_keys`, `non_index_findings`, the gate arms and the indexTest relationships. No P0. Four P1, all accepted and folded into v4: **F1** `RelationshipMalformed` never Error (a field file would refuse every save); **F2** closure topologies have no corpus fixture → synthetic graphs in P5a-4 + a non-skipped-test count in the nocct gate; **F3** invented batch / self-ref delete semantics → refuse by default until V1(a) records Access's behaviour; **F4** counterpart scans strict, damaged counterpart refuses.
  - **Cap reached (3 rounds).** v4 is **not** re-gated. The four fixes tighten refusals or tests (one severity lowered, one behaviour made refuse-by-default, one scan made strict, one test source added) and change no invariant's intent, decision or bead order. Escalated to the user at `ExitPlanMode` per the plan-review protocol.
  - P2 from R3 to the backlog: `update_cascade` has no plan bind like `delete_cascade`.

## Review verdict
- verdict: NO-BLOCKERS through R3's scope, with 4 R3 P1 folded into v4 (refusal/test tightening) and **not re-gated: the 3-round cap was reached, so this goes to the user at ExitPlanMode** (options: approve v4 / ask for a 4th gate / revise)
- gated-by: R2 + R3 fresh Sonnet `claude-run --role review` runs (no history; batches `20261213-233653-71050`, `20261213-234022-75623`); R1 = Sonnet + codex sol `high` + comprehension probe (batch `20261213-232453-46556`)
- contract-version: 4
- date: 2026-12-13
- comprehension-probe: jargon gaps fixed via the Glossary pointers line (trial to 2027-01-15)
- open P2 backlog: see below

## Backlog (P2)
- `update_cascade` takes no `CascadePlan` bind (R3 P2): add `update_cascade(table, ids, set, &plan)` if the destructive-scope review of P5a-4 asks for it.
