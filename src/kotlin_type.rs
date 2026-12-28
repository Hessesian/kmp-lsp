//! The structured Kotlin type of the CST engine: head, arguments, nullability.
//!
//! Holds the only type-string parser of the CST domain, used where no tree
//! exists (index and sidecar declaration text). Everything here is pure.

use std::fmt;

use tower_lsp::lsp_types::Url;
use tree_sitter::Node;

use crate::node_ext::NodeExt as _;
use crate::queries::{
    KIND_FUNCTION_TYPE, KIND_FUNCTION_TYPE_PARAMS, KIND_NOT_NULLABLE_TYPE, KIND_NULLABLE_TYPE,
    KIND_PARAMETER, KIND_PARENTHESIZED_TYPE, KIND_RECEIVER_TYPE, KIND_TYPE_ARGS, KIND_TYPE_IDENT,
    KIND_TYPE_MODIFIERS, KIND_TYPE_PROJECTION, KIND_USER_TYPE, KIND_VARIANCE_MODIFIER,
};
use crate::StrExt as _;

/// Deepest type nesting the text parser follows before giving up.
const MAX_TYPE_NESTING: usize = 64;

/// A Kotlin type as the CST engine infers it.
///
/// Invariants (structured-type plan S2):
/// - I1: a [`TypeHead::Class`] comes only from a class lookup of the written
///   name in the file it was written in, or from a language rule that fixes
///   the type ([`Self::intrinsic`]: literals, comparisons, `is`, `in`,
///   `&&`, `||`, the built-in operator table, iterating a built-in), never
///   from how an operand is spelled.
/// - I2: an operator's result depends only on its operands' classes, and
///   Kotlin dispatches on the left one.
/// - I3: a transform keeps an identity once there is one; one that cannot
///   gives [`TypeHead::Unknown`] rather than looking the name up elsewhere.
/// - I4: text is lowered only with the file it was written in.
/// - I5: two types agree only when [`Self::same_type`] is `Same`, plus an
///   outer-`?` check where it matters; `Undetermined` means no type.
/// - I6: built-in names come from the one [`KOTLIN_BUILTINS`] table.
/// - I7: inference visits each subexpression once.
#[derive(Debug, Clone)]
pub(crate) struct ResolvedType {
    head: TypeHead,
    arguments: Vec<TypeArgument>,
    nullability: Nullability,
}

#[derive(Debug, Clone)]
pub(crate) enum TypeHead {
    /// A written name not yet resolved to a declaration, with the file whose
    /// imports and package resolve it.
    Unresolved {
        written: TypePath,
        scope: Url,
    },
    /// A name resolved to its declaration; it still displays as written.
    Class {
        /// Boxed to keep every `ResolvedType` small.
        identity: Box<ClassIdentity>,
        written: TypePath,
        scope: Url,
    },
    TypeParameter(TypeParameter),
    Function(Box<FunctionType>),
    /// Inference has no answer.
    Unknown,
}

/// The declaration a class name stands for: the same class wherever it was
/// read from, so two copies of a JAR are one.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct ClassIdentity {
    package: String,
    /// Dotted path through the outer classes, `Outer.Item`.
    path: String,
}

impl ClassIdentity {
    pub(crate) fn new(package: &str, path: &str) -> ClassIdentity {
        ClassIdentity {
            package: package.to_owned(),
            path: path.to_owned(),
        }
    }

    /// The name of a class of package `kotlin` (`Int`, `String`), the
    /// operands the built-in operator table knows.
    pub(crate) fn kotlin_name(&self) -> Option<&str> {
        (self.package == "kotlin").then_some(self.path.as_str())
    }

    /// `(package, dotted path)`, to match a class against known ones.
    pub(crate) fn parts(&self) -> (&str, &str) {
        (&self.package, &self.path)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TypeEquality {
    Same,
    Different,
    /// Not enough is known to say either.
    Undetermined,
}

impl TypeEquality {
    /// The answer for two types made of two parts each.
    fn combined(self, other: TypeEquality) -> TypeEquality {
        match (self, other) {
            (TypeEquality::Different, _) | (_, TypeEquality::Different) => TypeEquality::Different,
            (TypeEquality::Same, TypeEquality::Same) => TypeEquality::Same,
            _ => TypeEquality::Undetermined,
        }
    }

    fn of(equal: bool) -> TypeEquality {
        if equal {
            TypeEquality::Same
        } else {
            TypeEquality::Different
        }
    }
}

/// A dotted written path: no arguments, no `?`. The one exception is a text the
/// parser could not read, which is kept whole so it still displays as written.
#[derive(Debug, Clone)]
pub(crate) struct TypePath(String);

impl TypePath {
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    pub(crate) fn leaf(&self) -> &str {
        self.0.last_segment()
    }
}

#[derive(Debug, Clone)]
pub(crate) struct TypeParameter {
    name: String,
}

impl TypeParameter {
    pub(crate) fn name(&self) -> &str {
        &self.name
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Suspension {
    Suspend,
    Regular,
}

#[derive(Debug, Clone)]
pub(crate) struct FunctionType {
    receiver: Option<ResolvedType>,
    parameters: Vec<ResolvedType>,
    returns: ResolvedType,
    suspension: Suspension,
}

impl FunctionType {
    fn map(&self, part: &dyn Fn(&ResolvedType) -> ResolvedType) -> FunctionType {
        FunctionType {
            receiver: self.receiver.as_ref().map(part),
            parameters: self.parameters.iter().map(part).collect(),
            returns: part(&self.returns),
            suspension: self.suspension,
        }
    }

    /// [`ResolvedType::collect_bindings`] over every part, receiver first.
    fn collect_bindings(
        &self,
        written: &FunctionType,
        parameter: &str,
        bindings: &mut Vec<ResolvedType>,
    ) -> bool {
        let same_outline = self.parameters.len() == written.parameters.len()
            && self.receiver.is_some() == written.receiver.is_some();
        let mut parts = self
            .receiver
            .iter()
            .zip(&written.receiver)
            .chain(self.parameters.iter().zip(&written.parameters))
            .chain(std::iter::once((&self.returns, &written.returns)));
        same_outline
            && parts.all(|(declared, part)| part.collect_bindings(declared, parameter, bindings))
    }

    fn same_shape(&self, other: &FunctionType) -> TypeEquality {
        let receivers = match (&self.receiver, &other.receiver) {
            (Some(receiver), Some(theirs)) => receiver.same_part(theirs),
            (None, None) => TypeEquality::Same,
            _ => TypeEquality::Different,
        };
        let outline = TypeEquality::of(
            self.suspension == other.suspension && self.parameters.len() == other.parameters.len(),
        );
        self.parameters
            .iter()
            .zip(&other.parameters)
            .fold(outline.combined(receivers), |equality, (mine, theirs)| {
                equality.combined(mine.same_part(theirs))
            })
            .combined(self.returns.same_part(&other.returns))
    }
}

impl TypeArgument {
    fn map(&self, part: &dyn Fn(&ResolvedType) -> ResolvedType) -> TypeArgument {
        match self {
            TypeArgument::Invariant(value) => TypeArgument::Invariant(part(value)),
            TypeArgument::Out(value) => TypeArgument::Out(part(value)),
            TypeArgument::In(value) => TypeArgument::In(part(value)),
            TypeArgument::Star => TypeArgument::Star,
        }
    }

    /// [`ResolvedType::collect_bindings`] through a projection; a star binds
    /// nothing.
    fn collect_bindings(
        &self,
        declared: &TypeArgument,
        parameter: &str,
        bindings: &mut Vec<ResolvedType>,
    ) -> bool {
        match (declared.projected(), self.projected()) {
            (Some(declared), Some(written)) => {
                written.collect_bindings(declared, parameter, bindings)
            }
            (None, _) | (_, None) => true,
        }
    }

    fn projected(&self) -> Option<&ResolvedType> {
        match self {
            TypeArgument::Invariant(value) | TypeArgument::Out(value) | TypeArgument::In(value) => {
                Some(value)
            }
            TypeArgument::Star => None,
        }
    }

    fn same_argument(&self, other: &TypeArgument) -> TypeEquality {
        match (self, other) {
            (TypeArgument::Invariant(value), TypeArgument::Invariant(theirs))
            | (TypeArgument::Out(value), TypeArgument::Out(theirs))
            | (TypeArgument::In(value), TypeArgument::In(theirs)) => value.same_part(theirs),
            (TypeArgument::Star, TypeArgument::Star) => TypeEquality::Same,
            _ => TypeEquality::Different,
        }
    }
}

// The parts are first read by S3's substitution; until then only tests do.
#[allow(dead_code)]
impl FunctionType {
    pub(crate) fn receiver(&self) -> Option<&ResolvedType> {
        self.receiver.as_ref()
    }

    pub(crate) fn parameters(&self) -> &[ResolvedType] {
        &self.parameters
    }

    pub(crate) fn returns(&self) -> &ResolvedType {
        &self.returns
    }

    pub(crate) fn is_suspend(&self) -> bool {
        self.suspension == Suspension::Suspend
    }
}

#[derive(Debug, Clone)]
pub(crate) enum TypeArgument {
    Invariant(ResolvedType),
    Out(ResolvedType),
    In(ResolvedType),
    Star,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Nullability {
    NonNull,
    Nullable,
}

/// Where a type was written.
#[derive(Debug, Clone, Copy)]
pub(crate) struct TypeScope<'a> {
    pub file: &'a Url,
    pub type_parameters: &'a [String],
}

impl ResolvedType {
    fn from_head(head: TypeHead) -> Self {
        ResolvedType {
            head,
            arguments: Vec::new(),
            nullability: Nullability::NonNull,
        }
    }

    pub(crate) fn from_declaration_text(text: &str, scope: &TypeScope) -> ResolvedType {
        let mut parser = TypeParser::new(text, *scope);
        match parser.parse_type() {
            Some(parsed) if parser.at_end() => parsed,
            _ => Self::as_written(text, scope.file),
        }
    }

    /// Lowers a type node structurally. A shape the lowering does not model
    /// keeps its text, as an unreadable declaration text does.
    pub(crate) fn from_syntax(node: Node<'_>, bytes: &[u8], scope: &TypeScope) -> ResolvedType {
        let is_suspend = std::iter::successors(node.prev_named_sibling(), |sibling| {
            sibling.prev_named_sibling()
        })
        .find(|sibling| !sibling.is_extra())
        .is_some_and(|sibling| says_suspend(sibling, bytes));
        let lowering = SyntaxLowering {
            bytes,
            scope: *scope,
        };
        lowering
            .lower(node, suspension_of(is_suspend), 0)
            .filter(|_| !node.has_error())
            .unwrap_or_else(|| Self::as_written(node.utf8_text(bytes).unwrap_or(""), scope.file))
    }

    fn as_written(text: &str, file: &Url) -> ResolvedType {
        let trimmed = text.trim();
        let (written, nullability) = match trimmed.strip_suffix('?') {
            Some(stripped) => (stripped, Nullability::Nullable),
            None => (trimmed, Nullability::NonNull),
        };
        ResolvedType {
            nullability,
            ..Self::named(written, file)
        }
    }

    /// A non-null name without arguments: what a literal is typed as.
    pub(crate) fn named(path: &str, scope: &Url) -> ResolvedType {
        Self::from_head(TypeHead::Unresolved {
            written: TypePath(path.to_owned()),
            scope: scope.clone(),
        })
    }

    /// A built-in a literal or an operator has, whatever the file declares
    /// under that name (I1). `name` must be in the built-in table.
    pub(crate) fn intrinsic(name: &str, scope: &Url) -> ResolvedType {
        let package = builtin_package(name);
        debug_assert!(package.is_some(), "{name} is not a Kotlin built-in");
        Self::from_head(TypeHead::Class {
            identity: Box::new(ClassIdentity::new(package.unwrap_or("kotlin"), name)),
            written: TypePath(name.to_owned()),
            scope: scope.clone(),
        })
    }

    /// This head applied to `arguments`.
    pub(crate) fn with_arguments(self, arguments: Vec<TypeArgument>) -> ResolvedType {
        ResolvedType { arguments, ..self }
    }

    pub(crate) fn unknown() -> ResolvedType {
        Self::from_head(TypeHead::Unknown)
    }

    pub(crate) fn without_null(&self) -> ResolvedType {
        ResolvedType {
            nullability: Nullability::NonNull,
            ..self.clone()
        }
    }

    pub(crate) fn nullable(&self) -> ResolvedType {
        ResolvedType {
            nullability: Nullability::Nullable,
            ..self.clone()
        }
    }

    /// The outer value only, never a return or an argument.
    pub(crate) fn is_nullable(&self) -> bool {
        self.nullability == Nullability::Nullable
    }

    pub(crate) fn head(&self) -> &TypeHead {
        &self.head
    }

    pub(crate) fn arguments(&self) -> &[TypeArgument] {
        &self.arguments
    }

    pub(crate) fn function(&self) -> Option<&FunctionType> {
        match &self.head {
            TypeHead::Function(function) => Some(function),
            _ => None,
        }
    }

    pub(crate) fn path(&self) -> Option<&TypePath> {
        match &self.head {
            TypeHead::Unresolved { written, .. } | TypeHead::Class { written, .. } => Some(written),
            _ => None,
        }
    }

    /// The type a value read through argument `index` has. `in` and `*` need
    /// declaration-site bounds, which S1 does not model.
    pub(crate) fn read_argument(&self, index: usize) -> Option<ResolvedType> {
        match self.arguments.get(index)? {
            TypeArgument::Invariant(argument) | TypeArgument::Out(argument) => {
                Some(argument.clone())
            }
            TypeArgument::In(_) | TypeArgument::Star => None,
        }
    }

    /// The file the written name came from; a function type's is its return's.
    pub(crate) fn written_in(&self) -> Option<&Url> {
        match &self.head {
            TypeHead::Unresolved { scope, .. } | TypeHead::Class { scope, .. } => Some(scope),
            TypeHead::Function(function) => function.returns.written_in(),
            TypeHead::TypeParameter(_) | TypeHead::Unknown => None,
        }
    }

    /// This type with every written name `resolve` knows swapped for its
    /// declaration. A name it does not know stays unresolved.
    pub(crate) fn identified(
        &self,
        resolve: &dyn Fn(&str, &Url) -> Option<ClassIdentity>,
    ) -> ResolvedType {
        let inner = |part: &ResolvedType| part.identified(resolve);
        let head = match &self.head {
            TypeHead::Unresolved { written, scope } => match resolve(written.as_str(), scope) {
                Some(identity) => TypeHead::Class {
                    identity: Box::new(identity),
                    written: written.clone(),
                    scope: scope.clone(),
                },
                None => self.head.clone(),
            },
            TypeHead::Function(function) => TypeHead::Function(Box::new(function.map(&inner))),
            TypeHead::Class { .. } | TypeHead::TypeParameter(_) | TypeHead::Unknown => {
                self.head.clone()
            }
        };
        ResolvedType {
            head,
            arguments: self.arguments.iter().map(|one| one.map(&inner)).collect(),
            nullability: self.nullability,
        }
    }

    /// Whether both are the same class applied to the same arguments. The outer
    /// `?` is not compared; an argument's is.
    pub(crate) fn same_type(&self, other: &ResolvedType) -> TypeEquality {
        if self.contains_unknown() || other.contains_unknown() {
            return TypeEquality::Undetermined;
        }
        let heads = match (&self.head, &other.head) {
            (
                TypeHead::Class { identity, .. },
                TypeHead::Class {
                    identity: theirs, ..
                },
            ) => TypeEquality::of(identity == theirs),
            // One name looked up from one source file is one class, indexed or
            // not. A JAR is many files behind one URI.
            (
                TypeHead::Unresolved { written, scope },
                TypeHead::Unresolved {
                    written: their_written,
                    scope: their_scope,
                },
            ) if written.as_str() == their_written.as_str()
                && scope == their_scope
                && scope.scheme() == "file" =>
            {
                TypeEquality::Same
            }
            (TypeHead::TypeParameter(parameter), TypeHead::TypeParameter(theirs)) => {
                TypeEquality::of(parameter.name() == theirs.name())
            }
            (TypeHead::Function(function), TypeHead::Function(theirs)) => {
                function.same_shape(theirs)
            }
            (TypeHead::Class { .. }, TypeHead::TypeParameter(_))
            | (TypeHead::TypeParameter(_), TypeHead::Class { .. }) => TypeEquality::Different,
            _ => TypeEquality::Undetermined,
        };
        if self.arguments.len() != other.arguments.len() {
            return heads.combined(TypeEquality::Undetermined);
        }
        self.arguments
            .iter()
            .zip(&other.arguments)
            .fold(heads, |equality, (argument, theirs)| {
                equality.combined(argument.same_argument(theirs))
            })
    }

    /// [`Self::same_type`] including the outer `?`, as a nested position needs.
    fn same_part(&self, other: &ResolvedType) -> TypeEquality {
        self.same_type(other)
            .combined(TypeEquality::of(self.nullability == other.nullability))
    }

    /// The least type both fit, only where that is trivial: one type, nullable
    /// if either side is. A common supertype is not computed.
    pub(crate) fn join(&self, other: &ResolvedType) -> ResolvedType {
        match self.same_type(other) {
            TypeEquality::Same if other.is_nullable() => self.nullable(),
            TypeEquality::Same => self.clone(),
            TypeEquality::Different | TypeEquality::Undetermined => Self::unknown(),
        }
    }

    /// Whether any part of the type, not only its head, is [`TypeHead::Unknown`].
    pub(crate) fn contains_unknown(&self) -> bool {
        let in_head = match &self.head {
            TypeHead::Unknown => true,
            TypeHead::Function(function) => {
                function.returns.contains_unknown()
                    || function
                        .receiver
                        .iter()
                        .chain(&function.parameters)
                        .any(ResolvedType::contains_unknown)
            }
            TypeHead::Unresolved { .. } | TypeHead::Class { .. } | TypeHead::TypeParameter(_) => {
                false
            }
        };
        in_head
            || self.arguments.iter().any(|argument| match argument {
                TypeArgument::Invariant(value)
                | TypeArgument::Out(value)
                | TypeArgument::In(value) => value.contains_unknown(),
                TypeArgument::Star => false,
            })
    }

    /// The type `parameter` stands for when `declared`, which mentions it, is
    /// matched against this type: heads and arguments are walked in
    /// parallel, and each bound part keeps the file it was written in.
    /// `None` when a head differs (compare identified types), the parameter
    /// meets two different types, or it does not occur.
    pub(crate) fn bound_argument(
        &self,
        declared: &ResolvedType,
        parameter: &str,
    ) -> Option<ResolvedType> {
        let mut bindings = Vec::new();
        if !self.collect_bindings(declared, parameter, &mut bindings) {
            return None;
        }
        let (first, others) = bindings.split_first()?;
        let bindings_agree = others
            .iter()
            .all(|other| first.same_part(other) == TypeEquality::Same);
        bindings_agree.then(|| first.clone())
    }

    /// Pushes what `parameter` meets in `declared` onto `bindings`; `false`
    /// when this type does not have `declared`'s shape.
    fn collect_bindings(
        &self,
        declared: &ResolvedType,
        parameter: &str,
        bindings: &mut Vec<ResolvedType>,
    ) -> bool {
        match &declared.head {
            TypeHead::TypeParameter(type_parameter) => {
                if type_parameter.name() == parameter {
                    // `T?` met by `Apple?` binds `T` to `Apple`.
                    let bound = if declared.is_nullable() {
                        self.without_null()
                    } else {
                        self.clone()
                    };
                    bindings.push(bound);
                }
                true
            }
            TypeHead::Function(function) => match &self.head {
                TypeHead::Function(theirs) => {
                    function.collect_bindings(theirs, parameter, bindings)
                }
                _ => false,
            },
            TypeHead::Unknown => false,
            TypeHead::Unresolved { .. } | TypeHead::Class { .. } => {
                let declared_head = Self::from_head(declared.head.clone());
                let same_head = declared_head.same_type(&Self::from_head(self.head.clone()))
                    == TypeEquality::Same;
                let binds_nothing_below = declared.arguments.is_empty();
                let same_arity = declared.arguments.len() == self.arguments.len();
                same_head
                    && (binds_nothing_below
                        || same_arity
                            && declared.arguments.iter().zip(&self.arguments).all(
                                |(declared_argument, argument)| {
                                    argument.collect_bindings(
                                        declared_argument,
                                        parameter,
                                        bindings,
                                    )
                                },
                            ))
            }
        }
    }

    /// S1 bridge, deleted in S5: the type as text.
    pub(crate) fn as_type_str(&self) -> String {
        self.to_string()
    }

    /// S1 bridge, deleted in S5: the type's dotted name, no arguments, no `?`.
    pub(crate) fn type_path(&self) -> String {
        self.to_string().dotted_ident_prefix()
    }

    /// S1 bridge, deleted in S5: the file whose imports and package resolve
    /// the written name, which is not the call site for an inferred receiver.
    pub(crate) fn declaring_uri_or<'a>(&'a self, fallback: &'a Url) -> &'a Url {
        self.written_in().unwrap_or(fallback)
    }

    /// S1 bridge, deleted in S5: [`Self::declaring_uri_or`], except that a
    /// `jar:` file has no imports to resolve against, so the caller's scope stays.
    pub(crate) fn resolution_scope<'a>(&'a self, caller: &'a Url) -> &'a Url {
        let declaring = self.declaring_uri_or(caller);
        if declaring.scheme() == "file" {
            declaring
        } else {
            caller
        }
    }

    /// The head alone, non-null and without arguments.
    pub(crate) fn bare(&self) -> Option<ResolvedType> {
        match &self.head {
            TypeHead::Unresolved { written, scope } => {
                let name = written.as_str().dotted_ident_prefix();
                (!name.is_empty()).then(|| Self::named(&name, scope))
            }
            TypeHead::Class { .. } => Some(Self::from_head(self.head.clone())),
            TypeHead::TypeParameter(_) => Some(Self::from_head(self.head.clone())),
            TypeHead::Function(_) | TypeHead::Unknown => None,
        }
    }
}

/// The platforms a Kotlin built-in exists on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Platform {
    Common,
    Jvm,
}

/// A type every Kotlin file sees without an import (I6).
#[derive(Debug, Clone, Copy)]
pub(crate) struct Builtin {
    pub(crate) name: &'static str,
    pub(crate) package: &'static str,
    /// The JVM package of the class a typealias names (`kotlin.Exception` is
    /// `java.lang.Exception`): the same class when written that way.
    pub(crate) jvm_package: Option<&'static str>,
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "files carry no source set to gate on yet")
    )]
    pub(crate) platform: Platform,
}

const fn common(name: &'static str, package: &'static str) -> Builtin {
    Builtin {
        name,
        package,
        jvm_package: None,
        platform: Platform::Common,
    }
}

const fn alias(name: &'static str, package: &'static str, jvm_package: &'static str) -> Builtin {
    Builtin {
        jvm_package: Some(jvm_package),
        ..common(name, package)
    }
}

const fn jvm_only(name: &'static str, package: &'static str) -> Builtin {
    Builtin {
        platform: Platform::Jvm,
        ..common(name, package)
    }
}

/// The one built-in name-to-package table: `class_identity`, `intrinsic` and
/// the default-import checks all read it. A typealias is listed under its
/// Kotlin package.
///
/// shortcut: `Platform::Jvm` names resolve on every platform, since files
/// carry no source set yet; upgrade when they do.
pub(crate) const KOTLIN_BUILTINS: &[Builtin] = &[
    common("Annotation", "kotlin"),
    common("Any", "kotlin"),
    common("Array", "kotlin"),
    common("Boolean", "kotlin"),
    common("BooleanArray", "kotlin"),
    common("Byte", "kotlin"),
    common("ByteArray", "kotlin"),
    common("Char", "kotlin"),
    common("CharArray", "kotlin"),
    common("CharSequence", "kotlin"),
    common("Cloneable", "kotlin"),
    common("Comparable", "kotlin"),
    common("Double", "kotlin"),
    common("DoubleArray", "kotlin"),
    common("Enum", "kotlin"),
    common("Float", "kotlin"),
    common("FloatArray", "kotlin"),
    common("Function", "kotlin"),
    common("Int", "kotlin"),
    common("IntArray", "kotlin"),
    common("Lazy", "kotlin"),
    common("Long", "kotlin"),
    common("LongArray", "kotlin"),
    common("Nothing", "kotlin"),
    common("Number", "kotlin"),
    common("Pair", "kotlin"),
    common("Result", "kotlin"),
    common("Short", "kotlin"),
    common("ShortArray", "kotlin"),
    common("String", "kotlin"),
    common("Throwable", "kotlin"),
    common("Triple", "kotlin"),
    common("UByte", "kotlin"),
    common("UByteArray", "kotlin"),
    common("UInt", "kotlin"),
    common("UIntArray", "kotlin"),
    common("ULong", "kotlin"),
    common("ULongArray", "kotlin"),
    common("UShort", "kotlin"),
    common("UShortArray", "kotlin"),
    common("Unit", "kotlin"),
    alias("ArithmeticException", "kotlin", "java.lang"),
    alias("AssertionError", "kotlin", "java.lang"),
    alias("AutoCloseable", "kotlin", "java.lang"),
    alias("ClassCastException", "kotlin", "java.lang"),
    alias("Error", "kotlin", "java.lang"),
    alias("Exception", "kotlin", "java.lang"),
    alias("IllegalArgumentException", "kotlin", "java.lang"),
    alias("IllegalStateException", "kotlin", "java.lang"),
    alias("IndexOutOfBoundsException", "kotlin", "java.lang"),
    alias("NullPointerException", "kotlin", "java.lang"),
    alias("NumberFormatException", "kotlin", "java.lang"),
    alias("RuntimeException", "kotlin", "java.lang"),
    alias("UnsupportedOperationException", "kotlin", "java.lang"),
    alias("Comparator", "kotlin", "java.util"),
    alias("ConcurrentModificationException", "kotlin", "java.util"),
    alias("NoSuchElementException", "kotlin", "java.util"),
    common("Collection", "kotlin.collections"),
    common("Iterable", "kotlin.collections"),
    common("Iterator", "kotlin.collections"),
    common("List", "kotlin.collections"),
    common("ListIterator", "kotlin.collections"),
    common("Map", "kotlin.collections"),
    common("Map.Entry", "kotlin.collections"),
    common("MutableCollection", "kotlin.collections"),
    common("MutableIterable", "kotlin.collections"),
    common("MutableIterator", "kotlin.collections"),
    common("MutableList", "kotlin.collections"),
    common("MutableListIterator", "kotlin.collections"),
    common("MutableMap", "kotlin.collections"),
    common("MutableMap.MutableEntry", "kotlin.collections"),
    common("MutableSet", "kotlin.collections"),
    common("Set", "kotlin.collections"),
    alias("ArrayList", "kotlin.collections", "java.util"),
    alias("HashMap", "kotlin.collections", "java.util"),
    alias("HashSet", "kotlin.collections", "java.util"),
    alias("LinkedHashMap", "kotlin.collections", "java.util"),
    alias("LinkedHashSet", "kotlin.collections", "java.util"),
    common("Sequence", "kotlin.sequences"),
    common("MatchResult", "kotlin.text"),
    common("Regex", "kotlin.text"),
    alias("Appendable", "kotlin.text", "java.lang"),
    alias("StringBuilder", "kotlin.text", "java.lang"),
    common("CharProgression", "kotlin.ranges"),
    common("CharRange", "kotlin.ranges"),
    common("ClosedRange", "kotlin.ranges"),
    common("IntProgression", "kotlin.ranges"),
    common("IntRange", "kotlin.ranges"),
    common("LongProgression", "kotlin.ranges"),
    common("LongRange", "kotlin.ranges"),
    jvm_only("Class", "java.lang"),
    jvm_only("Object", "java.lang"),
    jvm_only("Runnable", "java.lang"),
    jvm_only("Thread", "java.lang"),
];

/// The packages every Kotlin file star-imports by default, with the platform
/// that adds them. `kotlin.math` is not one.
pub(crate) const DEFAULT_IMPORT_PACKAGES: &[(&str, Platform)] = &[
    ("kotlin", Platform::Common),
    ("kotlin.annotation", Platform::Common),
    ("kotlin.collections", Platform::Common),
    ("kotlin.comparisons", Platform::Common),
    ("kotlin.io", Platform::Common),
    ("kotlin.ranges", Platform::Common),
    ("kotlin.sequences", Platform::Common),
    ("kotlin.text", Platform::Common),
    ("kotlin.jvm", Platform::Jvm),
    ("java.lang", Platform::Jvm),
];

/// Whether names declared directly in `package` need no import.
pub(crate) fn is_default_import_package(package: &str) -> bool {
    DEFAULT_IMPORT_PACKAGES
        .iter()
        .any(|(default_package, _)| *default_package == package)
}

/// The built-in `name` (a dotted path for a nested one, `Map.Entry`).
pub(crate) fn builtin(name: &str) -> Option<&'static Builtin> {
    KOTLIN_BUILTINS.iter().find(|builtin| builtin.name == name)
}

/// What a final `kotlin` built-in is a subtype of besides `Any`; no other
/// class can be. `None` for a built-in that other classes may extend.
pub(crate) fn final_builtin_supertypes(name: &str) -> Option<&'static [&'static str]> {
    Some(match name {
        "String" => &["Comparable", "CharSequence"],
        "Int" | "Long" | "Short" | "Byte" | "Double" | "Float" => &["Number", "Comparable"],
        "Char" | "Boolean" => &["Comparable"],
        "Unit" => &[],
        // shortcut: their JVM `java.io.Serializable` supertype is not listed;
        // add it when a parameter of that type must take a pair.
        "Pair" | "Triple" => &[],
        _ => return None,
    })
}

/// The package of a type visible without an import.
pub(crate) fn builtin_package(name: &str) -> Option<&'static str> {
    builtin(name).map(|builtin| builtin.package)
}

/// Whether the outer head of `text` is a function type. Reads a leading type
/// only, so a default value after a parameter's type does not matter.
pub(crate) fn is_function_type(text: &str) -> bool {
    Url::parse("file:///").is_ok_and(|file| {
        let scope = TypeScope {
            file: &file,
            type_parameters: &[],
        };
        TypeParser::new(text, scope)
            .parse_type()
            .is_some_and(|parsed| parsed.function().is_some())
    })
}

impl fmt::Display for ResolvedType {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let TypeHead::Function(function) = &self.head {
            return match self.nullability {
                Nullability::Nullable => write!(formatter, "({function})?"),
                Nullability::NonNull => write!(formatter, "{function}"),
            };
        }
        match &self.head {
            TypeHead::Unresolved { written, .. } | TypeHead::Class { written, .. } => {
                formatter.write_str(written.as_str())?
            }
            TypeHead::TypeParameter(parameter) => formatter.write_str(parameter.name())?,
            TypeHead::Unknown | TypeHead::Function(_) => formatter.write_str("…")?,
        }
        if !self.arguments.is_empty() {
            formatter.write_str("<")?;
            write_separated(formatter, &self.arguments)?;
            formatter.write_str(">")?;
        }
        if self.is_nullable() {
            formatter.write_str("?")?;
        }
        Ok(())
    }
}

impl fmt::Display for FunctionType {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_suspend() {
            formatter.write_str("suspend ")?;
        }
        match &self.receiver {
            Some(receiver) if receiver.function().is_some() && !receiver.is_nullable() => {
                write!(formatter, "({receiver}).")?;
            }
            Some(receiver) => write!(formatter, "{receiver}.")?,
            None => {}
        }
        formatter.write_str("(")?;
        write_separated(formatter, &self.parameters)?;
        write!(formatter, ") -> {}", self.returns)
    }
}

impl fmt::Display for TypeArgument {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TypeArgument::Invariant(argument) => write!(formatter, "{argument}"),
            TypeArgument::Out(argument) => write!(formatter, "out {argument}"),
            TypeArgument::In(argument) => write!(formatter, "in {argument}"),
            TypeArgument::Star => formatter.write_str("*"),
        }
    }
}

fn write_separated<T: fmt::Display>(
    formatter: &mut fmt::Formatter<'_>,
    items: &[T],
) -> fmt::Result {
    for (index, item) in items.iter().enumerate() {
        if index > 0 {
            formatter.write_str(", ")?;
        }
        write!(formatter, "{item}")?;
    }
    Ok(())
}

/// Recursive descent over the written type grammar. `None` means "not a type
/// this parser reads".
struct TypeParser<'a> {
    rest: &'a str,
    scope: TypeScope<'a>,
    nesting: usize,
}

impl<'a> TypeParser<'a> {
    fn new(text: &'a str, scope: TypeScope<'a>) -> Self {
        TypeParser {
            rest: text,
            scope,
            nesting: 0,
        }
    }

    fn at_end(&self) -> bool {
        skip_trivia(self.rest).is_empty()
    }

    fn peek(&self, token: &str) -> bool {
        skip_trivia(self.rest).starts_with(token)
    }

    fn eat(&mut self, token: &str) -> bool {
        let Some(after) = skip_trivia(self.rest).strip_prefix(token) else {
            return false;
        };
        self.rest = after;
        true
    }

    fn eat_keyword(&mut self, keyword: &str) -> bool {
        let Some(after) = skip_trivia(self.rest).strip_prefix(keyword) else {
            return false;
        };
        if after.starts_with(is_identifier_char) {
            return false;
        }
        self.rest = after;
        true
    }

    fn identifier(&mut self) -> Option<&'a str> {
        let text = skip_trivia(self.rest);
        let length = match text.strip_prefix('`') {
            Some(quoted) => quoted.find('`')? + 2,
            None => text
                .find(|char| !is_identifier_char(char))
                .unwrap_or(text.len()),
        };
        if length == 0 {
            return None;
        }
        let (identifier, after) = text.split_at(length);
        self.rest = after;
        Some(identifier)
    }

    fn skip_annotations(&mut self) -> Option<()> {
        while self.eat("@") {
            self.identifier()?;
            while self.rest.starts_with('.') || self.rest.starts_with(':') {
                self.rest = &self.rest[1..];
                self.identifier()?;
            }
            // Only an adjacent `(` is an argument list; `@Composable () -> Unit`
            // is a function type.
            if self.rest.starts_with('(') {
                self.rest = after_argument_list(self.rest)?;
            }
        }
        Some(())
    }

    fn parse_type(&mut self) -> Option<ResolvedType> {
        if self.nesting >= MAX_TYPE_NESTING {
            return None;
        }
        self.nesting += 1;
        let parsed = self.parse_nested_type();
        self.nesting -= 1;
        parsed
    }

    fn parse_nested_type(&mut self) -> Option<ResolvedType> {
        self.skip_annotations()?;
        let suspension = if self.eat_keyword("suspend") {
            Suspension::Suspend
        } else {
            Suspension::Regular
        };
        self.skip_annotations()?;
        let mut parsed = if self.eat("(") {
            self.parenthesized(suspension)?
        } else {
            self.user_type()?
        };
        while self.eat("?") {
            parsed = parsed.nullable();
        }
        if self.eat("&") {
            self.eat_keyword("Any").then_some(())?;
            parsed = ResolvedType::unknown();
        }
        if self.peek(".") {
            self.eat(".");
            self.eat("(").then_some(())?;
            let parameters = self.parameters()?;
            parsed = self.function(Some(parsed), parameters, suspension)?;
        }
        let dangling_suspend = suspension == Suspension::Suspend && parsed.function().is_none();
        (!dangling_suspend).then_some(parsed)
    }

    /// After `(`: a parameter list when `->` follows, else a grouped type.
    fn parenthesized(&mut self, suspension: Suspension) -> Option<ResolvedType> {
        let mut items = self.parameters()?;
        if self.peek("->") {
            return self.function(None, items, suspension);
        }
        let grouped = items.pop()?;
        items.is_empty().then_some(grouped)
    }

    /// The comma-separated types up to and including `)`.
    fn parameters(&mut self) -> Option<Vec<ResolvedType>> {
        let mut parameters = Vec::new();
        while !self.eat(")") {
            self.skip_parameter_name();
            parameters.push(self.parse_type()?);
            if !self.eat(",") {
                self.eat(")").then_some(())?;
                break;
            }
        }
        Some(parameters)
    }

    fn skip_parameter_name(&mut self) {
        let before = self.rest;
        let is_named = self.identifier().is_some() && self.eat(":");
        if !is_named {
            self.rest = before;
        }
    }

    fn function(
        &mut self,
        receiver: Option<ResolvedType>,
        parameters: Vec<ResolvedType>,
        suspension: Suspension,
    ) -> Option<ResolvedType> {
        self.eat("->").then_some(())?;
        let returns = self.parse_type()?;
        Some(ResolvedType::from_head(TypeHead::Function(Box::new(
            FunctionType {
                receiver,
                parameters,
                returns,
                suspension,
            },
        ))))
    }

    fn user_type(&mut self) -> Option<ResolvedType> {
        let mut path = self.identifier()?.to_owned();
        let mut arguments = Vec::new();
        loop {
            if self.eat("<") {
                arguments = self.type_arguments()?;
            }
            let before = self.rest;
            if !self.eat(".") {
                break;
            }
            let Some(segment) = self.identifier() else {
                // `.(` starts a receiver function type.
                self.rest = before;
                break;
            };
            // `Outer<A>.Inner` would drop `A`; keep the text whole instead.
            arguments.is_empty().then_some(())?;
            path.push('.');
            path.push_str(segment);
        }
        Some(named_type(path, arguments, &self.scope))
    }

    fn type_arguments(&mut self) -> Option<Vec<TypeArgument>> {
        let mut arguments = Vec::new();
        while !self.eat(">") {
            let argument = if self.eat("*") {
                TypeArgument::Star
            } else if self.eat_keyword("in") {
                TypeArgument::In(self.parse_type()?)
            } else if self.eat_keyword("out") {
                TypeArgument::Out(self.parse_type()?)
            } else {
                TypeArgument::Invariant(self.parse_type()?)
            };
            arguments.push(argument);
            if !self.eat(",") {
                self.eat(">").then_some(())?;
                break;
            }
        }
        Some(arguments)
    }
}

/// A written name with its arguments, as either lowering reads it.
fn named_type(path: String, arguments: Vec<TypeArgument>, scope: &TypeScope) -> ResolvedType {
    if scope.type_parameters.contains(&path) {
        return ResolvedType {
            arguments,
            ..ResolvedType::from_head(TypeHead::TypeParameter(TypeParameter { name: path }))
        };
    }
    if let Some(function) = function_from_arity_name(&path, &arguments) {
        return function;
    }
    ResolvedType {
        arguments,
        ..ResolvedType::named(&path, scope.file)
    }
}

struct SyntaxLowering<'a> {
    bytes: &'a [u8],
    scope: TypeScope<'a>,
}

impl SyntaxLowering<'_> {
    fn lower(&self, node: Node<'_>, suspension: Suspension, depth: usize) -> Option<ResolvedType> {
        if depth >= MAX_TYPE_NESTING {
            return None;
        }
        match node.kind() {
            KIND_USER_TYPE => self.user_type(node, depth),
            KIND_NULLABLE_TYPE => Some(self.wrapped(node, suspension, depth)?.nullable()),
            KIND_PARENTHESIZED_TYPE | KIND_RECEIVER_TYPE => self.wrapped(node, suspension, depth),
            KIND_FUNCTION_TYPE => self.function_type(node, suspension, depth),
            KIND_NOT_NULLABLE_TYPE => Some(ResolvedType::unknown()),
            _ => None,
        }
    }

    /// The single type inside a wrapper node; its `suspend` sits beside it.
    fn wrapped(
        &self,
        node: Node<'_>,
        suspension: Suspension,
        depth: usize,
    ) -> Option<ResolvedType> {
        self.types_in(node, suspension, depth)?.pop()
    }

    /// Every type among `node`'s children, each with the `suspend` written
    /// before it (`outer` for the first).
    fn types_in(
        &self,
        node: Node<'_>,
        outer: Suspension,
        depth: usize,
    ) -> Option<Vec<ResolvedType>> {
        let mut suspension = outer;
        let mut types = Vec::new();
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            match child.kind() {
                KIND_TYPE_MODIFIERS => {
                    if says_suspend(child, self.bytes) {
                        suspension = Suspension::Suspend;
                    }
                }
                KIND_USER_TYPE
                | KIND_NULLABLE_TYPE
                | KIND_PARENTHESIZED_TYPE
                | KIND_FUNCTION_TYPE
                | KIND_NOT_NULLABLE_TYPE => {
                    types.push(self.lower(child, suspension, depth + 1)?);
                    suspension = Suspension::Regular;
                }
                _ => {}
            }
        }
        Some(types)
    }

    fn user_type(&self, node: Node<'_>, depth: usize) -> Option<ResolvedType> {
        let mut path = String::new();
        let mut arguments = Vec::new();
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            match child.kind() {
                KIND_TYPE_IDENT => {
                    arguments.is_empty().then_some(())?;
                    if !path.is_empty() {
                        path.push('.');
                    }
                    path.push_str(child.utf8_text(self.bytes).ok()?);
                }
                KIND_TYPE_ARGS => arguments = self.type_arguments(child, depth)?,
                _ => {}
            }
        }
        (!path.is_empty()).then(|| named_type(path, arguments, &self.scope))
    }

    fn type_arguments(&self, node: Node<'_>, depth: usize) -> Option<Vec<TypeArgument>> {
        node.children_of_kind(KIND_TYPE_PROJECTION)
            .into_iter()
            .map(|projection| {
                let variance = projection
                    .first_child_of_kind("type_projection_modifiers")
                    .and_then(|modifiers| modifiers.first_child_of_kind(KIND_VARIANCE_MODIFIER))
                    .and_then(|modifier| modifier.utf8_text(self.bytes).ok());
                let Some(argument) = self.wrapped(projection, Suspension::Regular, depth) else {
                    let is_star = projection.utf8_text(self.bytes).ok()?.trim() == "*";
                    return is_star.then_some(TypeArgument::Star);
                };
                Some(match variance {
                    Some("in") => TypeArgument::In(argument),
                    Some("out") => TypeArgument::Out(argument),
                    _ => TypeArgument::Invariant(argument),
                })
            })
            .collect()
    }

    fn function_type(
        &self,
        node: Node<'_>,
        suspension: Suspension,
        depth: usize,
    ) -> Option<ResolvedType> {
        let receiver = match node.first_child_of_kind(KIND_RECEIVER_TYPE) {
            Some(receiver) => Some(self.lower(receiver, Suspension::Regular, depth + 1)?),
            None => None,
        };
        let parameter_list = node.first_child_of_kind(KIND_FUNCTION_TYPE_PARAMS)?;
        let mut parameters = Vec::new();
        let mut suspension_of_next = Suspension::Regular;
        let mut cursor = parameter_list.walk();
        for child in parameter_list.named_children(&mut cursor) {
            if child.is_extra() {
                continue;
            }
            if child.kind() == KIND_TYPE_MODIFIERS {
                if says_suspend(child, self.bytes) {
                    suspension_of_next = Suspension::Suspend;
                }
                continue;
            }
            parameters.push(if child.kind() == KIND_PARAMETER {
                self.wrapped(child, Suspension::Regular, depth)?
            } else {
                self.lower(child, suspension_of_next, depth + 1)?
            });
            suspension_of_next = Suspension::Regular;
        }
        // The return type is the last type child; the parameter list and
        // receiver are not type kinds.
        let returns = self.wrapped(node, Suspension::Regular, depth)?;
        Some(ResolvedType::from_head(TypeHead::Function(Box::new(
            FunctionType {
                receiver,
                parameters,
                returns,
                suspension,
            },
        ))))
    }
}

fn says_suspend(modifiers: Node<'_>, bytes: &[u8]) -> bool {
    modifiers.kind() == KIND_TYPE_MODIFIERS
        && modifiers
            .utf8_text(bytes)
            .is_ok_and(|text| text.split_whitespace().any(|word| word == "suspend"))
}

fn suspension_of(is_suspend: bool) -> Suspension {
    if is_suspend {
        Suspension::Suspend
    } else {
        Suspension::Regular
    }
}

/// `Function2<A, B, R>` written out is the same type as `(A, B) -> R`.
fn function_from_arity_name(path: &str, arguments: &[TypeArgument]) -> Option<ResolvedType> {
    let name = path.strip_prefix("kotlin.").unwrap_or(path);
    let arity: usize = name.strip_prefix("Function")?.parse().ok()?;
    if arguments.len() != arity.checked_add(1)? {
        return None;
    }
    let mut parameters = arguments
        .iter()
        .map(|argument| match argument {
            TypeArgument::Invariant(value) | TypeArgument::Out(value) | TypeArgument::In(value) => {
                Some(value.clone())
            }
            TypeArgument::Star => None,
        })
        .collect::<Option<Vec<_>>>()?;
    let returns = parameters.pop()?;
    Some(ResolvedType::from_head(TypeHead::Function(Box::new(
        FunctionType {
            receiver: None,
            parameters,
            returns,
            suspension: Suspension::Regular,
        },
    ))))
}

/// `text` past any whitespace and comments. Block comments nest in Kotlin; an
/// unterminated one is left in place, so the parse fails.
fn skip_trivia(text: &str) -> &str {
    let mut rest = text.trim_start();
    loop {
        let after = if let Some(line_comment) = rest.strip_prefix("//") {
            line_comment.find('\n').map(|end| &line_comment[end..])
        } else {
            after_block_comment(rest)
        };
        let Some(after) = after else { return rest };
        rest = after.trim_start();
    }
}

fn after_block_comment(text: &str) -> Option<&str> {
    let mut rest = text.strip_prefix("/*")?;
    let mut open_comments = 1usize;
    while open_comments > 0 {
        if let Some(after) = rest.strip_prefix("*/") {
            open_comments -= 1;
            rest = after;
        } else if let Some(after) = rest.strip_prefix("/*") {
            open_comments += 1;
            rest = after;
        } else {
            let mut chars = rest.chars();
            chars.next()?;
            rest = chars.as_str();
        }
    }
    Some(rest)
}

/// `text`, which starts at `(`, past the matching `)`. Parentheses inside
/// string or char literals and comments do not count.
fn after_argument_list(text: &str) -> Option<&str> {
    let mut rest = text;
    let mut open_parentheses = 0usize;
    loop {
        if let Some(after) = after_block_comment(rest) {
            rest = after;
            continue;
        }
        let mut chars = rest.chars();
        let char = chars.next()?;
        rest = chars.as_str();
        match char {
            '(' => open_parentheses += 1,
            ')' => {
                open_parentheses = open_parentheses.checked_sub(1)?;
                if open_parentheses == 0 {
                    return Some(rest);
                }
            }
            '"' | '\'' => rest = after_literal(rest, char)?,
            _ => {}
        }
    }
}

/// `text` past the closing `quote`, honouring `\` escapes.
fn after_literal(text: &str, quote: char) -> Option<&str> {
    let mut chars = text.chars();
    while let Some(char) = chars.next() {
        if char == '\\' {
            chars.next()?;
        } else if char == quote {
            return Some(chars.as_str());
        }
    }
    None
}

fn is_identifier_char(char: char) -> bool {
    char.is_alphanumeric() || char == '_'
}

#[cfg(test)]
#[path = "kotlin_type_tests.rs"]
pub(super) mod tests;
