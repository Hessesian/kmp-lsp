use tower_lsp::lsp_types::Url;

use crate::indexer::live_tree::{lang_for_path, parse_live};
use crate::node_ext::NodeExt as _;
use crate::queries::KIND_VAR_DECL;

use super::{is_function_type, ClassIdentity, ResolvedType, TypeEquality, TypeHead, TypeScope};

fn file() -> Url {
    Url::parse("file:///app/Main.kt").unwrap()
}

fn lower(text: &str) -> ResolvedType {
    lower_with_parameters(text, &[])
}

fn lower_with_parameters(text: &str, type_parameters: &[String]) -> ResolvedType {
    let file = file();
    ResolvedType::from_declaration_text(
        text,
        &TypeScope {
            file: &file,
            type_parameters,
        },
    )
}

pub(super) const ROUND_TRIPS: &[&str] = &[
    "Int",
    "List<Apple>?",
    "kotlin.collections.Map.Entry<String, Apple>",
    "Array<out Apple>",
    "List<*>",
    "Comparator<in T>",
    "(Int) -> String?",
    "((Int) -> String)?",
    "suspend (A) -> B",
    "Child.() -> Unit",
    "(Child.() -> Unit)?",
    "suspend ProducerScope<E>.() -> Unit",
];

#[test]
fn display_round_trips_written_types() {
    for text in ROUND_TRIPS {
        let lowered = lower(text);
        assert_eq!(lowered.to_string(), *text);
        let parsed_structurally = !matches!(lowered.head(), TypeHead::Unresolved { written, .. }
            if written.as_str().contains(['<', '(', ' ']));
        assert!(parsed_structurally, "{text} fell back to written text");
    }
}

#[test]
fn display_normalises_spacing() {
    assert_eq!(lower("Map<String,Int>").to_string(), "Map<String, Int>");
    assert_eq!(
        lower("Map<String,\n    Int>").to_string(),
        "Map<String, Int>"
    );
}

#[test]
fn function_value_nullability_is_outer_only() {
    let nullable_return = lower("(Int) -> String?");
    assert!(!nullable_return.is_nullable());
    assert!(nullable_return.function().unwrap().returns().is_nullable());
    assert!(lower("((Int) -> String)?").is_nullable());
}

#[test]
fn nullable_parenthesises_every_function_shape() {
    assert_eq!(
        lower("Child.() -> Unit").nullable().to_string(),
        "(Child.() -> Unit)?"
    );
    assert_eq!(
        lower("suspend (A) -> B").nullable().to_string(),
        "(suspend (A) -> B)?"
    );
    assert_eq!(lower("((A) -> B)?").without_null().to_string(), "(A) -> B");
}

#[test]
fn function_n_lowers_to_function_head() {
    for text in ["Function1<Int, Unit>", "kotlin.Function1<Int, Unit>"] {
        let lowered = lower(text);
        let function = lowered.function().expect(text);
        assert_eq!(function.parameters().len(), 1);
        assert_eq!(function.parameters()[0].to_string(), "Int");
        assert_eq!(function.returns().to_string(), "Unit");
        assert!(is_function_type(text), "{text}");
    }
    assert!(is_function_type("(Child.() -> Unit)?"));
    assert!(is_function_type("suspend () -> Unit"));
    assert!(is_function_type("@Composable () -> Unit"));
    assert!(is_function_type("() -> Unit = {}"));
    assert!(!is_function_type("Map<String, () -> Unit>"));
    assert!(!is_function_type("Function3Helper"));
}

#[test]
fn type_parameter_needs_the_whole_path() {
    let parameters = ["Widget".to_owned()];
    let bare = lower_with_parameters("Widget?", &parameters);
    assert!(
        matches!(bare.head(), TypeHead::TypeParameter(parameter) if parameter.name() == "Widget")
    );
    let qualified = lower_with_parameters("actual.Widget", &parameters);
    assert!(matches!(qualified.head(), TypeHead::Unresolved { .. }));
}

#[test]
fn read_argument_respects_projection() {
    let read = |text: &str| lower(text).read_argument(0).map(|value| value.to_string());
    assert_eq!(read("Array<out Apple>").as_deref(), Some("Apple"));
    assert_eq!(read("List<Apple?>").as_deref(), Some("Apple?"));
    assert_eq!(read("List<*>"), None);
    assert_eq!(read("Comparator<in T>"), None);
    assert_eq!(read("Int"), None);
}

#[test]
fn bare_keeps_only_the_head() {
    let bare = lower("kotlin.collections.List<Apple>?").bare().unwrap();
    assert_eq!(bare.to_string(), "kotlin.collections.List");
    assert!(lower("(Int) -> Unit").bare().is_none());
}

#[test]
fn definitely_non_null_lowers_to_unknown() {
    assert!(matches!(lower("T & Any").head(), TypeHead::Unknown));
}

#[test]
fn unparseable_declaration_text_displays_as_written() {
    for text in ["List<Apple", "Outer<A>.Inner<B>", "Outer<A>.Inner?"] {
        assert_eq!(lower(&format!("  {text} ")).to_string(), text);
    }
    assert!(lower("Outer<A>.Inner?").is_nullable());
}

#[test]
fn both_lowerings_agree() {
    let file = file();
    let scope = TypeScope {
        file: &file,
        type_parameters: &[],
    };
    let extras = [
        "Map<String, (Int) -> Unit>",
        "(x: Int, y: String) -> Unit",
        "((A) -> B).() -> C",
        "Function1<Int, Unit>",
        "T & Any",
        "a.b.C<D<E>>.F",
    ];
    for text in ROUND_TRIPS.iter().chain(&extras) {
        let source = format!("val x: {text} = TODO()\n");
        let language = lang_for_path("/a.kt").unwrap();
        let document = parse_live(&source, language).unwrap();
        let type_node = document
            .tree
            .root_node()
            .named_child(0)
            .unwrap()
            .first_child_of_kind(KIND_VAR_DECL)
            .and_then(|declaration| {
                declaration.named_child(declaration.named_child_count() as u32 - 1)
            })
            .unwrap_or_else(|| panic!("no type node for {text}"));

        let structural = ResolvedType::from_syntax(type_node, &document.bytes, &scope);
        let textual = ResolvedType::from_declaration_text(text, &scope);

        assert_eq!(structural.to_string(), textual.to_string(), "{text}");
        assert_eq!(structural.is_nullable(), textual.is_nullable(), "{text}");
        assert_eq!(
            std::mem::discriminant(structural.head()),
            std::mem::discriminant(textual.head()),
            "{text}"
        );
    }
}

/// Copilot #361
#[test]
fn annotation_arguments_are_skipped_whole() {
    for text in [
        "@Ann(Nested()) () -> Unit",
        "@Ann(\")\") () -> Unit",
        "@Ann(')', \"\\\")\") () -> Unit",
        "@Ann(/* ) */ 1) () -> Unit",
    ] {
        assert!(is_function_type(text), "{text}");
    }
}

/// Copilot #361: comments are extra nodes anywhere in a type.
#[test]
fn comments_do_not_break_the_syntax_lowering() {
    let file = file();
    let scope = TypeScope {
        file: &file,
        type_parameters: &[],
    };
    let cases = [
        ("(Int, /* why */ String) -> Unit", "(Int, String) -> Unit"),
        ("suspend /* why */ (Int) -> Unit", "suspend (Int) -> Unit"),
        ("List<(Int) /* why */ -> Unit>", "List<(Int) -> Unit>"),
        (
            "(suspend /* why */ () -> Unit, Int) -> Unit",
            "(suspend () -> Unit, Int) -> Unit",
        ),
    ];
    for (written, expected) in cases {
        let source = format!("val x: {written} = TODO()\n");
        let document = parse_live(&source, lang_for_path("/a.kt").unwrap()).unwrap();
        let type_node = crate::indexer::walk::descendants(document.tree.root_node())
            .find(|node| node.kind() == KIND_VAR_DECL)
            .and_then(|declaration| {
                let mut cursor = declaration.walk();
                let last = declaration
                    .named_children(&mut cursor)
                    .filter(|child| !child.is_extra())
                    .last();
                last
            })
            .unwrap_or_else(|| panic!("no type node for {written}"));
        let lowered = ResolvedType::from_syntax(type_node, &document.bytes, &scope);
        assert_eq!(lowered.to_string(), expected, "{written}");
    }
}

/// Resolves `lib.Name`-style test names: a name written in `file` belongs to
/// the package the file is named after, unless `written` carries its own.
fn resolve_by_file(written: &str, scope: &Url) -> Option<ClassIdentity> {
    if written.starts_with("Unindexed") {
        return None;
    }
    let file_name = scope.path().trim_start_matches('/');
    let package = file_name.split('/').next().unwrap_or("");
    Some(ClassIdentity::new(package, written))
}

fn in_package(package: &str, text: &str) -> ResolvedType {
    let file = Url::parse(&format!("file:///{package}/Main.kt")).unwrap();
    ResolvedType::from_declaration_text(
        text,
        &TypeScope {
            file: &file,
            type_parameters: &["T".to_owned()],
        },
    )
}

fn identified(package: &str, text: &str) -> ResolvedType {
    in_package(package, text).identified(&resolve_by_file)
}

#[test]
fn same_type_compares_declarations_not_spelling() {
    use TypeEquality::{Different, Same, Undetermined};
    let cases = [
        (identified("a", "Item"), identified("b", "Item"), Different),
        (identified("a", "Item"), identified("a", "Item?"), Same),
        (
            identified("a", "List<Apple>"),
            identified("a", "List<Banana>"),
            Different,
        ),
        (
            identified("a", "List<Apple>"),
            identified("a", "List<Apple?>"),
            Different,
        ),
        (
            identified("a", "Map<T, *>"),
            identified("a", "Map<T, *>"),
            Same,
        ),
        (
            identified("a", "(Item) -> Unit"),
            identified("a", "(Item) -> Unit"),
            Same,
        ),
        (
            identified("a", "(Item) -> Unit"),
            identified("a", "suspend (Item) -> Unit"),
            Different,
        ),
        (
            identified("a", "List<T & Any>"),
            identified("a", "List<T & Any>"),
            Undetermined,
        ),
        (
            identified("a", "Unindexed"),
            identified("a", "Unindexed"),
            Same,
        ),
        (
            identified("a", "Unindexed"),
            identified("b", "Unindexed"),
            Undetermined,
        ),
        (
            identified("a", "Unindexed"),
            identified("a", "Item"),
            Undetermined,
        ),
    ];
    for (left, right, expected) in cases {
        assert_eq!(left.same_type(&right), expected, "{left} vs {right}");
    }
}

#[test]
fn join_widens_nullability_of_one_type() {
    let apple = identified("a", "Apple");
    assert_eq!(apple.join(&identified("a", "Apple?")).to_string(), "Apple?");
    assert!(matches!(
        apple.join(&identified("a", "Banana")).head(),
        TypeHead::Unknown
    ));
}

/// Every symbol of a JAR shares one URI, and its names have lost their
/// packages: one spelling there is not one class.
#[test]
fn one_spelling_in_a_jar_is_not_one_class() {
    let jar = Url::parse("jar:file:///libs/lib.jar").unwrap();
    let scope = TypeScope {
        file: &jar,
        type_parameters: &[],
    };
    let item = ResolvedType::from_declaration_text("Unindexed", &scope);
    assert_eq!(item.same_type(&item), TypeEquality::Undetermined);
}

#[test]
fn bound_argument_walks_heads_and_arguments_in_parallel() {
    let bound = |declared: &str, written: &str| {
        identified("app", written)
            .bound_argument(&identified("lib", declared), "T")
            .map(|bound| bound.to_string())
    };
    assert_eq!(
        bound("Box<T>", "Box<Apple>"),
        None,
        "lib.Box is not app.Box"
    );
    let same_box = |declared: &str, written: &str| {
        identified("lib", written)
            .bound_argument(&identified("lib", declared), "T")
            .map(|bound| bound.to_string())
    };
    assert_eq!(same_box("Box<T>", "Box<Apple>").as_deref(), Some("Apple"));
    assert_eq!(same_box("Box<T?>", "Box<Apple?>").as_deref(), Some("Apple"));
    assert_eq!(same_box("Pair<T, T>", "Pair<Apple, Banana>"), None);
    assert_eq!(
        same_box("Pair<T, T>", "Pair<Apple, Apple>").as_deref(),
        Some("Apple")
    );
    assert_eq!(same_box("Box<T>", "Other<Apple>"), None);
    assert_eq!(same_box("Box<Box<T>>", "Box<Apple>"), None);
    assert_eq!(same_box("Box<Int>", "Box<Apple>"), None, "T does not occur");
}

#[test]
fn bound_argument_keeps_the_scope_it_was_written_in() {
    let written = identified("lib", "Box<Apple>");
    let bound = written
        .bound_argument(&identified("lib", "Box<T>"), "T")
        .expect("bound");
    assert_eq!(
        bound.same_type(&identified("lib", "Apple")),
        TypeEquality::Same
    );
    assert_eq!(
        bound.same_type(&identified("app", "Apple")),
        TypeEquality::Different
    );
}
