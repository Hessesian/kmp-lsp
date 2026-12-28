//! Regression rows of the structured-`ResolvedType` design spec, slice S1.

use tower_lsp::lsp_types::Url;
use tree_sitter::Node;

use crate::indexer::infer::deps::InferDeps as _;
use crate::indexer::infer::CstQuery;
use crate::indexer::live_tree::{parse_live, LiveDoc};
use crate::indexer::Indexer;
use crate::kotlin_type::{ClassIdentity, ResolvedType, TypeHead};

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

/// Copilot #338·5829, I6: one table, one package per name, each a package
/// every file star-imports.
#[test]
fn the_builtin_table_names_each_type_once_in_a_default_package() {
    let builtins = crate::kotlin_type::KOTLIN_BUILTINS;
    for (index, builtin) in builtins.iter().enumerate() {
        let repeated = builtins[index + 1..]
            .iter()
            .any(|other| other.name == builtin.name);
        assert!(!repeated, "{} is listed twice", builtin.name);
        assert!(
            crate::kotlin_type::is_default_import_package(builtin.package),
            "{} is in {}, not a default import",
            builtin.name,
            builtin.package
        );
    }
    for range in [
        "IntRange",
        "LongRange",
        "CharRange",
        "IntProgression",
        "ClosedRange",
    ] {
        assert_eq!(
            crate::kotlin_type::builtin_package(range),
            Some("kotlin.ranges")
        );
    }
    let jvm_only: Vec<&str> = builtins
        .iter()
        .filter(|builtin| builtin.platform == crate::kotlin_type::Platform::Jvm)
        .map(|builtin| builtin.name)
        .collect();
    assert_eq!(jvm_only, ["Class", "Object", "Runnable", "Thread"]);
}

/// I6: a typealias and the JVM class it names are one class, indexed or not.
#[test]
fn a_typealias_is_the_jvm_class_it_names() {
    let unindexed = Indexer::new();
    let plain = file_url("/none/Use.kt");
    for written in ["Exception", "kotlin.Exception", "java.lang.Exception"] {
        assert_eq!(
            unindexed.class_identity(written, &plain),
            class("kotlin", "Exception"),
            "{written}"
        );
    }
    let indexer = indexed(&[
        (
            "/jdk/java/lang/Exception.kt",
            "package java.lang\nclass Exception\n",
        ),
        ("/app/Use.kt", "package app\n"),
    ]);
    assert_eq!(
        identity(&indexer, "java.lang.Exception", "/app/Use.kt"),
        class("kotlin", "Exception")
    );
    assert_eq!(
        identity(&indexer, "java.util.ArrayList", "/app/Use.kt"),
        class("kotlin.collections", "ArrayList")
    );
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

/// Copilot #362: `+` on a user class has the type its `plus` declares.
#[test]
fn user_string_plus_has_the_declared_plus_return() {
    let fixture = Fixture::beside(
        &[("/app/String.kt", "package app\nclass String { operator fun plus(other: String): String = this }\n")],
        "package app\nfun use(flag: Boolean, left: String, right: String) { val item = if (flag) left + right else left; item }\n",
    );
    assert_eq!(fixture.local_class("item", 1), class("app", "String"));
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

impl Fixture {
    /// The class `resolved` names, each part looked up where it was written.
    fn class_named_by(&self, resolved: &ResolvedType) -> Option<ClassIdentity> {
        let identified =
            resolved.identified(&|written, scope| self.indexer.class_identity(written, scope));
        match identified.head() {
            TypeHead::Class { identity, .. } => Some((**identity).clone()),
            _ => None,
        }
    }

    fn local_class(&self, name: &str, occurrence: usize) -> Option<ClassIdentity> {
        let identifier = self.identifier(name, occurrence);
        match crate::indexer::infer_local_type_at(
            name,
            identifier,
            &self.document.bytes,
            &self.indexer,
            &self.uri,
        ) {
            crate::indexer::BindingType::Typed(resolved) => self.class_named_by(&resolved),
            crate::indexer::BindingType::LocalUnknown | crate::indexer::BindingType::NotLocal => {
                None
            }
        }
    }

    fn expression_class(&self, name: &str, occurrence: usize) -> Option<ClassIdentity> {
        let query = CstQuery::new(
            self.identifier(name, occurrence),
            &self.document,
            &self.indexer,
            &self.uri,
        );
        self.class_named_by(&query.expr_type().resolved()?)
    }

    fn class_of_first(&self, kind: &str) -> Option<ClassIdentity> {
        let node = crate::indexer::walk::descendants(self.document.tree.root_node())
            .find(|node| node.kind() == kind)
            .expect("node of kind");
        let query = CstQuery::new(node, &self.document, &self.indexer, &self.uri);
        self.class_named_by(&query.expr_type().resolved()?)
    }
}

fn class(package: &str, path: &str) -> Option<ClassIdentity> {
    Some(ClassIdentity::new(package, path))
}

/// The user classes every built-in operand row is checked beside, and the
/// import that brings them into the caller.
const DECOY_PLACEMENTS: &[(&str, &str, &str)] = &[
    (
        "/app/Types.kt",
        "package app\nclass String\nclass Int\nclass Boolean\nclass Char\nclass IntRange\n",
        "",
    ),
    (
        "/decoy/Types.kt",
        "package decoy\nclass String\nclass Int\nclass Boolean\nclass Char\nclass IntRange\n",
        "import decoy.String\nimport decoy.Int\nimport decoy.Boolean\nimport decoy.Char\nimport decoy.IntRange\n",
    ),
];

/// I2: an operator on operands whose identity is a Kotlin built-in has the
/// built-in result, however the operand got its type.
#[test]
fn builtin_operands_keep_builtin_identity_beside_user_classes() {
    let cases: &[(&str, Option<ClassIdentity>)] = &[
        ("1 + 2", class("kotlin", "Int")),
        ("number + 1", class("kotlin", "Int")),
        ("local - 1", class("kotlin", "Int")),
        ("holder.count * 2", class("kotlin", "Int")),
        ("count() / 2", class("kotlin", "Int")),
        ("number..10", class("kotlin.ranges", "IntRange")),
        ("!flag", class("kotlin", "Boolean")),
        ("number < 2", class("kotlin", "Boolean")),
        ("text + number", class("kotlin", "String")),
        ("holder.text + 1", class("kotlin", "String")),
        ("'a' - 'b'", class("kotlin", "Int")),
        ("'a' + 1", class("kotlin", "Char")),
        ("user + 1", None),
    ];
    for (path, decoys, imports) in DECOY_PLACEMENTS {
        for (expression, expected) in cases {
            let caller = format!(
                "package app\n{imports}\
                 class Holder {{ val count: kotlin.Int = 0\n val text: kotlin.String = \"\" }}\n\
                 fun count(): kotlin.Int = 0\n\
                 fun use(holder: Holder, flag: kotlin.Boolean, number: kotlin.Int, text: kotlin.String, user: Int) {{\n\
                 \x20   val local = 1\n\
                 \x20   val result = {expression}\n\
                 \x20   result\n\
                 }}\n"
            );
            let fixture = Fixture::beside(&[(path, decoys)], &caller);
            assert_eq!(
                &fixture.local_class("result", 1),
                expected,
                "{expression} beside {path}"
            );
        }
    }
}

const USER_OPERATORS: &str = "package app\n\
    class String { operator fun plus(other: String): String = this }\n\
    class Text { operator fun plus(other: kotlin.Int): kotlin.Int = 0 }\n\
    class Int { operator fun rangeTo(other: Int): Span = Span() }\n\
    class Span\n\
    class Flag { operator fun not(): Other = Other() }\n\
    class Other\n\
    class Money {\n\
    \x20   operator fun plus(other: kotlin.Int): Money = this\n\
    \x20   operator fun plus(other: Money): Other = Other()\n\
    }\n";

/// I2: an operator on a user class has the type its operator declares.
#[test]
fn user_operators_have_their_declared_return() {
    let cases: &[(&str, Option<ClassIdentity>)] = &[
        ("left + right", class("app", "String")),
        ("words + 1", class("kotlin", "Int")),
        ("low..high", class("app", "Span")),
        ("!flag", class("app", "Other")),
        ("money + 1", class("app", "Money")),
        ("money + money", class("app", "Other")),
        ("money + mystery()", None),
    ];
    for (expression, expected) in cases {
        let caller = format!(
            "package app\n\
             fun use(left: String, right: String, words: Text, low: Int, high: Int, flag: Flag, money: Money) {{\n\
             \x20   val result = {expression}\n\
             \x20   result\n\
             }}\n"
        );
        let fixture = Fixture::beside(&[("/app/Ops.kt", USER_OPERATORS)], &caller);
        assert_eq!(&fixture.local_class("result", 1), expected, "{expression}");
    }
}

/// I5: one nullable side makes the `if` nullable.
#[test]
fn if_with_one_nullable_side_is_nullable() {
    let fixture = Fixture::new(
        "class Apple\n\
         fun use(flag: Boolean, left: Apple, right: Apple?) { val item = if (flag) left else right; item }\n",
    );
    assert_eq!(fixture.local_type("item", 1).as_deref(), Some("Apple?"));
}

/// I3: a type argument keeps the class it was written as.
#[test]
fn element_of_a_list_of_user_strings_is_the_user_string() {
    let fixture = Fixture::beside(
        &[("/app/String.kt", "package app\nclass String\n")],
        "package app\nfun use(items: List<String>) { for (item in items) { item } }\n",
    );
    assert_eq!(fixture.local_class("item", 1), class("app", "String"));
}

/// I3: iterating a map gives the built-in `Map.Entry`, beside a user `Map`.
#[test]
fn map_entry_from_a_for_loop_is_the_builtin_entry() {
    let fixture = Fixture::new(
        "package app\nclass Map\n\
         fun use(items: kotlin.collections.Map<kotlin.String, kotlin.Int>) { for (entry in items) { entry } }\n",
    );
    assert_eq!(
        fixture.local_class("entry", 1),
        class("kotlin.collections", "Map.Entry")
    );
}

/// I3: a range's element is the built-in scalar, beside a user `Int`.
#[test]
fn range_element_is_the_builtin_int_beside_a_user_int() {
    let fixture =
        Fixture::new("package app\nclass Int\nfun use() { for (index in 1..3) { index } }\n");
    assert_eq!(fixture.local_class("index", 1), class("kotlin", "Int"));
}

/// Lambda agreement: a literal binds `T` to the built-in, not to the caller's
/// same-named class.
#[test]
fn generic_binding_from_a_literal_is_not_the_user_string() {
    let fixture = Fixture::new(
        "package app\nclass String\n\
         fun <T> take(value: T, block: (T) -> Unit) {}\n\
         fun use() { take(\"x\") { it } }\n",
    );
    assert_ne!(fixture.expression_class("it", 0), class("app", "String"));
}

/// Lambda agreement: `T` bound from a library's `Box<Apple>` is the
/// library's `Apple`, or unknown; never the caller's own `Apple`.
#[test]
fn generic_binding_through_a_library_box_is_not_the_callers_class() {
    let library = "package lib\nclass Apple\nclass Box<T>\n\
        fun makeBox(): Box<Apple> = TODO()\n\
        fun <T> open(box: Box<T>, block: (T) -> Unit) {}\n";
    for body in [
        "open(makeBox()) { it }",
        "val box = makeBox(); open(box) { it }",
    ] {
        let caller = format!(
            "package app\nimport lib.Box\nimport lib.makeBox\nimport lib.open\nclass Apple\n\
             fun use() {{ {body} }}\n"
        );
        let fixture = Fixture::beside(&[("/lib/Box.kt", library)], &caller);
        assert_ne!(
            fixture.expression_class("it", 0),
            class("app", "Apple"),
            "{body}"
        );
    }
}

const INHERITED_ITEM: &[(&str, &str)] = &[
    (
        "/lib/Base.kt",
        "package lib\nclass Item\nopen class Base { fun item(): Item? = null }\n",
    ),
    (
        "/b/Sub.kt",
        "package b\nimport lib.Base\nclass Item\nclass Sub : Base()\n",
    ),
];

/// I4: an inherited method's return is read where the method was written.
#[test]
fn inherited_method_return_keeps_its_declaring_package() {
    let fixture = Fixture::beside(
        INHERITED_ITEM,
        "package app\nimport b.Sub\nfun use(sub: Sub, fallback: lib.Item) { val item = sub.item() ?: fallback; item }\n",
    );
    assert_eq!(
        fixture.class_of_first(crate::queries::KIND_NAV_EXPR),
        class("lib", "Item")
    );
    // Occurrence 1 is the method `item`.
    assert_eq!(fixture.local_class("item", 2), class("lib", "Item"));
}

/// I5: the same spelling in another package is another class.
#[test]
fn inherited_method_return_beside_a_same_named_class_is_unknown() {
    let fixture = Fixture::beside(
        INHERITED_ITEM,
        "package app\nimport b.Sub\nfun use(sub: Sub, fallback: b.Item) { val item = sub.item() ?: fallback; item }\n",
    );
    assert_eq!(fixture.local_type("item", 2), None);
}

/// Two type parameters spelled `T` are two types.
#[test]
fn two_type_parameters_named_alike_do_not_bind_a_lambda() {
    let fixture = Fixture::new(
        "fun <T> pair(x: T, y: T, f: (T) -> Unit) {}\n\
         fun <T> outer(a: T) { fun <T> inner(b: T) { pair(a, b) { it } } }\n",
    );
    assert_eq!(fixture.expression_type("it", 0), None);
}

/// I6: a written built-in and its bare name are one class, in its Kotlin package.
#[test]
fn builtin_names_resolve_to_their_kotlin_package() {
    let indexer = Indexer::new();
    let plain = file_url("/none/Use.kt");
    for (name, package) in [
        ("Exception", "kotlin"),
        ("IllegalStateException", "kotlin"),
        ("StringBuilder", "kotlin.text"),
        ("ArrayList", "kotlin.collections"),
        ("HashMap", "kotlin.collections"),
        ("HashSet", "kotlin.collections"),
        ("LinkedHashMap", "kotlin.collections"),
        ("LinkedHashSet", "kotlin.collections"),
        ("Map.Entry", "kotlin.collections"),
        ("UInt", "kotlin"),
        ("ULong", "kotlin"),
        ("Function", "kotlin"),
        ("Annotation", "kotlin"),
        ("IntRange", "kotlin.ranges"),
    ] {
        let expected = class(package, name);
        assert_eq!(indexer.class_identity(name, &plain), expected, "{name}");
        let written = format!("{package}.{name}");
        assert_eq!(
            indexer.class_identity(&written, &plain),
            expected,
            "{written}"
        );
    }
}

/// Infers every non-local name as `type_text`, sees only Kotlin built-ins,
/// and fails once it has been asked more than a linear walk would ask.
struct CountingDeps {
    type_text: &'static str,
    calls: std::cell::Cell<usize>,
}

/// A few calls per term of a 24-term chain; a quadratic walk asks over 300.
const CALL_BUDGET: usize = 24 * 5;

impl CountingDeps {
    fn count(&self) {
        let calls = self.calls.get() + 1;
        self.calls.set(calls);
        assert!(calls <= CALL_BUDGET, "inference visits are not linear");
    }
}

impl crate::indexer::infer::deps::InferDeps for CountingDeps {
    fn find_fun_params_text(&self, _fn_name: &str, _uri: &Url) -> Option<String> {
        self.count();
        None
    }

    fn find_var_type(&self, _var_name: &str, _uri: &Url) -> Option<String> {
        self.count();
        Some(self.type_text.to_owned())
    }

    fn class_identity(&self, written: &str, _scope: &Url) -> Option<ClassIdentity> {
        self.count();
        crate::kotlin_type::builtin_package(written)
            .map(|package| ClassIdentity::new(package, written))
    }
}

/// I7: every chain shape is inferred with work linear in its length.
#[test]
fn long_chains_are_inferred_in_linear_visits() {
    let terms = 24;
    let repeated = |term: &str, separator: &str| vec![term; terms].join(separator);
    let else_if = format!("{}a", "if (c) a else ".repeat(terms));
    let parenthesized = format!("{}a{}", "(".repeat(terms), ")".repeat(terms));
    let elvis = format!("a ?: {}", repeated("1", " ?: "));
    let left_nested_elvis = format!("{}a{}", "(".repeat(terms), " ?: 1)".repeat(terms));
    let chains = [
        (repeated("a", " + "), "Int"),
        (repeated("a", ".."), "Int"),
        (elvis, "Int?"),
        (left_nested_elvis, "Int?"),
        (else_if, "Int"),
        (parenthesized, "Int"),
    ];
    for (chain, type_text) in chains {
        let source = format!("fun use() {{ val total = {chain} }}\n");
        let document =
            parse_live(&source, tree_sitter_kotlin::LANGUAGE.into()).expect("kotlin parse");
        let expression = crate::indexer::walk::descendants(document.tree.root_node())
            .find(|node| {
                matches!(
                    node.kind(),
                    crate::queries::KIND_ADDITIVE_EXPR
                        | crate::queries::KIND_RANGE_EXPR
                        | crate::queries::KIND_ELVIS_EXPR
                        | crate::queries::KIND_IF_EXPR
                        | crate::queries::KIND_PARENTHESIZED_EXPR
                )
            })
            .expect("chain expression");
        let deps = CountingDeps {
            type_text,
            calls: std::cell::Cell::new(0),
        };
        let uri = file_url("/Chain.kt");
        super::expr_type::infer_expr_type_resolved(expression, &document.bytes, &deps, &uri);
    }
}

/// S3: `it` is typed from text looked up in the caller.
#[test]
#[ignore = "S3: find_contextual_type returns text, typed in the caller's file"]
fn lambda_element_of_a_library_list_is_the_library_class() {
    let library = "package lib\nclass Item\nclass Repo { fun items(): List<Item> = TODO() }\n";
    let fixture = Fixture::beside(
        &[("/lib/Repo.kt", library)],
        "package app\nimport lib.Repo\nclass Item\nfun use(repo: Repo) { repo.items().forEach { it } }\n",
    );
    assert_eq!(fixture.expression_class("it", 0), class("lib", "Item"));
}

/// S3: type parameters are not keyed by their owner.
#[test]
#[ignore = "S3: type parameters compare by name, not by owner"]
fn if_of_two_type_parameters_named_alike_is_unknown() {
    let fixture = Fixture::new(
        "fun <T> outer(a: T) { fun <T> inner(b: T, flag: Boolean) { val item = if (flag) a else b; item } }\n",
    );
    assert_eq!(fixture.local_type("item", 1), None);
}

/// Two `fetch` overloads with different returns, and a caller with its own
/// `fetch`.
const OVERLOADED_REPOSITORY: &str = "package app\n\
    class Request(val id: String)\n\
    class Legacy(val id: String)\n\
    class Page(val page: Int)\n\
    class Response(val pagination: Page?)\n\
    interface Repository {\n\
    \x20   fun fetch(type: String, request: Request): Response\n\
    \x20   fun fetch(filter: Legacy): List<Response>\n\
    }\n\
    class Load<T>(val page: Int)\n";

fn overloaded_repository_caller(call: &str) -> Fixture {
    Fixture::beside(
        &[("/app/Repository.kt", OVERLOADED_REPOSITORY)],
        &format!(
            "package app\n\
             class Paging(private val repository: Repository) {{\n\
             \x20   fun fetch(): Load<String> = TODO()\n\
             \x20   fun read() {{\n\
             \x20       val response = {call}\n\
             \x20       response\n\
             \x20       {call}.let {{ it }}\n\
             \x20   }}\n\
             }}\n"
        ),
    )
}

/// An overload the lookup cannot choose is unknown; the by-name fallback
/// would find the caller's own `fetch`.
#[test]
fn an_ambiguous_member_overload_never_takes_a_same_name_function_of_another_class() {
    for call in [
        "repository.fetch(type = \"a\", request = Request(\"x\"))",
        "repository.fetch(unknownValue)",
    ] {
        let fixture = overloaded_repository_caller(call);
        assert_ne!(
            fixture.local_class("response", 1),
            class("app", "Load"),
            "{call}"
        );
        assert_ne!(
            fixture.expression_class("it", 0),
            class("app", "Load"),
            "{call}"
        );
    }
}

#[test]
fn member_overload_return_follows_named_arguments() {
    let call = "repository.fetch(type = \"a\", request = Request(\"x\"))";
    let fixture = overloaded_repository_caller(call);
    assert_eq!(fixture.local_class("response", 1), class("app", "Response"));
    assert_eq!(fixture.expression_class("it", 0), class("app", "Response"));
}

const OVERLOADED_MAPPERS: &str = "package app\n\
    abstract class Mapper<From, To> {\n\
    \x20   abstract fun map(data: From): To\n\
    \x20   fun map(list: List<From>): List<To> = TODO()\n\
    }\n\
    abstract class InputMapper<From, To, Input> {\n\
    \x20   abstract fun map(data: From, input: (Input) -> Unit): To\n\
    \x20   fun map(list: List<From>, input: (Input) -> Unit): List<To> = TODO()\n\
    }\n\
    class Result(val title: String)\n";

#[test]
fn member_overload_return_follows_argument_class() {
    let fixture = Fixture::beside(
        &[("/app/Mappers.kt", OVERLOADED_MAPPERS)],
        "package app\n\
         class Use(private val mapper: Mapper<String, Result>) {\n\
         \x20   fun read() { val mapped = mapper.map(\"x\"); mapped }\n\
         \x20   fun title(): String = mapper.map(\"x\").title\n\
         }\n",
    );
    assert_eq!(fixture.local_class("mapped", 1), class("app", "Result"));
    assert_eq!(
        fixture.class_of_first(crate::queries::KIND_NAV_EXPR),
        class("app", "Result")
    );
}

#[test]
fn member_overload_with_a_trailing_lambda_follows_argument_class() {
    let fixture = Fixture::beside(
        &[("/app/Mappers.kt", OVERLOADED_MAPPERS)],
        "package app\n\
         class Use(private val mapper: InputMapper<String, Result, Int>) {\n\
         \x20   fun read() { val mapped = mapper.map(\"x\") { }; mapped }\n\
         }\n",
    );
    assert_eq!(fixture.local_class("mapped", 1), class("app", "Result"));
}

fn argument_typings() -> usize {
    crate::indexer::infer::deps::ARGUMENT_TYPINGS.with(std::cell::Cell::get)
}

/// A member call whose overloads agree reads none of its arguments' types.
#[test]
fn a_member_call_with_agreeing_overloads_types_no_argument() {
    let fixture = Fixture::new(
        "package app\n\
         class Item\nclass Other\n\
         class Box {\n\
         \x20   fun put(value: Item): Item = value\n\
         \x20   fun store(value: Item): Item = value\n\
         \x20   fun store(value: Other): Item = Item()\n\
         }\n\
         fun use(box: Box) {\n\
         \x20   val single = box.put(Item())\n\
         \x20   val agreeing = box.store(Other())\n\
         \x20   single\n\
         \x20   agreeing\n\
         }\n",
    );
    let before = argument_typings();
    assert_eq!(fixture.local_class("single", 1), class("app", "Item"));
    assert_eq!(fixture.local_class("agreeing", 1), class("app", "Item"));
    assert_eq!(argument_typings(), before);
}

/// `derived(f1, .., fN, mapper)` helpers whose anonymous `get()` overrides
/// each call N other `get()`s on a library class: typing every argument up
/// front made this exponential in N.
const DERIVED_FIELDS: &str = include_str!("../../../tests/fixtures/derived_fields.kt");

#[test]
fn nested_getter_overrides_are_typed_in_bounded_work() {
    let fixture = Fixture::new(DERIVED_FIELDS);
    let before = argument_typings();
    let call = crate::indexer::walk::descendants(fixture.document.tree.root_node())
        .find(|node| {
            node.kind() == crate::queries::KIND_CALL_EXPR
                && node.utf8_text(&fixture.document.bytes) == Ok("source.get()")
        })
        .expect("source.get() call");
    // `Field` is an unindexed library class, so `get()` stays untyped; the
    // point is that asking terminates after linear work.
    let resolved = CstQuery::new(call, &fixture.document, &fixture.indexer, &fixture.uri)
        .expr_type()
        .resolved();
    assert!(resolved.is_none());
    let typings = argument_typings() - before;
    assert!(typings <= 64, "{typings} argument typings");
}

/// Invoking a function-typed parameter yields the function type's return,
/// whose class then picks the `map` overload returning `Panel`, not `List`.
#[test]
fn invoking_a_function_typed_parameter_yields_its_return_type() {
    let fixture = Fixture::new(
        "package app\n\
         class A\nclass B\n\
         class Panel(val heading: String)\n\
         class Other(val heading: String)\n\
         abstract class Mapper<F, T> {\n\
         \x20   abstract fun map(data: F): T\n\
         \x20   fun map(list: List<F>): List<T> = list.map { map(it) }\n\
         }\n\
         fun show(make: (A, B) -> Pair<A, B>, convert: Mapper<Pair<A, B>, Panel>, a: A, b: B) {\n\
         \x20   val made = make(a, b)\n\
         \x20   made\n\
         \x20   convert.map(make(a, b)).let { it.heading }\n\
         }\n",
    );
    assert_eq!(fixture.local_class("made", 1), class("kotlin", "Pair"));
    assert_eq!(fixture.expression_class("it", 1), class("app", "Panel"));
}

#[test]
fn a_source_operator_extension_types_the_operator() {
    let fixture = Fixture::new(
        "package app\n\
         class Money\n\
         operator fun Money.plus(other: Int): Money = this\n\
         fun show(money: Money) {\n\
         \x20   val total = money + 1\n\
         \x20   total\n\
         }\n",
    );
    assert_eq!(fixture.local_class("total", 1), class("app", "Money"));
}

#[test]
fn a_same_named_sibling_class_does_not_add_overloads() {
    let fixture = Fixture::new(
        "package app\n\
         class Left\nclass Right\n\
         object A { class Service { fun get(): Left = Left() } }\n\
         object B { class Service { fun get(): Right = Right() } }\n\
         fun show(service: A.Service) {\n\
         \x20   val got = service.get()\n\
         \x20   got\n\
         }\n",
    );
    assert_eq!(fixture.local_class("got", 1), class("app", "Left"));
}

#[test]
fn equal_return_spellings_from_different_scopes_do_not_agree() {
    let fixture = Fixture::beside(
        &[
            (
                "/a/A.kt",
                "package a\nclass Item\nclass MakerA { fun make(): Item = Item() }\n",
            ),
            (
                "/b/B.kt",
                "package b\nclass Item\nclass MakerB { fun make(): Item = Item() }\n",
            ),
        ],
        "package app\n\
         import a.MakerA\nimport b.MakerB\n\
         class Picker(val first: MakerA, val second: MakerB) {\n\
         \x20   fun pick(value: Int) = first.make()\n\
         \x20   fun pick(value: String) = second.make()\n\
         }\n\
         fun show(picker: Picker) {\n\
         \x20   val got = picker.pick(\"x\")\n\
         \x20   got\n\
         }\n",
    );
    assert_eq!(fixture.local_class("got", 1), class("b", "Item"));
}

#[test]
fn a_named_argument_still_takes_a_position() {
    let fixture = Fixture::new(
        "package app\n\
         class A\nclass B\n\
         class Box {\n\
         \x20   fun pick(prefix: Int, value: String): A = A()\n\
         \x20   fun pick(prefix: String, value: Int): B = B()\n\
         }\n\
         fun show(box: Box) {\n\
         \x20   val got = box.pick(prefix = 1, \"x\")\n\
         \x20   got\n\
         }\n",
    );
    assert_eq!(fixture.local_class("got", 1), class("app", "A"));
}

#[test]
fn a_default_value_is_not_part_of_the_parameter_type() {
    let fixture = Fixture::new(
        "package app\n\
         class A\nclass B\n\
         class Box {\n\
         \x20   fun read(count: Int = 0): A = A()\n\
         \x20   fun read(query: String = \"\"): B = B()\n\
         }\n\
         fun show(box: Box) {\n\
         \x20   val got = box.read(1)\n\
         \x20   got\n\
         }\n",
    );
    assert_eq!(fixture.local_class("got", 1), class("app", "A"));
}

#[test]
fn a_trailing_lambda_rules_out_a_value_parameter() {
    let fixture = Fixture::new(
        "package app\n\
         class A\nclass B\n\
         class Box {\n\
         \x20   fun read(key: String, block: () -> Unit): A = A()\n\
         \x20   fun read(key: String, flag: Boolean): B = B()\n\
         }\n\
         fun show(box: Box) {\n\
         \x20   val got = box.read(\"x\") {}\n\
         \x20   got\n\
         }\n",
    );
    assert_eq!(fixture.local_class("got", 1), class("app", "A"));
}

#[test]
fn an_operator_extension_is_looked_up_from_the_calling_file() {
    let fixture = Fixture::beside(
        &[
            (
                "/lib/Money.kt",
                "package lib\nclass Money\nfun make(): Money = Money()\n",
            ),
            (
                "/ops/Ops.kt",
                "package ops\nimport lib.Money\nclass Total\n\
                 operator fun Money.plus(other: Int): Total = Total()\n",
            ),
        ],
        "package app\n\
         import lib.make\nimport ops.plus\n\
         fun show() {\n\
         \x20   val total = make() + 1\n\
         \x20   total\n\
         }\n",
    );
    assert_eq!(fixture.local_class("total", 1), class("ops", "Total"));
}

/// Every overload's body calls the next overloaded function: inferring all of
/// them doubles the work at each link.
#[test]
fn overload_chains_are_typed_in_bounded_work() {
    let links: String = (0..24)
        .map(|link| {
            let next = link + 1;
            format!(
                "    fun step{link}(other: Chain, value: Int) = other.step{next}(other, value)\n\
                 \x20   fun step{link}(other: Chain, value: String) = other.step{next}(other, value)\n"
            )
        })
        .collect();
    let fixture = Fixture::new(&format!(
        "package app\nclass Marker\nclass Chain {{\n{links}\
         \x20   fun step24(other: Chain, value: Int): Marker = Marker()\n\
         \x20   fun step24(other: Chain, value: String): Marker = Marker()\n\
         }}\n\
         fun show(chain: Chain) {{\n\
         \x20   val got = chain.step0(chain, 1)\n\
         \x20   got\n\
         }}\n"
    ));
    assert_eq!(fixture.local_class("got", 1), class("app", "Marker"));
}

#[test]
fn an_applicable_member_operator_beats_an_extension() {
    let fixture = Fixture::new(
        "package app\n\
         class Other\n\
         class Money { operator fun plus(other: Int): Money = this }\n\
         operator fun Money.plus(other: Int): Other = Other()\n\
         fun show(money: Money) {\n\
         \x20   val total = money + 1\n\
         \x20   total\n\
         }\n",
    );
    assert_eq!(fixture.local_class("total", 1), class("app", "Money"));
}

#[test]
fn an_inapplicable_member_operator_leaves_the_extension() {
    let fixture = Fixture::new(
        "package app\n\
         class Other\n\
         class Money { operator fun plus(other: Money): Money = this }\n\
         operator fun Money.plus(other: Int): Other = Other()\n\
         fun show(money: Money) {\n\
         \x20   val total = money + 1\n\
         \x20   total\n\
         }\n",
    );
    assert_eq!(fixture.local_class("total", 1), class("app", "Other"));
}

#[test]
fn a_nested_data_class_does_not_share_overloads_with_its_namesake() {
    let fixture = Fixture::new(
        "package app\n\
         class Left\nclass Right\n\
         object A { data class Service(val a: Int) { fun get(): Left = Left() } }\n\
         object B { data class Service(val a: Int) { fun get(): Right = Right() } }\n\
         fun show(service: A.Service) {\n\
         \x20   val got = service.get()\n\
         \x20   got\n\
         }\n",
    );
    assert_eq!(fixture.local_class("got", 1), class("app", "Left"));
}

#[test]
fn a_member_without_the_operator_modifier_is_not_an_operator() {
    let fixture = Fixture::new(
        "package app\n\
         class Other\n\
         class Money { fun plus(other: Int): Money = this }\n\
         operator fun Money.plus(other: Int): Other = Other()\n\
         fun show(money: Money) {\n\
         \x20   val total = money + 1\n\
         \x20   total\n\
         }\n",
    );
    assert_eq!(fixture.local_class("total", 1), class("app", "Other"));
}
