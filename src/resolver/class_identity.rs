//! Which declaration a written type name stands for.

use tower_lsp::lsp_types::{Location, SymbolKind, Url};

use crate::indexer::Indexer;
use crate::kotlin_type::ClassIdentity;
use crate::resolver::find::find_name_scoped_to_container;
use crate::resolver::package::location_package;
use crate::resolver::{
    find_symbol_in_package, resolve_symbol_scoped_only, resolve_type_path_declarations,
    split_package_prefix, ResolveIo,
};
use crate::StrExt as _;

const CLASS_LIKE: [SymbolKind; 5] = [
    SymbolKind::CLASS,
    SymbolKind::INTERFACE,
    SymbolKind::ENUM,
    SymbolKind::OBJECT,
    SymbolKind::STRUCT,
];

/// What the declarations a file sees say about a written name.
enum Visible {
    Nothing,
    OneClass(ClassIdentity),
    /// Different classes, or a declaration with no readable path.
    Unclear,
}

/// The class `written` names in `scope`: the declarations that file sees, when
/// they are all one class, else the Kotlin built-in of that name.
pub(crate) fn class_identity(
    indexer: &Indexer,
    written: &str,
    scope: &Url,
) -> Option<ClassIdentity> {
    let jar_builtin = !has_imports(indexer, scope) && builtin_identity(written).is_some();
    if jar_builtin {
        return builtin_identity(written);
    }
    match visible_class(indexer, written, scope) {
        Visible::OneClass(identity) => Some(identity),
        Visible::Unclear => None,
        Visible::Nothing => builtin_identity(written),
    }
}

/// Whether `scope` has imports to resolve against: a source file, or a sources
/// JAR entry the index parsed. A compiled JAR has none.
fn has_imports(indexer: &Indexer, scope: &Url) -> bool {
    scope.scheme() == "file" || indexer.files.contains_key(scope.as_str())
}

/// A bare root must be in scope at a source file: the type-path walk also
/// falls back to names that file cannot see. A compiled JAR has no imports to
/// check, so its names keep that fallback, which answers only for a name one
/// indexed class has.
fn visible_class(indexer: &Indexer, written: &str, scope: &Url) -> Visible {
    let root = written.split('.').next().unwrap_or(written);
    let is_package_qualified = root.starts_with_lowercase();
    if has_imports(indexer, scope)
        && !is_package_qualified
        && resolve_symbol_scoped_only(indexer, root, scope).is_empty()
    {
        return Visible::Nothing;
    }
    let mut declarations =
        resolve_type_path_declarations(indexer, written, scope, ResolveIo::IndexOnly);
    if is_package_qualified && declarations.is_empty() {
        declarations.extend(package_member(indexer, written));
    }
    declarations.retain(|location| names_a_class(indexer, location));
    let mut identities = declarations
        .iter()
        .map(|location| declared_identity(indexer, location));
    let Some(first) = identities.next() else {
        return Visible::Nothing;
    };
    match first {
        Some(first) if identities.all(|identity| identity.as_ref() == Some(&first)) => {
            Visible::OneClass(first)
        }
        _ => Visible::Unclear,
    }
}

/// `package.Outer.Item` looked up in the package itself, for a file that does
/// not import it.
fn package_member(indexer: &Indexer, written: &str) -> Option<Location> {
    let (package, path) = split_package_prefix(written);
    let mut segments = path.split('.');
    let outer = find_symbol_in_package(indexer, segments.next()?, package?)?;
    segments.try_fold(outer, |declaration, segment| {
        find_name_scoped_to_container(indexer, segment, &declaration)
    })
}

fn declared_identity(indexer: &Indexer, location: &Location) -> Option<ClassIdentity> {
    let package = location_package(indexer, location).unwrap_or_default();
    let path = nested_path(indexer, location)?;
    Some(ClassIdentity::new(&package, &path))
}

/// Whether the declaration at `location` is a class: a function or property of
/// the same name does not shadow a class in a type position.
fn names_a_class(indexer: &Indexer, location: &Location) -> bool {
    let uri = location.uri.as_str();
    if let Some(jar) = indexer.jar_files.get(uri) {
        let symbol = jar.symbols.get(location.range.start.line as usize);
        return symbol.is_some_and(|symbol| CLASS_LIKE.contains(&symbol.kind));
    }
    let Some(file) = indexer.files.get(uri) else {
        return false;
    };
    let declaration = location.range.start;
    file.symbols.iter().any(|symbol| {
        symbol.selection_range.start == declaration && CLASS_LIKE.contains(&symbol.kind)
    })
}

/// `Outer.Item` for the declaration at `location`.
fn nested_path(indexer: &Indexer, location: &Location) -> Option<String> {
    let uri = location.uri.as_str();
    if let Some(jar) = indexer.jar_files.get(uri) {
        // A JAR symbol's line is its index, and it names one outer class.
        let symbol = jar.symbols.get(location.range.start.line as usize)?;
        return Some(match &symbol.container {
            Some(container) if !container.is_empty() => format!("{container}.{}", symbol.name),
            _ => symbol.name.clone(),
        });
    }
    let file = indexer.files.get(uri)?;
    let declaration = location.range.start;
    let mut enclosing: Vec<_> = file
        .symbols
        .iter()
        .filter(|symbol| CLASS_LIKE.contains(&symbol.kind))
        .filter(|symbol| symbol.range.start <= declaration && declaration <= symbol.range.end)
        .collect();
    enclosing.sort_by_key(|symbol| symbol.range.start);
    let names: Vec<&str> = enclosing
        .iter()
        .map(|symbol| symbol.name.as_str())
        .collect();
    (!names.is_empty()).then(|| names.join("."))
}

fn builtin_identity(written: &str) -> Option<ClassIdentity> {
    let (package, name) = split_package_prefix(written);
    let builtin = builtin_package(name)?;
    let names_it = package.is_none_or(|package| package == builtin);
    names_it.then(|| ClassIdentity::new(builtin, name))
}

/// The package of a type visible without an import.
pub(crate) fn builtin_package(name: &str) -> Option<&'static str> {
    Some(match name {
        "Collection"
        | "Iterable"
        | "Iterator"
        | "List"
        | "ListIterator"
        | "Map"
        | "MutableCollection"
        | "MutableIterable"
        | "MutableIterator"
        | "MutableList"
        | "MutableListIterator"
        | "MutableMap"
        | "MutableSet"
        | "Set" => "kotlin.collections",
        "Sequence" => "kotlin.sequences",
        "Appendable" | "MatchResult" | "Regex" => "kotlin.text",
        "CharProgression" | "CharRange" | "ClosedRange" | "IntProgression" | "IntRange"
        | "LongProgression" | "LongRange" => "kotlin.ranges",
        "AutoCloseable"
        | "Class"
        | "Error"
        | "Exception"
        | "IllegalArgumentException"
        | "IllegalStateException"
        | "IndexOutOfBoundsException"
        | "NullPointerException"
        | "Object"
        | "RuntimeException"
        | "Runnable"
        | "StringBuilder"
        | "Thread"
        | "UnsupportedOperationException" => "java.lang",
        "Any" | "Array" | "Boolean" | "BooleanArray" | "Byte" | "ByteArray" | "Char"
        | "CharArray" | "CharSequence" | "Cloneable" | "Comparable" | "Comparator" | "Double"
        | "DoubleArray" | "Enum" | "Float" | "FloatArray" | "Int" | "IntArray" | "Lazy"
        | "Long" | "LongArray" | "Nothing" | "Number" | "Pair" | "Result" | "Short"
        | "ShortArray" | "String" | "Throwable" | "Triple" | "Unit" => "kotlin",
        _ => return None,
    })
}
