# Structured `ResolvedType` — Slice S1 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Replace the CST engine's string-typed `ResolvedType` with a structured type value (head, arguments, nullability) for representation, nullability and shape, without changing which declaration any reference resolves to.

**Architecture:** A new pure module `src/indexer/infer/kotlin_type.rs` owns the type, its two lowerings (CST node, declaration text) and its algebra. `expr_type.rs` and `ExtensionReceiver` move from `(String, Url)` pairs to it. Everything outside `indexer/infer` keeps reading strings through bridge methods that S5 deletes. In S1, heads are `Unresolved`, `TypeParameter`, `Function` and `Unknown` only; class identity is S2.

**Tech Stack:** Rust, tree-sitter-kotlin (`brokk-tree-sitter-kotlin`), existing `InferDeps`/`TestDeps` test seam, Python 3 for one benchmark script.

**Spec:** `docs/superpowers/specs/2026-11-03-structured-resolved-type-design.md` (sections "The structured type", "The type algebra", "Migration plan" row S1, "Regression suite", "Enforcement", decisions 3, 4, 6, 7).

## Global Constraints

- S1 is behaviour-neutral: **zero stable transitions** on the Moneta benchmark (decision 6, item 5), except transitions caused by the regression rows this plan names.
- Every regression test is verified **red on the parent commit** before its fix lands. A row that is already green on `main` stays as a pinning test and is marked "pins" in its doc comment, not "fixes".
- Each regression test cites its comment ID in a doc comment (`/// Copilot #338·6223`).
- `ResolvedType` fields are private. Nothing outside `kotlin_type.rs` builds one from a caller-supplied string except through `from_declaration_text`.
- Algebra methods take no `InferDeps` and no `Url` argument (spec "The type algebra": all pure).
- Nullability is two-valued: `NonNull | Nullable` (decision 3). `T & Any` and context receivers lower to `Unknown`.
- A written `kotlin.Function1<…>` / `Function1<…>` lowers to the `Function` head (decision 4).
- `cargo test` and `cargo clippy -- -D warnings` green after every task; `cargo fmt` before each commit.
- AGENTS.md naming rules apply: no abbreviated names, no `and` in function names, no section comments inside function bodies.
- Feature code still asks `CstQuery`; `tests/architecture_ratchet.rs` baselines may only go down.

## Deviations from the spec (decided here)

- **Slice 0 (residue counter) moves into S2.** It counts `Unresolved` heads after identity lowering; in S1 every named head is `Unresolved`, so the column has no signal until S2. S1 instead adds the per-reference benchmark dump that decision 6's stable-transition gate needs and that no committed tool provides today (Task 1).
- **`TypeParameter` has no owner in S1.** It holds the name only; the `owner` field arrives with S3, where substitution needs it. The field is private, so adding it touches only `kotlin_type.rs` and its lowerings.
- **`chain.rs:431`'s `extract_collection_element_type` call stays until S3.** It deliberately strips `?` for a lambda's `it`; changing it changes resolutions, which S1 may not.

## Review Focus

1. **Display round-trip.** Hover, inlay and completion detail render `ResolvedType` through `Display`. Spacing must normalise (`Map<String,Int>` → `Map<String, Int>`), but a type that rendered before must still render, and an unparseable declaration text must display exactly as written. Test: `unparseable_declaration_text_displays_as_written` (Task 2).
2. **Function-type nullability.** `(Int) -> String?` is a non-null function; `((Int) -> String)?` is a nullable one; `suspend` and receiver function types (`Child.() -> Unit`) follow the same rule. Tests in Task 2 and Task 4.
3. **Type-parameter vs qualified path.** `Widget` with a visible type parameter `Widget` is a `TypeParameter` head; `actual.Widget` never is. Test: Task 5.
4. **Projections.** `Array<out Apple>` reads `Apple`; `List<*>` and `List<in Apple>` read as unknown for a loop variable (today's behaviour); `*` is never confused with `Unknown`. Tests: Task 2 (`read_argument`), Task 4 (iteration).
5. **Bridge fidelity.** `infer_expr_type` keeps returning the bare dotted name for identifiers (`List` for `items: List<Apple>?`) and `None` for an identifier whose type is a function type, exactly as `bare_type_name` did. Test: `identifier_expression_type_stays_bare` (Task 4).

---

### Task 1: Per-reference benchmark dump and transition script

The S1 gate needs per-reference outcomes from several runs. Today `resolution-accuracy` prints only aggregates.

**Files:**
- Modify: `src/cli/resolution_accuracy_poc.rs` (the `aggregator.add(file_label, outcome)` call, ~line 53)
- Create: `scripts/accuracy-transitions.py`

**Interfaces:**
- Produces: env var `KMP_ACCURACY_DUMP=<path>`: when set, the run appends one TSV line per reference: `file_label \t line \t col \t name \t receiver_type_or_dash \t outcome \t target`, where `outcome` ∈ `success|filtered|gap` and `target` is the first location as `uri:line:col` or `-`.
- Produces: `fn reference_record(file_label: &str, outcome: &ReferenceOutcome) -> String` in `resolution_accuracy_poc.rs`.
- Produces: `scripts/accuracy-transitions.py BASE_DUMP... -- SLICE_DUMP...` prints counts of stable references per side and stable transitions classified `gain` (gap/filtered → success), `loss` (success → gap/filtered) and `retarget` (success → success, different target), then up to 20 examples per class. A reference is stable on a side when every dump of that side gives it the same `(outcome, target)`.

- [ ] **Step 1: Write the failing test** `reference_record_formats_one_tab_separated_line` in the `#[cfg(test)]` module of `resolution_accuracy_poc.rs`: a `Success` outcome with one location at `file:///a/B.kt` line 3 col 4 for `name = "load"`, `receiver_type = Some("Repo")`, `line = 10`, `col = 2`, label `"app/Main.kt"` formats to `"app/Main.kt\t10\t2\tload\tRepo\tsuccess\tfile:///a/B.kt:3:4"`; a `Gap` with `receiver_type = None` formats to `"…\t-\tgap\t-"`.
- [ ] **Step 2: Run** `cargo test --bin kmp-lsp reference_record_formats_one_tab_separated_line`. Expected: FAIL, `reference_record` not found.
- [ ] **Step 3: Implement** `reference_record` and the env-gated append (open the file once per run with `OpenOptions::new().create(true).append(true)`; a write error is reported once on stderr and dumping stops, the run continues).
- [ ] **Step 4: Run** the test. Expected: PASS.
- [ ] **Step 5: Write `scripts/accuracy-transitions.py`** with a `--self-check` flag that runs built-in assertions: two identical base dumps plus one slice dump where one reference flips gap→success yields exactly one `gain`; a reference that differs between the two base dumps is excluded as unstable. Run `python3 -I scripts/accuracy-transitions.py --self-check`. Expected: prints `self-check ok`.
- [ ] **Step 6: Commit** `feat(cli): per-reference resolution-accuracy dump for stable-transition gates`.

### Task 2: `kotlin_type.rs` — the type, text lowering, display and algebra

**Files:**
- Create: `src/indexer/infer/kotlin_type.rs`
- Create: `src/indexer/infer/kotlin_type_tests.rs` (pure, no `TestDeps`)
- Modify: `src/indexer/infer/mod.rs` (declare module; re-export `ResolvedType`, `TypeHead`, `TypeArgument`, `Nullability`, `FunctionType`, `TypePath`, `TypeScope` — the catalogue rule)

**Interfaces:**
- Produces (all `pub(crate)`, fields private unless stated):
  - `struct ResolvedType { head: TypeHead, arguments: Vec<TypeArgument>, nullability: Nullability }`
  - `enum TypeHead { Unresolved { written: TypePath, scope: Url }, TypeParameter(TypeParameter), Function(Box<FunctionType>), Unknown }` — no `Class` variant in S1.
  - `struct TypePath(String)` — a dotted written path, no arguments, no `?`. Methods: `as_str(&self) -> &str`, `leaf(&self) -> &str`.
  - `struct TypeParameter { name: String }`, method `name(&self) -> &str`.
  - `struct FunctionType { receiver: Option<ResolvedType>, parameters: Vec<ResolvedType>, returns: ResolvedType, suspension: Suspension }`; `enum Suspension { Suspend, Regular }`.
  - `enum TypeArgument { Invariant(ResolvedType), Out(ResolvedType), In(ResolvedType), Star }`; `enum Nullability { NonNull, Nullable }`.
  - `struct TypeScope<'a> { pub file: &'a Url, pub type_parameters: &'a [String] }` — a name equal to an entry lowers to `TypeHead::TypeParameter`; a dotted path never does.
  - `ResolvedType::from_declaration_text(text: &str, scope: &TypeScope) -> ResolvedType`
  - `ResolvedType::named(path: &str, scope: &Url) -> ResolvedType` — non-null `Unresolved` head with no arguments; for literal types (`Int`, `String`, `Nothing`).
  - `ResolvedType::unknown() -> ResolvedType`
  - `without_null(&self) -> ResolvedType`, `nullable(&self) -> ResolvedType`, `is_nullable(&self) -> bool` (outer only)
  - `head(&self) -> &TypeHead`, `arguments(&self) -> &[TypeArgument]`, `function(&self) -> Option<&FunctionType>`
  - `path(&self) -> Option<&TypePath>` — `Some` for `Unresolved` only.
  - `read_argument(&self, index: usize) -> Option<ResolvedType>` — `Invariant`/`Out` → the type; `Star` and `In` → `None` in S1 (bounds and `Any?` need declaration-site data, S3).
  - `bare(&self) -> Option<ResolvedType>` — same `Unresolved`/`TypeParameter` head, no arguments, `NonNull`; `None` for `Function` and `Unknown`. The structured form of today's `bare_type_name`.
  - `impl Display` — short form as written: `a.b.C<D, out E, *>?`, `(A, B) -> R`, `suspend R.(A) -> B`, a nullable function parenthesised `((A) -> B)?`, a `Function` with nullable return `(A) -> B?`.
  - `FunctionType::{receiver, parameters, returns, is_suspend}` accessors.
  - `pub(crate) fn is_function_type(text: &str) -> bool` — shape only, backed by the same private parser: `true` when the outer head (after `suspend`, parentheses and `?`) is `Function`, including `Function1<…>`. Needs no scope because S1 shape tests never resolve names.

- [ ] **Step 1: Write the failing tests** in `kotlin_type_tests.rs`, table-driven where possible:
  - `display_round_trips_written_types`: each of `Int`, `List<Apple>?`, `kotlin.collections.Map.Entry<String, Apple>`, `Array<out Apple>`, `List<*>`, `Comparator<in T>`, `(Int) -> String?`, `((Int) -> String)?`, `suspend (A) -> B`, `Child.() -> Unit`, `(Child.() -> Unit)?`, `suspend ProducerScope<E>.() -> Unit` lowers and displays unchanged.
  - `display_normalises_spacing`: `Map<String,Int>` displays `Map<String, Int>`; a newline inside the text is folded.
  - `function_value_nullability_is_outer_only`: `(Int) -> String?` → `is_nullable() == false`, `function().returns().is_nullable() == true`; `((Int) -> String)?` → `true`.
  - `nullable_parenthesises_every_function_shape`: `.nullable()` of `Child.() -> Unit` displays `(Child.() -> Unit)?`; of `suspend (A) -> B` displays `(suspend (A) -> B)?`.
  - `function_n_lowers_to_function_head`: `Function1<Int, Unit>` and `kotlin.Function1<Int, Unit>` give `function().is_some()` with one parameter `Int` and return `Unit`; `is_function_type` is `true` for both, for `(Child.() -> Unit)?` and `suspend () -> Unit`, and `false` for `Map<String, () -> Unit>` and `Function3Helper`.
  - `type_parameter_needs_the_whole_path`: with `type_parameters = ["Widget"]`, `Widget?` has a `TypeParameter` head; `actual.Widget` has `Unresolved`.
  - `read_argument_respects_projection`: `Array<out Apple>` index 0 → `Apple`; `List<*>` → `None`; `Comparator<in T>` → `None`; `List<Apple?>` → `Apple?` (nullability kept).
  - `bare_drops_arguments_and_null`: `kotlin.collections.List<Apple>?` → displays `kotlin.collections.List`; `(Int) -> Unit` → `None`.
  - `definitely_non_null_lowers_to_unknown`: `T & Any` → `Unknown` head.
  - `unparseable_declaration_text_displays_as_written`: `@Composable () -> Unit`-style or truncated text (`List<Apple`) lowers to an `Unresolved` head whose display equals the trimmed input.
- [ ] **Step 2: Run** `cargo test --bin kmp-lsp kotlin_type`. Expected: FAIL (module missing).
- [ ] **Step 3: Implement** in `kotlin_type.rs`. `from_declaration_text` is a hand-written recursive-descent parser over the type grammar subset above, private to the module (spec: the only type-string parser in the CST domain). Grammar: `type := 'suspend'? (function | nullable_or_user) ; function := (receiver '.')? '(' params ')' '->' type ; user := path ('<' arg (',' arg)* '>')? ('.' user)? ; arg := '*' | ('in'|'out')? type ; postfix '?' ; '(' type ')' groups`. Leading annotations (`@Foo`) are skipped. On any parse failure the result is `Unresolved { written: TypePath(trimmed input), scope }` with no arguments — this keeps today's by-name fallback and display.
- [ ] **Step 4: Run** `cargo test --bin kmp-lsp kotlin_type`. Expected: PASS.
- [ ] **Step 5: Commit** `feat(infer): structured ResolvedType value with text lowering and algebra (S1)`.

### Task 3: Lower from the CST, and swap `ResolvedType` in `mod.rs`

**Files:**
- Modify: `src/indexer/infer/kotlin_type.rs` (add `from_syntax`)
- Modify: `src/indexer/infer/mod.rs:118-169` (delete the old struct; `CstQuery::expr_type` builds the new one)
- Modify (bridges only): `src/semantic_tokens/resolve.rs:178`, `src/resolver/indexer_queries.rs:169-172`, `src/indexer/infer/cst_symbol.rs:283-284`, `src/features/completion_context.rs:139`, `src/features/references_verify.rs:106,242-243`, `src/features/references.rs:195,228-230`, `src/features/implementation.rs:53`, `src/features/fill_when.rs:81-82`
- Test: `src/indexer/infer/kotlin_type_tests.rs`

**Interfaces:**
- Consumes: Task 2's type and `from_declaration_text`.
- Produces:
  - `ResolvedType::from_syntax(node: Node<'_>, bytes: &[u8], scope: &TypeScope) -> ResolvedType` — structural lowering of `user_type`, `nullable_type`, `function_type`, `parenthesized_type`, type arguments and projections; no text parsing of the node.
  - Bridges on the new type, each documented "S1 bridge, deleted in S5":
    `as_type_str(&self) -> String` (= `to_string()`; was `&str`, callers add `.as_str()`/drop `.to_owned()`),
    `type_path(&self) -> String` (= `bare()` display, empty when `None`),
    `declaring_uri_or<'a>(&'a self, fallback: &'a Url) -> &'a Url` (the `Unresolved` scope, else `fallback`),
    `resolution_scope<'a>(&'a self, caller: &'a Url) -> &'a Url` (same rule as today: the scope when it is a `file:` URI, else `caller`).
  - `fill_when.rs:82` uses `declaring_uri_or(uri)`.

- [ ] **Step 1: Write the failing test** `syntax_and_text_lowerings_agree`: for every type string in Task 2's round-trip table, parse `val x: <text> = TODO()` with the Kotlin grammar, take the property's type node, and assert `from_syntax(...).to_string() == from_declaration_text(text, ...).to_string()` and equal `is_nullable()`/`head` variant.
- [ ] **Step 2: Run** `cargo test --bin kmp-lsp syntax_and_text_lowerings_agree`. Expected: FAIL (`from_syntax` missing).
- [ ] **Step 3: Implement** `from_syntax` with the cursor API and `NodeExt` helpers (AGENTS: no index arithmetic). Then replace the old `ResolvedType` in `mod.rs`: `CstQuery::expr_type` maps the engine's result through Task 4's internal entry point — until Task 4 lands, wrap the existing `(String, Url)` with `from_declaration_text(&raw, &TypeScope { file: &declaring_uri, type_parameters: &[] })`. Update the listed callers to the bridges.
- [ ] **Step 4: Run** `cargo test` and `cargo clippy -- -D warnings`. Expected: all green, no test edits other than call-site signatures.
- [ ] **Step 5: Commit** `refactor(infer): CST lowering and swap ResolvedType behind bridges (S1)`.

### Task 4: `expr_type.rs` internals on `ResolvedType`

**Files:**
- Modify: `src/indexer/infer/expr_type.rs` (whole file's internal signatures)
- Modify: `src/indexer/infer/mod.rs` (`CstQuery::expr_type` uses the internal entry point directly)
- Create: `src/indexer/infer/kotlin_type_regression_tests.rs` (spec "Regression suite"; uses `TestDeps`)

**Interfaces:**
- Consumes: Tasks 2–3.
- Produces:
  - `fn infer_expr_type_at_depth(..) -> Option<ResolvedType>` and every private helper returning `(String, Url)` now return `ResolvedType` (the origin lives in the `Unresolved` head's `scope`).
  - `pub(crate) fn infer_expr_type_resolved(node, bytes, deps, uri) -> Option<ResolvedType>` — the internal entry `CstQuery::expr_type` calls.
  - `BindingType::Typed(ResolvedType)` replaces `Typed { type_text, declaring_uri }`; callers of `infer_local_type_at` read `.to_string()` / `declaring_uri_or(uri)` where they need text.
  - Bridges kept, outputs unchanged: `infer_expr_type -> Option<String>` (identifiers report `bare()`, everything else `to_string()`), `infer_expr_type_with_origin -> Option<(String, Url)>`, `infer_expr_type_as_written -> Option<(String, Url)>`.
  - Declaration text from `InferDeps` (`find_var_type`, return types, member types) is lowered once with `from_declaration_text` at the point it enters `expr_type.rs`. Annotated and narrowed locals lower with `from_syntax`.
  - Deleted: `with_nullable_marker`, `is_nullable_value`, `is_bare_function_type`, `as_nullable_type`, the two `format!("{..}?")` sites, `TypeTextForm::BareName` (the form becomes `bare()` at the identifier site; the `TypeTextForm` enum itself is S5).
  - `iterated_element_type(&ResolvedType) -> Option<ResolvedType>` and `destructured_component_type(&ResolvedType, usize) -> Option<ResolvedType>` work on `path().leaf()` / `path().as_str()` and `read_argument`. The map case builds `Map.Entry<K, V>` with `ResolvedType::named` plus the iterable's two arguments.

- [ ] **Step 1: Write the regression tests** in `kotlin_type_regression_tests.rs`, one per row, each with a competing declaration where the comment names one:
  - `parenthesized_nullable_elvis_operand_stays_nullable` — `#338·6223`: `left: Apple?`, `right: Apple?`, `val item = left ?: (right)` → `item` is not typed `Apple`.
  - `for_variable_keeps_nullable_element` — `#339·9377`: `items: List<Apple?>` → loop variable `Apple?`.
  - `safe_call_on_function_valued_member_parenthesises` — `#339·8218`: `Holder<T>(val value: T)`, `holder: Holder<(Int) -> String>?` → `holder?.value` is `((Int) -> String)?`.
  - `safe_cast_to_receiver_function_parenthesises` — competing variant of `#339·8218`: `x as? Child.() -> Unit` → `(Child.() -> Unit)?` (red today: `as_nullable_type` checks `starts_with('(')`).
  - `qualified_and_projected_iterables_type_their_element` — `#339·8173`: `kotlin.collections.List<Apple>`, `List<app.Apple>`, `Array<out Apple>` each give the written element.
  - `iterating_function_typed_elements_types_the_variable` — competing variant: `callbacks: List<(Int) -> Unit>` → loop variable `(Int) -> Unit` (red today: `names_a_type` needs an uppercase leaf).
  - `numeric_default_elvis_types_the_copy` — deferred `#338·5040`: `fun use(value: Int?) { val copy = value ?: 0; copy }` → `Int`.
  - `qualified_map_entry_destructures` — deferred `#339·0957`: `entry: kotlin.collections.Map.Entry<String, Apple>`, `val (key, value) = entry` → `String`, `Apple`.
  - `identifier_expression_type_stays_bare` — Review Focus 5: `items: List<Apple>?` → `infer_expr_type` gives `"List"`; `f: (Int) -> Unit` → `None`.
- [ ] **Step 2: Verify each test red on the parent commit** with `cargo test --bin kmp-lsp kotlin_type_regression`. Record which rows are already green; change their doc comment from "fixes" to "pins". Expected: at least `safe_cast_to_receiver_function_parenthesises` and `iterating_function_typed_elements_types_the_variable` FAIL.
- [ ] **Step 3: Migrate** `expr_type.rs` per the Interfaces block. Elvis agreement compares `right.to_string() == left.without_null().to_string()` plus the existing `same_type_in_scopes` call on `left.path()` (identity comparison is S2; do not change the rule, only the representation). `KIND_NULL_LITERAL` lowers to `named("Nothing", uri).nullable()`. Numeric literals report their nullability (`#338·5040`) in `reports_its_nullability`.
- [ ] **Step 4: Run** `cargo test` and `cargo clippy -- -D warnings`. Expected: all green, including every pre-existing `expr_type` test unchanged.
- [ ] **Step 5: Commit** `refactor(infer): expr_type on structured ResolvedType; delete nullability string surgery (S1)`.

### Task 5: `ExtensionReceiver` → `ResolvedType`

**Files:**
- Modify: `src/parser.rs:1404-1525` (`enclosing_extension_receiver_at`, `ExtensionReceiver`, `written_extension_receiver`)
- Modify: `src/indexer/scope.rs:215-222`, `src/features/definition.rs:208-219`
- Test: `src/indexer/infer/kotlin_type_regression_tests.rs`

**Interfaces:**
- Consumes: `ResolvedType::from_syntax`, `TypeScope`.
- Produces: `pub(crate) struct ExtensionReceiver { pub(crate) receiver: ResolvedType }` with methods `is_type_parameter(&self) -> bool` (head is `TypeParameter`), `simple_name(&self) -> Option<&str>` (`path().leaf()`; replaces `base`). The `receiver_type` node is lowered with `from_syntax` and a `TypeScope` whose `type_parameters` are those visible from the declaration (today's `is_visible_type_parameter` walk, collected into a `Vec<String>`). `scope.rs` maps `TypeParameter` → `ExtensionThis::TypeParameter`, otherwise `ExtensionThis::Receiver(receiver.to_string())`. Deleted: `base`, `written`, `is_type_parameter` fields, `written_extension_receiver`.

- [ ] **Step 1: Write the regression tests:**
  - `qualified_receiver_sharing_a_type_parameter_name_is_a_class` — `#339·8335`: `fun <Widget> actual.Widget.read() { this }` → `this` is `actual.Widget`, not unknown.
  - `qualified_receiver_is_not_reanchored_to_an_imported_leaf` — `#339·9577`: file imports `other.Widget` (declared with member `size`), declares `fun actual.Widget.read() { this.label }` where `actual.Widget` has `label`; `this` types as `actual.Widget`.
  - `nullable_type_parameter_receiver_is_a_type_parameter`: `fun <T> T?.orDefault()` → `ExtensionThis::TypeParameter`.
- [ ] **Step 2: Verify red on the parent**; mark already-green rows "pins".
- [ ] **Step 3: Migrate** per Interfaces.
- [ ] **Step 4: Run** `cargo test` and `cargo clippy -- -D warnings`. Expected: green.
- [ ] **Step 5: Commit** `refactor(parser): extension receiver as a structured type (S1)`.

### Task 6: `is_lambda_shaped` by head

**Files:**
- Modify: `src/indexer/infer/sig.rs:598,634,651-656`, `src/indexer/infer/cst_lambda.rs:879`
- Test: `src/indexer/infer/kotlin_type_regression_tests.rs`

**Interfaces:**
- Consumes: `kotlin_type::is_function_type(text: &str) -> bool` (Task 2).
- Produces: `is_lambda_shaped` deleted; its 4 call sites call `is_function_type`. The call sites have no `Url` in hand (`candidate_applies_to_call`, `best_candidate_index`), which is why the shape test is a free function rather than a `from_declaration_text` call. A nullable function type still accepts a trailing lambda (today's behaviour).

- [ ] **Step 1: Write the regression tests:**
  - `receiver_function_member_beats_inherited_extension` — `#337·7063`: `open class Base`, `class Child : Base()`, extension `fun Base.visit(block: (String) -> Unit)`, member `fun Child.visit(block: Child.() -> Unit)` (as a member of `Child`); `child.visit { }` selects the `Child` member.
  - `function_n_parameter_accepts_a_trailing_lambda`: `fun run(block: Function1<Int, Unit>)` and a competing `fun run(count: Int)`; `run { }` selects the first.
- [ ] **Step 2: Verify red on the parent**; mark already-green rows "pins" (`#337·7063` was point-fixed in #337 and is expected to pin).
- [ ] **Step 3: Migrate** the 4 call sites and delete `is_lambda_shaped`.
- [ ] **Step 4: Run** `cargo test` and `cargo clippy -- -D warnings`. Expected: green.
- [ ] **Step 5: Commit** `refactor(sig): trailing-lambda fit decided by the function head (S1)`.

### Task 7: Literal ratchet and the S1 gate

**Files:**
- Modify: `tests/architecture_ratchet.rs` (second table, spec "Enforcement" → "Literal ratchet")

**Interfaces:**
- Produces: a `LITERAL_PATTERNS` table counted over all of `src/`, excluding `src/indexer/infer/kotlin_type.rs`, `src/str_ext.rs` and `*tests.rs`, `//` lines skipped, per-file baselines that only go down. Patterns: the spec's final list (`trim_matches('?')`, `trim_end_matches('?')`, `strip_suffix('?')`, `ends_with('?')`, `push('?')`, `}?"`, `split('<')`, `find('<')`, `rfind('>')`, `type_args_inner(`, `split_top_level_commas(`, `apply_type_subst(`, `is_generic_param(`, `build_ext_fn_type_subst(`, `build_type_arg_subst(`, `same_type_in_scopes(`, `names_type_in_scope(`, `"->"`, `starts_with('(')`, `strip_prefix("suspend`, `starts_with('?')`, `'?' =>`).

- [ ] **Step 1: Measure baselines** on the S1 parent commit (`git stash`-free: check out the parent in a scratch worktree), then on this branch. The branch counts must be ≤ parent counts in every file, and lower in `expr_type.rs` and `sig.rs`. Write the branch counts as the baselines.
- [ ] **Step 2: Run** `cargo test --test architecture_ratchet`. Expected: PASS; lowering any one baseline by 1 makes it FAIL (check once, restore).
- [ ] **Step 3: Benchmark gate.** Build release binaries for the parent and the branch. Run each 3 times on the Android benchmark corpus with `KMP_ACCURACY_DUMP` set to a distinct file per run (warm cache; `setsid nohup`). Run `python3 -I scripts/accuracy-transitions.py base1 base2 base3 -- s1a s1b s1c`. Expected: zero stable transitions, or only transitions whose example references match the regression rows of Tasks 4–6. Any other transition is a neutrality bug: fix before merge.
- [ ] **Step 4: Record** in the PR description: member recall before/after, the transition counts, which regression rows were red vs pins, and the wall time of one run per side.
- [ ] **Step 5: Commit** `test(ratchet): literal type-string ratchet at the S1 floor`.

---

**Not in S1 (owner slice):** class identity, `same_type`, `join`, residue counter (S2); type-parameter owners, substitution, `chain.rs`/`cst_lambda.rs` string paths (S3); `select_callable` (S4); `TypeTextForm`, bridges, `TypeTextExt`, the AGENTS.md line (S5).
