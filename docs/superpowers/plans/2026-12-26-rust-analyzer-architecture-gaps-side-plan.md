# Architecture gaps vs rust-analyzer: side plan

Status: roadmap, not an execution plan. Nothing here is started. Each item needs its own design doc and
plan before work begins. This plan sits beside the structured `ResolvedType` track (S1 done, S2 in PR #362,
then S3 substitution, S4 selected callable, S5 sweep) and the `Resolution<T>` ambiguity migration. It does not
replace them.

## Why this exists

Review rounds on #362 kept finding siblings of one defect: types identified by spelling, looked up by name, or
lowered in the wrong file. A scouting pass compared how rust-analyzer (checkout `ece721d`) does these jobs with how
kmp-lsp does them, to separate workarounds from missing foundations. No rust-analyzer piece is wholly absent here.
Four foundations are missing, and most workarounds trace back to them.

The counts below come from greps run during the scouting pass at `main` `aa80295e`. Test files are excluded and
nothing was timed or profiled, so every cost claim is from reading code. By-name counts are upper bounds.

## The four missing foundations

### F1. Scope-aware name resolution

- **rust-analyzer:** a resolved def map per module plus a scope chain built at the cursor
  (`hir-def/src/nameres.rs`, `hir-def/src/resolver.rs`).
- **kmp-lsp workaround:** `resolve_symbol(name, qualifier, from_uri)` (`src/resolver/resolve.rs`) knows nothing about
  scope. `ResolveIo` grew five variants with a "first global-defs match" tail fallback. `src/resolver/tie_break.rs`
  (about 336 lines) settles the collisions that follow. `MAX_BY_NAME_DEFS = 64` caps by-name scans. About 406 of 2083
  functions take a `name`/`fqn: &str`.
- **Proper design:**
  - a per-file `FileScope`, computed once per file revision: explicit, star, default and same-package imports,
    each resolved to candidate sets;
  - a `Resolver` built at a position: locals (`local_binding_at`), then implicit receivers and class members, then
    `FileScope`, then module dependencies. It answers `Resolution<T>`;
  - the global by-name scan becomes an explicit `Unresolved` fallback.
- **Status:** unplanned. The `Resolution<T>` work only changes cardinality.
- **Effort and risk:** L. High recall risk: gate every step with the resolution-accuracy benchmark.
- **Deletes:** the `ResolveIo::{NoRg, ScopedOnly, HierarchyAmbiguitySafe}` tail fallbacks, most of `tie_break.rs`, the
  `MAX_BY_NAME_DEFS` cap at by-name call sites, the `(uri, var_name)` thread-local cycle guard.
- **Prerequisites:** S4 (`SelectedCallable`) and S2 (`ClassIdentity`).
- **Kotlin precedence to implement** (from the Kotlin compiler, which beats the website docs): local and class scopes;
  explicit imports (an `as` alias hides the original name); same package; default named imports; all explicit star
  imports as one scope (two different classes found is an ambiguity); default star imports; low-priority default
  star imports (`java.lang.*`, JVM only). On the JVM `import foo.*` cannot shadow `String`; in common code it can.

### F2. Memoised per-file and per-body results

- **rust-analyzer:** salsa queries; one `InferenceResult` per body (`hir-ty/src/infer.rs`).
- **kmp-lsp workaround:** about eight hand-invalidated caches: `sig_cache`, `sig_fast_cache` (cleared wholesale on
  reindex), `this_ext_ancestor_cache`, `last_completion` with `completion_epoch`, `diagnostic_generation`, a 32-entry LRU
  of unopened-file parses, `repair_candidates`, the `bare_names_dirty` flag. Nothing memoises per body, so four
  diagnostic passes, semantic tokens and inlay hints each re-resolve every identifier.
- **Proper design:** a `Revision` bumped per index apply, and `FileAnalysis { scope, body_types }` computed lazily per
  (file, revision) behind an `OnceLock`. Every feature reads it. Caches are keyed by revision and never cleared by hand.
  Full salsa is not needed.
- **Status:** designed together with F3 in `docs/superpowers/specs/2026-12-26-index-snapshot-and-analysis-memo-design.md` (draft).
  Memos live for one revision; results that hit a budget-deferred JAR are not memoised, which answers the
  durability question below without a second revision class. Also found: `sig_cache` can take a stale insert
  after `index_content` clears it (only completion has an epoch guard).
- **Effort and risk:** L, medium.
- **Deletes:** the caches above and their invalidation code. Also makes cycle handling a property of the query
  (see item 9 below).

### F3. Immutable snapshot and cancellation

- **rust-analyzer:** `Analysis` snapshots, `Cancellable` (`ide/src/lib.rs`).
- **kmp-lsp workaround:** the "snapshot" is a clone of `Arc<Indexer>`: the same object with 55 fields (7 source
  of truth, 7 derived index, 9 caches, 14 JAR tiers, 18 orchestration/config). Read paths mutate the index:
  promote-before-read, 36 `ensure_jar*` references, 8 `materialize_jar_on_demand`, 39
  `sidecar_budget`/`Budget` references, and 7 non-actor `index_content` call sites. 11 lock-order/deadlock
  comments. There is no request cancellation.
- **Proper design:** `Arc<IndexSnapshot>` with immutable maps swapped atomically by the actor on each apply. Requests
  take one snapshot and check a revision for cancellation. Tier-2 JAR data becomes a per-`JarId` lazy cell
  (`OnceLock<Arc<JarSymbols>>`) that the snapshot points to, so reads never insert into shared maps.
- **Status:** designed in `docs/superpowers/specs/2026-12-26-index-snapshot-and-analysis-memo-design.md` (draft), although AGENTS.md
  already requires read paths to be pure `&self`. Recommended first step: a `Revision` plus a single writer
  (route the 7 non-actor `index_content` sites through the actor).
- **Effort and risk:** L, high (concurrency and memory).
- **Deletes:** promotion and budgeting inside read paths, the re-entrancy comments.
- **Half-applied window: real.** `apply_file_result` removes a file's entries map by map, then inserts map by
  map, with no lock spanning both. The ignored test
  `concurrent_reader_never_sees_a_symbol_present_in_both_versions_go_missing` (`src/indexer/apply_tests.rs`)
  fails 5 of 5 runs: a symbol present in both versions is missing from `definitions`/`qualified` in about 38-40%
  of reader probes (time-weighted). Also found: file deletion removes only `files[uri]`, leaving derived
  entries and the content hash, so a recreated identical file is never re-indexed.

### F4. One inference engine

- **rust-analyzer:** body lowering into an expression store separate from the syntax tree (`hir-def/src/expr_store.rs`).
- **kmp-lsp workaround:** two engines. The string engine is `resolver/infer.rs`, `resolver/infer_lines.rs` and parts of
  `rg.rs`. The CST engine is `indexer/infer/*`. `FileData` pre-extracts `rhs_types`, `method_call_rhs`,
  `field_access_rhs` and `type_annotations` as `(line, name, text)` tuples as a stand-in for a lowered body.
- **Proper design:** fold the string engine into `CstQuery` and delete it, with finer summaries keyed by declaration id
  instead of line plus name.
- **Status:** loosely planned (the 2026-06-30 design says it folds in incrementally, but defines no slice; the
  `ResolvedType` spec lists the string engine as a non-goal).
- **Effort and risk:** L, medium.
- **Deletes:** the tuples above, `infer_lines.rs`, most of `resolver/infer.rs`.

## Lower-ranked gaps

| # | Gap | Workaround today | Status | Effort |
|---|---|---|---|---|
| 5 | Type lowering with owner context | `with_origin`, `last_segment`, `strip_nullable` string handling | planned: S1 to S5 | n/a |
| 6 | Method-resolution probing (receiver steps, candidate assembly) | about 8 separate supertype-walk entry points, each with its own precedence | partly planned: S4 | M to L |
| 7 | Stable declaration ids | `SymbolLoc` doubles as identity and shifts on edit; `container: Option<String>`; `subtypes` keyed by short name | partly planned: S2 `ClassIdentity`, S4 `CallableIdentity` | M |
| 8 | One text source (VFS) and in-memory search scopes | three text sources (`live_lines`, `FileData.lines`, disk); 8 request-time disk reads; references shell out to `rg` and can miss unsaved buffers | unplanned | M |
| 9 | Cycle handling as a property of the query system | depth caps, 59 functions taking a depth or budget, a thread-local visited set | deferred behind F1, F2 and item 7 | S after those |
| 10 | Source-root partitioning | one global symbol universe; module dependencies used only as a last-resort narrowing | unplanned | M |
| 11 | Incremental reparse, one tree per file | only the last full-text change is used; each edit parses twice | unplanned, latency only | S to M |
| 12 | Symbol index and import map | `bare_name_cache` and `importable_fqns` rebuilt wholesale | unplanned | S to M |
| 13 | Shared semantic classification | mostly in place (`cst_symbol`, `resolver/identity.rs`, `CstQuery`); features have few direct `Indexer` reads left | done or ongoing | S |
| 14 | Synthetic members (the macro-expansion analogue) | name checks such as `LAMBDA_RESULT_FNS`, getter and `componentN` handling | partly planned: S4 | M |

## Order

1. **F3 and F2 first, together.** They are the base for F1, for cycle handling and for the diagnostics cost. Start
   with the revision model and the immutable snapshot, then add the `FileAnalysis` memo.
2. **F1 next**, landed beside `resolve_symbol` and migrated one consumer at a time, as the unified-resolution doc
   already does. Schedule it right after S4.
3. **Declaration ids (7), then F4.** Treat F4 as the string-domain counterpart of S5.
4. Items 8, 10, 11, 12 and 14 are independent and can be picked up when they block something.

Dependencies: F1 needs S2 and S4. Item 9 needs F1, F2 and item 7. F4 benefits from item 7.

## Rules for every step

- Read paths stay pure `&self`. Features ask; they do not dig (`tests/architecture_ratchet.rs` baselines only go down).
- Each slice ships behind the existing gates: `cargo test`, `cargo clippy --all-targets -- -D warnings`, and the
  resolution-accuracy benchmark. Report gains, losses and retargets; do not accept an unexplained net loss.
- Every fix gets a test verified red first.
- Migrate consumers one at a time and delete the old path in the same slice that empties it.

## Open questions

- F3: answered, the half-applied window is observable (see F3). Open: is `imbl` acceptable as a dependency?
- F1: how reliable is per-file source-set data? JVM-only default imports (`Thread`, `Class`, `Object`, `Runnable`,
  `kotlin.jvm.*`) cannot be gated without it. `workspace.json` is often missing, so a fallback is needed.
- F2: is a plain revision counter enough, or does a library tier need its own durability class (as rust-analyzer
  does for library roots)? Proposed answer in the design doc: a revision counter plus "never memoise a
  budget-deferred result".
- Typealias pairs that must count as one class (`kotlin.Exception` and `java.lang.Exception`): the full exemption
  list in the Kotlin compiler was not read.

## What was not verified

No tests, benchmarks or profiler runs back this plan. The rust-analyzer citations are at `ece721d` and may have
moved. The sidecar, the Java engine and how `references_verify` classifies hits were not examined. The boundary
between S2 and items 6 and 7 is as the S2 spec describes it, not checked against PR #362.
