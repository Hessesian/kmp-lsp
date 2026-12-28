//! Unit tests for `it`/`this` lambda-type inference helpers.
//!
//! Each test is self-contained: it builds a tiny synthetic Indexer, indexes
//! a one-liner Kotlin snippet, then calls the relevant pure function.
//!
//! Helpers used: `indexed()` / `uri()` mirror the pattern in `indexer.rs` tests.

use super::super::super::Indexer;
use super::*;
use crate::queries::KIND_LAMBDA_LIT;
use tower_lsp::lsp_types::Url;

fn uri(path: &str) -> Url {
    Url::parse(&format!("file:///test{path}")).unwrap()
}

fn indexed(path: &str, src: &str) -> (Url, Indexer) {
    let u = uri(path);
    let idx = Indexer::new();
    idx.index_content(&u, src);
    (u, idx)
}

/// Test shim for the former single-line `find_it_element_type`: routes
/// `before_cursor` (text up to the cursor) through the production CST-first
/// `find_it_element_type` with the cursor at end of a one-line file.
fn it_type_at_line_end(before_cursor: &str, indexer: &Indexer, uri: &Url) -> Option<String> {
    let pos = crate::types::CursorPos {
        line: 0,
        utf16_col: before_cursor.encode_utf16().count(),
    };
    find_it_element_type(pos, indexer, uri)
}

/// Index `sig_src` for signature lookup, plus store a live tree for `code_src`
/// at the same URI (for CST fast-path tests).
fn indexed_with_live(path: &str, sig_src: &str, code_src: &str) -> (Url, Indexer, Vec<String>) {
    let u = uri(path);
    let idx = Indexer::new();
    idx.index_content(&u, sig_src);
    idx.store_live_tree(&u, code_src);
    idx.set_live_lines(&u, code_src);
    let lines: Vec<String> = code_src.lines().map(String::from).collect();
    (u, idx, lines)
}

// ── find_it_element_type ─────────────────────────────────────────────────────

#[test]
fn it_element_type_simple_foreach() {
    // `users.forEach { it }` — `it` should resolve to `User`.
    // The full snippet (declaration + usage) is the indexed document, so the
    // transient-parse CST path sees the real lambda and resolves `it` from
    // `List<User>`.
    let src = "val users: List<User> = emptyList()\nusers.forEach { it }";
    let (u, idx) = indexed("/t.kt", src);
    // line 1: "users.forEach { it }" — `it` at col 16.
    let pos = crate::types::CursorPos {
        line: 1,
        utf16_col: 17,
    };
    let result = find_it_element_type(pos, &idx, &u);
    assert_eq!(
        result.as_deref(),
        Some("User"),
        "forEach on List<User> should yield element type User, got: {result:?}"
    );
}

#[test]
fn it_element_type_flow() {
    let src = "val events: Flow<Event> = emptyFlow()\nevents.collect { it }";
    let (u, idx) = indexed("/t.kt", src);
    // line 1: "events.collect { it }" — `it` at col 17.
    let pos = crate::types::CursorPos {
        line: 1,
        utf16_col: 18,
    };
    assert_eq!(
        find_it_element_type(pos, &idx, &u).as_deref(),
        Some("Event")
    );
}

#[test]
fn it_element_type_unknown_var_returns_none() {
    let (u, idx) = indexed("/t.kt", "");
    assert_eq!(it_type_at_line_end("unknown.forEach { it.", &idx, &u), None);
}

#[test]
fn it_element_type_scope_fn_let() {
    // `user.let { it }` — `it` is the User itself (non-collection receiver)
    let src = "val user: User = User()\nuser.let { it }";
    let (u, idx) = indexed("/t.kt", src);
    // line 1: "user.let { it }" — `it` at col 11.
    let pos = crate::types::CursorPos {
        line: 1,
        utf16_col: 12,
    };
    assert_eq!(find_it_element_type(pos, &idx, &u).as_deref(), Some("User"));
}

// ── cursor at end-of-file (trailing empty line) ──────────────────────────────

#[test]
fn it_resolves_on_trailing_empty_line_at_eof() {
    // Typing state: `items.forEach {` then Enter — the content ends with `\n`
    // and the cursor sits on the final empty line (a completely normal editor
    // state). `str::lines()` yields no trailing empty line, so the naive line
    // lookup in `cursor_node_at` returned `None`, failing the resolution (and
    // the brace-repair gate) before it could even run. The cursor there is the
    // same inter-token gap as the end of the last content line, and must
    // resolve identically: through repair to the enclosing forEach lambda.
    let code = "val items: List<Item> = listOf()\nitems.forEach {\n";
    let (u, idx, _lines) = indexed_with_live("/t.kt", "class Item { val price: Int = 0 }", code);
    let pos = crate::types::CursorPos {
        line: 2,
        utf16_col: 0,
    };
    assert_eq!(
        find_it_element_type(pos, &idx, &u).as_deref(),
        Some("Item"),
        "cursor on the trailing empty line must resolve `it` inside the unclosed lambda"
    );
}

#[test]
fn it_resolves_at_eof_when_last_line_ends_in_multibyte_char() {
    // Same EOF remap, but the last content line ends in a multi-byte UTF-8
    // character. The remap must target the START of that character — a naive
    // `len() - 1` byte column splits the codepoint and hands tree-sitter a
    // mid-codepoint point.
    let code = "val items: List<Item> = listOf()\nitems.forEach { // žluť\n";
    let (u, idx, _lines) = indexed_with_live("/t.kt", "class Item { val price: Int = 0 }", code);
    let pos = crate::types::CursorPos {
        line: 2,
        utf16_col: 0,
    };
    assert_eq!(
        find_it_element_type(pos, &idx, &u).as_deref(),
        Some("Item"),
        "EOF remap onto a multi-byte final character must not split the codepoint"
    );
}

// ── two lambdas same line ─────────────────────────────────────────────────────

#[test]
fn it_type_second_of_two_lambdas_same_line() {
    // Two sibling lambdas on one line: `{ setState { it } }, { setEffect { it } }`.
    // First `it` (inside setState lambda): should resolve to State.
    // Second `it` (inside setEffect lambda): should resolve to Effect.
    let src = "fun setState(block: (State) -> Unit) {}\n\
               fun setEffect(block: (Effect) -> Unit) {}\n\
               { setState { it } }, { setEffect { it } }";
    let (u, idx) = indexed("/t.kt", src);
    // line 2: first `it` at col 13, second `it` at col 35.
    let pos_first = crate::types::CursorPos {
        line: 2,
        utf16_col: 14,
    };
    let pos_second = crate::types::CursorPos {
        line: 2,
        utf16_col: 36,
    };
    assert_eq!(
        find_it_element_type(pos_first, &idx, &u).as_deref(),
        Some("State"),
        "first it (inside setState) should resolve to State"
    );
    assert_eq!(
        find_it_element_type(pos_second, &idx, &u).as_deref(),
        Some("Effect"),
        "second it (inside setEffect) should resolve to Effect"
    );
}

// ── two lambdas, multi-line, outer function not indexed ─────────────────────

/// Bug regression: when both lambdas are on separate lines inside an `observe()`
/// call and the inner function (`setEffect`) is NOT indexed, the second `it`
/// must still resolve via the CST structural walk-up to `observe`'s 2nd param.
#[test]
fn it_type_second_lambda_multiline_unindexed_inner() {
    // observe is indexed; setState/setEffect are NOT (only `observe` matters here).
    let sig_src = "fun observe(onState: (State) -> Unit, onEffect: (Effect) -> Unit) {}";
    // The code snippet has observe on line 0, lambdas on lines 1 and 2.
    let code_src = "observe(\n    { setState { it } },\n    { setEffect { it } }\n)";
    // Line 2: "    { setEffect { it } }"
    //          0123456789012345678901234
    // second `it` is at col 18 on line 2
    let (u, idx, _lines) = indexed_with_live("/t.kt", sig_src, code_src);
    let pos = crate::types::CursorPos {
        line: 2,
        utf16_col: 18,
    };
    let result = find_it_element_type(pos, &idx, &u);
    assert_eq!(
        result.as_deref(),
        Some("Effect"),
        "second it inside unindexed setEffect should resolve via observe's 2nd param"
    );
}

/// Same scenario but for the FIRST lambda — must resolve to observe's 1st param.
#[test]
fn it_type_first_lambda_multiline_unindexed_inner() {
    let sig_src = "fun observe(onState: (State) -> Unit, onEffect: (Effect) -> Unit) {}";
    let code_src = "observe(\n    { setState { it } },\n    { setEffect { it } }\n)";
    // Line 1: "    { setState { it } },"
    //          012345678901234567890123
    // first `it` is at col 17 on line 1
    let (u, idx, _lines) = indexed_with_live("/t.kt", sig_src, code_src);
    let pos = crate::types::CursorPos {
        line: 1,
        utf16_col: 17,
    };
    let result = find_it_element_type(pos, &idx, &u);
    assert_eq!(
        result.as_deref(),
        Some("State"),
        "first it inside unindexed setState should resolve via observe's 1st param"
    );
}

/// Gap-1 closure: `items.forEach { it }` where `forEach` carries no indexed
/// signature must resolve `it` to the receiver collection's element type through
/// the CST receiver-chain walk — with a live tree present the CST path is
/// exercised (not the text fallback), proving it is self-sufficient here.
#[test]
fn it_type_unindexed_foreach_resolves_collection_element_via_cst() {
    let src = "val items: List<Product> = emptyList()\nitems.forEach { it }";
    let (u, idx, _lines) = indexed_with_live("/t.kt", src, src);
    // Line 1: "items.forEach { it }" — `it` at col 17.
    let pos = crate::types::CursorPos {
        line: 1,
        utf16_col: 17,
    };
    let result = find_it_element_type(pos, &idx, &u);
    assert_eq!(
        result.as_deref(),
        Some("Product"),
        "unindexed forEach on List<Product> should yield element type Product via CST"
    );
}

// ── find_this_element_type ─────────────────────────────────────────

#[test]
fn this_element_type_multiline_scope_fn() {
    // val items: List<String> = emptyList()
    // items.run {
    //     this.  ← cursor here (line 2, col 9)
    // }
    let src = "val items: List<String> = emptyList()\nitems.run {\n    this.\n}";
    let (u, idx) = indexed("/t.kt", src);
    // `run` is a stdlib scope function (RECEIVER_THIS_FNS) → `this` refers to List<String> → "List"
    let result = find_this_element_type(
        CursorPos {
            line: 2,
            utf16_col: 9,
        },
        &idx,
        &u,
    );
    // `run` is in RECEIVER_THIS_FNS: passes receiver as `this`;
    // `items` is `List<String>`, so base type should be "List".
    assert_eq!(
        result.as_deref(),
        Some("List"),
        "`items.run {{ this }}` should yield List, got: {result:?}"
    );
}

#[test]
fn this_type_with_block() {
    // with(user) { this. } — this should resolve to User
    let src = "val user: User = User()\nwith(user) {\n    this.\n}";
    let (u, idx) = indexed("/t.kt", src);
    let result = find_this_element_type(
        CursorPos {
            line: 2,
            utf16_col: 9,
        },
        &idx,
        &u,
    );
    assert_eq!(
        result.as_deref(),
        Some("User"),
        "`with(user) {{ this }}` should yield User, got: {result:?}"
    );
}

#[test]
fn named_lambda_param_type_cst_fast_path() {
    let sig_src = "fun consume(block: (User) -> Unit) {}";
    let code_src = "consume { user ->\n    user.name\n}";
    let (u, idx, _lines) = indexed_with_live("/t.kt", sig_src, code_src);
    let result = find_named_lambda_param_type(
        "user",
        CursorPos {
            line: 1,
            utf16_col: "    user.".encode_utf16().count(),
        },
        &idx,
        &u,
    );
    assert_eq!(result.as_deref(), Some("User"));
}

#[test]
fn named_lambda_param_type_in_lines_cst_uses_param_position() {
    let sig_src = "fun zipUsers(block: (LeftUser, RightUser) -> Unit) {}";
    let code_src = "zipUsers { left, right ->\n    right.name\n}";
    let (u, idx, _lines) = indexed_with_live("/t.kt", sig_src, code_src);
    let result = find_named_lambda_param_type(
        "right",
        CursorPos {
            line: 1,
            utf16_col: 0,
        },
        &idx,
        &u,
    );
    assert_eq!(result.as_deref(), Some("RightUser"));
}

#[test]
fn named_lambda_param_multiline_receiver_via_function_call() {
    // childCategory(child) is on line 0; .let { categoryAge -> on line 1.
    // col=0 on line 1 lands outside the lambda in the nav expression; we must
    // pass the real column of `categoryAge` so CST finds the correct lambda_literal.
    let sig_src = "fun childCategory(child: ChildAccount): Int { return 0 }";
    let code_src = "childCategory(child)\n    .let { categoryAge ->\n        categoryAge\n    }";
    let (u, idx, lines) = indexed_with_live("/t.kt", sig_src, code_src);
    // Compute the UTF-16 column of `categoryAge` in line 1.
    let col = lines[1].find("categoryAge").unwrap();
    let result = find_named_lambda_param_type(
        "categoryAge",
        CursorPos {
            line: 1,
            utf16_col: col,
        },
        &idx,
        &u,
    );
    assert_eq!(
        result.as_deref(),
        Some("Int"),
        "categoryAge should resolve to Int (return type of childCategory), got: {result:?}"
    );
}

#[test]
fn named_lambda_param_qualified_nested_class_callee_scopes_to_outer_file() {
    // Two files declare a same-named nested class `SheetActions` whose constructor
    // takes a named lambda param `action` with DIFFERENT input types. The callee is
    // qualified (`ReducerA.SheetActions`), so the signature lookup must scope to the
    // file defining `ReducerA` — an unscoped global by-name lookup would return
    // whichever file was indexed first (ReducerB's here → ProductB).
    let reducer_b_src =
        "class ReducerB {\n    class SheetActions(val action: (ProductB) -> Unit)\n}";
    let reducer_a_src =
        "class ReducerA {\n    class SheetActions(val action: (ProductA) -> Unit)\n}";
    let code_src = "ReducerA.SheetActions(action = { item ->\n    item.\n})";

    let u_b = uri("/ReducerB.kt");
    let u_a = uri("/ReducerA.kt");
    let u_code = uri("/code.kt");
    let idx = Indexer::new();
    // Index ReducerB FIRST so the unscoped global lookup deterministically
    // returns ProductB when the outer-file scoping is missing.
    idx.index_content(&u_b, reducer_b_src);
    idx.index_content(&u_a, reducer_a_src);
    idx.index_content(&u_code, code_src);
    idx.store_live_tree(&u_code, code_src);
    idx.set_live_lines(&u_code, code_src);

    let result = find_named_lambda_param_type(
        "item",
        CursorPos {
            line: 1,
            utf16_col: "    item.".encode_utf16().count(),
        },
        &idx,
        &u_code,
    );
    assert_eq!(
        result.as_deref(),
        Some("ProductA"),
        "qualified callee ReducerA.SheetActions must scope the signature lookup to \
         ReducerA's file and resolve item to ProductA, got: {result:?}"
    );
}

#[test]
fn named_lambda_param_qualified_callee_unresolved_outer_not_wrong_sibling() {
    // Sibling negative case: only ReducerB's file is indexed but the code calls
    // `ReducerA.SheetActions`. The outer class is unresolvable, so the lookup must
    // NOT fall back to the global by-name scan and return the wrong sibling's
    // ProductB (matching the `regression_*_not_t` pattern of asserting wrong
    // answers away — None is acceptable, ProductB is not).
    let reducer_b_src =
        "class ReducerB {\n    class SheetActions(val action: (ProductB) -> Unit)\n}";
    let code_src = "ReducerA.SheetActions(action = { item ->\n    item.\n})";

    let u_b = uri("/ReducerB.kt");
    let u_code = uri("/code.kt");
    let idx = Indexer::new();
    idx.index_content(&u_b, reducer_b_src);
    idx.index_content(&u_code, code_src);
    idx.store_live_tree(&u_code, code_src);
    idx.set_live_lines(&u_code, code_src);

    let result = find_named_lambda_param_type(
        "item",
        CursorPos {
            line: 1,
            utf16_col: "    item.".encode_utf16().count(),
        },
        &idx,
        &u_code,
    );
    assert_ne!(
        result.as_deref(),
        Some("ProductB"),
        "unresolved outer ReducerA must not resolve item to the wrong sibling's ProductB"
    );
}

// ── line_has_lambda_param ────────────────────────────────────────────────────

#[test]
fn line_has_lambda_param_single() {
    assert!(line_has_lambda_param(
        "items.forEach { item -> item.name }",
        "item"
    ));
    assert!(!line_has_lambda_param("items.forEach { it.name }", "item"));
}

#[test]
fn line_has_lambda_param_multi() {
    // multi-param: `{ a, b -> }`
    assert!(line_has_lambda_param(
        "items.zip(other) { a, b -> a.id }",
        "a"
    ));
    assert!(line_has_lambda_param(
        "items.zip(other) { a, b -> a.id }",
        "b"
    ));
    assert!(!line_has_lambda_param(
        "items.zip(other) { a, b -> a.id }",
        "c"
    ));
}

#[test]
fn line_has_lambda_param_multiple_arrows_on_line() {
    // `{ isRefresh -> ... } { resultState ->` — two lambdas on same line
    let line = "reloadableProduct(ProductKey.FAMILY, { isRefresh -> getFamilyAccount(isRefresh) }) { resultState ->";
    assert!(
        line_has_lambda_param(line, "resultState"),
        "should find resultState even when isRefresh arrow comes first"
    );
    assert!(
        line_has_lambda_param(line, "isRefresh"),
        "should still find isRefresh"
    );
    assert!(
        !line_has_lambda_param(line, "other"),
        "should NOT find unknown name"
    );
}

// ── lambda_brace_pos_for_param ───────────────────────────────────────────────

#[test]
fn lambda_brace_pos_single_param() {
    let line = "items.forEach { item -> item.name }";
    let pos = lambda_brace_pos_for_param(line, "item");
    assert_eq!(pos, Some(14)); // position of `{`
}

#[test]
fn lambda_brace_pos_second_lambda_on_line() {
    let line = "reloadableProduct(ProductKey.FAMILY, { isRefresh -> getFamilyAccount(isRefresh) }) { resultState ->";
    let brace = lambda_brace_pos_for_param(line, "resultState");
    assert!(brace.is_some(), "must find brace for resultState");
    let last_brace = line.rfind('{').unwrap();
    assert_eq!(
        brace.unwrap(),
        last_brace,
        "brace pos for resultState should be the last {{ on the line"
    );
}

#[test]
fn lambda_brace_pos_none_for_unknown_param() {
    let line = "items.forEach { item -> item.name }";
    assert_eq!(lambda_brace_pos_for_param(line, "unknown"), None);
}

// ── lambda_param_position_on_line ─────────────────────────────────────────────

#[test]
fn lambda_param_position_single() {
    assert_eq!(lambda_param_position_on_line("{ a -> }", "a"), 0);
}

#[test]
fn lambda_param_position_second() {
    assert_eq!(lambda_param_position_on_line("{ a, b -> }", "b"), 1);
}

#[test]
fn lambda_param_position_missing() {
    assert_eq!(lambda_param_position_on_line("{ a -> }", "x"), 0);
}

// ── has_named_params_not_it ──────────────────────────────────────────────────

#[test]
fn has_named_params_detects_single_named() {
    assert!(has_named_params_not_it("item -> item.name"));
}

#[test]
fn has_named_params_detects_multi_named() {
    assert!(has_named_params_not_it(
        "loanId, isWustenrot -> setEvent(loanId)"
    ));
}

#[test]
fn has_named_params_rejects_implicit_it() {
    assert!(!has_named_params_not_it("it.name"));
}

#[test]
fn has_named_params_rejects_block_lambda() {
    assert!(!has_named_params_not_it("setEvent(something)"));
}

#[test]
fn has_named_params_rejects_empty() {
    assert!(!has_named_params_not_it(""));
}

#[test]
fn has_named_params_rejects_underscore() {
    // `_` is a valid anonymous param name — not considered "named"
    assert!(!has_named_params_not_it("_ -> something"));
}

// ── find_last_dot_at_depth_zero ──────────────────────────────────────────────

#[test]
fn dot_at_depth_zero_simple() {
    assert_eq!(find_last_dot_at_depth_zero("items.forEach"), Some(5));
}

#[test]
fn dot_at_depth_zero_ignores_inner_dot() {
    // The dot inside `fn(Enum.VALUE,` is at depth 1 — should NOT match.
    assert_eq!(find_last_dot_at_depth_zero("fn(Enum.VALUE, "), None);
}

#[test]
fn dot_at_depth_zero_chained() {
    assert_eq!(find_last_dot_at_depth_zero("a.b(x).c"), Some(6));
}

// ── RECEIVER_THIS_FNS regression (Issue #4) ─────────────────────────────────

#[test]
fn this_type_run_infers_receiver() {
    // val user: User = User()
    // user.run {
    //     this.   ← cursor here (line 2, col 9)
    // }
    let src = "val user: User = User()\nuser.run {\n    this.\n}";
    let (u, idx) = indexed("/t.kt", src);
    assert_eq!(
        find_this_element_type(
            CursorPos {
                line: 2,
                utf16_col: 9
            },
            &idx,
            &u
        )
        .as_deref(),
        Some("User"),
        "run: this should resolve to User"
    );
}

#[test]
fn this_type_apply_infers_receiver() {
    // val user: User = User()
    // user.apply {
    //     this.   ← cursor here (line 2, col 9)
    // }
    let src = "val user: User = User()\nuser.apply {\n    this.\n}";
    let (u, idx) = indexed("/t.kt", src);
    assert_eq!(
        find_this_element_type(
            CursorPos {
                line: 2,
                utf16_col: 9
            },
            &idx,
            &u
        )
        .as_deref(),
        Some("User"),
        "apply: this should resolve to User"
    );
}

#[test]
fn this_type_let_does_not_infer_receiver() {
    // `let` exposes the receiver as `it`, not `this`.
    // `this` inside a let{} block should NOT resolve to User via RECEIVER_THIS_FNS.
    let src = "val user: User = User()\nuser.let {\n    this.\n}";
    let (u, idx) = indexed("/t.kt", src);
    let result = find_this_element_type(
        CursorPos {
            line: 2,
            utf16_col: 9,
        },
        &idx,
        &u,
    );
    assert_eq!(
        result.as_deref(),
        None,
        "let: `this` must not resolve to any receiver type (let exposes receiver as `it`, not `this`)"
    );
}

#[test]
fn this_type_also_does_not_infer_receiver() {
    // `also` exposes the receiver as `it`, not `this`.
    let src = "val user: User = User()\nuser.also {\n    this.\n}";
    let (u, idx) = indexed("/t.kt", src);
    let result = find_this_element_type(
        CursorPos {
            line: 2,
            utf16_col: 9,
        },
        &idx,
        &u,
    );
    assert_eq!(
        result.as_deref(),
        None,
        "also: `this` must not resolve to any receiver type (also exposes receiver as `it`, not `this`)"
    );
}

#[test]
fn it_type_let_still_infers_receiver() {
    // `user.let { it }` — `let` exposes receiver as `it` → should still infer User
    let src = "val user: User = User()\nuser.let { it }";
    let (u, idx) = indexed("/t.kt", src);
    // line 1: "user.let { it }" — `it` at col 11.
    let pos = crate::types::CursorPos {
        line: 1,
        utf16_col: 12,
    };
    assert_eq!(
        find_it_element_type(pos, &idx, &u).as_deref(),
        Some("User"),
        "let: it should still resolve to User"
    );
}

/// When setState IS indexed and the live tree is available, the simple
/// trailing-lambda case (Case B) must still resolve via the EXISTING path
/// — `cst_lambda_param_type_via_call` must NOT be called or, if it is,
/// must not interfere.
#[test]
fn it_type_indexed_inner_fn_cst_still_works() {
    let sig_src = "fun setState(block: (State) -> Unit) {}";
    let code_src = "setState { it }";
    let (u, idx, _lines) = indexed_with_live("/t.kt", sig_src, code_src);
    // "setState { " = 11 chars → `it` at col 11
    let pos = crate::types::CursorPos {
        line: 0,
        utf16_col: 11,
    };
    let result = find_it_element_type(pos, &idx, &u);
    assert_eq!(
        result.as_deref(),
        Some("State"),
        "simple trailing-lambda with live tree must still resolve via Case B"
    );
}

// ── has_lambda_named_params ──────────────────────────────────────────────────

fn parse_kotlin(src: &str) -> tree_sitter::Tree {
    let mut parser = tree_sitter::Parser::new();
    parser
        .set_language(&tree_sitter_kotlin::LANGUAGE.into())
        .unwrap();
    parser.parse(src, None).unwrap()
}

fn find_node_kind<'a>(node: tree_sitter::Node<'a>, kind: &str) -> Option<tree_sitter::Node<'a>> {
    if node.kind() == kind {
        return Some(node);
    }
    for i in 0..node.child_count() as u32 {
        if let Some(n) = node.child(i).and_then(|c| find_node_kind(c, kind)) {
            return Some(n);
        }
    }
    None
}

/// Resolve the type of the `nth`-declared param of the `nth_lambda`-th lambda in
/// `code` through the production CST resolver, using a `TestDeps` seam.
///
/// This is the CST successor of the deleted `lambda_receiver_type_from_context`
/// text helper: the same I/O-free `TestDeps` boundary, but resolution now flows
/// through `cst_lambda_param_type_at` on the parsed lambda node instead of a
/// hand-sliced before-brace string.
fn cst_param_type(
    code: &str,
    nth_lambda: usize,
    param_pos: usize,
    deps: &super::super::deps::TestDeps,
    uri: &Url,
) -> Option<String> {
    let doc = crate::indexer::live_tree::parse_live(code, tree_sitter_kotlin::LANGUAGE.into())
        .expect("parse_live");
    let mut lambdas = Vec::new();
    collect_nodes_of_kind(doc.tree.root_node(), KIND_LAMBDA_LIT, &mut lambdas);
    let lambda = lambdas.get(nth_lambda).copied().expect("lambda node");
    super::super::cst_lambda::cst_lambda_param_type_at(&lambda, &doc, deps, uri, param_pos)
}

/// Collect every descendant node of `kind` in document order.
fn collect_nodes_of_kind<'a>(
    node: tree_sitter::Node<'a>,
    kind: &str,
    out: &mut Vec<tree_sitter::Node<'a>>,
) {
    if node.kind() == kind {
        out.push(node);
    }
    for i in 0..node.child_count() as u32 {
        if let Some(child) = node.child(i) {
            collect_nodes_of_kind(child, kind, out);
        }
    }
}

#[test]
fn has_lambda_named_params_false_for_no_params() {
    // lambda_literal with no lambda_parameters child → false
    let src = "val x = items.map { it.name }";
    let bytes = src.as_bytes();
    let tree = parse_kotlin(src);
    let lambda = find_node_kind(tree.root_node(), KIND_LAMBDA_LIT).unwrap();
    assert!(
        !super::has_lambda_named_params(lambda, bytes),
        "no lambda_parameters child should yield false"
    );
}

#[test]
fn has_lambda_named_params_false_for_it() {
    // lambda_parameters containing only `it` → false
    let src = "val x = items.map { it -> it.name }";
    let bytes = src.as_bytes();
    let tree = parse_kotlin(src);
    let lambda = find_node_kind(tree.root_node(), KIND_LAMBDA_LIT).unwrap();
    assert!(
        !super::has_lambda_named_params(lambda, bytes),
        "param named `it` should yield false"
    );
}

#[test]
fn has_lambda_named_params_true_for_named() {
    // lambda_parameters containing `item` → true
    let src = "val x = items.map { item -> item.name }";
    let bytes = src.as_bytes();
    let tree = parse_kotlin(src);
    let lambda = find_node_kind(tree.root_node(), KIND_LAMBDA_LIT).unwrap();
    assert!(
        super::has_lambda_named_params(lambda, bytes),
        "param named `item` should yield true"
    );
}

#[test]
fn has_lambda_named_params_false_for_underscore() {
    // lambda_parameters containing only `_` → false
    let src = "val x = items.map { _ -> 42 }";
    let bytes = src.as_bytes();
    let tree = parse_kotlin(src);
    let lambda = find_node_kind(tree.root_node(), KIND_LAMBDA_LIT).unwrap();
    assert!(
        !super::has_lambda_named_params(lambda, bytes),
        "param named `_` should yield false"
    );
}

// ── TestDeps-based leaf-helper tests ─────────────────────────────────────────
//
// These tests drive the pure leaf helpers (Cases B & C of
// `lambda_receiver_type_from_context`) using `TestDeps` instead of a full
// `Indexer`, proving the seam works and the helpers are truly I/O-free.

fn test_uri() -> Url {
    uri("/deps_test.kt")
}

#[test]
fn test_deps_case_b_trailing_lambda_it_type() {
    // `loadData { it }` — trailing lambda, function registered in TestDeps.
    let u = test_uri();
    let deps = super::super::deps::TestDeps::new().with_fun(
        u.as_str(),
        "loadData",
        "block: (Product) -> Unit",
    );
    let result = cst_param_type("loadData { it }", 0, 0, &deps, &u);
    assert_eq!(
        result.as_deref(),
        Some("Product"),
        "Case B: trailing lambda param type from TestDeps"
    );
}

#[test]
fn test_deps_case_b_with_args() {
    // `loadData(key) { it }` — same, after `strip_trailing_call_args` strips `(key)`.
    let u = test_uri();
    let deps = super::super::deps::TestDeps::new().with_fun(
        u.as_str(),
        "loadData",
        "key: String, block: (Product) -> Unit",
    );
    let result = cst_param_type("loadData(key) { it }", 0, 0, &deps, &u);
    assert_eq!(
        result.as_deref(),
        Some("Product"),
        "Case B with args stripped: last param lambda type"
    );
}

#[test]
fn test_deps_case_a_receiver_dot_method() {
    // `items.map { it }` — receiver is `items: List<Item>`.
    let u = test_uri();
    let deps = super::super::deps::TestDeps::new().with_var(u.as_str(), "items", "List<Item>");
    let result = cst_param_type("items.map { it }", 0, 0, &deps, &u);
    assert_eq!(
        result.as_deref(),
        Some("Item"),
        "Case A: extract element type from List<Item>"
    );
}

#[test]
fn test_deps_case_a_var_type_no_collection() {
    // `repo.run { it }` — receiver type returned directly when no collection elem.
    let u = test_uri();
    let deps = super::super::deps::TestDeps::new()
        .with_var(u.as_str(), "repo", "Repository")
        .with_fun(u.as_str(), "run", "block: (Repository) -> Unit");
    // `run` is found so the method's lambda-param type wins.
    let result = cst_param_type("repo.run { it }", 0, 0, &deps, &u);
    assert_eq!(
        result.as_deref(),
        Some("Repository"),
        "Case A: non-collection receiver, method lambda param type"
    );
}

#[test]
fn test_deps_case_a_multi_segment_field_collection() {
    // `result.availableBanks.firstOrNull { it }` →
    //   receiver_expr = "result.availableBanks", method = "firstOrNull"
    //   outer_var = "result" (type "ResponseBody"), field = "availableBanks"
    //   field type = "MutableList<Bank>" → element "Bank"
    let u = test_uri();
    let deps = super::super::deps::TestDeps::new()
        .with_var(u.as_str(), "result", "ResponseBody")
        .with_field("ResponseBody", "availableBanks", "MutableList<Bank>");
    let result = cst_param_type("result.availableBanks.firstOrNull { it }", 0, 0, &deps, &u);
    assert_eq!(
        result.as_deref(),
        Some("Bank"),
        "multi-segment: element of field collection resolved via find_field_type"
    );
}

#[test]
fn test_deps_case_a_multi_segment_field_collection_map() {
    // `result.connectedAccounts.map { account -> }` →
    //   outer_var = "result" (type "ResponseBody"), field = "connectedAccounts"
    //   field type = "MutableList<MbAccount>" → element "MbAccount"
    let u = test_uri();
    let deps = super::super::deps::TestDeps::new()
        .with_var(u.as_str(), "result", "ResponseBody")
        .with_field(
            "ResponseBody",
            "connectedAccounts",
            "MutableList<MbAccount>",
        );
    let result = cst_param_type(
        "result.connectedAccounts.map { account -> account }",
        0,
        0,
        &deps,
        &u,
    );
    assert_eq!(
        result.as_deref(),
        Some("MbAccount"),
        "multi-segment: element of connectedAccounts field via map"
    );
}

#[test]
fn test_deps_case_a_multi_segment_with_assignment_prefix() {
    // `account.bankName = result.availableBanks.firstOrNull { it }` →
    //   callee contains assignment prefix; last_ident_in correctly finds "result"
    let u = test_uri();
    let deps = super::super::deps::TestDeps::new()
        .with_var(u.as_str(), "result", "ResponseBody")
        .with_field("ResponseBody", "availableBanks", "MutableList<Bank>");
    let result = cst_param_type(
        "account.bankName = result.availableBanks.firstOrNull { it }",
        0,
        0,
        &deps,
        &u,
    );
    assert_eq!(
        result.as_deref(),
        Some("Bank"),
        "multi-segment with assignment prefix: element resolved correctly"
    );
}

#[test]
fn test_deps_case_a_multi_segment_field_non_collection_method_lambda() {
    // `result.foo.customOp { it }` where field `foo: Repo` and `customOp(block: (Bar) -> Unit)`.
    // The method's lambda param type wins over the field base type.
    let u = test_uri();
    let deps = super::super::deps::TestDeps::new()
        .with_var(u.as_str(), "result", "ResponseBody")
        .with_field("ResponseBody", "foo", "Repo")
        .with_fun(u.as_str(), "customOp", "block: (Bar) -> Unit");
    let result = cst_param_type("result.foo.customOp { it }", 0, 0, &deps, &u);
    assert_eq!(
        result.as_deref(),
        Some("Bar"),
        "multi-segment non-collection: method lambda param type wins over field base type"
    );
}

#[test]
fn test_deps_case_a_method_chain_return_type() {
    // `getAccountList(isRefresh).joinAllAccounts().firstOrNull { it }` →
    //   receiver_var = "joinAllAccounts", method = "firstOrNull"
    //   joinAllAccounts() returns List<Account> → element "Account"
    let u = test_uri();
    let deps = super::super::deps::TestDeps::new().with_return("joinAllAccounts", "List<Account>");
    let result = cst_param_type(
        "getAccountList(isRefresh).joinAllAccounts().firstOrNull { it }",
        0,
        0,
        &deps,
        &u,
    );
    assert_eq!(
        result.as_deref(),
        Some("Account"),
        "method-chain: element type from joinAllAccounts() return type"
    );
}

#[test]
fn test_deps_unknown_fn_returns_none() {
    // Function not registered → None.
    let u = test_uri();
    let deps = super::super::deps::TestDeps::new();
    let result = cst_param_type("unknownFn { it }", 0, 0, &deps, &u);
    assert_eq!(result, None, "unknown function should return None");
}

// ── classify_this_lambda_context / is_inside_receiver_lambda ─────────────────

#[test]
fn apply_this_resolved_receiver() {
    // `obj.apply { this }` where obj type is known → Resolved("Foo")
    let src = "val obj: Foo = Foo()";
    let (u, idx) = indexed("/t.kt", src);
    let ctx = super::classify_this_lambda_context("obj.apply ", &idx, &u);
    let is_resolved_foo = matches!(&ctx, super::ThisLambdaCtx::Resolved(t) if t == "Foo");
    assert!(is_resolved_foo, "expected Resolved(Foo), got: {ctx:?}");
}

#[test]
fn apply_this_unresolved_receiver_returns_receiver_ctx() {
    // `unknown.apply { this }` — type of `unknown` not in index → Receiver (NOT NotReceiver)
    let u = uri("/t.kt");
    let deps = super::super::deps::TestDeps::new();
    let ctx = super::classify_this_lambda_context("unknown.apply ", &deps, &u);
    assert!(
        matches!(ctx, super::ThisLambdaCtx::Receiver),
        "apply with unresolvable receiver should be Receiver, got: {ctx:?}"
    );
}

#[test]
fn foreach_lambda_is_not_receiver_ctx() {
    // `list.forEach { this }` — forEach is NOT a scope function → NotReceiver
    let u = uri("/t.kt");
    let deps = super::super::deps::TestDeps::new();
    let ctx = super::classify_this_lambda_context("list.forEach ", &deps, &u);
    assert!(
        matches!(ctx, super::ThisLambdaCtx::NotReceiver),
        "forEach should yield NotReceiver, got: {ctx:?}"
    );
}

#[test]
fn with_this_unresolved_receiver_returns_receiver_ctx() {
    // `with(expr) { this }` — type of expr not found → Receiver
    let u = uri("/t.kt");
    let deps = super::super::deps::TestDeps::new();
    let ctx = super::classify_this_lambda_context("with(someExpr) ", &deps, &u);
    assert!(
        matches!(ctx, super::ThisLambdaCtx::Receiver),
        "with() with unresolvable arg should be Receiver, got: {ctx:?}"
    );
}

#[test]
fn is_inside_receiver_lambda_apply() {
    // Cursor inside `obj.apply { <here> }` with unknown obj type.
    // is_inside_receiver_lambda should return true (it IS inside a receiver lambda).
    let src = "val _x = unknown.apply {\n    this\n}";
    let u = uri("/t.kt");
    let idx = Indexer::new();
    idx.index_content(&u, src);
    let lines: Vec<String> = src.lines().map(String::from).collect();
    let pos = crate::types::CursorPos {
        line: 1,
        utf16_col: 8,
    };
    let result = super::is_inside_receiver_lambda(&lines, pos, &idx, &u);
    assert!(
        result,
        "cursor inside unknown.apply{{}} should be inside receiver lambda"
    );
}

#[test]
fn is_inside_receiver_lambda_foreach_is_false() {
    // Cursor inside `list.forEach { <here> }` — NOT a receiver lambda.
    let src = "val list = listOf(1)\nlist.forEach {\n    this\n}";
    let u = uri("/t.kt");
    let idx = Indexer::new();
    idx.index_content(&u, src);
    let lines: Vec<String> = src.lines().map(String::from).collect();
    let pos = crate::types::CursorPos {
        line: 2,
        utf16_col: 8,
    };
    let result = super::is_inside_receiver_lambda(&lines, pos, &idx, &u);
    assert!(
        !result,
        "cursor inside forEach{{}} should NOT be inside receiver lambda"
    );
}

#[test]
fn is_inside_receiver_lambda_apply_live_tree() {
    let src = "val user: User = User()\nuser.apply {\n    this\n}";
    let (u, idx, lines) = indexed_with_live("/t.kt", src, src);
    let pos = crate::types::CursorPos {
        line: 2,
        utf16_col: 8,
    };
    assert!(super::is_inside_receiver_lambda(&lines, pos, &idx, &u));
}

// ── chain_concrete_type_arg / multi-hop chain inference ──────────────────────

#[test]
fn chain_inference_single_hop_result_also() {
    // `resultWrapped.getOrNull()?.also { familyAccount -> }`
    // resultWrapped: Result<FamilyAccount> → getOrNull() returns FamilyAccount? → param: FamilyAccount
    let u = test_uri();
    let deps = super::super::deps::TestDeps::new().with_var(
        u.as_str(),
        "resultWrapped",
        "Result<FamilyAccount>",
    );
    let result = cst_param_type("resultWrapped.getOrNull()?.also { it }", 0, 0, &deps, &u);
    assert_eq!(
        result.as_deref(),
        Some("FamilyAccount"),
        "single-hop: Result<FamilyAccount>.getOrNull()?.also should yield FamilyAccount"
    );
}

#[test]
fn chain_inference_single_hop_optional_let() {
    // `maybeUser.getOrNull()?.let { user -> }`
    // maybeUser: Optional<User> → getOrNull() → param: User
    let u = test_uri();
    let deps =
        super::super::deps::TestDeps::new().with_var(u.as_str(), "maybeUser", "Optional<User>");
    let result = cst_param_type("maybeUser.getOrNull()?.let { it }", 0, 0, &deps, &u);
    assert_eq!(result.as_deref(), Some("User"));
}

#[test]
fn stdlib_let_generic_param_not_leaked() {
    // When stdlib `let` is indexed (sourcePaths includes stdlib sources),
    // its signature `block: (T) -> R` contains generic param `T`.
    // We must NOT leak `T` as the inferred type — the receiver's concrete
    // type should win. The CST path resolves `Long?.let { it }` to the exact
    // receiver type `Long?` (nullability preserved, unlike the retired text
    // heuristic which stripped the `?`); the point is that `T` never leaks.
    let u = test_uri();
    let deps = super::super::deps::TestDeps::new()
        .with_var(u.as_str(), "familyCreationDate", "Long?")
        .with_fun(u.as_str(), "let", "block: (T) -> R");
    let result = cst_param_type("familyCreationDate.let { it }", 0, 0, &deps, &u);
    assert_eq!(
        result.as_deref(),
        Some("Long?"),
        "should resolve to receiver type Long?, not generic param T"
    );
}

#[test]
fn chain_inference_two_hop_field_method_also() {
    // `resultState.value.getOrNull()?.also { account -> }`
    // resultState: ResultState<Account>, value: Result<T>
    // With class params for ResultState: T→Account applied to field type → Result<Account>
    // fallback extracts first concrete type arg "Account"
    let u = test_uri();
    let deps = super::super::deps::TestDeps::new()
        .with_var(u.as_str(), "resultState", "ResultState<Account>")
        .with_field("ResultState", "value", "Result<T>")
        .with_class_params("ResultState", &["T"]);
    let result = cst_param_type(
        "resultState.value.getOrNull()?.also { it }",
        0,
        0,
        &deps,
        &u,
    );
    assert_eq!(
        result.as_deref(),
        Some("Account"),
        "two-hop: ResultState<Account>.value.getOrNull()?.also should yield Account"
    );
}

#[test]
fn chain_inference_two_hop_concrete_field_type() {
    // `wrapper.result.getOrNull()?.let { p -> }`
    // wrapper: Wrapper<X>, result: Result<Order> (concrete field type) → Order
    let u = test_uri();
    let deps = super::super::deps::TestDeps::new()
        .with_var(u.as_str(), "wrapper", "Wrapper<X>")
        .with_field("Wrapper", "result", "Result<Order>");
    let result = cst_param_type("wrapper.result.getOrNull()?.let { it }", 0, 0, &deps, &u);
    assert_eq!(
        result.as_deref(),
        Some("Order"),
        "two-hop: concrete field type Result<Order> wins over outer type arg"
    );
}

#[test]
fn chain_inference_proper_subst_with_method_return() {
    // Verifies proper substitution path: class params + method return → subst applied
    // `resultWrapped.getOrNull()?.also { account -> }`
    // With class params "Result" → ["T"] and method return "T?":
    //   subst = {"T": "FamilyAccount"}, apply to "T?" → "FamilyAccount?" → "FamilyAccount"
    let u = test_uri();
    let deps = super::super::deps::TestDeps::new()
        .with_var(u.as_str(), "resultWrapped", "Result<FamilyAccount>")
        .with_class_params("Result", &["T"])
        .with_method_return_for_type("Result", "getOrNull", "T?");
    let result = cst_param_type("resultWrapped.getOrNull()?.also { it }", 0, 0, &deps, &u);
    assert_eq!(
        result.as_deref(),
        Some("FamilyAccount"),
        "proper subst: T? with T→FamilyAccount should yield FamilyAccount"
    );
}

#[test]
fn chain_inference_map_second_type_param() {
    // Verifies multi-param class substitution: Map<K,V> where V is what we want
    // `entries.getValue().also { val -> }` where entries: Map<String, Order>
    // With class params Map→["K","V"] and getValue() → "V":
    //   subst = {"K":"String","V":"Order"}, apply to "V" → "Order"
    let u = test_uri();
    let deps = super::super::deps::TestDeps::new()
        .with_var(u.as_str(), "entries", "Map<String, Order>")
        .with_class_params("Map", &["K", "V"])
        .with_method_return_for_type("Map", "getValue", "V");
    let result = cst_param_type("entries.getValue()?.also { it }", 0, 0, &deps, &u);
    assert_eq!(
        result.as_deref(),
        Some("Order"),
        "multi-param: Map<String, Order>.getValue()?.also should yield Order (not String)"
    );
}

#[test]
fn chain_inference_dotted_nested_class_type() {
    // `resultState.value.getOrNull()?.also { familyAccount -> }`
    // resultState: ResultState.Success<Optional<FamilyAccount>>
    // Success class has field `value: T` (with type param T)
    // We need dotted_ident_prefix().last_segment() to extract "Success" for field lookup.
    let u = test_uri();
    let deps = super::super::deps::TestDeps::new()
        .with_var(
            u.as_str(),
            "resultState",
            "ResultState.Success<Optional<FamilyAccount>>",
        )
        .with_field("Success", "value", "T")
        .with_class_params("Success", &["T"])
        .with_class_params("Optional", &["T"])
        .with_method_return_for_type("Optional", "getOrNull", "T?");
    let result = cst_param_type(
        "resultState.value.getOrNull()?.also { it }",
        0,
        0,
        &deps,
        &u,
    );
    assert_eq!(
        result.as_deref(),
        Some("FamilyAccount"),
        "dotted nested class: ResultState.Success<Optional<FamilyAccount>>.value.getOrNull()?.also should yield FamilyAccount"
    );
}

#[test]
fn resolve_member_type_on_fallback_when_class_params_unindexed() {
    // Regression: when a class's type params are not in the index,
    // `build_type_arg_subst` returns an empty map and `apply_type_subst` returns the
    // raw generic placeholder ("T").  `resolve_member_type_on` must fall back to
    // `first_concrete_type_arg_str` so the CST forward-resolve path returns the
    // concrete type instead of leaking `:T` to the hover result.
    //
    // Reproduces: `resultState.value.getOrNull()?.also { familyAccount -> }`
    // where `ResultState.Success` type params are NOT indexed.
    let deps = super::super::deps::TestDeps::new().with_field("Success", "value", "T");
    // NO .with_class_params("Success", ...) — simulates unindexed class params

    // Without the fallback: apply_type_subst("T", {}) → "T" → leaked
    // With the fallback:    first_concrete_type_arg_str("ResultState.Success<Optional<FamilyAccount>>")
    //                       → "Optional<FamilyAccount>"
    let result = resolve_member_type_on(
        "ResultState.Success<Optional<FamilyAccount>>",
        "value",
        None,
        &deps,
        &tower_lsp::lsp_types::Url::parse("file:///test/T.kt").unwrap(),
    );
    assert_eq!(
        result.declared().map(|(ty, _)| ty).as_deref(),
        Some("Optional<FamilyAccount>"),
        "unindexed class params: field 'T' with empty subst must fall back to first type arg"
    );
}

#[test]
fn forward_resolve_segments_second_hop_uses_first_hops_declaring_file() {
    // `holder.other.value` walked as a CST navigation chain: `.value` must
    // resolve through `Other`'s own declaring file (reached from `Holder`,
    // package `lib`), not the caller's — otherwise an unrelated same-named
    // `Other`, reachable only from the caller's own file, wins instead. Real
    // `Indexer` (not `TestDeps`) because this depends on
    // `resolve_type_index_only`'s package-reachability rules.
    use super::super::chain::{collect_nav_segments, resolve_segments_type, SuffixStrictness};
    use crate::indexer::Indexer;
    use crate::queries::KIND_NAV_EXPR;

    let idx = Indexer::new();
    idx.index_content(
        &Url::parse("file:///unrelated/Other.kt").unwrap(),
        "package unrelated\nclass Other { val value: String = \"wrong\" }\n",
    );
    idx.index_content(
        &Url::parse("file:///lib/Other.kt").unwrap(),
        "package lib\nclass Other { val value: Int = 1 }\n",
    );
    idx.index_content(
        &Url::parse("file:///lib/Holder.kt").unwrap(),
        "package lib\nclass Holder { val other: Other = Other() }\n",
    );
    let caller_uri = Url::parse("file:///app/Caller.kt").unwrap();
    idx.index_content(&caller_uri, "package app\nimport lib.Holder\n");

    let src = "fun use(holder: Holder) = holder.other.value";
    let bytes = src.as_bytes();
    let tree = parse_kotlin(src);
    let nav_expr =
        find_node_kind(tree.root_node(), KIND_NAV_EXPR).expect("holder.other.value not parsed");
    let segments = collect_nav_segments(nav_expr, bytes);

    let result = resolve_segments_type(
        &segments,
        bytes,
        &idx,
        &caller_uri,
        SuffixStrictness::LeakReceiver,
    );
    assert_eq!(
        result.as_deref(),
        Some("Int"),
        "must resolve .value through Holder's own file (lib.Other.value: Int), \
         not an unrelated same-named Other reachable from the caller"
    );
}

#[test]
fn resolve_member_type_on_fallback_method_return_unindexed() {
    // Same regression for method return type: Optional.getOrNull() returns T? but
    // Optional class params are not indexed → must fall back to first concrete type arg.
    let deps = super::super::deps::TestDeps::new().with_method_return_for_type(
        "Optional",
        "getOrNull",
        "T?",
    );
    // NO .with_class_params("Optional", ...)

    let result = resolve_member_type_on(
        "Optional<FamilyAccount>",
        "getOrNull",
        None,
        &deps,
        &tower_lsp::lsp_types::Url::parse("file:///test/T.kt").unwrap(),
    );
    assert_eq!(
        result.declared().map(|(ty, _)| ty).as_deref(),
        Some("FamilyAccount"),
        "unindexed Optional params: getOrNull returning T? must fall back to FamilyAccount"
    );
}

#[test]
fn inline_lambda_generic_ext_fn_no_var_type_capitalize_fallback() {
    // Reproduces the real-world `by lazy` case: `buildingSavingsReducer` has no
    // explicit type annotation, so `find_var_type` returns None. The fix should
    // capitalize `buildingSavingsReducer` → `BuildingSavingsReducer`, find
    // `reduce` on that class, and use its concrete return type for substitution.
    let u = test_uri();
    let deps = super::super::deps::TestDeps::new()
        // NO .with_var — simulates `by lazy` (no type annotation)
        .with_method_return_for_type(
            "BuildingSavingsReducer",
            "reduce",
            "Flow<ReducedResult<BuildingSavingsEffect, Sheet>>",
        )
        .with_fun(
            u.as_str(),
            "collectState",
            "setState: suspend (StateType) -> VMState, setEffect: suspend (EffectType) -> VMEffect",
        )
        .with_callable_info(
            "collectState",
            &["EffectType", "StateType", "VMState", "VMEffect"],
            "Flow<ReducedResult<EffectType, StateType>>",
        );
    // First collectState lambda → setState param → StateType → Sheet
    let code = "buildingSavingsReducer.reduce(event.events) { x }\n    .collectState(\n        { it },\n        { it },\n    )";
    let result = cst_param_type(code, 1, 0, &deps, &u);
    assert_eq!(
        result.as_deref(),
        Some("Sheet"),
        "capitalize fallback: buildingSavingsReducer → BuildingSavingsReducer, \
         reduce returns Flow<ReducedResult<BuildingSavingsEffect, Sheet>>, \
         StateType should substitute to Sheet"
    );
}

#[test]
fn inline_lambda_generic_ext_fn_no_var_type_capitalize_second_param() {
    // Same as above but for the second lambda: EffectType → BuildingSavingsEffect
    let u = test_uri();
    let deps = super::super::deps::TestDeps::new()
        .with_method_return_for_type(
            "BuildingSavingsReducer",
            "reduce",
            "Flow<ReducedResult<BuildingSavingsEffect, Sheet>>",
        )
        .with_fun(
            u.as_str(),
            "collectState",
            "setState: suspend (StateType) -> VMState, setEffect: suspend (EffectType) -> VMEffect",
        )
        .with_callable_info(
            "collectState",
            &["EffectType", "StateType", "VMState", "VMEffect"],
            "Flow<ReducedResult<EffectType, StateType>>",
        );
    // Second collectState lambda → setEffect param → EffectType → BuildingSavingsEffect
    let code = "buildingSavingsReducer.reduce(event.events) { x }\n    .collectState(\n        { it },\n        { it },\n    )";
    let result = cst_param_type(code, 2, 0, &deps, &u);
    assert_eq!(
        result.as_deref(),
        Some("BuildingSavingsEffect"),
        "capitalize fallback: second inline lambda param should substitute EffectType → BuildingSavingsEffect"
    );
}

#[test]
fn inline_lambda_generic_ext_fn_substitution_second_param() {
    // collectState(
    //   { sendState(state().copy(sheetState = it)) },   // it: StateType → SheetState
    //   { sendEffect(BuildingSavingsEffects(it)) })     // it: EffectType → BuildingSavingsEffect
    //
    // collectState declared as:
    //   fun <EffectType, StateType, VMState, VMEffect>
    //     Flow<ReducedResult<EffectType, StateType>>.collectState(
    //       setState: suspend (StateType) -> VMState,
    //       setEffect: suspend (EffectType) -> VMEffect)
    let u = test_uri();
    let deps = super::super::deps::TestDeps::new()
        .with_var(u.as_str(), "reducer", "BuildingSavingsReducer")
        .with_method_return_for_type(
            "BuildingSavingsReducer",
            "reduce",
            "Flow<ReducedResult<BuildingSavingsEffect, SheetState>>",
        )
        .with_fun(
            u.as_str(),
            "collectState",
            "setState: suspend (StateType) -> VMState, setEffect: suspend (EffectType) -> VMEffect",
        )
        .with_callable_info(
            "collectState",
            &["EffectType", "StateType", "VMState", "VMEffect"],
            "Flow<ReducedResult<EffectType, StateType>>",
        );
    // Second collectState lambda → setEffect param → EffectType → BuildingSavingsEffect
    let code = "reducer.reduce(event.events) { x }\n    .collectState(\n        { it },\n        { it },\n    )";
    let result = cst_param_type(code, 2, 0, &deps, &u);
    assert_eq!(
        result.as_deref(),
        Some("BuildingSavingsEffect"),
        "second inline lambda param should substitute EffectType → BuildingSavingsEffect"
    );
}

#[test]
fn inline_lambda_generic_ext_fn_substitution_first_param() {
    // Same as above but for the first lambda: it → StateType → SheetState
    let u = test_uri();
    let deps = super::super::deps::TestDeps::new()
        .with_var(u.as_str(), "reducer", "BuildingSavingsReducer")
        .with_method_return_for_type(
            "BuildingSavingsReducer",
            "reduce",
            "Flow<ReducedResult<BuildingSavingsEffect, SheetState>>",
        )
        .with_fun(
            u.as_str(),
            "collectState",
            "setState: suspend (StateType) -> VMState, setEffect: suspend (EffectType) -> VMEffect",
        )
        .with_callable_info(
            "collectState",
            &["EffectType", "StateType", "VMState", "VMEffect"],
            "Flow<ReducedResult<EffectType, StateType>>",
        );
    // First collectState lambda → setState param → StateType → SheetState
    let code = "reducer.reduce(event.events) { x }\n    .collectState(\n        { it },\n        { it },\n    )";
    let result = cst_param_type(code, 1, 0, &deps, &u);
    assert_eq!(
        result.as_deref(),
        Some("SheetState"),
        "first inline lambda param should substitute StateType → SheetState"
    );
}

#[test]
fn test_deps_collect_state_preserves_qualified_effect_type() {
    let u = test_uri();
    let deps = super::super::deps::TestDeps::new()
        .with_var(u.as_str(), "reducer", "ContractReducer")
        .with_method_return_for_type(
            "ContractReducer",
            "reduce",
            "Flow<ReducedResult<Contract.Effect, Contract.State>>",
        )
        .with_fun(
            u.as_str(),
            "collectState",
            "setState: suspend (Contract.State) -> VMState, setEffect: suspend (Contract.Effect) -> VMEffect",
        )
        .with_callable_info(
            "collectState",
            &["EffectType", "StateType", "VMState", "VMEffect"],
            "Flow<ReducedResult<EffectType, StateType>>",
        );
    // Second collectState lambda → setEffect param → EffectType → Contract.Effect
    let code = "reducer.reduce(event.events) { x }\n    .collectState(\n        { it },\n        { it },\n    )";
    let result = cst_param_type(code, 2, 0, &deps, &u);
    assert_eq!(
        result.as_deref(),
        Some("Contract.Effect"),
        "second collectState lambda should preserve Contract.Effect"
    );
}

#[test]
fn method_chain_preserves_qualified_method_return_type() {
    let u = test_uri();
    let deps = super::super::deps::TestDeps::new()
        .with_var(u.as_str(), "box", "Optional<Contract.Effect>")
        .with_class_params("Optional", &["T"])
        .with_method_return_for_type("Optional", "getOrNull", "T?")
        .with_fun(u.as_str(), "also", "block: (T) -> Unit");
    let result = cst_param_type("box.getOrNull()?.also { it }", 0, 0, &deps, &u);
    assert_eq!(
        result.as_deref(),
        Some("Contract.Effect"),
        "substituted method return Contract.Effect? should not truncate to Contract"
    );
}

#[test]
fn build_ext_fn_type_subst_nested_generics() {
    let map = build_ext_fn_type_subst(
        "Flow<ReducedResult<EffectType, StateType>>",
        "Flow<ReducedResult<BuildingSavingsEffect, SheetState>>",
        &[
            "EffectType".to_string(),
            "StateType".to_string(),
            "VMState".to_string(),
            "VMEffect".to_string(),
        ],
    );
    assert_eq!(
        map.get("EffectType").map(|s| s.as_str()),
        Some("BuildingSavingsEffect")
    );
    assert_eq!(map.get("StateType").map(|s| s.as_str()), Some("SheetState"));
    assert!(
        !map.contains_key("VMState"),
        "VMState not in receiver, should be unmapped"
    );
    assert!(
        !map.contains_key("VMEffect"),
        "VMEffect not in receiver, should be unmapped"
    );
}

#[test]
fn cst_resolve_it_in_collect_state_chain() {
    // Full end-to-end: hover over `it` inside the first trailing lambda of
    // `collectState` called on a chained `reducer.reduce(event) { state }` result.
    //
    // The chain: reducer.reduce(event) { state }.collectState( { it } )
    //   - reducer: BuildingSavingsReducer
    //   - reduce returns: Flow<ReducedResult<BuildingSavingsEffect, SheetState>>
    //   - collectState declared as:
    //       fun <EffectType, StateType, VMState, VMEffect>
    //         Flow<ReducedResult<EffectType, StateType>>.collectState(
    //           setState: suspend (StateType) -> VMState,
    //           setEffect: suspend (EffectType) -> VMEffect)
    //   - So `it` in the first lambda → StateType → SheetState

    let reducer_src = r#"
class BuildingSavingsReducer {
    fun reduce(event: Event): Flow<ReducedResult<BuildingSavingsEffect, SheetState>> {
    }
}
"#;
    let ext_fn_src = r#"
@JvmStatic
suspend fun <EffectType, StateType, VMState, VMEffect> Flow<ReducedResult<EffectType, StateType>>.collectState(
    setState: suspend (StateType) -> VMState,
    setEffect: suspend (EffectType) -> VMEffect
) {}
"#;
    let code_src = r#"fun example(reducer: BuildingSavingsReducer) {
    reducer.reduce(event) { state() }.collectState({ it })
}"#;

    let u_reducer = uri("/reducer.kt");
    let u_ext = uri("/ext.kt");
    let u_code = uri("/code.kt");
    let idx = Indexer::new();
    idx.index_content(&u_reducer, reducer_src);
    idx.index_content(&u_ext, ext_fn_src);
    idx.index_content(&u_code, code_src);
    idx.store_live_tree(&u_code, code_src);
    idx.set_live_lines(&u_code, code_src);

    let lines: Vec<String> = code_src.lines().map(String::from).collect();
    // `it` is inside `collectState({ it })` on line 1
    let line1 = &lines[1];
    let it_offset = line1.find("{ it }").unwrap() + 2; // skip `{ ` to land on `i`
    let pos = crate::types::CursorPos {
        line: 1,
        utf16_col: it_offset,
    };
    let result = find_it_element_type(pos, &idx, &u_code);
    assert_eq!(
        result.as_deref(),
        Some("SheetState"),
        "it inside collectState first lambda should resolve StateType → SheetState via chain resolution"
    );
}

#[test]
fn cst_resolve_it_with_long_type_names_triggering_detail_truncation() {
    // Regression test: when the `reduce` override has a long enough signature
    // (> 120 chars when flattened), the `detail` field is truncated with `…`.
    // The truncated return type must NOT poison the substitution map.
    //
    // Type names are chosen so that the override signature exceeds 120 chars:
    //   "fun reduce(event: ConcreteEventType, state: () -> ConcreteStateType): Flow<ReducedResult<ConcreteEffectType, ConcreteStateType>>"
    //   = 128 chars → truncated in detail.
    //
    // Expected: `it` in the first collectState lambda → ConcreteStateType.

    let base_src = r#"
interface ReducerBase<EventType, EffectType, StateType> {
    fun reduce(event: EventType, state: () -> StateType): Flow<ReducedResult<EffectType, StateType>>
}
"#;
    let reducer_src = r#"
class ConcreteReducer : ReducerBase<ConcreteEventType, ConcreteEffectType, ConcreteStateType> {
    fun reduce(event: ConcreteEventType, state: () -> ConcreteStateType): Flow<ReducedResult<ConcreteEffectType, ConcreteStateType>> {}
}
"#;
    let ext_fn_src = r#"
suspend fun <EffectType, StateType, VMState, VMEffect> Flow<ReducedResult<EffectType, StateType>>.collectState(
    setState: suspend (StateType) -> VMState,
    setEffect: suspend (EffectType) -> VMEffect
) {}
"#;
    let code_src = r#"fun example(reducer: ConcreteReducer) {
    reducer.reduce(event) { state() }.collectState({ it }, { it })
}"#;

    let u_base = uri("/base.kt");
    let u_reducer = uri("/reducer.kt");
    let u_ext = uri("/ext.kt");
    let u_code = uri("/code.kt");
    let idx = Indexer::new();
    idx.index_content(&u_base, base_src);
    idx.index_content(&u_reducer, reducer_src);
    idx.index_content(&u_ext, ext_fn_src);
    idx.index_content(&u_code, code_src);
    idx.store_live_tree(&u_code, code_src);
    idx.set_live_lines(&u_code, code_src);

    let lines: Vec<String> = code_src.lines().map(String::from).collect();
    // First `it` — in setState lambda → should resolve to ConcreteStateType
    let line1 = &lines[1];
    let it_offset = line1.find("{ it }").unwrap() + 2;
    let pos = crate::types::CursorPos {
        line: 1,
        utf16_col: it_offset,
    };
    let result = find_it_element_type(pos, &idx, &u_code);
    assert_eq!(
        result.as_deref(),
        Some("ConcreteStateType"),
        "it inside collectState first lambda should resolve despite truncated detail"
    );
}

#[test]
fn transient_parse_named_param_dotted_type_chain() {
    // Regression (inlay-hints): same chain as `cst_named_param_dotted_type_chain` but
    // WITHOUT a stored live tree (simulates the first inlay-hint request before
    // did_open is processed). `live_doc_or_parse` transient-parses the indexed
    // content, so the CST path must still resolve `familyAccount` to `FamilyAccount`.
    let result_state_src = r#"
sealed class ResultState<out T : Any> {
    data class Success<out T : Any>(val value: T) : ResultState<T>()
}
"#;
    let optional_src = r#"
fun <T : Any> Optional<T>.getOrNull(): T? = orElse(null)
"#;
    let code_src = r#"
import java.util.Optional
fun oneYearOlder(resultState: ResultState.Success<Optional<FamilyAccount>>) {
    resultState.value.getOrNull()?.also { familyAccount ->
        familyAccount
    }
}
"#;

    let u_rs = uri("/ResultState.kt");
    let u_opt = uri("/Optional.kt");
    let u_code = uri("/ViewModel.kt");
    let idx = Indexer::new();
    idx.index_content(&u_rs, result_state_src);
    idx.index_content(&u_opt, optional_src);
    idx.index_content(&u_code, code_src);
    // NOTE: intentionally NOT calling store_live_tree / set_live_lines — simulates
    // the inlay-hints path on first request before did_open fires.

    let lines: Vec<String> = code_src.lines().map(String::from).collect();
    let line3 = &lines[3];
    let fa_offset = line3.find("familyAccount").unwrap();

    let result = find_named_lambda_param_type(
        "familyAccount",
        crate::types::CursorPos {
            line: 3,
            utf16_col: fa_offset,
        },
        &idx,
        &u_code,
    );
    assert_eq!(
        result.as_deref(),
        Some("FamilyAccount"),
        "transient parse (no live tree): familyAccount should resolve to FamilyAccount"
    );
}

#[test]
fn cst_named_param_unindexed_getornull_chain() {
    // Regression (inlay-hints first load): same chain but `getOrNull` is NOT indexed.
    // Simulates the state before the workspace scan has processed stdlib sources.
    //
    // Bug: Suffix(.getOrNull) fails → current_type stays "Optional<FamilyAccount>".
    // CallExpr(getOrNull()) is skipped by the dedup check (last_suffix == "getOrNull")
    // even though the Suffix didn't actually resolve anything.
    // Result: "Optional<FamilyAccount>" flows through `also` → wrong inlay hint.
    //
    // Fix: only dedup CallExpr when the preceding Suffix resolved the type.
    // When CallExpr has no resolution, fall back to first_type_arg_raw.
    let result_state_src = r#"
sealed class ResultState<out T : Any> {
    data class Success<out T : Any>(val value: T) : ResultState<T>()
}
"#;
    // NOTE: intentionally NOT providing optional_src — getOrNull not indexed
    let code_src = r#"
import java.util.Optional
fun oneYearOlder(resultState: ResultState.Success<Optional<FamilyAccount>>) {
    resultState.value.getOrNull()?.also { familyAccount ->
        familyAccount
    }
}
"#;

    let u_rs = uri("/ResultState.kt");
    let u_code = uri("/ViewModel.kt");
    let idx = Indexer::new();
    idx.index_content(&u_rs, result_state_src);
    idx.index_content(&u_code, code_src);
    idx.store_live_tree(&u_code, code_src);
    idx.set_live_lines(&u_code, code_src);

    let lines: Vec<String> = code_src.lines().map(String::from).collect();
    let line3 = &lines[3];
    let fa_offset = line3.find("familyAccount").unwrap();
    let pos = crate::types::CursorPos {
        line: 3,
        utf16_col: fa_offset,
    };
    let result = find_named_lambda_param_type("familyAccount", pos, &idx, &u_code);
    assert_eq!(
        result.as_deref(),
        Some("FamilyAccount"),
        "CST path (getOrNull not indexed): familyAccount should resolve to FamilyAccount via first_type_arg fallback"
    );
}

#[test]
fn cst_named_param_dotted_type_chain() {
    // Regression: `resultState.value.getOrNull()?.also { familyAccount -> }` where
    // `resultState` has type `ResultState.Success<Optional<FamilyAccount>>`.
    //
    // Bug: `resolve_root_node_type` called `uppercase_ident_prefix` which strips
    // everything after the first non-id char (`.`), returning just `"ResultState"`.
    // The `.value` lookup then failed on `ResultState` (no such field), so
    // `familyAccount` resolved to `ResultState` instead of `FamilyAccount`.
    //
    // Fix: preserve the full raw type string (with dotted prefix and generics) when
    // validating that the type starts with uppercase.
    let result_state_src = r#"
sealed class ResultState<out T : Any> {
    data class Success<out T : Any>(val value: T) : ResultState<T>()
}
"#;
    let optional_src = r#"
fun <T : Any> Optional<T>.getOrNull(): T? = orElse(null)
"#;
    let code_src = r#"
import java.util.Optional
fun oneYearOlder(resultState: ResultState.Success<Optional<FamilyAccount>>) {
    resultState.value.getOrNull()?.also { familyAccount ->
        familyAccount
    }
}
"#;

    let u_rs = uri("/ResultState.kt");
    let u_opt = uri("/Optional.kt");
    let u_code = uri("/ViewModel.kt");
    let idx = Indexer::new();
    idx.index_content(&u_rs, result_state_src);
    idx.index_content(&u_opt, optional_src);
    idx.index_content(&u_code, code_src);
    idx.store_live_tree(&u_code, code_src);
    idx.set_live_lines(&u_code, code_src);

    let lines: Vec<String> = code_src.lines().map(String::from).collect();
    // `familyAccount` is the named param on line 3 (0-based)
    let line3 = &lines[3];
    let fa_offset = line3.find("familyAccount").unwrap();
    let pos = crate::types::CursorPos {
        line: 3,
        utf16_col: fa_offset,
    };
    let result = find_named_lambda_param_type("familyAccount", pos, &idx, &u_code);
    assert_eq!(
        result.as_deref(),
        Some("FamilyAccount"),
        "named lambda param in dotted-type chain: familyAccount should resolve to FamilyAccount"
    );
}

// ── classify_this_lambda_context / find_this_context ─────────────────

#[test]
fn find_this_context_apply_unresolved_is_inside_receiver() {
    let src = "val _x = unknown.apply {\n    this\n}";
    let u = uri("/t.kt");
    let idx = Indexer::new();
    idx.index_content(&u, src);
    let pos = crate::types::CursorPos {
        line: 1,
        utf16_col: 8,
    };
    let result = super::find_this_context(pos, &idx, &u);
    assert!(
        matches!(result, super::ThisContext::InsideReceiver),
        "cursor inside unknown.apply{{}} should be InsideReceiver, got: {result:?}"
    );
}

#[test]
fn find_this_context_foreach_is_not_found() {
    let src = "val list = listOf(1)\nlist.forEach {\n    this\n}";
    let u = uri("/t.kt");
    let idx = Indexer::new();
    idx.index_content(&u, src);
    let pos = crate::types::CursorPos {
        line: 2,
        utf16_col: 8,
    };
    let result = super::find_this_context(pos, &idx, &u);
    assert!(
        matches!(result, super::ThisContext::NotFound),
        "cursor inside forEach{{}} should be NotFound, got: {result:?}"
    );
}

#[test]
fn find_this_context_apply_resolved_with_live_tree() {
    let src = "val user: User = User()\nuser.apply {\n    this\n}";
    let (u, idx, _lines) = indexed_with_live("/t.kt", src, src);
    let pos = crate::types::CursorPos {
        line: 2,
        utf16_col: 8,
    };
    let result = super::find_this_context(pos, &idx, &u);
    assert!(
        matches!(result, super::ThisContext::Resolved(ref t) if t == "User"),
        "cursor inside user.apply{{}} should be Resolved(User), got: {result:?}"
    );
}

#[test]
fn find_this_context_nested_foreach_outer_apply() {
    let src = "val outer = unknown\nval list = listOf(1)\nouter.apply {\n    list.forEach {\n        this\n    }\n}";
    let u = uri("/t.kt");
    let idx = Indexer::new();
    idx.index_content(&u, src);
    let pos = crate::types::CursorPos {
        line: 4,
        utf16_col: 12,
    };
    let result = super::find_this_context(pos, &idx, &u);
    assert!(
        matches!(result, super::ThisContext::InsideReceiver),
        "cursor inside forEach inside apply{{}} should be InsideReceiver, got: {result:?}"
    );
}

// ── all_lambda_receivers_at (missing-import diagnostic's multi-receiver walk) ─

#[test]
fn all_lambda_receivers_at_returns_every_enclosing_receiver_innermost_first() {
    // Kotlin resolves an implicit-receiver call against every enclosing receiver,
    // nearest first. A bare reference inside a doubly-nested `apply {}` must see
    // BOTH receiver types, innermost-first — not just the nearest one.
    let src = "class Outer\nclass Inner\nval outer = Outer()\nouter.apply {\n    val inner = Inner()\n    inner.apply {\n        this\n    }\n}";
    let u = uri("/t.kt");
    let idx = Indexer::new();
    idx.index_content(&u, src);
    idx.store_live_tree(&u, src);
    let pos = crate::types::CursorPos {
        line: 6,
        utf16_col: 8,
    };
    let receivers = super::all_lambda_receivers_at(pos, &idx, &u);
    assert_eq!(
        receivers,
        vec!["Inner".to_string(), "Outer".to_string()],
        "expected innermost-first [Inner, Outer], got: {receivers:?}"
    );
}

#[test]
fn all_lambda_receivers_at_skips_unresolvable_receiver_walking_further_outward() {
    // The inner `apply` receiver's type can't be resolved (unknown var) — the walk
    // must not stop there; it should still surface the outer, resolvable receiver.
    let src = "class Outer\nval outer = Outer()\nouter.apply {\n    unknown.apply {\n        this\n    }\n}";
    let u = uri("/t.kt");
    let idx = Indexer::new();
    idx.index_content(&u, src);
    idx.store_live_tree(&u, src);
    let pos = crate::types::CursorPos {
        line: 4,
        utf16_col: 8,
    };
    let receivers = super::all_lambda_receivers_at(pos, &idx, &u);
    assert_eq!(
        receivers,
        vec!["Outer".to_string()],
        "expected the unresolvable inner receiver to be skipped, outer Outer kept, got: {receivers:?}"
    );
}

#[test]
fn all_lambda_receivers_at_resolves_multiline_named_arg_call_header() {
    // Regression: a Compose-style builder call whose named arguments span
    // multiple lines before the trailing receiver-lambda (e.g. real
    // `LazyColumn(contentPadding = ..., ...) { item {} }`) must still resolve
    // the receiver. lambda_before_brace_context's plain text-scan only sees
    // the brace's own line (") {" -- no callee identifier at all); the fix
    // routes through lambda_this_ctx's CST-based call_fn_name instead, which
    // finds the callee via the call_expression ancestor regardless of how
    // many lines its argument list spans.
    let sig_src = "class Scope\nfun Builder(padding: Int, content: Scope.() -> Unit) {}\n";
    let code_src = "Builder(\n    padding = 1,\n) {\n    this\n}\n";
    let (u, idx, _lines) = indexed_with_live("/t.kt", sig_src, code_src);
    let pos = crate::types::CursorPos {
        line: 3,
        utf16_col: 4,
    };
    let result = super::find_this_context(pos, &idx, &u);
    assert!(
        matches!(result, super::ThisContext::Resolved(ref t) if t == "Scope"),
        "cursor inside Builder(...){{ this }} with a multi-line named-arg header \
         should be Resolved(Scope), got: {result:?}"
    );
    let receivers = super::all_lambda_receivers_at(pos, &idx, &u);
    assert_eq!(
        receivers,
        vec!["Scope".to_string()],
        "all_lambda_receivers_at should also resolve Scope, got: {receivers:?}"
    );
}

#[test]
fn lambda_scope_label_resolves_across_multiline_named_arg_call_header() {
    // Regression: LambdaScopeInfo.label (which powers `this@Label` completion
    // resolution, completion_context.rs:256) is built from the SAME widened
    // lambda_before_brace_context span as the this-context fix above. Without
    // the widening, a multi-line call header leaves before_brace as just ")"
    // -- no identifier -- so lambda_label silently returns None and
    // `this@Builder` inside the lambda would never resolve.
    let sig_src = "class Scope\nfun Builder(padding: Int, content: Scope.(item: Int) -> Unit) {}\n";
    let code_src = "Builder(\n    padding = 1,\n) { item ->\n    item\n}\n";
    let (u, idx, _lines) = indexed_with_live("/t.kt", sig_src, code_src);
    let doc = idx.live_doc(&u).expect("live doc");
    let pos = crate::types::CursorPos {
        line: 3,
        utf16_col: 4,
    };
    let node = super::cursor_node_at(&doc, pos).expect("cursor node");
    let scopes = super::cst_lambda_scopes(node, &doc, &idx, &u);
    assert_eq!(
        scopes
            .iter()
            .filter_map(|s| s.label.clone())
            .next()
            .as_deref(),
        Some("Builder"),
        "expected label Some(\"Builder\") from the multi-line call header, got: {scopes:?}"
    );
}

// ── Generic extension function type substitution via dot chain ────────────────
// See: https://github.com/Hessesian/kmp-lsp/issues/ (trailing comma + T subst bugs)

#[test]
fn it_type_generic_ext_fn_substitutes_type_param() {
    // header.buttons: ImmutableList<CButtonData>
    // fastForEach: fun <T> ImmutableList<T>.fastForEach(action: (T) -> Unit)
    // `it` inside lambda must resolve to CButtonData, not literal `T`.
    let sig_src = [
        "data class Header(val buttons: ImmutableList<CButtonData>)",
        "val header: Header = Header()",
        "fun <T> ImmutableList<T>.fastForEach(action: (T) -> Unit) {}",
    ]
    .join("\n");
    let code_src = "header.buttons.fastForEach { it }";
    let (u, idx, _lines) = indexed_with_live("/t.kt", &sig_src, code_src);
    let col = "header.buttons.fastForEach { ".encode_utf16().count();
    let pos = crate::types::CursorPos {
        line: 0,
        utf16_col: col,
    };
    let result = find_it_element_type(pos, &idx, &u);
    assert_eq!(
        result.as_deref(),
        Some("CButtonData"),
        "it inside fastForEach on ImmutableList<CButtonData> should resolve to CButtonData, got: {result:?}"
    );
}

#[test]
fn named_lambda_params_foreach_indexed_resolves_index_and_item() {
    // header.buttons: ImmutableList<CButtonData>
    // forEachIndexed: fun <T> ImmutableList<T>.forEachIndexed(action: (Int, T) -> Unit)
    // `{ index, item -> }` — index → Int, item → CButtonData
    let sig_src = [
        "data class Header(val buttons: ImmutableList<CButtonData>)",
        "val header: Header = Header()",
        "fun <T> ImmutableList<T>.forEachIndexed(action: (Int, T) -> Unit) {}",
    ]
    .join("\n");
    let code_src = "header.buttons.forEachIndexed { index, item ->\n    item\n}";
    let (u, idx, lines) = indexed_with_live("/t.kt", &sig_src, code_src);

    let col_item = lines[1].find("item").unwrap();
    let result_item = find_named_lambda_param_type(
        "item",
        crate::types::CursorPos {
            line: 1,
            utf16_col: col_item,
        },
        &idx,
        &u,
    );
    assert_eq!(
        result_item.as_deref(),
        Some("CButtonData"),
        "item param should resolve to CButtonData, got: {result_item:?}"
    );

    let col_index = lines[0].find("index").unwrap();
    let result_index = find_named_lambda_param_type(
        "index",
        crate::types::CursorPos {
            line: 0,
            utf16_col: col_index,
        },
        &idx,
        &u,
    );
    assert_eq!(
        result_index.as_deref(),
        Some("Int"),
        "index param should resolve to Int, got: {result_index:?}"
    );
}

#[test]
fn it_type_resolves_via_function_parameter_type() {
    // `header` is a function parameter, not a `val` — type stored in symbol params,
    // not in type_annotations.  `it` inside lambda must still resolve to CButtonData.
    // Regression for: header: Header from fun ProductHeader(header: Header)
    let sig_src = [
        "data class Header(val buttons: ImmutableList<CButtonData>)",
        "fun <T> ImmutableList<T>.fastForEach(action: (T) -> Unit) {}",
        "fun ProductHeader(header: Header) {}",
    ]
    .join("\n");
    let code_src = "header.buttons.fastForEach { it }";
    let (u, idx, _lines) = indexed_with_live("/t.kt", &sig_src, code_src);
    let col = "header.buttons.fastForEach { ".encode_utf16().count();
    let pos = crate::types::CursorPos {
        line: 0,
        utf16_col: col,
    };
    let result = find_it_element_type(pos, &idx, &u);
    assert_eq!(
        result.as_deref(),
        Some("CButtonData"),
        "it inside fastForEach: header is a fun param, expected CButtonData, got: {result:?}"
    );
}

#[test]
// See: https://github.com/Hessesian/kmp-lsp/issues — ImmutableList not in COLLECTION_TYPES
fn regression_immutable_list_foreach_it_transient_parse() {
    // Transient-parse path (indexed, not open): ImmutableList<ButtonModel>.fastForEach { it }
    // — fastForEach NOT indexed at all (simulates JAR-only scenario).
    // Before this fix, `it` resolved to `T` (unsubstituted generic).
    let src = [
        "data class Header(val buttons: ImmutableList<ButtonModel>)",
        "fun Header(header: Header) {}",
        "header.buttons.fastForEach { it }",
    ]
    .join("\n");
    let (u, idx) = indexed("/t.kt", &src);
    // line 2: "header.buttons.fastForEach { it }" — `it` at col 29.
    let pos = crate::types::CursorPos {
        line: 2,
        utf16_col: 30,
    };
    let result = find_it_element_type(pos, &idx, &u);
    assert_eq!(
        result.as_deref(),
        Some("ButtonModel"),
        "it inside ImmutableList.fastForEach should yield ButtonModel, got: {result:?}"
    );
}

#[test]
fn regression_immutable_list_extract_element_type() {
    // extract_collection_element_type must recognise ImmutableList, PersistentList, etc.
    use crate::detail_text::extract_collection_element_type;
    assert_eq!(
        extract_collection_element_type("ImmutableList<ButtonModel>").as_deref(),
        Some("ButtonModel")
    );
    assert_eq!(
        extract_collection_element_type("PersistentList<Order>").as_deref(),
        Some("Order")
    );
    assert_eq!(
        extract_collection_element_type("ImmutableSet<Tag>").as_deref(),
        Some("Tag")
    );
}

#[test]
fn regression_generic_lambda_param_substituted_from_receiver_type_args() {
    // When a method's lambda parameter is a generic type T (e.g. fastForEach indexed
    // from a JAR without type_params), fall back to the receiver's first type argument.
    // Before fix 2, the `SCOPE_FUNCTIONS.contains(&method)` guard prevented substitution
    // for non-scope iteration functions like fastForEach, and `it` stayed as T.
    let src = [
        "data class ButtonModel(val label: String)",
        // fastForEach indexed as a global function — mimics JAR without type_params on symbol
        "fun fastForEach(action: (T) -> Unit) {}",
        "val buttons: ImmutableList<ButtonModel> = listOf()",
        "buttons.fastForEach { it }",
    ]
    .join("\n");
    let (u, idx) = indexed("/t.kt", &src);
    // line 3: "buttons.fastForEach { it }" — `it` at col 22.
    let pos = crate::types::CursorPos {
        line: 3,
        utf16_col: 23,
    };
    let result = find_it_element_type(pos, &idx, &u);
    assert_eq!(
        result.as_deref(),
        Some("ButtonModel"),
        "it inside ImmutableList.fastForEach (T from sig, not in SCOPE_FUNCTIONS) should yield ButtonModel, got: {result:?}"
    );
}

// ── JAR-indexed callable info ────────────────────────────────────────────────

/// Insert a fake JAR `SymbolEntry` directly into `idx.jar_files` / `jar_definitions`,
/// simulating what `build_jar_file_data` does for real sidecar output.
fn insert_fake_jar_symbol(
    idx: &Indexer,
    name: &str,
    type_params: Vec<String>,
    ext_receiver_type: &str,
    detail: &str,
) {
    use std::sync::Arc;
    use tower_lsp::lsp_types::{Location, Position, Range, SymbolKind};

    use crate::types::{FileData, SourceSet, SymbolEntry, Visibility};

    let fake_uri_str = format!("jar:file:///fake-test-{name}.jar");
    let fake_uri = tower_lsp::lsp_types::Url::parse(&fake_uri_str).unwrap();
    let range = Range {
        start: Position {
            line: 0,
            character: 0,
        },
        end: Position {
            line: 0,
            character: name.len() as u32,
        },
    };
    let extension_receiver = ext_receiver_type.split('<').next().unwrap_or("").to_owned();
    let symbol_entry = SymbolEntry {
        name: name.to_owned(),
        kind: SymbolKind::FUNCTION,
        visibility: Visibility::Public,
        range,
        selection_range: range,
        detail: detail.to_owned(),
        container: None,
        params: String::new(),
        param_counts: (0, 0),
        cold: crate::types::pack_cold_fields(
            type_params,
            extension_receiver,
            ext_receiver_type.to_owned(),
            String::new(),
        ),
        trailing_lambda: false,
        deprecated: false,
    };
    idx.jar_files.insert(
        fake_uri_str.clone(),
        Arc::new(FileData {
            symbols: vec![symbol_entry],
            source_set: SourceSet::Library,
            lines: Arc::new(vec![detail.to_owned()]),
            ..Default::default()
        }),
    );
    idx.jar_definitions
        .entry(name.to_owned())
        .or_default()
        .push(Location {
            uri: fake_uri,
            range,
        });
}

#[test]
// See: https://github.com/Hessesian/kmp-lsp/issues/ (JAR type_params propagation)
fn regression_jar_symbol_find_fun_callable_info_cst_path() {
    // When fastForEach is only available as a JAR symbol (not source-indexed),
    // find_fun_callable_info must search jar_files to get type_params / extension_receiver_type
    // so the CST lambda substitution path can resolve T → ButtonModel.
    let sig_src = [
        "data class ButtonModel(val label: String)",
        "data class Header(val buttons: ImmutableList<ButtonModel>)",
        "val header: Header = Header()",
        // fastForEach intentionally absent from source — only available via JAR below.
    ]
    .join("\n");
    let code_src = "header.buttons.fastForEach { it }";
    let (u, idx, _lines) = indexed_with_live("/t.kt", &sig_src, code_src);

    // Simulate a sidecar-indexed fastForEach with structured type metadata.
    insert_fake_jar_symbol(
        &idx,
        "fastForEach",
        vec!["T".to_owned()],
        "ImmutableList<T>",
        "fun <T> ImmutableList<T>.fastForEach(action: (T) -> Unit)",
    );

    let col = "header.buttons.fastForEach { ".encode_utf16().count();
    let pos = crate::types::CursorPos {
        line: 0,
        utf16_col: col,
    };
    let result = find_it_element_type(pos, &idx, &u);
    assert_eq!(
        result.as_deref(),
        Some("ButtonModel"),
        "it inside JAR-indexed fastForEach should yield ButtonModel via CST path, got: {result:?}"
    );
}

#[test]
// See: https://github.com/Hessesian/kmp-lsp/issues/ (wrong-overload substitution regression)
fn regression_jar_symbol_wrong_receiver_falls_back_to_text_path() {
    // When find_fun_callable_info finds a JAR symbol whose extension_receiver_type
    // doesn't match the concrete receiver (e.g. PersistentList<T> for a List<String>
    // call), the CST path must return None so the text-path fallback takes over.
    // Before this fix, build_ext_fn_type_subst returned an empty map → .or(Some("T"))
    // propagated the unsubstituted generic param as the `it` type.
    let sig_src = "val users: List<User> = listOf()";
    let code_src = "users.forEach { it }";
    let (u, idx, _lines) = indexed_with_live("/t.kt", sig_src, code_src);

    // Insert a JAR forEach with a MISMATCHING receiver (PersistentList, not List).
    insert_fake_jar_symbol(
        &idx,
        "forEach",
        vec!["T".to_owned()],
        "PersistentList<T>",
        "fun <T> PersistentList<T>.forEach(action: (T) -> Unit)",
    );

    let col = "users.forEach { ".encode_utf16().count();
    let pos = crate::types::CursorPos {
        line: 0,
        utf16_col: col,
    };
    let result = find_it_element_type(pos, &idx, &u);
    assert_eq!(
        result.as_deref(),
        Some("User"),
        "it inside List.forEach with wrong JAR receiver should fall back to text path, got: {result:?}"
    );
}

#[test]
// See: https://github.com/Hessesian/kmp-lsp/issues/ (descriptive type-param name regression)
fn regression_jar_descriptive_type_param_name_not_treated_as_generic() {
    // When a JAR function uses a DESCRIPTIVE type-param name (e.g. "Effect", "PreviousResult")
    // and the concrete extracted param type from a SOURCE function happens to match that name,
    // is_declared_type_param incorrectly flags it as generic.
    // After substitution fails (wrong overload receiver), we must return the concrete type,
    // not None — otherwise the text fallback returns a different wrong type.
    let sig_src = [
        "class ContractState { val effect: Contract.Effect = TODO() }",
        "fun ContractState.observe(block: (Contract.Effect) -> Unit) = TODO()",
    ]
    .join("\n");
    let code_src = "state.observe { it }";
    let (u, idx, _lines) = indexed_with_live("/t.kt", &sig_src, code_src);

    // A JAR symbol whose type_param name "Effect" matches the concrete extracted type.
    // Its receiver is unrelated — substitution will return empty map.
    insert_fake_jar_symbol(
        &idx,
        "observe",
        vec!["Effect".to_owned()],
        "UnrelatedReceiver<Effect>",
        "fun <Effect> UnrelatedReceiver<Effect>.observe(block: (Effect) -> Unit)",
    );

    let col = "state.observe { ".encode_utf16().count();
    let pos = crate::types::CursorPos {
        line: 0,
        utf16_col: col,
    };
    let result = find_it_element_type(pos, &idx, &u);
    assert_eq!(
        result.as_deref(),
        Some("Contract.Effect"),
        "it with descriptive JAR type_param name must not be treated as generic; got: {result:?}"
    );
}

#[test]
fn regression_jar_fun_param_two_level_chain_fastforeach() {
    // Mirrors real Moneta code:
    //   fun PortfolioProcessedItemContent(item: PortfolioProcessedItem) {
    //     item.tableRows.fastForEach { CTableRow(it) }
    //   }
    // `item` is a function parameter (not a local val) — only live-line scan finds its type.
    // fastForEach is source-indexed (mimics stdlib sources).
    let sig_src = [
        "data class TableRowModel(val title: String)",
        "data class PortfolioProcessedItem(val tableRows: ImmutableList<TableRowModel>)",
        "fun <T> List<T>.fastForEach(action: (T) -> Unit) {}",
    ]
    .join("\n");
    let code_src = [
        "fun content(item: PortfolioProcessedItem) {",
        "  item.tableRows.fastForEach { it }",
        "}",
    ]
    .join("\n");
    let (u, idx, _lines) = indexed_with_live("/t.kt", &sig_src, code_src.as_str());

    let col = "  item.tableRows.fastForEach { ".encode_utf16().count();
    let pos = crate::types::CursorPos {
        line: 1,
        utf16_col: col,
    };
    let result = find_it_element_type(pos, &idx, &u);
    assert_eq!(
        result.as_deref(),
        Some("TableRowModel"),
        "it inside fun-param chain fastForEach should resolve to TableRowModel, got: {result:?}"
    );
}

#[test]
fn regression_jar_fun_param_two_level_chain_fastforeach_jar_only() {
    // Same as above but fastForEach is JAR-only (not source-indexed).
    let sig_src = [
        "data class TableRowModel(val title: String)",
        "data class PortfolioProcessedItem(val tableRows: ImmutableList<TableRowModel>)",
    ]
    .join("\n");
    let code_src = [
        "fun content(item: PortfolioProcessedItem) {",
        "  item.tableRows.fastForEach { it }",
        "}",
    ]
    .join("\n");
    let (u, idx, _lines) = indexed_with_live("/t.kt", &sig_src, code_src.as_str());

    insert_fake_jar_symbol(
        &idx,
        "fastForEach",
        vec!["T".to_owned()],
        "ImmutableList<T>",
        "fun <T> ImmutableList<T>.fastForEach(action: (T) -> Unit)",
    );

    let col = "  item.tableRows.fastForEach { ".encode_utf16().count();
    let pos = crate::types::CursorPos {
        line: 1,
        utf16_col: col,
    };
    let result = find_it_element_type(pos, &idx, &u);
    assert_eq!(
        result.as_deref(),
        Some("TableRowModel"),
        "it inside JAR-only fun-param chain fastForEach should resolve to TableRowModel, got: {result:?}"
    );
}

#[test]
fn regression_named_param_collect_not_leaked_generic_t() {
    // The CST path, resolving a named lambda param on a JAR generic `collect`
    // on Flow<T>, must NOT leak the bare generic placeholder T.
    let sig_src = ["data class ResultState<T>(val v: T)"].join("\n");
    let code_src = "productFlow(true).collect { result ->\n    result.\n}";
    let (u, idx, _lines) = indexed_with_live("/t.kt", &sig_src, code_src);

    // JAR-provided collect on Flow<ResultState<T>> with unresolved T
    insert_fake_jar_symbol(
        &idx,
        "collect",
        vec!["T".to_owned()],
        "Flow<ResultState<T>>",
        "suspend fun <T> Flow<ResultState<T>>.collect(action: suspend (ResultState<T>) -> Unit): Unit",
    );

    let result = find_named_lambda_param_type(
        "result",
        crate::types::CursorPos {
            line: 1,
            utf16_col: "    result.".encode_utf16().count(),
        },
        &idx,
        &u,
    );

    // Must NOT return bare generic T
    assert_ne!(
        result.as_deref(),
        Some("T"),
        "named lambda param must not leak bare generic T, got: {:?}",
        result
    );
}

#[test]
fn regression_jar_nested_qualified_param_type_chain_fastforeach() {
    // Real Moneta: `item: FundSection.PortfolioProcessed.PortfolioProcessedItem`
    // The live-line scanner extracts the full qualified type, then resolve_member_type_on
    // must strip to the simple name "PortfolioProcessedItem" to look up the field.
    let sig_src = [
        "data class TableRowModel(val title: String)",
        "data class PortfolioProcessedItem(val tableRows: ImmutableList<TableRowModel>)",
        "fun <T> List<T>.fastForEach(action: (T) -> Unit) {}",
    ]
    .join("\n");
    let code_src = [
        "fun content(item: FundSection.PortfolioProcessed.PortfolioProcessedItem) {",
        "  item.tableRows.fastForEach { it }",
        "}",
    ]
    .join("\n");
    let (u, idx, _lines) = indexed_with_live("/t.kt", &sig_src, code_src.as_str());

    let col = "  item.tableRows.fastForEach { ".encode_utf16().count();
    let pos = crate::types::CursorPos {
        line: 1,
        utf16_col: col,
    };
    let result = find_it_element_type(pos, &idx, &u);
    assert_eq!(
        result.as_deref(),
        Some("TableRowModel"),
        "it with qualified param type should resolve to TableRowModel, got: {result:?}"
    );
}

#[test]
// See: https://github.com/Hessesian/kmp-lsp/issues/ (T-leak in generic function)
fn regression_generic_t_not_leaked_as_named_lambda_param_type() {
    // Inside a generic function `<T : Any> reloadableProduct(productFlow: (Boolean) -> Flow<ResultState<T>>)`,
    // calling `someFlow.collect { trigger -> trigger.` must NOT resolve `trigger` as `T`.
    // Previously, substitute_generic returned Some("T") when resolve_callee_chain succeeded
    // but build_ext_fn_type_subst produced an empty map (DeclaredInCallable path, line 610).
    let sig_src = [
        "data class Cause(val refresh: Boolean)",
        "val triggers: Flow<Cause> = emptyFlow()",
    ]
    .join("\n");
    // Simulate: inside generic fun <T : Any> reloadableProduct(...) { triggers.collect { trigger -> trigger. } }
    let code_src = "triggers.collect { trigger ->\n    trigger.\n}";
    let (u, idx, _lines) = indexed_with_live("/t.kt", &sig_src, code_src);

    // Simulate collect as a JAR-indexed extension on Flow<T> with type param T.
    insert_fake_jar_symbol(
        &idx,
        "collect",
        vec!["T".to_owned()],
        "Flow<T>",
        "suspend fun <T> Flow<T>.collect(action: suspend (T) -> Unit): Unit",
    );

    let result = find_named_lambda_param_type(
        "trigger",
        crate::types::CursorPos {
            line: 1,
            utf16_col: "    trigger.".encode_utf16().count(),
        },
        &idx,
        &u,
    );
    // Must NOT return the raw generic placeholder "T" — return None and fall to text path.
    assert_ne!(
        result.as_deref(),
        Some("T"),
        "named lambda param must never resolve to bare generic placeholder T, got: {result:?}"
    );
}

#[test]
fn regression_container_generic_arg_not_leaked_as_named_lambda_param_type() {
    // When the lambda param's extracted type is a container with a generic placeholder
    // (e.g. ResultState<T>), the CST path must not return the unresolved container
    // with a placeholder inside. It should fall back to the text-path instead.
    let sig_src = ["data class ResultState<T>(val v: T)"].join("\n");
    let code_src = "productFlow(true).collect { result ->\n    result.\n}";
    let (u, idx, _lines) = indexed_with_live("/t.kt", &sig_src, code_src);

    insert_fake_jar_symbol(
        &idx,
        "collect",
        vec!["T".to_owned()],
        "Flow<ResultState<T>>",
        "suspend fun <T> Flow<ResultState<T>>.collect(action: suspend (ResultState<T>) -> Unit): Unit",
    );

    let result = find_named_lambda_param_type(
        "result",
        crate::types::CursorPos {
            line: 1,
            utf16_col: "    result.".encode_utf16().count(),
        },
        &idx,
        &u,
    );
    assert_ne!(
        result.as_deref(),
        Some("ResultState<T>"),
        "named lambda param must not resolve to container with generic placeholder, got: {result:?}"
    );
}

#[test]
fn regression_jar_collect_on_flow_t_container_generic_not_leak() {
    // Simulate a JAR-provided `collect` declared as `suspend fun <T> Flow<T>.collect(action: suspend (T) -> Unit)`
    // and a call site inside a generic function where the concrete receiver is Flow<ResultState<T>>.
    // After substitution, the lambda param would be ResultState<T> (contains unresolved T) and
    // must NOT be returned as a resolved type by CST path — fall back to text path.
    let sig_src = ["data class ResultState<T>(val v: T)"].join("\n");

    let code_src = [
        "fun <T: Any> wrapper() {",
        "  val productFlow: Flow<ResultState<T>> = TODO()",
        "  productFlow.collect { result ->",
        "    result.",
        "  }",
        "}",
    ]
    .join("\n");

    let (u, idx, _lines) = indexed_with_live("/t.kt", &sig_src, &code_src);

    insert_fake_jar_symbol(
        &idx,
        "collect",
        vec!["T".to_owned()],
        "Flow<T>",
        "suspend fun <T> Flow<T>.collect(action: suspend (T) -> Unit): Unit",
    );

    let result = find_named_lambda_param_type(
        "result",
        crate::types::CursorPos {
            line: 2,
            utf16_col: "    result.".encode_utf16().count(),
        },
        &idx,
        &u,
    );

    assert_ne!(
        result.as_deref(),
        Some("ResultState<T>"),
        "JAR-loaded collect must not resolve lambda param to container with unresolved generic placeholder, got: {result:?}"
    );
}

#[test]
fn regression_productflow_param_collect_result_not_t() {
    // Exact Moneta scenario: productFlow is a function PARAMETER (not local val).
    // fun <T : Any> reloadableProduct(key, productFlow: (Boolean) -> Flow<ResultState<T>>, map) {
    //   productFlow(trigger.isRefresh()).collect { result -> result.  }
    //CST path extracts `T` from JAR collect on Flow<T>; text path tries to resolve
    //  chain receiver for `productFlow(trigger.isRefresh())` which is a call_expr
    //  whose type is NOT in type_annotations (function param, not local val).
    //  Must NOT leak `T` — should fall through to None and let inlay-hint show no type.
    let sig_src = [
        "data class ResultState<T>(val v: T)",
        "class ProductKey {}",
        "class SortableProducts {}",
        "class StatefulModel<T>(val v: T)",
        "val triggers: Flow<Cause> = emptyFlow()",
        "data class Cause(val isRefresh: Boolean)",
    ]
    .join("\n");

    let code_src = [
        "fun <T: Any> reloadableProduct(",
        "  key: ProductKey,",
        "  productFlow: (isRefresh: Boolean) -> Flow<ResultState<T>>,",
        "  map: (ResultState<T>) -> StatefulModel<SortableProducts>,",
        ") {",
        "  productFlow(true).collect { result ->",
        "    result.",
        "  }",
        "}",
    ]
    .join("\n");

    let (u, idx, _lines) = indexed_with_live("/t.kt", &sig_src, &code_src);

    // JAR-provided collect on Flow<T> — same as kotlinx.coroutines
    insert_fake_jar_symbol(
        &idx,
        "collect",
        vec!["T".to_owned()],
        "Flow<T>",
        "suspend fun <T> Flow<T>.collect(action: suspend (T) -> Unit): Unit",
    );

    // prod is a function parameter — its type should be findable via live lines
    // but the CALL `productFlow(true)` doesn't resolve to a concrete receiver
    // because `productFlow` is a lambda param, not a real function.
    let result = find_named_lambda_param_type(
        "result",
        crate::types::CursorPos {
            line: 6,
            utf16_col: "    result.".encode_utf16().count(),
        },
        &idx,
        &u,
    );

    // The correct behavior: must NOT show T or ResultState<T>
    // Ideally should show ResultState<ConcreteType>, but since T is erased,
    // showing nothing (None) is acceptable
    assert_ne!(result.as_deref(), Some("T"), "MUST NOT leak bare generic T");
    assert_ne!(
        result.as_deref(),
        Some("ResultState<T>"),
        "MUST NOT leak T inside container"
    );
}

#[test]
fn regression_jar_fun_param_collect_named_lambda_not_t() {
    // Same shape as regression_jar_fun_param_two_level_chain_fastforeach_jar_only
    // but resolves a named lambda param via the CST path with a JAR-provided
    // collect on Flow<T>. A named lambda param must NOT resolve to bare generic T.
    let sig_src = ["data class ResultState<T>(val v: T)"].join("\n");
    let code_src = [
        "fun <T: Any> wrapper(productFlow: () -> Flow<ResultState<T>>) {",
        "  productFlow().collect { result ->",
        "    result.",
        "  }",
        "}",
    ]
    .join("\n");
    let (u, idx, _lines) = indexed_with_live("/t.kt", &sig_src, code_src.as_str());

    insert_fake_jar_symbol(
        &idx,
        "collect",
        vec!["T".to_owned()],
        "Flow<T>",
        "suspend fun <T> Flow<T>.collect(action: suspend (T) -> Unit): Unit",
    );

    let result = find_named_lambda_param_type(
        "result",
        crate::types::CursorPos {
            line: 2,
            utf16_col: "    result.".encode_utf16().count(),
        },
        &idx,
        &u,
    );

    assert_ne!(
        result.as_deref(),
        Some("T"),
        "named lambda param must not leak bare generic T in collect chain, got: {result:?}"
    );
}

#[test]
fn it_type_trailing_lambda_on_method_call_chain() {
    // `loanReducerFactory.create(sheetReloadActions.loan) { it }`
    // The `it` should resolve to the lambda parameter type of `create`'s last param,
    // NOT to the receiver type (`Factory`).
    let u = test_uri();
    let deps = super::super::deps::TestDeps::new()
        .with_var(u.as_str(), "loanReducerFactory", "Factory")
        .with_fun(
            u.as_str(),
            "create",
            "param: String, block: (LoanDetailSheetState) -> Unit",
        );
    let result = cst_param_type(
        "loanReducerFactory.create(sheetReloadActions.loan) { it }",
        0,
        0,
        &deps,
        &u,
    );
    assert_eq!(
        result.as_deref(),
        Some("LoanDetailSheetState"),
        "it in trailing lambda should resolve to the method's lambda param type, not the receiver type. got: {result:?}"
    );
}

#[test]
fn this_type_apply_on_constructor_call_infers_receiver() {
    // `User().apply { this. }` — the `.apply` receiver is a *constructor call*, not a
    // variable. The CST receiver-chain resolver must still yield `User` (the text
    // path can't extract a call-expression receiver).
    let code = "User().apply {\n    this.\n}";
    let (uri, idx, _lines) = indexed_with_live("/t.kt", "class User", code);
    assert_eq!(
        find_this_element_type(
            CursorPos {
                line: 1,
                utf16_col: 9
            },
            &idx,
            &uri
        )
        .as_deref(),
        Some("User"),
        "apply on a constructor call: this should resolve to User"
    );
}

#[test]
fn this_type_named_argument_builder_lambda_infers_receiver() {
    // `Foo(content = { this. })` — the lambda is a *named* argument (not the trailing
    // one); its receiver is resolved by the `content` parameter's receiver type.
    let sig = "class LazyListScope\nfun Foo(content: LazyListScope.() -> Unit) {}";
    let code = "Foo(content = {\n    this.\n})";
    let (uri, idx, _lines) = indexed_with_live("/t.kt", sig, code);
    assert_eq!(
        find_this_element_type(
            CursorPos {
                line: 1,
                utf16_col: 9
            },
            &idx,
            &uri
        )
        .as_deref(),
        Some("LazyListScope"),
        "named-argument builder lambda: this should resolve to LazyListScope"
    );
}

/// Generics-survival decoy for the nav-arm redirect: a chain ROOTED at a
/// navigation expression whose type is generic must keep its type args —
/// the deleted text walker stripped them at exit, collapsing List<Product>
/// to List and killing element extraction.
#[test]
fn nav_rooted_generic_chain_keeps_element_type_for_it() {
    let src = "class Product { val price: Int = 0 }\n\
               class Wrapper { val items: List<Product> = listOf() }\n\
               fun f(wrapper: Wrapper) {\n\
                   wrapper.items.map { it }\n\
               }";
    let (u, idx) = indexed("/NavRootGeneric.kt", src);
    // line 3: "wrapper.items.map { it }" (the `\`-continuation eats the
    // indent) — cursor ON `it` at col 21.
    let pos = crate::types::CursorPos {
        line: 3,
        utf16_col: 21,
    };
    let resolved = find_it_element_type(pos, &idx, &u);
    assert_eq!(resolved.as_deref(), Some("Product"));
    assert_ne!(
        resolved.as_deref(),
        Some("T"),
        "bare type param must never leak"
    );
}

#[test]
fn named_param_type_resolves_in_an_unclosed_lambda() {
    let src = "class Item { val price: Int = 0 }\n\
               fun f(items: List<Item>) {\n\
                   items.map { item ->\n\
                       \n";
    let (u, idx) = indexed("/UnclosedNamed.kt", src);
    idx.store_live_tree(&u, src);
    idx.set_live_lines(&u, src);
    let pos = crate::types::CursorPos {
        line: 3,
        utf16_col: 0,
    };
    assert_eq!(
        find_named_lambda_param_type("item", pos, &idx, &u).as_deref(),
        Some("Item"),
        "brace repair must recover the named param's type mid-typing"
    );
}

/// Ledger minor (2026-07-04 wave): `it` over a nested-generic element.
/// `List<Optional<Foo>>` → `it` must be the full `Optional<Foo>`, never a
/// bare `T` and never a stripped `Optional`.
#[test]
fn nested_generic_it_resolves_to_the_concrete_inner_type() {
    let src = "class Foo { val bar: Int = 0 }\n\
               class Optional<T> { fun getOrNull(): T? = null }\n\
               fun f(items: List<Optional<Foo>>) {\n\
                   items.map { it }\n\
               }";
    let (u, idx) = indexed("/NestedGeneric.kt", src);
    // line 3 = "items.map { it }" (continuation-eaten indent), `it` at col 12.
    let pos = crate::types::CursorPos {
        line: 3,
        utf16_col: 13,
    };
    let resolved = find_it_element_type(pos, &idx, &u);
    assert_eq!(resolved.as_deref(), Some("Optional<Foo>"));
    assert_ne!(resolved.as_deref(), Some("T"));
}

/// A use-site `out` projection reads as its type; `in` and star projections have
/// no usable read type and must bind nothing (review finding on #330).
#[test]
fn type_argument_substitution_honours_use_site_variance() {
    use super::super::deps::TestDeps;
    use super::super::type_subst::{build_type_arg_subst, first_type_arg_raw, ArgumentNullability};

    let deps = TestDeps::new().with_class_params("Box", &["T"]);

    let covariant = build_type_arg_subst(
        &deps,
        "Box",
        "Box<out Texts>",
        ArgumentNullability::Stripped,
    );
    let contravariant =
        build_type_arg_subst(&deps, "Box", "Box<in Texts>", ArgumentNullability::Stripped);
    let star = build_type_arg_subst(&deps, "Box", "Box<*>", ArgumentNullability::Stripped);

    assert_eq!(covariant.get("T").map(String::as_str), Some("Texts"));
    assert!(contravariant.is_empty(), "got {contravariant:?}");
    assert!(star.is_empty(), "got {star:?}");
    assert_eq!(
        first_type_arg_raw("Box<out Texts>").as_deref(),
        Some("Texts")
    );
    assert_eq!(first_type_arg_raw("Box<in Texts>"), None);
}

/// A plain `T` receiver binds `T` to the concrete type INCLUDING its nullability
/// (`Foo?` -> `Foo?`); a `T?` receiver binds the non-null type (`Foo?` -> `Foo`).
#[test]
fn build_ext_fn_type_subst_binds_a_whole_receiver_param_by_declared_nullability() {
    let type_params = ["T".to_owned()];

    let plain = build_ext_fn_type_subst("T", "Foo?", &type_params);
    let nullable = build_ext_fn_type_subst("T?", "Foo?", &type_params);

    assert_eq!(plain.get("T").map(String::as_str), Some("Foo?"));
    assert_eq!(nullable.get("T").map(String::as_str), Some("Foo"));
}
