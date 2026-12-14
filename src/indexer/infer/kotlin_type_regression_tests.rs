//! Regression rows of the structured-`ResolvedType` design spec, slice S1.

use tower_lsp::lsp_types::Url;
use tree_sitter::Node;

use crate::indexer::infer::CstQuery;
use crate::indexer::live_tree::{parse_live, LiveDoc};
use crate::indexer::Indexer;

struct Fixture {
    document: LiveDoc,
    indexer: Indexer,
    uri: Url,
}

impl Fixture {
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
