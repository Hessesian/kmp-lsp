//! Regression rows of the structured-`ResolvedType` design spec, slice S1.

use tower_lsp::lsp_types::Url;
use tree_sitter::Node;

use crate::indexer::infer::deps::InferDeps as _;
use crate::indexer::infer::CstQuery;
use crate::indexer::live_tree::{parse_live, LiveDoc};
use crate::indexer::Indexer;
use crate::kotlin_type::ClassIdentity;

struct Fixture {
    document: LiveDoc,
    indexer: Indexer,
    uri: Url,
}

impl Fixture {
    /// The file the local's type name was written in.
    fn local_origin(&self, name: &str, occurrence: usize) -> Option<String> {
        let identifier = self.identifier(name, occurrence);
        match crate::indexer::infer_local_type_at(
            name,
            identifier,
            &self.document.bytes,
            &self.indexer,
            &self.uri,
        ) {
            crate::indexer::BindingType::Typed(resolved) => {
                resolved.written_in().map(|file| file.path().to_owned())
            }
            _ => None,
        }
    }

    /// `source` as the open file, with `others` indexed beside it.
    fn beside(others: &[(&str, &str)], source: &str) -> Fixture {
        let fixture = Fixture::new(source);
        for (path, other) in others {
            fixture.indexer.index_content(&file_url(path), other);
        }
        fixture
    }

    fn new(source: &str) -> Fixture {
        let document =
            parse_live(source, tree_sitter_kotlin::LANGUAGE.into()).expect("kotlin parse");
        let indexer = Indexer::new();
        let uri = Url::parse("file:///Regression.kt").unwrap();
        indexer.index_content(&uri, source);
        Fixture {
            document,
            indexer,
            uri,
        }
    }

    fn identifier(&self, name: &str, occurrence: usize) -> Node<'_> {
        crate::indexer::walk::descendants(self.document.tree.root_node())
            .filter(|node| node.kind() == crate::queries::KIND_SIMPLE_IDENT)
            .filter(|node| node.utf8_text(&self.document.bytes) == Ok(name))
            .nth(occurrence)
            .expect("identifier occurrence")
    }

    fn local_type(&self, name: &str, occurrence: usize) -> Option<String> {
        let identifier = self.identifier(name, occurrence);
        match crate::indexer::infer_local_type_at(
            name,
            identifier,
            &self.document.bytes,
            &self.indexer,
            &self.uri,
        ) {
            crate::indexer::BindingType::Typed(resolved) => Some(resolved.to_string()),
            crate::indexer::BindingType::LocalUnknown | crate::indexer::BindingType::NotLocal => {
                None
            }
        }
    }

    fn expression_type(&self, name: &str, occurrence: usize) -> Option<String> {
        CstQuery::new(
            self.identifier(name, occurrence),
            &self.document,
            &self.indexer,
            &self.uri,
        )
        .expr_type()
        .resolved()
        .map(|resolved| resolved.to_string())
    }
}

/// Pins Copilot #338·6223
#[test]
fn parenthesized_nullable_elvis_right_side_stays_nullable() {
    let fixture = Fixture::new(
        "class Apple\n\
         fun use(left: Apple?, right: Apple?) { val item = left ?: (right); item }\n",
    );
    assert_ne!(fixture.local_type("item", 1).as_deref(), Some("Apple"));
}

/// Pins Copilot #339·9377
#[test]
fn for_variable_keeps_nullable_element() {
    let fixture = Fixture::new(
        "class Apple\n\
         fun use(items: List<Apple?>) { for (item in items) { item } }\n",
    );
    assert_eq!(fixture.local_type("item", 1).as_deref(), Some("Apple?"));
}

/// Pins Copilot #339·8218
#[test]
fn safe_call_on_function_valued_member_parenthesises() {
    let fixture = Fixture::new(
        "class Holder<T>(val value: T)\n\
         fun use(holder: Holder<(Int) -> String>?) { val item = holder?.value; item }\n",
    );
    assert_eq!(
        fixture.local_type("item", 1).as_deref(),
        Some("((Int) -> String)?")
    );
}

/// Competing variant of Copilot #339·8218: a receiver function type does not
/// start with `(`.
#[test]
fn safe_cast_to_receiver_function_parenthesises() {
    let fixture = Fixture::new(
        "class Child\n\
         fun use(x: Any) { val item = x as? Child.() -> Unit; item }\n",
    );
    assert_eq!(
        fixture.local_type("item", 1).as_deref(),
        Some("(Child.() -> Unit)?")
    );
}

/// Pins Copilot #339·8173
#[test]
fn qualified_or_projected_iterables_type_their_element() {
    let cases = [
        ("kotlin.collections.List<Apple>", "Apple"),
        ("List<app.Apple>", "app.Apple"),
        ("Array<out Apple>", "Apple"),
    ];
    for (iterable, element) in cases {
        let fixture = Fixture::new(&format!(
            "class Apple\nfun use(items: {iterable}) {{ for (item in items) {{ item }} }}\n"
        ));
        assert_eq!(
            fixture.local_type("item", 1).as_deref(),
            Some(element),
            "{iterable}"
        );
    }
}

/// Competing variant of Copilot #339·8173: a function-typed element has no
/// uppercase leaf.
#[test]
fn iterating_function_typed_elements_types_the_variable() {
    let fixture = Fixture::new(
        "fun use(callbacks: List<(Int) -> Unit>) { for (item in callbacks) { item } }\n",
    );
    assert_eq!(
        fixture.local_type("item", 1).as_deref(),
        Some("(Int) -> Unit")
    );
}

/// Copilot #338·5040
#[test]
fn numeric_default_elvis_types_the_copy() {
    let fixture = Fixture::new("fun use(value: Int?) { val copy = value ?: 0; copy }\n");
    assert_eq!(fixture.local_type("copy", 1).as_deref(), Some("Int"));
}

/// Copilot #339·0957
#[test]
fn qualified_map_entry_destructures() {
    let fixture = Fixture::new(
        "class Apple\n\
         fun use(entry: kotlin.collections.Map.Entry<String, Apple>) {\n\
         \x20   val (key, value) = entry\n\
         \x20   key\n\
         \x20   value\n\
         }\n",
    );
    assert_eq!(fixture.local_type("key", 1).as_deref(), Some("String"));
    assert_eq!(fixture.local_type("value", 1).as_deref(), Some("Apple"));
}

/// An identifier's expression type stays the bare name receivers are looked up
/// by, and a function type has none.
#[test]
fn identifier_expression_type_stays_bare() {
    let fixture = Fixture::new(
        "class Apple\n\
         fun use(items: List<Apple>?, block: (Int) -> Unit) { items; block }\n",
    );
    assert_eq!(fixture.expression_type("items", 1).as_deref(), Some("List"));
    assert_eq!(fixture.expression_type("block", 1), None);
}

impl Fixture {
    fn this_type(&self) -> Option<String> {
        let this = crate::indexer::walk::descendants(self.document.tree.root_node())
            .find(|node| node.kind() == crate::queries::KIND_THIS_EXPR)
            .expect("this expression");
        CstQuery::new(this, &self.document, &self.indexer, &self.uri)
            .expr_type()
            .resolved()
            .map(|resolved| resolved.to_string())
    }
}

/// Pins Copilot #339·8335
#[test]
fn qualified_receiver_sharing_a_type_parameter_name_is_a_class() {
    let fixture = Fixture::new("fun <Widget> actual.Widget.read() { this }\n");
    assert_eq!(fixture.this_type().as_deref(), Some("actual.Widget"));
}

/// Pins Copilot #339·9577
#[test]
fn qualified_receiver_is_not_reanchored_to_an_imported_leaf() {
    let fixture = Fixture::new(
        "import other.Widget\n\
         fun actual.Widget.read() { this.label }\n",
    );
    assert_eq!(fixture.this_type().as_deref(), Some("actual.Widget"));
}

/// Pins the nullable spelling of a type-parameter receiver.
#[test]
fn nullable_type_parameter_receiver_is_a_type_parameter() {
    let fixture = Fixture::new("fun <T> T?.orDefault() { this }\n");
    assert_eq!(fixture.this_type(), None);
}

/// Pins Copilot #337·7063
#[test]
fn receiver_function_member_beats_inherited_extension() {
    let fixture = Fixture::new(
        "open class Base\n\
         class Child : Base() {\n\
         \x20   fun visit(block: Child.() -> Unit) {}\n\
         }\n\
         fun Base.visit(block: (String) -> Unit) {}\n\
         fun use(child: Child) {\n\
         \x20   child.visit {\n\
         \x20       this\n\
         \x20   }\n\
         }\n",
    );
    assert_eq!(fixture.this_type().as_deref(), Some("Child"));
}

/// An annotation on a type argument is not part of the element's name
/// (`List<@JvmSuppressWildcards Apple>`).
#[test]
fn annotated_type_argument_types_the_element() {
    let fixture = Fixture::new(
        "annotation class Ann\n\
         class Apple\n\
         fun use(items: List<@Ann Apple>) { for (item in items) { item } }\n",
    );
    assert_eq!(fixture.local_type("item", 1).as_deref(), Some("Apple"));
}

impl Fixture {
    fn type_of_first(&self, kind: &str) -> Option<String> {
        let node = crate::indexer::walk::descendants(self.document.tree.root_node())
            .find(|node| node.kind() == kind)
            .expect("node of kind");
        CstQuery::new(node, &self.document, &self.indexer, &self.uri)
            .expr_type()
            .resolved()
            .map(|resolved| resolved.to_string())
    }
}

/// Copilot #361: an unknown type must not come back as a name spelled `…`.
#[test]
fn parenthesized_unknown_stays_unknown() {
    let fixture = Fixture::new("fun <T> use(value: T) { val item = (value as (T & Any)) }\n");
    assert_eq!(fixture.type_of_first("parenthesized_expression"), None);
}

/// Copilot #361
#[test]
fn if_with_unknown_branches_stays_unknown() {
    let fixture = Fixture::new(
        "fun <T> use(value: T, flag: Boolean) {\n\
         \x20   val item = if (flag) value as (T & Any) else value as (T & Any)\n\
         }\n",
    );
    assert_eq!(fixture.type_of_first("if_expression"), None);
}

fn indexed(files: &[(&str, &str)]) -> Indexer {
    let indexer = Indexer::new();
    for (path, source) in files {
        indexer.index_content(&file_url(path), source);
    }
    indexer
}

fn file_url(path: &str) -> Url {
    Url::parse(&format!("file://{path}")).unwrap()
}

fn identity(indexer: &Indexer, written: &str, path: &str) -> Option<ClassIdentity> {
    indexer.class_identity(written, &file_url(path))
}

/// Copilot #338·2949, #338·4829
#[test]
fn a_shadowed_builtin_is_another_class() {
    let indexer = indexed(&[
        ("/a/List.kt", "package a\nclass List\n"),
        ("/b/Plain.kt", "package b\nclass Other\n"),
    ]);
    assert_eq!(
        identity(&indexer, "List", "/a/List.kt"),
        Some(ClassIdentity::new("a", "List"))
    );
    assert_eq!(
        identity(&indexer, "List", "/b/Plain.kt"),
        Some(ClassIdentity::new("kotlin.collections", "List"))
    );
    assert_eq!(
        identity(&indexer, "kotlin.collections.List", "/b/Plain.kt"),
        identity(&indexer, "List", "/b/Plain.kt")
    );
}

#[test]
fn nested_classes_keep_their_path() {
    let indexer = indexed(&[
        ("/a/Outer.kt", "package a\nclass Outer { class Item }\n"),
        ("/b/Outer.kt", "package b\nclass Outer { class Item }\n"),
        ("/c/Item.kt", "package c\nclass Item\n"),
    ]);
    assert_eq!(
        identity(&indexer, "Outer.Item", "/a/Outer.kt"),
        Some(ClassIdentity::new("a", "Outer.Item"))
    );
    assert_eq!(
        identity(&indexer, "b.Outer.Item", "/c/Item.kt"),
        Some(ClassIdentity::new("b", "Outer.Item"))
    );
    assert_eq!(
        identity(&indexer, "Item", "/c/Item.kt"),
        Some(ClassIdentity::new("c", "Item"))
    );
}

#[test]
fn one_name_in_two_jars_is_one_class() {
    let indexer = indexed(&[("/app/Use.kt", "package app\nimport lib.Widget\n")]);
    for jar in ["/fake/first.jar", "/fake/second.jar"] {
        crate::indexer::jar::populate_from_symbols(
            &indexer,
            std::path::Path::new(jar),
            &[crate::sidecar::SidecarSymbol {
                name: "Widget".into(),
                kind: "class".into(),
                container: String::new(),
                detail: "class Widget".into(),
                doc: String::new(),
                type_params: vec![],
                extension_receiver_type: String::new(),
                trailing_lambda: false,
                deprecated: false,
                pkg: "lib".into(),
                top_level: true,
                supers: vec![],
            }],
        );
    }
    assert_eq!(
        identity(&indexer, "Widget", "/app/Use.kt"),
        Some(ClassIdentity::new("lib", "Widget"))
    );
}

/// Copilot #338·5829
#[test]
fn every_builtin_name_has_a_package() {
    for name in crate::text_utils::KOTLIN_BUILTIN_TYPES {
        assert!(
            crate::resolver::class_identity::builtin_package(name).is_some(),
            "{name}"
        );
    }
}

/// `a.Item` and `b.Item`, each with a function returning it.
const TWO_ITEMS: &[(&str, &str)] = &[
    (
        "/a/Item.kt",
        "package a\nclass Item\nfun first(): Item? = null\n",
    ),
    (
        "/b/Item.kt",
        "package b\nclass Item\nfun second(): Item = Item()\n",
    ),
];

/// Copilot #338·5912
#[test]
fn elvis_of_same_named_classes_from_two_packages_is_unknown() {
    let fixture = Fixture::beside(
        TWO_ITEMS,
        "import a.first\nimport b.second\n\
         fun use() { val item = first() ?: second(); item }\n",
    );
    assert_eq!(fixture.local_type("item", 1), None);
}

#[test]
fn if_of_same_named_classes_from_two_packages_is_unknown() {
    let fixture = Fixture::beside(
        TWO_ITEMS,
        "import a.first\nimport b.second\n\
         fun use(flag: Boolean) { val item = if (flag) first() else second(); item }\n",
    );
    assert_eq!(fixture.local_type("item", 1), None);
}

#[test]
fn elvis_of_two_nullable_sides_is_nullable() {
    for right_side in ["right", "(right)"] {
        let fixture = Fixture::new(&format!(
            "class Apple\n\
             fun use(left: Apple?, right: Apple?) {{ val item = left ?: {right_side}; item }}\n"
        ));
        assert_eq!(fixture.local_type("item", 1).as_deref(), Some("Apple?"));
        assert_eq!(
            fixture
                .type_of_first(crate::queries::KIND_ELVIS_EXPR)
                .as_deref(),
            Some("Apple?")
        );
    }
}

const DELEGATING_CALLER: &str = "package app\nimport lib.make\nimport lib.getValue\nclass Apple\n\
    fun use() {\n    val item by make()\n    item\n}\n";

/// Copilot #338·6084
#[test]
fn member_delegate_return_keeps_its_declaring_package() {
    let library = "package lib\nclass Apple\n\
        class Delegate { operator fun getValue(thisRef: Any?, property: Any?): Apple = TODO() }\n\
        fun make(): Delegate = TODO()\n";
    let fixture = Fixture::beside(&[("/lib/Delegate.kt", library)], DELEGATING_CALLER);
    assert_eq!(
        fixture.local_origin("item", 1).as_deref(),
        Some("/lib/Delegate.kt")
    );
}

/// Copilot #338·3128
#[test]
fn extension_delegate_return_keeps_its_declaring_package() {
    let library = "package lib\nclass Apple\nclass Delegate\n\
        operator fun Delegate.getValue(thisRef: Any?, property: Any?): Apple = TODO()\n\
        fun make(): Delegate = TODO()\n";
    let fixture = Fixture::beside(&[("/lib/Delegate.kt", library)], DELEGATING_CALLER);
    assert_eq!(
        fixture.local_origin("item", 1).as_deref(),
        Some("/lib/Delegate.kt")
    );
}

/// The `Apple` of an inherited `getValue(): T` is the subclass's argument, not
/// a class of the file that declares `getValue`.
#[test]
fn inherited_generic_getter_is_not_typed_from_the_supertype_file() {
    let library = "package lib\nclass Apple\n\
        open class Base<T> { operator fun getValue(thisRef: Any?, property: Any?): T = TODO() }\n";
    let caller = "package app\nimport lib.Base\nclass Apple\n\
        class AppleDelegate : Base<Apple>()\n\
        fun use() {\n    val item by AppleDelegate()\n    item\n}\n";
    let fixture = Fixture::beside(&[("/lib/Base.kt", library)], caller);
    assert_eq!(fixture.local_type("item", 1), None);
}

/// A JAR's type names carry no package or imports: a class name only one
/// indexed declaration has is that class, and two make it unclear.
#[test]
fn a_name_in_a_jar_scope_means_the_one_indexed_class_of_that_name() {
    let indexer = indexed(&[("/app/Filter.kt", "package app\nenum class Filter { A }\n")]);
    let jar = Url::parse("jar:file:///libs/lib.jar").unwrap();
    assert_eq!(
        indexer.class_identity("Filter", &jar),
        Some(ClassIdentity::new("app", "Filter"))
    );
    indexer.index_content(
        &file_url("/other/Filter.kt"),
        "package other\nclass Filter\n",
    );
    assert_eq!(indexer.class_identity("Filter", &jar), None);
}

/// No workspace class can shadow a built-in in a JAR.
#[test]
fn a_builtin_name_in_a_jar_scope_is_the_builtin() {
    let indexer = indexed(&[("/app/List.kt", "package app\nclass List\n")]);
    let jar = Url::parse("jar:file:///libs/lib.jar").unwrap();
    assert_eq!(
        indexer.class_identity("List", &jar),
        Some(ClassIdentity::new("kotlin.collections", "List"))
    );
}

/// Copilot #362: a parsed sources JAR keeps its own declarations and imports
/// in the index under a `jar:` URI.
#[test]
fn a_sources_jar_entrys_own_list_is_not_the_builtin() {
    let jar_file = Url::parse("jar:file:///libs/lib-sources.jar!/lib/List.kt").unwrap();
    let indexer = Indexer::new();
    indexer.index_content(&jar_file, "package lib\nclass List\n");
    assert_eq!(
        indexer.class_identity("List", &jar_file),
        Some(ClassIdentity::new("lib", "List"))
    );
}

/// Copilot #362
#[test]
fn a_method_named_like_a_class_is_not_that_class() {
    let indexer = indexed(&[
        ("/lib/Apple.kt", "package lib\nclass Apple\n"),
        (
            "/app/Use.kt",
            "package app\nimport lib.Apple\nclass Basket { fun Apple(): lib.Apple = TODO() }\n",
        ),
    ]);
    assert_ne!(
        identity(&indexer, "Apple", "/app/Use.kt"),
        Some(ClassIdentity::new("app", "Basket"))
    );
}

/// Copilot #362: a literal is a Kotlin `String` whatever the file declares.
#[test]
fn a_literal_is_not_typed_as_a_user_class_of_the_same_name() {
    let fixture = Fixture::beside(
        &[("/app/String.kt", "package app\nclass String\n")],
        "package app\nfun use(left: app.String?) { val item = left ?: \"fallback\"; item }\n",
    );
    assert_eq!(fixture.local_type("item", 1), None);
}

/// Copilot #362: an unindexed imported getter return is not the caller's
/// same-named class.
#[test]
fn unindexed_getter_return_is_not_the_callers_same_named_class() {
    let library = "package lib\nimport external.Apple\n\
        class Delegate { operator fun getValue(thisRef: Any?, property: Any?): Apple = TODO() }\n\
        fun make(): Delegate = TODO()\n";
    let caller = "package app\nimport lib.make\nclass Apple\n\
        fun use() {\n    val item by make()\n    item\n}\n";
    let fixture = Fixture::beside(&[("/lib/Delegate.kt", library)], caller);
    assert_eq!(fixture.local_type("item", 1), None);
}

/// Copilot #362: a function named like a class does not shadow the class in a
/// type position.
#[test]
fn a_function_named_like_a_builtin_does_not_hide_the_builtin() {
    let library =
        "package lib\nfun String(value: Int): String = TODO()\nfun first(): String = TODO()\n";
    let caller = "package app\nimport lib.first\n\
        fun use(flag: Boolean) { val item = if (flag) first() else \"x\"; item }\n";
    let fixture = Fixture::beside(&[("/lib/Str.kt", library)], caller);
    assert_eq!(fixture.local_type("item", 1).as_deref(), Some("String"));
}

/// Copilot #362: default-imported types beyond the first batch.
#[test]
fn default_imported_stdlib_types_agree_across_files() {
    let files = [
        (
            "/one/One.kt",
            "package one\nfun first(): Sequence<String> = TODO()\n",
        ),
        (
            "/two/Two.kt",
            "package two\nfun second(): Sequence<String> = TODO()\n",
        ),
    ];
    let fixture = Fixture::beside(
        &files,
        "import one.first\nimport two.second\n\
         fun use(flag: Boolean) { val item = if (flag) first() else second(); item }\n",
    );
    assert_eq!(
        fixture.local_type("item", 1).as_deref(),
        Some("Sequence<String>")
    );
    let indexer = Indexer::new();
    for (name, package) in [
        ("Collection", "kotlin.collections"),
        ("Sequence", "kotlin.sequences"),
        ("Lazy", "kotlin"),
        ("Result", "kotlin"),
        ("Regex", "kotlin.text"),
        ("IntRange", "kotlin.ranges"),
        ("Comparator", "kotlin"),
    ] {
        assert_eq!(
            indexer.class_identity(name, &file_url("/none/Use.kt")),
            Some(ClassIdentity::new(package, name)),
            "{name}"
        );
    }
}

/// Copilot #362: a range literal is a `kotlin.ranges` type.
#[test]
fn range_literal_agrees_with_a_declared_range() {
    let fixture = Fixture::beside(
        &[("/lib/R.kt", "package lib\nfun ranges(): IntRange = TODO()\n")],
        "import lib.ranges\nfun use(flag: Boolean) { val item = if (flag) ranges() else 1..10; item }\n",
    );
    assert_eq!(fixture.local_type("item", 1).as_deref(), Some("IntRange"));
}

/// Copilot #362: a local typed from a literal keeps the built-in identity.
#[test]
fn local_of_a_literal_keeps_its_builtin_identity_beside_a_user_class() {
    let fixture = Fixture::beside(
        &[("/app/String.kt", "package app\nclass String\n")],
        "package app\nfun use(flag: Boolean) { val text = \"x\"; val item = if (flag) text else \"y\"; item }\n",
    );
    assert_eq!(fixture.local_type("item", 1).as_deref(), Some("String"));
}

/// Copilot #362: an arithmetic result on a user class is resolved in the file,
/// not assumed to be the kotlin built-in.
#[test]
fn user_string_plus_agrees_with_the_user_string() {
    let fixture = Fixture::beside(
        &[("/app/String.kt", "package app\nclass String { operator fun plus(other: String): String = this }\n")],
        "package app\nfun use(flag: Boolean, left: String, right: String) { val item = if (flag) left + right else left; item }\n",
    );
    assert_eq!(fixture.local_type("item", 1).as_deref(), Some("String"));
}

/// Copilot #362: arithmetic on literals keeps the built-in identity beside a
/// user class of the same name.
#[test]
fn literal_arithmetic_keeps_its_builtin_identity_beside_a_user_class() {
    let fixture = Fixture::beside(
        &[("/app/Types.kt", "package app\nclass String\nclass Int\n")],
        "package app\nfun use(flag: Boolean) {\n    val text = if (flag) \"a\" + \"b\" else \"c\"\n    val number = if (flag) 1 + 2 else 3\n    text\n    number\n}\n",
    );
    assert_eq!(fixture.local_type("text", 1).as_deref(), Some("String"));
    assert_eq!(fixture.local_type("number", 1).as_deref(), Some("Int"));
}

/// Copilot #362: a long left-associated chain of additions is inferred in
/// linear work, not exponential.
#[test]
fn long_literal_addition_chain_is_inferred_quickly() {
    let chain = vec!["1"; 24].join(" + ");
    let source = format!("fun use() {{ val total = {chain}; total }}\n");
    let started = std::time::Instant::now();
    let fixture = Fixture::beside(&[], &source);
    assert_eq!(fixture.local_type("total", 1).as_deref(), Some("Int"));
    assert!(started.elapsed() < std::time::Duration::from_secs(3));
}
