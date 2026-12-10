---
contract-version: 4
---
# jetdb write support (fork akimovmike/jetdb)

## Review contract
- **Goal:** program-level roadmap to add write support (rows, schema, new DB, relationships, forms) to jetdb in the user's fork, verified against real MS Access. Each phase gets its own detailed plan + review before code; this review gates roadmap shape, ordering, guards, oracles.
- **Invariants / correctness spine** (inferred — repo has no INVARIANTS.md): (1) source file never modified; a write session reads only an immutable private snapshot of the source (sha256-checked), so external edits can't leak into output; (2) unsupported feature → typed error; a failed write call rolls back to the pre-call state, never a partial/corrupt output; (3) every output passes strict jetdb fsck (row counts, page accounting, chains, index ↔ rows) **before any byte is emitted**; (4) existing read behavior unchanged (0j golden master, re-run every phase); (5) a phase is "done" only when MS Access/DAO on the VM opens its output without repair **and can itself mutate it** afterwards.
- **Non-goals:** in-place modification; Jet3 (Access 97) write; encrypted-file write; upstream PR; publishing under upstream crate names; multi-user write (.ldb/.laccdb locking); running Access validation rules, default-value expressions, or data macros (tables carrying them are refused instead).
- **Decisions already made (user, 2026-12-03):** fork not branch (READ-only upstream access); save-to-new-file only; Jet4 .mdb + ACE .accdb only; full scope incl. creating new forms and creating/editing relationships; MS Access on Parallels Win11 VM is the ground-truth oracle. (2026-12-03, round 2:) Access-2000-layout forms (MSysAccessObjects) refused — forms only for MSysAccessStorage files (2002-03 .mdb, all .accdb); no publishing — fork used via git deps / `cargo install --git`, crate names unchanged; General-collation tables **ported from Jackcess** (Apache-2.0): Jackcess-derived code isolated in `write/collate/` with per-file Apache-2.0 header + `NOTICE`, README states that module is Apache-2.0-only.
- **Assumptions + open questions (challenge these):** system tables carry text-keyed indexes (→ inserts into MSysObjects/MSysAccessStorage/MSysRelationships need P3b) — P0.5 verifies; dirty-page overlay + generation counter is enough for read-after-write; Jackcess usable as reference despite license; form Blob unknowns learnable by VM single-property differencing; the VM can run headless DAO + Access COM (P0V step 0 proves it).
- **Blast radius:** `PageReader` (file.rs; every reader depends on it); additive encode helpers next to decoders in data.rs/table.rs (pub(crate), lenient — never new read errors); new `write/` module; feature flag in Cargo.toml; release.yml; jetdb-wasm caches (P8); CLI (P8); docs EN+JA.
- **Shared-channel actor census:** output file has one writer (the save path). Other actors on the **source**: Access/sync tools may change it mid-session → invariant (1) detection. Actors on the **output** after save: Access itself (VM gate exercises Access-side mutation). Database-side behavior (data macros, validation rules) is refused, not emulated.
- **Cohort markers:** supported-format cohorts = capability matrix keyed on parsed header version (Jet4 / ACE12 / ACE14 / ACE16-17) × detected features; unknown combination → refuse.
- **Conserved resource:** pages inside the output file — every page is exactly one of {reserved header, free (global usage map), data/index/LVAL page owned by one object, `meta(owner)` page holding that object's usage-map bitmap or tdef continuation}; fsck page accounting enforces it.
- **Destructive / irreversible actions:** row delete/update and relationship delete-recreate apply only to the in-memory output copy. Delete/update API takes an explicit key or predicate + `expect_rows` (mismatch → error, nothing changed), rejects empty predicate, supports dry-run count, returns `rows_affected`. No implicit cascade: tables in enforced relationships are refused until P5 implements RI + cascade per grbit. Save never replaces an existing dest unless `overwrite = true` (CLI `--force`).

## Context
jetdb is a pure-Rust **read-only** reader for MS Access files (upstream states "Read-only (no write support)" in README.md:151, docs/lib.md:451, docs/wasm.md:197). User wants write capabilities in their fork. Fork created 2026-12-03 (`origin`=akimovmike/jetdb, `upstream`=dominion525/jetdb). `/Users/mikhail/code/jetdb` is a symlink to the same checkout.

Today: zero write code. No index B-tree reader, no key encoding/collation, no row encoders, data-page free-space/owner fields unread, tdef autonumber/free-map/per-index usage maps unparsed (table.rs:648 skips), form storage partly opaque (Blob `B` field, trailers, PropData, BlobDelta, TypeInfo GUID). Upstream already ships VM-side Access scripts (`testdata/form-generators/*.bas`, save-as-text exporter) → reuse in P0V.

## Glossary
- **0j** — qa-gate golden-master step: snapshot of CLI read output over all testdata on pre-change code; diffed after every phase.
- **PC** — "corpus checks": B-tree reader + round-trip + fsck over testdata, no VM needed.
- **fsck** — new strict consistency checker `write/fsck.rs` (does not exist yet).
- **DAO** — Microsoft Data Access Objects COM API, driven by PowerShell in the VM. **SaveAsText/LoadFromText** — Access COM calls that dump/load forms as text.
- **LVAL** — long-value (memo/OLE) storage pages. **tdef** — table-definition page(s). **Usage map** — bitmap of pages owned by an object. **grbit** — relationship flag word. **MSys*** — Access system tables; MSysObjects Type -32768 = form.
- **MSysAccessStorage tree** — Forms/{DirData, PropData, DirDataCopy, PropDataCopy, n/{Blob, TypeInfo, PropData, BlobDelta}}; Access-2000 files use the older MSysAccessObjects layout (refused for forms).
- **Sizes** — beads = tracker items; fleet clock S ~0.5–3 h, M ~3–24 h, L ~1–3 d; discovery-driven work in fleet-weeks.

## Architecture
- New `crates/jetdb/src/write/` behind cargo feature `write`; `pub mod write;` in lib.rs. Same crate: 79 fns take `&mut PageReader`, needed internals (`crypto`, `storage`, `form2000`, private data.rs decoders) are crate-private.
- **Overlay in `PageReader`** (file.rs): `dirty: HashMap<u32, Vec<u8>>` (decrypted pages, page 0 included), appended-page count, `generation: u64`. `read_page` checks overlay first (incl. page 0, which today short-circuits to `page0_buf`); writes invalidate the 1-page cache and bump generation; `page_count` includes appended pages. `DataSource` trait + auto-trait test (file.rs:940) untouched.
- **Staleness:** read-model structs (`TableDef`, catalog entries — public detached clones, table.rs:103-116, catalog.rs:15-35) stay **unchanged**. Writes go through a `WriteSession` that hands out its own handles (`TableHandle { name, generation }`) and caches defs internally; a handle older than the session generation → `WriteError::StaleHandle`. wasm caches (jetdb-wasm/src/lib.rs:30-36) cleared on generation change.
- **Source snapshot:** opening a write session opens the source **once**, records fstat identity (dev, inode, size, mtime), and copies through that same descriptor into an immutable private snapshot (sibling temp file opened `create_new`, or the owned `Vec<u8>` for `open_reader`/wasm) while hashing; after the copy it re-fstats and re-hashes the source — any mismatch → refuse (source changed during copy); all reads and the final serialize use the snapshot, never the live source, so external edits cannot leak in. Lock file (`.ldb`/`.laccdb`) present at open → refuse (someone has it open).
- **Transactions:** every public write call runs in a staging scope with a **page-level undo log**: before a call first touches a page it records that page's prior overlay state (prior bytes, or "not dirty"), plus allocator state, appended count, generation; any error → replay undo log; session stays usable. Fault-injection test fails each step of insert/update/delete/DDL incl. a 2nd call on already-dirty pages.
- **Page allocation:** reuse pages marked free in the global usage map first, else append at end of file; every allocate/free updates the owning object's usage map and the global map in the same transaction. Usage-map bitmap pages (type 5) and tdef continuation pages are classed `meta(owner)` — owned by the object whose map/tdef they hold, counted in fsck's page partition; inline→reference map promotion allocates its bitmap page through the same allocator and is atomic within the transaction.
- **Index maintenance:** output is always a new file, so touched indexes are **rebuilt by sorted bulk-load at save time** from the table's rows (what Compact produces), instead of incremental split/merge. Needs key encoding, not split logic.
- **Encoders** live next to their decoders (pub(crate), additive) so encode/decode can't drift; tdef extra fields parsed in table.rs leniently (unknown → keep raw, never a new read error). Real rebase surface: file.rs, lib.rs, Cargo.toml, additive fns in data.rs/table.rs/map.rs/format.rs.
- **Save protocol** (whole pipeline runs inside a staging scope: any error in (b)–(e) replays the undo log, so session state is unchanged after a failed save): (a) re-hash snapshot (guards tampering of the private copy); (b) rebuild touched indexes; (c) strict fsck over the overlay view — fail → error, nothing written; (d) serialize: overlay-or-source pages, page-0 header region re-encrypted with the fixed header RC4 key; (e) path API: unique sibling temp opened `create_new`, fsync file + dir, refuse if dest's `(dev, inode)` (or canonical parent+name when absent) equals source or snapshot (hardlink/symlink safe), publish with no-replace rename unless `overwrite`. Stream API `save_to(impl Write)` runs (a)–(c) before emitting byte 1 and restores session state on error; it is documented as **non-atomic for the sink** (a sink write error can leave a partial stream the caller must discard) — outside the atomic-publish guarantee, which only the path API gives.
- **Refusals at open-for-write:** Jet3; `db_key != 0`; Office encryption (`parse_encryption_info(page0).is_some()`); header version not in capability matrix. Test with `db2007-enc.accdb` and a Jet3 file.

## Capability matrix (positive allowlist; anything absent → `WriteError::Unsupported(what)`)
Rows = format cohort (Jet4 2000, Jet4 2002-03, ACE12 2007, ACE14 2010, ACE15 2013, ACE16/17 2016-19). Columns = features, each enabled only after its phase's VM gate passed **for that cohort** with a representative fixture: column types (Bool, Byte, Int, Long, Single, Double, Currency, DateTime, GUID, Text, Memo, OLE, Decimal, BigInt, DateTimeExt, Hyperlink-as-memo, AutoNumber), index key types, table features (validation rules, data macros, complex/calculated/replication/append-only columns, linked tables — all refused until listed), relationship kinds, form features (code-behind, subforms, ActiveX). Matrix is a const table in `write/caps.rs`; runtime detection reads header version + tdef/property flags. Header version alone can't split Jet4 2000 vs 2002-03 (`format.rs:48-62` has one Jet4 value): existing DBs are classified by a structural probe (MSysAccessStorage present → 2002-03 layout; MSysAccessObjects → 2000 layout; neither/both → ambiguous → forms refused); new DBs take an explicit output profile parameter.

## Phases (DAG)
```
0j golden master  (FIRST, before any edit)
P0 hygiene ─┐
P0V VM harness (step 0 = probe, kill gate) ─────────────┐ VM gates every phase
P0.5 system-table index survey ─┐                         │
PC corpus checks (fsck + map readers) ─┐
                                        └─ P1 overlay+snapshot+allocator+save ─┬─ P6 new DB (scripted templates)
                 └─ P2 rows: unindexed tables + non-key updates on indexed tables
                        ├─ P7a form spike (edit existing form property = LVAL update)
                        └─ P3a key encoding numeric + bulk rebuild + autonumber
                              └─ P3b text keys (General collation)
                                    ├─ P4 DDL ─ P5 relationships + RI/cascade
                                    └─ P7b clone form ─ P7c scratch form ─ P7d code-behind
P8 CLI/wasm/docs: incremental after each shipped phase
```
Parallel (worktrees): 0j first; then P0, P0V, P0.5, PC together; P1 internals (overlay, undo log, snapshot, allocator) may start alongside PC, but **P1's save API is enabled only after PC's complete strict fsck** (page accounting incl. meta pages, per-index usage-map refs table.rs:648, LVAL/overflow chains, B-tree ↔ rows) is green; P6 ∥ P2; P7a ∥ P3a/P3b. Serial: P1→P2→P3a→P3b→P4→P5; P7a→(P3b)→P7b→P7c→P7d. VM = single run queue with lock.

| Phase | Deliverable | Guards (fail-closed) | Oracle | Size |
|---|---|---|---|---|
| **0j** | qa-gate golden master: CLI `tables/schema/export/queries/prop/vba/form/macro` + wasm test outputs over all testdata, pre-change code | — | diff empty after every phase, built with and without `write` | S |
| P0 | `gh workflow disable release.yml` on fork + `if: github.repository == 'dominion525/jetdb'` on **every** publishing job (version, crates, npm, homebrew, gh release — npm runs on `workflow_dispatch` without `version`); README/AGENTS EN+JA fork note (git-dep install, no publish) | no tag pushed before guard | `gh workflow list` disabled; guard diff reviewed | S, 2–3 beads |
| P0V | **Step 0 probe (kill gate):** Access version/bitness (Windows ARM + x64 Access emulation on Apple Silicon), DAO `OpenDatabase`, `CreateDatabase(dbVersion40)` + ACE, SaveAsText/LoadFromText, headless run, hard-kill timeout, driver works (`prlctl exec --current-user` — needs Parallels Pro/Business + user runs `lean-ctx allow prlctl` — else shared-folder inbox/outbox watcher in a logged-in session). Fail → replan before P1. Then `scripts/vm/verify.ps1`: copy to local disk; DAO counts + rows→JSON; per-index Seek + index-order vs table scan; TableDefs/Fields/Indexes/Relations; **Access-side mutation step** (DAO inserts/deletes N rows forcing usage-map promotion + page overflow, then our fsck + DAO verify again); CompactDatabase last. Access COM with `AutomationSecurity = ForceDisable` (fixtures' VBA never runs), timeout + kill. Report: output sha256, commit sha, Access build, normalized (timestamps/GUIDs stripped) → `docs/vm-runs/` | VM lock (single queue) | probe report green | M, 4–6 beads |
| P0.5 | Dump index defs + sort-order field of MSysObjects / MSysAccessStorage / MSysRelationships / MSysACEs for every format cohort present in testdata | — | decides P3b dependency of P4/P5/P7b | S |
| PC | B-tree reader; **eligible corpus** = Access-written, Jet4/ACE, unencrypted files (counted, listed); semantic round trip (decode→encode→decode equal) for every row; canonical key encoding byte-equal vs stored index keys; raw byte preservation only for untouched pages; strict fsck (typed errors for skipped/malformed rows, full page accounting, LVAL/overflow/index chain reachability, index ↔ rows) | fsck error on an eligible Access-written file = our model wrong → fix model, not file | corpus green | L, 6–10 beads |
| P1 | Overlay + generation + undo-log transactions + source snapshot + **page allocator incl. global and per-object usage-map writers** + save protocol + refusals + capability-matrix skeleton | refusals above; dest==source by (dev,inode); source changed → refuse | every page forced through overlay → byte-identical (incl. page-0 header re-encryption); append 1 empty page → fsck + VM probe opens; inline→reference usage-map promotion test; source-modified-during-copy test | M, 4–5 beads |
| P6 | New DB from templates **generated by script on VM** (DAO `CreateDatabase` per cohort), scrubbed (owner SID, MSysACEs user, summary props, paths, timestamps); generator committed | unknown cohort → error | VM verify incl. Access-side mutation | M, 2–3 beads |
| P2 | Encoders for allowlisted types (plain UTF-16LE, LVAL inline/single/multi-page); insert/delete on tables with **no indexes at all (incl. no PK)**; update of **non-indexed columns on any table** keeping pg_row stable (overflow pointer if row grows) so index entries stay valid; data-page free space/owner bytes, tdef row count (allocator from P1); API with `expect_rows`/`rows_affected`/dry-run; Text length, numeric range, Required, AllowZeroLength enforced | allowlist only; refuse AutoNumber columns, validation rules, data macros, tables in enforced relationships, complex/calculated/replication/append-only/linked | PC round trip + fsck; synthetic growth tests (usage-map inline→reference promotion, multi-page LVAL, tdef chain); VM verify | L, 8–12 beads |
| P7a | Spike: edit one property of an existing form (MSysAccessStorage only) via P2 non-key LVAL update. VM single-property SaveAsText/LoadFromText diffs to learn `B` field, trailers, PropData/DirData/DirDataCopy rules. **Kill gate:** no repair-free open + Access re-save within ~1 fleet-week → stop forms, report | refuse MSysAccessObjects (Access-2000) forms; refuse forms with code-behind/subforms/ActiveX | Access COM opens in design view, saves, reopens; SaveAsText diff = only intended property | M–L, 3–5 beads |
| P3a | Key encoding for numeric/date/money/guid keys; bulk rebuild of touched indexes at save; AutoNumber counter (tdef) read/write; unique/PK enforcement before insert; unlocks insert/delete on tables whose every index is numeric-keyed | refuse text-keyed indexes, enforced relationships (until P5) | PC canonical key compare; VM Seek + index-order scan == table scan + Access-side mutation | L, 6–8 beads |
| P3b | Text keys, General collation (Jet4 legacy vs ACE 2010+ tables) | refuse sort orders not in matrix | PC canonical key compare over eligible corpus; VM | 1–2 fleet-weeks |
| P4 | tdef writer, MSysObjects row (Owner, DateCreate/Update, ParentId, LvProp), MSysACEs, create index on existing table (bulk build) | allowlist column types per cohort | VM TableDefs/Fields/Indexes + Access-side mutation + compact | L, 8–10 beads |
| P5 | Relationships: MSysRelationships rows (incl. ccolumn/icolumn) + FK logical-index entries both tdefs with index-ownership accounting (shared indexes not dropped); create validates existing data (no orphans) + parent key unique; edit = delete+recreate inside one transaction; **RI enforcement + cascade update/delete for jetdb mutations** (lifts the "enforced relationship" refusal from P2/P3) incl. cascade closure, cycles, composite + null keys | refuse mismatched types, non-unique parent, existing orphans | VM Relations; DAO orphan insert fails; cascade works; jetdb cascade result == Access cascade result on same fixture | M–L, 5–7 beads |
| P7b | New form = clone existing form storage + new MSysObjects row (-32768) + DirData entry; GUIDs regenerated per P7a findings | refuse source forms with code-behind/subforms/ActiveX/bound-to-missing source | Access opens original + clone independently; edit clone → original unchanged; save/reopen | L, 4–6 beads |
| P7c | From-scratch form. **Initial contract (fixed now):** single form, Detail section only (+ optional Form Header), unbound or bound to one existing table/query via RecordSource; controls Label, TextBox (bound via ControlSource or unbound), CommandButton (no event code), CheckBox, ComboBox with value list; properties Name, Caption, Left/Top/Width/Height, ControlSource, default font; no code-behind, subforms, ActiveX, images. Blob, TypeInfo, printer structs default from Access-generated reference forms. Kill gate: contract not met within ~1 fleet-week after P7b → stop, report; later gates only *extend* the contract | anything outside contract → Unsupported | VM: Access opens in Form view, bound TextBox shows table's first-record value, design view save + reopen without repair; SaveAsText of our form == SaveAsText of the same form built by hand in Access (normalized) | 1–2 fleet-weeks |
| P7d | Code-behind: MS-OVBA compression, VBA project rewrite, invalidate `_VBA_PROJECT` p-code cache. **Kill gate** at start | — | Access compiles module; event fires in a VM run with code enabled for that fixture only | 1–2 fleet-weeks |
| P8 | CLI subcommands (`cmd_xxx`/`run_xxx`, `--force` for overwrite), wasm write (bytes out of `Cursor<Vec<u8>>`, cache clear on generation), docs EN+JA | — | CLI integration tests; wasm tests | M per shipped phase |

Size, honest: whole program ~6–10 fleet-weeks (P3b + P7 dominate, discovery-driven). First slice (P0–P2: unindexed tables + non-key updates on any table) ≈ 1 fleet-week; numeric-keyed inserts/deletes (P3a) +L; most real tables (text keys) need P3b. Calendar adds VM availability + open decisions below.

## Obligation + failure matrix
inspected = verified at cited file:line by exploration/review agents (file.rs, table.rs, data.rs, release.yml), not yet by me directly.
| Slice | Must check | Can go wrong | Failure signs | Blocks action | Needs review |
|---|---|---|---|---|---|
| data / overlay (file.rs:427-645) | page 0 through overlay; cache + generation | page-0 short-circuit bypasses overlay; stale TableDef — inspected=agent | fsck/0j diff | P1 tests | code review |
| data / rows (data.rs:557-956) | encoder ↔ decoder | null-mask polarity, bool in mask, var offsets backwards — inspected=agent | round-trip diff | PC red | review |
| data / indexes | canonical keys, rebuild | wrong collation; compact hides it | Seek miss; index-order ≠ table scan | refuse unsupported; VM gate pre-compact | codex + Sonnet |
| data / pages | conservation | leak, double-own, dangling chain | fsck page accounting | save refused | review |
| data / RI | no orphans | write to related table before P5 | DAO Relations violation | refuse enforced-relationship tables until P5 | review |
| data / failure | rollback | partial mutation saved | fault-injection test | staging scope | review |
| security / encryption | refusal criteria | plaintext output of encrypted DB | test with db2007-enc.accdb | open-for-write refusal | review |
| security / paths | temp + publish | symlink clobber, alias to source | (dev,inode) test | create_new + no-replace | review |
| security / VM | fixture code | VBA/macros run on open | Access COM log | AutomationSecurity ForceDisable | — |
| privacy / templates | scrub | user SID/name in public repo | template diff review | scripted generation | review |
| ops / CI fork (release.yml) | every publish job guarded | dispatch → npm job — inspected=agent | Actions run on fork | disable + per-job guard | — |
| tests | fixtures untouched | test writes over testdata | git status dirty | copies under `target/tmp` (WASI forbids temp_dir) | — |
| docs | EN+JA pairs | drift | — | review checklist | — |
| API / wasm | caches | stale catalog/VBA/storage | wasm test | generation clear | review |
| money / UI | N/A — no money path, no UI (CLI only) | — | — | — | — |

## Invariant → guard map
| Invariant | Test | Prod runtime guard |
|---|---|---|
| Source never modified; external edits can't leak in | hash before/after; modify-source-mid-session test; lock-file test | snapshot at session open + re-hash at save; (dev,inode) dest refusal |
| Unsupported → error; failed call → rollback | one test per refusal; fault injection per step | capability allowlist checked before staging; staging scope restore |
| Strict fsck green before any byte emitted | fsck unit + corpus | save pipeline step (c), also for stream API |
| Pages conserved; chains reachable | fsck + synthetic growth tests | same fsck step |
| Index entries == rows, unique keys unique | PC + VM index-order scan | rebuild at save + uniqueness check before insert |
| Row decodes to written values | property tests | fsck re-decodes touched rows |
| No orphan rows | P5 RI tests vs Access cascade | refusal before P5; enforcement after |
| Read behavior unchanged | 0j diff every phase, with/without feature | lenient parsing of new tdef fields |
| Access opens + mutates output | VM verify (sha-bound report) per phase × cohort | N/A at runtime (no Access) — capability matrix only enables VM-proven cohorts |

## Open questions (answer before the phase that needs it)
1. Parallels edition (user unsure): P0V step-0 probe runs `prlctl --version` + test `prlctl exec`; Standard edition → shared-folder watcher. Access version + bitness also from the probe. **Before P0V.**
2. ~~Which ACE cohorts are must-have?~~ **Answered 2026-12-09 (user):** no Access 2016+ in the VM for now — the oracle is Access 2010. Files needing Access 2016+ (BigInt, ExtDateTime) are documented as **not tested** (README EN+JA) and stay refused in the capability matrix. Revisit when a newer Access is installed in the VM.
3. Collations in user's real DBs (General only?). Default: General. **Before P3b.**
4. Open an upstream issue about write interest? Default: no (outward-facing; user decides).

## Verification
- Every phase: `scripts/quality-check.sh` green; `cargo test -p jetdb --features write`; PC green; fsck green; 0j diff empty (with + without `write`).
- VM gate per phase × cohort: `scripts/vm/verify.ps1` incl. Access-side mutation; sha-bound normalized report in `docs/vm-runs/`.
- **Last step: qa-gate** — run-and-observe: CLI write commands on testdata copies → VM DAO/Access terminal check; UI/visual steps N/A (CLI only), listed in bundle.

## Review verdict
- verdict: NO-P0 — hard cap reached (3/3 rounds); R3 found 5 P1 (no P0), all folded into v4, **not re-gated** — remaining risk accepted via user approval at ExitPlanMode; each phase gets its own plan-review before code, which re-checks these areas
- rounds: R1 codex gpt-6-astra low (14 P1) + blind Sonnet (no P0, 10 P1, 11 P2) + comprehension probe → v2; R2 fresh codex gpt-5.6-terra high (2 P0, 4 P1) → v3 (+ user decisions); R3 fresh codex gpt-5.6-terra high (5 P1) → v4
- gated-by: fresh codex `task --fresh` gpt-5.6-terra high (R3)
- contract-version: 4
- date: 2026-12-03
- comprehension-probe: 6 gaps fixed (glossary, 0j ordering, P2 no-index meaning, allocation strategy, overwrite flag, crate decision) (trial to 2027-01-15)
- open P2 backlog: R1 Sonnet P2s folded where cheap (F9 API counts, F13 temp/fsync, F15 scripted templates, F16 encryption criteria, F17 eligible corpus, F18 page 0, F19 per-job guards, F20 sha-bound reports, F21 kill gates); none left open

## Phase log
- **2026-12-03 P0.5 — system-table index survey (verified, assumption holds).** Same index set in Jet4 (V2000, V2003), ACE12, ACE14, ACE17 test files (`jetdb schema -T <table>`):
  - MSysObjects: `Id` UNIQUE (Long), `ParentIdName` UNIQUE (Long + **Text**).
  - MSysAccessStorage (absent in Access-2000 files): `Id` UNIQUE REQUIRED, `ParentIdId` UNIQUE, `ParentIdName` UNIQUE (Long + **Text**).
  - MSysRelationships: `szObject`, `szReferencedObject`, `szRelationship` — all **Text**, IGNORE_NULLS.
  - MSysACEs: `ObjectId` REQUIRED.
  - ⇒ Creating any object (P4 tables, P5 relationships, P7b forms) inserts into a text-keyed index → depends on P3b, as planned. Editing an existing form's Blob (P7a) touches only MSysAccessStorage's non-key `Lv` column → P2 is enough.
  - Column sort-order field: not exposed by the CLI; read it in P3b from the tdef.
- **2026-12-09 P0V step 0 — probe (kill gate passed for Jet4, ACE12, ACE14).** Report: `docs/vm-runs/2026-12-09-p0v-probe.md`; runner `scripts/vm/vmrun.sh`, probe `scripts/vm/probe.ps1`.
- **2026-12-09 PC-1 — strict checker for pages, tables, rows (`jetdb::write::fsck`, feature `write`).** 0 Errors on 103 Jet4/ACE corpus files; 1 446 orphan-page and 7 row-count Warnings in `crates/jetdb/tests/fsck_baseline.txt`; 21 teeth/sweep/gate tests; Codex terra code review (3 P1: global-map bounds, type-0x09 profile, memory cap) fixed. Corpus facts in `docs/write-format-notes.md`. Next: PC-2 (index B-trees).
- **2026-12-09 PC-2 — index B-tree checks (`write/btree.rs`, numeric key encoder `write/keys.rs`).** All 2 553 corpus indexes walked, 0 Errors; keys compared against rows on 1 281 indexes, 175 verified empty, 1 097 key-Unchecked (881 Text — P3b). IGNORE_NULLS skips all-null keys only. Codex terra code review (4 P1: missing index usage map, partial-null UNIQUE duplicates, hostile child-pointer fan-out, unaccounted empty indexes) fixed. **PC complete** → next P1 (own plan + plan-review first).
  - Open question 1 answered: Parallels Pro/Business (`prlctl exec` works) — no shared-folder watcher needed. Oracle = Access 2010 RTM 32-bit on Windows 11 ARM64.
  - Access 2010 refuses files with Access 2016+ features (`extDateTestV2019.accdb`) ⇒ the ACE16/17-feature cohort can't be VM-verified with this VM and stays refused until a newer Access is installed (open question 2).
  - Access-side mutation uses DAO (`CurrentDb().Execute`): with `ForceDisable`, `DoCmd.RunSQL` is cancelled.

- **2026-12-10 P1 — overlay, snapshot, append-only allocator, usage-map writers, save protocol (feature `write`).** Plan `docs/write-plan-p1.md` (plan-review NO-BLOCKERS). `WriteSession` (`open`/`from_bytes`, cohort allowlist Jet4/ACE12/ACE14, refusals), undo-logged page overlay in `PageReader`, `append_empty_data_page` (global clear, owned + free-space maps, inline→reference promotion), `save_to`/`save` (fsck + gate on the serialized bytes before byte 1; hard-link no-replace publish, alias/lock/mode checks). Gate admits inherited object-less `PageLeak` warnings on untouched pages. Commits 906870e → 855a4c0. Access 2010 opens, mutates (rows land on the appended pages) and compacts all four outputs (Jet4/ACE14 × append/promote); fsck 0 Errors after Access mutation — `docs/vm-runs/2026-12-10-p1-verify.md`.
  - Access grows the global map by lengthening page-1 row 0 in 32-page steps ⇒ input for lifting the P1 growth refusal in P2.
  - Not run on Windows: the path API (`save`, alias check, rename-onto-directory failure) is cfg'd for it but only the unix tests ran; the 3-OS CI matrix exists in `ci.yml` but the fork has no CI runner yet.
  - wasm: `wasm32-unknown-unknown` build and `wasm32-wasip1 --no-run` are clean with the feature, but the wasip1 tests (incl. `snapshot_detects_change_between_passes`) have not executed: wasmtime is not installed locally and the fork has no CI runner.
  - Codex terra code review of the P1 range (1 P2: a failed nested `staged` step rolled back the enclosing scope too, and a handled error then panicked its commit) fixed: scopes are savepoints, a nested rollback undoes only its own writes (the plan's "nested begin joins outer" is superseded). VM output hashes unchanged by the fix.
  - P2 blocker carried over (P1 open question 3): the gate taints a whole object on any touched page, so writes to tables with an inherited `IndexKeyUnchecked` refuse.
- **2026-12-10 P2 — row encoders, insert/delete on tables with no index, non-key updates, `jetdb edit` (feature `write`).** Plan `docs/write-plan-p2.md` (plan-review CONDITIONAL, folded, approved). Gate rescoped per index (scope pages + key digest), `RawRow` positional row model (byte oracle 100% on 624 145 corpus rows), encoders + export-text parser, global-map growth, page/LVAL/map-remove writers, `WriteSession::{table_def, rows, insert, update, delete}`, CLI `jetdb edit` behind the CLI's own `write` feature. Commits 8540403 → f0ac40b and the docs commits after it. Access 2010 reads every written value, seeks every moved or updated key through its index, edits and deletes rows jetdb moved, mutates and compacts all 9 outputs (Jet4/ACE14 insert, update, grow; ACE12 insert; ACE14 testV2010 Table1 non-key updates; one ACE14 file made by the `jetdb edit` binary) — `docs/vm-runs/2026-12-10-p2-verify.md`.
  - Deviations from the plan: `relationship_columns_are_real_indexed` holds for enforced relationships only (`linkerTestV2007` Table1Table2 is not enforced and has no index; a non-enforced relationship has no RI to violate). Update refuses a complex column when it is set, not the whole table. F3: a fixed-size type stored as a variable column is written (p2 fixtures' cGuid); setting a variable type stored fixed is refused (cBin: the reader has no fixed Binary arm and reads it as NULL — an existing read gap). Added `WriteSession::catalog()` so the CLI reads table policy from the session snapshot (Codex terra review, the only finding).
  - Stubs: jetdb zero-fills a stub's tail where Access keeps the old bytes; Access 2010 accepts it, so `ZERO_STUB_TAIL` stays.
  - Fixtures: the seed rows' cBin/cOle are NULL (the VM fixture script's byte-array set silently did nothing). jetdb-written rows cover OLE; Binary has no Access check in P2: the only Binary column (cBin) is stored fixed, which F3 refuses to set. Variable-stored Binary is round-tripped by jetdb itself on corpus system tables (`update_variable_binary_roundtrips`); an Access check needs a fixture with a variable Binary column (deferred).
  - VM check script: DAO returns a GUID field as the text `{guid {...}}`; `verify-p2.ps1` unwraps it (the first run failed only on that). It also renders a midnight date as the date alone, as `value_text` does.
  - The Table1 non-key updates are their own output (`ace14-table1.accdb`, from `testdata/V2010/testV2010.accdb`) rather than part of the update files, which are built from the P2 fixtures. `### edit` sits after `### export` in `docs/cli.md` (plan: after `### macro`), as the write counterpart of export.
  - Not run: Windows path tests and wasm tests (no CI runner on the fork, no wasmtime locally), as in P1.
