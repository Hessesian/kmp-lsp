//! Infer the Kotlin type of a CST expression node.
//!
//! Handles the cases that are knowable without a compiler:
//!
//! | Node kind                 | Inferred type          |
//! |---------------------------|------------------------|
//! | `integer_literal`         | `Int`                  |
//! | `long_literal`            | `Long`                 |
//! | `real_literal`            | `Float` or `Double`    |
//! | `string_literal`          | `String`               |
//! | `boolean_literal`         | `Boolean`              |
//! | `null`                    | `Nothing?`             |
//! | `character_literal`       | `Char`                 |
//! | `call_expression`         | return type from index |
//! | `check_expression`        | `Boolean`              |
//! | `comparison_expression`   | `Boolean`              |
//! | `disjunction_expression`  | `Boolean`              |
//! | `conjunction_expression`  | `Boolean`              |
//! | `prefix_expression`       | the operand's operator |
//! | `if_expression`           | type when both branches agree |
//! | range and arithmetic      | the left operand's operator |
//! | `as_expression` (`as`/`as?`) | the cast's own target type |
//! | `simple_identifier`       | variable type from index |
//! | `type_identifier`         | variable type from index |
//! | `navigation_expression`   | field/method return type from index |
//! | `this_expression`         | contextual lambda-receiver type |
//!
//! Simple identifiers, navigation expressions (e.g. `list.size`), and `this`
//! are now resolved through the `InferDeps` seam. `when` expressions and other
//! compound forms are not resolved — callers receive `None` and can omit the
//! type annotation.

use tower_lsp::lsp_types::Url;
use tree_sitter::Node;

use crate::node_ext::NodeExt;
use crate::queries::{
    KIND_ADDITIVE_EXPR, KIND_AS_EXPR, KIND_BOOLEAN_LITERAL, KIND_CALL_EXPR, KIND_CHARACTER_LITERAL,
    KIND_CHECK_EXPR, KIND_COMPARISON_EXPR, KIND_CONJUNCTION_EXPR, KIND_CONTROL_STRUCTURE_BODY,
    KIND_DISJUNCTION_EXPR, KIND_ELSE, KIND_ELVIS_EXPR, KIND_IF_EXPR, KIND_INTEGER_LITERAL,
    KIND_JUMP_EXPR, KIND_KW_SAFE_CALL, KIND_LONG_LITERAL, KIND_MULTILINE_STRING_LITERAL,
    KIND_MULTIPLICATIVE_EXPR, KIND_NAV_EXPR, KIND_NAV_SUFFIX, KIND_NULL_LITERAL,
    KIND_PARENTHESIZED_EXPR, KIND_PREFIX_EXPR, KIND_RANGE_EXPR, KIND_REAL_LITERAL,
    KIND_SIMPLE_IDENT, KIND_STRING_LITERAL, KIND_THIS_EXPR, KIND_TYPE_IDENT, KIND_VALUE_ARG,
};
use crate::StrExt as _;

use super::chain::{
    resolve_field_type_on, resolve_method_return_type_on, trailing_lambda_last_expression,
};
use super::cst_symbol::{local_binding_at, local_binding_of, DestructuredValue, LocalBinding};
use super::deps::{CallArgument, CallShape, InferDeps, MemberCall, MemberReturn, ReceiverCall};
use super::lambda::LAMBDA_RESULT_FNS;
use super::type_subst::build_ext_fn_type_subst;
use crate::detail_text::ReturnNullability;
use crate::kotlin_type::{ClassIdentity, ResolvedType, TypeEquality, TypeHead, TypeScope};

// ─── public API ───────────────────────────────────────────────────────────────

/// Infer the type of `node`. `None` when it cannot be determined without
/// compiler type-resolution. The answer's written-in file is the anchor a
/// lookup of its NAME must be resolved against — `uri` itself when the type has
/// no better origin (a literal, an unannotated local).
pub(crate) fn infer_expr_type_resolved(
    node: Node<'_>,
    bytes: &[u8],
    deps: &impl InferDeps,
    uri: &Url,
) -> Option<ResolvedType> {
    infer_expr_type_at_depth(node, bytes, deps, uri, 0)
        .filter(|resolved| !matches!(resolved.head(), TypeHead::Unknown))
}

/// [`infer_expr_type_resolved`] as text (e.g. `"Int"`).
pub(crate) fn infer_expr_type(
    node: Node<'_>,
    bytes: &[u8],
    deps: &impl InferDeps,
    uri: &Url,
) -> Option<String> {
    infer_expr_type_resolved(node, bytes, deps, uri).map(|resolved| resolved.to_string())
}

/// [`infer_expr_type`] together with the file the answer was written in.
pub(crate) fn infer_expr_type_with_origin(
    node: Node<'_>,
    bytes: &[u8],
    deps: &impl InferDeps,
    uri: &Url,
) -> Option<(String, Url)> {
    infer_expr_type_resolved(node, bytes, deps, uri).map(|resolved| with_origin(&resolved, uri))
}

fn with_origin(resolved: &ResolvedType, uri: &Url) -> (String, Url) {
    (resolved.to_string(), resolved.declaring_uri_or(uri).clone())
}

/// Lowers declaration text where it enters this engine.
fn lower(type_text: &str, written_in: &Url) -> ResolvedType {
    let scope = TypeScope {
        file: written_in,
        type_parameters: &[],
    };
    ResolvedType::from_declaration_text(type_text, &scope)
}

fn lower_with_origin((type_text, written_in): (String, Url)) -> ResolvedType {
    lower(&type_text, &written_in)
}

/// Depth-guarded implementation of [`infer_expr_type`].
///
/// `infer_expr_type` and its helpers (`infer_navigation_expr_type`,
/// `infer_if_expr_type`, `infer_range_expr_type`, `infer_arithmetic_expr_type`,
/// `infer_parenthesized_expr_type`) form a hand-rolled recursive descent over
/// the expression tree — the same pattern `MAX_CST_DESCENT_DEPTH` was
/// introduced for elsewhere (`indexer::infer::chain::collect_nav_segments`,
/// `indexer::cst_folding`, the `features::*_diagnostics` walkers). This one
/// was missed by that sweep: a pathologically long `a.b.c.d…` navigation
/// chain, `((((…))))` parenthesization, or `1+1+1+…` arithmetic chain — all
/// syntactically valid, no malformed input required — recurses one frame per
/// segment with no cap, reachable from `inlay_hints` and
/// `infer_variable_type_from_cst` (the CST fallback `InferDeps::find_var_type`
/// uses). Bail out (not error) past the cap, same trade-off every other
/// capped walker makes.
///
/// Returns the inferred type together with the `Url` that should anchor
/// reachability for a member access on that type — the receiver's own
/// declaring file when known (currently only `infer_navigation_expr_type`'s
/// field case produces one), `uri` unchanged otherwise.
fn infer_expr_type_at_depth(
    node: Node<'_>,
    bytes: &[u8],
    deps: &impl InferDeps,
    uri: &Url,
    depth: usize,
) -> Option<ResolvedType> {
    if depth >= crate::util::MAX_CST_DESCENT_DEPTH {
        crate::util::report_cst_depth_exceeded!("infer_expr_type_at_depth", node);
        return None;
    }
    // I1: a literal's or a comparison's type is fixed by the language.
    let intrinsic = |name: &str| ResolvedType::intrinsic(name, uri);
    match node.kind() {
        KIND_INTEGER_LITERAL => Some(intrinsic("Int")),
        KIND_LONG_LITERAL => Some(intrinsic("Long")),
        KIND_REAL_LITERAL => infer_real_literal(node, bytes).map(intrinsic),
        KIND_STRING_LITERAL | KIND_MULTILINE_STRING_LITERAL => Some(intrinsic("String")),
        KIND_BOOLEAN_LITERAL => Some(intrinsic("Boolean")),
        KIND_NULL_LITERAL => Some(intrinsic("Nothing").nullable()),
        KIND_CHARACTER_LITERAL => Some(intrinsic("Char")),
        k if k == KIND_SIMPLE_IDENT || k == KIND_TYPE_IDENT => {
            infer_ident_type(node, bytes, deps, uri, depth)
        }
        k if k == KIND_THIS_EXPR => infer_this_expr_type(node, bytes, deps, uri),
        k if k == KIND_NAV_EXPR => infer_navigation_expr_type(node, bytes, deps, uri, depth),
        k if k == KIND_CALL_EXPR => infer_call_expr_type(node, bytes, deps, uri),
        k if k == KIND_CHECK_EXPR
            || k == KIND_COMPARISON_EXPR
            || k == KIND_DISJUNCTION_EXPR
            || k == KIND_CONJUNCTION_EXPR =>
        {
            Some(intrinsic("Boolean"))
        }
        k if k == KIND_PREFIX_EXPR => infer_prefix_expr_type(node, bytes, deps, uri, depth),
        k if k == KIND_AS_EXPR => infer_as_expr_type(node, bytes, uri),
        k if k == KIND_IF_EXPR => infer_if_expr_type(node, bytes, deps, uri, depth),
        k if k == KIND_RANGE_EXPR || k == KIND_ADDITIVE_EXPR || k == KIND_MULTIPLICATIVE_EXPR => {
            infer_binary_operator_type(node, bytes, deps, uri, depth)
        }
        k if k == KIND_PARENTHESIZED_EXPR => {
            infer_parenthesized_expr_type(node, bytes, deps, uri, depth)
        }
        KIND_ELVIS_EXPR => infer_elvis_type(node, bytes, deps, uri, depth, TypeTextForm::BareName),
        _ => None,
    }
}

/// `left ?: right` is the non-null type of `left` when `right` cannot
/// complete normally (`Nothing`) or has exactly that type, type arguments
/// included. Otherwise it is their common supertype, which this engine does
/// not compute. `form` is how `left`'s type is reported: as an expression
/// (the same form `infer_expr_type` gives `left` alone) or as a local's type.
fn infer_elvis_type(
    node: Node<'_>,
    bytes: &[u8],
    deps: &impl InferDeps,
    uri: &Url,
    depth: usize,
    form: TypeTextForm,
) -> Option<ResolvedType> {
    infer_elvis_forms(node, bytes, deps, uri, depth)?.in_form(form)
}

/// A type in both forms an expression reports it, from one inference (I7).
struct BothForms {
    as_written: ResolvedType,
    /// `None` when the bare name has no head to report (a function type).
    bare_name: Option<ResolvedType>,
}

impl BothForms {
    fn in_form(self, form: TypeTextForm) -> Option<ResolvedType> {
        match form {
            TypeTextForm::AsWritten => Some(self.as_written),
            TypeTextForm::BareName => self.bare_name,
        }
    }

    fn with_nullability(self, is_nullable: bool) -> BothForms {
        let apply = |resolved: ResolvedType| {
            if is_nullable {
                resolved.nullable()
            } else {
                resolved.without_null()
            }
        };
        BothForms {
            as_written: apply(self.as_written),
            bare_name: self.bare_name.map(apply),
        }
    }
}

/// [`infer_elvis_type`] in both forms, each operand inferred once.
fn infer_elvis_forms(
    node: Node<'_>,
    bytes: &[u8],
    deps: &impl InferDeps,
    uri: &Url,
    depth: usize,
) -> Option<BothForms> {
    let mut cursor = node.walk();
    let mut operands = node.named_children(&mut cursor);
    let left = operands.next()?;
    let right = operands.last()?;
    let left_forms = infer_both_forms(left, bytes, deps, uri, depth + 1)?;
    let non_null_left = left_forms.as_written.without_null();
    let is_nullable = if is_nothing_typed(right, bytes, deps, uri) {
        false
    } else if reports_its_nullability(right, bytes, deps, uri, depth + 1) {
        let right_type = infer_initializer_type(right, bytes, deps, uri, depth + 1)?;
        joined(&non_null_left, &right_type, deps)?.is_nullable()
    } else {
        return None;
    };
    Some(left_forms.with_nullability(is_nullable))
}

/// `expression`'s type as written and as an expression reports it.
fn infer_both_forms(
    expression: Node<'_>,
    bytes: &[u8],
    deps: &impl InferDeps,
    uri: &Url,
    depth: usize,
) -> Option<BothForms> {
    if depth >= crate::util::MAX_CST_DESCENT_DEPTH {
        crate::util::report_cst_depth_exceeded!("infer_both_forms", expression);
        return None;
    }
    match expression.kind() {
        KIND_SIMPLE_IDENT => {
            let typed = infer_ident_typed(expression, bytes, deps, uri, depth)?;
            Some(BothForms {
                bare_name: typed.clone().in_form(TypeTextForm::BareName),
                as_written: typed.in_form(TypeTextForm::AsWritten)?,
            })
        }
        KIND_ELVIS_EXPR => infer_elvis_forms(expression, bytes, deps, uri, depth),
        KIND_PARENTHESIZED_EXPR => {
            infer_both_forms(expression.named_child(0)?, bytes, deps, uri, depth + 1)
        }
        _ => {
            let resolved = infer_expr_type_at_depth(expression, bytes, deps, uri, depth)?;
            Some(BothForms {
                as_written: resolved.clone(),
                bare_name: Some(resolved),
            })
        }
    }
}

/// The one type both sides have, `None` when they are not the same class.
fn joined(
    left: &ResolvedType,
    right: &ResolvedType,
    deps: &impl InferDeps,
) -> Option<ResolvedType> {
    let joined = identified(left, deps).join(&identified(right, deps));
    (!matches!(joined.head(), TypeHead::Unknown)).then_some(joined)
}

/// `resolved` with its class names looked up, ready to be compared.
pub(super) fn identified(resolved: &ResolvedType, deps: &impl InferDeps) -> ResolvedType {
    resolved.identified(&|written, scope| deps.class_identity(written, scope))
}

/// Whether the type `infer_initializer_type` gives `expression` says if it
/// can be null: a binding reads as written (`Apple?`), literals and
/// constructor calls are never null, and a plain function call is as
/// nullable as its declared return type. Other calls and member accesses read
/// as a bare name that dropped its declared `?`, so they cannot establish
/// agreement.
fn reports_its_nullability(
    expression: Node<'_>,
    bytes: &[u8],
    deps: &impl InferDeps,
    uri: &Url,
    depth: usize,
) -> bool {
    if depth >= crate::util::MAX_CST_DESCENT_DEPTH {
        crate::util::report_cst_depth_exceeded!("reports_its_nullability", expression);
        return false;
    }
    match expression.kind() {
        KIND_SIMPLE_IDENT => binding_reports_its_nullability(expression, bytes, deps, uri, depth),
        KIND_ELVIS_EXPR | KIND_PARENTHESIZED_EXPR => true,
        KIND_INTEGER_LITERAL
        | KIND_LONG_LITERAL
        | KIND_REAL_LITERAL
        | KIND_STRING_LITERAL
        | KIND_MULTILINE_STRING_LITERAL
        | KIND_BOOLEAN_LITERAL
        | KIND_CHARACTER_LITERAL => true,
        KIND_CALL_EXPR => {
            let is_plain_call = expression
                .named_child(0)
                .is_some_and(|callee| callee.kind() == KIND_SIMPLE_IDENT);
            let Some(callee) = expression.call_fn_name(bytes).filter(|_| is_plain_call) else {
                return false;
            };
            let is_constructor =
                callee.starts_with_uppercase() && deps.has_type_definition(&callee);
            is_constructor
                || deps.find_fun_return_nullability(&callee, uri) == ReturnNullability::NonNull
        }
        _ => false,
    }
}

/// Whether the type `infer_initializer_type` gives the identifier `use_site`
/// says if it can be null. Only a binding that writes its type down, or is
/// initialized from an expression that itself reports its nullability, does:
/// `val fallback = nullableCall()` infers a bare `Apple`. Members and
/// delegated locals are not read, so they cannot establish agreement.
fn binding_reports_its_nullability(
    use_site: Node<'_>,
    bytes: &[u8],
    deps: &impl InferDeps,
    uri: &Url,
    depth: usize,
) -> bool {
    match local_binding_at(use_site, bytes) {
        LocalBinding::Annotated { .. } | LocalBinding::Narrowed { .. } => true,
        LocalBinding::Initialized { initializer } => {
            reports_its_nullability(initializer, bytes, deps, uri, depth + 1)
        }
        LocalBinding::Delegated { .. }
        | LocalBinding::Iterated { .. }
        | LocalBinding::Destructured { .. }
        | LocalBinding::Untyped
        | LocalBinding::NotLocal => false,
    }
}

/// `return`/`throw`/`break`/`continue`, or a call to the stdlib's
/// `error(..)` / `TODO(..)` — not a reachable function of that name that
/// returns a value.
fn is_nothing_typed(expression: Node<'_>, bytes: &[u8], deps: &impl InferDeps, uri: &Url) -> bool {
    if expression.kind() == KIND_JUMP_EXPR {
        return true;
    }
    let is_call = expression.kind() == KIND_CALL_EXPR;
    let callee = expression
        .named_child(0)
        .filter(|callee| callee.kind() == KIND_SIMPLE_IDENT)
        .and_then(|callee| callee.utf8_text(bytes).ok());
    let Some(callee @ ("error" | "TODO")) = callee.filter(|_| is_call) else {
        return false;
    };
    let is_local_callable = !matches!(
        local_binding_of(callee, expression, bytes),
        LocalBinding::NotLocal
    );
    if is_local_callable {
        return false;
    }
    match deps.find_fun_return_type_reachable(callee, uri) {
        None => true,
        Some(return_type) => {
            return_type == "Nothing"
                && deps.find_fun_return_nullability(callee, uri) == ReturnNullability::NonNull
        }
    }
}

// ─── private helpers ──────────────────────────────────────────────────────────

/// `3.14f` / `3.14F` → `Float`; `3.14` → `Double`.
fn infer_real_literal(node: Node<'_>, bytes: &[u8]) -> Option<&'static str> {
    let text = node.utf8_text(bytes).ok()?;
    if text.ends_with('f') || text.ends_with('F') {
        Some("Float")
    } else {
        Some("Double")
    }
}

/// Resolve the type of a `call_expression` node: a local of function type
/// invoked by name returns its function type's return; any other call goes
/// through the chain resolution path used by hover and semantic tokens.
fn infer_call_expr_type(
    node: Node<'_>,
    bytes: &[u8],
    deps: &impl InferDeps,
    uri: &Url,
) -> Option<ResolvedType> {
    if let Some(returns) = invoked_function_value_return(node, bytes, deps, uri) {
        return Some(returns);
    }
    super::chain::resolve_call_expr_type_with_origin(node, bytes, deps, uri).map(lower_with_origin)
}

/// The return of `name(..)` when `name` is a local whose type is a function
/// type, such as a `make: (A, B) -> Panel` parameter.
fn invoked_function_value_return(
    call: Node<'_>,
    bytes: &[u8],
    deps: &impl InferDeps,
    uri: &Url,
) -> Option<ResolvedType> {
    let callee = call.first_child_of_kind(KIND_SIMPLE_IDENT)?;
    let name = callee.utf8_text(bytes).ok()?;
    let BindingType::Typed(binding) = infer_local_type_at(name, callee, bytes, deps, uri) else {
        return None;
    };
    binding
        .function()
        .map(|function| function.returns().clone())
}

/// Resolve the type of a `simple_identifier` or `type_identifier`.
///
/// Adapted from `semantic_tokens::resolve::identifier_type`.
/// Consults contextual lambda-param inference first (handles `it` / `this` /
/// named lambda params), then falls back to the declared-variable type.
/// As a last resort, a bare uppercase identifier that names a known type
/// (class, interface, enum, object, companion) resolves to itself — this
/// covers companion-object access like `Foo.CONSTANT` where `Foo` is the
/// receiver identifier.
fn infer_ident_type(
    node: Node<'_>,
    bytes: &[u8],
    deps: &impl InferDeps,
    uri: &Url,
    depth: usize,
) -> Option<ResolvedType> {
    infer_ident_type_in_form(node, bytes, deps, uri, depth, TypeTextForm::BareName)
}

/// How a type read from a declaration is reported.
#[derive(Clone, Copy)]
enum TypeTextForm {
    /// As an expression's type: an identifier's declared type as its bare
    /// name (`"List"` for `List<Apple>?`), which the expression-type
    /// consumers look a receiver's type up by.
    BareName,
    /// The text as written, for a local's binding type.
    AsWritten,
}

fn infer_ident_type_in_form(
    node: Node<'_>,
    bytes: &[u8],
    deps: &impl InferDeps,
    uri: &Url,
    depth: usize,
    form: TypeTextForm,
) -> Option<ResolvedType> {
    infer_ident_typed(node, bytes, deps, uri, depth)?.in_form(form)
}

/// Where an identifier's type comes from, which decides how it is reported.
#[derive(Clone)]
enum IdentType {
    /// A declaration's type: an expression reports its bare name.
    Declared(ResolvedType),
    /// A lambda parameter's contextual type, or a class name standing for
    /// itself: reported as is in either form.
    Fixed(ResolvedType),
}

impl IdentType {
    fn in_form(self, form: TypeTextForm) -> Option<ResolvedType> {
        match (self, form) {
            (IdentType::Declared(declared), TypeTextForm::BareName) => declared.bare(),
            (IdentType::Declared(resolved), TypeTextForm::AsWritten)
            | (IdentType::Fixed(resolved), _) => Some(resolved),
        }
    }
}

fn infer_ident_typed(
    node: Node<'_>,
    bytes: &[u8],
    deps: &impl InferDeps,
    uri: &Url,
    depth: usize,
) -> Option<IdentType> {
    let name = node.utf8_text_owned(bytes)?;
    let start = node.start_position();
    let col = crate::text_utils::ts_byte_col_to_utf16(bytes, &[], start.row, start.column);
    let binding = local_binding_at(node, bytes);
    let binding_states_its_own_type = matches!(
        binding,
        LocalBinding::Annotated { .. }
            | LocalBinding::Initialized { .. }
            | LocalBinding::Narrowed { .. }
            | LocalBinding::Delegated { .. }
            | LocalBinding::Iterated { .. }
            | LocalBinding::Destructured { .. }
    );
    if !binding_states_its_own_type {
        if let Some(inferred) = deps.find_contextual_type(&name, uri, start.row, col) {
            return Some(IdentType::Fixed(lower(&inferred, uri)));
        }
    }
    let declared = match infer_binding_type(binding, bytes, deps, uri, depth) {
        BindingType::Typed(resolved) => Some(resolved),
        BindingType::LocalUnknown => return None,
        BindingType::NotLocal => deps
            .find_var_type(&name, uri)
            .map(|type_text| lower(&type_text, uri)),
    };
    if let Some(declared) = declared {
        return Some(IdentType::Declared(declared));
    }
    if name.starts_with_uppercase() && deps.has_type_definition(&name) {
        // I1: a class name used as a value, resolved where it is written.
        return Some(IdentType::Fixed(ResolvedType::named(&name, uri)));
    }
    None
}

/// What the declaration binding a name at one point says about its type.
pub(crate) enum BindingType {
    /// The binding's type as written or inferred, with its `?` and type
    /// arguments.
    Typed(ResolvedType),
    /// A local binds the name here, but its type is not written down (a
    /// lambda parameter, `for` variable, destructuring) or is an initializer
    /// this engine cannot type. A by-name lookup would find some *other*
    /// declaration of the name.
    LocalUnknown,
    /// No enclosing local scope binds the name: a member, top-level
    /// declaration, import, or inherited symbol, which a by-name lookup finds.
    NotLocal,
}

/// The type of the local `name` in scope at `point` — read from the
/// declaration that binds it *there*, not from the first declaration of that
/// name anywhere in the file.
pub(crate) fn infer_local_type_at(
    name: &str,
    point: Node<'_>,
    bytes: &[u8],
    deps: &impl InferDeps,
    uri: &Url,
) -> BindingType {
    infer_binding_type(local_binding_of(name, point, bytes), bytes, deps, uri, 0)
}

/// The type a [`LocalBinding`] states, for [`infer_ident_type`] and
/// [`infer_local_type_at`].
fn infer_binding_type(
    binding: LocalBinding<'_>,
    bytes: &[u8],
    deps: &impl InferDeps,
    uri: &Url,
    depth: usize,
) -> BindingType {
    let typed = match binding {
        LocalBinding::Annotated {
            declared_type: written_type,
        }
        | LocalBinding::Narrowed {
            narrowed_type: written_type,
        } => {
            let scope = TypeScope {
                file: uri,
                type_parameters: &[],
            };
            Some(ResolvedType::from_syntax(written_type, bytes, &scope))
        }
        LocalBinding::Initialized { initializer } => {
            infer_initializer_type(initializer, bytes, deps, uri, depth + 1)
        }
        LocalBinding::Delegated { delegate } => {
            infer_delegated_value_type(delegate, bytes, deps, uri, depth + 1)
        }
        LocalBinding::Iterated { iterable } => {
            infer_iterated_element_type(iterable, bytes, deps, uri, depth + 1)
        }
        LocalBinding::Destructured { whole, component } => {
            let whole_type = match whole {
                DestructuredValue::Initializer(initializer) => {
                    infer_initializer_type(initializer, bytes, deps, uri, depth + 1)
                }
                DestructuredValue::ElementOf(iterable) => {
                    infer_iterated_element_type(iterable, bytes, deps, uri, depth + 1)
                }
            };
            whole_type
                .and_then(|whole_type| destructured_component_type(&whole_type, component, deps))
        }
        LocalBinding::Untyped => None,
        LocalBinding::NotLocal => return BindingType::NotLocal,
    };
    match typed.filter(|resolved| !matches!(resolved.head(), TypeHead::Unknown)) {
        Some(resolved) => BindingType::Typed(resolved),
        None => BindingType::LocalUnknown,
    }
}

/// The type of one element of `iterable`, as a `for` loop reads it.
fn infer_iterated_element_type(
    iterable: Node<'_>,
    bytes: &[u8],
    deps: &impl InferDeps,
    uri: &Url,
    depth: usize,
) -> Option<ResolvedType> {
    let iterable_type = infer_initializer_type(iterable, bytes, deps, uri, depth)?;
    iterated_element_type(&iterable_type, deps)
}

/// The type of the `component`-th (0-based) `componentN()` of `whole_type`,
/// for the types whose components are their type arguments: `Pair`,
/// `Triple` and `Map.Entry`. Unknown for anything else, including data
/// classes (their components are primary-constructor properties, which
/// this engine does not read).
fn destructured_component_type(
    whole_type: &ResolvedType,
    component: usize,
    deps: &impl InferDeps,
) -> Option<ResolvedType> {
    let holder = class_of(whole_type, deps)?;
    let arity = match holder.parts() {
        ("kotlin", "Pair") | ("kotlin.collections", "Map.Entry" | "MutableMap.MutableEntry") => 2,
        ("kotlin", "Triple") => 3,
        _ => return None,
    };
    if whole_type.arguments().len() != arity {
        return None;
    }
    whole_type.read_argument(component)
}

/// The element a `for` loop reads from an iterable of type `iterable_type`:
/// a range's or primitive array's scalar, a map's `Map.Entry<K, V>`, or a
/// collection's type argument. Unknown for anything else.
fn iterated_element_type(
    iterable_type: &ResolvedType,
    deps: &impl InferDeps,
) -> Option<ResolvedType> {
    let holder = class_of(iterable_type, deps);
    let written_in = iterable_type.written_in()?;
    if let Some(scalar) = holder.as_ref().and_then(iterated_scalar) {
        // I1: iterating a built-in range or array fixes the element's class.
        return Some(ResolvedType::intrinsic(scalar, written_in));
    }
    if holder.as_ref().is_some_and(is_map_class) {
        // I1, I3: a map iterates as the built-in entry of its own arguments.
        let arguments = iterable_type.arguments().to_vec();
        return (!arguments.is_empty())
            .then(|| ResolvedType::intrinsic("Map.Entry", written_in).with_arguments(arguments));
    }
    // shortcut: a collection is still recognised by its spelling, not its
    // class; upgrade when supertypes are walked by identity.
    let holder_name = iterable_type.bare()?.to_string();
    if !crate::detail_text::is_collection_constructor(&holder_name) {
        return None;
    }
    // The loop variable keeps the argument as written, qualification and `?`
    // included, without an `out` projection.
    let element = iterable_type.read_argument(0)?;
    let names_a_type =
        element.function().is_some() || element.type_path().last_segment().starts_with_uppercase();
    names_a_type.then_some(element)
}

/// The scalar a built-in range or primitive array holds.
fn iterated_scalar(holder: &ClassIdentity) -> Option<&'static str> {
    match holder.parts() {
        ("kotlin.ranges", "IntRange" | "IntProgression") | ("kotlin", "IntArray") => Some("Int"),
        ("kotlin.ranges", "LongRange" | "LongProgression") | ("kotlin", "LongArray") => {
            Some("Long")
        }
        ("kotlin.ranges", "CharRange" | "CharProgression") | ("kotlin", "CharArray") => {
            Some("Char")
        }
        ("kotlin", "BooleanArray") => Some("Boolean"),
        ("kotlin", "ByteArray") => Some("Byte"),
        ("kotlin", "ShortArray") => Some("Short"),
        ("kotlin", "FloatArray") => Some("Float"),
        ("kotlin", "DoubleArray") => Some("Double"),
        _ => None,
    }
}

fn is_map_class(holder: &ClassIdentity) -> bool {
    matches!(
        holder.parts(),
        (
            "kotlin.collections",
            "Map" | "MutableMap" | "HashMap" | "LinkedHashMap"
        ) | (
            "kotlinx.collections.immutable",
            "ImmutableMap" | "PersistentMap"
        )
    )
}

/// How a `by <delegate>` expression determines the value its local reads as.
enum DelegateShape<'tree> {
    /// `lazy { .. }`: the lambda's value.
    LazyLambda { result: Node<'tree> },
    /// `remember { .. }`: the lambda's value is the real delegate.
    RememberedDelegate { delegate: Node<'tree> },
    /// `mutableStateOf(x)`: a state holding `x`.
    MutableStateOf { initial_value: Node<'tree> },
    /// Anything else: whatever its type's `getValue` operator returns.
    GetValueOperator,
}

/// The delegate shape `delegate` has, when its callee really is the stdlib /
/// Compose function its name suggests. A user-defined `lazy` or
/// `mutableStateOf` (or a member of that name) is an ordinary delegate whose
/// own `getValue` decides the value type.
fn delegate_shape<'tree>(
    delegate: Node<'tree>,
    bytes: &[u8],
    deps: &impl InferDeps,
    uri: &Url,
) -> DelegateShape<'tree> {
    let is_plain_call = delegate.kind() == KIND_CALL_EXPR
        && delegate
            .named_child(0)
            .is_some_and(|callee| callee.kind() == KIND_SIMPLE_IDENT);
    if !is_plain_call {
        return DelegateShape::GetValueOperator;
    }
    let callee = delegate.call_fn_name(bytes);
    let lambda_result = trailing_lambda_last_expression(delegate);
    let declares_other_return = |callee: &str, expected: &str| {
        deps.find_fun_return_type_reachable(callee, uri)
            .and_then(|declared| declared.bare_type_name())
            .is_some_and(|declared| declared.last_segment() != expected)
    };
    match (callee.as_deref(), lambda_result) {
        (Some("lazy"), Some(result)) if !declares_other_return("lazy", "Lazy") => {
            DelegateShape::LazyLambda { result }
        }
        (Some(callee), Some(delegate))
            if LAMBDA_RESULT_FNS.contains(&callee)
                && returns_its_lambda_result(callee, deps, uri) =>
        {
            DelegateShape::RememberedDelegate { delegate }
        }
        (Some("mutableStateOf"), _) if !declares_other_return("mutableStateOf", "MutableState") => {
            match state_value_argument(delegate, bytes) {
                Some(initial_value) => DelegateShape::MutableStateOf { initial_value },
                None => DelegateShape::GetValueOperator,
            }
        }
        _ => DelegateShape::GetValueOperator,
    }
}

/// Whether the reachable `callee` returns its lambda's result: its declared
/// return type is one of its own type parameters (`fun <T> remember(..): T`),
/// or no declaration is reachable to say otherwise.
fn returns_its_lambda_result(callee: &str, deps: &impl InferDeps, uri: &Url) -> bool {
    let Some(declared) = deps.find_fun_return_type_reachable(callee, uri) else {
        return true;
    };
    let type_params = deps
        .find_fun_callable_info(callee, None, uri)
        .map(|info| info.type_params)
        .unwrap_or_default();
    type_params.contains(&declared)
}

/// The expression of `mutableStateOf`'s `value` parameter: the argument named
/// `value`, else the first argument written without a name.
fn state_value_argument<'tree>(call: Node<'tree>, bytes: &[u8]) -> Option<Node<'tree>> {
    let arguments = call.find_value_arguments()?;
    let value_arguments = arguments.children_of_kind(KIND_VALUE_ARG);
    let value_argument = value_arguments
        .iter()
        .find(|argument| argument.named_arg_label(bytes).as_deref() == Some("value"))
        .or_else(|| {
            value_arguments
                .iter()
                .find(|argument| argument.named_arg_label(bytes).is_none())
        })?;
    let mut argument_cursor = value_argument.walk();
    let expression = value_argument.named_children(&mut argument_cursor).last();
    expression
}

/// `lazy<Any> { .. }` / `mutableStateOf<Any>(..)`: the one type argument
/// written at the call.
fn explicit_value_type(call: Node<'_>, bytes: &[u8]) -> Option<String> {
    let mut type_arguments = call.call_site_type_arg_strings(bytes)?;
    if type_arguments.len() != 1 {
        return None;
    }
    type_arguments.pop()
}

/// The type a `by <delegate>` local reads as. A type that does not resolve
/// from the file it was written in (an unsubstituted type parameter, say)
/// is unknown rather than a name some unrelated class happens to share.
fn infer_delegated_value_type(
    delegate: Node<'_>,
    bytes: &[u8],
    deps: &impl InferDeps,
    uri: &Url,
    depth: usize,
) -> Option<ResolvedType> {
    if depth >= crate::util::MAX_CST_DESCENT_DEPTH {
        crate::util::report_cst_depth_exceeded!("infer_delegated_value_type", delegate);
        return None;
    }
    let shape = delegate_shape(delegate, bytes, deps, uri);
    let holds_a_value = matches!(
        shape,
        DelegateShape::LazyLambda { .. } | DelegateShape::MutableStateOf { .. }
    );
    if holds_a_value {
        if let Some(explicit) = explicit_value_type(delegate, bytes) {
            // Written at the call site, so resolved there; unresolved (a type
            // parameter of the enclosing function, say) is unknown.
            let explicit = lower(&explicit, uri);
            return is_class(&identified(&explicit, deps)).then_some(explicit);
        }
    }
    match shape {
        DelegateShape::LazyLambda { result } => {
            infer_initializer_type(result, bytes, deps, uri, depth + 1)
        }
        DelegateShape::RememberedDelegate { delegate } => {
            infer_delegated_value_type(delegate, bytes, deps, uri, depth + 1)
        }
        DelegateShape::MutableStateOf { initial_value } => {
            infer_initializer_type(initial_value, bytes, deps, uri, depth + 1)
        }
        DelegateShape::GetValueOperator => {
            infer_get_value_type(delegate, bytes, deps, uri, depth + 1)
        }
    }
}

/// The return type of the delegate type's own `getValue` operator (a member,
/// or an extension such as Compose's `State<T>.getValue`), its type
/// arguments substituted.
///
/// A non-generic delegate substitutes nothing, so the type stays written
/// where the getter wrote it. A generic one's value is usually a type
/// argument, and substitution is still text: the argument's own file is lost.
/// Its name must then name a class in the caller's file, which is where it is
/// looked up, and not a different one where the getter wrote it.
fn infer_get_value_type(
    delegate: Node<'_>,
    bytes: &[u8],
    deps: &impl InferDeps,
    uri: &Url,
    depth: usize,
) -> Option<ResolvedType> {
    let delegate_type = infer_initializer_type(delegate, bytes, deps, uri, depth)?;
    let holder = delegate_type.bare()?.to_string();
    let (delegate_text, delegate_uri) = with_origin(&delegate_type, uri);
    let value_type = member_get_value_type(&holder, &delegate_text, deps, &delegate_uri)
        .or_else(|| extension_get_value_type(&holder, &delegate_text, deps, uri))?;
    let substitutes_nothing = delegate_type.arguments().is_empty();
    if substitutes_nothing {
        return is_class(&identified(&value_type, deps)).then_some(value_type);
    }
    // shortcut: a substituted value is text, so it is lowered in both files
    // and must agree; upgrade when substitution keeps each part's scope (S3).
    let (value_text, written_in) = with_origin(&value_type, uri);
    let in_caller = identified(&lower(&value_text, uri), deps);
    let from_getter = identified(&lower(&value_text, &written_in), deps);
    let agrees = from_getter.same_type(&in_caller) != TypeEquality::Different;
    (is_class(&in_caller) && agrees).then(|| lower(&value_text, uri))
}

fn is_class(resolved: &ResolvedType) -> bool {
    matches!(resolved.head(), TypeHead::Class { .. })
}

/// The `getValue` member of the delegate type, with the `?` its declaration
/// states. A member whose nullability the lookup cannot read is unknown: a
/// bare name there could be a nullable value passing as a non-null one.
fn member_get_value_type(
    holder: &str,
    delegate_type: &str,
    deps: &impl InferDeps,
    delegate_uri: &Url,
) -> Option<ResolvedType> {
    let (value_type, written_in) =
        resolve_method_return_type_on(holder, delegate_type, "getValue", None, deps, delegate_uri)
            .declared()?;
    let nullability =
        deps.find_method_return_nullability_for_type(holder, "getValue", delegate_uri);
    let value_type = lower(&value_type, &written_in);
    match nullability {
        ReturnNullability::NonNull => Some(value_type),
        ReturnNullability::Nullable => Some(value_type.nullable()),
        ReturnNullability::Unknown => None,
    }
}

/// `getValue(thisRef, property)`: what a `by` delegate is asked for.
const GET_VALUE_ARGUMENT_COUNT: usize = 2;

/// The `getValue` extension operator reachable from `uri`, when its receiver
/// is the delegate's own type: its return type with the extension's type
/// parameters (if any) bound from `delegate_type`, both read from the one
/// declaration the delegate type selects. The type is written in the
/// declaration's file — or, where a type parameter stands for it, taken to be
/// written in `uri`, since a type argument's own file is not tracked.
fn extension_get_value_type(
    holder: &str,
    delegate_type: &str,
    deps: &impl InferDeps,
    uri: &Url,
) -> Option<ResolvedType> {
    let get_value_call = ReceiverCall {
        receiver_type: delegate_type,
        shape: CallShape {
            arg_count: GET_VALUE_ARGUMENT_COUNT,
            trailing_lambda: false,
        },
    };
    let extension = deps.find_extension_callable("getValue", get_value_call, uri)?;
    let extension_receiver = extension
        .generics
        .extension_receiver_type
        .bare_type_name()?;
    if extension_receiver.last_segment() != holder.last_segment() {
        return None;
    }
    let substitution = build_ext_fn_type_subst(
        &extension.generics.extension_receiver_type,
        delegate_type,
        &extension.generics.type_params,
    );
    let head_is_substituted = extension
        .return_type
        .bare_type_name()
        .is_some_and(|head| substitution.contains_key(&head));
    let written_in = if head_is_substituted {
        uri.clone()
    } else {
        extension.declared_in
    };
    let value_type = crate::indexer::apply_type_subst(&extension.return_type, &substitution);
    let value_type = lower(&value_type, &written_in);
    Some(match extension.return_nullability {
        ReturnNullability::Nullable => value_type.nullable(),
        ReturnNullability::NonNull | ReturnNullability::Unknown => value_type,
    })
}

/// The type of `expression` as written, type arguments and `?` kept — what a
/// generic parameter is unified against (`StatefulModel<Content>` binds the
/// `T` of `data: StatefulModel<T>`).
pub(super) fn infer_expr_type_as_written(
    expression: Node<'_>,
    bytes: &[u8],
    deps: &impl InferDeps,
    uri: &Url,
) -> Option<ResolvedType> {
    infer_initializer_type(expression, bytes, deps, uri, 0)
}

/// The type of a local's initializer, keeping `?` and type arguments where
/// the initializer names another binding (`val copy = items`).
fn infer_initializer_type(
    initializer: Node<'_>,
    bytes: &[u8],
    deps: &impl InferDeps,
    uri: &Url,
    depth: usize,
) -> Option<ResolvedType> {
    if depth >= crate::util::MAX_CST_DESCENT_DEPTH {
        crate::util::report_cst_depth_exceeded!("infer_initializer_type", initializer);
        return None;
    }
    match initializer.kind() {
        KIND_SIMPLE_IDENT => infer_ident_type_in_form(
            initializer,
            bytes,
            deps,
            uri,
            depth,
            TypeTextForm::AsWritten,
        ),
        KIND_ELVIS_EXPR => infer_elvis_type(
            initializer,
            bytes,
            deps,
            uri,
            depth,
            TypeTextForm::AsWritten,
        ),
        KIND_PARENTHESIZED_EXPR => {
            let inner = initializer.named_child(0)?;
            infer_initializer_type(inner, bytes, deps, uri, depth + 1)
        }
        _ => infer_expr_type_at_depth(initializer, bytes, deps, uri, depth),
    }
}

/// Resolve the type of a `this_expression`.
///
/// Adapted from the `KIND_THIS_EXPR` arm of `semantic_tokens::resolve::expression_type`.
/// Delegates to contextual lambda-receiver inference at the node's position.
fn infer_this_expr_type(
    node: Node<'_>,
    bytes: &[u8],
    deps: &impl InferDeps,
    uri: &Url,
) -> Option<ResolvedType> {
    // A labelled `this@Outer` names an outer receiver, not the innermost one.
    let is_unlabelled = node.utf8_text(bytes) == Ok("this");
    if !is_unlabelled {
        return None;
    }
    let start = node.start_position();
    let col = crate::text_utils::ts_byte_col_to_utf16(bytes, &[], start.row, start.column);
    deps.find_contextual_type("this", uri, start.row, col)
        .map(|type_text| lower(&type_text, uri))
}

/// Resolve the type of a `navigation_expression` node (e.g. `obj.field`).
///
/// Adapted from `semantic_tokens::resolve::navigation_expression_type`.
/// Recursively resolves the receiver through `infer_expr_type`, re-anchoring
/// reachability on the receiver's own declaring file (not the outermost
/// caller's) so a multi-segment chain like `a.b.c` resolves `.c` through
/// `a.b`'s file, not `a`'s — see `find_field_type`'s own doc comment.
fn infer_navigation_expr_type(
    node: Node<'_>,
    bytes: &[u8],
    deps: &impl InferDeps,
    uri: &Url,
    depth: usize,
) -> Option<ResolvedType> {
    let member_type = infer_member_access_type(node, bytes, deps, uri, depth)?;
    let reads_through_safe_call = node
        .first_child_of_kind(KIND_NAV_SUFFIX)
        .and_then(|suffix| suffix.child(0))
        .is_some_and(|operator| operator.kind() == KIND_KW_SAFE_CALL);
    if reads_through_safe_call {
        return Some(member_type.nullable());
    }
    Some(member_type)
}

/// The declared type of the member a `navigation_expression` reads or calls.
fn infer_member_access_type(
    node: Node<'_>,
    bytes: &[u8],
    deps: &impl InferDeps,
    uri: &Url,
    depth: usize,
) -> Option<ResolvedType> {
    let receiver = nav_receiver_node(node)?;
    let member = nav_member_ident(node)?.utf8_text_owned(bytes)?;
    // As written: a receiver's type arguments substitute the member's type
    // (`store.currentState` on `Store<State>` is `State`).
    let receiver = infer_initializer_type(receiver, bytes, deps, uri, depth + 1)?;
    let (receiver_type, receiver_uri) = with_origin(&receiver, uri);

    // The type's own (possibly nested/qualified) name: no type arguments, no `?`.
    let lookup_name = receiver_type.dotted_ident_prefix();

    if nav_is_call_callee(node) {
        // I4: the member's return is read in the file that declared it, as a
        // field's is below.
        let call = node
            .parent()
            .map(|call_expr| super::chain::member_call_of(call_expr, bytes, deps, uri));
        let on_receiver = resolve_method_return_type_on(
            &lookup_name,
            &receiver_type,
            &member,
            call.as_ref(),
            deps,
            &receiver_uri,
        );
        match on_receiver {
            MemberReturn::Declared(declared) => return Some(lower_with_origin(declared)),
            // Undecided overloads are no type, never another class's function.
            MemberReturn::Ambiguous => return None,
            MemberReturn::NotDeclared => {}
        }
        // shortcut: the by-name fallbacks (`Resolver::function_return_type`'s
        // reachable then by-name lookup) report no file, so their text is read
        // in the receiver's; upgrade when they return a `ResolvedType` (S3).
        let type_name = deps
            .find_fun_return_type_reachable(&member, uri)
            .or_else(|| deps.find_fun_return_type(&member, uri))?;
        return Some(lower(&type_name, &receiver_uri));
    }

    resolve_field_type_on(&lookup_name, &receiver_type, &member, deps, &receiver_uri)
        .map(lower_with_origin)
}

// ─── navigation tree-walking helpers ─────────────────────────────────────────

/// Return the receiver sub-node of a `navigation_expression` (the part before
/// the final `.`).  Equivalent to `semantic_tokens::helpers::navigation_receiver_node`.
fn nav_receiver_node(node: Node<'_>) -> Option<Node<'_>> {
    let mut cursor = node.walk();
    if cursor.goto_first_child() {
        loop {
            let child = cursor.node();
            if child.is_named() && child.kind() != KIND_NAV_SUFFIX {
                return Some(child);
            }
            if !cursor.goto_next_sibling() {
                break;
            }
        }
    }
    None
}

/// Return the member identifier inside the `navigation_suffix` of a
/// `navigation_expression`.  Equivalent to
/// `semantic_tokens::helpers::navigation_member_ident`.
fn nav_member_ident(node: Node<'_>) -> Option<Node<'_>> {
    let suffix = node.first_child_of_kind(KIND_NAV_SUFFIX)?;
    let mut cursor = suffix.walk();
    if cursor.goto_first_child() {
        loop {
            let child = cursor.node();
            if child.kind() == KIND_SIMPLE_IDENT || child.kind() == KIND_TYPE_IDENT {
                return Some(child);
            }
            if !cursor.goto_next_sibling() {
                break;
            }
        }
    }
    None
}

/// Return `true` if `node` is the callee (first child) of a `call_expression`.
/// Equivalent to `semantic_tokens::helpers::is_call_callee`.
fn nav_is_call_callee(node: Node<'_>) -> bool {
    let Some(parent) = node.parent() else {
        return false;
    };
    parent.kind() == KIND_CALL_EXPR && parent.child(0).map(|child| child.id()) == Some(node.id())
}

/// `!x`, `-x`, `+x`: the operator its operand dispatches to.
fn infer_prefix_expr_type<D: InferDeps>(
    node: Node<'_>,
    bytes: &[u8],
    deps: &D,
    uri: &Url,
    depth: usize,
) -> Option<ResolvedType> {
    let operator = Operator::prefix(node.child(0)?.utf8_text(bytes).ok()?)?;
    let operand_count = node.named_child_count() as u32;
    let operand = node.named_child(operand_count.checked_sub(1)?)?;
    let operand_type = infer_expr_type_at_depth(operand, bytes, deps, uri, depth + 1)?;
    operator_result(operator, &operand_type, None, deps, uri)
}

/// `x as Type` / `x as? Type`: the cast's own target type IS the expression's
/// type, stated outright without any inference — except that Kotlin's safe
/// cast (`as?`) always yields a NULLABLE result (`Type?`) regardless of
/// whether `Type` itself carries a `?` in source (Copilot review finding:
/// an earlier version of this function ignored the distinction entirely).
/// The target type is always the LAST named child (`as_expression`'s only
/// other named child is the base expression being cast); the operator
/// itself (`"as"` or `"as?"`) is an unnamed token among the direct children,
/// found by its own text rather than a fixed index since the base
/// expression's own child count can vary.
fn infer_as_expr_type(node: Node<'_>, bytes: &[u8], uri: &Url) -> Option<ResolvedType> {
    let count = node.named_child_count() as u32;
    let type_node = node.named_child(count.checked_sub(1)?)?;
    let scope = TypeScope {
        file: uri,
        type_parameters: &[],
    };
    let target = ResolvedType::from_syntax(type_node, bytes, &scope);

    let is_safe_cast = (0..node.child_count() as u32)
        .filter_map(|i| node.child(i))
        .any(|child| child.utf8_text(bytes) == Ok("as?"));
    Some(if is_safe_cast {
        target.nullable()
    } else {
        target
    })
}

/// For `if (cond) <then> else <else>`: emit a type hint only when both
/// branches infer to the same type. No hint is emitted for bare `if` without
/// `else`, or when either branch is ambiguous.
fn infer_if_expr_type<D: InferDeps>(
    node: Node<'_>,
    bytes: &[u8],
    deps: &D,
    uri: &Url,
    depth: usize,
) -> Option<ResolvedType> {
    node.first_child_of_kind(KIND_ELSE)?;

    let mut bodies = node
        .children_of_kind(KIND_CONTROL_STRUCTURE_BODY)
        .into_iter();
    let then_expr = bodies.next()?.child(0)?;
    let else_expr = bodies.next()?.child(0)?;
    // The branches agree as written, `?` and arguments included (I5); the
    // answer is reported as an expression.
    let then_forms = infer_both_forms(then_expr, bytes, deps, uri, depth + 1)?;
    let else_forms = infer_both_forms(else_expr, bytes, deps, uri, depth + 1)?;
    let is_nullable = joined(&then_forms.as_written, &else_forms.as_written, deps)?.is_nullable();
    then_forms
        .with_nullability(is_nullable)
        .in_form(TypeTextForm::BareName)
}

/// `(expr)`: the parenthesized form has the same type as its inner expression.
/// tree-sitter-kotlin wraps the inner expression as this node's only named
/// child (no separate node for the parens themselves).
fn infer_parenthesized_expr_type<D: InferDeps>(
    node: Node<'_>,
    bytes: &[u8],
    deps: &D,
    uri: &Url,
    depth: usize,
) -> Option<ResolvedType> {
    let inner = node.named_child(0)?;
    infer_expr_type_at_depth(inner, bytes, deps, uri, depth + 1)
}

/// A Kotlin operator: a call of the `operator fun` its left operand has.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Operator {
    Plus,
    Minus,
    Times,
    Div,
    Rem,
    RangeTo,
    RangeUntil,
    Not,
    UnaryMinus,
    UnaryPlus,
}

impl Operator {
    fn binary(token: &str) -> Option<Operator> {
        Some(match token {
            "+" => Operator::Plus,
            "-" => Operator::Minus,
            "*" => Operator::Times,
            "/" => Operator::Div,
            "%" => Operator::Rem,
            ".." => Operator::RangeTo,
            "..<" => Operator::RangeUntil,
            _ => return None,
        })
    }

    fn prefix(token: &str) -> Option<Operator> {
        Some(match token {
            "!" => Operator::Not,
            "-" => Operator::UnaryMinus,
            "+" => Operator::UnaryPlus,
            _ => return None,
        })
    }

    /// The value parameters its `operator fun` takes.
    fn parameter_count(self) -> usize {
        match self {
            Operator::Not | Operator::UnaryMinus | Operator::UnaryPlus => 0,
            Operator::Plus
            | Operator::Minus
            | Operator::Times
            | Operator::Div
            | Operator::Rem
            | Operator::RangeTo
            | Operator::RangeUntil => 1,
        }
    }

    fn function_name(self) -> &'static str {
        match self {
            Operator::Plus => "plus",
            Operator::Minus => "minus",
            Operator::Times => "times",
            Operator::Div => "div",
            Operator::Rem => "rem",
            Operator::RangeTo => "rangeTo",
            Operator::RangeUntil => "rangeUntil",
            Operator::Not => "not",
            Operator::UnaryMinus => "unaryMinus",
            Operator::UnaryPlus => "unaryPlus",
        }
    }
}

/// `a op b` for `+ - * / %` and `..`/`..<`, all shaped
/// `(left) (operator token) (right)`.
fn infer_binary_operator_type<D: InferDeps>(
    node: Node<'_>,
    bytes: &[u8],
    deps: &D,
    uri: &Url,
    depth: usize,
) -> Option<ResolvedType> {
    let operator = Operator::binary(node.child(1)?.utf8_text(bytes).ok()?)?;
    let right_index = (node.child_count() as u32).checked_sub(1)?;
    let left = infer_expr_type_at_depth(node.child(0)?, bytes, deps, uri, depth + 1)?;
    let right = infer_expr_type_at_depth(node.child(right_index)?, bytes, deps, uri, depth + 1);
    operator_result(operator, &left, right.as_ref(), deps, uri)
}

/// What `operator` gives on `left` (and `right`, for a binary one). Kotlin
/// dispatches on the left operand's class: a Kotlin built-in follows the
/// built-in table, any other class its declared operator member or extension.
fn operator_result<D: InferDeps>(
    operator: Operator,
    left: &ResolvedType,
    right: Option<&ResolvedType>,
    deps: &D,
    uri: &Url,
) -> Option<ResolvedType> {
    // shortcut: a nullable left operand is unknown even where a
    // nullable-receiver extension (`String?.plus`) exists; upgrade when
    // extensions are looked up by receiver identity.
    if left.is_nullable() {
        return None;
    }
    let left_class = class_of(left, deps)?;
    let Some(left_name) = left_class.kotlin_name() else {
        return declared_operator_result(operator, left, right, deps, uri);
    };
    let right_name = right
        .filter(|right| !right.is_nullable())
        .and_then(|right| class_of(right, deps))
        .and_then(|right_class| right_class.kotlin_name().map(str::to_owned));
    // shortcut: an extension operator on a built-in (`Int.plus(Money)`) is not
    // looked up: the receiver lookup is by name and would find a user class
    // spelled `Int`; upgrade with an identity-keyed extension lookup.
    let result = builtin_operator_result(operator, left_name, right_name.as_deref())?;
    // I1: the built-in table fixes the result's class.
    Some(ResolvedType::intrinsic(result, uri))
}

/// The class `resolved`'s head names, looked up where it was written.
fn class_of(resolved: &ResolvedType, deps: &impl InferDeps) -> Option<ClassIdentity> {
    match identified(resolved, deps).head() {
        TypeHead::Class { identity, .. } => Some((**identity).clone()),
        _ => None,
    }
}

/// The return type of the `operator fun` the left operand's class declares,
/// or an extension declares for it, read where that function was written.
fn declared_operator_result<D: InferDeps>(
    operator: Operator,
    left: &ResolvedType,
    right: Option<&ResolvedType>,
    deps: &D,
    uri: &Url,
) -> Option<ResolvedType> {
    let (receiver_type, receiver_uri) = with_origin(left, uri);
    let lookup_name = receiver_type.dotted_ident_prefix();
    let call = MemberCall {
        shape: CallShape {
            arg_count: operator.parameter_count(),
            trailing_lambda: false,
        },
        arguments: right
            .map(|right| CallArgument::of_type(None, Some(identified(right, deps))))
            .into_iter()
            .collect(),
        operator_use_site: Some(uri),
    };
    resolve_method_return_type_on(
        &lookup_name,
        &receiver_type,
        operator.function_name(),
        Some(&call),
        deps,
        &receiver_uri,
    )
    .declared()
    .map(lower_with_origin)
}

/// The `kotlin` built-in `operator` gives on the built-ins `left` and `right`
/// (`None` for a prefix operator or an operand of another class).
fn builtin_operator_result(
    operator: Operator,
    left: &str,
    right: Option<&str>,
) -> Option<&'static str> {
    match (operator, left, right) {
        // `String.plus(Any?)`: the right operand can be anything.
        (Operator::Plus, "String", _) => Some("String"),
        (Operator::Not, "Boolean", None) => Some("Boolean"),
        (Operator::UnaryMinus | Operator::UnaryPlus, number, None) => promoted(number, number),
        (Operator::Minus, "Char", Some("Char")) => Some("Int"),
        (Operator::Plus | Operator::Minus, "Char", Some("Int")) => Some("Char"),
        (Operator::RangeTo | Operator::RangeUntil, _, Some(right)) => range_of(left, right),
        (
            Operator::Plus | Operator::Minus | Operator::Times | Operator::Div | Operator::Rem,
            _,
            Some(right),
        ) => promoted(left, right),
        _ => None,
    }
}

/// Kotlin's numeric promotion: the wider operand wins, and `Byte`/`Short`
/// arithmetic is `Int` (they declare no same-width overloads).
fn promoted(left: &str, right: &str) -> Option<&'static str> {
    const BY_RANK: [&str; 5] = ["Int", "Int", "Long", "Float", "Double"];
    let rank = |name: &str| match name {
        "Byte" | "Short" => Some(0),
        "Int" => Some(1),
        "Long" => Some(2),
        "Float" => Some(3),
        "Double" => Some(4),
        _ => None,
    };
    let wider = rank(left)?.max(rank(right)?);
    Some(BY_RANK[wider])
}

fn range_of(left: &str, right: &str) -> Option<&'static str> {
    match (left, right) {
        ("Int", "Int") => Some("IntRange"),
        ("Long", "Long") | ("Int", "Long") | ("Long", "Int") => Some("LongRange"),
        ("Char", "Char") => Some("CharRange"),
        _ => None,
    }
}

#[cfg(test)]
#[path = "expr_type_tests.rs"]
mod tests;
