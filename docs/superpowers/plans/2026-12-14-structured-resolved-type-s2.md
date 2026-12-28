# Structured ResolvedType S2 (identity) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: superpowers:executing-plans. Each task is test-first, ends with `cargo test`, `cargo clippy --all-targets -- -D warnings`, `cargo fmt` and one commit.

**Goal:** Two types are the same because they name the same declaration, not because they are spelled alike.

**Spec:** `docs/superpowers/specs/2026-11-03-structured-resolved-type-design.md` (S2 row, type algebra, decisions 1, 2, 6). `src/kotlin_type.rs` imports nothing from `indexer` or `resolver`.

## Departures from the spec

1. Identity resolves where types are compared, not at parse-in: `parser.rs` has no index (decision 1's fallback).
2. `Unresolved` is `Same` for the same written path **from the same file**. The spec says never, which would drop every unindexed type.
3. No `Local(site)` identity, no typealias expansion. Costs recall only.
4. No residue counter: with departure 1 it would count only compared types, which cannot answer the sidecar question it exists for. It stays open.

5. Review rounds on #362 were point fixes; the invariants below replace them. Each holds as a doc comment on `ResolvedType` or in `class_identity.rs`.
   - **I1** `TypeHead::Class` comes only from `class_identity(written, scope)`, `scope` being the file the text was written in, or from a language rule that fixes the type (literals, `==` `!=` `===`, `<` `>` `<=` `>=`, `is`, `in`, `&&`, `||`, iterating a built-in). Never from how an operand is spelled.
   - **I2** An operator result depends on operand identities only. Kotlin dispatches on the left operand. Both operands `kotlin` built-ins: the built-in table (`String + anything` is `String`, `Char - Char` is `Int`, `Char + Int` is `Char`). Otherwise the operator member or extension (`plus`, `minus`, `times`, `div`, `rem`, `rangeTo`, `rangeUntil`, `not`, `unaryMinus`, `unaryPlus`) on the left operand's identity, through `resolve_method_return_type_on`. Unknown left, unresolvable operator, disagreeing overloads, or a nullable left operand: Unknown. Prefix `!` follows the same rule.
   - **I3** A transform keeps an identity once there is one (`bare`, `nullable`, `join`, element and component extraction). A transform that cannot keep it gives Unknown; it never looks the name up again in another file.
   - **I4** Text is lowered only with the file it was written in. This slice fixes the on-receiver method branch of `infer_member_access_type`; the by-name fallbacks stay, marked `shortcut:`.
   - **I5** Two types agree only when `same_type` is `Same`, plus an outer-`?` check where it matters. `Undetermined` means no type.
   - **I6** One built-in name-to-package table, `KOTLIN_BUILTINS` in `src/kotlin_type.rs`, used by `class_identity`, `intrinsic` and the default-import checks; it replaces `KOTLIN_BUILTIN_TYPES`. A typealias is listed under its Kotlin package (`kotlin.Exception`, not `java.lang`), and its JVM class is the same class. This supersedes Task 1's "the `java.lang` run is `java.lang`".
   - **I7** Each subexpression is inferred once per visit.
   - **MemberReturn** A member lookup answers `Declared`, `Ambiguous` or `NotDeclared`. Only `NotDeclared` may fall back to a by-name lookup; `Ambiguous` overloads are no type, so another class's function of that name never answers. Overloads are first narrowed by the call: argument count, named arguments, and argument classes.
6. Lambda agreement: `infer_expr_type_as_written` returns `ResolvedType`; `ResolvedType::bound_argument` walks declared and written heads in parallel and replaces the text substitution in `type_parameter_bound_by_arguments`.
7. Two star imports of one name stay unhandled: that is a compile error in Kotlin.

### Order

1. Red tests in `kotlin_type_regression_tests.rs`, committed first. 2. I2 operators. 3. I3 and lambda agreement. 4. I4 on-receiver line. 5. I7 elvis. 6. I6 table. 7. Gates and a self-review grep for `named(`, `intrinsic(`, `to_string() ==`, `last_segment()` comparisons and `with_origin(` feeding `same_type`.

## Known limits

- `resolve_same_package` reads `indexer.files` only, so a name written in a `jar:` file gets an identity only if it is a builtin or package-qualified. `#338·6084`/`#338·3128` are therefore fixed for source-declared libraries; compiled JARs behave as today.
- Deferred to S3: `find_contextual_type` and `find_var_type` return text, so `repo.items().forEach { it }` and the two-`T` `if` join are still typed in the caller's file (tests `#[ignore = "S3"]`); type parameters are not keyed by owner; the lambda binding's answer is still text looked up in the caller.
- Deferred to S3/S4: the other `with_origin` callers. The bridge goes in S5.
- An operator on a nullable left operand is Unknown even where a nullable-receiver extension (`String?.plus`) exists.
- JVM-only defaults (`Thread`, `Class`, `Object`, `Runnable`) are marked in the table but resolve on every platform: there is no per-file source-set data yet.
- Star-import ambiguity (two explicit star imports providing one name) is not detected; it belongs to the `Resolution<T>` ambiguity track.
- A lambda's declared parameter text carries no file, so it is lowered in the caller: a parameter type the caller cannot see binds nothing.
- Member overloads that declare different returns and that the call's argument count, labels and argument classes do not narrow to one return are `Ambiguous` for every member lookup, not only operators. Subtyping between user classes is still walked by class name. The index records no parameters for `operator fun` members, so operator overloads are never narrowed.
- An operator extension on a built-in (`operator fun Int.plus(Money)`) is not looked up; the receiver lookup is by name.
- A `for` loop still recognises a collection holder by its spelling, and `extension_get_value_type` matches its receiver by spelling.
- The table moved to `kotlin_type.rs` unchanged with the I3 step, which needed `Map.Entry`; its contents changed last.
- A member call types its arguments only when two or more overloads that fit the call's argument count and labels declare different returns; one overload, or overloads that agree, never type an argument. Argument typing can infer other members' bodies, and the cycle guard stops only exact repeats.
- A local of function type invoked by name (`make(a, b)`) returns its function type's return. `Pair` and `Triple` are final, but their JVM `java.io.Serializable` supertype is not listed, so an overload taking `Serializable` does not accept a pair.
- One member-read shape the base typed only by name, through the string path with no call shape, is no longer typed. It needs a typed answer, not a by-name lookup; out of scope.
- `(-9).dp` and `(-0.15).sp` now resolve to the `Int` and `Double` extensions; the base picked by name. These count as retargets, and the new targets are correct.
- `toPersistentList` retargets between duplicate JAR copies of one declaration: a pre-existing tie-break between JARs, not a change in this slice.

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
