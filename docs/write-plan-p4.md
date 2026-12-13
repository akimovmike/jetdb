# Phase P4 plan: DDL (create table, create index on an existing table)

---
contract-version: 4 (v1 + R1 fold: Sonnet R1-R18, sol P4-01..09, comprehension probe; v3 + R2 P4-A baseline + advisor leftovers; v4 + R3 P4-B1/B2)
parent: docs/write-plan.md (phase P4); previous phase: docs/write-plan-p3b.md
---

## Context
P3b is closed (head `79a483a`). Keys now cover numeric, date, money, Boolean, GUID and Text columns in the General and General legacy sort orders. Every system table refuses insert, delete and key update (X6, `edit.rs:140`, `edit.rs:634-643`). P4 adds new objects for the first time.

**Scope decision (minimal, and each item can be proven on the VM):**

| Candidate | Decision | Why |
|---|---|---|
| **Create table**: allowlisted column types, Long AutoNumber, PK / unique / plain / IgnoreNulls / Required indexes, single and multi-column, asc/desc, Text in the header's sort order | **IN** | Access already wrote byte oracles for every field: DAO-DDL tables in the P2/P3 fixtures (F1-F12). Access 2010 already accepted such tables in the P2/P3 runs (F14). DAO `TableDefs`/`Fields`/`Indexes`, Seek, mutation and Compact check it, and so do our fsck and gate. |
| **Create index on an existing user table** (keyable, single-page tdef that stays single-page) | **IN, behind the D1 kill gate** | It reuses the P3a/P3b bulk builder. The unknowns (where the new real section goes, the count block, which host page holds the map row, logical re-sort) are answered by one VM probe (D1). If the probe shows a renumbering or root move we can't model, it is deferred and P4 ships create table only. |
| Drop table | **DEFERRED** (P4b, or with P5) | It is destructive and cascades: MSysObjects row, MSysACEs rows, every page of the table, LVAL chains, nav-pane rows, relationships (P5 territory). The data rule needs its positive cohort pinned first. Nobody asked for it. |
| Drop index | **DEFERRED** | It needs tdef shrink, logical-index/real-index sharing and freeing pages. Low demand. |
| Add column | **DEFERRED** | Existing rows carry fewer columns than tdef +41 (format notes, "Rows as P2 writes them"). Whether Access needs the max-cols / var-offset bump on old rows is unproven. It needs its own probe. |
| Column properties in LvProp (Required, DefaultValue, Description, AllowZeroLength=False, Format, ValidationRule) | **DEFERRED** (a deviation from the program row, `write-plan.md:78`, which names LvProp; D-1 logs it in the phase log) | DAO-DDL tables carry **no LvProp** (F9). The LvProp writer is its own surface (property blob, MR2 format). Consequence: a new Text column has AllowZeroLength unset, so P2 refuses `""` there, as on any DAO-DDL table. |
| Decimal, Binary, fixed-length Text, Hyperlink, GUID/Random AutoNumber, complex/attachment, calculated, BigInt/ExtDate, linked tables, multi-page tdef | **DEFERRED / refused** | Not needed for the minimal provable slice. Binary has P2's fixed-storage read gap (`write-plan-p2.md` F3, not this plan's F3). Random AutoNumber has no file marker. ACE16+ is refused. |
| CLI | **NONE in P4** | qa-gate drives the public library API through the VM output emitter (`emit_p4_vm_outputs`). The read CLI (`tables`/`schema`/`export`) and `examples/fsck` then check the outputs. `jetdb edit create-table` belongs to P8. |

### Design evidence (2026-12-13, measured by the planner)
Sources:
- `target/release/jetdb` (`schema`, `export`) on the fixtures and `testdata`;
- raw page decoding with `python3 -I` (tdef chain, map host page, root page, page-0 header RC4-decrypted with key `c7 da 39 6b`).

Each fact is pinned by a named test, and where a test and this table disagree the test wins: F1, F4-F8 by `dao_tdef_layout_census` (D2) + `new_tdef_matches_dao_bytes` (D3); F2-F3 by `new_tdef_matches_dao_bytes`; F9-F11 by `user_table_owner_is_msysdb_owner`, `user_table_aces_derive_from_tables_container` (D2) + `create_table_catalog_row_and_aces` (D4); F12 by `header_sort_equals_catalog_name_sort`; F13/F15 by `refuses_duplicate_name_*`, `refuses_dirty_msysaces`; F14 by D1 (d) / D7. Sonnet R1 re-measured F1-F15 independently (agrees; exceptions folded below).

| # | Fact | Source |
|---|---|---|
| F1 | **tdef header of a DAO-DDL table, identical in Jet4 / ACE12 / ACE14:**<br>`[0]=0x02 [1]=0x01`, `[2..3]` = free = 4096 − len − 8 (`k_empty` 235→`0d 0f`, `p2_types` 634→`7e 0d`, `p2_keyed` 319→`b9 0e`), `[4..7]` next = 0, `[8..11]` len, `[12..15]` = **1625** (Jackcess MAGIC_TABLE_NUMBER), `[16]` rows 0, `[20]` autonumber 0, `[24]` = **0x01**, `[40]` = **0x4E** (user table), `[41]` max cols = `[45]` num cols, `[43]` var cols, `[47]` logical count, `[51]` real count, `[55]` owned `pg_row` = (T+1, row 0), `[59]` free `pg_row` = (T+1, row 1).<br>Bytes 28..39 are often junk (`31 00 35 00 2d 00 30 00` = UTF-16 "15-0", `ff ff ff ff`), so Access leaves them uninitialized. | `p3-*` `k_empty` (pages 33 / 114 / 124), `p2-*` `p2_types` / `p2_keyed` / `p2_textkey` |
| F2 | **Column descriptor (25 B):**<br>`[0]` type, `[1..4]` = 1625, `[5..6]` col_num, `[7..8]` var index for a variable column (a fixed column holds the count of variable columns before it), `[9..10]` col index = col_num, `[11..14]` **header sort bytes for every non-Decimal column** (ACE14: `09 04 00 01`; Jet4/ACE12: `09 04 00 00`; Decimal: precision, scale), `[15]` flags, `[16]` ext flags (0x01 = `WITH COMPRESSION`, 0 otherwise), `[17..20]` 0, `[21..22]` fixed offset, `[23..24]` length.<br>Flags: Bool/Byte/Int/Long/Single/Double/Currency/DateTime **0x03**, AutoNumber Long **0x07**, Text/Memo/OLE **0x02**, **GUID 0x02** (DDL stores GUID as a variable column).<br>Lengths: Text = 2×chars (255→`fe 01`, 20→`28 00`), Memo/OLE 0, GUID 16, Bool 1.<br>Fixed offsets pack in column order with no alignment, and **Boolean takes no fixed byte and its fixed-offset field is always 0, wherever it sits** (cBool 0, cByte 0, cInt 1, cLong 3, cSingle 7, cDouble 11, cCur 19, cDate 27; in `k_auto` a mid-table Boolean has offset 0 after 24 fixed bytes and the next column sits at 24, so a running-offset implementation is wrong). Ext flags: DAO-DDL writes 0; `p2_types` Text/Memo carry 0x01 (`WITH COMPRESSION`), so the D3 byte compare uses a spec with compression only where the oracle has it, and P4 never sets it (G1). | `p2_types` jet4 + ace14 |
| F3 | **Names:** u16 byte length + UTF-16LE, uncompressed, for both columns and indexes. | all dumped tdefs |
| F4 | **Real-index section (52 B):**<br>`[0..3]` = **1923**, 10 slots (u16 col, 1 order byte: 0x01 asc / 0x00 desc), unused slots `ff ff` + **junk order byte**, `[34]` map `pg_row` (T+1, row 2+i), `[38]` root page, `[42..45]` junk, `[46]` flags: **PK 0x89, unique 0x81, IgnoreNulls 0x82, Required 0x88, plain 0x80**, `[47..51]` 0.<br>Real sections are stored **in creation order** (the PK first). | `k_auto` jet4 + ace14 |
| F5 | **Logical index (28 B):** `1625, num (creation order), real num, 00, ff ff ff ff, 00000000, 04, 04, type (01 = PK, else 00), 00000000`. The `04 04` appears on every DAO logical index in 3 cohorts. **Logical entries and their names are stored sorted by name** (`ix_b, ix_d, ix_m, ix_n, ix_nd, ix_si, pk_auto`), while `num` keeps creation order. The order is **not** ASCII-uppercase: the corpus has `Users2_9_idx` < `Users2CID_0` (`fixedTextTest*`, 4 cohorts) and `I_MSP_PROJECTS` < `I_PROJ_NAME`, i.e. `_` before letters, as in the General / General legacy text key. Working rule: **sort by the catalog collation's text key of the name** (P3b `keys::encode`), D2 checks it on every corpus single-page tdef, D1 (a) on mixed-case + `_` + digit names. | `k_auto` jet4 + ace14 |
| F6 | **Count blocks** (12 B per real index) are 0 on a new empty table. Access raises `+4` as it inserts. Loose statistics; P3a never writes them. | `k_empty`, `k_auto` |
| F7 | **Tail** = the LVAL list, `u16 col, owned pg_row, free pg_row` per Memo/OLE column, then `ff ff`. The LVAL maps take rows 2+R… of the host page (indexes first, then LVAL), e.g. `p2_keyed`: index map row 2, `note` rows 3, 4. tdef length = 63 + 12R + 25C + Σ(2+2·|col name|) + 52R + 28L + Σ(2+2·|idx name|) + 10M + 2 (checked: `k_empty` = 235). | `p2_types`, `p2_keyed` |
| F8 | **Pages Access allocates for a new table:**<br>T = tdef.<br>T+1 = **map host**: data page, owner 0, bytes 8..11 zero, rows of **69 B** each = inline map `[00][start 0 u32][64 B bitmap]`, one row per map (owned, free, each index, 2 per LVAL column).<br>T+2… = one **empty root leaf** per real index (type 4, free 3616, owner T, all pointers 0), each root's bit set in its index map row.<br>**No data page** for an empty table (owned map empty). The tdef page sits in no usage map.<br>Shown only for T < 512. For T ≥ 512 the corpus has only post-growth tables (`p3b-ace14` T=4589: index maps start 4584 = `T & !7`, owned map start 4600, free map 6168, row lengths 229-265 B; `p3b-jet4` T=3513: start 3512), so the start of a **new** table's maps on a big file is unmeasured → D1 base (e) measures it. | `p3-*` pages 34-35 / 115-116 / 125-126 |
| F9 | **MSysObjects row of a DAO-DDL table, all cohorts:**<br>`Id` = **tdef page** (fsck derives the page as `Id & 0xFFFFFF`, `fsck.rs:259`); `ParentId` = 251658241 (the `Tables` container, Type 3); `Type` 1; `Flags` 0; `DateCreate` = `DateUpdate`; **`LvProp` NULL** (only `k_guidauto` / `k_random`, which have column properties, carry one); Database/Connect/ForeignName/RmtInfo*/Lv/LvModule/LvExtra NULL.<br>Non-table objects get Ids `0x8000_0000 + n`, so they never collide with tdef pages. | `export MSysObjects` of p2/p3 fixtures, `queryTestV2003`, `testV2010` |
| F10 | **Owner = the Owner of the `MSysDb` row** on 296 of 297 user tables (Flags 0, not MSys) over `testdata` (exception: `binIdxTestV2010` `Test`). LvProp is NULL on 28 of them. | planner census |
| F11 | **MSysACEs of a new table = the inheritable ACEs (`FInheritable`=1) of the `Tables` container, with the placeholder SID replaced by the owner, ACMs OR-merged per SID, FInheritable 0.** This matches 365 of 375 user tables. The other 10 (`compIndexTest*`, `test2V*` `MSP_PROJECTS`, `binIdxTestV2010`, `testEmoticonsV2010`; Sonnet counts 12 outside Jet3) are **not** provably foreign-written (e.g. `compIndexTestV2007` stores owner ACE 983294 with no OR-merge), so the rule is a per-file positive marker, not a global law: Y3 requires it to hold on that file's own existing tables. The placeholder is a 2-byte SID: Jet4 `db50`, ACE12 `271e`, ACE14 `fc95`, in each fixture the only inheritable SID absent from MSysDb's ACEs (**inferred rule**, D2 pins it). Shape: Jet4 2 rows (owner 983294, `db55` 1048319), ACE12/14 3 rows (all 1048319). SIDs look scrambled per DB, so they are copied, never built. | planner census; p3 fixtures |
| F12 | **Header sort order (page 0 `0x6E..0x71`: LCID u16, variant, version) == the MSysObjects `Name` column's sort bytes on 112/112 files.** Jet4 (1033,0,0)×38, (1041)×14; ACE12 (1033,0,0)×26, (1041)×6; ACE14 (1033,0,1)×22, **(1033,0,0)×2** (`Sports`, `calcFieldTestV2010`), (1041)×3. The new columns in the fixtures carry the header's sort (F2), so the new column sort = header sort (inferred; D1 checks it on `calcFieldTestV2010` and `Sports` copies). | planner census (decrypted headers) |
| F13 | MSysObjects indexes: `Id` UNIQUE (Long), `ParentIdName` UNIQUE (Long, Text). Queries share ParentId 251658241 with tables, so name uniqueness spans tables, queries and linked tables. MSysACEs: `ObjectId` REQUIRED (Long), not unique. | `schema -T`, write-plan.md:141-145 |
| F14 | DAO-DDL tables have **no rows in MSysNavPaneObjectIDs** and none in other Access-layer tables (`p3-ace14`: only `Table1-4` and system rows). Those fixtures passed the P2/P3/P3b VM runs. **But every VM verify so far was pure DAO** (`verify.ps1:4` "Pure DAO (no Access.Application)"); only `probe.ps1:45-52` uses `OpenCurrentDatabase`. Whether Access's UI layer opens such a file without repair is still **unverified** → D1 (d), the D4 smoke and D7 add an Access COM open. | export; grep of `scripts/vm` |
| F15 | fsck baseline: MSysObjects `IndexKeyUnchecked` only in 1041 files (+ `enc_vba*`). **MSysACEs `RowCountMismatch` Warning** in `testV2000`, `testV2003`, `testRefGlobalV2000` (+ a PageLeak in `controlPropertyTestV2007`): an insert touches MSysACEs, so `refuse_table` (`edit.rs:177-185`) and the gate refuse DDL there (fail-closed). | `crates/jetdb/tests/fsck_baseline.txt` |

**Code facts (opened):**

| # | Fact | Where |
|---|---|---|
| C1 | `rebuild_indexes` takes its candidates **only from `source_report.index_scopes` names**, and skips a table whose owned pages are not dirty. A table created in the session is never a candidate, and a new index on an untouched table is never built. | `session.rs:496-588` (names :503-508, skip :529) |
| C2 | `keyable` requires a source scope with a digest for **every** real index, so a session-created index or table is unkeyable, and P2/P3 inserts into it refuse. | `session.rs:607-704` (:631-644) |
| C3 | Gate: every output finding must be inherited. A finding on a new object therefore refuses (good). A rebuilt index needs `checked`. New objects pass only if fsck finds nothing. | `fsck.rs:1238-1316` |
| C4 | fsck reads MSysObjects strictly for 5 columns only (Id, ParentId, Name, Type, Flags) and seeds tables from `Id & 0xFFFFFF`. Owner, ACEs and dates are unchecked. | `fsck.rs:246-260`, `:661-718` |
| C5 | The X6 refusal sits in `require_keyable` (`is_system`), called by `insert` before staging. `refuse_table` holds the inherited-findings, data-macro, ValidationRule, replication and complex refusals. | `edit.rs:140`, `:634-643`, `:175-251`, `:1094-1134` |
| C6 | `alloc_page(content, maps)` appends, clears the global bit and adds the page to each map, as one staged step. Insert into an empty DAO table appends its first page (`insert_into_empty_table_appends_first_page`). | `session.rs:467-476`; `tests_edit.rs:235-266` |
| C7 | Save = one always-rolled-back scope: rebuild → serialize → fsck → gate on the bytes. | `session.rs:223-239` |
| C8 | Cohort allowlist: Jet4, ACE12, ACE14. | `caps.rs:10-29` |

## Glossary
P3a/P3b terms carry over (keyable, key-dirty, rebuild, save scope, gate, finding, proven set, golden-0j). Pointers: "program 1-5" = the invariants in `docs/write-plan.md`; I/K/X rows = `write-plan-p3a.md` / `write-plan-p3b.md`; `fit C?/X?/V?` = Clarity / Complexity / Verifiability 1-3 (`~/.claude/docs/rules/agent-fit.md`); 1625 / 1923 = the magic numbers Access writes at column / real-index starts; tdef +20 = the AutoNumber counter (u32, 0 on a new table; P3a's allocator reads and raises it); count block = 12 B of loose per-index row statistics. New:
- **T / H / roots:** the new tdef page, its map-host page, its index root pages (F8).
- **DDL state:** `WriteSession.ddl`, per table touched by DDL in this session: `base` (= `Spec(TableSpec)` for a table `create_table` made, or `Source(raw tdef bytes)` for an existing table, captured at its first `create_index`) plus `added: Vec<IndexSpec>` in call order; each DDL call appends. Consumers: `keyable`, `rebuild_indexes`, the gate's `rebuilt` set and `verify_output` (the baseline it compares against).
- **DdlToken:** a zero-sized type that can only be built inside `write/ddl.rs`. The one way to insert into MSysObjects / MSysACEs.
- **Catalog collation:** `Collation::of` of the MSysObjects `Name` column's sort bytes. `None` (1041 etc.) → no DDL.
- **Placeholder SID:** the creator-owner SID among the `Tables` container's inheritable ACEs (F11).
- **DAO-DDL shape:** the bytes Access writes for `CREATE TABLE` / `CREATE INDEX` through `DBEngine.Execute`. This is P4's byte oracle; tables made in the Access UI (with LvProp, compression) are not.

## Review contract
- **Goal:** `WriteSession::create_table(&TableSpec)` and `WriteSession::create_index(table, &IndexSpec)` produce objects that:
  - match the DAO-DDL shape (F1-F11) byte for byte, outside an enumerated junk-byte mask;
  - pass strict fsck + gate + the new DDL post-check;
  - Access 2010 (Jet4, ACE12, ACE14) lists them through `TableDefs` with the intended Fields and Indexes, opens them by name, Seeks every unique key, mutates them (insert, delete, CREATE INDEX, ADD COLUMN, DROP TABLE of our table), compacts them, and opens the file in `Access.Application` without repair.
  - jetdb P2/P3 insert/delete/update work on the new table in the same session.
- **Invariants:** program 1-5, P1-P3b (I1-I5, K1-K6, X1-X9) unchanged. New:
  - **Y1, shape:** a new tdef / host / root equals what DAO-DDL writes for the same spec (F1-F8), junk bytes zero.
  - **Y2, internal-only system writes:** MSysObjects / MSysACEs rows are inserted only through `DdlToken`. The public insert/delete/key update still refuse every system table (X6 stays as is).
  - **Y3, catalog integrity:**
    - Id = T, a page appended this session, so unique by construction and also checked by the `Id` unique index;
    - ParentId = the single `Tables` container row (Type 3, ParentId 0x0F000000, Name "Tables");
    - Owner = MSysDb's Owner bytes;
    - ACEs = F11 derivation, **and** preflight re-derives the ACEs of every existing user table whose Owner == MSysDb Owner and requires derived == stored on all of them (else refuse: "this file's tables do not follow the inherited-ACE rule"); this makes the rule a positive marker of that file, not a self-check. A file with **zero** such tables (a fresh `CreateDatabase` file) passes on the container + placeholder markers alone; `p4_probe_census` asserts on D1's fresh Jet4 base that Access's own ACE rows for `p_all` equal the derivation, which is the oracle for that case;
    - every F9 field of the new row (Type 1, Flags 0, DateCreate == DateUpdate == spec time, LvProp and the other nullable columns NULL);
    - name unique by `ParentIdName` **encoded-key** equality (X7).
    - No exact positive marker → refuse.
  - **Y4, collation from the header, checked against the catalog:** new Text/other columns take the page-0 sort bytes. DDL refuses unless header sort == MSysObjects `Name` sort **and** `Collation::of` is Some. The DDL capability is keyed on **(cohort, header sort)**, so ACE14 with a General-legacy header (`calcFieldTestV2010`; `Sports` as its big-file case) is its own row, enabled only by its own D7 PASS.
  - **Y5, DDL objects always rebuilt and verified:** every index of a DDL table and every DDL index is in `rebuilt` at save, so the gate requires `checked`.
  - **Y6, single-page tdef:** a create or rewrite that would exceed 4096 − 8 bytes refuses. No continuation writer.
  - **Y7, rewrite preserves:** `create_index` copies every existing tdef segment verbatim (junk included) and only inserts the new count block, real section, logical entry and name, and updates counts and free. Existing real numbers and roots are unchanged. Re-checked on the output: both parsers read the old columns, indexes and segments unchanged plus exactly one new index.
  - **Y8, DDL state follows the pages:** `WriteSession.ddl` changes only after the `staged` step that wrote the pages returned Ok; a failed call leaves `ddl` and the pages both as before.
- **Non-goals:** drop table/index, add/alter column, LvProp/column properties, Decimal/Binary/fixed Text/Hyperlink/complex/calculated/GUID-or-Random AutoNumber, linked tables, multi-page tdef, relationships/FK (P5), 1041 or any non-1033 catalog, ACE15+, CLI and wasm (P8), MSysNavPane*/MSysAccessStorage writes.
- **Decisions:**
  - **G1:** the oracle is the DAO-DDL shape, not the Access-UI shape (no LvProp, no compression flag).
  - **G2:** build at the call, rebuild at save. DDL writes empty roots (create table) or a built tree (create index) inside `staged`. Save rebuilds them again through the P3a path (root kept).
  - **G3:** the `Tables` container, MSysDb Owner and ACE template are read once per call from the overlay; missing or ambiguous → `Unsupported`.
  - **G4:** column and index names are ASCII printable (0x20-0x7E), 1..=64, without `. ! \` [ ]`, without leading or trailing space, unique ASCII-case-insensitively within the table. Table names: same punctuation rules, no control characters (< 0x20, 0x7F), 1..=64 UTF-16 units, every unit inside the catalog collation's proven set, and they may not start with `MSys`, `USys` or `~` (ASCII case-insensitive, matching X6's `msys` test).
  - **G5:** one real index per logical index; a spec whose (column, direction) list in order equals an existing real index → refuse (no sharing). A column repeated inside one index → refuse.
  - **G6:** timestamps: `TableSpec.created: f64` (Access date), **required**: the library reads no clock (deterministic tests, wasm-safe for P8). The CLI (P8) supplies local time.
  - **G7:** map start: 0 when every page T..T+n < 512; above that, the rule D1 (e) measures (working default `T & !7`). Until D1 (e) passes, DDL refuses when T+n ≥ 512.
  - **G8:** index flags: only the combinations D1 (a) shows Access writing (singles + PK, unique+IgnoreNulls, unique+Required, Required+IgnoreNulls); any other combination refuses.
  - **G9:** `create_index` never allocates a new map-host page: the new map row goes where D1 (b) shows Access putting it; no room there → refuse.
- **Open / challenge:** logical sort for mixed case (D1); where Access places a new index's map row and section on an existing table (D1); whether DAO-DDL touches anything besides MSysObjects, MSysACEs and its own pages (D1 diff); whether Access UI adds nav-pane rows or prompts repair (D1/D7); whether the F11 placeholder rule holds on every derivable table (D2).
- **Blast radius:**
  - new: `write/ddl.rs`, `write/tdef_new.rs`, `write/tests_ddl.rs`, `scripts/vm/probe-p4.ps1`, `scripts/vm/verify-p4.ps1`;
  - changed: `write/session.rs` (`ddl` state; `keyable` C2; `rebuild_indexes` C1 candidates; `checked_output` `rebuilt` ∪ DDL + post-check), `write/edit.rs` (internal insert with `DdlToken`), `write/caps.rs`, `write/mod.rs`, `write/tests_vm.rs`;
  - docs: `write-format-notes.md`, `write-plan.md` phase log, docs/lib EN+JA if the API is documented there.
  - The read path is untouched (golden-0j).
- **Actor census, MSysObjects / MSysACEs writes:**
  - in session: (a) the DDL path (new, `DdlToken`); (b) the public non-key `update` (P2/P7a, unchanged; may set Type, Flags, dates or LvProp of any row, a DDL row included; `verify_output` re-checks every F9 field of DDL rows, so such a write refuses at save); (c) save-time `rebuild_indexes` (index pages only); (d) test-only `append_empty_data_page`.
  - Readers: fsck, `read_catalog`, `keyable`.
  - After save: Access (DAO DDL, nav pane, Compact), exercised in D7.
  - No other writer.
- **Cohort markers:** header version → `caps::cohort`; header sort (Y4) as the second key of the DDL capability; catalog collation (Y4); MSysACEs placeholder (exactly one), the `Tables` container (exactly one), MSysDb (exactly one) and the existing-table ACE equality (Y3) as positive markers. Any missing, doubled or mismatched → refuse; each has a tampered-overlay test (D4). Jet4 2000 vs 2002-03 format are expected to share the tdef layout; D1 adds a 2002-03 base to confirm. If the layout differs → replan (a marker chosen from D1's evidence; DAO-created files may lack the `AccessVersion` property, so it is not assumed).
- **Conserved resources:**
  - pages: each new page has exactly one role: tdef, host (meta), root (index) — fsck page accounting;
  - Ids: Id = T, appended;
  - names: the ParentIdName unique key;
  - AutoNumber: the counter at tdef +20 starts at 0; P3a's allocator raises it on insert;
  - row counts: MSysObjects +1, MSysACEs +2 (Jet4) or +3 (ACE12/14), through the insert path's `add_row_count`.
- **Destructive actions:** none. `create_index` rewrites a tdef only in the output overlay, staged and rolled back on error.

## Semantics
1. **Spec types:**
   - `ColumnSpec { name, ty: NewType }`, with `NewType = Bool | Byte | Int | Long | AutoLong | Single | Double | Currency | DateTime | Guid | Text(1..=255) | Memo | Ole`;
   - `IndexSpec { name, cols: Vec<(String, Asc|Desc)>, primary, unique, ignore_nulls, required }`, 1..=10 columns, flags per F4 (primary ⇒ 0x89);
   - `TableSpec { name, columns (1..=255), indexes (≤ 32), created }`;
   - at most one `AutoLong`, at most one primary; index columns must be keyable types (no Memo/OLE); flags only per G8;
   - API: `WriteSession::create_table(&mut self, &TableSpec) -> Result<(), WriteError>` and `create_index(&mut self, table: &str, &IndexSpec) -> Result<(), WriteError>`. Refusals before any write → `WriteError::Unsupported("create table X: <reason>")`; a unique/Required/PK conflict with existing rows → `KeyViolation`; a `verify_output` mismatch at save → `Unsupported("DDL post-check: <what>")` (no new FindingKind; `Refused` stays the gate's).
2. **Preflight** (`ddl::preflight`, before any write, **one function used by both create paths**): cohort + header sort (Y4); catalog collation (Y4); MSysObjects and MSysACEs `refuse_table(Insert)` clean (F15) and MSysObjects keyable; exactly one `Tables` container, one MSysDb, one ACE placeholder; existing-table ACE equality (Y3); schema constraints, each its own refusal: duplicate column name, duplicate index name (in the spec or on the table), second primary, > 32 indexes (spec + existing), > 10 or repeated columns in an index, unknown index column, unkeyable index column, G5 equal index, G8 flag set; name rules (G4); duplicate table name by encoded `ParentIdName` key against live catalog rows (tables, queries, links); tdef size (Y6); T+n < 512 until D1 (e) (G7); host rows ≤ 55.
3. **create_table** (one `staged` call):
   1. alloc T (placeholder tdef bytes);
   2. alloc H with 2 + R + 2M empty map rows (G7);
   3. alloc one root per index (`build_tree(&[], T, [root])`) with maps = [its map row];
   4. write the final tdef (`tdef_new::encode`);
   5. insert the MSysObjects row and the ACE rows through `edit::insert_internal(DdlToken, SysTable::{Objects | Aces}, …)`: the enum admits only those two tables, and the function is `insert` without the `is_system` refusal (every other check stays: `refuse_table`, `check_keys` (uniqueness), placement, row count);
   6. the closure returns the new DDL entries; the caller adds them to `self.ddl` **only after `staged` returned Ok** (Y8).
4. **create_index:**
   1. refuse unless the table is a user table, keyable (`keyable` incl. DDL state), not linked, and its tdef is single-page and stays so;
   2. for a primary or Required index, refuse if any live row has NULL in an index column (`KeyViolation`); for unique, duplicate encoded keys (nulls distinct, P3a B1) → `KeyViolation`; both checked over live rows **before** staging;
   3. `tdef_new::rewrite_add_index` (Y7) + the new map row where D1 (b) shows it; no room → refuse (G9);
   4. alloc the root; build the tree from live rows (`index_entries` + `build_tree`);
   5. logical entries re-sorted by the catalog-collation key of the name (F5); an existing name whose key can't be built → refuse; the new `num` = max + 1, the new real index appended;
   6. DDL state as in 3.6: on the table's first DDL call `base = Source(tdef bytes as they stood before this call)`, and the index is appended to `added`.
5. **Session plumbing:**
   - `keyable` treats a DDL `(table, i)` as scoped;
   - `rebuild_indexes` candidates = source names ∪ DDL tables; a DDL index is rebuilt **even when its table's data pages are not dirty**: the `is_disjoint(dirty)` skip (`session.rs:529`) and the `dirty.is_empty()` early return are bypassed for DDL tables/indexes;
   - `checked_output` passes `rebuilt ∪ DDL indexes` to the gate, then runs `ddl::verify_output(&bytes, &ddl_state)`.
6. **DDL post-check** (`ddl::verify_output`, prod guard, on the serialized bytes):
   - for each `Spec` table: one live MSysObjects row with every F9 field as written (Name, Type 1, Flags 0, ParentId = Tables, Id = tdef page, Owner = MSysDb Owner, DateCreate == DateUpdate == spec time, LvProp and the other nullable columns NULL); its MSysACEs rows equal the F11 derivation; the tdef parses with both `tdef_raw::parse` and `read_table_def` and matches spec + `added` (columns, types, sizes, index columns/flags/directions, real numbers in creation order);
   - for each `Source` table (Y7): both parsers read the output; columns, existing indexes, real numbers, roots and every raw segment outside the **header mask** equal those of the captured source tdef, and the indexes beyond it are exactly `added`, in order. Header mask = the fields insert/delete and the rewrite legitimately change: +2..3 free, +8..11 length, +16..19 row count, +20..23 AutoNumber counter, +47..54 logical/real counts (offsets per F1; D3 pins the exact mask with a test that an insert after `create_index` stays green and a flipped byte outside the mask goes red);
   - for each DDL index, the output scope is `checked`.
   - Any mismatch → `Unsupported("DDL post-check: …")`, nothing written.
7. **Refusal on 1041** (question 7): preflight reads the MSysObjects `Name` column sort from `tdef_raw` and gives `Collation::of(..)` = None → `Unsupported("create table: this database's catalog sorts names as 1041/0/0; DDL needs General or General legacy (P3b)")`. The corpus census (D4) lists every refused file and its reason.

## Beads
**Rule for every brief** (as in P3b): test filters go after `--`; the report quotes exact commands and their output; a `fit C?/X?/V?` line; every named test must fail without its code; the orchestrator runs heavy suites on nocct.

**D-1 (S): plan into the repo + golden-0j on pre-change code.**
- Copy this plan with its `## Review verdict` to `docs/write-plan-p4.md` and commit it.
- Close the stale P3b lines: `write-plan-p3b.md` T9 "Not verified: CI" and `write-plan.md` P3b "P3b is not pushed" → CI run 49085176344 green on 13 jobs at `79a483a`.
- Log the LvProp deviation (G1) against the program's P4 row in the `write-plan.md` phase log.
- The orchestrator re-runs golden-0j with and without `write` on `79a483a` (must be empty).
- Done-check: golden diff empty. `fit C3/X1/V3`.

**D1 (M, VM): DDL probe + kill gate.**
- Files: `scripts/vm/probe-p4.ps1`, `write/tests_ddl.rs` (`p4_probe_census`, skips without fixtures), `.gitignore` for `crates/jetdb/tests/write-fixtures/p4-probe-*`.
- VM, per base (Jet4 `CreateDatabase(dbVersion40)`, Jet4 2002-03 format via `Access.Application.NewCurrentDatabase(…, acNewDatabaseFormatAccess2002)`, ACE12 copy of `testV2007`, ACE14 copy of `testV2010`, ACE14-legacy copy of `calcFieldTestV2010` (header (1033,0,0), 174 pages), and **big bases** copies of `p3b-jet4` / `p3b-ace14` / `Sports.accdb` (> 512 pages; `Sports` ≈ 2532 pages, the ACE14-legacy big case)), each step on its own copy, keeping a before and an after file:
  - (a) `CREATE TABLE p_all (id COUNTER CONSTRAINT pk PRIMARY KEY, every allowlisted type, s TEXT(50), m MEMO, o LONGBINARY)` + indexes named `b_idx`, `A_idx`, `_x`, `a1`, `Z`, `Users2_9`, `Users2C` (mixed case, `_`, digits; unique / desc / IgnoreNulls / DISALLOW NULL / composite) + one index per flag combination of G8 (unique+IgnoreNulls, unique+Required, Required+IgnoreNulls), made through DAO `TableDef.CreateIndex` with `.Unique/.Required/.IgnoreNulls` where Jet SQL `WITH` can't express the combination; a combination neither path can make is dropped from G8;
  - (b) on tables with 300 rows: one with 2 plain indexes, one with a Memo column and a composite desc index (Memo tail + LVAL map rows): `CREATE INDEX ix_new ON t (c)` and `CREATE UNIQUE INDEX ux ON t (c2, c3 DESC)`;
  - (c) `CREATE UNIQUE INDEX` on a duplicate column → record DAO's error;
  - (d) `Access.Application` with `AutomationSecurity = 3` (ForceDisable, as `probe.ps1:51`) set before `OpenCurrentDatabase`, then `DoCmd.OpenTable p_all` + `CloseCurrentDatabase` on (a)'s output, 120 s timeout = repair-prompt detector; keep the after file;
  - (e) on the big bases: (a) only, to measure where a new table's maps start when T ≥ 512 (G7).
- Mac test `p4_probe_census` diffs before/after: changed pages by type; changed rows per MSys table (expect MSysObjects + MSysACEs only; record anything else, e.g. the container's DateUpdate); logical order of all names vs the collation-key rule (F5); flag bytes per combination (G8); (b)'s tdef segment diff, count block, map-row host and new root placement; (d)'s nav-pane rows; (e)'s map starts; new column sort on `calcFieldTestV2010` and `Sports` (expect v0); 2002-03 tdef layout == 2000.
- **Kill gate:**
  - (i) DAO-DDL changes any system table besides MSysObjects / MSysACEs with content we can't derive, or
  - (ii) (d) hangs, prompts, or Access refuses the DAO-DDL file
  - → stop and replan (add that writer as a bead, or stop P4 and report).
  - (iii) (b) renumbers existing real indexes, moves roots, or the rewrite can't be expressed as Y7 → drop `create_index` from P4 (D5 removed, P4 = create table), and record it.
- Done-check: `cargo test -p jetdb --features write -- p4_probe_census --nocapture` + `docs/vm-runs/2026-12-xx-p4-probe.md`. `fit C2/X2/V3`.

**D2 (S): corpus census of the catalog and ACE rules (no VM; parallel with D1).**
- Files: `write/tests_ddl.rs`.
- Tests:
  - `header_sort_equals_catalog_name_sort` (F12, 112/112 or a listed exception);
  - `user_table_owner_is_msysdb_owner` (F10, ≥ 296/297, exceptions named);
  - `user_table_aces_derive_from_tables_container`: pins the placeholder rule (the only inheritable SID absent from MSysDb's ACEs) and asserts derivation == stored on every DAO/Access-made fixture table and ≥ 365/375 corpus tables, exceptions named;
  - `dao_tdef_layout_census` over every DAO-DDL fixture table (p2, p3, p3b): magic 1625 at +12 and in every column, `+24 == 1`, `+40 == 0x4E`, free = 4096 − len − 8, logical rest `00 ffffffff 00000000 04 04 {01|00} 00000000`, host rows 69 B;
  - `logical_names_sorted_by_collation_key`: over **every** single-page tdef in the corpus (not only DAO fixtures), logical entries are in catalog-collation key order (F5); exceptions named (relationship-only logical entries parsed separately);
- The stale `target/release/examples/fsck` predates P3b; the census and any eligibility claim use a fresh build.
- Done-check: `cargo test -p jetdb --features write -- census logical_names_sorted --nocapture`. `fit C3/X1/V3`.

**D3 (M): tdef encoder and rewriter (`write/tdef_new.rs`, pure functions).**
- `encode(spec, sort: [u8;4], pages: TdefPages{tdef, host, roots}) -> Result<Vec<u8>, WriteError>` per F1-F7, junk = 0.
- `Segments::split(bytes)` / `join` keep raw bytes; `rewrite_add_index(bytes, …)`.
- Tests:
  - `new_tdef_matches_dao_bytes`: specs mirroring `k_empty`, `k_auto`, `p2_types` (minus Decimal/Binary, so a reduced spec against a DAO table made by D1 (a)), `p2_keyed`, `p2_textkey` and the D1 `p_all`; byte-equal outside a named junk mask (28..39, unused-slot order bytes, real +42..45);
  - `new_tdef_parses_in_reader_and_raw` (`read_table_def` + `tdef_raw::parse` agree with the spec);
  - `split_join_is_identity_on_corpus`: every single-page user tdef in the corpus is byte-identical after `join(split(b))` (necessary, not sufficient);
  - `rewrite_add_index_corpus_census` (gives Y7 its teeth): on every single-page user tdef in the corpus with room, `rewrite_add_index` of a 1-column index, then both parsers read the output; old columns, indexes, real numbers, roots, LVAL tail and segments unchanged, exactly one index added; tables with Memo/OLE tails, shared real indexes and Access-UI shapes included;
  - `rewrite_add_index_matches_access` against both D1 (b) tables before/after (mask = junk);
  - `refuses_tdef_over_one_page`; `refuses_unlisted_types`.
- Done-check: `cargo test -p jetdb --features write -- tdef_new`. `fit C3/X2/V3`.

**D4 (L): create_table end to end (`write/ddl.rs`, session plumbing, internal system insert).**
- Files: `ddl.rs` (preflight, `create_table`, `verify_output`, `DdlToken`), `session.rs` (DDL state, C1/C2 changes, `checked_output`), `edit.rs` (`insert_internal`), `mod.rs`, `caps.rs`.
- Tests:
  - `create_table_matches_dao_shape` (per cohort: T/H/roots bytes vs `p3-*` `k_empty` and D1 `p_all`, masked);
  - `create_table_catalog_row_and_aces` (Y3);
  - `create_then_insert_rows_same_session` (P2/P3 insert, delete, key update on the new table; save; fsck 0 findings; DDL indexes `checked`);
  - `create_table_saves_through_gate` on p2/p3 fixtures and testV2007/testV2010;
  - `public_insert_into_msysobjects_still_refused` (X6/Y2);
  - `refuses_duplicate_name_case_and_trailing_space` (incl. a query name);
  - `refuses_1041_catalog` (`controlPropertyTestV2000`);
  - `refuses_dirty_msysaces` (`testV2000`);
  - `refuses_bad_names` (G4: control chars, `msysX` lower case, `.`/`!`/brackets, spaces at the ends, > 64);
  - `refuses_schema_constraints` (table-driven, one case per preflight constraint of Semantics 2: duplicate column, duplicate index name, second primary, 33rd index, 11 columns, repeated column in an index, unknown/Memo index column, G5, G8);
  - `refuses_missing_or_ambiguous_markers` (table-driven on a tampered overlay: zero / two `Tables` containers, zero / two MSysDb, zero / two placeholders, header sort ≠ catalog sort, one existing table's ACEs edited so Y3 equality fails, T+n ≥ 512 before D1 (e));
  - `create_table_rolls_back_each_step` (cfg(test) fault counter over every alloc/insert/write; after each fault the pages **and** `ddl` equal the pre-call state, and a follow-up valid create + save passes);
  - `verify_output_refuses_tampered_row` (mutate the overlay after create: Owner, an ACE, ParentId, LvProp set through the public non-key `update`, DateUpdate);
  - `ddl_corpus_census`: create a 3-column table on every save-eligible corpus file; accepted → save passes; refused → reason listed; 0 gate failures among accepted;
  - `ddl_eligible_files`: runs the real `ddl::preflight` over the corpus and lists accepted files with each refusal reason; it must accept every D7 base (`calcFieldTestV2010` for the ACE14-legacy row included).
- **VM smoke before D5:** `create_table` output on the p3-* bases → DAO open + `Access.Application` open (ForceDisable) of the new table; catches junk-zero or layout rejections before D5-D7 build on them.
- Done-check: `cargo test -p jetdb --features write -- ddl` + full `cargo test -p jetdb --features write` + the VM smoke line in the bead notes. `fit C2/X3/V3` → raised by splitting: the builder does plumbing (C1/C2/Y5/Y8) first with `create_then_insert_rows_same_session` red, then ddl.rs.

**D5 (M): create_index on an existing table** (dropped if the D1 kill gate (iii) fires).
- Files: `ddl.rs` (`create_index`), uses `tdef_new::rewrite_add_index`, `ibuild`.
- Tests:
  - `create_index_on_rows_matches_access_tree` (keys == D1 (b) after-file entries);
  - `create_unique_index_refuses_existing_duplicates` (Text case twin + numeric);
  - `create_required_index_refuses_existing_nulls` (Required and primary);
  - `create_index_refuses_when_host_full` (G9);
  - `create_index_on_untouched_table_is_rebuilt` (no row changed in the session; save rebuilds and the gate sees the new scope `checked`);
  - `ddl_sequences_save` (each followed by save + fsck 0 + `verify_output` green): `create_table` then `create_index` on it; two `create_index` calls on one existing table; `create_index` then P2/P3 insert + delete on that table; and a negative: a byte of an old column descriptor flipped after `create_index` → `verify_output` refuses;
  - `create_index_refuses_unkeyable_existing_name` (an existing logical index name outside the proven set: the re-sort can't be computed → refuse);
  - `create_index_keeps_existing_roots_and_numbers` (Y7);
  - `refuses_memo_1041_unproven_value_index`;
  - `refuses_system_and_linked_table`;
  - `refuses_same_columns_as_existing_index` (G5);
  - `create_index_then_save_gate` (existing scopes inherited; new scope `checked`);
  - `create_index_rolls_back`.
- Done-check: `cargo test -p jetdb --features write -- create_index`. `fit C2/X3/V3`.

**D6 (S): capability matrix, format notes, docs.**
- `caps.rs` DDL rows (cohort × feature), `write-format-notes.md` "tdef as P4 writes it" (F1-F11), library docs EN+JA if the write API is documented.
- Done-check: `cargo doc -p jetdb --features write`, review. `fit C3/X1/V2`.

**D7 (M, VM): verify.**
- `emit_p4_vm_outputs` (`tests_vm.rs`, `#[ignore]`), per base (Jet4 `p3-jet4`, Jet4 2002-03 base from D1, ACE12 `p3-ace12`, ACE14 `p3-ace14`, ACE14-legacy `calcFieldTestV2010` copy (must be in D4's `ddl_eligible_files`), big bases `p3b-jet4` / `p3b-ace14` / `Sports` if D1 (e) passed):
  - `n_all` (every type, AutoNumber PK, Text unique, desc, composite, IgnoreNulls, Required) + 300 rows inserted by jetdb;
  - `n_empty`;
  - `n_lval` (Memo/OLE + rows);
  - a `create_index` on `k_auto` (unique + plain), if D5 is in;
  - expected TSV.
- `scripts/vm/verify-p4.ps1`:
  - **baseline census:** before any check, snapshot every existing TableDef and QueryDef name + count on the input file; on the output, before mutation and again after Compact, the same set resolves by name (`TableDefs(n)`, `QueryDefs(n)`, `OpenRecordset` on each table), so a bad `ParentIdName` rebuild cannot hide behind new-table checks;
  - TableDefs/Fields (Type, Size, Attributes)/Indexes (Primary, Unique, IgnoreNulls, Required, fields + order) == expected;
  - `Containers("Tables").Documents(name).Owner` == that of a DAO-made table in the same file;
  - open each table by name; rows == TSV; Seek every unique key; `.Index` order == `ORDER BY`;
  - Access-side mutation: insert 500 / delete 200 in `n_all`, `CREATE INDEX` and `ALTER TABLE ADD COLUMN` on `n_all`, `CREATE TABLE z`, `DROP TABLE n_empty`;
  - our fsck on the mutated copy (0 Errors);
  - `CompactDatabase`, all checks again;
  - `Access.Application` with `AutomationSecurity = 3` set before `OpenCurrentDatabase`, then `DoCmd.OpenTable n_all`, with a timeout; the report records the ForceDisable setting.
- The caps matrix enables DDL per (cohort, header sort, big-file) row only for rows with a D7 PASS.
- Report → `docs/vm-runs/2026-12-xx-p4-verify.md` (sha-bound).
- Done-check: report PASS on every file before and after Compact. `fit C2/X2/V3`.

**D8 (S): close.**
- Phase log entry in `write-plan.md`, execution log in `write-plan-p4.md`, qa-gate bundle.
- Code review before D7: codex terra + Opus `claude-run` on the library range.
- `fit C3/X1/V3`.

## DAG
```
D-1 ─┬─ D1 (VM probe, kill gate) ─┬─ D3 ─ D4 ─ D5* ─ D6 ─ review ─ D7 (VM) ─ D8 (qa-gate)
     └─ D2 (census) ──────────────┘
```
- D3 can start on F1-F8 before D1 lands, but `rewrite_add_index_matches_access` and the `p_all` oracle wait for D1.
- *D5 is removed if D1 gate (iii) fires.
- **File ownership:**
  - D1/D2 own `tests_ddl.rs` (census section) and `scripts/vm/probe-p4.ps1`;
  - D3 owns `tdef_new.rs`;
  - D4 owns `ddl.rs`, the `session.rs` DDL changes, `edit.rs::insert_internal`, `caps.rs`;
  - D5 adds only `create_index` in `ddl.rs`;
  - D7 owns `tests_vm.rs` (p4 section) and `verify-p4.ps1`.
- Serial executor, plus the VM lane (D1, D7).

## Obligation + failure matrix
| Slice | Must check | Can go wrong | Caught by | Bead | inspected |
|---|---|---|---|---|---|
| tdef bytes | F1-F7 per cohort | wrong flag/offset → Access misreads columns | `new_tdef_matches_dao_bytes`; D7 Fields compare | D3, D7 | y (dumps) |
| Logical order | sort by catalog-collation key | Access binary-searches logical names → index "not found" | `logical_names_sorted_by_collation_key` (corpus); D1 mixed-case/`_` probe; D7 open by index name | D1, D2, D3 | partial (corpus counter-example to ASCII found by R1) |
| Map host / roots | 69 B rows, bits, owner 0 | page leak, double-own | fsck page accounting; `create_table_matches_dao_shape` | D4 | y (F8) |
| Big files (T ≥ 512) | map start | inline map can't hold T; start rule wrong | refuse until D1 (e) measures it (G7); then D7 big bases | D1, D4, D7 | n (`umap.rs` signatures only) |
| MSysObjects row | Id, Parent, Owner, Type, Flags, dates | wrong parent → table invisible; dup Id | Y3 post-check; D7 TableDefs + Owner | D4, D7 | y (`fsck.rs:246-260`) |
| Catalog index | ParentIdName rebuilt | Access name lookup misses existing tables | rebuild `checked`; D7 opens **every** table by name | D4, D7 | y (`session.rs:496-588`) |
| MSysACEs | F11 derivation | Access denies access or shows wrong owner | census; post-check; D7 `Documents.Owner` + open | D2, D4, D7 | partial (rule inferred) |
| Other system tables | nav pane / name map | repair prompt in Access UI | D1 diff + (d); D7 Access COM open | D1, D7 | n (F14: DAO only so far) |
| X6 lift | internal path only | public API writes MSys | `public_insert_into_msysobjects_still_refused`; `DdlToken` visibility | D4 | y (`edit.rs:634-643`) |
| Session-created keyable | C1/C2 | inserts into new table refuse, or unbuilt index ships | `create_then_insert_rows_same_session`; gate `rebuilt ∪ ddl` | D4 | y |
| create_index rewrite | Y7 | shifted segment corrupts columns of a user's table | `rewrite_add_index_corpus_census`; D1 (b) compare (plain + Memo/composite tables); `verify_output` old-segment compare | D3, D5 | n (tdef chain code not opened) |
| Uniqueness / nulls | names; unique / Required / PK index on existing rows | dup name by case; dup keys or NULLs shipped | encoded-key equality (X7); pre-stage NULL scan | D4, D5 | y (P3b F17) |
| Schema constraints | Semantics 2 list | ambiguous or Access-invalid tdef from a bad spec | `refuses_schema_constraints` | D4 | n (to write) |
| Positive markers | Tables / MSysDb / placeholder / sort / ACE equality | a guard silently missing | `refuses_missing_or_ambiguous_markers` | D4 | n (to write) |
| DDL state vs pages | Y8 | ghost table/index after a failed call | rollback test asserts `ddl` equality + follow-up save | D4, D5 | y (`staged` rolls back only the reader, `session.rs:446-461`) |
| VM scripts | ForceDisable | startup macros run in the VM | `AutomationSecurity = 3` before every Access open (D1, D4 smoke, D7) | D1, D7 | y (`probe.ps1:51`) |
| 1041 / dirty MSysACEs | refuse | DDL on unkeyable catalog | `refuses_1041_catalog`, `refuses_dirty_msysaces`, census | D4 | y (F12, F15) |
| Rollback | every step | partial catalog row without tdef | fault counter test | D4, D5 | y (`session.rs:446-461`) |
| golden-0j | read path | — | every bead | all | y |
| security / paths, data loss, money, UI | unchanged (P1 save protocol) / N/A | — | — | — | — |

## Invariant → guard map
| Invariant | Test | Prod runtime guard |
|---|---|---|
| Y1 | `new_tdef_matches_dao_bytes`, `create_table_matches_dao_shape` | `verify_output` re-parses the tdef against the spec |
| Y2 | `public_insert_into_msysobjects_still_refused` | `is_system` refusal unchanged; `DdlToken` constructor private to `ddl.rs` |
| Y3 | `create_table_catalog_row_and_aces`, `verify_output_refuses_tampered_row`, `refuses_missing_or_ambiguous_markers`, `refuses_duplicate_name_*` | preflight positive markers + existing-table ACE equality + `check_keys` on `ParentIdName` + `verify_output` (every F9 field) |
| Y4 | `header_sort_equals_catalog_name_sort`, `refuses_1041_catalog` | preflight equality + `Collation::of` Some |
| Y5 | `create_then_insert_rows_same_session`, `create_index_then_save_gate` | `checked_output` adds DDL indexes to `rebuilt` → gate `IndexNotVerified` |
| Y6 | `refuses_tdef_over_one_page` | size check in `tdef_new::encode` / `rewrite_add_index` |
| Y7 | `rewrite_add_index_corpus_census`, `create_index_keeps_existing_roots_and_numbers`, `ddl_sequences_save` | rewrite asserts the old segments are byte-equal inside the new bytes; `verify_output` re-checks rewritten tables |
| Y8 | `create_table_rolls_back_each_step`, `create_index_rolls_back` | `ddl` updated only after `staged` Ok |
| Program 3 (fsck before byte 1) | existing save suites | unchanged pipeline + `verify_output` |
| Program 5 (Access opens + mutates) | D7 report | capability matrix enables DDL only for D7-passed cohorts |

## Pre-mortem (lessons run forward)
1. **DAO verify ≠ Access UI** (F14): every gate so far skipped `Access.Application`. → D1 (d) and D7 open with Access COM, with a timeout as the repair detector.
2. **Rebuilt catalog index breaks lookups of existing objects:** we now rebuild `ParentIdName` over every catalog name. → D7's baseline census resolves every pre-existing TableDef and QueryDef by name before mutation and after Compact.
3. **A new object nothing rebuilds:** C1 has no candidate. → Y5 + `create_then_insert_rows_same_session`.
4. **Scrambled SIDs guessed:** → copy only (F11); exactly-one placeholder or refuse.
5. **Logical order wrong:** the obvious ASCII rule is already contradicted by the corpus. → collation-key rule (F5), corpus census (D2) + D1 probe.
6. **Second writer to MSysObjects** (public non-key update, which can reach a DDL row too): the post-check re-reads every F9 field of DDL rows at save, so any such write refuses.
7. **Large files:** the start of a new table's maps for T ≥ 512 is unmeasured. → refuse until D1 (e); D7 big bases.
8. **Junk bytes "corrected" by a later reader:** zeros are accepted, as D7 proves; never copy junk from another table.
9. **Stale-cohort re-admission:** DDL is enabled per cohort only after its D7 PASS (caps matrix). The ACE14-legacy-header file is its own row.
10. **Failed call leaves ghost DDL state:** `staged` rolls back only pages. → Y8.
11. **Unverified flag combinations:** → G8, D1 (a) probes each allowed combination.

## Open questions (defaults)
1. Logical index order: **catalog-collation key** (F5), checked by D2 on the corpus and D1 on mixed case, `_` and digits; a contradiction from either → replan.
2. create_index map-row host: **D1 (b)**; no fallback host page (G9), refuse when full.
8. Map start for T ≥ 512: **D1 (e)**; refuse until measured (G7).
3. Count blocks on create_index over existing rows: **zeros** (P3a never writes them; Access fixes them at Compact). D1 records Access's values.
4. Container `DateUpdate` touched by DAO: **D1**; default untouched.
5. Decimal in create: **deferred** (F2 bytes known; add on request).
6. Drop table / drop index / add column: **deferred** to P4b with their own probe and positive-scope review.
7. LvProp column properties: **deferred** (G1).

## Sizes (fleet focused clock)
- 10 beads: S×3 (D-1, D6, D8), M×6 (D1+VM, D2, D3, D5, D7+VM, review folding), L×1 (D4). v2 adds two VM bases, three corpus censuses and four table-driven tests.
- Clean run: **~2.5-4.5 focused fleet-days**, medium confidence.
- If D1 finds an extra system-table writer: +1 bead, ~+0.5-1 day. If gate (iii) drops D5: −0.5 day.
- Calendar extras: two VM runs (D1, D7) in the shared queue, and a CI push only with the user's OK.

## Verification (last step: qa-gate)
- **Every bead:** `cargo test -p jetdb --features write`, `cargo test -p jetdb`, `cargo test -p jetdb-cli --features write`, clippy `-D warnings` with and without `write`, golden-0j with and without `write`; `scripts/quality-check.sh` on nocct at D4 and D8.
- **Code review:** codex terra + Opus `claude-run` arm on the P4 range before D7.
- **qa-gate:**
  - 0r: this plan's receipt;
  - 0j: unchanged;
  - run-and-observe: `cargo test … emit_p4_vm_outputs -- --ignored` (public API), then `target/release/jetdb tables/schema/export` on each output, then `examples/fsck` (0 findings on DDL tables, every DDL index `checked`), then the D7 VM report incl. Access COM open and mutation;
  - refusals observed (1041, dirty MSysACEs, duplicate name);
  - CLI drive: N/A (no CLI in P4);
  - UI steps: N/A.

## Disclosures
- F1-F15 are the planner's own scans (python over the fixtures and testdata, a release `jetdb` binary of unknown exact commit in `target/release`). F11's placeholder rule and F12's "new column sort = header" are **inferred** and confirmed by D2/D1.
- Not opened: the tdef continuation code, `umap.rs` bodies, `ibuild.rs` bodies, the `table.rs` reader. The "inspected" column says so.
- No Jackcess source was read for this plan (the Jackcess field names in F1/F5 come from memory and only label bytes measured here).
- Planner: `claude-run --role plan` (headless Opus, fresh context) exited rc 3 (tree-changed: `target/` only, from its own cargo build; the plan role is not sandboxed). The rule that triggers a rerun guards against stale or edited input. A gitignored build dir is neither, so the output was used and not rerun ($4.75), as in P3b. The orchestrator checked C1 at `session.rs:496-531`.
- P3b CI (run 49085176344, head `79a483a`): all 13 jobs green (Windows, macOS, wasip1, audit, coverage), so the "not verified: CI" line of the P3b qa-gate bundle is closed. It is recorded in the P3b log by D-1.

## Plan-review log
- **R1** (2026-12-13; Sonnet `claude-run --role review` + codex sol `high` task + cold comprehension probe, batch `20261213-112112-42226`). No P0.
  - Accepted, folded into v2: Sonnet R1 (Y7 teeth → corpus rewrite census + Memo/composite D1 (b) + post-check of rewritten tdefs), R2 (T ≥ 512 → D1 (e), refuse until measured), R3 (capability keyed on (cohort, header sort); Sports eligibility in D2; 2002-03 base), R4 (corpus contradicts ASCII order → collation-key rule + corpus census), R5 (ACE rule as a per-file positive marker), R6 (rebuild skip bypass stated + test), R7 = sol P4-04 (every F9 field post-checked), R8 (`SysTable` enum), R9 (Boolean offset 0), R10 (G4/G5 tightened), R11 (G8 flag sets), R13 (API + error shapes), R14 (row counts), R15 (`created` required), R16 (VM smoke at D4), R17 (LvProp deviation logged by D-1), R18 (cite). Sol P4-01 (NULLs before Required/PK), P4-02 (`refuses_schema_constraints`), P4-03 (Y8; verified: `staged` rolls back only the reader, `session.rs:446-461`), P4-05 (`refuses_missing_or_ambiguous_markers`), P4-06 (ForceDisable; `probe.ps1:51` already does it), P4-07 (D7 baseline census), P4-08 (fallback host page removed: G9 refuses instead of an untested writer), P4-09 (fact → test map).
  - To the backlog: R12 (a Boolean-only table can be created but P2 refuses inserting into it; documented by D6, not refused).
  - Comprehension probe: the paraphrase matched the intent. 7 gaps fixed in the text: "+16" row counts, the tdef +20 AutoNumber counter, `fit` scale, program/I/K/X pointers, 1923/1625 magic numbers, count block, and "existing rows carry fewer columns" (add-column only; see the scope table).

- **R2** (2026-12-13; fresh Sonnet `claude-run --role review`, batch `20261213-114214-85579`, $0.67). Paraphrase accurate; it re-checked F9/F11 on `p3-ace14`. One P1, accepted: **P4-A** `verify_output` had no baseline for call sequences (create_table → create_index, two create_index, create_index → insert) → DDL state now holds `base` (Spec | Source tdef) + `added`, the post-check compares against it outside a named header mask, and `ddl_sequences_save` tests each sequence plus a negative.
  - Also folded into v3 (orchestrator + advisor sweep): kill gate (iii) names D5, not D6; Access COM open is in D7, not D8 (3 places); the Y3 zero-table case is stated with its oracle; an existing unkeyable logical name refuses `create_index`; the 2002-03 fallback no longer assumes `AccessVersion` (jetdb parses db properties, `prop.rs:619`, but DAO-made files may lack it); G8 combinations made through DAO `CreateIndex` where SQL can't express them.

- **R3** (2026-12-13; fresh Sonnet, batch `20261213-114739-3579`, $0.67). Paraphrase accurate, no P0. Two P1, both accepted and folded into v4: **P4-B1** `ddl_eligible_files` needed D4's `preflight` but sat in D2 → moved to D4 and calls the real `preflight`; **P4-B2** `Sports` (10 371 072 B ≈ 2532 pages, checked) can never pass G7 before D1 (e) → the ACE14-legacy base is `calcFieldTestV2010` (712 704 B, 174 pages, header (1033,0,0)), `Sports` moves to the big bases.
  - **Cap reached (3 rounds).** v4 is **not** re-gated. Both R3 fixes are mechanical (one test moved to the bead that owns its dependency, one fixture swapped for a smaller one in the same cohort) and change no invariant, decision or design. Escalated to the user at `ExitPlanMode` per the plan-review protocol.

## Review verdict
- verdict: NO-BLOCKERS through R3's scope, with 2 R3 P1 folded into v4 (mechanical) and **not re-gated: the 3-round cap was reached, so this goes to the user at ExitPlanMode** (options: approve v4 / ask for a 4th gate / revise)
- gated-by: R2 + R3 fresh Sonnet `claude-run --role review` runs (no history; batches `20261213-114214-85579`, `20261213-114739-3579`); R1 = Sonnet + codex sol `high` + comprehension probe
- contract-version: 4
- date: 2026-12-13
- comprehension-probe: 7 gaps fixed (trial to 2027-01-15)
- open P2 backlog: see below (R12)

## Backlog (P2)
- R12: document in D6 that a Boolean-only table and `""` in new Text columns are refused by P2 insert (no LvProp).
