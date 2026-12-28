//! `InferDeps` — a narrow seam that isolates pure lambda/type inference helpers
//! from the full `Indexer` so they can be unit-tested with lightweight stubs.
//!
//! ## What goes in the trait
//!
//! Only the operations that the pure leaf helpers need:
//! - looking up a function's parameter signature
//! - inferring a variable's declared type
//! - resolving generic type parameters and method signatures
//!
//! The trait intentionally excludes `live_doc`; functions that need the live
//! CST tree take `&Indexer` (or `&LiveDoc`) directly.
//!
//! ## `fun_params_text` is not cheap
//!
//! The `Indexer` implementation of `find_fun_params_text` delegates to
//! `find_fun_signature_full`, which may perform on-demand rg indexing.
//! Callers should not assume this is a pure in-memory lookup.

use crate::kotlin_type::ClassIdentity;
use tower_lsp::lsp_types::Url;

use crate::types::SymbolEntry;

/// Metadata about a resolved callable (function or method) used for generic
/// type substitution in lambda parameter inference.
#[derive(Clone, Debug, Default)]
pub(crate) struct CallableInfo {
    /// Declared type parameter names (e.g. `["EffectType", "StateType"]`).
    pub type_params: Vec<String>,
    /// Full extension receiver type with generics (e.g. `"Flow<ReducedResult<E, S>>"`).
    /// Empty for non-extension functions.
    pub extension_receiver_type: String,
}

/// The extension declaration a call on a known receiver binds to: its
/// generics and its declared return type, read from one declaration.
#[derive(Clone, Debug)]
pub(crate) struct ExtensionCallable {
    /// Type parameters (possibly none) and the declared extension receiver.
    pub(crate) generics: CallableInfo,
    /// The return type as written in the declaration.
    pub(crate) return_type: String,
    /// Whether that return type is nullable (`return_type` never carries the `?`).
    pub(crate) return_nullability: crate::detail_text::ReturnNullability,
    /// The file the declaration, and so its return type's names, was written in.
    pub(crate) declared_in: Url,
}

/// The type parameters a member's return type may mention: its own, and
/// those of the class that declares it (which may be a supertype of the
/// receiver's class).
#[derive(Clone, Debug)]
pub(crate) struct MemberTypeParameters {
    pub(crate) function: Vec<String>,
    pub(crate) owner_class: Vec<String>,
}

/// A call on a known receiver type: what selects among same-named extensions
/// declared on it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ReceiverCall<'receiver> {
    pub(crate) receiver_type: &'receiver str,
    pub(crate) shape: CallShape,
}

/// Shape of a call's actual arguments: how many sit inside the parens, and
/// whether a trailing lambda follows. Used to pick the right candidate when a
/// receiver type has more than one same-named, same-arity member — e.g.
/// `Flow.collect(collector: FlowCollector<T>)` (member) vs.
/// `Flow<T>.collect(action: suspend (T) -> Unit)` (extension): both take
/// exactly one argument, so an arity-only match can't tell them apart, but
/// only one of them accepts a trailing lambda.
/// What a member lookup on a class found. Overloads the lookup cannot choose
/// between are no type (I5), and never a reason to look the name up on some
/// other class.
#[derive(Debug, Clone)]
pub(crate) enum MemberReturn<T> {
    /// One declaration, or overloads that agree on their return.
    Declared(T),
    /// Overloads with different returns that the call does not choose between.
    Ambiguous,
    /// The class declares no member of that name.
    NotDeclared,
}

impl<T> MemberReturn<T> {
    pub(crate) fn declared(self) -> Option<T> {
        match self {
            MemberReturn::Declared(declared) => Some(declared),
            MemberReturn::Ambiguous | MemberReturn::NotDeclared => None,
        }
    }

    pub(crate) fn map<U>(self, transform: impl FnOnce(T) -> U) -> MemberReturn<U> {
        match self {
            MemberReturn::Declared(declared) => MemberReturn::Declared(transform(declared)),
            MemberReturn::Ambiguous => MemberReturn::Ambiguous,
            MemberReturn::NotDeclared => MemberReturn::NotDeclared,
        }
    }

    /// `Option`'s `or_else`: `fallback` answers only where nothing is declared.
    pub(crate) fn or_if_not_declared(
        self,
        fallback: impl FnOnce() -> MemberReturn<T>,
    ) -> MemberReturn<T> {
        match self {
            MemberReturn::NotDeclared => fallback(),
            found => found,
        }
    }

    /// A lookup that answers `Option`: `None` is nothing declared.
    pub(crate) fn from_lookup(found: Option<T>) -> MemberReturn<T> {
        found.map_or(MemberReturn::NotDeclared, MemberReturn::Declared)
    }
}

/// One value argument of a call: its label, and its identified type, which
/// is inferred only when an overload choice first reads it.
pub(crate) struct CallArgument<'tree> {
    pub(crate) label: Option<String>,
    value_type: std::cell::OnceCell<Option<crate::kotlin_type::ResolvedType>>,
    infer: Option<ArgumentInference<'tree>>,
}

type ArgumentInference<'tree> = Box<dyn Fn() -> Option<crate::kotlin_type::ResolvedType> + 'tree>;

impl<'tree> CallArgument<'tree> {
    /// An argument whose type `infer` gives on first read.
    pub(crate) fn inferred_by(
        label: Option<String>,
        infer: impl Fn() -> Option<crate::kotlin_type::ResolvedType> + 'tree,
    ) -> CallArgument<'tree> {
        CallArgument {
            label,
            value_type: std::cell::OnceCell::new(),
            infer: Some(Box::new(infer)),
        }
    }

    /// An argument whose type is already known.
    pub(crate) fn of_type(
        label: Option<String>,
        value_type: Option<crate::kotlin_type::ResolvedType>,
    ) -> CallArgument<'tree> {
        CallArgument {
            label,
            value_type: std::cell::OnceCell::from(value_type),
            infer: None,
        }
    }

    pub(crate) fn value_type(&self) -> Option<&crate::kotlin_type::ResolvedType> {
        self.value_type
            .get_or_init(|| {
                #[cfg(test)]
                ARGUMENT_TYPINGS.with(|typings| typings.set(typings.get() + 1));
                self.infer.as_ref().and_then(|infer| infer())
            })
            .as_ref()
    }
}

#[cfg(test)]
thread_local! {
    /// How many call arguments this thread has typed, for cost tests.
    pub(crate) static ARGUMENT_TYPINGS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The arguments a member call passes, which choose among overloads.
#[derive(Default)]
pub(crate) struct MemberCall<'tree> {
    pub(crate) shape: CallShape,
    pub(crate) arguments: Vec<CallArgument<'tree>>,
    /// Set for an operator, whose lookup is keyed by the receiver's declaring
    /// file: the file the expression is in, which decides the extensions in
    /// scope. An applicable member then wins over any of them.
    pub(crate) operator_use_site: Option<&'tree Url>,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct CallShape {
    pub(crate) arg_count: usize,
    pub(crate) trailing_lambda: bool,
}

impl CallShape {
    /// Whether a candidate whose declared parameter counts are
    /// `(required, total)` could be the target of a call shaped like `self`.
    ///
    /// The one arity-range check every consumer of `CallShape` needs, given a
    /// type instead of reimplemented per call site: `resolve.rs` (same-file
    /// shadow exclusion, both at `resolve_local` and its `rg` fallback),
    /// `sig.rs` (candidate scoring), and `references.rs` (reference/rename
    /// verification) all compare a call's actual argument count against a
    /// candidate's declared range — this is that comparison, once.
    ///
    /// Callers decide *whether* to call this (a non-callable or vararg
    /// candidate is exempt, not merely "always accepted") — vararg exemption
    /// isn't part of the arithmetic itself, since `(required, total)` alone
    /// can't distinguish a vararg's true unbounded upper end from a fixed one.
    pub(crate) fn accepts(&self, required: u8, total: u8) -> bool {
        let call_arg_count = self.arg_count + usize::from(self.trailing_lambda);
        (required as usize) <= call_arg_count && call_arg_count <= (total as usize)
    }

    /// Whether `symbol`'s own declared arity could target a call shaped like
    /// `self` — `accepts` plus `arity_for_call_shape_check`'s non-callable/
    /// vararg exemption (fail open: always accepted when arity filtering
    /// doesn't apply to `symbol` at all).
    pub(crate) fn accepts_symbol(&self, symbol: &SymbolEntry) -> bool {
        match symbol.arity_for_call_shape_check() {
            Some((required, total)) => self.accepts(required, total),
            None => true,
        }
    }
}

/// Outcome of narrowing a candidate list to the ones a call's own
/// `CallShape` accepts. `RuledOut` (none matched) carries no payload —
/// every current caller treats it as "found nothing" and falls through to a
/// different lookup. `sig.rs`'s `SameFileVerdict::NameCollision` needs the
/// *entire* unfiltered list instead, for later overload-ambiguity detection,
/// so it stays its own type rather than building on this one.
#[derive(Debug)]
pub(crate) enum ShapeFiltered<T> {
    Confirmed(Vec<T>),
    RuledOut,
}

impl<T> ShapeFiltered<T> {
    /// Partition `candidates` by `keep`: `Confirmed` with the matching subset
    /// when at least one candidate satisfies it, `RuledOut` otherwise.
    pub(crate) fn classify(mut candidates: Vec<T>, keep: impl Fn(&T) -> bool) -> Self {
        candidates.retain(|c| keep(c));
        if candidates.is_empty() {
            ShapeFiltered::RuledOut
        } else {
            ShapeFiltered::Confirmed(candidates)
        }
    }

    /// `Confirmed`'s payload, or empty for `RuledOut`.
    pub(crate) fn resolved(self) -> Vec<T> {
        match self {
            ShapeFiltered::Confirmed(candidates) => candidates,
            ShapeFiltered::RuledOut => Vec::new(),
        }
    }
}

/// Outcome of scoping a function-signature search to the file that declares an
/// outer type (qualified callees like `Outer.Nested(...)`).
///
/// Returned by [`InferDeps::find_outer_scoped_fun_params`]. The variants encode
/// the caller's fallback decision, so an empty candidate list never has to be
/// disambiguated from "the outer type does not exist".
#[derive(Debug)]
pub(crate) enum OuterScopedParams {
    /// Param texts of every declaration of the function in the outer type's
    /// defining file (possibly empty). When nothing here matches, the caller
    /// may still fall back to the global by-name lookup.
    Candidates(Vec<String>),
    /// The outer type has no known defining file — any global by-name match
    /// would come from an unrelated outer type, so the caller must not fall
    /// back to the global lookup.
    ForbidGlobalFallback,
}

/// Minimum dependency surface for pure inference helpers and their lightweight
/// orchestration layers.
///
/// Two concrete implementations:
/// - `Indexer` — production, full resolution with rg fallback
/// - `TestDeps` — test stub, drives inference unit tests from plain `HashMap`s
pub(crate) trait InferDeps {
    /// Return the raw parameter text inside a function's outer `()`, e.g.
    /// `"key: K, flow: Flow<T>, map: (T) -> Model"` (no surrounding parens).
    ///
    /// May perform on-demand rg/disk I/O in the `Indexer` implementation.
    /// Returns `None` when the function is not found.
    fn find_fun_params_text(&self, fn_name: &str, uri: &Url) -> Option<String>;

    /// Infer the declared type of a local variable from its annotation in the
    /// file at `uri`, e.g. `"val interactor: OneYearOlderInteractor"` → `"OneYearOlderInteractor"`.
    ///
    /// Returns `None` when the variable has no detectable declaration.
    fn find_var_type(&self, var_name: &str, uri: &Url) -> Option<String>;

    /// Look up the return type of a function by name, without needing to know the
    /// receiver type.  Used for method-chain receivers like
    /// `getList().joinAll().firstOrNull { it }` where `receiver_var = "joinAll"`.
    ///
    /// `uri` is the calling file — used only to *prefer* a same-named candidate
    /// reachable from it (same package / import) when several exist; this is
    /// still an unscoped-if-necessary last resort (falls back to any candidate),
    /// not a properly-scoped lookup (see `find_fun_return_type_reachable`).
    ///
    /// Returns `None` by default; overridden by `Indexer`.
    fn find_fun_return_type(&self, _fn_name: &str, _uri: &Url) -> Option<String> {
        None
    }

    /// Import-aware variant of [`find_fun_return_type`]: resolves `fn_name` from
    /// `uri`'s imports/package (no rg) and reads the *resolved* symbol's return
    /// type. Avoids the unfiltered global scan picking an unrelated same-named
    /// overload — e.g. a test-only extension `AndroidComposeTestRule.stringResource`
    /// instead of the imported `androidx.compose.ui.res.stringResource: String`.
    ///
    /// Returns `None` by default; overridden by `Indexer`.
    fn find_fun_return_type_reachable(&self, _fn_name: &str, _uri: &Url) -> Option<String> {
        None
    }

    /// Look up the raw declared type of `field_name` inside class `class_name`,
    /// preferring the declaration reachable from `uri`'s own imports/package
    /// over an arbitrary same-named class elsewhere in the workspace (same
    /// reachability rule as `find_fun_return_type`). Preserves generic
    /// parameters so that `extract_collection_element_type` can extract the
    /// element type.
    ///
    /// Example: `class_name = "ResponseBody"`, `field_name = "availableBanks"` →
    /// `Some(("MutableList<MultibankingBank>", <uri where ResponseBody is declared>))`.
    ///
    /// The `Url` is the field's own declaring file — callers walking a multi-hop
    /// chain (`a.b.c`) need it to re-anchor reachability for the *next* hop,
    /// the same way `resolve_qualified` and `find_field_type_in_class` already do.
    ///
    /// Returns `None` when the class or field is not found.
    /// Default implementation returns `None`; overridden by `Indexer`.
    fn find_field_type(
        &self,
        _class_name: &str,
        _field_name: &str,
        _uri: &Url,
    ) -> Option<(String, Url)> {
        None
    }

    /// Return the declared type parameter names for a class (e.g. `["T"]` for
    /// `class Result<T>`, `["K", "V"]` for `class Map<K, V>`).
    ///
    /// Used to build a substitution map when the class is instantiated with
    /// concrete type arguments (e.g. `Result<FamilyAccount>` → `{"T": "FamilyAccount"}`).
    ///
    /// Returns an empty vec when the class is not found or has no type params.
    fn find_class_type_params(&self, _class_name: &str) -> Vec<String> {
        Vec::new()
    }

    /// [`Self::find_class_type_params`] for the declaration of `class_name`
    /// written in `declaring_uri` — the class a member lookup selected, not
    /// an unrelated class of the same name elsewhere. Falls back to the
    /// by-name answer when that file declares no such class (a member
    /// inherited from a supertype's file).
    fn find_class_type_params_declared_in(
        &self,
        class_name: &str,
        _declaring_uri: &Url,
    ) -> Vec<String> {
        self.find_class_type_params(class_name)
    }

    /// Return the raw return type of `method_name` declared inside `class_name`,
    /// preserving generic type parameters (e.g. `"T?"` for `Result.getOrNull()`).
    ///
    /// Used together with `find_class_type_params` + `apply_type_subst` to
    /// resolve generic return types to concrete types at a call site.
    ///
    /// Returns `None` when the method is not found.
    fn find_method_return_type_for_type(
        &self,
        _class_name: &str,
        _method_name: &str,
        _uri: &Url,
    ) -> Option<String> {
        None
    }

    /// Whether the member `method_name` of `class_name` declares a nullable
    /// return type. `Unknown` when the declaration found does not state one.
    ///
    /// The default implementation returns `Unknown`; overridden by `Indexer`.
    fn find_method_return_nullability_for_type(
        &self,
        _class_name: &str,
        _method_name: &str,
        _uri: &Url,
    ) -> crate::detail_text::ReturnNullability {
        crate::detail_text::ReturnNullability::Unknown
    }

    /// Whether the top-level function `fn_name` reaches from `uri` declares a
    /// nullable return type. `Unknown` when no reachable declaration states one.
    ///
    /// The default implementation returns `Unknown`; overridden by `Indexer`.
    fn find_fun_return_nullability(
        &self,
        _fn_name: &str,
        _uri: &Url,
    ) -> crate::detail_text::ReturnNullability {
        crate::detail_text::ReturnNullability::Unknown
    }

    /// [`Self::find_fun_return_type_reachable`] together with the file the return
    /// type was written in; `uri` (the caller) when no file is reported.
    fn find_fun_return_type_reachable_with_origin(
        &self,
        fn_name: &str,
        uri: &Url,
    ) -> Option<(String, Url)> {
        self.find_fun_return_type_reachable(fn_name, uri)
            .map(|type_name| (type_name, uri.clone()))
    }

    /// [`Self::find_method_return_type_for_type`] together with the file the
    /// return type was written in — the scope its type NAME must be resolved
    /// against (see `ResolvedType::declaring_uri_or`). `uri` (the caller) when the
    /// lookup does not report a file (a JAR or extension-registry answer).
    ///
    /// `call`, when given, narrows overloads to those it could call.
    fn find_method_return_type_with_origin_for_type(
        &self,
        class_name: &str,
        method_name: &str,
        _call: Option<&MemberCall>,
        uri: &Url,
    ) -> MemberReturn<(String, Url)> {
        MemberReturn::from_lookup(
            self.find_method_return_type_for_type(class_name, method_name, uri)
                .map(|type_name| (type_name, uri.clone())),
        )
    }

    /// Return the raw parameter text for a method declared inside `class_name`,
    /// searching both members and extension functions on that receiver type.
    ///
    /// Used for receiver-aware positional param lookup in inline lambdas:
    /// `factory.create(arg, { it })` → resolve `factory` type → look up `create`
    /// on that type specifically (avoids ambiguity with other classes' `create`).
    /// `shape` disambiguates same-arity candidates — see [`CallShape`].
    ///
    /// Returns `None` when the class or method is not found.
    fn find_method_params_text(
        &self,
        _class_name: &str,
        _method_name: &str,
        _uri: &Url,
        _shape: CallShape,
    ) -> Option<String> {
        None
    }

    /// Return callable metadata (type params + extension receiver type) for
    /// `fn_name`.  Used to apply generic type substitution when a lambda
    /// parameter type is a generic type parameter.
    ///
    /// With the call's receiver, the metadata is the extension that receiver
    /// binds to (its own type, else nearest supertype) and the call's shape
    /// selects — the same declaration `find_method_params_text` reads the
    /// parameters from; without one,
    /// or when no extension applies, the function is resolved by name.
    ///
    /// The default implementation returns `None`; overridden by `Indexer`.
    fn find_fun_callable_info(
        &self,
        _fn_name: &str,
        _receiver: Option<ReceiverCall<'_>>,
        _uri: &Url,
    ) -> Option<CallableInfo> {
        None
    }

    /// Resolve an implicit lambda parameter (`it` / `this`) at a given line and
    /// column in the file.  Returns the inferred type string if the position is
    /// inside a lambda whose receiver/element type can be determined.
    ///
    /// Used by chain resolution when the root of a dot-chain is `it` or `this`.
    /// Default returns `None`; overridden by `Indexer` which delegates to the
    /// full lambda-param inference machinery.
    fn find_contextual_type(
        &self,
        _name: &str,
        _uri: &Url,
        _line: usize,
        _col: usize,
    ) -> Option<String> {
        None
    }

    /// Signatures of `fn_name` scoped to the file that declares the type or
    /// object `outer`.  Used for qualified callees like
    /// `Outer.Nested(action = { … })`, where several files may declare
    /// same-named nested classes and only the one inside `outer` is correct.
    ///
    /// The default implementation returns no candidates while keeping the
    /// global by-name fallback available (test stubs have no file model).
    /// Overridden by `Indexer`, which also submits `outer` for background
    /// enrichment when it is not indexed yet.
    fn find_outer_scoped_fun_params(
        &self,
        _outer: &str,
        _fn_name: &str,
        _uri: &Url,
    ) -> OuterScopedParams {
        OuterScopedParams::Candidates(Vec::new())
    }

    /// Return `true` when `name` is defined as a type (class, interface, enum,
    /// object, or struct) somewhere in the workspace index.
    ///
    /// Used to distinguish bare type-name receivers (e.g. `Foo.CONSTANT`,
    /// companion object access) from ordinary variable identifiers: when a
    /// `simple_identifier` starts with an uppercase letter and this returns
    /// `true`, the identifier itself is the type string.
    ///
    /// The default implementation returns `false`; overridden by `Indexer`.
    fn has_type_definition(&self, _name: &str) -> bool {
        false
    }

    /// The class `written` names from `scope`'s declarations, package and
    /// imports, or the Kotlin built-in of that name.
    ///
    /// The default implementation returns `None`; overridden by `Indexer`.
    fn class_identity(&self, _written: &str, _scope: &Url) -> Option<ClassIdentity> {
        None
    }

    /// The type parameters of the member — declared on the receiver's class
    /// as `uri` reaches it, or inherited from a supertype — that takes the
    /// call (`None` when no workspace member does).
    ///
    /// The default implementation returns `None`; overridden by `Indexer`.
    fn find_member_type_params(
        &self,
        _fn_name: &str,
        _receiver: ReceiverCall<'_>,
        _uri: &Url,
    ) -> Option<MemberTypeParameters> {
        None
    }

    /// The extension a call on `receiver` binds to — generic or not — with
    /// its declared return type, from the one declaration the receiver and
    /// call shape select.
    ///
    /// The default implementation returns `None`; overridden by `Indexer`.
    fn find_extension_callable(
        &self,
        _fn_name: &str,
        _receiver: ReceiverCall<'_>,
        _uri: &Url,
    ) -> Option<ExtensionCallable> {
        None
    }
}

// ─── Test stub ───────────────────────────────────────────────────────────────

/// Lightweight stub for unit-testing pure inference leaf functions.
///
/// Keyed by `(uri_str, name)` to mirror production `uri`-aware resolution and
/// prevent tests from hiding ambiguity bugs that would surface in real projects.
#[cfg(test)]
pub(crate) struct TestDeps {
    /// `(uri_str, fn_name)` → raw params text
    pub fun_sigs: std::collections::HashMap<(String, String), String>,
    /// `(uri_str, var_name)` → type name
    pub var_types: std::collections::HashMap<(String, String), String>,
    /// `(class_name, field_name)` → (raw type with generics, declaring uri)
    pub field_types: std::collections::HashMap<(String, String), (String, Url)>,
    /// `fn_name` → raw return type (with generics)
    pub return_types: std::collections::HashMap<String, String>,
    /// `class_name` → list of type parameter names, e.g. `"Result"` → `["T"]`
    pub class_params: std::collections::HashMap<String, Vec<String>>,
    /// `(class_name, method_name)` → raw return type (with generics)
    pub method_return_types: std::collections::HashMap<(String, String), String>,
    /// `(class_name, method_name)` → raw params text
    pub method_params: std::collections::HashMap<(String, String), String>,
    /// `fn_name` → callable info (type params + extension receiver type)
    pub callable_infos: std::collections::HashMap<String, CallableInfo>,
    /// `(uri_str, name)` → contextual type (for `this`, `it`, named lambda params)
    pub contextual_types: std::collections::HashMap<(String, String), String>,
    /// Type names that have a type definition (class/interface/enum/object/struct).
    pub type_names: std::collections::HashSet<String>,
}

#[cfg(test)]
impl TestDeps {
    pub(crate) fn new() -> Self {
        TestDeps {
            fun_sigs: std::collections::HashMap::new(),
            var_types: std::collections::HashMap::new(),
            field_types: std::collections::HashMap::new(),
            return_types: std::collections::HashMap::new(),
            class_params: std::collections::HashMap::new(),
            method_return_types: std::collections::HashMap::new(),
            method_params: std::collections::HashMap::new(),
            callable_infos: std::collections::HashMap::new(),
            contextual_types: std::collections::HashMap::new(),
            type_names: std::collections::HashSet::new(),
        }
    }

    /// Register `fn_name` → `params_text` for `uri`.
    pub(crate) fn with_fun(mut self, uri: &str, fn_name: &str, params: &str) -> Self {
        self.fun_sigs
            .insert((uri.to_string(), fn_name.to_string()), params.to_string());
        self
    }

    /// Register `var_name` → `type_name` for `uri`.
    pub(crate) fn with_var(mut self, uri: &str, var_name: &str, type_name: &str) -> Self {
        self.var_types.insert(
            (uri.to_string(), var_name.to_string()),
            type_name.to_string(),
        );
        self
    }

    /// Register `field_name` in `class_name` → raw type (with generics), with
    /// a placeholder declaring uri. Use `with_field_at` when a test needs to
    /// assert on the declaring uri itself.
    pub(crate) fn with_field(self, class_name: &str, field_name: &str, type_name: &str) -> Self {
        self.with_field_at(
            class_name,
            field_name,
            type_name,
            "file:///test-field-owner.kt",
        )
    }

    /// Register `field_name` in `class_name` → (raw type, declaring uri).
    pub(crate) fn with_field_at(
        mut self,
        class_name: &str,
        field_name: &str,
        type_name: &str,
        declaring_uri: &str,
    ) -> Self {
        self.field_types.insert(
            (class_name.to_string(), field_name.to_string()),
            (
                type_name.to_string(),
                Url::parse(declaring_uri).unwrap(), // unwrap: literal file:// uri, always valid
            ),
        );
        self
    }

    /// Register `fn_name` → raw return type (with generics), for method-chain tests.
    pub(crate) fn with_return(mut self, fn_name: &str, type_name: &str) -> Self {
        self.return_types
            .insert(fn_name.to_string(), type_name.to_string());
        self
    }

    /// Register `class_name` → type parameter names (e.g. `"Result"` → `["T"]`).
    pub(crate) fn with_class_params(mut self, class_name: &str, params: &[&str]) -> Self {
        self.class_params.insert(
            class_name.to_string(),
            params.iter().map(|s| s.to_string()).collect(),
        );
        self
    }

    /// Register `(class_name, method_name)` → raw return type (with generics).
    pub(crate) fn with_method_return_for_type(
        mut self,
        class_name: &str,
        method_name: &str,
        type_name: &str,
    ) -> Self {
        self.method_return_types.insert(
            (class_name.to_string(), method_name.to_string()),
            type_name.to_string(),
        );
        self
    }

    /// Register `name` → `type_name` as a contextual type for `uri`.
    ///
    /// Used to stub `find_contextual_type` for `this`, `it`, and named lambda
    /// parameters without needing position (line/col) matching in unit tests.
    pub(crate) fn with_contextual(mut self, uri: &str, name: &str, type_name: &str) -> Self {
        self.contextual_types
            .insert((uri.to_string(), name.to_string()), type_name.to_string());
        self
    }

    /// Register `name` as a known type definition (class / interface / enum /
    /// object / struct).  Stubs `has_type_definition` for unit tests that need
    /// the bare-uppercase-identifier branch in `infer_ident_type`.
    pub(crate) fn with_type(mut self, name: &str) -> Self {
        self.type_names.insert(name.to_string());
        self
    }

    /// Register `fn_name` → callable info for generic extension function tests.
    pub(crate) fn with_callable_info(
        mut self,
        fn_name: &str,
        type_params: &[&str],
        extension_receiver_type: &str,
    ) -> Self {
        self.callable_infos.insert(
            fn_name.to_string(),
            CallableInfo {
                type_params: type_params.iter().map(|s| s.to_string()).collect(),
                extension_receiver_type: extension_receiver_type.to_string(),
            },
        );
        self
    }
}

#[cfg(test)]
impl InferDeps for TestDeps {
    /// No class is declared here, so a name is the Kotlin built-in of that name.
    fn class_identity(&self, written: &str, _scope: &Url) -> Option<ClassIdentity> {
        crate::kotlin_type::builtin_package(written)
            .map(|package| ClassIdentity::new(package, written))
    }

    fn find_fun_params_text(&self, fn_name: &str, uri: &Url) -> Option<String> {
        self.fun_sigs
            .get(&(uri.to_string(), fn_name.to_string()))
            .cloned()
    }
    fn find_var_type(&self, var_name: &str, uri: &Url) -> Option<String> {
        self.var_types
            .get(&(uri.to_string(), var_name.to_string()))
            .cloned()
    }
    fn find_field_type(
        &self,
        class_name: &str,
        field_name: &str,
        _uri: &Url,
    ) -> Option<(String, Url)> {
        self.field_types
            .get(&(class_name.to_string(), field_name.to_string()))
            .cloned()
    }
    fn find_fun_return_type(&self, fn_name: &str, _uri: &Url) -> Option<String> {
        self.return_types.get(fn_name).cloned()
    }
    fn find_class_type_params(&self, class_name: &str) -> Vec<String> {
        self.class_params
            .get(class_name)
            .cloned()
            .unwrap_or_default()
    }
    fn find_method_return_type_for_type(
        &self,
        class_name: &str,
        method_name: &str,
        _uri: &Url,
    ) -> Option<String> {
        self.method_return_types
            .get(&(class_name.to_string(), method_name.to_string()))
            .cloned()
    }
    fn find_method_params_text(
        &self,
        class_name: &str,
        method_name: &str,
        _uri: &Url,
        _shape: CallShape,
    ) -> Option<String> {
        self.method_params
            .get(&(class_name.to_string(), method_name.to_string()))
            .cloned()
    }
    fn find_fun_callable_info(
        &self,
        fn_name: &str,
        _receiver: Option<ReceiverCall<'_>>,
        _uri: &Url,
    ) -> Option<CallableInfo> {
        self.callable_infos.get(fn_name).cloned()
    }
    fn find_contextual_type(
        &self,
        name: &str,
        uri: &Url,
        _line: usize,
        _col: usize,
    ) -> Option<String> {
        self.contextual_types
            .get(&(uri.to_string(), name.to_string()))
            .cloned()
    }
    fn has_type_definition(&self, name: &str) -> bool {
        self.type_names.contains(name)
    }
}
