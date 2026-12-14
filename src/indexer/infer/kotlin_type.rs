//! The structured Kotlin type of the CST engine: head, arguments, nullability.
//!
//! Holds the only type-string parser of the CST domain, used where no tree
//! exists (index and sidecar declaration text). Everything here is pure.

// Consumers arrive with the following S1 commits; removed once they land.
#![cfg_attr(not(test), allow(dead_code))]

use std::fmt;

use tower_lsp::lsp_types::Url;

use crate::StrExt as _;

/// Deepest type nesting the text parser follows before giving up.
const MAX_TYPE_NESTING: usize = 64;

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
    TypeParameter(TypeParameter),
    Function(Box<FunctionType>),
    /// Inference has no answer.
    Unknown,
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
            TypeHead::Unresolved { written, .. } => Some(written),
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

    /// The head alone, non-null and without arguments.
    pub(crate) fn bare(&self) -> Option<ResolvedType> {
        match &self.head {
            TypeHead::Unresolved { written, scope } => {
                let name = written.as_str().dotted_ident_prefix();
                (!name.is_empty()).then(|| Self::named(&name, scope))
            }
            TypeHead::TypeParameter(_) => Some(Self::from_head(self.head.clone())),
            TypeHead::Function(_) | TypeHead::Unknown => None,
        }
    }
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
            TypeHead::Unresolved { written, .. } => formatter.write_str(written.as_str())?,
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
        self.rest.trim_start().is_empty()
    }

    fn peek(&self, token: &str) -> bool {
        self.rest.trim_start().starts_with(token)
    }

    fn eat(&mut self, token: &str) -> bool {
        let Some(after) = self.rest.trim_start().strip_prefix(token) else {
            return false;
        };
        self.rest = after;
        true
    }

    fn eat_keyword(&mut self, keyword: &str) -> bool {
        let Some(after) = self.rest.trim_start().strip_prefix(keyword) else {
            return false;
        };
        if after.starts_with(is_identifier_char) {
            return false;
        }
        self.rest = after;
        true
    }

    fn identifier(&mut self) -> Option<&'a str> {
        let text = self.rest.trim_start();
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
                self.rest = &self.rest[self.rest.find(')')? + 1..];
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
        Some(self.named_type(path, arguments))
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

    fn named_type(&self, path: String, arguments: Vec<TypeArgument>) -> ResolvedType {
        if self.scope.type_parameters.contains(&path) {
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
            ..ResolvedType::named(&path, self.scope.file)
        }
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

fn is_identifier_char(char: char) -> bool {
    char.is_alphanumeric() || char == '_'
}

#[cfg(test)]
#[path = "kotlin_type_tests.rs"]
pub(super) mod tests;
