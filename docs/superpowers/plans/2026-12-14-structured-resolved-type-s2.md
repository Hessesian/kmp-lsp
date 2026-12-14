# Structured ResolvedType S2 (identity) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: superpowers:executing-plans. Each task is test-first, ends with `cargo test`, `cargo clippy --all-targets -- -D warnings`, `cargo fmt` and one commit.

**Goal:** Two types are the same because they name the same declaration, not because they are spelled alike.

**Spec:** `docs/superpowers/specs/2026-11-03-structured-resolved-type-design.md` (S2 row, type algebra, decisions 1, 2, 6). `src/kotlin_type.rs` imports nothing from `indexer` or `resolver`.

## Departures from the spec

1. Identity resolves where types are compared, not at parse-in: `parser.rs` has no index (decision 1's fallback).
2. `Unresolved` is `Same` for the same written path **from the same file**. The spec says never, which would drop every unindexed type.
3. No `Local(site)` identity, no typealias expansion. Costs recall only.
4. No residue counter: with departure 1 it would count only compared types, which cannot answer the sidecar question it exists for. It stays open.

## Known limit

`resolve_same_package` reads `indexer.files` only, so a name written in a `jar:` file gets an identity only if it is a builtin or package-qualified. `#338·6084`/`#338·3128` are therefore fixed for source-declared libraries; compiled JARs behave as today.

### Task 1: Identity

**Files:** `src/kotlin_type.rs`, new `src/resolver/class_identity.rs`, `src/indexer/infer/deps.rs`, `src/resolver/infer_deps.rs`

**Interfaces:**
- `ClassIdentity { package, path }`; `TypeHead::Class { identity, written, scope }` (displays like `Unresolved`)
- `ResolvedType::identified(&self, &dyn Fn(&str, &Url) -> Option<ClassIdentity>) -> ResolvedType`, recursive
- `same_type(&self, &Self) -> TypeEquality { Same, Different, Undetermined }`; `join(&self, &Self) -> Self` (wider nullability when `Same`, else unknown)
- `InferDeps::class_identity(&self, written: &str, scope: &Url) -> Option<ClassIdentity>`, default `None`

**Rules:**
- `Unknown` anywhere is `Undetermined`. Arguments compare pairwise. Type parameters compare by name. `Different` needs two identified or structural heads.
- Identity: declarations visible from `scope` (the gating `names_type_in_scope` has today), all with one `(package, nested path)`; else, if nothing is visible, the builtin table; else `None`.
- Builtin table replaces `KOTLIN_BUILTIN_TYPES` membership here: collections are `kotlin.collections`, the `java.lang` run is `java.lang`, the rest `kotlin`.

**Tests:** `List<Apple>` vs `List<Banana>` differs; `List<Unknown>` is undetermined; unresolved `Item` from two files is undetermined; `Apple.join(Apple?)` is `Apple?`; a workspace `class List` in `a` is not `b`'s `List` (`#338·2949`, `#338·4829`); `a.Outer.Item`, `b.Outer.Item`, `Item` are three classes; one FQN in two JARs is one class; two star imports of one name give `None`; every builtin has a package (`#338·5829`).

### Task 2: Comparisons use identity

**Files:** `src/indexer/infer/expr_type.rs`, `src/indexer/infer/cst_lambda.rs`

- Elvis: `left.without_null().join(&right)`, existing nothing/nullability guards stay. The `BareName` arm returns the left type only and so loses the right side's `?`: carry the joined nullability into it.
- `if`: `then.join(&else)`; drop `written_at(uri)`.
- Lambda agreement holds `(String, Url)`: parse each with `from_declaration_text`, identify, require `same_type` across bindings and between `uri` and `written_in`.

**Tests**, red on `main`: elvis of same-named classes from two packages is unknown (`#338·5912`); `Apple? ?: Apple?` is `Apple?` both as an expression and as a local; `if` of same-named classes is unknown; lambda argument agreement compares each scope (`#339·9202`, `#339·8120`).

### Task 3: Keep the origin, delete the string comparisons

**Files:** `expr_type.rs`, `deps.rs`, `infer_deps.rs`, their tests, `tests/architecture_ratchet.rs`

- `infer_get_value_type` returns the getter's own type when it identifies from its declaring file; no `written_at(uri)`.
- `explicit_value_type`'s scope check also calls `names_type_in_scope`: move it to `class_identity(..).is_some()`.
- Delete `names_type_in_scope`, `same_type_in_scopes`, `type_paths_in`, and `written_at` if unused; port their tests; baselines to 0.

**Tests:** member and extension delegates returning `lib.Apple` stay `lib.Apple` when the caller has its own `Apple` (`#338·6084`, `#338·3128`, `#338·5266`); inherited member return resolves in the supertype's scope (`#337·1982`, expected green already).

### Task 4: Gates

- `tokens --resolve`, 3 largest corpus files, 3 release runs per side: no p95 regression beyond spread.
- Accuracy gate per spec decision 6, w = 2, with `scripts/accuracy-transitions.py`. Counts go in the PR.
