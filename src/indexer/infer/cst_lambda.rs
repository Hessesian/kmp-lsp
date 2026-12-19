//! CST-backed lambda context helpers.

use crate::kotlin_type::{ResolvedType, TypeEquality, TypeHead, TypeScope};
use tower_lsp::lsp_types::Url;

use crate::indexer::Indexer;
use crate::kotlin_type::is_function_type;
use crate::node_ext::NodeExt;
use crate::queries::{KIND_CALL_SUFFIX, KIND_LAMBDA_LIT, KIND_VALUE_ARG};
use crate::types::CursorPos;
use crate::StrExt;

use super::super::last_ident_in;
#[cfg(test)]
use super::args::has_named_params_not_it;
use super::args::{extract_first_arg, find_named_param_type_in_sig};
use super::chain::{cst_forward_resolve_receiver_type, resolve_callee_chain};
use super::deps::{CallableInfo, InferDeps, OuterScopedParams};
use super::lambda::{lambda_type_nth_input, lambda_type_receiver, RECEIVER_THIS_FNS};
use super::lambda_resolution::{ExtractedTypeKind, GenericParamSource, LambdaParamResolution};
use super::sig::{last_fun_param_type_str, nth_fun_param_type_str, strip_trailing_call_args};
use super::type_subst::{
    build_ext_fn_type_subst, find_last_dot_at_depth_zero, is_declared_type_param, is_generic_param,
    mentions_identifier, same_type_constructors, try_substitute_ext_fn_type_param,
};

/// Tri-state result of classifying a lambda's `this`-receiver context.
///
/// Distinguishes between "receiver lambda with type resolved", "receiver lambda
/// but type not found", and "not a receiver-`this` lambda at all".  The last
/// case is important: in a non-receiver lambda (e.g. `forEach`) `this` refers
/// to the enclosing class, so the walk-up to outer lambdas and the
/// `enclosing_class_at` fallback should still be allowed.
#[derive(Debug)]
pub(crate) enum ThisLambdaCtx {
    /// Receiver-`this` type resolved to the given name.
    Resolved(String),
    /// Lambda is a known receiver context (`apply`/`run`/`with`/indexed
    /// receiver-lambda fn) but the receiver object's type could not be found.
    /// Callers must NOT walk outward or fall back to the enclosing class.
    Receiver,
    /// Not a receiver-`this` lambda (e.g. `forEach`, `map`).
    /// `this` refers to the enclosing class; fallback is valid.
    NotReceiver,
}

/// The result of resolving `this` at the cursor position.
///
/// Returned by [`cst_this_context`] so callers can distinguish the three
/// semantically distinct cases without a second scan.
#[derive(Debug, PartialEq)]
pub(crate) enum ThisContext {
    /// Type resolved — use this string directly.
    Resolved(String),
    /// Cursor is inside a receiver-`this` lambda (`apply`, `run`, `with`, …)
    /// but the receiver object's type could not be determined.
    /// Callers **must not** fall back to `enclosing_class_at`.
    InsideReceiver,
    /// Cursor is not inside any receiver-`this` lambda.
    /// Callers may fall back to `enclosing_class_at`.
    NotFound,
}

/// Classify the `this` receiver context from the text before a lambda `{`.
///
/// Rules:
///  - Case A `receiver.method { this }`: if `method` has an indexed receiver-lambda
///    type → `Resolved`.  If `method` ∈ `RECEIVER_THIS_FNS` (`run`, `apply`):
///    resolve receiver → `Resolved`; if unresolvable → `Receiver`.
///    Other dot-call methods → `NotReceiver`.
///  - Case B `with(receiver) { this }` → `Resolved` or `Receiver`.
///  - Everything else → `NotReceiver`.
pub(crate) fn classify_this_lambda_context(
    before_brace: &str,
    deps: &impl InferDeps,
    uri: &Url,
) -> ThisLambdaCtx {
    let trimmed = before_brace.trim_end();
    let callee_raw = strip_trailing_call_args(trimmed).replace("?.", ".");
    let callee = callee_raw.trim();

    if let Some(dot_pos) = find_last_dot_at_depth_zero(callee) {
        return classify_dot_call_receiver(callee, dot_pos, deps, uri);
    }

    let trailing_fn = last_ident_in(callee);
    if trailing_fn == "with" {
        return classify_with_call_receiver(trimmed, deps, uri);
    }

    classify_bare_builder_call(trailing_fn, deps, uri)
}

/// Case A: `receiver.method { this }`. If `method` has an indexed
/// receiver-lambda type → `Resolved`. If `method` ∈ `RECEIVER_THIS_FNS`
/// (`run`, `apply`): resolve the receiver variable's type → `Resolved`; if
/// unresolvable → `Receiver`. Any other dot-call method (`forEach`, `map`,
/// …) means `this` is the enclosing class → `NotReceiver`.
fn classify_dot_call_receiver(
    callee: &str,
    dot_pos: usize,
    deps: &impl InferDeps,
    uri: &Url,
) -> ThisLambdaCtx {
    let receiver_expr = callee[..dot_pos].trim_end();
    let receiver_var = last_ident_in(receiver_expr);
    let method = callee[dot_pos + 1..].trim_start().ident_prefix();

    if !receiver_var.is_empty() && !method.is_empty() {
        // Indexed function with a receiver-lambda last param → always Resolved.
        if let Some(this_type) = fun_trailing_lambda_this_type(&method, deps, uri) {
            return ThisLambdaCtx::Resolved(this_type);
        }
        // Known stdlib scope functions (`run`, `apply`).
        if RECEIVER_THIS_FNS.contains(&method.as_str()) {
            if let Some(raw) = deps.find_var_type(receiver_var, uri) {
                let base = raw.ident_prefix();
                if !base.is_empty() {
                    return ThisLambdaCtx::Resolved(base);
                }
            }
            if receiver_var.starts_with_uppercase() {
                return ThisLambdaCtx::Resolved(receiver_var.to_owned());
            }
            // In a known scope-fn lambda but type not found.
            return ThisLambdaCtx::Receiver;
        }
    }
    // Other dot-call (forEach, map, …): `this` = enclosing class.
    ThisLambdaCtx::NotReceiver
}

/// Case B: `with(receiver) { this }`. Resolves the receiver's type from the
/// call's first argument → `Resolved`; falls back to `Receiver` when the
/// call is confirmed `with` but the receiver's type can't be determined.
fn classify_with_call_receiver(trimmed: &str, deps: &impl InferDeps, uri: &Url) -> ThisLambdaCtx {
    if let Some(recv_name) = extract_first_arg(trimmed) {
        if let Some(raw) = deps.find_var_type(recv_name, uri) {
            let base = raw.ident_prefix();
            if !base.is_empty() {
                return ThisLambdaCtx::Resolved(base);
            }
        }
        let base = recv_name.ident_prefix();
        if base.starts_with_uppercase() {
            return ThisLambdaCtx::Resolved(base);
        }
    }
    ThisLambdaCtx::Receiver
}

/// Case C: bare builder call `Foo { this }` — a plain (non-`receiver.method`,
/// non-`with`) call whose last parameter is a receiver-lambda. Covers Compose
/// builders (`Column`, `LazyColumn`, `Box`, …) and any DSL of the form
/// `fun Foo(content: Receiver.() -> Unit)`. Reuses the same signature-derived
/// receiver resolution as Case A (works for JAR functions, whose `detail`
/// carries the rendered `Receiver.() -> R` last param).
fn classify_bare_builder_call(
    trailing_fn: &str,
    deps: &impl InferDeps,
    uri: &Url,
) -> ThisLambdaCtx {
    if !trailing_fn.is_empty() {
        if let Some(this_type) = fun_trailing_lambda_this_type(trailing_fn, deps, uri) {
            return ThisLambdaCtx::Resolved(this_type);
        }
    }
    ThisLambdaCtx::NotReceiver
}

/// Classify the `this` receiver of a single `lambda_literal` CST node.
///
/// Resolves via the CST call node first: `call_fn_name` is robust to multi-line
/// argument lists (where the text before `{` is just `) `) and to named params (a
/// `Receiver.(Param) -> Unit` lambda is still a receiver lambda). Falls back to the
/// text-based [`classify_this_lambda_context`] for receiver-variable scope fns.
fn lambda_this_ctx(
    cur: tree_sitter::Node<'_>,
    doc: &crate::indexer::live_tree::LiveDoc,
    idx: &impl InferDeps,
    uri: &Url,
) -> ThisLambdaCtx {
    let call_expression = cur.enclosing_call_expression();
    // `call_fn_name` unwraps the `outer_call(inner_call(Foo, args), call_suffix{lambda})`
    // nesting that `Foo(args) { lambda }` produces, so the callee name is found whether or
    // not the call carries positional args alongside its trailing lambda.
    let call_function_name = call_expression.and_then(|call| call.call_fn_name(&doc.bytes));

    if call_function_name.as_deref() == Some("with") {
        return call_expression
            .and_then(|call| cst_with_receiver_ctx(call, &doc.bytes, idx, uri))
            .unwrap_or(ThisLambdaCtx::NotReceiver);
    }

    // `recv.apply { … }` / `recv.run { … }` — `this` is the receiver's type. Resolve it
    // from the call's CST receiver chain, which handles multi-line receivers and
    // constructor calls with their own trailing lambda (e.g.
    // `Foo(…) { … }.apply { member() }`) that the text path can't.
    let is_receiver_this_function = call_function_name
        .as_deref()
        .is_some_and(|function_name| RECEIVER_THIS_FNS.contains(&function_name));
    if is_receiver_this_function {
        if let Some(receiver_type) =
            call_expression.and_then(|call| resolve_receiver_type(&call, &doc.bytes, idx, uri))
        {
            let dotted_prefix = receiver_type.strip_nullable().dotted_ident_prefix();
            let base_name = dotted_prefix.trim_end_matches('.').last_segment();
            // Guard: only treat a resolved name as a type when it starts with an uppercase
            // letter. `resolve_receiver_type` may return a raw variable name (e.g. `unknown`)
            // when the variable has no type annotation in the index — that is NOT a type.
            // Falling through to `classify_this_lambda_context` handles that case correctly
            // by returning `ThisLambdaCtx::Receiver` for unresolvable receiver-this lambdas.
            if !base_name.is_empty() && base_name.starts_with_uppercase() {
                return ThisLambdaCtx::Resolved(base_name.to_owned());
            }
        }
    }

    // Lambda passed as a *named* argument `Foo(content = { … })`: resolve the lambda's
    // receiver from that parameter's type. Read the label off the enclosing
    // value_argument (robust against grammar leading tokens) and look the signature up
    // receiver-aware, so `obj.Foo(content = { … })` picks the overload on `obj`'s type
    // rather than an arbitrary same-named one.
    if let Some(call) = call_expression {
        let argument_label = cur
            .parent()
            .filter(|parent| parent.kind() == KIND_VALUE_ARG)
            .and_then(|value_argument| value_argument.named_arg_label(&doc.bytes));
        if let Some(label) = argument_label {
            if let Some(receiver_type) = receiver_aware_params(
                call,
                &doc.bytes,
                idx,
                uri,
                Some(&label),
                call_shape_of(call, &doc.bytes),
            )
            .and_then(|signature| find_named_param_type_in_sig(&signature, &label))
            .and_then(|parameter_type| lambda_type_receiver(&parameter_type))
            {
                return ThisLambdaCtx::Resolved(receiver_type);
            }
        }
    }

    if let Some(resolved_type) = call_function_name
        .as_deref()
        .and_then(|function_name| fun_trailing_lambda_this_type(function_name, idx, uri))
    {
        ThisLambdaCtx::Resolved(resolved_type)
    } else {
        match lambda_before_brace_context(cur, doc) {
            Some((before_brace, _)) => classify_this_lambda_context(&before_brace, idx, uri),
            None => ThisLambdaCtx::NotReceiver,
        }
    }
}
/// Lines to scan backward when searching for the enclosing lambda opener in
/// the test-only text scan of [`is_inside_receiver_lambda`].
#[cfg(test)]
const IT_SCAN_BACK_LINES: usize = 15;

/// Return `true` when the text-scan of `lines` around `pos` determines that
/// the cursor is inside a **receiver-`this` lambda** whose receiver type is
/// either resolved or simply not found — either way `this` refers to the
/// lambda receiver, NOT the enclosing class.
///
/// Used in `infer_lambda_param_type_at` to suppress the `enclosing_class_at`
/// fallback when `find_this_element_type` returned `None` only
/// because the receiver variable's type couldn't be resolved.
/// Used by tests only — production code uses [`cst_this_context`] via
/// [`crate::indexer::find_this_context`] which returns the richer
/// [`ThisContext`] enum and avoids a redundant second scan.
#[cfg(test)]
pub(crate) fn is_inside_receiver_lambda(
    lines: &[String],
    pos: CursorPos,
    idx: &crate::indexer::Indexer,
    uri: &Url,
) -> bool {
    if let Some(doc) = idx.live_doc(uri) {
        if let Some(mut cur) = cursor_node_at(&doc, pos) {
            while let Some(lambda) = cur.enclosing_lambda_literal() {
                if !lambda.has_lambda_named_params(&doc.bytes) {
                    if let Some((before_brace, _)) = lambda_before_brace_context(lambda, &doc) {
                        if !matches!(
                            classify_this_lambda_context(&before_brace, idx, uri),
                            ThisLambdaCtx::NotReceiver
                        ) {
                            return true;
                        }
                    }
                }
                let Some(parent) = lambda.parent() else {
                    break;
                };
                cur = parent;
            }
        }
    }

    let mut depth: i32 = 0;
    let scan_start = pos.line.saturating_sub(IT_SCAN_BACK_LINES);

    for ln in (scan_start..=pos.line).rev() {
        let line = match lines.get(ln) {
            Some(l) => l,
            None => continue,
        };
        let scan_slice: &str = if ln == pos.line {
            let byte_end = crate::indexer::live_tree::utf16_col_to_byte(line, pos.utf16_col);
            &line[..byte_end]
        } else {
            line.as_str()
        };

        for (bi, ch) in scan_slice.char_indices().rev() {
            match ch {
                '}' => depth += 1,
                '{' => {
                    depth -= 1;
                    if depth < 0 {
                        let before_brace = &scan_slice[..bi];
                        if before_brace.ends_with('$') {
                            depth = 0;
                            continue;
                        }
                        if has_named_params_not_it(scan_slice[bi + 1..].trim_start()) {
                            depth = 0;
                            continue;
                        }
                        return !matches!(
                            classify_this_lambda_context(before_brace, idx, uri),
                            ThisLambdaCtx::NotReceiver
                        );
                    }
                }
                _ => {}
            }
        }
    }
    false
}

pub(crate) fn cursor_node_at(
    doc: &crate::indexer::live_tree::LiveDoc,
    pos: CursorPos,
) -> Option<tree_sitter::Node<'_>> {
    use tree_sitter::Point;

    let source = std::str::from_utf8(&doc.bytes).ok()?;
    // If `pos.line` is beyond the end of the parsed content, return `None` rather
    // than clamping to an empty string and letting tree-sitter return the root node
    // (which would cause the CST path to silently return a wrong result instead of
    // falling through to the text-scan fallback).
    //
    // One position beyond `lines()` is NOT beyond the content: for `\n`-terminated
    // text the editor shows a final empty line (cursor at end-of-file — a normal
    // typing state) that `str::lines()` never yields. Node end positions are
    // exclusive in tree-sitter, so a point in that trailing gap (or at the exact
    // end of the last content line) lands on no token; resolve it ON the last
    // character of the last content line instead, whose node carries the cursor's
    // enclosing context (e.g. the ERROR node of a just-typed unclosed `{`).
    let (row, byte_col) = match source.lines().nth(pos.line) {
        Some(line_text) => {
            let byte_col = crate::indexer::live_tree::utf16_col_to_byte(line_text, pos.utf16_col)
                .min(line_text.len());
            (pos.line, byte_col)
        }
        None if pos.line == source.lines().count() && source.ends_with('\n') => {
            let last_row = pos.line.checked_sub(1)?;
            let line_text = source.lines().nth(last_row)?;
            // Byte offset of the last character's START — `len() - 1` would split
            // a multi-byte UTF-8 character and hand tree-sitter a mid-codepoint
            // point. Empty line ⇒ column 0.
            let last_char_start = line_text.char_indices().next_back().map_or(0, |(i, _)| i);
            (last_row, last_char_start)
        }
        None => return None,
    };
    let point = Point {
        row,
        column: byte_col,
    };
    crate::node_ext::descendant_for_point(doc.tree.root_node(), &doc.bytes, point)
}

/// If `lambda` is part of an enclosing call (trailing or named-argument —
/// `Foo(args) { … }` / `Foo(content = { … })`), that call_expression's start
/// byte. Delegates to [`NodeExt::enclosing_call_expression`], which is more
/// general than a fixed parent-chain shape check: it walks up regardless of
/// the exact intermediate nesting, bailing only if another `lambda_literal`
/// or the source root is hit first.
fn enclosing_call_expression_start(lambda: tree_sitter::Node<'_>) -> Option<usize> {
    lambda
        .enclosing_call_expression()
        .map(|call| call.start_byte())
}

pub(super) fn lambda_before_brace_context(
    lambda: tree_sitter::Node<'_>,
    doc: &crate::indexer::live_tree::LiveDoc,
) -> Option<(String, usize)> {
    let brace_byte = lambda.start_byte();
    let line_start = doc.bytes[..brace_byte]
        .iter()
        .rposition(|&b| b == b'\n')
        .map(|i| i + 1)
        .unwrap_or(0);
    // A multi-line call header (`Foo(\n  arg = value,\n) { … }`) puts the callee
    // several lines before the brace's own line — extend the text span back to
    // the enclosing call_expression's start when this is its trailing lambda, so
    // the callee-name extraction below (`classify_this_lambda_context` /
    // `lambda_label`) can still see it. `.min` only ever extends the span
    // earlier, never shrinks the existing single-line behavior.
    let text_start = match enclosing_call_expression_start(lambda) {
        Some(call_start) => call_start.min(line_start),
        None => line_start,
    };
    let before_brace = std::str::from_utf8(&doc.bytes[text_start..brace_byte])
        .ok()?
        .trim_end()
        .to_owned();
    Some((before_brace, lambda.start_position().row))
}

pub(super) fn cst_named_lambda_param_type(
    pos: CursorPos,
    param_name: &str,
    doc: &crate::indexer::live_tree::LiveDoc,
    idx: &Indexer,
    uri: &Url,
) -> Option<String> {
    let mut cur = cursor_node_at(doc, pos)?;
    while let Some(lambda) = cur.enclosing_lambda_literal() {
        if let Some(param_pos) = lambda.lambda_param_position(param_name, &doc.bytes) {
            return cst_lambda_param_type_at(&lambda, doc, idx, uri, param_pos);
        }
        let Some(parent) = lambda.parent() else {
            break;
        };
        cur = parent;
    }
    None
}

/// Resolve the type of the parameter at `param_pos` for a single
/// `lambda_literal` node.
///
/// Tries the full substitution path first (handles generic extension fns like
/// `forEachIndexed`, where the param type is a type parameter of the receiver),
/// then the structural call fallback (scope functions, non-generic, or
/// unresolvable chains).
pub(super) fn cst_lambda_param_type_at(
    lambda: &tree_sitter::Node<'_>,
    doc: &crate::indexer::live_tree::LiveDoc,
    deps: &impl InferDeps,
    uri: &Url,
    param_pos: usize,
) -> Option<String> {
    locate_and_extract(lambda, doc, deps, uri, param_pos)
        .and_then(|resolution| finalize_resolution(resolution, &doc.bytes, deps, uri))
        .or_else(|| cst_lambda_param_type_via_call(doc, lambda, deps, uri, param_pos))
}

/// Completion-scope facts for one enclosing lambda, produced by the CST
/// ancestor walk in [`cst_lambda_scopes`].
///
/// Field-compatible with the completion feature's `LambdaScope`; the feature
/// converts each entry without re-deriving anything.
#[derive(Debug)]
pub(crate) struct LambdaScopeInfo {
    /// Type of the implicit `it` parameter, when the enclosing call gives one.
    pub it_type: Option<String>,
    /// Named lambda parameters in declaration order: `(name, type)`.
    pub named_params: Vec<(String, String)>,
    /// Lambda label — the call name just before `{` (`forEach { }` → `forEach`),
    /// used to resolve `this@forEach` / `this@label` references.
    pub label: Option<String>,
}

/// Walk the CST ancestor chain from `start_node`, building a scope for every
/// enclosing `lambda_literal`. The result is ordered outermost-first,
/// innermost-last — the order the completion scope stack consumes.
///
/// This subsumes the old bounded backward brace-scan: ancestor walking finds
/// every enclosing lambda regardless of distance or intervening sibling
/// lambdas, and never mis-balances braces inside strings or comments.
pub(super) fn cst_lambda_scopes(
    start_node: tree_sitter::Node<'_>,
    doc: &crate::indexer::live_tree::LiveDoc,
    deps: &impl InferDeps,
    uri: &Url,
) -> Vec<LambdaScopeInfo> {
    let mut scopes = Vec::new();
    let mut cur = start_node;
    loop {
        if cur.kind() == KIND_LAMBDA_LIT {
            if let Some(scope) = lambda_scope_info(cur, doc, deps, uri) {
                scopes.push(scope);
            }
        }
        let Some(parent) = cur.parent() else { break };
        cur = parent;
    }
    scopes.reverse();
    scopes
}

/// Ancestor `lambda_literal` nodes from `start_node` outward (innermost first —
/// `start_node` itself first if it IS a `lambda_literal`), each classified via
/// [`lambda_this_ctx`]. The shared walk step behind [`all_this_receivers_at`]
/// (collects every `Resolved`) and [`cst_this_context`] (stops at the first
/// `Resolved`/`Receiver`) — previously two separate copies of the same
/// ancestor-walk-and-classify loop.
///
/// Always walks the full ancestor chain before either caller inspects the
/// result, trading `cst_this_context`'s previous early-exit for one shared
/// shape. Lambda nesting in real Kotlin code is shallow (rarely >3-4 levels),
/// so the extra `lambda_this_ctx` calls on ancestors past the first match are
/// cheap.
fn this_lambda_ancestor_ctxs(
    start_node: tree_sitter::Node<'_>,
    doc: &crate::indexer::live_tree::LiveDoc,
    deps: &impl InferDeps,
    uri: &Url,
) -> Vec<ThisLambdaCtx> {
    let mut contexts = Vec::new();
    let mut current_node = start_node;
    loop {
        if current_node.kind() == KIND_LAMBDA_LIT {
            contexts.push(lambda_this_ctx(current_node, doc, deps, uri));
        }
        let Some(parent) = current_node.parent() else {
            break;
        };
        current_node = parent;
    }
    contexts
}

/// Every enclosing lambda receiver type at `start_node`, innermost-first — the
/// order Kotlin actually resolves an implicit-receiver call in (nearest
/// receiver wins; an unresolvable or non-receiver lambda is simply skipped,
/// the walk continues outward). Used to check a bare call/type reference
/// against *all* candidate receivers, e.g. `item()` inside `with(x) { }`
/// nested in a `LazyColumn`-style builder belongs to the outer
/// `LazyListScope`, not `x`.
pub(crate) fn all_this_receivers_at(
    start_node: tree_sitter::Node<'_>,
    doc: &crate::indexer::live_tree::LiveDoc,
    deps: &impl InferDeps,
    uri: &Url,
) -> Vec<String> {
    this_lambda_ancestor_ctxs(start_node, doc, deps, uri)
        .into_iter()
        .filter_map(|context| match context {
            ThisLambdaCtx::Resolved(receiver_type) => Some(receiver_type),
            ThisLambdaCtx::Receiver | ThisLambdaCtx::NotReceiver => None,
        })
        .collect()
}

/// Build the completion scope for a single `lambda_literal`, or `None` when it
/// contributes neither an `it` type nor any usable named parameter.
fn lambda_scope_info(
    lambda: tree_sitter::Node<'_>,
    doc: &crate::indexer::live_tree::LiveDoc,
    deps: &impl InferDeps,
    uri: &Url,
) -> Option<LambdaScopeInfo> {
    let (before_brace, _row) = lambda_before_brace_context(lambda, doc)?;
    let named_params = lambda_named_param_types(lambda, doc, deps, uri);
    let it_type = cst_lambda_param_type_at(&lambda, doc, deps, uri, 0);
    if named_params.is_empty() && it_type.is_none() {
        return None;
    }
    // CST-based first (robust to multi-line call headers with named args before
    // the trailing lambda — same reasoning as lambda_this_ctx's call_fn_name
    // path); the text-based lambda_label is only a fallback for lambdas whose
    // enclosing call_expression can't be found this way.
    let label = lambda
        .enclosing_call_expression()
        .and_then(|call| call.call_fn_name(&doc.bytes))
        .or_else(|| lambda_label(&before_brace));
    Some(LambdaScopeInfo {
        it_type,
        named_params,
        label,
    })
}

/// Type every collectable named parameter of `lambda` against its declared
/// position in the lambda's parameter list.
fn lambda_named_param_types(
    lambda: tree_sitter::Node<'_>,
    doc: &crate::indexer::live_tree::LiveDoc,
    deps: &impl InferDeps,
    uri: &Url,
) -> Vec<(String, String)> {
    let mut named = Vec::new();
    for (position, name) in lambda
        .lambda_param_names(&doc.bytes)
        .into_iter()
        .enumerate()
    {
        if !is_collectable_named_param(&name, &named) {
            continue;
        }
        let param_type =
            cst_lambda_param_type_at(&lambda, doc, deps, uri, position).unwrap_or_default();
        named.push((name, param_type));
    }
    named
}

/// A lambda parameter contributes to the completion scope only when it is a
/// real user-named binding: non-empty, not the implicit `it`, not the `_`
/// discard, lowercase-led (types never lead a param name), and not already
/// collected for this lambda.
fn is_collectable_named_param(name: &str, collected: &[(String, String)]) -> bool {
    !name.is_empty()
        && name != "it"
        && name != "_"
        && name.starts_with_lowercase()
        && !collected.iter().any(|(existing, _)| existing == name)
}

/// The lambda label: the trailing identifier of the call that opens the lambda
/// (`items.forEach {` → `forEach`), used to resolve `this@label`.
fn lambda_label(before_brace: &str) -> Option<String> {
    let callee = strip_trailing_call_args(before_brace)
        .replace("?.", ".")
        .trim()
        .to_owned();
    let label = last_ident_in(&callee);
    (!label.is_empty()).then(|| label.to_owned())
}

fn cst_with_receiver_ctx(
    call_expr: tree_sitter::Node<'_>,
    bytes: &[u8],
    deps: &impl InferDeps,
    uri: &Url,
) -> Option<ThisLambdaCtx> {
    let recv_name = call_expr.first_value_argument_text(bytes)?;
    if let Some(raw) = deps.find_var_type(&recv_name, uri) {
        let base = raw.ident_prefix();
        if !base.is_empty() {
            return Some(ThisLambdaCtx::Resolved(base));
        }
    }
    let base = recv_name.ident_prefix();
    if base.starts_with_uppercase() {
        Some(ThisLambdaCtx::Resolved(base))
    } else {
        Some(ThisLambdaCtx::Receiver)
    }
}

/// Walk ancestors from `start_node` and return a [`ThisContext`] that
/// distinguishes resolved types, unresolvable receiver lambdas, and
/// "not inside any receiver lambda" — without requiring a second scan.
///
/// This is the CST fast-path for [`find_this_context`] in `it_this`.
pub(super) fn cst_this_context(
    start_node: tree_sitter::Node<'_>,
    doc: &crate::indexer::live_tree::LiveDoc,
    idx: &impl InferDeps,
    uri: &Url,
) -> ThisContext {
    for context in this_lambda_ancestor_ctxs(start_node, doc, idx, uri) {
        match context {
            ThisLambdaCtx::Resolved(receiver_type) => return ThisContext::Resolved(receiver_type),
            ThisLambdaCtx::Receiver => return ThisContext::InsideReceiver,
            ThisLambdaCtx::NotReceiver => {}
        }
    }
    ThisContext::NotFound
}

/// Walk ancestors from `start_node` looking for the nearest `lambda_literal`
/// without named params, then resolve the implicit `it` element type for it.
///
/// The resolution engine behind `find_it_element_type`, which runs it
/// against the tree picked by `it_resolution_doc_at` (live, transient, or
/// brace-repaired). `this` resolution is handled separately by [`cst_this_context`].
pub(super) fn cst_it_element_type(
    start_node: tree_sitter::Node<'_>,
    doc: &crate::indexer::live_tree::LiveDoc,
    idx: &Indexer,
    uri: &Url,
) -> Option<String> {
    let mut cur = start_node;
    loop {
        if cur.kind() == KIND_LAMBDA_LIT && !cur.has_lambda_named_params(&doc.bytes) {
            if let Some(resolved) = cst_lambda_param_type_at(&cur, doc, idx, uri, 0) {
                return Some(resolved);
            }
        }
        cur = cur.parent()?;
    }
}

/// Stage 1 — LOCATE + EXTRACT.
///
/// Given a `lambda_literal` node, walks parent nodes to find the enclosing
/// call_expression, looks up the function signature, extracts the lambda
/// parameter type at `param_pos`, and classifies it as concrete or generic.
///
/// Classification happens once here so that `finalize_resolution` never needs
/// to call `is_generic_param` or `is_declared_type_param` independently.
fn locate_and_extract<'tree>(
    lambda: &tree_sitter::Node<'tree>,
    doc: &crate::indexer::live_tree::LiveDoc,
    deps: &impl InferDeps,
    uri: &Url,
    param_pos: usize,
) -> Option<LambdaParamResolution<'tree>> {
    let bytes = &doc.bytes;

    let (call_expr, raw_param_type) = find_enclosing_call_and_param(lambda, bytes, deps, uri)?;
    let extracted = lambda_type_nth_input(&raw_param_type, param_pos)?;
    let fn_name = call_expr.call_fn_name(bytes)?;
    // Attempt to resolve the call-site receiver type now, in stage 1, so stage 2
    // can make a typed decision about whether substitution is meaningful.
    let receiver_type = resolve_receiver_type(&call_expr, bytes, deps, uri);
    let receiver_call = receiver_type
        .as_deref()
        .map(|receiver_type| super::deps::ReceiverCall {
            receiver_type,
            shape: call_shape_of(call_expr, bytes),
        });
    let callable = deps
        .find_fun_callable_info(&fn_name, receiver_call, uri)
        .or_else(|| member_callable_declaring(&extracted, receiver_call, &fn_name, deps, uri));
    let kind = classify_extracted_type(&extracted, &callable);

    Some(LambdaParamResolution {
        extracted_type: extracted,
        kind,
        callable,
        call_expr,
        receiver_type,
    })
}

/// The generics of the receiver's own member `fn_name` when it declares
/// `type_parameter` itself (`object Helper { fun <T> map(items: List<T>, ...) }`):
/// a member has no extension metadata, but the arguments can still bind its
/// own type parameters. A class type parameter is the receiver's to supply.
fn member_callable_declaring(
    type_parameter: &str,
    receiver_call: Option<super::deps::ReceiverCall<'_>>,
    fn_name: &str,
    deps: &impl InferDeps,
    uri: &Url,
) -> Option<CallableInfo> {
    let member = deps.find_member_type_params(fn_name, receiver_call?, uri)?;
    let declares_it = member
        .function
        .iter()
        .any(|declared| declared == type_parameter);
    declares_it.then(|| CallableInfo {
        type_params: member.function,
        extension_receiver_type: String::new(),
    })
}

/// Resolve the call-site receiver type from a call expression's callee.
///
/// Returns `None` when the chain can't resolve to a real type (e.g. the
/// receiver is a function parameter not in `type_annotations`).
fn resolve_receiver_type(
    call_expr: &tree_sitter::Node<'_>,
    bytes: &[u8],
    deps: &impl InferDeps,
    uri: &Url,
) -> Option<String> {
    let callee = call_expr.child(0)?;
    let (receiver_type, _method) = resolve_callee_chain(callee, bytes, deps, uri)?;
    Some(receiver_type)
}

/// Classify an extracted type string as concrete or generic.
///
/// Uses the callable's explicit `type_params` when available; falls back to
/// the shape heuristic (`is_generic_param`) when the callable was not found.
fn classify_extracted_type(extracted: &str, callable: &Option<CallableInfo>) -> ExtractedTypeKind {
    match callable {
        Some(ci) if is_declared_type_param(extracted, &ci.type_params) => {
            ExtractedTypeKind::GenericParam(GenericParamSource::DeclaredInCallable)
        }
        Some(_) => ExtractedTypeKind::Concrete,
        None if is_generic_param(extracted) => {
            ExtractedTypeKind::GenericParam(GenericParamSource::ShapeHeuristic)
        }
        None => ExtractedTypeKind::Concrete,
    }
}

/// Stage 2 — QUALIFY + RETURN.
///
/// Takes the typed `LambdaParamResolution` from stage 1:
///  - `Concrete` types are returned directly.
///  - `GenericParam` types are substituted via receiver resolution.
///    On substitution failure, behaviour depends on the source:
///    - `DeclaredInCallable`: return the extracted type (it IS the concrete type).
///    - `ShapeHeuristic`: return `None` (fall through to text path).
fn finalize_resolution<'tree>(
    resolution: LambdaParamResolution<'tree>,
    bytes: &[u8],
    deps: &impl InferDeps,
    uri: &Url,
) -> Option<String> {
    let LambdaParamResolution {
        extracted_type,
        kind,
        callable,
        call_expr,
        receiver_type,
    } = resolution;

    match kind {
        ExtractedTypeKind::Concrete => Some(extracted_type),
        ExtractedTypeKind::GenericParam(source) => {
            let callable = callable?;
            // An unresolved receiver is only a name, not a type to substitute from.
            let from_receiver = receiver_type.and_then(|receiver_type| {
                substitute_from_receiver(&extracted_type, source, &callable, &receiver_type)
            });
            from_receiver.or_else(|| {
                type_parameter_bound_by_arguments(
                    &extracted_type,
                    &callable.type_params,
                    call_expr,
                    bytes,
                    deps,
                    uri,
                )
            })
        }
    }
}

/// The concrete type a function's own type parameter `extracted` takes at
/// `call_expr`, bound by the value arguments: each declared parameter that
/// mentions a type parameter (`data: StatefulModel<T>`) is unified with its
/// argument's written type (`StatefulModel<Content>` binds `T` to
/// `Content`). The answer must name a type `uri` can see, since it is looked
/// up there; otherwise, and when no argument binds it, unknown.
fn type_parameter_bound_by_arguments(
    extracted: &str,
    type_params: &[String],
    call_expr: tree_sitter::Node<'_>,
    bytes: &[u8],
    deps: &impl InferDeps,
    uri: &Url,
) -> Option<String> {
    let signature = receiver_aware_params(
        call_expr,
        bytes,
        deps,
        uri,
        None,
        call_shape_of(call_expr, bytes),
    )?;
    let arguments = call_expr.find_value_arguments()?;
    let mut bindings: Vec<(String, Url)> = Vec::new();
    for argument in arguments.children_of_kind(KIND_VALUE_ARG) {
        let declared = match argument.named_arg_label(bytes) {
            Some(label) => find_named_param_type_in_sig(&signature, &label),
            None => nth_fun_param_type_str(&signature, argument.value_arg_position()),
        };
        let Some(declared) = declared else {
            continue;
        };
        let constrains_the_parameter =
            mentions_identifier(&declared, extracted) && !is_function_type(&declared);
        if !constrains_the_parameter {
            continue;
        }
        let mut cursor = argument.walk();
        let expression = argument.named_children(&mut cursor).last()?;
        let (written, written_in) =
            super::expr_type::infer_expr_type_as_written(expression, bytes, deps, uri)?;
        if !same_type_constructors(&declared, &written, type_params) {
            return None;
        }
        let substitution = build_ext_fn_type_subst(&declared, &written, type_params);
        if !substitution_reproduces(&declared, &written, &substitution) {
            // One parameter bound to two different types by this argument.
            return None;
        }
        let concrete = substitution
            .get(extracted)
            .filter(|concrete| concrete.as_str() != extracted)?;
        bindings.push((concrete.clone(), written_in));
    }
    let (bound, written_in) = bindings.first()?.clone();
    // Unrelated argument types would need a common supertype, and the same
    // spelling in two packages is two types.
    let typed = |type_text: &str, scope: &Url| {
        let scope = TypeScope {
            file: scope,
            type_parameters: &[],
        };
        let parsed = ResolvedType::from_declaration_text(type_text, &scope);
        super::expr_type::identified(&parsed, deps)
    };
    let first = typed(&bound, &written_in);
    let arguments_agree = bindings.iter().all(|(concrete, binding_scope)| {
        let candidate = typed(concrete, binding_scope);
        first.same_type(&candidate) == TypeEquality::Same
            && first.is_nullable() == candidate.is_nullable()
    });
    // The name is looked up from `uri`, so it must name the argument's own class there.
    let in_caller = typed(&bound, uri);
    let names_the_same_type = matches!(in_caller.head(), TypeHead::Class { .. })
        && first.same_type(&in_caller) == TypeEquality::Same;
    (arguments_agree && names_the_same_type).then_some(bound)
}

/// Whether substituting `substitution` into `declared` gives back `written`:
/// a type parameter that occurs twice (`Pair<T, T>`) and met two different
/// types (`Pair<Apple, Banana>`) keeps only one of them in the map.
fn substitution_reproduces(
    declared: &str,
    written: &str,
    substitution: &std::collections::HashMap<String, String>,
) -> bool {
    let comparable = |type_text: &str| {
        type_text
            .chars()
            .filter(|char| !char.is_whitespace())
            .collect::<String>()
            .strip_nullable()
            .to_owned()
    };
    let applied = crate::indexer::apply_type_subst(declared, substitution);
    comparable(&applied) == comparable(written)
}

/// Resolve a generic lambda parameter type to a concrete type via the
/// callable's extension receiver.
///
/// `receiver_type` is pre-resolved by `locate_and_extract` — this function
/// will never see a raw name masquerading as a type.
fn substitute_from_receiver(
    extracted: &str,
    source: GenericParamSource,
    info: &CallableInfo,
    receiver_type: &str,
) -> Option<String> {
    if info.extension_receiver_type.is_empty() {
        return match source {
            // No extension receiver and no type params → the extracted name IS concrete
            GenericParamSource::DeclaredInCallable if !is_generic_param(extracted) => {
                Some(extracted.to_owned())
            }
            _ => None,
        };
    }

    let subst = build_ext_fn_type_subst(
        &info.extension_receiver_type,
        receiver_type,
        &info.type_params,
    );

    if subst.is_empty() {
        return match source {
            GenericParamSource::DeclaredInCallable if !is_generic_param(extracted) => {
                Some(extracted.to_owned())
            }
            _ => None,
        };
    }

    let resolved = subst.get(extracted)?.clone();
    // If substitution didn't actually resolve the generic (T→T), fall through
    if resolved == extracted {
        return None;
    }
    Some(resolved)
}

/// Walk parent nodes from a lambda to find the enclosing call_expression and
/// the raw parameter type string for the lambda's position.
///
/// Reuses the parent-walking logic from `cst_lambda_call_param_type` (handles
/// VALUE_ARG, CALL_SUFFIX, nested LAMBDA_LIT boundaries).
fn find_enclosing_call_and_param<'a>(
    lambda: &tree_sitter::Node<'a>,
    bytes: &[u8],
    deps: &impl InferDeps,
    uri: &Url,
) -> Option<(tree_sitter::Node<'a>, String)> {
    let mut cur = *lambda;
    loop {
        let parent = cur.parent()?;
        let kind = parent.kind();
        log::trace!(
            "find_enclosing_call_and_param: parent kind={kind} at {:?}",
            parent.start_position()
        );
        if kind == KIND_VALUE_ARG {
            let call_expr = parent.enclosing_call_expression()?;
            let named_arg_label = parent.named_arg_label(bytes);
            let shape = call_shape_of(call_expr, bytes);
            let sig = receiver_aware_params(
                call_expr,
                bytes,
                deps,
                uri,
                named_arg_label.as_deref(),
                shape,
            )?;
            let param_type = if let Some(label) = named_arg_label {
                find_named_param_type_in_sig(&sig, &label)?
            } else {
                nth_fun_param_type_str(&sig, parent.value_arg_position())?.to_owned()
            };
            return Some((call_expr, param_type));
        }
        if kind == KIND_CALL_SUFFIX {
            let call_expr = lambda.enclosing_call_expression()?;
            log::trace!(
                "find_enclosing_call_and_param: call_suffix, call_expr fn={:?}",
                call_expr.call_fn_name(bytes)
            );
            let shape = call_shape_of(call_expr, bytes);
            let sig = receiver_aware_params(call_expr, bytes, deps, uri, None, shape)?;
            log::trace!("find_enclosing_call_and_param: sig={sig}");
            let last_type = last_fun_param_type_str(&sig)?;
            return Some((call_expr, last_type.to_owned()));
        }
        if kind == KIND_LAMBDA_LIT {
            return None;
        }
        cur = parent;
    }
}

/// CST structural fallback for lambda params: given a `lambda_literal` node,
/// walk up the call tree to find the enclosing function call and the lambda's
/// parameter type, then pick the requested lambda input position.
pub(super) fn cst_lambda_param_type_via_call(
    doc: &crate::indexer::live_tree::LiveDoc,
    lambda: &tree_sitter::Node<'_>,
    deps: &impl InferDeps,
    uri: &Url,
    param_pos: usize,
) -> Option<String> {
    match cst_lambda_call_param_type(doc, lambda, deps, uri) {
        Some(param_type) => {
            let extracted = lambda_type_nth_input(&param_type, param_pos)?;
            if is_generic_param(&extracted) {
                // Generic param (T/R/E) — resolve via forward chain walk.
                return cst_forward_resolve_receiver_type(lambda, &doc.bytes, deps, uri);
            }
            // Check longer generic param names (e.g. EffectType, StateType) against
            // the function's declared type params.
            if let Some(call_expr) = lambda.enclosing_call_expression() {
                if let Some(fn_name) = call_expr.call_fn_name(&doc.bytes) {
                    let before = cst_before_open_text(call_expr, doc);
                    if let Some(concrete) =
                        try_substitute_ext_fn_type_param(&extracted, &fn_name, &before, deps, uri)
                    {
                        return Some(concrete);
                    }
                }
            }
            Some(extracted)
        }
        None => {
            // Function not indexed — forward chain walk resolves the collection
            // element type (receiver's generic arg). This is only valid for the
            // last lambda parameter (e.g. `item` in `forEachIndexed { index, item -> }`).
            // For earlier positions (e.g. `index`) the receiver's element type
            // belongs to the last parameter, not this one, so short-circuit to
            // `None` rather than resolving the forward chain and returning
            // the element type for the wrong parameter.
            let param_count = lambda.lambda_param_names(&doc.bytes).len();
            if param_pos + 1 >= param_count {
                cst_forward_resolve_receiver_type(lambda, &doc.bytes, deps, uri)
            } else {
                None
            }
        }
    }
}

fn cst_lambda_call_param_type(
    doc: &crate::indexer::live_tree::LiveDoc,
    lambda: &tree_sitter::Node<'_>,
    deps: &impl InferDeps,
    uri: &Url,
) -> Option<String> {
    let bytes = &doc.bytes;
    let mut cur = *lambda;

    loop {
        let parent = cur.parent()?;
        let kind = parent.kind();
        if kind == KIND_VALUE_ARG {
            let call_expr = parent.enclosing_call_expression()?;
            let named_arg_label = parent.named_arg_label(bytes);
            let sig = receiver_aware_params(
                call_expr,
                bytes,
                deps,
                uri,
                named_arg_label.as_deref(),
                call_shape_of(call_expr, bytes),
            )?;
            return if let Some(label) = named_arg_label {
                find_named_param_type_in_sig(&sig, &label)
            } else {
                nth_fun_param_type_str(&sig, parent.value_arg_position())
            };
        }
        if kind == KIND_CALL_SUFFIX {
            let call_expr = lambda.enclosing_call_expression()?;
            let sig = receiver_aware_params(
                call_expr,
                bytes,
                deps,
                uri,
                None,
                call_shape_of(call_expr, bytes),
            )?;
            let last_type = last_fun_param_type_str(&sig)?;
            return Some(last_type.to_owned());
        }
        if kind == KIND_LAMBDA_LIT {
            return None;
        }
        cur = parent;
    }
}

/// Extract the text before the opening `(` of a call expression from the CST.
/// Used to provide the `before_open` argument for `try_substitute_ext_fn_type_param`.
pub(super) fn cst_before_open_text(
    call_expr: tree_sitter::Node<'_>,
    doc: &crate::indexer::live_tree::LiveDoc,
) -> String {
    // The callee is the first child of the call expression (before call_suffix).
    let Some(callee) = call_expr.child(0) else {
        return String::new();
    };
    let start = callee.start_byte();
    let end = callee.end_byte();
    std::str::from_utf8(&doc.bytes[start..end])
        .unwrap_or("")
        .to_owned()
}

// ─── Generic extension function type substitution ────────────────────────────

/// Return the receiver type of `fn_name`'s trailing lambda parameter, but only
/// when that parameter is a **receiver lambda** `T.() -> R` (`this`-style DSLs);
/// regular `(T) -> R` lambdas yield `None`.
pub(super) fn fun_trailing_lambda_this_type(
    fn_name: &str,
    deps: &impl InferDeps,
    uri: &Url,
) -> Option<String> {
    let sig = deps.find_fun_params_text(fn_name, uri)?;
    let last_type = last_fun_param_type_str(&sig)?;
    lambda_type_receiver(&last_type)
}

/// Resolve function params with receiver awareness: if the call has a dot-receiver
/// (e.g. `factory.create(...)`), resolve the receiver's type and look up the
/// method on that type.  Falls back to global name-based lookup.
pub(super) fn resolve_call_params(
    fn_name: &str,
    receiver_type: Option<&str>,
    deps: &impl InferDeps,
    uri: &Url,
    shape: super::deps::CallShape,
) -> Option<String> {
    if let Some(raw_type) = receiver_type {
        let dotted = raw_type.dotted_ident_prefix();
        if !dotted.is_empty() {
            if let Some(params) = deps.find_method_params_text(&dotted, fn_name, uri, shape) {
                return Some(params);
            }
        }
    }
    deps.find_fun_params_text(fn_name, uri)
}

/// Compute a call expression's argument shape (see [`CallShape`]) for overload
/// disambiguation — the parenthesized argument count plus whether a trailing
/// lambda follows.
pub(crate) fn call_shape_of(
    call_expr: tree_sitter::Node<'_>,
    bytes: &[u8],
) -> super::deps::CallShape {
    let arg_count = call_expr
        .find_value_arguments()
        .map(|va| crate::node_ext::count_provided_args(Some(&va), bytes))
        .unwrap_or(0);
    let trailing_lambda = crate::node_ext::has_trailing_lambda(&call_expr);
    super::deps::CallShape {
        arg_count,
        trailing_lambda,
    }
}

/// Signature lookup for a lambda's enclosing call, aware of two qualifier kinds:
/// a VALUE receiver (`factory.create(...)` — resolve the variable's type and look
/// the method up on it) and a TYPE qualifier (`Outer.Nested(...)` — scope the
/// lookup to the file defining `Outer`, so a same-named nested class from an
/// unrelated file can't win the global by-name search).
fn receiver_aware_params(
    call_expr: tree_sitter::Node<'_>,
    bytes: &[u8],
    deps: &impl InferDeps,
    uri: &Url,
    named_arg_label: Option<&str>,
    shape: super::deps::CallShape,
) -> Option<String> {
    let (fn_name, qualifier) = call_expr.call_fn_and_qualifier(bytes)?;
    let recv_type = qualifier
        .as_deref()
        .and_then(|v| deps.find_var_type(v, uri));
    if recv_type.is_none() {
        if let Some(outer) = qualifier.as_deref().filter(|q| is_type_qualifier(q)) {
            match deps.find_outer_scoped_fun_params(outer, &fn_name, uri) {
                OuterScopedParams::Candidates(candidates) => {
                    if let Some(signature) =
                        pick_outer_scoped_signature(candidates, named_arg_label)
                    {
                        return Some(signature);
                    }
                }
                OuterScopedParams::ForbidGlobalFallback => return None,
            }
        }
    }
    // A receiver expression (`a.b.split(' ').joinToString { }`) is no variable:
    // type it from the chain, so the overload is picked by receiver rather
    // than by name.
    let is_expression_receiver = qualifier
        .as_deref()
        .is_some_and(|qualifier| !is_type_qualifier(qualifier));
    let recv_type = match recv_type {
        None if is_expression_receiver => resolve_receiver_type(&call_expr, bytes, deps, uri),
        known => known,
    };
    resolve_call_params(&fn_name, recv_type.as_deref(), deps, uri, shape)
}

/// `Outer` / `Outer.Nested` — a dotted identifier starting with an uppercase
/// letter names a type or object, never a local variable (variables were already
/// tried via `find_var_type`).  Call chains (`Regex("x")`) and other receiver
/// expressions are not type qualifiers.
fn is_type_qualifier(qualifier: &str) -> bool {
    qualifier.starts_with_uppercase()
        && qualifier
            .chars()
            .all(|c| c.is_alphanumeric() || c == '_' || c == '.')
}

/// Pick the outer-scoped signature that declares `named_arg_label` (the outer
/// file may contain several same-named nested classes); without a label
/// (positional/trailing lambda) the first candidate wins.
fn pick_outer_scoped_signature(
    candidates: Vec<String>,
    named_arg_label: Option<&str>,
) -> Option<String> {
    match named_arg_label {
        Some(label) => candidates
            .into_iter()
            .find(|signature| find_named_param_type_in_sig(signature, label).is_some()),
        None => candidates.into_iter().next(),
    }
}
