# Immutable index snapshot, cancellation and per-file analysis memo: design

**Status:** draft for maintainer review, 2026-12-26. Docs plus one ignored repro test; nothing implemented.
Written against `main` `aa80295e`. Covers F3 and F2 of
`docs/superpowers/plans/2026-12-26-rust-analyzer-architecture-gaps-side-plan.md`. Claims about this repo come
from code read or commands run at that commit; estimates are labelled *estimate*. rust-analyzer citations are
from the checkout at `ece721d`.

## Problem

### The half-applied window is real

`Indexer::index_content` (`src/indexer/apply.rs:1179`) clears `completion_cache[uri]`, bumps
`completion_epoch`, clears `sig_cache`/`sig_fast_cache`, parses, then calls `apply_file_result` (`:592`):

1. `remove_stale_for_uri` (`:609`) holds a read guard on `files[uri]` (the old `FileData`) and, map by map:
   `definitions[name].retain(file != id)` for each old name (leaves empty `Vec`s behind), `qualified.remove(key)`
   for both `pkg.Sym` and `pkg.FileStem.Sym`, `packages[pkg].retain`, then a full `iter_mut` over every
   `subtypes` and every `extension_by_receiver` shard. `files` itself is untouched.
2. `apply_contributions` (`:1015`): `content_hashes.insert`, `file_table` intern, `files.insert` (new data),
   then `definitions`, `qualified`, `packages`, `subtypes`, `extension_by_receiver`, then
   `bare_names_dirty = true`.

Each step takes and drops its own shard lock; nothing spans the sequence. A concurrent reader can see: between
1 and 2, old symbols in `files[uri]` but none in `definitions`/`qualified` (a symbol in both versions resolves
to nothing); inside 2, new `files[uri]` with `definitions`/`qualified` still empty for it; and mixes such as a
new `qualified` key before `subtypes`/`extension_by_receiver` are filled.

Wider windows of the same shape: `apply_workspace_result` (`:656`) resets then inserts file by file (the
comment at `:680-685` works around one symptom); `apply_sources_contributions` (`src/indexer/jar.rs:732`)
removes a whole batch first; `populate_from_symbols` (`jar.rs:948-959`) removes a JAR's tier-2 data first.

**Reproduced.** `concurrent_reader_never_sees_a_symbol_present_in_both_versions_go_missing`
(`src/indexer/apply_tests.rs`, `#[ignore]`) alternates two versions of one file that both declare
`com.example.Stable`, 2000 updates, 4 reader threads. It asserts after every single-threaded update that the
symbol is present, so every miss is mid-apply. Run with `--ignored`: 5 of 5 runs fail, each with about
2.4M reads, `Stable` missing from `definitions` in 918k to 970k of them and from `qualified` in 934k to
988k (about 38 to 40% of reads; time-weighted, since readers spin through the window).

There are many writers. Besides the actor's debounced reindex (in `spawn_blocking`,
`src/workspace/file_change_handler.rs:130`), 7 non-actor sites call `index_content`: `src/backend/mod.rs:245`
(watched files), `src/backend/handlers.rs:77` (document symbols), `resolver/resolve.rs:296`,
`indexer/infer/sig.rs:276`, `resolver/platform_types.rs:154`, `Indexer::ensure_indexed` (`indexer.rs:970`), `indexer/enrich.rs:233`.

**Delete path (verified with a throwaway test, not committed).** `handle_file_deleted`
(`src/workspace/document_handler.rs:149`) calls `remove_indexed_file` (`src/indexer.rs:925`), which removes only
`files[uri]`; every derived map and `content_hashes` keep the file. Recreated with the same content, the file
hits the content-hash fast path and never returns to `files`. Fix separately; in this design removal is an
empty contribution.

### Shared mutable state

`Indexer` (`src/indexer.rs:158-412`) has 55 fields (field names listed from that range by script, then grepped per
field over non-test `src` for refs and mutating calls; writes through helpers such as `FileTable::intern` are missed).

| Group | Fields | Written by | Invalidation today |
|---|---|---|---|
| Source of truth (7) | `files`, `live_lines`, `live_trees`, `content_hashes`, `library_uris`, `extracted_jar_sources`, `file_table` | apply path, did_change, did_open/close, read-path `index_content`; `file_table` is append-only | per-file remove-then-insert; delete leaks (above) |
| Derived index (7) | `definitions`, `qualified`, `packages`, `subtypes`, `extension_by_receiver`, `bare_name_cache`, `importable_fqns` | apply path, sources-JAR apply, JAR materialization (`extension_by_receiver`), first completion read (`bare_name_cache`, `importable_fqns`) | remove-then-insert; `bare_names_dirty` flag |
| Caches (9) | `completion_cache`, `last_completion`, `completion_epoch`, `this_ext_ancestor_cache`, `bare_names_dirty`, `unopened_parses`, `repair_candidates`, `sig_cache`, `sig_fast_cache` | all on read paths except clears | hand clears in `index_content`, `reset_index_state`, `invalidate_completion_cache`, `store_live_tree` |
| JAR tiers (14) | `jar_table`, `jar_qualified`, `jar_bare_names`, `jar_extension_receivers` (tier 1); `jar_files`, `jar_definitions`, `jar_uri_to_defs`, `jar_symbol_packages`, `materialized`, `materialization_failed` (tier 2); `jar_symbol_cache`, `jar_cache_save_throttle`, `jar_sidecar`, `jar_phase` | scan handler (tier 1), read-path promotion (tier 2) | never cleared on reindex by design; per-JAR remove-then-insert |
| Orchestration and config (18) | `workspace_root`, `parse_sem`, `parse_count`, `client_label_details_support`, `indexing_in_progress`, `pending_reindex`, `pending_reindex_root`, `pending_reindex_max`, `parse_tasks_completed`, `parse_tasks_total`, `scheduled_paths`, `workspace_pinned`, `last_scan_complete`, `ignore_matcher`, `source_paths_raw`, `workspace_source_roots`, `module_dependencies`, `enrichment` | actor, scan, CLI | n/a |

Request-scoped state lives outside `Indexer`: the sidecar budget is a `&mut usize` threaded through calls;
`diagnostic_generation` is in `FileChangeHandler` (`file_change_handler.rs:33`).

Read-path writers (`grep -rnE PATTERN src --include=*.rs | grep -vE '_tests\.rs|/tests\.rs|test_helpers' | wc -l`):
`ensure_jar` 36 (20 in `src/features` + `src/resolver`), `materialize_jar_on_demand` 8, `sidecar_budget|\bBudget\b`
39, non-actor `index_content` 7, read-path cache inserts at `sig.rs:239,258`, `resolver/complete.rs:2083`,
`features/completion.rs:264`, `infer/speculative.rs:271`, `parse_unopened`, `ensure_bare_names_fresh`
(`complete.rs:1718`). `lock order|deadlock|re-entran|reentran` comments: 11. Request cancellation: none.

A latent race follows from caches written after compute: a request computing against the old index inserts
into `sig_cache` after `index_content` has cleared it. Only completion guards this (`completion_epoch`).

## Goals and non-goals

Goals: a reader never observes a partly applied change; one writer; reads never insert into shared index
maps; every memo is keyed by a revision so it cannot go stale and nobody clears it by hand; long requests can
stop early when the revision moves.

Non-goals: salsa-style dependency tracking (a memo is valid for exactly one revision); incremental parsing;
scope-aware resolution (F1); one inference engine (F4); changing the on-disk cache formats in the first steps.

## Design

### `Revision` and the single writer

One `IndexWriter` (owned by `workspace::Actor`, `&mut self`) holds the working copy; every mutation is a `Change`:

```rust
pub(crate) struct Revision(u64); // src/indexer/revision.rs; Copy + Ord
pub(crate) enum Change { FileParsed(FileIndexResult), FileRemoved(FileId), Workspace(WorkspaceIndexResult),
                         LibraryBatch(Vec<FileContributions>) }
impl IndexWriter { pub(crate) fn apply(&mut self, changes: Vec<Change>) -> Arc<IndexSnapshot>; }
```

Parsing stays parallel (`Indexer::parse_file` is already a pure associated fn, `apply.rs:575`); only the
apply is serialised. Read paths that call `index_content` today parse into a request-local `FileData` instead
(they need the data for this request only) and send `Change::FileParsed` to the actor so later requests see it.

### `IndexSnapshot`

```rust
pub(crate) struct IndexSnapshot {   // impl IndexRead (src/indexer/resolution.rs), unchanged surface
    pub(crate) revision: Revision,
    files: imbl::HashMap<FileId, Arc<FileData>>, library: imbl::HashSet<FileId>,
    definitions: imbl::HashMap<Arc<str>, Arc<[SymbolLoc]>>, qualified: imbl::HashMap<Arc<str>, SymbolLoc>,
    packages: imbl::HashMap<Arc<str>, Arc<[FileId]>>, subtypes: imbl::HashMap<Arc<str>, Arc<[SymbolLoc]>>,
    extension_by_receiver: imbl::HashMap<Arc<str>, Arc<[ExtensionEntry]>>,
    file_table: Arc<FileTable>, jars: Arc<JarStore>,  // both append-only, shared across revisions
    bare_names: OnceLock<Arc<BareNames>>,              // replaces bare_name_cache, importable_fqns, dirty flag
}
```

Publishing: `Indexer::current: RwLock<Arc<IndexSnapshot>>`, locked only to swap or clone one `Arc`
(`Indexer::snapshot() -> Arc<IndexSnapshot>`); no new dependency for the swap. This mirrors `AnalysisHost::analysis` handing out a clone of the database
(`crates/ide/src/lib.rs:194-196`) and `GlobalState::snapshot` (`crates/rust-analyzer/src/global_state.rs:569`).

Structural sharing: `imbl` maps (HAMT, a new dependency) copy only the path to each changed key, so a one-file
edit costs O(changed keys x log n) and snapshots share every other node; `Arc<[T]>` values copy one small slice
per changed name. Without a dependency, 64 `Arc<HashMap>` shards with `Arc::make_mut` copy a whole shard per
touched key: 242,467 `qualified` entries (2026-07-04 plan) is ~3.8k per shard, up to 20 shards for a 20-symbol
file (*estimate*), too much per keystroke.

Memory (*estimate, to be metered*): baseline 269.6 MB accounted, 486.9 MB warm-load peak on a 12,621-file
corpus (2026-07-04 plan), peak later 270.5 MB (lazy-library design). HAMT nodes add a per-entry spine cost
over hashbrown. Gate each map move with `memory_retainer_profile`: at most +10% steady accounted, no rise in
warm-load peak. Startup moves owned results into the first snapshot, so its peak is unchanged; a full reindex
keeps the old snapshot alive while building the new one (up to 2x the derived index, transiently) instead of
today's "readers see an empty index".

### JAR tier 2 as per-`JarId` cells

```rust
pub(crate) struct JarStore { slots: Vec<JarSlot> }   // indexed by JarId, append-only
pub(crate) struct JarSlot { path: PathBuf, symbols: OnceLock<Result<Arc<JarSymbols>, MaterializeFailed>> }
pub(crate) struct JarSymbols { files: Vec<Arc<FileData>>, definitions: HashMap<Arc<str>, Vec<SymbolLoc>>,
                               extensions: HashMap<Arc<str>, Vec<ExtensionEntry>>, symbol_packages: Vec<Arc<str>> }
pub(crate) enum JarLookup { Ready(Arc<JarSymbols>), Failed, Deferred } // Deferred: budget spent or sidecar busy
impl JarStore { fn symbols(&self, jar: JarId, budget: &mut SidecarBudget) -> JarLookup; }
```

Tier 1 (`jar_qualified`, `jar_bare_names`, `jar_extension_receivers`) becomes immutable per scan and moves into
the snapshot. A by-name lookup goes name to candidate `JarId`s (tier 1) to `JarStore::symbols` per candidate.
`symbols` returns `get()` if set; otherwise, if the budget allows and `try_lock_sidecar_bounded` succeeds, it
materialises and calls `OnceLock::set` (a lost race is harmless: same immutable data). Nothing is inserted
into a map shared with the workspace index, so `jar_files`, `jar_definitions`, `jar_uri_to_defs`,
`jar_symbol_packages`, `materialized`, `materialization_failed` and the JAR half of `extension_by_receiver`
go away, and `ensure_jar*` collapses into `JarStore::symbols`. `JarLookup::Deferred` replaces the bare
`bool` so callers can tell "no such symbol" from "not loaded yet". `jar_symbol_cache` and its save throttle
stay as the disk-cache layer behind the cell. Filling a cell bumps `JarStore::generation: AtomicU64` but
not `Revision`.

### Cancellation

`CancelToken { started_at: Revision, latest: Arc<AtomicU64> }` with `fn check(&self) -> Cancellable<()>`,
`type Cancellable<T> = Result<T, Cancelled>`. A request takes `(Arc<IndexSnapshot>, CancelToken)` once. Its
result stays correct for its snapshot, so cancellation is an optimisation; the backend maps `Cancelled` to LSP `ContentModified`. rust-analyzer unwinds
instead (`Analysis::with_db`, `crates/ide/src/lib.rs:970-976`, `Cancellable` at `:154`); explicit `Result`
at a few loops avoids `UnwindSafe` concerns around this repo's `Mutex`es. Check points (outer loops only):
`walk_hierarchy`/`walk_hierarchy_breadth_first` (`src/resolver/hierarchy.rs:37,85`), the per-node loop of
each pass in `src/features/*_diagnostics.rs` (5 files), `workspace_importers_of` (`src/indexer/lookup.rs:140`),
find-references candidate verification, completion candidate enumeration, and before any `rg`/sidecar call.

### `FileAnalysis` memo

```rust
pub(crate) struct FileAnalysis {
    key: AnalysisKey, doc: Arc<LiveDoc>,            // key = (FileId, Revision, DocVersion)
    repair_candidates: OnceLock<Arc<Vec<LiveDoc>>>,
    scope: OnceLock<Arc<FileScope>>,                // imports resolved to candidates; F1 fills it in
    body_types: DashMap<NodeKey, Resolution<ResolvedType>>, this_receivers: DashMap<NodeKey, Arc<[String]>>,
}
pub(crate) struct NodeKey { start_byte: u32, end_byte: u32, kind_id: u16 }
pub(crate) enum DocVersion { Indexed(Revision), Live(i32 /* LSP version */) }
```

`CstQuery` (`src/indexer/infer/mod.rs:133`) is `{ node, doc, deps, uri }` and answers `expr_type()`,
`lambda_scope()` and `all_this_receivers()`. `CstQuery` gains `analysis: &FileAnalysis` and memoises
`expr_type` and `all_this_receivers` per node, checking the map by `NodeKey` first. tree-sitter `Node` borrows the tree, hence the byte-range key. A
whole-body eager pass (`InferenceResult` per body, `crates/hir-ty/src/infer.rs:122,761`) is a later step
once diagnostics prove they visit every node anyway. Interior mutation here is allowed by AGENTS.md's rule
because it is isolated to one immutable (snapshot, document) pair.

Results that hit `JarLookup::Deferred` are not memoised: the resolution type carries `Completeness`
(`Complete | Partial`) and only `Complete` is inserted, so a later request with budget left can do better. This
answers the side plan's durability question without a second revision class. rust-analyzer uses durability
for library roots (`crates/base-db/src/change.rs:93-99`); here library data never invalidates memos because
JAR cells are immutable once set.

Storage: `Indexer::analyses: Mutex<Lru<FileId, Arc<FileAnalysis>>>`, entries replaced when the key differs.
`Indexer::file_analysis(&self, snapshot, uri) -> Arc<FileAnalysis>`. Capacity starts at the current 32.

### What happens to each cache

| Cache | New home | Deleted code |
|---|---|---|
| `sig_cache`, `sig_fast_cache` | `RevisionScoped<DashMap<..>>` on the snapshot side; dropped when the revision moves | clears at `apply.rs:1201-1202`, `indexer.rs:622-623`; fixes the stale-insert race |
| `this_ext_ancestor_cache` | revision-scoped, then a `FileAnalysis` field | clears in `invalidate_completion_cache` |
| `last_completion` + `completion_epoch` | single entry keyed `(uri, context_key, Revision, jar generation)` | `completion_epoch`, the epoch check in `features/completion.rs:254-266` |
| `completion_cache` | revision-scoped | remove in `index_content`, clear in `reset_index_state` |
| `diagnostic_generation` | stays: it guards LSP publishing of debounced work, not index state | none |
| unopened-file parse LRU | becomes the `FileAnalysis` LRU (`doc` field); already keyed by `Arc` identity of lines | `unopened_parses`, `UnopenedParse` |
| `repair_candidates` | `FileAnalysis::repair_candidates` | removes at `live_tree_impl.rs:68,118` |
| `bare_names_dirty`, `bare_name_cache`, `importable_fqns` | `IndexSnapshot::bare_names` `OnceLock` | dirty flag, the workaround at `apply.rs:680-686` |

**Existing designs.** `docs/agent-reference.md` Pattern A calls `WorkspaceActor` the `GlobalState` and says
`snapshot()` clones `Arc<Indexer>`; this design makes that snapshot immutable, with the actor owning
`IndexWriter`. The lazy-JAR design keeps its tiers, bounded sidecar lock and budgets; only tier-2 storage moves.

## Migration (one consumer at a time; each step passes `cargo test`, `cargo clippy --all-targets -- -D
warnings` and the resolution-accuracy benchmark with gains, losses and retargets reported)

1. **Revision and single writer.** Add `Revision` (bumped at the end of each apply) and route the 7 non-actor
   `index_content` sites through `Change::FileParsed` (read paths parse locally). Fix the delete path as
   `Change::FileRemoved`. Deletes: read-path writes to `files`. Recommended first step: small, no memory
   change, and it makes every later step single-writer.
2. **`qualified` into the snapshot** (25 refs). Readers via `IndexRead`. Deletes the `qualified` DashMap.
3. **`definitions`, `packages`, `subtypes`, `extension_by_receiver`** one per PR. Deletes each DashMap and
   `remove_stale_for_uri`'s matching block; `bare_names` `OnceLock` lands with `definitions`.
4. **`files`** (134 refs; split by consumer directory). Un-ignore the repro test here. Deletes
   `remove_stale_for_uri`, `reset_index_state`'s retain passes.
5. **Revision-scoped caches**: `sig_*`, `completion_cache`, `last_completion`; deletes `completion_epoch`.
6. **JAR cells.** Deletes the six tier-2 maps and the `ensure_jar*` family.
7. **Cancellation** at the listed loops.
8. **`FileAnalysis`**: unopened LRU and `repair_candidates` first, then `body_types` for diagnostics, inlay
   hints and semantic tokens; deletes `this_ext_ancestor_cache` and `call_arg_diagnostics`' local
   `sig_cache` (`src/features/call_arg_diagnostics.rs:43`).

Until a request holds one snapshot end to end, consumers call `indexer.snapshot()` per lookup: each lookup is
consistent, two lookups in one request may see different revisions. That is strictly better than today.

## Risks

- **Memory:** HAMT spine and full-reindex 2x transient (above). Meter per step.
- **Lock contention:** the swap lock covers one `Arc` clone; the single writer serialises applies, so batch
  `Change`s per actor turn (Pattern D in `agent-reference.md`).
- **Latency on large workspaces:** apply becomes O(changed keys x log n); `remove_stale_for_uri` already scans all
  of `subtypes`/`extension_by_receiver` per edit (`apply.rs:637-642`), so keep a per-file list of touched keys.
- **Freshness:** a locally parsed file is invisible to the next request until the actor applies it, and helpers
  like `collect_fun_params_text` that re-read the index after `index_content` must take the `FileData` instead.
- **Cache formats:** the snapshot is in-memory only; bump `FileCacheEntry`/JAR cache versions if their types change.

## Alternatives considered

- **Full salsa:** gives dependency-tracked memos and cancellation, but needs inputs as salsa structs and every
  index read as a query; that is the F1 and F4 work done first. Rejected for now; `Revision` plus `FileAnalysis`
  can later become salsa inputs and a tracked function.
- **Keep `Arc<Indexer>`, add a revision counter only:** cheap, fixes stale cache inserts, but readers still see
  half-applied files (the repro test stays red). A whole-request `RwLock<()>` around apply would fix that but
  blocks the writer behind long requests (`jar.rs:1410` records a 22 s inlay compute) and every reader
  during a workspace apply. Kept only as step 1's counter.

## Open questions

- Is `imbl` acceptable as a dependency, or is a hand-rolled persistent map wanted?
- Should `live_lines`/`live_trees` join the snapshot (one text source, side plan item 8) or stay separate?
- Is `ContentModified` on revision change right for hover and inlay, or only for diagnostics and references?
- Which read-path `index_content` sites need the result visible to the next request immediately?

**Not verified:** no step was prototyped or timed; memory numbers come from the 2026-07-04 and 2026-07-10
documents, not re-measured; the JAR and sources-JAR batch windows were read, not reproduced.
