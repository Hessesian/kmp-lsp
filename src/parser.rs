use std::cell::RefCell;
use std::sync::OnceLock;
use std::thread::LocalKey;

use tower_lsp::lsp_types::{Position, Range, SymbolKind, Url};
use tree_sitter::{Node, Parser, Query, QueryCursor, StreamingIterator};

use crate::kotlin_type::{ResolvedType, TypeHead, TypePath, TypeScope};
use crate::node_ext::NodeExt;
use crate::queries::{
    self, KIND_ANNOTATION_TYPE_DECL, KIND_BINDING_PATTERN_KIND, KIND_CALLABLE_REF, KIND_CALL_EXPR,
    KIND_CALL_SUFFIX, KIND_CLASS_BODY, KIND_CLASS_DECL, KIND_CLASS_PARAM, KIND_COMPANION_OBJ,
    KIND_COMPUTED_PROPERTY, KIND_CTOR_DECL, KIND_DELEGATION_SPEC, KIND_ENUM_CONSTANT,
    KIND_ENUM_DECL, KIND_EQ, KIND_EXTENDS_INTERFACES, KIND_EXTENSION_KW, KIND_FIELD_DECL,
    KIND_FORMAL_PARAM, KIND_FORMAL_PARAMS, KIND_FUNCTION_TYPE, KIND_FUN_BODY, KIND_FUN_DECL,
    KIND_FUN_VALUE_PARAMS, KIND_IDENTIFIER, KIND_IMPORT_ALIAS, KIND_IMPORT_DECL,
    KIND_IMPORT_HEADER, KIND_IMPORT_LIST, KIND_INFIX_EXPR, KIND_INHERITANCE_SPEC,
    KIND_INHERITANCE_SPECS, KIND_INIT_DECL, KIND_INTERFACE_DECL, KIND_LAMBDA_LIT, KIND_LPAREN,
    KIND_METHOD_DECL, KIND_MODIFIERS, KIND_MOD_FINAL, KIND_MOD_STATIC, KIND_NAV_EXPR,
    KIND_NULLABLE_TYPE, KIND_OBJECT_DECL, KIND_PACKAGE_DECL, KIND_PACKAGE_HEADER, KIND_PARAMETER,
    KIND_PREFIX_EXPR, KIND_PRIMARY_CTOR, KIND_PROP_DECL, KIND_PROP_DELEGATE, KIND_PROTOCOL_DECL,
    KIND_PROTOCOL_FUNC_DECL, KIND_RECEIVER_TYPE, KIND_RECORD_DECL, KIND_SCOPED_IDENT,
    KIND_SECONDARY_CTOR, KIND_SIMPLE_IDENT, KIND_SOURCE_FILE, KIND_STATEMENTS, KIND_SUPERCLASS,
    KIND_SUPER_INTERFACES, KIND_TYPE_IDENT, KIND_USER_TYPE, KIND_VALUE_ARG, KIND_VALUE_ARGS,
    KIND_VAR_DECL, KIND_VAR_DECLARATOR, KIND_WILDCARD_IMPORT, KOTLIN_DEFINITIONS,
    SWIFT_DEFINITIONS,
};
use crate::StrExt;

/// (pattern_index, symbol_name, full_range, selection_range, type_params)
type BestMatch = (usize, String, Range, Range, Vec<String>);
use crate::types::{pack_cold_fields, FileData, ImportEntry, SymbolEntry, SyntaxError, Visibility};

type MatchEntry = (usize, [Option<(String, Range, Range, Vec<String>)>; 2]);

// ─── cached query objects ────────────────────────────────────────────────────
//
// Query compilation (parsing the S-expression DSL + building the automaton) is
// expensive — O(query²) — and identical across every file parse.  Cache the
// compiled query *and* its capture indices in a process-wide OnceLock so we pay
// that cost once.  Query is Send+Sync in tree-sitter ≥0.22.

struct DefQueryCache {
    query: Query,
    def_idx: u32,
    name_idx: u32,
}

static KOTLIN_DEF_QUERY_CACHE: OnceLock<Option<DefQueryCache>> = OnceLock::new();
static SWIFT_DEF_QUERY_CACHE: OnceLock<Option<DefQueryCache>> = OnceLock::new();

fn kotlin_def_query() -> Option<&'static DefQueryCache> {
    KOTLIN_DEF_QUERY_CACHE
        .get_or_init(|| {
            match Query::new(&tree_sitter_kotlin::LANGUAGE.into(), KOTLIN_DEFINITIONS) {
                Ok(query) => {
                    let def_idx = query.capture_index_for_name("def").unwrap_or(0);
                    let name_idx = query.capture_index_for_name("name").unwrap_or(1);
                    Some(DefQueryCache {
                        query,
                        def_idx,
                        name_idx,
                    })
                }
                Err(e) => {
                    log::error!("Kotlin definitions query compile error: {e}");
                    None
                }
            }
        })
        .as_ref()
}

fn swift_def_query() -> Option<&'static DefQueryCache> {
    SWIFT_DEF_QUERY_CACHE
        .get_or_init(|| {
            match Query::new(&tree_sitter_swift_bundled::language(), SWIFT_DEFINITIONS) {
                Ok(query) => {
                    let def_idx = query.capture_index_for_name("def").unwrap_or(0);
                    let name_idx = query.capture_index_for_name("name").unwrap_or(1);
                    Some(DefQueryCache {
                        query,
                        def_idx,
                        name_idx,
                    })
                }
                Err(e) => {
                    log::error!("Swift definitions query compile error: {e}");
                    None
                }
            }
        })
        .as_ref()
}

// ─── per-thread parser instances ─────────────────────────────────────────────
//
// Parser::new() + set_language() allocates internal state each time.  Re-using
// a Parser across parse() calls is safe — parse(content, None) with no prior
// tree passes no incremental state.  Thread-local storage gives each worker
// thread its own Parser without any locking overhead.

thread_local! {
    static KOTLIN_PARSER: RefCell<Parser> = RefCell::new({
        let mut p = Parser::new();
        let _ = p.set_language(&tree_sitter_kotlin::LANGUAGE.into());
        p
    });
    static SWIFT_PARSER: RefCell<Parser> = RefCell::new({
        let mut p = Parser::new();
        let _ = p.set_language(&tree_sitter_swift_bundled::language());
        p
    });
    static JAVA_PARSER: RefCell<Parser> = RefCell::new({
        let mut p = Parser::new();
        let _ = p.set_language(&tree_sitter_java::LANGUAGE.into());
        p
    });
}

// ─── public entry points ────────────────────────────────────────────────────

fn new_file_data(content: &str) -> FileData {
    FileData {
        lines: std::sync::Arc::new(content.lines().map(str::to_owned).collect()),
        ..Default::default()
    }
}

fn with_parsed_tree(
    content: &str,
    parser_key: &'static LocalKey<RefCell<Parser>>,
    visit: impl FnOnce(&mut FileData, tree_sitter::Tree, &[u8]),
) -> FileData {
    let mut data = new_file_data(content);
    let Some(tree) = parser_key.with(|p| p.borrow_mut().parse(content, None)) else {
        return data;
    };
    visit(&mut data, tree, content.as_bytes());
    data
}

fn finalize_parse(data: &mut FileData, root: Node, bytes: &[u8]) {
    data.declared_names = extract_declared_names(&data.lines);
    data.syntax_errors = collect_syntax_errors(root, bytes);
}

pub(crate) fn parse_kotlin(content: &str) -> FileData {
    with_parsed_tree(content, &KOTLIN_PARSER, |data, tree, bytes| {
        let root = tree.root_node();

        // ── definitions ──────────────────────────────────────────────────────
        let Some(qc) = kotlin_def_query() else {
            return;
        };
        let mut cur = QueryCursor::new();
        let mut match_iter = cur.matches(&qc.query, root, bytes);
        let mut matches: Vec<MatchEntry> = Vec::new();
        while let Some(m) = match_iter.next() {
            matches.push(map_def_captures(m, qc.def_idx, qc.name_idx, bytes));
        }

        // Deduplicate: multiple patterns can fire on the same node
        // (e.g. enum class matches both pattern 0 "enum" AND pattern 2 "class").
        let best = dedup_matches(&matches);
        push_def_symbols(
            best,
            queries::def_pattern_meta,
            visibility_at_line,
            &data.lines,
            root,
            bytes,
            &mut data.symbols,
        );

        // ── package + imports (manual tree walk — avoids query overlap issues) ──
        data.extract_package_and_imports(root, bytes);

        // ── interfaces mis-parsed because of a qualified / array-arg annotation ─
        extract_misparsed_annotated_interfaces(root, bytes, data);

        // ── secondary constructors (no @name in tree-sitter patterns) ────────
        data.extract_secondary_constructors(root, bytes);

        // ── anonymous companion objects (no @name in tree-sitter patterns) ────
        extract_anonymous_companion_objects(root, bytes, data);

        // ── supertype relationships (delegation specifiers) ────────────────────
        data.extract_supers_kotlin(root, bytes);

        // ── rhs-type and method-call-rhs inference (unannotated properties) ────
        data.extract_rhs_types_kotlin(root, bytes);

        // ── container assignment (parent class/object for each member) ──────────
        assign_containers(&mut data.symbols);

        // ── synthesize compiler-generated copy() for every data class ────────
        synthesize_data_class_copy(root, bytes, &mut data.symbols);

        // ── synthesize compiler-generated entries/values/valueOf for every enum ──
        synthesize_enum_members(&mut data.symbols);

        finalize_parse(data, root, bytes);
    })
}

pub(crate) fn parse_java(content: &str) -> FileData {
    with_parsed_tree(content, &JAVA_PARSER, |data, tree, bytes| {
        let root = tree.root_node();
        let mut queue = vec![root];
        while let Some(node) = queue.pop() {
            data.extract_java(&node, bytes);
            data.extract_supers_java(&node, bytes);
            let mut cur = node.walk();
            for child in node.children(&mut cur) {
                queue.push(child);
            }
        }
        assign_containers(&mut data.symbols);
        finalize_parse(data, root, bytes);
    })
}

pub(crate) fn parse_swift(content: &str) -> FileData {
    with_parsed_tree(content, &SWIFT_PARSER, |data, tree, bytes| {
        let root = tree.root_node();

        // ── definitions ──────────────────────────────────────────────────────
        let Some(qc) = swift_def_query() else {
            return;
        };
        let def_idx = qc.def_idx;
        let name_idx = qc.name_idx;
        let mut cur = QueryCursor::new();
        let mut match_iter = cur.matches(&qc.query, root, bytes);
        let mut matches: Vec<MatchEntry> = Vec::new();
        while let Some(m) = match_iter.next() {
            let (pidx, slot) = map_def_captures(m, def_idx, name_idx, bytes);
            let entry = if pidx == queries::SWIFT_INIT_PATTERN_IDX && slot[0].is_none() {
                // init_declaration — no @name, synthesize "init"; type_params from @def node.
                let def_cap = m.captures.iter().find(|cap| cap.index == def_idx);
                if let Some(cap) = def_cap {
                    let dr = ts_to_lsp(cap.node.range());
                    let sel = Range::new(
                        Position::new(dr.start.line, dr.start.character),
                        Position::new(
                            dr.start.line,
                            dr.start.character + queries::SWIFT_INIT_NAME.len() as u32,
                        ),
                    );
                    let type_params = cap.node.extract_type_params(bytes);
                    (
                        pidx,
                        [
                            Some((queries::SWIFT_INIT_NAME.to_owned(), dr, sel, type_params)),
                            None,
                        ],
                    )
                } else {
                    (pidx, slot)
                }
            } else {
                (pidx, slot)
            };
            matches.push(entry);
        }

        // Deduplicate: use same BTreeMap strategy as Kotlin parser.
        let best = dedup_matches(&matches);
        push_def_symbols(
            best,
            queries::swift_def_pattern_meta,
            swift_visibility_at_line,
            &data.lines,
            root,
            bytes,
            &mut data.symbols,
        );

        // ── imports (manual tree walk — Swift imports are simpler) ────────────
        data.extract_swift_imports(root, bytes);

        // ── supertype relationships (inheritance specifiers) ──────────────────
        data.extract_supers_swift(root, bytes);

        // ── container assignment (parent class/struct for each member) ───────
        assign_containers(&mut data.symbols);

        // ── synthesize compiler-generated init() for types with no explicit one ─
        synthesize_swift_implicit_init(root, bytes, &mut data.symbols);

        finalize_parse(data, root, bytes);
    })
}

/// Dispatch to the correct parser based on file extension.
pub(crate) fn parse_by_extension(path: &str, content: &str) -> FileData {
    match crate::Language::from_path(path) {
        crate::Language::Kotlin => parse_kotlin(content),
        crate::Language::Java => parse_java(content),
        crate::Language::Swift => parse_swift(content),
    }
}

// ─── shared query pipeline helpers ───────────────────────────────────────────

/// Extract def/name captures from a single `QueryMatch` into a `MatchEntry`.
///
/// Handles the common case shared by both Kotlin and Swift definition queries:
/// each match has a `@def` capture (full node range) and a `@name` capture
/// (identifier text + range).  Returns `[None, None]` when either is absent.
fn map_def_captures<'c, 't>(
    m: &tree_sitter::QueryMatch<'c, 't>,
    def_idx: u32,
    name_idx: u32,
    bytes: &[u8],
) -> MatchEntry {
    let pidx = m.pattern_index;
    let mut def_node: Option<tree_sitter::Node> = None;
    let mut def_range: Option<Range> = None;
    let mut name_text: Option<String> = None;
    let mut name_range: Option<Range> = None;
    for cap in m.captures.iter() {
        if cap.index == def_idx {
            def_node = Some(cap.node);
            def_range = Some(ts_to_lsp(cap.node.range()));
        } else if cap.index == name_idx {
            name_text = cap.node.utf8_text_owned(bytes);
            name_range = Some(ts_to_lsp(cap.node.range()));
        }
    }
    let slot = if let (Some(dn), Some(dr), Some(nt), Some(nr)) =
        (def_node, def_range, name_text, name_range)
    {
        let type_params = dn.extract_type_params(bytes);
        [Some((nt, dr, nr, type_params)), None]
    } else {
        [None, None]
    };
    (pidx, slot)
}

/// Deduplicate a list of `MatchEntry` values by `@name` start position.
///
/// Multiple patterns can fire on the same node (e.g. an enum class matches both
/// the "enum class" pattern and the plain "class" pattern).  Keeps the entry
/// with the **lowest** pattern index — lower index = more specific pattern.
fn dedup_matches(matches: &[MatchEntry]) -> std::collections::BTreeMap<(u32, u32), BestMatch> {
    let mut best: std::collections::BTreeMap<(u32, u32), BestMatch> =
        std::collections::BTreeMap::new();
    for (pidx, slot) in matches {
        if let Some((name, range, sel, type_params)) = slot[0].clone() {
            let key = (sel.start.line, sel.start.character);
            let is_better = best
                .get(&key)
                .map(|(ep, _, _, _, _)| pidx < ep)
                .unwrap_or(true);
            if is_better {
                best.insert(key, (*pidx, name, range, sel, type_params));
            }
        }
    }
    best
}

/// Convert a deduplicated match map into `SymbolEntry` values and append them
/// to `symbols`.  `pattern_meta` maps a pattern index to `(SymbolKind, label)`;
/// `vis_fn` detects the visibility modifier from source lines.
fn push_def_symbols(
    best: std::collections::BTreeMap<(u32, u32), BestMatch>,
    pattern_meta: fn(usize) -> (SymbolKind, Option<&'static str>),
    vis_fn: fn(&[String], usize) -> Visibility,
    lines: &[String],
    root: Node,
    bytes: &[u8],
    symbols: &mut Vec<SymbolEntry>,
) {
    for (_, (pidx, name, range, sel, type_params)) in best {
        let (kind, _) = pattern_meta(pidx);
        if kind != SymbolKind::NULL {
            let visibility = vis_fn(lines, sel.start.line as usize);
            let detail = extract_detail(lines, range.start.line, range.end.line);
            // `SymbolKind::METHOD` covers a member function (nested inside a
            // class/interface/object body), including a MEMBER EXTENSION
            // function such as `interface ColumnScope { fun Modifier.weight(...) }`
            // — its `function_declaration` CST node carries a `receiver_type`
            // child exactly like a top-level extension `fun`'s does, so it must
            // not be excluded here just because nesting demoted its `kind` from
            // `FUNCTION` to `METHOD` (see `queries.rs`'s pattern 9 vs 10).
            let (extension_receiver, extension_receiver_type) = if matches!(
                kind,
                SymbolKind::FUNCTION
                    | SymbolKind::METHOD
                    | SymbolKind::OPERATOR
                    | SymbolKind::PROPERTY
                    | SymbolKind::VARIABLE
            ) {
                extract_extension_receiver_from_cst(root, bytes, &range)
            } else {
                (String::new(), String::new())
            };
            let (params, param_counts) = if matches!(
                kind,
                SymbolKind::FUNCTION
                    | SymbolKind::METHOD
                    | SymbolKind::OPERATOR
                    | SymbolKind::CONSTRUCTOR
                    | SymbolKind::CLASS
                    | SymbolKind::STRUCT
            ) {
                extract_params_and_counts(root, bytes, &range)
            } else {
                (String::new(), (0, 0))
            };
            // `METHOD` covers a member extension (see the comment above on
            // `extension_receiver`'s own kind match) — without it here, a
            // `ColumnScope`-style member extension's trailing-lambda call
            // form would never be offered in completion.
            let trailing_lambda = matches!(kind, SymbolKind::FUNCTION | SymbolKind::METHOD)
                && last_value_param_is_function_type(root, bytes, &range);
            let deprecated = deprecated_at_line(lines, sel.start.line as usize);
            symbols.push(SymbolEntry {
                name,
                kind,
                visibility,
                range,
                selection_range: sel,
                detail,
                container: None,
                params,
                param_counts,
                cold: pack_cold_fields(
                    type_params,
                    extension_receiver,
                    extension_receiver_type,
                    String::new(),
                ),
                trailing_lambda,
                deprecated,
            });
        }
    }
}

// ─── Data class compiler-generated method synthesis ─────────────────────────

/// Name of the `copy()` member the compiler generates for every `data class`.
pub(crate) const DATA_CLASS_COPY: &str = "copy";

/// Whether `symbol` is the `copy()` [`synthesize_data_class_copy`] generated
/// for a data class declared in the same file (`file_symbols`). The synthetic
/// entry reuses its class's own range, so a bare-name lookup that lands on it
/// lands on whichever data class happens to match — it is only ever reachable
/// through a receiver typed as that class.
pub(crate) fn is_synthesized_data_class_copy(
    symbol: &SymbolEntry,
    file_symbols: &[SymbolEntry],
) -> bool {
    if symbol.name != DATA_CLASS_COPY {
        return false;
    }
    let Some(class_name) = symbol.container.as_deref() else {
        return false;
    };
    file_symbols.iter().any(|candidate| {
        candidate.kind == SymbolKind::STRUCT
            && candidate.name == class_name
            && candidate.selection_range == symbol.selection_range
    })
}

/// Synthesize the compiler-generated `copy()` function for every `data class`.
///
/// `copy()` has the same parameter list as the primary constructor, but every
/// parameter carries a default value — so `param_counts = (0, N)`.  Without
/// this entry the diagnostics engine has no signature to validate against, and
/// an unrelated `copy` function found elsewhere can cause false positives.
///
/// Params are extracted directly from the CST so that function-type parameters
/// like `val f: (Int) -> Unit` are not mis-split by the `->` arrow.
fn synthesize_data_class_copy(root: Node, bytes: &[u8], symbols: &mut Vec<SymbolEntry>) {
    let data_classes: Vec<SymbolEntry> = symbols
        .iter()
        .filter(|s| s.kind == SymbolKind::STRUCT)
        .cloned()
        .collect();

    for cls in data_classes {
        let total = cls.param_counts.1;
        let copy_params = copy_params_from_cst(root, bytes, &cls);
        let detail = format!("fun copy({}): {}", copy_params, cls.name);
        symbols.push(SymbolEntry {
            name: DATA_CLASS_COPY.to_owned(),
            kind: SymbolKind::FUNCTION,
            visibility: cls.visibility,
            range: cls.range,
            selection_range: cls.selection_range,
            detail,
            params: copy_params,
            // All params have defaults in copy() — (required=0, total=N)
            param_counts: (0, total),
            container: Some(cls.name),
            cold: None,
            trailing_lambda: false,
            deprecated: cls.deprecated,
        });
    }
}

/// Synthesize the five compiler-generated members every `enum class` gets:
/// the static `entries` (a `EnumEntries<T>` property, Kotlin 1.9+),
/// `values()` (`Array<T>`), `valueOf(name: String)` (`T`), and the
/// `kotlin.Enum` instance members `name` (`String`) and `ordinal` (`Int`).
/// None of these ever appears as a literal declared symbol in the source
/// text — the compiler generates them — so without this, `Flavor.entries`/
/// `TransactionAction.valueOf(it.name)`/`it.name` (on an enum-typed `it`)
/// resolve to zero candidates no matter how correct qualified-member lookup
/// otherwise is. Same synthesis shape as [`synthesize_data_class_copy`] just
/// above. `name`/`ordinal` were previously believed to be "already handled"
/// by `Indexer::find_field_type`'s `synthetic_enum_field` — that helper only
/// feeds type inference (hover/inlay chain propagation), never a real
/// go-to-def `Location`, so qualified resolution of `.name`/`.ordinal`
/// dead-ended until they got a real synthesized symbol here too.
fn synthesize_enum_members(symbols: &mut Vec<SymbolEntry>) {
    let enum_classes: Vec<SymbolEntry> = symbols
        .iter()
        .filter(|s| s.kind == SymbolKind::ENUM)
        .cloned()
        .collect();

    for cls in enum_classes {
        // `range` deliberately points at the class name's own (small) span,
        // not `cls.range` (the full class body): `find_name_scoped_to_container`
        // treats a member whose `range` equals its container's `range` as the
        // container symbol matching itself and excludes it. Using `cls.range`
        // here — as `synthesize_data_class_copy` above does — would make these
        // three synthesized members invisible to that lookup. It's harmless
        // there only because `copy()` is instance-called and resolves through
        // a different path; `Type.entries`/`values()`/`valueOf()` are
        // type-qualified and go through exactly this containment check.
        symbols.push(SymbolEntry {
            name: "entries".to_owned(),
            kind: SymbolKind::PROPERTY,
            visibility: cls.visibility,
            range: cls.selection_range,
            selection_range: cls.selection_range,
            detail: format!("val entries: EnumEntries<{}>", cls.name),
            params: String::new(),
            param_counts: (0, 0),
            container: Some(cls.name.clone()),
            cold: None,
            trailing_lambda: false,
            deprecated: false,
        });
        symbols.push(SymbolEntry {
            name: "values".to_owned(),
            kind: SymbolKind::FUNCTION,
            visibility: cls.visibility,
            range: cls.selection_range,
            selection_range: cls.selection_range,
            detail: format!("fun values(): Array<{}>", cls.name),
            params: String::new(),
            param_counts: (0, 0),
            container: Some(cls.name.clone()),
            cold: None,
            trailing_lambda: false,
            deprecated: false,
        });
        symbols.push(SymbolEntry {
            name: "valueOf".to_owned(),
            kind: SymbolKind::FUNCTION,
            visibility: cls.visibility,
            range: cls.selection_range,
            selection_range: cls.selection_range,
            detail: format!("fun valueOf(value: String): {}", cls.name),
            params: "value: String".to_owned(),
            param_counts: (1, 1),
            container: Some(cls.name.clone()),
            cold: None,
            trailing_lambda: false,
            deprecated: false,
        });
        symbols.push(SymbolEntry {
            name: "name".to_owned(),
            kind: SymbolKind::PROPERTY,
            visibility: cls.visibility,
            range: cls.selection_range,
            selection_range: cls.selection_range,
            detail: "val name: String".to_owned(),
            params: String::new(),
            param_counts: (0, 0),
            container: Some(cls.name.clone()),
            cold: None,
            trailing_lambda: false,
            deprecated: false,
        });
        symbols.push(SymbolEntry {
            name: "ordinal".to_owned(),
            kind: SymbolKind::PROPERTY,
            visibility: cls.visibility,
            range: cls.selection_range,
            selection_range: cls.selection_range,
            detail: "val ordinal: Int".to_owned(),
            params: String::new(),
            param_counts: (0, 0),
            container: Some(cls.name),
            cold: None,
            trailing_lambda: false,
            deprecated: false,
        });
    }
}

/// Extract `copy()` parameter text from the CST primary constructor for `cls`.
///
/// Walks `class_declaration → primary_constructor → class_parameter*`, joining
/// each parameter's text after stripping `val`/`var` modifiers.  Tree-sitter
/// already delimits each `class_parameter` correctly, so function-type params
/// like `(Int) -> Unit` are never mis-split on the `->` arrow.
fn copy_params_from_cst(root: Node, bytes: &[u8], cls: &SymbolEntry) -> String {
    let params = primary_ctor_class_params(root, bytes, cls);
    if params.is_empty() {
        return String::new();
    }
    params.join(", ")
}

/// Locate the `primary_constructor` node for `cls` and return each
/// `class_parameter` child's text with `val`/`var` stripped.
fn primary_ctor_class_params(root: Node, bytes: &[u8], cls: &SymbolEntry) -> Vec<String> {
    let start = tree_sitter::Point {
        row: cls.selection_range.start.line as usize,
        column: cls.selection_range.start.character as usize,
    };
    let Some(name_node) = crate::node_ext::descendant_for_point(root, bytes, start) else {
        return vec![];
    };
    // Walk up to the enclosing class_declaration.
    let mut node = name_node;
    loop {
        if node.kind() == KIND_CLASS_DECL {
            break;
        }
        let Some(parent) = node.parent() else {
            return vec![];
        };
        node = parent;
    }
    // Find the primary_constructor child.
    let mut cur = node.walk();
    let Some(primary_ctor) = node
        .children(&mut cur)
        .find(|n| n.kind() == KIND_PRIMARY_CTOR)
    else {
        return vec![];
    };
    // Collect class_parameter children, stripping val/var modifiers.
    let mut cur2 = primary_ctor.walk();
    primary_ctor
        .children(&mut cur2)
        .filter(|n| n.kind() == KIND_CLASS_PARAM)
        .filter_map(|param| {
            let text = param.utf8_text(bytes).ok()?;
            // Normalise multi-line params: collapse runs of whitespace to spaces.
            let text: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
            let stripped = text
                .strip_prefix("val ")
                .or_else(|| text.strip_prefix("var "))
                .unwrap_or(&text)
                .to_owned();
            Some(stripped)
        })
        .collect()
}

// ─── Swift implicit-initializer synthesis ────────────────────────────────────

/// Synthesize the compiler-provided initializer for Swift `struct`/`class`
/// types that declare no explicit `init`.
///
/// Swift gives every `struct` a memberwise initializer — one parameter per
/// stored property, in declaration order, required unless the property has a
/// default value — when the struct declares no initializer of its own. A
/// `class` only gets a synthesized zero-arg `init()` when every stored
/// property already has a default value (Swift's "default initializers"
/// rule); otherwise it has no usable initializer without one being declared
/// explicitly, so nothing is synthesized. Computed properties
/// (`var x: Int { … }`) hold no storage and are excluded either way.
///
/// Without this, a call like `Point(x: 1, y: 2)` has no signature to
/// validate against (the struct's own CST node never carries constructor
/// params — Swift has no Kotlin-style inline primary constructor), causing
/// call-arg diagnostics to falsely treat every non-empty struct/class
/// construction as a 0-argument call.
fn synthesize_swift_implicit_init(root: Node, bytes: &[u8], symbols: &mut Vec<SymbolEntry>) {
    // `extension Foo { ... }` is indexed with the same `SymbolKind::CLASS` as
    // an actual `class`/`struct` (both are `class_declaration` in the Swift
    // grammar, see `SWIFT_DEFINITIONS`) — exclude it here. An extension can
    // only add *convenience* initializers, never a designated one, and per
    // Swift's own rule it never suppresses or replaces the type's own
    // memberwise/default initializer (only initializers declared in the
    // type's *original* implementation do that).
    let types: Vec<SymbolEntry> = symbols
        .iter()
        .filter(|s| matches!(s.kind, SymbolKind::STRUCT | SymbolKind::CLASS))
        .filter(|s| !swift_class_decl_is_extension(root, bytes, &s.range))
        .cloned()
        .collect();

    for ty in types {
        // Only an `init` declared inside the type's own body counts — one
        // added by a same-named `extension` elsewhere must not suppress
        // synthesis (see comment above).
        let has_explicit_init = symbols.iter().any(|s| {
            s.kind == SymbolKind::CONSTRUCTOR
                && s.container.as_deref() == Some(ty.name.as_str())
                && range_contains_lines(&ty.range, &s.range)
        });
        if has_explicit_init {
            continue;
        }

        let props: Vec<(String, bool)> = symbols
            .iter()
            .filter(|s| {
                s.kind == SymbolKind::PROPERTY && s.container.as_deref() == Some(ty.name.as_str())
            })
            .filter_map(|p| swift_stored_property_signature(root, bytes, &p.range))
            .collect();

        let (params, param_counts) = if ty.kind == SymbolKind::STRUCT {
            let total = props.len() as u8;
            let required = props.iter().filter(|(_, has_default)| !has_default).count() as u8;
            let text = props
                .iter()
                .map(|(text, _)| text.clone())
                .collect::<Vec<_>>()
                .join(", ");
            (text, (required, total))
        } else {
            if props.iter().any(|(_, has_default)| !has_default) {
                continue;
            }
            (String::new(), (0, 0))
        };

        symbols.push(SymbolEntry {
            name: queries::SWIFT_INIT_NAME.to_owned(),
            kind: SymbolKind::CONSTRUCTOR,
            visibility: ty.visibility,
            range: ty.range,
            selection_range: ty.selection_range,
            detail: format!("init({params})"),
            params,
            param_counts,
            container: Some(ty.name.clone()),
            cold: None,
            trailing_lambda: false,
            deprecated: ty.deprecated,
        });
    }
}

/// Returns `true` when `outer` fully encloses `inner` by line range — the
/// same nesting test `assign_containers` uses to determine containment.
fn range_contains_lines(outer: &Range, inner: &Range) -> bool {
    outer.start.line <= inner.start.line && outer.end.line >= inner.end.line
}

/// Returns `true` if the Swift `class`/`struct`/`extension` declaration
/// starting at `range` is actually an `extension` — the Swift grammar
/// reuses the same `class_declaration` node kind for all four, distinguished
/// only by an anonymous keyword child (see `SWIFT_DEFINITIONS`).
fn swift_class_decl_is_extension(root: Node, bytes: &[u8], range: &Range) -> bool {
    let start_point = tree_sitter::Point {
        row: range.start.line as usize,
        column: range.start.character as usize,
    };
    let Some(node) = crate::node_ext::descendant_for_point(root, bytes, start_point) else {
        return false;
    };
    let decl = find_ancestor_decl(node);
    if decl.kind() != KIND_CLASS_DECL {
        return false;
    }
    let mut cursor = decl.walk();
    if cursor.goto_first_child() {
        loop {
            if cursor.node().kind() == KIND_EXTENSION_KW {
                return true;
            }
            if !cursor.goto_next_sibling() {
                break;
            }
        }
    }
    false
}

/// For a Swift stored property whose declaration starts at `range`, return
/// `(param_text, has_default_value)` for use in a synthesized initializer, or
/// `None` if the property is computed (`var x: Int { … }`) and therefore
/// holds no storage.
fn swift_stored_property_signature(
    root: Node,
    bytes: &[u8],
    range: &Range,
) -> Option<(String, bool)> {
    let start_point = tree_sitter::Point {
        row: range.start.line as usize,
        column: range.start.character as usize,
    };
    let node = crate::node_ext::descendant_for_point(root, bytes, start_point)?;
    let decl = find_ancestor_decl(node);
    if decl.kind() != KIND_PROP_DECL {
        return None;
    }
    let mut has_default = false;
    let mut is_computed = false;
    let mut cursor = decl.walk();
    if cursor.goto_first_child() {
        loop {
            match cursor.node().kind() {
                KIND_COMPUTED_PROPERTY => is_computed = true,
                KIND_EQ => has_default = true,
                _ => {}
            }
            if !cursor.goto_next_sibling() {
                break;
            }
        }
    }
    if is_computed {
        return None;
    }
    let text = decl.utf8_text(bytes).ok()?;
    let text: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let stripped = text
        .strip_prefix("let ")
        .or_else(|| text.strip_prefix("var "))
        .unwrap_or(text.as_str())
        .to_owned();
    Some((stripped, has_default))
}

// ─── Container assignment (post-extraction pass) ─────────────────────────────

/// Classify container-like symbol kinds (class, interface, object, enum).
pub(crate) fn is_container_kind(kind: SymbolKind) -> bool {
    matches!(
        kind,
        SymbolKind::CLASS
            | SymbolKind::INTERFACE
            | SymbolKind::STRUCT
            | SymbolKind::ENUM
            | SymbolKind::OBJECT
    )
}

/// Assign `container` field to each symbol based on range nesting.
///
/// For each non-container symbol, finds the tightest enclosing container.
/// For nested containers, assigns the parent container.
/// Top-level symbols get `None`.
fn assign_containers(symbols: &mut [SymbolEntry]) {
    let containers: Vec<(usize, Range)> = symbols
        .iter()
        .enumerate()
        .filter(|(_, s)| is_container_kind(s.kind))
        .map(|(i, s)| (i, s.range))
        .collect();

    for i in 0..symbols.len() {
        let sym_range = symbols[i].range;

        // Find tightest enclosing container (smallest range that fully encloses this symbol).
        // Skip self: a container with identical start AND end position is the symbol itself.
        let parent = containers
            .iter()
            .filter(|(ci, cr)| {
                *ci != i
                    && cr.start.line <= sym_range.start.line
                    && cr.end.line >= sym_range.end.line
                    && (cr.start != sym_range.start || cr.end != sym_range.end)
            })
            .min_by_key(|(_, cr)| {
                (
                    cr.end.line - cr.start.line,
                    cr.end.character.saturating_sub(cr.start.character),
                )
            });

        if let Some(&(pi, _)) = parent {
            symbols[i].container = Some(symbols[pi].name.clone());
        }
    }
}

// ─── Java extraction (manual traversal — Java grammar has named fields) ──────

fn first_identifier(node: &Node, bytes: &[u8]) -> Option<(String, Range)> {
    if let Some(n) = node.child_by_field_name("name") {
        if let Ok(t) = n.utf8_text(bytes) {
            return Some((t.to_owned(), ts_to_lsp(n.range())));
        }
    }
    let mut cur = node.walk();
    for child in node.children(&mut cur) {
        if matches!(
            child.kind(),
            k if k == KIND_TYPE_IDENT || k == KIND_SIMPLE_IDENT || k == KIND_IDENTIFIER
        ) {
            if let Ok(t) = child.utf8_text(bytes) {
                if !t.is_empty()
                    && t.chars()
                        .next()
                        .map(|c| c.is_alphabetic() || c == '_')
                        .unwrap_or(false)
                    && t.chars().all(|c| c.is_alphanumeric() || c == '_')
                {
                    return Some((t.to_owned(), ts_to_lsp(child.range())));
                }
            }
        }
    }
    None
}

// ─── helpers ─────────────────────────────────────────────────────────────────

fn ts_to_lsp(r: tree_sitter::Range) -> Range {
    Range {
        start: Position {
            line: r.start_point.row as u32,
            character: r.start_point.column as u32,
        },
        end: Position {
            line: r.end_point.row as u32,
            character: r.end_point.column as u32,
        },
    }
}

/// Walk the tree-sitter tree and collect ERROR / MISSING nodes as syntax errors.
///
/// Uses `has_error()` to prune clean subtrees (no wasted traversal).
/// Recurses into ERROR children to find nested MISSING nodes (more precise),
/// but deduplicates by `(start_line, start_col)` and caps at `MAX_ERRORS`.
const MAX_SYNTAX_ERRORS: usize = 20;

/// Returns true if this ERROR node is a lone `,` inside a `@file:[...]` annotation.
/// tree-sitter-kotlin's `repeat1` for the bracket syntax still has no comma
/// separators, so each comma becomes a spurious ERROR node — confirmed still present
/// under ABI-15 (`brokk-tree-sitter-kotlin` 0.4.0), not just the older 0.3.8 grammar.
fn is_file_annotation_comma_error(node: &Node, bytes: &[u8]) -> bool {
    if !node.is_error() {
        return false;
    }
    if node.utf8_text(bytes).unwrap_or("").trim() != "," {
        return false;
    }
    let start_byte = node.start_byte();
    if start_byte < 5 {
        return false;
    }
    // Restrict the search to the current line so we don't match `@file:`
    // occurrences from earlier lines (e.g. in comments or string literals).
    let before = std::str::from_utf8(&bytes[..start_byte]).unwrap_or("");
    let line_start = before.rfind('\n').map(|i| i + 1).unwrap_or(0);
    let current_line = before[line_start..].trim_start();
    if let Some(after_file) = current_line.strip_prefix("@file:") {
        if after_file.trim_start().starts_with('[') {
            return true;
        }
    }
    false
}

fn push_interface_symbol(
    name: &str,
    node: &Node,
    sel_node_range: tree_sitter::Range,
    bytes: &[u8],
    data: &mut FileData,
) {
    let visibility = visibility_at_line(&data.lines, node.range().start_point.row);
    let range = ts_to_lsp(node.range());
    let sel = ts_to_lsp(sel_node_range);
    let detail = extract_detail_from_node(*node, bytes, &data.lines);
    let type_params = node.extract_type_params_or_error_child(bytes);
    let deprecated = deprecated_at_line(&data.lines, range.start.line as usize);
    data.symbols.push(SymbolEntry {
        name: name.to_owned(),
        kind: SymbolKind::INTERFACE,
        visibility,
        range,
        selection_range: sel,
        detail,
        container: None,
        params: String::new(),
        param_counts: (0, 0),
        cold: pack_cold_fields(type_params, String::new(), String::new(), String::new()),
        trailing_lambda: false,
        deprecated,
    });
}

/// Recover an interface symbol that tree-sitter-kotlin mis-parsed because of its
/// annotations. A *qualified* annotation (`@A.B.C`) and/or a multi-line array-arg
/// annotation (`@Subcomponent(modules = [X::class])`) before an interface can make
/// `internal interface Foo { … }` parse as expression soup —
/// `infix_expression(simple_identifier "internal", simple_identifier "interface",
/// call_expression(simple_identifier "Foo", …))` instead of a `class_declaration` — so
/// `Foo` is never emitted as a symbol (breaks go-to-def, hover, resolution).
///
/// The mis-parse can occur with **no** `ERROR` node (a qualified annotation alone
/// triggers it), so this cannot gate on `has_error()`; it instead gates on a top-level
/// expression node, since normal Kotlin top level holds only declarations (see body).
fn extract_misparsed_annotated_interfaces(root: Node, bytes: &[u8], data: &mut FileData) {
    // The mis-parse surfaces the whole declaration as a top-level `prefix_expression`
    // (annotations) wrapping an `infix_expression` — normal Kotlin top level only has
    // declarations, so a top-level expression node is the (cheap) signal that this
    // recovery is needed. Note: a qualified annotation can trigger the mis-parse with
    // NO ERROR node, so we cannot gate on `has_error()`.
    let mut cursor = root.walk();
    let needs_recovery = root
        .children(&mut cursor)
        .any(|child| matches!(child.kind(), KIND_PREFIX_EXPR | KIND_INFIX_EXPR));
    drop(cursor);
    if !needs_recovery {
        return;
    }

    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if node.kind() == KIND_INFIX_EXPR {
            if let Some(name_node) = misparsed_interface_name_node(&node, bytes) {
                if let Ok(name) = name_node.utf8_text(bytes) {
                    let already_extracted = data.symbols.iter().any(|symbol| symbol.name == name);
                    if !name.is_empty() && !already_extracted {
                        push_interface_symbol(name, &node, name_node.range(), bytes, data);
                    }
                }
            }
        }
        let mut child_cursor = node.walk();
        for child in node.children(&mut child_cursor) {
            stack.push(child);
        }
    }
}

/// If `infix` is the mis-parse of `[modifiers] interface Name { … }`, return the
/// `simple_identifier` node holding `Name`. The `interface` keyword appears as a
/// bare `simple_identifier`; the name follows as a `call_expression` callee (with a
/// body) or a trailing `simple_identifier` (no body).
fn misparsed_interface_name_node<'a>(infix: &Node<'a>, bytes: &[u8]) -> Option<Node<'a>> {
    let mut cursor = infix.walk();
    let children: Vec<Node<'a>> = infix.children(&mut cursor).collect();
    drop(cursor);
    let interface_keyword_index = children.iter().position(|child| {
        child.kind() == KIND_SIMPLE_IDENT && child.utf8_text(bytes).ok() == Some("interface")
    })?;
    let name_node = children.get(interface_keyword_index + 1)?;
    match name_node.kind() {
        KIND_CALL_EXPR => name_node.first_child_of_kind(KIND_SIMPLE_IDENT),
        KIND_SIMPLE_IDENT => Some(*name_node),
        _ => None,
    }
}

/// Walk the Kotlin AST and emit CONSTRUCTOR symbols for all `secondary_constructor`
/// nodes, using the enclosing `class_declaration` name as the symbol name.
///
/// Kotlin secondary constructors are not captured by the tree-sitter query patterns
/// (they have no `name` node — the class name is the constructor name). This function
/// fills that gap so that call-arg diagnostics can detect multi-constructor classes
/// and avoid false positives.
fn extract_secondary_constructors(root: Node, bytes: &[u8], data: &mut FileData) {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if node.kind() == KIND_SECONDARY_CTOR {
            // Structure: class_declaration → class_body → secondary_constructor
            let class_name = node
                .parent()
                .and_then(|body| body.parent())
                .filter(|n| n.kind() == KIND_CLASS_DECL)
                .and_then(|class| class.extract_type_name(bytes));
            if let Some(name) = class_name {
                let params_node = node.first_child_of_kind(KIND_FUN_VALUE_PARAMS);
                let (params, param_counts) = params_node
                    .map_or((String::new(), (0u8, 0u8)), |pn| {
                        (extract_inner_text(&pn, bytes), count_params_from_node(&pn))
                    });
                let range = ts_to_lsp(node.range());
                let sel = Range::new(
                    range.start,
                    Position::new(
                        range.start.line,
                        range.start.character + "constructor".len() as u32,
                    ),
                );
                let detail = extract_detail(&data.lines, range.start.line, range.end.line);
                let visibility = visibility_at_line(&data.lines, range.start.line as usize);
                let deprecated = deprecated_at_line(&data.lines, range.start.line as usize);
                data.symbols.push(SymbolEntry {
                    name,
                    kind: SymbolKind::CONSTRUCTOR,
                    visibility,
                    range,
                    selection_range: sel,
                    detail,
                    container: None,
                    params,
                    param_counts,
                    cold: None,
                    trailing_lambda: false,
                    deprecated,
                });
            }
        }
        let mut cursor = node.walk();
        stack.extend(node.children(&mut cursor));
    }
}

/// The implicit name Kotlin gives an unnamed `companion object { ... }`.
pub(crate) const COMPANION_OBJECT_NAME: &str = "Companion";

/// Anonymous `companion object { ... }` has no `type_identifier` child, so the
/// tree-sitter query (which requires a `@name` capture) never matches it — only
/// the named form `companion object Factory { ... }` does. Without a symbol entry
/// for the anonymous case, `assign_containers` can't tell a companion member apart
/// from a regular instance member of the same enclosing class (both get `container
/// == "Foo"`), which is what let `Foo.fooFunc()` resolve to the wrong overload when
/// both a member and a companion member share the name. Synthesize the missing
/// entry with Kotlin's implicit name "Companion" so container assignment nests
/// companion members under it instead.
fn extract_anonymous_companion_objects(root: Node, bytes: &[u8], data: &mut FileData) {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if node.kind() == KIND_COMPANION_OBJ && node.extract_type_name(bytes).is_none() {
            let range = ts_to_lsp(node.range());
            let sel = Range::new(
                range.start,
                Position::new(
                    range.start.line,
                    range.start.character + "companion object".len() as u32,
                ),
            );
            let detail = extract_detail(&data.lines, range.start.line, range.end.line);
            let visibility = visibility_at_line(&data.lines, range.start.line as usize);
            let deprecated = deprecated_at_line(&data.lines, range.start.line as usize);
            data.symbols.push(SymbolEntry {
                name: COMPANION_OBJECT_NAME.to_owned(),
                kind: SymbolKind::OBJECT,
                visibility,
                range,
                selection_range: sel,
                detail,
                container: None,
                params: String::new(),
                param_counts: (0, 0),
                cold: None,
                trailing_lambda: false,
                deprecated,
            });
        }
        let mut cursor = node.walk();
        stack.extend(node.children(&mut cursor));
    }
}

fn collect_syntax_errors(root: Node, bytes: &[u8]) -> Vec<SyntaxError> {
    if !root.has_error() {
        return Vec::new();
    }

    let mut errors = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut stack = vec![root];

    while let Some(node) = stack.pop() {
        if errors.len() >= MAX_SYNTAX_ERRORS {
            break;
        }

        if node.is_missing() {
            let range = ts_to_lsp(node.range());
            let key = (range.start.line, range.start.character);
            if seen.insert(key) {
                let kind = node.kind();
                errors.push(SyntaxError {
                    range,
                    message: format!("missing `{kind}`"),
                });
            }
        } else if node.is_error() {
            // Skip lone `,` inside @file:[...] bracket syntax (grammar still doesn't
            // support comma-separated file annotations — see is_file_annotation_comma_error).
            if is_file_annotation_comma_error(&node, bytes) {
                continue;
            }
            let range = ts_to_lsp(node.range());
            let key = (range.start.line, range.start.character);
            if seen.insert(key) {
                let text: String = node
                    .utf8_text(bytes)
                    .unwrap_or("")
                    .chars()
                    .take(30)
                    .collect();
                let first_line = text.lines().next().unwrap_or(&text);
                errors.push(SyntaxError {
                    range,
                    message: if first_line.is_empty() {
                        "syntax error".into()
                    } else {
                        format!("unexpected `{first_line}`")
                    },
                });
            }
            // Recurse into ERROR children to find nested MISSING nodes.
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                stack.push(child);
            }
        } else if node.has_error() {
            // Only recurse into subtrees that contain errors.
            let mut cursor = node.walk();
            stack.extend(node.children(&mut cursor));
        }
        // else: clean subtree — skip entirely.
    }

    errors
}

/// Extract a short declaration signature from source lines.
///
/// Concatenates lines starting at `start_line`, strips leading whitespace,
/// and truncates at the first `{` or `=` that begins a body — leaving just
/// the declaration header.  Result is capped at 120 characters.
///
/// Examples:
///   `fun addBiometryToPowerAuth(isAllowedForActiveOp: Boolean): Boolean`
///   `class CreatePinViewModel @Inject constructor(`
///   `val isChecked: Boolean`
/// Maximum number of characters in an extracted detail string before truncation.
const MAX_DETAIL_CHARS: usize = 120;

/// Extract the bare receiver type name from a `fun` declaration detail string.
///
/// Handles:
/// - `fun Foo.bar()` → `"Foo"`
/// - `fun <T> List<T>.bar()` → `"List"`
/// - `fun Foo.Bar.baz()` → `"Bar"` (last qualified segment)
/// - `fun bar()` (no receiver) → `""`
/// - Non-`fun` details → `""`
#[cfg(test)]
pub(crate) fn extract_extension_receiver(detail: &str) -> &str {
    let receiver_with_generics = extract_extension_receiver_full(detail);
    if receiver_with_generics.is_empty() {
        return "";
    }
    let base_end = receiver_with_generics
        .find('<')
        .unwrap_or(receiver_with_generics.len());
    let base = receiver_with_generics[..base_end].trim_end();
    // Return only the last qualified segment (e.g. `Outer.Inner` → `Inner`).
    base.rsplit('.').next().unwrap_or(base)
}

/// Extract the full extension receiver type including generics from a detail string.
///
/// Given `"fun <E, S> Flow<ReducedResult<E, S>>.collectState(…)"`,
/// returns `"Flow<ReducedResult<E, S>>"`.
///
/// Returns an empty string when the detail is not an extension function.
#[cfg(test)]
pub(crate) fn extract_extension_receiver_full(detail: &str) -> &str {
    let s = detail.trim_start();
    // Must start with `fun` (possibly after annotations/visibility modifiers).
    let after_fun = if let Some(rest) = s.strip_prefix("fun") {
        if rest.starts_with(|c: char| c.is_alphanumeric() || c == '_') {
            return "";
        }
        rest
    } else {
        // Try stripping leading keywords before `fun` (e.g. `private fun`,
        // `suspend fun`, `inline suspend fun`).  Walk past any sequence of
        // word tokens separated by whitespace until we hit `fun`.
        let mut remaining = s;
        loop {
            let word_end = remaining
                .find(|c: char| !c.is_alphanumeric() && c != '_')
                .unwrap_or(remaining.len());
            if word_end == 0 {
                return "";
            }
            let word = &remaining[..word_end];
            remaining = remaining[word_end..].trim_start();
            if word == "fun" {
                break;
            }
            if remaining.is_empty() {
                return "";
            }
        }
        remaining
    };
    let after_fun = after_fun.trim_start();
    // Skip optional type params `<T, R>`.
    let after_type_params = if after_fun.starts_with('<') {
        let end = skip_balanced(after_fun, '<', '>');
        after_fun[end..].trim_start()
    } else {
        after_fun
    };
    // What follows must be `ReceiverType.funcName`.  Find the last `.` before `(`.
    let paren_pos = after_type_params
        .find('(')
        .unwrap_or(after_type_params.len());
    let before_paren = &after_type_params[..paren_pos];
    let dot_pos = match before_paren.rfind('.') {
        Some(p) => p,
        None => return "",
    };
    // Receiver portion is everything before that dot, including generics.
    before_paren[..dot_pos].trim()
}

/// Skip over balanced delimiters starting at index 0 of `s`.
/// Returns the index *after* the closing delimiter.
#[cfg(test)]
fn skip_balanced(s: &str, open: char, close: char) -> usize {
    let mut depth = 0usize;
    for (i, c) in s.char_indices() {
        if c == open {
            depth += 1;
        }
        if c == close {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return i + c.len_utf8();
            }
        }
    }
    s.len()
}

/// Extract extension receiver name and full type from the CST.
///
/// Walks the `function_declaration` children looking for a `user_type` node
/// followed by `"."` — this is the extension receiver in the Kotlin grammar.
/// Returns `(last_qualified_segment, full_type_with_generics)`, e.g.
/// `("Flow", "Flow<ReducedResult<E, S>>")` or `("Bar", "")` for
/// `fun Foo.Bar.baz()`.
/// Returns `("", "")` when the function is not an extension function.
fn extract_extension_receiver_from_cst(
    root: Node,
    bytes: &[u8],
    range: &Range,
) -> (String, String) {
    let empty = (String::new(), String::new());
    let start_point = tree_sitter::Point {
        row: range.start.line as usize,
        column: range.start.character as usize,
    };
    let Some(node) = crate::node_ext::descendant_for_point(root, bytes, start_point) else {
        return empty;
    };
    let decl = find_ancestor_decl(node);
    if !matches!(decl.kind(), KIND_FUN_DECL | KIND_PROP_DECL) {
        return empty;
    }
    extension_receiver_from_decl(decl, bytes)
}

/// Extracts `(last_qualified_segment, full_type_with_generics)` from a
/// `function_declaration`/`property_declaration` node's `receiver_type` child,
/// e.g. `("Flow", "Flow<ReducedResult<E, S>>")` or `("Bar", "")` for
/// `fun Foo.Bar.baz()`. Returns `("", "")` when `decl` has no receiver.
///
/// Single source of truth for this grammar shape — every caller needing an
/// extension function/property's receiver type MUST go through this, not
/// re-derive it, since `receiver_type` wrapping `user_type` (rather than
/// `user_type` being a direct child of the declaration) is an ABI-15 grammar
/// shape (`fwcd/tree-sitter-kotlin` main as of 2026-02) that a second,
/// independent implementation previously missed, silently breaking every
/// implicit-receiver call inside an extension function/property.
pub(crate) fn extension_receiver_from_decl(decl: Node, bytes: &[u8]) -> (String, String) {
    let empty = (String::new(), String::new());
    let mut cursor = decl.walk();
    for child in decl.children(&mut cursor) {
        if child.kind() != KIND_RECEIVER_TYPE {
            continue;
        }
        // `receiver_type` wraps `user_type` directly for a plain or
        // qualified receiver (`Foo`, `Foo.Bar` — the dot is internal to the
        // one `user_type` node), or wraps `nullable_type (user_type ...)`
        // for a nullable receiver (`Foo?`).
        let nullable_wrapper = child.first_child_of_kind(KIND_NULLABLE_TYPE);
        let Some(user_type) = child
            .first_child_of_kind(KIND_USER_TYPE)
            .or_else(|| nullable_wrapper?.first_child_of_kind(KIND_USER_TYPE))
        else {
            continue;
        };

        let full = user_type
            .utf8_text(bytes)
            .unwrap_or("")
            .lines()
            .map(|line| line.trim())
            .collect::<Vec<_>>()
            .join(" ");
        let without_generics = full.split('<').next().unwrap_or("").trim_end();
        let base = without_generics
            .rsplit('.')
            .next()
            .unwrap_or(without_generics);
        // The full type is kept when it has generics OR is nullable: `T?` and
        // `T` bind a type parameter differently, so the marker must survive.
        let receiver_type = match (full.contains('<'), nullable_wrapper.is_some()) {
            (false, false) => String::new(),
            (_, true) => format!("{full}?"),
            (true, false) => full.clone(),
        };
        return (base.to_owned(), receiver_type);
    }
    empty
}

/// The base receiver type name of the extension function/property whose body
/// encloses `position` (e.g. `"Flow"` for a position anywhere inside
/// `fun <T> Flow<T>.collect(...) { ... }`, including nested inside a lambda —
/// lambdas aren't `KIND_FUN_DECL`/`KIND_PROP_DECL`, so the ancestor walk this
/// delegates to skips past them to the enclosing declaration). `None` when
/// `position` isn't inside an extension function/property at all.
///
/// Local functions and properties are looked past (they do not rebind `this`);
/// a class or object body ends the search.
pub(crate) fn enclosing_extension_receiver_at(
    root: Node,
    bytes: &[u8],
    position: Range,
    uri: &Url,
) -> Option<ExtensionReceiver> {
    let start_point = tree_sitter::Point {
        row: position.start.line as usize,
        column: position.start.character as usize,
    };
    let node = crate::node_ext::descendant_for_point(root, bytes, start_point)?;
    let declaration = enclosing_extension_declaration(node)?;
    let (base, _) = extension_receiver_from_decl(declaration, bytes);
    if base.is_empty() {
        return None;
    }
    let receiver_node = declaration.first_child_of_kind(KIND_RECEIVER_TYPE)?;
    let type_parameters = visible_type_parameters(declaration, bytes);
    let scope = TypeScope {
        file: uri,
        type_parameters: &type_parameters,
    };
    Some(ExtensionReceiver {
        receiver: ResolvedType::from_syntax(receiver_node, bytes, &scope),
    })
}

/// The type parameters of `declaration` and of every declaration enclosing it
/// (`class Host<A> { fun A.read() }`).
fn visible_type_parameters(declaration: Node, bytes: &[u8]) -> Vec<String> {
    std::iter::successors(Some(declaration), |scope| scope.parent())
        .flat_map(|scope| scope.extract_type_params(bytes))
        .collect()
}

/// The extension function or property whose body encloses `node`. Local
/// functions and properties do not rebind `this`, so they are looked past; a
/// class or object body does, so it ends the search.
fn enclosing_extension_declaration(node: Node) -> Option<Node> {
    let mut current = node;
    loop {
        match current.kind() {
            KIND_FUN_DECL | KIND_PROP_DECL
                if current.first_child_of_kind(KIND_RECEIVER_TYPE).is_some() =>
            {
                return Some(current);
            }
            KIND_CLASS_BODY
            | KIND_CLASS_DECL
            | KIND_OBJECT_DECL
            | KIND_CTOR_DECL
            | KIND_METHOD_DECL
            | KIND_RECORD_DECL
            | KIND_INIT_DECL
            | KIND_PROTOCOL_FUNC_DECL
            | KIND_SOURCE_FILE => return None,
            _ if is_anonymous_object_body(current) => return None,
            _ => {}
        }
        current = current.parent()?;
    }
}

/// The body of an anonymous object. The grammar reads `object : Supertype { .. }`
/// as an `object_literal` called with a trailing lambda, so the body is a
/// `lambda_literal` attached to that call.
fn is_anonymous_object_body(node: Node) -> bool {
    if node.kind() != KIND_LAMBDA_LIT {
        return false;
    }
    let call = node
        .parent()
        .and_then(|annotated_lambda| annotated_lambda.parent())
        .and_then(|call_suffix| call_suffix.parent());
    call.is_some_and(|call| {
        call.kind() == KIND_CALL_EXPR
            && call
                .named_child(0)
                .is_some_and(|callee| callee.kind() == queries::KIND_OBJECT_LITERAL)
    })
}

/// The receiver of an extension function or property.
pub(crate) struct ExtensionReceiver {
    pub(crate) receiver: ResolvedType,
}

impl ExtensionReceiver {
    /// The receiver is one of the declaration's own type parameters
    /// (`fun <T> T.show()`): `this` has no members to look up.
    pub(crate) fn is_type_parameter(&self) -> bool {
        matches!(self.receiver.head(), TypeHead::TypeParameter(_))
    }

    /// The receiver type's own simple name: `"List"` for `List<Apple>?`.
    pub(crate) fn simple_name(&self) -> Option<&str> {
        match self.receiver.head() {
            TypeHead::TypeParameter(parameter) => Some(parameter.name()),
            _ => self.receiver.path().map(TypePath::leaf),
        }
    }
}

/// Find the declaration node at `range` in the tree and extract the text inside
/// its `function_value_parameters` or `formal_parameters` child (the content
/// between `(` and `)`). Returns empty string if not found.
///
/// Extract parameter text and `(required, total)` counts from the CST.
///
/// Walks the tree to find the params container node (`function_value_parameters`,
/// `formal_parameters`, or `primary_constructor`), extracts its inner text, and
/// counts `parameter` children — marking those followed by `=` as optional.
fn extract_params_and_counts(root: Node, bytes: &[u8], range: &Range) -> (String, (u8, u8)) {
    let start_point = tree_sitter::Point {
        row: range.start.line as usize,
        column: range.start.character as usize,
    };
    let Some(node) = crate::node_ext::descendant_for_point(root, bytes, start_point) else {
        return (String::new(), (0, 0));
    };
    let decl = find_ancestor_decl(node);
    match params_container_node(decl) {
        Some(container) => (
            extract_inner_text(&container, bytes),
            count_params_from_node(&container),
        ),
        None => (String::new(), (0, 0)),
    }
}

/// Locate the node that directly holds a declaration's parameter list.
///
/// Kotlin/Java wrap parameters in a dedicated child node
/// (`function_value_parameters` / `formal_parameters` / `primary_constructor`).
/// Swift's grammar has no such wrapper — `(`, `parameter`, `)` are direct
/// children of the declaration node itself (`function_declaration`,
/// `init_declaration`, `protocol_function_declaration`) — so fall back to
/// `decl` itself when it directly contains a `(` token.
fn params_container_node(decl: Node) -> Option<Node> {
    let mut cursor = decl.walk();
    if cursor.goto_first_child() {
        loop {
            let kind = cursor.node().kind();
            if kind == KIND_FUN_VALUE_PARAMS
                || kind == KIND_FORMAL_PARAMS
                || kind == KIND_PRIMARY_CTOR
            {
                return Some(cursor.node());
            }
            if !cursor.goto_next_sibling() {
                break;
            }
        }
    }
    let mut cursor = decl.walk();
    if cursor.goto_first_child() {
        loop {
            if cursor.node().kind() == KIND_LPAREN {
                return Some(decl);
            }
            if !cursor.goto_next_sibling() {
                break;
            }
        }
    }
    None
}

/// Returns `true` when the last value parameter of the function at `range` has a function
/// type, indicating the function supports trailing-lambda call syntax (`foo { }`).
fn last_value_param_is_function_type(root: Node, bytes: &[u8], range: &Range) -> bool {
    let start_point = tree_sitter::Point {
        row: range.start.line as usize,
        column: range.start.character as usize,
    };
    let Some(node) = crate::node_ext::descendant_for_point(root, bytes, start_point) else {
        return false;
    };
    let decl = find_ancestor_decl(node);
    let Some(params) = params_container_node(decl) else {
        return false;
    };
    let param_nodes = params.children_of_kind(KIND_PARAMETER);
    let Some(last_param) = param_nodes.last() else {
        return false;
    };
    contains_function_type(*last_param)
}

/// Returns `true` if `node` or any of its descendants has kind `function_type`.
fn contains_function_type(node: Node) -> bool {
    if node.kind() == KIND_FUNCTION_TYPE {
        return true;
    }
    let mut cursor = node.walk();
    if cursor.goto_first_child() {
        loop {
            if contains_function_type(cursor.node()) {
                return true;
            }
            if !cursor.goto_next_sibling() {
                break;
            }
        }
    }
    false
}

///
/// Handles annotated nodes like `@JvmOverloads constructor(...)` where the node does
/// not start directly with `(`. Uses depth-tracked matching to find the correct `)`.
fn extract_inner_text(node: &Node, bytes: &[u8]) -> String {
    let node_bytes = &bytes[node.start_byte()..node.end_byte()];
    let Some(open) = node_bytes.iter().position(|&b| b == b'(') else {
        return String::new();
    };
    // Find the matching ')' using depth tracking.
    let mut depth: i32 = 0;
    let mut close = None;
    for (i, &b) in node_bytes[open..].iter().enumerate() {
        match b {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    close = Some(open + i);
                    break;
                }
            }
            _ => {}
        }
    }
    let Some(close) = close else {
        return String::new();
    };
    if let Ok(s) = std::str::from_utf8(&node_bytes[open + 1..close]) {
        return s
            .lines()
            .map(|l| l.trim())
            .filter(|l| !l.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
    }
    String::new()
}

/// Count (required, total) params by examining tree children.
/// A `parameter` node followed by an `=` sibling is optional.
fn count_params_from_node(params_node: &Node) -> (u8, u8) {
    let mut total: u8 = 0;
    let mut optional: u8 = 0;
    let mut cursor = params_node.walk();
    if cursor.goto_first_child() {
        loop {
            let child = cursor.node();
            let ck = child.kind();
            if ck == KIND_PARAMETER || ck == KIND_FORMAL_PARAM || ck == KIND_CLASS_PARAM {
                total += 1;
                if param_has_default(&child) {
                    optional += 1;
                }
            }
            if !cursor.goto_next_sibling() {
                break;
            }
        }
    }
    (total.saturating_sub(optional), total)
}

/// Check whether a parameter node has a default value.
///
/// The grammar places `=` in two locations depending on parameter kind:
/// - `class_parameter`: `=` is a direct child of the parameter node
/// - `parameter` / `formal_parameter`: `=` is the next sibling at the container level
///
/// Both cases are handled by checking direct children first, then `next_sibling()`.
fn param_has_default(param: &Node) -> bool {
    // class_parameter: `=` is a child of the param node itself.
    let mut cursor = param.walk();
    if cursor.goto_first_child() {
        loop {
            if cursor.node().kind() == queries::KIND_EQ {
                return true;
            }
            if !cursor.goto_next_sibling() {
                break;
            }
        }
    }
    // parameter / formal_parameter: `=` follows as a sibling in the container.
    param
        .next_sibling()
        .is_some_and(|sibling| sibling.kind() == queries::KIND_EQ)
}

/// Walk up from a node to find the enclosing declaration (function/class/object).
fn find_ancestor_decl(mut node: Node) -> Node {
    loop {
        let kind = node.kind();
        if matches!(
            kind,
            KIND_FUN_DECL
                | KIND_PROP_DECL
                | KIND_CLASS_DECL
                | KIND_OBJECT_DECL
                | KIND_CTOR_DECL
                | KIND_METHOD_DECL
                | KIND_RECORD_DECL
                | KIND_INIT_DECL
                | KIND_PROTOCOL_FUNC_DECL
                | KIND_SOURCE_FILE
        ) {
            return node;
        }
        match node.parent() {
            Some(p) => node = p,
            None => return node,
        }
    }
}

pub(crate) fn extract_detail(lines: &[String], start_line: u32, end_line: u32) -> String {
    extract_detail_from_lines(lines, start_line, end_line)
}

/// Extract detail from a tree-sitter node by taking text up to (but not including)
/// the function/class body. Falls back to line-based extraction if no body child.
pub(crate) fn extract_detail_from_node(
    node: tree_sitter::Node<'_>,
    bytes: &[u8],
    lines: &[String],
) -> String {
    // Find the body child — `function_body` or `class_body` — and take text before it.
    let body_start = (0..node.child_count() as u32)
        .filter_map(|i| node.child(i))
        .find(|c| c.kind() == KIND_FUN_BODY || c.kind() == KIND_CLASS_BODY)
        .map(|body| body.start_byte());

    if let Some(body_byte) = body_start {
        let node_start = node.start_byte();
        if body_byte > node_start {
            let text = &bytes[node_start..body_byte];
            if let Ok(s) = std::str::from_utf8(text) {
                let detail = s
                    .lines()
                    .map(|l| l.trim())
                    .filter(|l| !l.is_empty())
                    .collect::<Vec<_>>()
                    .join(" ")
                    .trim_end()
                    .to_owned();
                if detail.chars().count() > MAX_DETAIL_CHARS {
                    let s: String = detail.chars().take(MAX_DETAIL_CHARS - 1).collect();
                    return format!("{}…", s);
                }
                return detail;
            }
        }
    }

    // Fallback for nodes without a body child (abstract funs, property declarations, etc.)
    let range = ts_to_lsp(node.range());
    extract_detail_from_lines(lines, range.start.line, range.end.line)
}

/// Line-based detail extraction (fallback when CST node is unavailable).
/// Uses depth-aware parsing to avoid truncating at `=` inside default parameter values.
fn extract_detail_from_lines(lines: &[String], start_line: u32, end_line: u32) -> String {
    let start = start_line as usize;
    let end = (end_line as usize + 1).min(lines.len());
    let mut collected = String::new();
    for line in &lines[start..end] {
        if !collected.is_empty() {
            collected.push(' ');
        }
        collected.push_str(line.trim_start());
        // Stop collecting when we hit body opener or expression-body `=` at depth 0.
        if find_brace_at_depth_zero(&collected).is_some()
            || find_body_equals_pos(&collected).is_some()
        {
            break;
        }
    }
    // Trim at body opener `{` or expression-body ` =` (both at paren depth 0).
    let trimmed = if let Some(pos) = find_brace_at_depth_zero(&collected) {
        collected[..pos].trim_end().to_owned()
    } else if let Some(pos) = find_body_equals_pos(&collected) {
        collected[..pos].trim_end().to_owned()
    } else {
        collected
    };
    // Strip trailing comma — a class_parameter node's line includes the `,`
    // separator but that comma is not part of the declaration signature.
    let trimmed = trimmed.trim_end_matches(',').trim_end().to_owned();
    // Cap at 120 chars.
    if trimmed.chars().count() > MAX_DETAIL_CHARS {
        let s: String = trimmed.chars().take(MAX_DETAIL_CHARS - 1).collect();
        format!("{}…", s)
    } else {
        trimmed
    }
}

/// Find `{` at paren/bracket depth 0 (body opener, not inside generics/params).
fn find_brace_at_depth_zero(s: &str) -> Option<usize> {
    let mut depth: i32 = 0;
    for (i, ch) in s.char_indices() {
        match ch {
            '(' | '<' | '[' => depth += 1,
            ')' | '>' | ']' if depth > 0 => depth -= 1,
            '{' if depth == 0 => return Some(i),
            _ => {}
        }
    }
    None
}

/// Find position of ` = ` that is at paren depth 0 (expression body assignment).
/// Ignores `=` inside parentheses (default parameter values).
fn find_body_equals_pos(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut depth: i32 = 0;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'(' | b'<' | b'[' => depth += 1,
            b')' | b'>' | b']' if depth > 0 => depth -= 1,
            b' ' if depth == 0
                && i + 2 < bytes.len()
                && bytes[i + 1] == b'='
                && bytes[i + 2] == b' ' =>
            {
                if i > 0 && (bytes[i - 1] == b'!' || bytes[i - 1] == b'<' || bytes[i - 1] == b'>') {
                    i += 1;
                    continue;
                }
                if i + 3 < bytes.len() && bytes[i + 3] == b'=' {
                    i += 1;
                    continue;
                }
                return Some(i);
            }
            _ => {}
        }
        i += 1;
    }
    None
}

// ─── package + import extraction ─────────────────────────────────────────────
//
// Uses a manual BFS rather than queries to avoid the pattern-overlap problem
// (plain-import query would also fire on star / alias imports).

const IMPORT_KW: &str = "import ";
const STATIC_KW: &str = "static ";
const IMPORT_ALIAS_KW: &str = " as ";

fn extract_package_and_imports(root: tree_sitter::Node, bytes: &[u8], data: &mut FileData) {
    // Only need the top of the file: package_header and import_list are always
    // direct children of source_file, so one pass over root's children suffices.
    let mut cur = root.walk();
    for node in root.children(&mut cur) {
        match node.kind() {
            KIND_PACKAGE_HEADER => {
                // (package_header "package" (identifier ...))
                if let Some(child) = node.first_child_of_kind(KIND_IDENTIFIER) {
                    data.package = child.utf8_text_owned(bytes);
                }
            }
            KIND_IMPORT_LIST => {
                for header in node.children_of_kind(KIND_IMPORT_HEADER) {
                    parse_import_header(&header, bytes, data);
                }
            }
            _ => {}
        }
    }
}

fn parse_import_header(header: &tree_sitter::Node, bytes: &[u8], data: &mut FileData) {
    if let Some(entry) = import_entry_from_header(*header, bytes) {
        data.imports.push(entry);
    }
}

/// Parse one Kotlin/Java `import_header` node into an [`ImportEntry`], pure
/// (no `FileData` side effect) so callers that need the node's own position
/// alongside the parsed entry — the unused-import diagnostic's declaration
/// site, in particular — can use it directly instead of duplicating this
/// node-shape walk.
pub(crate) fn import_entry_from_header(
    header: tree_sitter::Node,
    bytes: &[u8],
) -> Option<ImportEntry> {
    let mut path_text: Option<String> = None;
    let mut alias_text: Option<String> = None;
    let mut is_star = false;

    let mut cur = header.walk();
    for child in header.children(&mut cur) {
        match child.kind() {
            k if k == KIND_IDENTIFIER => {
                path_text = child.utf8_text_owned(bytes);
            }
            KIND_IMPORT_ALIAS => {
                // (import_alias "as" (type_identifier))
                alias_text = child
                    .first_child_of_kind(KIND_TYPE_IDENT)
                    .and_then(|c| c.utf8_text_owned(bytes));
            }
            KIND_WILDCARD_IMPORT => {
                is_star = true;
            }
            _ => {}
        }
    }

    let full_path = path_text?;
    let local_name = if is_star {
        "*".to_owned()
    } else {
        alias_text.unwrap_or_else(|| full_path.last_segment().to_owned())
    };
    Some(ImportEntry {
        full_path,
        local_name,
        is_star,
    })
}

/// Push a single import entry, computing `local_name` from alias or last path segment.
fn push_import(data: &mut FileData, full_path: String, alias: Option<String>, is_star: bool) {
    let local_name = if is_star {
        "*".to_owned()
    } else {
        alias.unwrap_or_else(|| full_path.last_segment().to_owned())
    };
    data.imports.push(ImportEntry {
        full_path,
        local_name,
        is_star,
    });
}

/// Lightweight import scanner for live (unsaved) buffer lines.
/// Handles: `import pkg.Name`, `import pkg.Name as Alias`, `import pkg.*`
/// Used by completion to read the current buffer state without a full re-parse.
pub(crate) fn parse_imports_from_lines(lines: &[String]) -> Vec<crate::types::ImportEntry> {
    let mut imports = Vec::new();
    for line in lines {
        let trimmed = line.trim_start();
        if !trimmed.starts_with(IMPORT_KW) {
            continue;
        }
        let rest_raw = trimmed[IMPORT_KW.len()..].trim();
        if rest_raw.is_empty() {
            continue;
        }
        // Strip inline comments (e.g. `import foo.Bar // generated`)
        let rest = if let Some(ci) = rest_raw.find("//") {
            rest_raw[..ci].trim_end()
        } else {
            rest_raw
        };
        if rest.is_empty() {
            continue;
        }
        // Trim optional trailing `;` (Java-style imports) and skip Java's `static` modifier.
        let rest = rest.trim_end_matches(';').trim_end();
        let rest = rest
            .strip_prefix(STATIC_KW)
            .map(str::trim_start)
            .unwrap_or(rest);
        let is_star = rest.ends_with(".*");
        let (path_part, alias) = if let Some(idx) = rest.find(IMPORT_ALIAS_KW) {
            (
                &rest[..idx],
                Some(rest[idx + IMPORT_ALIAS_KW.len()..].trim().to_owned()),
            )
        } else {
            (rest, None)
        };
        let full_path = if is_star {
            path_part.strip_suffix(".*").unwrap_or(path_part).to_owned()
        } else {
            path_part.to_owned()
        };
        let local_name = if is_star {
            "*".to_owned()
        } else {
            alias.unwrap_or_else(|| {
                full_path
                    .rsplit('.')
                    .next()
                    .unwrap_or(&full_path)
                    .to_owned()
            })
        };
        imports.push(crate::types::ImportEntry {
            full_path,
            local_name,
            is_star,
        });
    }
    imports
}

// ─── Swift import extraction ─────────────────────────────────────────────────

/// Extract the import path text from an `import_declaration` node, if present.
fn swift_import_path<'a>(node: tree_sitter::Node<'a>, bytes: &'a [u8]) -> Option<&'a str> {
    node.first_child_of_kind(KIND_IDENTIFIER)
        .and_then(|c| c.utf8_text(bytes).ok())
}

fn extract_swift_imports(root: tree_sitter::Node, bytes: &[u8], data: &mut FileData) {
    let mut cur = root.walk();
    for node in root.children(&mut cur) {
        if node.kind() == KIND_IMPORT_DECL {
            if let Some(txt) = swift_import_path(node, bytes) {
                push_import(data, txt.to_owned(), None, false);
            }
        }
    }
}

// ─── visibility detection ────────────────────────────────────────────────────

/// Detect the Kotlin/Java visibility modifier on `line_no` by scanning that
/// source line for modifier keywords.
///
/// Strategy: take the content *before* the symbol name (the modifiers region)
/// and check for visibility keywords.  Works for the common patterns:
///
/// ```kotlin
/// private fun foo()          → Private
/// protected val bar: T       → Protected
/// internal class Baz         → Internal
/// fun visible()              → Public (default)
/// override fun also()        → Public (no explicit visibility = public)
/// ```
///
/// Multi-line modifier blocks (rare) are NOT handled; they default to Public.
const KOTLIN_JAVA_VIS_MODIFIERS: &[(&str, Visibility)] = &[
    ("private", Visibility::Private),
    ("protected", Visibility::Protected),
    ("internal", Visibility::Internal),
];

const SWIFT_VIS_MODIFIERS: &[(&str, Visibility)] = &[
    ("private", Visibility::Private),
    ("fileprivate", Visibility::Private),
    ("public", Visibility::Public),
    ("open", Visibility::Public),
];

pub(crate) fn visibility_at_line(lines: &[String], line_no: usize) -> Visibility {
    visibility_at_line_with(
        lines,
        line_no,
        Visibility::Public,
        KOTLIN_JAVA_VIS_MODIFIERS,
    )
}

/// Detect an `@Deprecated` annotation on the declaration at `line_no`.
///
/// Handles both same-line (`@Deprecated fun foo()`) and the common stacked form
/// where the annotation sits on its own line(s) above the declaration:
///
/// ```kotlin
/// @Deprecated("Use bar instead")
/// @JvmStatic
/// fun foo()
/// ```
///
/// Scans upward over contiguous annotation/comment/blank lines; stops at the
/// first real code line. Matches `@Deprecated`, `@Deprecated(...)`, and
/// package-qualified forms like `@kotlin.Deprecated` / `@java.lang.Deprecated`.
pub(crate) fn deprecated_at_line(lines: &[String], line_no: usize) -> bool {
    if lines.get(line_no).is_some_and(|l| line_has_deprecated(l)) {
        return true;
    }
    let mut i = line_no;
    while i > 0 {
        i -= 1;
        let trimmed = lines[i].trim();
        if trimmed.is_empty()
            || trimmed.starts_with("//")
            || trimmed.starts_with('*')
            || trimmed.starts_with("/*")
        {
            continue; // skip blank / comment lines between annotation and decl
        }
        if trimmed.starts_with('@') {
            // A line that is itself a declaration (annotation + declaration on one
            // line, e.g. `@Deprecated fun old() {}`) belongs to a *previous*
            // symbol — its annotation is not ours. Stop the upward scan so we
            // don't attribute it to the current declaration.
            if line_is_declaration(trimmed) {
                break;
            }
            if line_has_deprecated(trimmed) {
                return true;
            }
            continue; // annotation-only line — keep scanning up
        }
        break; // first real code line above → stop
    }
    false
}

fn line_has_deprecated(line: &str) -> bool {
    let Some(at) = line.find('@') else {
        return false;
    };
    contains_word(&line[at + 1..], "Deprecated")
}

/// Whether a trimmed line is itself a full declaration rather than a bare
/// annotation. Used to stop the upward `@Deprecated` scan at a previous
/// single-line annotated declaration. A bare annotation (`@Foo`, `@Foo("x")`)
/// has no declaration keyword and does not end in a body/terminator.
fn line_is_declaration(trimmed: &str) -> bool {
    const DECL_KEYWORDS: &[&str] = &[
        "fun",
        "val",
        "var",
        "class",
        "object",
        "interface",
        "enum",
        "typealias",
        "constructor",
    ];
    DECL_KEYWORDS.iter().any(|kw| contains_word(trimmed, kw))
        || trimmed.ends_with('{')
        || trimmed.ends_with('}')
        || trimmed.ends_with(';')
}

/// Swift visibility detection.
///
/// Swift modifiers: `private`, `fileprivate`, `internal`, `public`, `open`.
/// Default is `internal` (unlike Kotlin which defaults to `public`).
pub(crate) fn swift_visibility_at_line(lines: &[String], line_no: usize) -> Visibility {
    visibility_at_line_with(lines, line_no, Visibility::Internal, SWIFT_VIS_MODIFIERS)
}

fn visibility_at_line_with(
    lines: &[String],
    line_no: usize,
    default: Visibility,
    modifiers: &[(&str, Visibility)],
) -> Visibility {
    let Some(decl) = lines.get(line_no) else {
        return default;
    };
    let prefix = decl.decl_prefix();
    for &(kw, vis) in modifiers {
        if contains_word(prefix, kw) {
            return vis;
        }
    }
    default
}

fn contains_word(text: &str, word: &str) -> bool {
    let mut start = 0;
    while let Some(pos) = text[start..].find(word) {
        let abs = start + pos;
        let before_ok = abs == 0
            || !text.as_bytes()[abs - 1].is_ascii_alphanumeric()
                && text.as_bytes()[abs - 1] != b'_';
        let after_ok = abs + word.len() >= text.len()
            || !text.as_bytes()[abs + word.len()].is_ascii_alphanumeric()
                && text.as_bytes()[abs + word.len()] != b'_';
        if before_ok && after_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

// ─── declared_names extraction ───────────────────────────────────────────────

/// Scan source lines for `ident:` patterns (constructor params, properties, locals).
/// Called once at parse time; result cached in FileData so completion never re-scans.
pub(crate) fn extract_declared_names(lines: &[String]) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for line in lines {
        let t = line.trim_start();
        if t.starts_with("//") || t.starts_with('*') || t.starts_with("/*") {
            continue;
        }
        let mut rest = t;
        while let Some(ci) = rest.find(':') {
            let before = &rest[..ci];
            // Extract the trailing identifier from `before` — handles both
            // `val foo:` (whitespace-separated) and `fun bar(foo:` (paren-separated).
            let word: String = before
                .chars()
                .rev()
                .take_while(|&c| c.is_alphanumeric() || c == '_')
                .collect::<String>()
                .chars()
                .rev()
                .collect();
            if word.len() > 1 && word.starts_with_lowercase() && seen.insert(word.clone()) {
                names.push(word);
            }
            rest = &rest[ci + 1..];
        }
    }
    names
}

// ─── supertype CST extraction ────────────────────────────────────────────────

// ─── RHS type CST extraction helpers ────────────────────────────────────────

/// Return the first named node that follows the `=` token in a `property_declaration`.
fn find_rhs_node(prop: Node) -> Option<Node> {
    let mut saw_eq = false;
    let mut cur = prop.walk();
    for child in prop.children(&mut cur) {
        if saw_eq && child.is_named() {
            return Some(child);
        }
        if !child.is_named() && child.kind() == KIND_EQ {
            saw_eq = true;
        }
    }
    None
}

/// For a `call_expression` with a `navigation_expression` callee, return
/// `(receiver_name, method_name)`.  Returns `None` for chained / `this` / `super`
/// receivers and for uppercase method names (those are constructor-like, not methods).
fn call_expr_receiver_method(call: Node, bytes: &[u8]) -> Option<(String, String)> {
    let callee = call.child(0)?;
    if callee.kind() != KIND_NAV_EXPR {
        return None;
    }

    // navigation_expression named children: receiver_expr, navigation_suffix(es)
    let named_count = callee.named_child_count();
    if named_count < 2 {
        return None;
    }
    let receiver_node = callee.named_child(0)?;
    let suffix_node = callee.named_child(named_count as u32 - 1)?;

    // Reject multi-level chaining (e.g. `a.b.method()`)
    if receiver_node.kind() == KIND_NAV_EXPR {
        return None;
    }

    let recv = receiver_node.utf8_text_owned(bytes)?;
    let method = suffix_node
        .first_child_of_kind(KIND_SIMPLE_IDENT)
        .and_then(|n| n.utf8_text_owned(bytes))?;

    if recv == "this" || recv == "super" {
        return None;
    }
    if !method.starts_with_lowercase() {
        return None;
    }
    Some((recv, method))
}

/// For a `navigation_expression` (plain field access, no call), return
/// `(receiver_name, field_name)`.  Returns `None` for chained access
/// (`a.b.c`), `this`/`super` receivers, and non-identifier fields.
fn nav_expr_receiver_field(nav: Node, bytes: &[u8]) -> Option<(String, String)> {
    let named_count = nav.named_child_count();
    if named_count < 2 {
        return None;
    }
    let receiver_node = nav.named_child(0)?;
    let suffix_node = nav.named_child(named_count as u32 - 1)?;
    // Reject multi-level chaining (e.g. `a.b.field`)
    if receiver_node.kind() == KIND_NAV_EXPR {
        return None;
    }
    let recv = receiver_node.utf8_text_owned(bytes)?;
    let field = suffix_node
        .first_child_of_kind(KIND_SIMPLE_IDENT)
        .and_then(|n| n.utf8_text_owned(bytes))?;
    if recv == "this" || recv == "super" {
        return None;
    }
    Some((recv, field))
}
/// - DI/factory generic call with explicit type arguments (`inject<T>()`, `create<T>()`, etc.) → first type argument
/// - Constructor call (`SomeType(args)`) → callee name
fn call_expr_direct_type(call: Node, bytes: &[u8]) -> Option<String> {
    let callee = call.child(0)?;
    if callee.kind() != KIND_SIMPLE_IDENT {
        return None;
    }
    let name = callee.utf8_text_owned(bytes)?;

    // DI/factory generic call with explicit type arguments (`inject<T>()`, `create<T>()`, etc.) → first type argument
    const GENERIC_FACTORY: &[&str] = &["inject", "get", "viewModel", "activityViewModel", "create"];
    if GENERIC_FACTORY.contains(&name.as_str()) {
        if let Some(ty) = extract_type_arg_from_call_suffix(call, bytes) {
            return Some(ty);
        }
    }

    // Constructor call: callee starts uppercase. Keep explicit type
    // arguments (`MutableSharedFlow<Unit>()`) -- without them, a generic
    // extension called on the property later (`.asSharedFlow()`) has no
    // concrete type to substitute into its return type and comes back with
    // the declared type parameter still literal (`SharedFlow<T>`).
    if name.starts_with_uppercase() {
        if let Some(args) = call.call_site_type_arg_strings(bytes) {
            return Some(format!("{name}<{}>", args.join(", ")));
        }
        return Some(name);
    }
    None
}

/// Extract the first type argument from `call_expression > call_suffix > type_arguments`.
fn extract_type_arg_from_call_suffix(call: Node, bytes: &[u8]) -> Option<String> {
    let call_suffix = call.first_child_of_kind(KIND_CALL_SUFFIX)?;
    // type_arg_strings looks for KIND_TYPE_ARGS as a direct child of call_suffix
    let args = call_suffix.type_arg_strings(bytes);
    let first = args.into_iter().next()?;
    // Strip nullability marker and whitespace
    let clean = first.trim().strip_nullable();
    if clean.is_empty() || !clean.starts_with_uppercase() {
        return None;
    }
    // Take only the base name (no generic parameters inside the type arg itself)
    Some(clean.ident_prefix())
}

/// If the first value argument of `call` is a class literal (`X::class` or
/// `X::class.java`), return the type name `X`.
///
/// Handles Retrofit-style `create(DashboardApi::class.java)` where the callee
/// is a library method that is not indexed, so the two-step receiver→method
/// lookup cannot resolve the return type.
fn extract_class_literal_arg_type(call: Node, bytes: &[u8]) -> Option<String> {
    let call_suffix = call.first_child_of_kind(KIND_CALL_SUFFIX)?;
    let value_args = call_suffix.first_child_of_kind(KIND_VALUE_ARGS)?;
    let first_arg = value_args.first_child_of_kind(KIND_VALUE_ARG)?;
    let arg_expr = first_arg.named_child(0)?;

    // Argument may be: `callable_reference` (X::class) or
    // `navigation_expression` (X::class.java)
    let callable_ref = if arg_expr.kind() == KIND_CALLABLE_REF {
        arg_expr
    } else if arg_expr.kind() == KIND_NAV_EXPR {
        // X::class.java — first named child should be the callable_reference
        let inner = arg_expr.named_child(0)?;
        if inner.kind() != KIND_CALLABLE_REF {
            return None;
        }
        inner
    } else {
        return None;
    };

    // callable_reference children: type_identifier "::" "class"
    let type_node = callable_ref.named_child(0)?;
    if type_node.kind() != KIND_TYPE_IDENT {
        return None;
    }
    let name = type_node.utf8_text_owned(bytes)?;
    if name.starts_with_uppercase() {
        Some(name)
    } else {
        None
    }
}

/// If `delegate` is `by lazy { SingleConstructorCall() }`, return the constructor
/// name.  Only handles single-statement lambdas to avoid false positives.
fn extract_lazy_type(delegate: Node, bytes: &[u8]) -> Option<String> {
    let call = delegate.first_child_of_kind(KIND_CALL_EXPR)?;
    let callee = call.child(0)?;
    if callee.kind() != KIND_SIMPLE_IDENT {
        return None;
    }
    if callee.utf8_text_owned(bytes)?.as_str() != "lazy" {
        return None;
    }

    let call_suffix = call.first_child_of_kind(KIND_CALL_SUFFIX)?;
    let lambda_lit = find_lambda_literal(call_suffix)?;
    let statements = lambda_lit.first_child_of_kind(KIND_STATEMENTS)?;

    // Only handle the single-statement form to avoid false positives.
    if statements.named_child_count() != 1 {
        return None;
    }

    let expr = statements.named_child(0)?;
    if expr.kind() == KIND_CALL_EXPR {
        if let Some(inner_callee) = expr.child(0) {
            if inner_callee.kind() == KIND_SIMPLE_IDENT {
                if let Some(n) = inner_callee.utf8_text_owned(bytes) {
                    if n.starts_with_uppercase() {
                        return Some(n);
                    }
                }
            }
        }
    }
    None
}

/// Depth-first search for the first `lambda_literal` descendant.
fn find_lambda_literal(start: Node) -> Option<Node> {
    if start.kind() == KIND_LAMBDA_LIT {
        return Some(start);
    }
    let mut cur = start.walk();
    for child in start.children(&mut cur) {
        if let Some(lit) = find_lambda_literal(child) {
            return Some(lit);
        }
    }
    None
}

// ─── FileData methods ────────────────────────────────────────────────────────

impl crate::types::FileData {
    fn extract_package_and_imports(&mut self, root: tree_sitter::Node, bytes: &[u8]) {
        extract_package_and_imports(root, bytes, self)
    }
    fn extract_secondary_constructors(&mut self, root: tree_sitter::Node, bytes: &[u8]) {
        extract_secondary_constructors(root, bytes, self)
    }
    fn extract_swift_imports(&mut self, root: tree_sitter::Node, bytes: &[u8]) {
        extract_swift_imports(root, bytes, self)
    }

    fn extract_supers_kotlin(&mut self, root: Node, bytes: &[u8]) {
        let mut stack = vec![root];
        while let Some(node) = stack.pop() {
            if node.kind() == KIND_CLASS_DECL || node.kind() == KIND_OBJECT_DECL {
                let name_line = node.name_line();
                for child in node.children_of_kind(KIND_DELEGATION_SPEC) {
                    if let Some((name, type_args)) = child.super_from_delegation(bytes) {
                        self.supers.push((name_line, name, type_args));
                    }
                }
            }
            let mut cur = node.walk();
            for child in node.children(&mut cur) {
                stack.push(child);
            }
        }
    }

    fn extract_supers_java(&mut self, node: &Node, bytes: &[u8]) {
        let kind = node.kind();
        if kind == KIND_CLASS_DECL || kind == KIND_RECORD_DECL || kind == KIND_ENUM_DECL {
            let name_line = node.name_line();
            let mut cur = node.walk();
            for child in node.children(&mut cur) {
                if child.kind() == KIND_SUPERCLASS {
                    if let Some(name) = child.java_first_type_name(bytes) {
                        self.supers
                            .push((name_line, name, child.type_arg_strings(bytes)));
                    }
                } else if child.kind() == KIND_SUPER_INTERFACES {
                    for (name, type_args) in child.java_type_list(bytes) {
                        self.supers.push((name_line, name, type_args));
                    }
                }
            }
        } else if kind == KIND_INTERFACE_DECL {
            let name_line = node.name_line();
            if let Some(ext) = node.first_child_of_kind(KIND_EXTENDS_INTERFACES) {
                for (name, type_args) in ext.java_type_list(bytes) {
                    self.supers.push((name_line, name, type_args));
                }
            }
        }
    }

    fn extract_supers_swift(&mut self, root: Node, bytes: &[u8]) {
        let mut stack = vec![root];
        while let Some(node) = stack.pop() {
            if node.kind() == KIND_CLASS_DECL || node.kind() == KIND_PROTOCOL_DECL {
                let name_line = node.name_line();
                let mut specs = node.children_of_kind(KIND_INHERITANCE_SPEC);
                if specs.is_empty() {
                    if let Some(clause) = node.first_child_of_kind(KIND_INHERITANCE_SPECS) {
                        specs = clause.children_of_kind(KIND_INHERITANCE_SPEC);
                    }
                }
                for spec in specs {
                    if let Some(ut) = spec.first_child_of_kind(KIND_USER_TYPE) {
                        if let Some(name) = ut.user_type_name(bytes) {
                            self.supers
                                .push((name_line, name, ut.type_arg_strings(bytes)));
                        }
                        continue;
                    }
                    if let Some(type_identifier) = spec.first_child_of_kind(KIND_TYPE_IDENT) {
                        if let Some(name) = type_identifier.utf8_text_owned(bytes) {
                            self.supers.push((name_line, name, Vec::new()));
                        }
                    }
                }
            }
            let mut cur = node.walk();
            for child in node.children(&mut cur) {
                stack.push(child);
            }
        }
    }

    /// Walk all Kotlin `property_declaration` nodes and populate `rhs_types`,
    /// `method_call_rhs`, and `type_annotations` for property declarations.
    ///
    /// For **unannotated** properties (no explicit `: Type`), extracts:
    /// 1. DI generic call: `inject<T>()`, `viewModel<T>()` etc. → type arg `T`
    /// 2. Constructor call: `SomeType(args)` → `SomeType`
    /// 3. `by lazy { SomeType() }` (single-statement lambda) → `SomeType`
    /// 4. Method call: `receiver.method(args)` → stored in `method_call_rhs` for
    ///    two-step inference (resolve receiver type, then look up method return type)
    ///
    /// For **annotated** properties (`val x: Type`), extracts the full declared type
    /// (including generics and nullability) into `type_annotations`, which takes
    /// priority over line-scan inference for indexed files.
    fn extract_rhs_types_kotlin(&mut self, root: Node, bytes: &[u8]) {
        let mut stack = vec![root];
        while let Some(node) = stack.pop() {
            if node.kind() == KIND_CLASS_PARAM {
                // A primary-constructor `val`/`var` param is a real field, same as a
                // `property_declaration` — record it into `type_annotations` too, on
                // its own line, so `find_field_type_in_class` can prefer the field
                // declared on the specific class location it was asked about over an
                // unrelated same-named field on some other class earlier in the file
                // (data classes are typically one-liners, so a plain first-match scan
                // over the whole file picks whichever sibling happens to come first —
                // see `infer::infer_field_type_raw`'s `near_line` parameter).
                if node
                    .first_child_of_kind(KIND_BINDING_PATTERN_KIND)
                    .is_some()
                {
                    if let Some(name) = node
                        .first_child_of_kind(KIND_SIMPLE_IDENT)
                        .and_then(|identifier| identifier.utf8_text_owned(bytes))
                    {
                        let type_node = node
                            .first_child_of_kind(KIND_USER_TYPE)
                            .or_else(|| node.first_child_of_kind(KIND_NULLABLE_TYPE));
                        if let Some(type_node) = type_node {
                            if let Some(type_text) = type_node.utf8_text_owned(bytes) {
                                let line = node.start_position().row as u32;
                                self.type_annotations.push((line, name, type_text));
                            }
                        }
                    }
                }
            }
            if node.kind() == KIND_PROP_DECL {
                if let Some(var_decl) = node.first_child_of_kind(KIND_VAR_DECL) {
                    if var_decl.named_child_count() == 1 {
                        // Unannotated property: infer type from RHS expression.
                        if let Some(name) = var_decl
                            .first_child_of_kind(KIND_SIMPLE_IDENT)
                            .and_then(|n| n.utf8_text_owned(bytes))
                        {
                            let line = var_decl.start_position().row as u32;
                            if let Some(delegate) = node.first_child_of_kind(KIND_PROP_DELEGATE) {
                                if let Some(ty) = extract_lazy_type(delegate, bytes) {
                                    self.rhs_types.push((line, name, ty));
                                }
                            } else if let Some(rhs) = find_rhs_node(node) {
                                if rhs.kind() == KIND_CALL_EXPR {
                                    if let Some((recv, method)) =
                                        call_expr_receiver_method(rhs, bytes)
                                    {
                                        // If the single argument is a class literal (X::class or
                                        // X::class.java), extract the type directly — the callee
                                        // (e.g. Retrofit.create) may not be indexed.
                                        if let Some(ty) = extract_class_literal_arg_type(rhs, bytes)
                                        {
                                            self.rhs_types.push((line, name, ty));
                                        } else {
                                            self.method_call_rhs.push((line, name, recv, method));
                                        }
                                    } else if let Some(ty) = call_expr_direct_type(rhs, bytes) {
                                        self.rhs_types.push((line, name, ty));
                                    }
                                } else if rhs.kind() == KIND_NAV_EXPR {
                                    if let Some((recv, field)) = nav_expr_receiver_field(rhs, bytes)
                                    {
                                        self.field_access_rhs.push((line, name, recv, field));
                                    }
                                }
                            }
                        }
                    } else {
                        // Annotated property: `val x: Type` or `val x: Type? = ...`
                        // The second named child is the type node (user_type or nullable_type).
                        if let Some(name) = var_decl
                            .first_child_of_kind(KIND_SIMPLE_IDENT)
                            .and_then(|n| n.utf8_text_owned(bytes))
                        {
                            if let Some(type_node) = var_decl.named_child(1) {
                                let kind = type_node.kind();
                                if kind == KIND_USER_TYPE || kind == KIND_NULLABLE_TYPE {
                                    if let Some(ty) = type_node.utf8_text_owned(bytes) {
                                        let line = var_decl.start_position().row as u32;
                                        self.type_annotations.push((line, name, ty));
                                    }
                                }
                            }
                        }
                    }
                }
            }
            let mut cur = node.walk();
            for child in node.children(&mut cur) {
                stack.push(child);
            }
        }
    }

    fn extract_java(&mut self, node: &Node, bytes: &[u8]) {
        match node.kind() {
            KIND_PACKAGE_DECL => {
                let mut cur = node.walk();
                for child in node.children(&mut cur) {
                    if matches!(child.kind(), k if k == KIND_SCOPED_IDENT || k == KIND_IDENTIFIER) {
                        if let Ok(txt) = child.utf8_text(bytes) {
                            self.package = Some(txt.to_owned());
                        }
                        break;
                    }
                }
            }
            KIND_CLASS_DECL => self.push_named(node, bytes, SymbolKind::CLASS),
            KIND_RECORD_DECL => self.push_named(node, bytes, SymbolKind::STRUCT),
            KIND_INTERFACE_DECL => self.push_named(node, bytes, SymbolKind::INTERFACE),
            KIND_ANNOTATION_TYPE_DECL => self.push_named(node, bytes, SymbolKind::INTERFACE),
            KIND_ENUM_DECL => self.push_named(node, bytes, SymbolKind::ENUM),
            KIND_METHOD_DECL => self.push_named(node, bytes, SymbolKind::METHOD),
            KIND_CTOR_DECL => self.push_named(node, bytes, SymbolKind::CONSTRUCTOR),
            KIND_ENUM_CONSTANT => self.push_named(node, bytes, SymbolKind::ENUM_MEMBER),
            KIND_FIELD_DECL => self.push_field_declaration(node, bytes),
            KIND_IMPORT_DECL => self.push_java_import(node, bytes),
            _ => {}
        }
    }

    fn push_named(&mut self, node: &Node, bytes: &[u8], kind: SymbolKind) {
        if let Some((name, sel)) = first_identifier(node, bytes) {
            let visibility = visibility_at_line(&self.lines, node.range().start_point.row);
            let range = ts_to_lsp(node.range());
            let detail = extract_detail_from_node(*node, bytes, &self.lines);
            let type_params = node.extract_type_params(bytes);
            // Java extension methods (static methods in a class annotated with @JvmName etc.)
            // are not real Kotlin extensions; leave extension_receiver empty for Java.
            let (params, param_counts) =
                if matches!(kind, SymbolKind::METHOD | SymbolKind::CONSTRUCTOR) {
                    java_params_and_counts(node, bytes)
                } else {
                    (String::new(), (0, 0))
                };
            let deprecated = deprecated_at_line(&self.lines, range.start.line as usize);
            self.symbols.push(SymbolEntry {
                name,
                kind,
                visibility,
                range,
                selection_range: sel,
                detail,
                container: None,
                params,
                param_counts,
                cold: pack_cold_fields(type_params, String::new(), String::new(), String::new()),
                trailing_lambda: false,
                deprecated,
            });
        }
    }

    fn push_field_declaration(&mut self, node: &Node, bytes: &[u8]) {
        let kind = if node
            .first_child_of_kind(KIND_MODIFIERS)
            .is_some_and(|mods| {
                let found_kinds: Vec<&str> = (0..mods.child_count() as u32)
                    .filter_map(|i| mods.child(i))
                    .map(|c| c.kind())
                    .collect();
                [KIND_MOD_STATIC, KIND_MOD_FINAL]
                    .iter()
                    .all(|&req| found_kinds.contains(&req))
            }) {
            SymbolKind::CONSTANT
        } else {
            SymbolKind::FIELD
        };
        let nr = ts_to_lsp(node.range());
        let vis = visibility_at_line(&self.lines, node.range().start_point.row);
        let dep = deprecated_at_line(&self.lines, node.range().start_point.row);
        let detail = extract_detail_from_node(*node, bytes, &self.lines);
        for child in node.children_of_kind(KIND_VAR_DECLARATOR) {
            if let Some((name, sel)) = first_identifier(&child, bytes) {
                self.symbols.push(SymbolEntry {
                    name,
                    kind,
                    visibility: vis,
                    range: nr,
                    selection_range: sel,
                    detail: detail.clone(),
                    container: None,
                    params: String::new(),
                    param_counts: (0, 0),
                    cold: None,
                    trailing_lambda: false,
                    deprecated: dep,
                });
            }
        }
    }

    fn push_java_import(&mut self, node: &Node, bytes: &[u8]) {
        let mut cur = node.walk();
        for child in node.children(&mut cur) {
            if matches!(child.kind(), KIND_SCOPED_IDENT | KIND_IDENTIFIER) {
                if let Ok(txt) = child.utf8_text(bytes) {
                    push_import(self, txt.to_owned(), None, false);
                }
                return;
            }
        }
    }
}

// ─── Java extraction helpers ──────────────────────────────────────────────────

/// Extract `(params_text, (required, total))` from the `formal_parameters` child
/// of a Java method or constructor declaration node.
fn java_params_and_counts(node: &Node, bytes: &[u8]) -> (String, (u8, u8)) {
    if let Some(child) = node.first_child_of_kind(KIND_FORMAL_PARAMS) {
        let text = extract_inner_text(&child, bytes);
        let counts = count_params_from_node(&child);
        return (text, counts);
    }
    (String::new(), (0, 0))
}

#[cfg(test)]
#[path = "parser_tests.rs"]
mod tests;
