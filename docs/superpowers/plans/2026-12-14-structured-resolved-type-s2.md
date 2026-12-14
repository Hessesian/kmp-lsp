# Structured ResolvedType S2 (identity) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Two types are the same because they name the same declaration, not because they are spelled alike.

**Architecture:** `ClassIdentity` joins the type head. `ResolvedType::identified` swaps `Unresolved` heads for `Class` heads through one `InferDeps` method, at the places that compare types; `same_type` and `join` are then pure. The `(String, Url)` comparisons and `same_type_in_scopes`/`names_type_in_scope` go away.

**Tech Stack:** Rust, tree-sitter-kotlin, the existing `Indexer` resolver.

**Spec:** `docs/superpowers/specs/2026-11-03-structured-resolved-type-design.md` (S2 row, "The type algebra", "Unknown propagation", decisions 1, 2, 5, 6)

## Global Constraints

- AGENTS.md: no abbreviated names, no `and` in function names, no section comments in bodies, every fix has a test.
- `cargo test`, `cargo clippy --all-targets -- -D warnings`, `cargo fmt` after every task.
- Layering: `src/kotlin_type.rs` is rank 0. It imports nothing from `indexer` or `resolver`.
- Ratchet baselines only go down.
- `same_type` with `Unknown` anywhere is `Undetermined`; `join` with `Unknown` is `Unknown`; common supertype is not computed.
- Identity is never lazy and never cached across requests.

## Departures from the spec (confirm before executing)

1. Identity resolves in `identified`, at comparison sites, not inside `from_syntax`/`from_declaration_text`. `parser.rs` lowers at parse time with no index. This is decision 1's stated fallback.
2. Two `Unresolved` heads with the same written path **and the same scope file** are `Same`. The spec says never. The strict rule would drop inferences for every type the index does not hold, and one file cannot mean two things by one name (type parameters excepted, handled by their own head).
3. No `Local(site)` identity and no typealias expansion. Both compare as not-same, which reads as `Unknown`, so the gap costs recall, never a wrong answer. No consumer today.
4. `#337·1982` looks fixed already (`resolver/infer.rs` walks with `super_uri`). Task 4 pins it with a test only.

## Review Focus

- A workspace `class String` or `class List` next to a file that means the builtin: not the same type.
- The same class reachable from two JARs (34% of JAR classes): the same type.
- Nested `a.Outer.Item` vs `b.Outer.Item`, and `Outer.Item` vs a top-level `Item`: not the same.
- A file with a star import that resolves a name to two packages: no identity, type stays unknown, no panic.
- A type written in a `jar:` or unopened file: identity uses that file's package, not the caller's.

---

### Task 1: `ClassIdentity`, `identified`, `same_type`, `join`

**Files:**
- Modify: `src/kotlin_type.rs`
- Test: `src/kotlin_type_tests.rs`

**Interfaces:**
- Produces:
  - `pub(crate) struct ClassIdentity { package: String, path: String }` with `ClassIdentity::new(package: &str, path: &str)`; `PartialEq, Eq, Hash, Clone, Debug`.
  - `TypeHead::Class { identity: ClassIdentity, written: TypePath, scope: Url }` (display and the `bare`/`written_at`/`written_in` paths treat it like `Unresolved`; `written_at` turns it back into `Unresolved`).
  - `ResolvedType::identified(&self, resolve: &dyn Fn(&str, &Url) -> Option<ClassIdentity>) -> ResolvedType`: recurses into arguments and function parts; a `None` leaves the head `Unresolved`.
  - `pub(crate) enum TypeEquality { Same, Different, Undetermined }`
  - `ResolvedType::same_type(&self, other: &ResolvedType) -> TypeEquality`
  - `ResolvedType::join(&self, other: &ResolvedType) -> ResolvedType`

- [ ] **Step 1: Write failing tests**, table-driven, with a closure resolver and no `TestDeps`:
  - `same_type_compares_declarations_not_spelling`: `Item` from `a.kt` and `b.kt` resolving to `a.Item`/`b.Item` is `Different`; resolving both to `a.Item` is `Same`.
  - `same_type_reads_arguments`: `List<Apple>` vs `List<Banana>` is `Different`; `Map<K, *>` vs `Map<K, *>` is `Same`.
  - `unknown_is_never_same`: `List<Unknown>` vs itself is `Undetermined`.
  - `unresolved_is_same_only_from_one_scope`: unresolved `Item` twice from `a.kt` is `Same`; from `a.kt` and `b.kt` is `Undetermined`.
  - `nullability_does_not_change_identity`: `Apple` vs `Apple?` is `Same`.
  - `function_types_compare_by_shape`: `(Apple) -> Unit` vs `(Apple) -> Unit` is `Same`; `suspend` vs regular is `Different`.
  - `join_widens_nullability`: `Apple.join(Apple?)` displays `Apple?`; `Apple.join(Banana)` displays `…`-free `TypeHead::Unknown`.
- [ ] **Step 2:** `cargo test --bin kmp-lsp kotlin_type` fails to compile: no `same_type`.
- [ ] **Step 3: Implement.** Type parameters are `Same` when names are equal. `Different` only between two `Class` heads, two function shapes, or a `Class` and a `TypeParameter`/function; every other unequal pair is `Undetermined`.
- [ ] **Step 4:** tests pass.
- [ ] **Step 5: Commit** `refactor(infer): class identity, same_type and join on ResolvedType (S2)`

### Task 2: `InferDeps::class_identity`

**Files:**
- Modify: `src/indexer/infer/deps.rs`, `src/resolver/infer_deps.rs`
- Create: `src/resolver/class_identity.rs` (register in `src/resolver/mod.rs`)
- Test: `src/indexer/infer/kotlin_type_regression_tests.rs`

**Interfaces:**
- Consumes: `ClassIdentity::new`.
- Produces: `fn class_identity(&self, _written: &str, _scope: &Url) -> Option<ClassIdentity> { None }` on `InferDeps` (and on the `TestDeps` forwarding impls); `pub(crate) fn class_identity(indexer: &Indexer, written: &str, scope: &Url) -> Option<ClassIdentity>`.

Rules, in order:
1. Declarations in scope: `resolve_type_path_declarations(.., ResolveIo::IndexOnly)`, gated as `names_type_in_scope` gates today (bare root must be `resolve_symbol_scoped_only`; package-qualified root needs no gate). Map each `Location` to `(location_package, nested path)`. All equal: that identity. Differing: `None`.
2. Nothing in scope and the bare root is in the builtin table: the table's identity.
3. Otherwise `None`.

Nested path: for a source file, the names of the class-like symbols whose `range` contains the declaration, outermost first; for a JAR symbol (synthetic range), `container` then `name`.

Builtin table: replace `KOTLIN_BUILTIN_TYPES` membership with `fn builtin_package(name: &str) -> Option<&'static str>` in `class_identity.rs`: `kotlin.collections` for `Iterable Iterator List ListIterator Map MutableCollection MutableIterable MutableIterator MutableList MutableListIterator MutableMap MutableSet Set`; `java.lang` for the list's `java.lang` run; `kotlin` for the rest. A test asserts every `KOTLIN_BUILTIN_TYPES` entry has a package.

- [ ] **Step 1: Write failing tests** on a real `Indexer` (use the existing `Fixture` helpers):
  - `shadowed_builtin_is_another_class` (`#338·2949`, `#338·4829`): `a` declares `class List`; identity of `List` from `a` is `a.List`, from `b` is `kotlin.collections.List`.
  - `nested_classes_keep_their_path`: `a.Outer.Item` ≠ `b.Outer.Item` ≠ top-level `Item`.
  - `ambiguous_star_imports_have_no_identity`.
  - `every_builtin_has_a_package` (`#338·5829`).
- [ ] **Step 2:** run, fail to compile.
- [ ] **Step 3: Implement.**
- [ ] **Step 4:** `cargo test`; `tests/layering_ratchet.rs` passes.
- [ ] **Step 5: Commit** `refactor(resolver): resolve written type names to class identities (S2)`

### Task 3: Elvis, `if` and argument agreement use identity

**Files:**
- Modify: `src/indexer/infer/expr_type.rs` (`infer_elvis_type`, `infer_if_expr_type`), `src/indexer/infer/cst_lambda.rs` (the `bindings` agreement near line 900)
- Test: `src/indexer/infer/kotlin_type_regression_tests.rs`

**Interfaces:**
- Consumes: `identified`, `same_type`, `join`, `InferDeps::class_identity`.
- Produces: `fn identified(resolved: &ResolvedType, deps: &impl InferDeps) -> ResolvedType` in `expr_type.rs`.

- [ ] **Step 1: Write failing tests**, each verified red on `main`:
  - `elvis_of_same_named_types_from_different_packages_is_unknown` (`#338·5912`)
  - `elvis_with_a_nullable_right_side_is_nullable`: `a: Apple?`, `b: Apple?`, `a ?: b` is `Apple?`
  - `elvis_of_one_class_reached_by_two_imports_keeps_it`: written `Apple` in one file, `lib.Apple` in another
  - `if_branches_of_same_named_types_are_unknown`
  - `lambda_argument_agreement_compares_each_scope` (`#339·9202`, `#339·8120`)
- [ ] **Step 2:** run; note which already pass and drop none without saying so.
- [ ] **Step 3: Implement.** Elvis: `left.without_null().join(&right)` on identified types, keeping the `is_nothing_typed` and `reports_its_nullability` guards (S4 removes them). `if`: `then.join(&else)` on identified types, no `written_at(uri)`. Agreement: every binding `same_type` the first, and the bound name's identity from `uri` equals its identity from `written_in`.
- [ ] **Step 4:** `cargo test` passes.
- [ ] **Step 5: Commit** `refactor(infer): elvis, if and agreement compare identities (S2)`

### Task 4: Keep the declaring origin; delete the string comparisons

**Files:**
- Modify: `src/indexer/infer/expr_type.rs` (delegate `getValue` around lines 697-742, `written_at(uri)` in the paren arm), `src/indexer/infer/deps.rs`, `src/resolver/infer_deps.rs`, `src/indexer/infer/mod_tests.rs:1141-1144`, `src/indexer_tests.rs:3868`, `tests/architecture_ratchet.rs`
- Delete: `InferDeps::names_type_in_scope`, `InferDeps::same_type_in_scopes`, `type_paths_in`, `ResolvedType::written_at` if unused

- [ ] **Step 1: Write failing tests:**
  - `member_delegate_return_keeps_its_declaring_package` (`#338·6084`): library `getValue(): Apple` in `lib`, caller has its own `Apple`; the local is `lib.Apple` (go-to-definition on a member lands in `lib`).
  - `extension_delegate_return_keeps_its_declaring_package` (`#338·3128`)
  - `substituted_argument_keeps_its_origin` (`#338·5266`)
  - `inherited_member_return_resolves_in_the_supertype_scope` (`#337·1982`; expected green, pins it)
- [ ] **Step 2:** run; the first three fail.
- [ ] **Step 3: Implement.** Delegate types return the getter's own `ResolvedType`; the scope check becomes `value.identified(..)` having a `Class` head, or an `Unresolved` head written in `uri`. Port the two deleted methods' tests to `class_identity`. Lower the `same_type_in_scopes(` and `names_type_in_scope(` baselines to 0.
- [ ] **Step 4:** `cargo test`, clippy.
- [ ] **Step 5: Commit** `refactor(infer): delegate and member returns keep their origin (S2)`

### Task 5: Residue counter and gates

**Files:**
- Modify: `src/indexer.rs` (three `AtomicUsize` counters), `src/resolver/class_identity.rs`, `src/cli/resolution_accuracy_poc.rs`

**Interfaces:**
- Produces: a report line `unresolved type names: workspace N, source jar N, compiled jar N`. A miss is counted by its scope: `jar:` scheme is compiled; a URI in `indexer.files` is workspace; else source JAR.

- [ ] **Step 1: Write a failing test** `unresolved_names_are_counted_by_source`: one miss from a workspace file, one from a `jar:` URI, counts `(1, 0, 1)`.
- [ ] **Step 2-4:** implement, pass.
- [ ] **Step 5: Latency gate.** `tokens --resolve` on the 3 largest corpus files, 3 runs each side, release build. Pass: no p95 regression beyond run-to-run spread.
- [ ] **Step 6: Accuracy gate** (decision 6): 3 `resolution-accuracy` runs per side with `KMP_ACCURACY_DUMP`, then `scripts/accuracy-transitions.py base1 base2 base3 -- s2_1 s2_2 s2_3`. Label sampled gains and losses; accept if right gained + 2·wrong removed ≥ right lost + 2·wrong gained and no cluster of ≥ 10 right losses shares a cause. Record counts and the residue line in the PR.
- [ ] **Step 7: Commit** `feat(benchmark): count unresolved type names by source (S2)`
