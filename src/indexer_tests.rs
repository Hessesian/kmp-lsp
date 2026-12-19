// Tests for src/indexer.rs

use super::*;

fn uri(path: &str) -> Url {
    Url::parse(&format!("file:///test{path}")).unwrap()
}

fn indexed(path: &str, src: &str) -> (Url, Indexer) {
    let u = uri(path);
    let idx = Indexer::new();
    idx.index_content(&u, src);
    (u, idx)
}

#[test]
fn symbol_found_after_indexing() {
    let (u, idx) = indexed("/t.kt", "class MyViewModel");
    assert!(!idx.find_definition("MyViewModel", &u).is_empty());
}

/// 2026-09-22b fix round: `for_each_indexed_workspace_file` must skip
/// `jar_files` entirely (unlike `for_each_indexed_file`) — a JAR-sourced
/// symbol can never be a hop-1 rg-discovered candidate, so visiting it in a
/// scan that only cares about workspace files is pure wasted cost, and on a
/// JAR-heavy project that map can be very large.
#[test]
fn for_each_indexed_workspace_file_excludes_jar_files() {
    let (u, idx) = indexed("/t.kt", "class Foo");
    idx.jar_files.insert(
        "jar:file:///fake.jar!/Bar.class".to_string(),
        Arc::new(FileData::default()),
    );

    let mut workspace_only: Vec<String> = Vec::new();
    idx.for_each_indexed_workspace_file(|found_uri, _| {
        workspace_only.push(found_uri.to_string());
        true
    });
    assert_eq!(
        workspace_only,
        vec![u.as_str().to_string()],
        "jar_files must not be visited by for_each_indexed_workspace_file"
    );

    let mut both: Vec<String> = Vec::new();
    idx.for_each_indexed_file(|found_uri, _| {
        both.push(found_uri.to_string());
        true
    });
    assert_eq!(
        both.len(),
        2,
        "for_each_indexed_file (unchanged) still visits both files and jar_files"
    );
}

#[test]
fn data_class_single_definition() {
    let (u, idx) = indexed("/t.kt", "data class Foo(val x: Int)");
    assert_eq!(idx.find_definition("Foo", &u).len(), 1);
}

#[test]
fn stale_removed_on_reindex() {
    let u = uri("/t.kt");
    let idx = Indexer::new();
    idx.index_content(&u, "class OldName");
    idx.index_content(&u, "class NewName");
    assert!(
        idx.find_definition("OldName", &u).is_empty(),
        "stale entry not removed"
    );
    assert!(!idx.find_definition("NewName", &u).is_empty());
}

#[test]
fn qualified_index_populated() {
    let (_, idx) = indexed("/t.kt", "package com.example\nclass Foo");
    assert!(idx.qualified.contains_key("com.example.Foo"));
}

#[test]
fn qualified_removed_on_reindex() {
    let u = uri("/t.kt");
    let idx = Indexer::new();
    idx.index_content(&u, "package com.example\nclass OldName");
    idx.index_content(&u, "package com.example\nclass NewName");
    assert!(
        !idx.qualified.contains_key("com.example.OldName"),
        "stale qualified entry"
    );
    assert!(idx.qualified.contains_key("com.example.NewName"));
}

#[test]
fn packages_map_populated() {
    let (u, idx) = indexed("/t.kt", "package com.example\nclass Foo");
    let file_ids = idx.packages.get("com.example").unwrap();
    assert!(file_ids.contains(&idx.file_table.intern(&u)));
}

// ── parse_count: verify deduplication ───────────────────────────────────

#[test]
fn index_same_content_parses_only_once() {
    let u = uri("/Dedup.kt");
    let idx = Indexer::new();
    let src = "package com.test\nclass Dedup";

    // Call index_content 50 times with identical content.
    for _ in 0..50 {
        idx.index_content(&u, src);
    }
    assert_eq!(
        idx.parse_count.load(std::sync::atomic::Ordering::Relaxed),
        1,
        "identical content should only trigger one tree-sitter parse"
    );
}

#[test]
fn index_changed_content_reparses() {
    let u = uri("/Changed.kt");
    let idx = Indexer::new();

    idx.index_content(&u, "class A");
    idx.index_content(&u, "class A"); // same — skipped
    idx.index_content(&u, "class B"); // different — must reparse
    idx.index_content(&u, "class B"); // same again — skipped

    assert_eq!(
        idx.parse_count.load(std::sync::atomic::Ordering::Relaxed),
        2,
        "should parse exactly twice: once for 'class A', once for 'class B'"
    );
}

// ── completions ──────────────────────────────────────────────────────────

#[test]
fn dot_completion_triggers_on_dot() {
    let vm_uri = uri("/ViewModel.kt");
    let repo_uri = uri("/Repository.kt");
    let idx = Indexer::new();
    idx.index_content(&repo_uri,
        "package com.pkg\nclass Repository {\n  fun findById(id: Int) {}\n  fun save(obj: Any) {}\n}");
    idx.index_content(&vm_uri,
        "package com.pkg\nclass ViewModel(\n  private val repo: Repository\n) {\n  fun load() { return repo. }\n}");

    // Position after the dot on line 4
    let line = "  fun load() { return repo. }";
    let dot_col = (line.find("repo.").unwrap() + "repo.".len()) as u32;
    let (items, _) = crate::features::completion::run_completions(
        &idx,
        &vm_uri,
        Position::new(4, dot_col),
        true,
    );
    let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
    assert!(
        labels.contains(&"findById"),
        "findById missing; got: {labels:?}"
    );
    assert!(labels.contains(&"save"), "save missing; got: {labels:?}");
}

#[test]
fn dot_completion_with_prefix() {
    let vm_uri = uri("/ViewModel2.kt");
    let repo_uri = uri("/Repo2.kt");
    let idx = Indexer::new();
    idx.index_content(
        &repo_uri,
        "package com.pkg2\nclass Repo2 {\n  fun findAll() {}\n  fun save() {}\n}",
    );
    idx.index_content(&vm_uri,
        "package com.pkg2\nclass ViewModel2(\n  private val repo: Repo2\n) {\n  fun run() { repo.fin }\n}");

    let line = "  fun run() { repo.fin }";
    let col = (line.find("repo.fin").unwrap() + "repo.fin".len()) as u32;
    let (items, _) =
        crate::features::completion::run_completions(&idx, &vm_uri, Position::new(4, col), true);
    let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
    assert!(
        labels.contains(&"findAll"),
        "findAll missing; got: {labels:?}"
    );
}

#[test]
fn bare_completion_with_implicit_receiver() {
    let user_uri = uri("/User.kt");
    let demo_uri = uri("/WithDemo.kt");
    let idx = Indexer::new();
    idx.index_content(
        &user_uri,
        "package com.pkg\nclass User {\n  fun greet() {}\n}",
    );
    idx.index_content(
        &demo_uri,
        "package com.pkg\nfun demo(user: User) {\n  with(user) { gre\n}",
    );

    let line = "  with(user) { gre";
    let col = line.len() as u32;
    let (items, _) =
        crate::features::completion::run_completions(&idx, &demo_uri, Position::new(2, col), false);
    let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
    assert!(
        labels.contains(&"greet"),
        "User.greet missing in with() bare completion; got: {labels:?}"
    );
}

#[test]
fn bare_completion_apply_implicit_receiver() {
    let config_uri = uri("/Config.kt");
    let demo_uri = uri("/ApplyDemo.kt");
    let idx = Indexer::new();
    idx.index_content(
        &config_uri,
        "package com.pkg\nclass Config {\n  val title: String = \"\"\n}",
    );
    idx.index_content(
        &demo_uri,
        "package com.pkg\nfun demo(config: Config) {\n  config.apply { tit\n}",
    );

    let line = "  config.apply { tit";
    let col = line.len() as u32;
    let (items, _) =
        crate::features::completion::run_completions(&idx, &demo_uri, Position::new(2, col), false);
    let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
    assert!(
        labels.contains(&"title"),
        "Config.title missing in apply block bare completion; got: {labels:?}"
    );
}

#[test]
fn bare_completion_run_implicit_receiver() {
    let service_uri = uri("/Service.kt");
    let demo_uri = uri("/RunDemo.kt");
    let idx = Indexer::new();
    idx.index_content(
        &service_uri,
        "package com.pkg\nclass Service {\n  fun execute() {}\n}",
    );
    idx.index_content(
        &demo_uri,
        "package com.pkg\nfun demo(service: Service) {\n  service.run { exe\n}",
    );

    let line = "  service.run { exe";
    let col = line.len() as u32;
    let (items, _) =
        crate::features::completion::run_completions(&idx, &demo_uri, Position::new(2, col), false);
    let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
    assert!(
        labels.contains(&"execute"),
        "Service.execute missing in run block bare completion; got: {labels:?}"
    );
}

#[test]
fn bare_completion_for_each_does_not_offer_element_members() {
    let demo_uri = uri("/ForEachDemo.kt");
    let idx = Indexer::new();
    idx.index_content(
        &demo_uri,
        "package com.pkg\nclass Vm {\n  fun go() {\n    listOf(\"hello\").forEach { subs\n  }\n}",
    );

    let line = "    listOf(\"hello\").forEach { subs";
    let col = line.len() as u32;
    let (items, _) =
        crate::features::completion::run_completions(&idx, &demo_uri, Position::new(3, col), false);
    let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
    assert!(
        !labels.contains(&"substring"),
        "String.substring must not appear via implicit receiver in forEach; got: {labels:?}"
    );
}

#[test]
fn dot_completion_this_in_with_still_works() {
    let user_uri = uri("/UserThis.kt");
    let demo_uri = uri("/WithThisDemo.kt");
    let idx = Indexer::new();
    idx.index_content(
        &user_uri,
        "package com.pkg\nclass User {\n  fun greet() {}\n}",
    );
    idx.index_content(
        &demo_uri,
        "package com.pkg\nfun demo(user: User) {\n  with(user) { this.\n}",
    );

    let line = "  with(user) { this.";
    let col = line.len() as u32;
    let (items, _) =
        crate::features::completion::run_completions(&idx, &demo_uri, Position::new(2, col), false);
    let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
    assert!(
        labels.contains(&"greet"),
        "this. completion in with() broken; got: {labels:?}"
    );
}

#[test]
fn dot_completion_qualified_nested_type() {
    // Typing `DPSCoordinator.Kind.` — receiver is "DPSCoordinator.Kind".
    // Should show enum cases (victory, defeat), NOT members of DPSCoordinator.
    let coordinator_uri = uri("/DPSCoordinator.swift");
    let vm_uri = uri("/DPSChangeVictoryViewModel.swift");
    let idx = Indexer::new();
    idx.index_content(&coordinator_uri,
        "class DPSCoordinator {\n    enum Kind {\n        case victory\n        case defeat\n    }\n    func deposit() {}\n    var strategy: String = \"\"\n}");
    idx.index_content(&vm_uri,
        "class DPSChangeVictoryViewModel {\n    let coordinator: DPSCoordinator\n    func update() { let k = DPSCoordinator.Kind. }\n}");

    let line = "    func update() { let k = DPSCoordinator.Kind. }";
    let col = (line.find("DPSCoordinator.Kind.").unwrap() + "DPSCoordinator.Kind.".len()) as u32;
    let (items, _) =
        crate::features::completion::run_completions(&idx, &vm_uri, Position::new(2, col), false);
    let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
    assert!(
        labels.contains(&"victory"),
        "victory case missing; got: {labels:?}"
    );
    assert!(
        labels.contains(&"defeat"),
        "defeat case missing; got: {labels:?}"
    );
    assert!(
        !labels.contains(&"deposit"),
        "deposit (DPSCoordinator method) must NOT appear; got: {labels:?}"
    );
    assert!(
        !labels.contains(&"strategy"),
        "strategy (DPSCoordinator prop) must NOT appear; got: {labels:?}"
    );
}

#[test]
fn generic_it_type_shows_no_hint_for_unresolved_generic() {
    // `map: ((T) -> ProductDetailModel)` — `it` would resolve to generic `T`
    // from the signature. Without receiver context, T is not a meaningful type
    // hint and must NOT be shown (previously leaked as "it: T").
    let src = "package com.example
fun lazyLoad(map: ((T) -> Model)) {}
class Model
";
    let (u, idx) = indexed("/t.kt", src);
    idx.set_live_lines(&u, src);
    let src_with_call = "package com.example
fun lazyLoad(map: ((T) -> Model)) {}
class Model
fun use() { lazyLoad { it. }
";
    let (u2, idx2) = indexed("/u.kt", src_with_call);
    idx2.set_live_lines(&u2, src_with_call);
    let line = "fun use() { lazyLoad { it. } }";
    let col = (line.find("it.").unwrap() + "it.".len()) as u32;
    let (items, _) =
        crate::features::completion::run_completions(&idx2, &u2, Position::new(3, col), false);
    let hint = items
        .iter()
        .find(|i| i.label.contains("it:") && i.label.contains('T'));
    assert!(
        hint.is_none(),
        "must NOT show `it: T` hint for unresolved generic, got: {:?}",
        items.iter().map(|i| &i.label).collect::<Vec<_>>()
    );
    let _ = (u, idx);
}

#[test]
fn nested_class_qualified_key() {
    // AccountContract.kt defines a sealed class State nested inside it.
    // The qualified index stores it under its import path
    //   "com.example.AccountContract.State"
    // and NOT under "com.example.State": that FQN names a top-level `State`,
    // and a nested class claiming it would race one for the key.
    let uri = uri("/AccountContract.kt");
    let idx = Indexer::new();
    idx.index_content(&uri,
        "package com.example\nclass AccountContract {\n  sealed class State\n  sealed class Event\n}");

    assert!(
        !idx.qualified.contains_key("com.example.State"),
        "a nested class must not own the top-level FQN"
    );
    assert!(
        idx.qualified
            .contains_key("com.example.AccountContract.State"),
        "nested qualified key missing"
    );
    assert!(
        idx.qualified
            .contains_key("com.example.AccountContract.Event"),
        "nested Event qualified key missing"
    );
}

// ── enclosing_class_at ───────────────────────────────────────────────────

#[test]
fn super_resolution_chain() {
    // Full super-resolution chain: two files with same package,
    // enclosing class found from multi-line constructor, supertypes extracted.
    let bar_src = "package com.example\nopen class Bar {\n  open fun doIt() {}\n}\n";
    let foo_src = "\
package com.example
class Foo @Inject constructor(
  private val a: A,
  private val b: B,
) : Bar() {
  override fun doIt() {
super.doIt()
  }
}";
    let (_, idx) = indexed("/Bar.kt", bar_src);
    let foo_uri = uri("/Foo.kt");
    idx.index_content(&foo_uri, foo_src);

    // 1. enclosing_class_at at line 6 ("    super.doIt()") → "Foo"
    let class_name = idx.enclosing_class_at(&foo_uri, 6);
    assert_eq!(class_name.as_deref(), Some("Foo"), "enclosing class");

    // 2. Find Foo's definition and extract supertypes
    let locs = idx
        .definitions
        .get("Foo")
        .map(|v| v.clone())
        .unwrap_or_default();
    assert!(!locs.is_empty(), "Foo must be in definitions");
    let foo_uri = idx.file_table.url(locs[0].file).unwrap();
    let file = idx.files.get(foo_uri.as_str()).unwrap();
    let start_line = locs[0].range.start.line;
    let supers: Vec<String> = file
        .supers
        .iter()
        .filter(|(l, _, _)| *l == start_line)
        .map(|(_, n, _)| n.clone())
        .collect();
    assert!(supers.contains(&"Bar".to_string()), "supers={supers:?}");

    // 3. find_definition_qualified finds Bar (same package)
    let bar_locs = idx.find_definition_qualified("Bar", None, &foo_uri);
    assert!(!bar_locs.is_empty(), "Bar must resolve via same-package");
}

#[test]
fn regex_escape_dots_and_special() {
    assert_eq!(regex_escape("Foo.Bar"), "Foo\\.Bar".to_string());
    assert_eq!(regex_escape("Loading"), "Loading".to_string());
    assert_eq!(regex_escape("get()"), "get\\(\\)".to_string());
}

// ── collect_signature ────────────────────────────────────────────────────

#[test]
fn signature_single_line_with_brace() {
    let lines = vec!["sealed interface NewsFeedUiState {".to_owned()];
    // The `{` should be stripped; result is just the declaration.
    assert_eq!(
        collect_signature(&lines, 0),
        "sealed interface NewsFeedUiState"
    );
}

#[test]
fn signature_multiline_constructor() {
    let lines = vec![
        "class DetailViewModel @Inject constructor(".to_owned(),
        "  private val mapper: DetailMapper,".to_owned(),
        "  private val loadUseCase: LoadDataUseCase,".to_owned(),
        ") : MviViewModel<Event, State, Effect>() {".to_owned(),
    ];
    let sig = collect_signature(&lines, 0);
    assert!(sig.contains("DetailViewModel"), "should contain class name");
    assert!(sig.contains("MviViewModel"), "should contain superclass");
    assert!(!sig.contains('{'), "should not include body brace");
}

#[test]
fn signature_fun_single_line() {
    let lines = vec!["fun doSomething(x: Int): Boolean".to_owned()];
    assert_eq!(
        collect_signature(&lines, 0),
        "fun doSomething(x: Int): Boolean"
    );
}

#[test]
fn signature_stops_at_open_brace_on_own_line() {
    // `{` on its own line — body opener, must not appear in output.
    let lines = vec![
        "class Foo(val x: Int)".to_owned(),
        "    : Bar() {".to_owned(),
    ];
    let sig = collect_signature(&lines, 0);
    assert!(!sig.contains('{'), "brace should be stripped");
    assert!(sig.contains("Foo"), "class name must be present");
}

#[test]
fn hover_it_type_detection() {
    let src = "val items: List<Product> = emptyList()\nitems.forEach { it.name }";
    let (u, idx) = indexed("/t.kt", src);
    // Cursor on `it` at line 1: "items.forEach { it.name }"
    // `it` starts at column 16
    let col = "items.forEach { ".len() as u32;
    let result = idx.infer_lambda_param_type_at("it", &u, Position::new(1, col));
    assert_eq!(
        result.as_deref(),
        Some("Product"),
        "hover should detect it: Product"
    );
}

#[test]
fn hover_it_type_multiline() {
    // `{` is on a different line than `it`
    let src = "val items: List<User> = emptyList()\nitems.forEach {\n    val x = it.id\n}";
    let (u, idx) = indexed("/t.kt", src);
    // Cursor on `it` at line 2, col 13
    let col = "    val x = ".len() as u32;
    let result = idx.infer_lambda_param_type_at("it", &u, Position::new(2, col));
    assert_eq!(result.as_deref(), Some("User"), "hover multiline it: User");
}

#[test]
fn hover_named_param_type_detection() {
    let src = "val items: List<Order> = emptyList()\nitems.forEach { order ->\n    order.id\n}";
    let (u, idx) = indexed("/t.kt", src);
    // Cursor on `order` at line 2 (in the body)
    let col = "    ".len() as u32;
    let result = idx.infer_lambda_param_type_at("order", &u, Position::new(2, col));
    assert_eq!(result.as_deref(), Some("Order"));
}

// ── trailing-lambda it type (user-defined function) ───────────────────────

// `trailing_lambda_it_from_fun_def` (text-heuristic twin of the CST
// `trailing_lambda_it_infer_at_cursor` decoy below) was removed with receiver.rs:
// the decoy pins the same `loadProduct(...) { it }` → ResultState behavior via the
// production CST path.

#[test]
fn nested_lambda_it_type_resolved_through_outer_brace() {
    // `setState { it }` nested inside another lambda (`wrap { ... }`): the
    // ancestor walk must still resolve the inner `it` to `State` from
    // `setState(reducer: (State) -> State)`, undisturbed by the outer lambda.
    let src = concat!(
        "fun setState(reducer: (State) -> State) {}\n",
        "class State\n",
        "fun wrap(block: () -> Unit) {}\n",
        "fun use() { wrap { setState { it } } }\n",
    );
    let (u, idx) = indexed("/t.kt", src);
    let col = "fun use() { wrap { setState { it".len() as u32;
    let result = idx.infer_lambda_param_type_at("it", &u, Position::new(3, col));
    assert_eq!(
        result.as_deref(),
        Some("State"),
        "it inside nested setState lambda should resolve to State, got: {result:?}"
    );
}

// ── inline-lambda param type (Case C) ────────────────────────────────────

#[test]
fn inline_lambda_param_type_detection() {
    // `reloadableProduct(ProductKey.FAMILY, { isRefresh -> ... })`
    // The lambda is the 2nd arg (index 1); fun expects `(Boolean) -> Flow<T>`
    let src = concat!(
        "fun reloadableProduct(key: ProductKey, refresher: (Boolean) -> Flow<ResultState<T>>, ",
        "map: (ResultState<T>) -> StatefulModel) {}\n",
        "fun use() { reloadableProduct(ProductKey.FAMILY, { isRefresh -> null }) { it } }",
    );
    let (u, idx) = indexed("/t.kt", src);
    // Cursor inside the inline lambda `{ isRefresh -> null }` (2nd arg): its
    // param `isRefresh` types off `refresher: (Boolean) -> ...`.
    let col = "fun use() { reloadableProduct(ProductKey.FAMILY, { isRefresh -> ".len() as u32;
    let result = idx.infer_lambda_param_type_at("isRefresh", &u, Position::new(1, col));
    assert_eq!(
        result.as_deref(),
        Some("Boolean"),
        "inline lambda param should be Boolean, got: {result:?}"
    );
}

#[test]
fn find_last_dot_at_depth_zero_test() {
    // Dot inside args should NOT match.
    assert_eq!(find_last_dot_at_depth_zero("fn(Enum.VALUE, "), None);
    // Simple method chain.
    assert_eq!(find_last_dot_at_depth_zero("items.forEach"), Some(5));
    // Chained calls — only last dot at depth 0.
    assert_eq!(find_last_dot_at_depth_zero("a.b(x).c"), Some(6));
}

#[test]
fn trailing_lambda_method_it_not_confused_by_arg_dot() {
    // `reloadableProduct(ProductKey.FAMILY) { it }` — trailing lambda whose call
    // arg `ProductKey.FAMILY` has a dot; `it` must still resolve to the last
    // param's lambda input `ResultState`, not be confused by the arg dot.
    let src = concat!(
        "fun reloadableProduct(key: ProductKey, map: (ResultState<T>) -> StatefulModel) {}\n",
        "fun use() { reloadableProduct(ProductKey.FAMILY) { it } }\n",
    );
    let (u, idx) = indexed("/t.kt", src);
    let col = "fun use() { reloadableProduct(ProductKey.FAMILY) { it".len() as u32;
    let result = idx.infer_lambda_param_type_at("it", &u, Position::new(1, col));
    assert_eq!(
        result.as_deref(),
        Some("ResultState"),
        "trailing lambda with dot-in-arg should still resolve, got: {result:?}"
    );
}

// `trailing_lambda_it_with_method_call_arg` was removed with receiver.rs: it
// exercised the identical document as the CST `trailing_lambda_it_infer_at_cursor`
// decoy (loadProduct with a method-call arg + trailing lambda), which pins the
// `it` → ResultState behavior through the production CST path.

/// `reloadableProduct` has a `(Boolean) -> Flow<T>` param followed by a
/// `(ResultState<T>) -> Model` trailing lambda.  The `>` in `->` must not
/// upset the `<>` depth counter so `last_fun_param_type_str` picks `map`
/// (the last param) instead of `refresher`.
#[test]
fn reloadable_product_resultstate_not_boolean() {
    let src = concat!(
        "private fun <T : Any> reloadableProduct(\n",
        "    key: ProductKey,\n",
        "    productFlow: (isRefresh: Boolean) -> Flow<ResultState<T>>,\n",
        "    map: (ResultState<T>) -> StatefulModel<SortableProducts>,\n",
        ") {}\n",
        "fun use() {\n",
        "    reloadableProduct(ProductKey.FAMILY, { isRefresh -> null }) { resultState ->\n",
        "        resultState.value\n",
        "    }\n",
        "}\n",
    );
    let (u, idx) = indexed("/t.kt", src);
    // The trailing lambda's named param `resultState` types off the last param
    // `map: (ResultState<T>) -> ...` — must be ResultState, not Boolean (the
    // `>` in `->` must not upset the `<>` depth counter picking the last param).
    let col = "        resultState".len() as u32;
    let result = idx.infer_lambda_param_type_at("resultState", &u, Position::new(7, col));
    assert_eq!(
        result.as_deref(),
        Some("ResultState"),
        "resultState should resolve to ResultState not Boolean, got: {result:?}"
    );
}

#[test]
fn trailing_lambda_it_infer_at_cursor() {
    let src = concat!(
        "private fun <T : Any> loadProduct(\n",
        "    key: ProductKey,\n",
        "    productFlow: Flow<ResultState<T>>,\n",
        "    map: (ResultState<T>) -> StatefulModel\n",
        ") {}\n",
        "fun use() {\n",
        "    loadProduct(ProductKey.DEPOSIT, productsUseCases.getDepositAccountData()) { overviewMapper.depositAccToView(it) }\n",
        "}\n",
    );
    let (u, idx) = indexed("/t.kt", src);
    // Line 6 (0-based): the call line. Column: position of `it`.
    let call_line = "    loadProduct(ProductKey.DEPOSIT, productsUseCases.getDepositAccountData()) { overviewMapper.depositAccToView(";
    let col = call_line.len() as u32;
    let result = idx.infer_lambda_param_type_at("it", &u, Position::new(6, col));
    assert_eq!(
        result.as_deref(),
        Some("ResultState"),
        "infer_lambda_param_type_at for it in loadProduct, got: {result:?}"
    );
}

// ── `this` in scope functions ─────────────────────────────────────────────

// `this_in_run_resolves_to_receiver_type` (text-heuristic twin) was removed with
// receiver.rs: `this_infer_lambda_param_type_at` below pins the same
// `user.run { this }` → User behavior through the production CST path.

#[test]
fn this_infer_lambda_param_type_at() {
    let src = "val user: User = User()\nuser.run { this.name }";
    let (u, idx) = indexed("/t.kt", src);
    let col = "user.run { ".len() as u32;
    let result = idx.infer_lambda_param_type_at("this", &u, Position::new(1, col));
    assert_eq!(
        result.as_deref(),
        Some("User"),
        "infer_lambda_param_type_at for this, got: {result:?}"
    );
}

#[test]
fn with_scope_function_this_type() {
    // `with(user) { this.name }` — `with` is stdlib, first arg is receiver
    let src = "val user: User = User()\nwith(user) { this.name }";
    let (u, idx) = indexed("/t.kt", src);
    let col = "with(user) { this".len() as u32;
    let result = idx.infer_lambda_param_type_at("this", &u, Position::new(1, col));
    assert_eq!(
        result.as_deref(),
        Some("User"),
        "with(user) this should be User, got: {result:?}"
    );
}

// ── `this` in class method body ───────────────────────────────────────────

#[test]
fn this_in_class_method_resolves_to_class() {
    let src = concat!(
        "class OverviewViewModel {\n",
        "    override fun handleEvent(event: Event) {\n",
        "        this.doSomething()\n",
        "    }\n",
        "}\n",
    );
    let (u, idx) = indexed("/t.kt", src);
    // Cursor on `this` at line 2, col 8
    let col = "        ".len() as u32;
    let result = idx.infer_lambda_param_type_at("this", &u, Position::new(2, col));
    assert_eq!(
        result.as_deref(),
        Some("OverviewViewModel"),
        "this in class method should resolve to enclosing class, got: {result:?}"
    );
}

#[test]
fn this_in_class_method_lambda_scope_wins() {
    // When `this` is inside a scope-function lambda inside a class method,
    // the lambda scope should win over the class scope.
    let src = concat!(
        "class Vm {\n",
        "    fun go() {\n",
        "        val user: User = getUser()\n",
        "        user.run {\n",
        "            this.name\n",
        "        }\n",
        "    }\n",
        "}\n",
    );
    let (u, idx) = indexed("/t.kt", src);
    // Cursor on line 4 (inside user.run lambda)
    let col = "            ".len() as u32;
    let result = idx.infer_lambda_param_type_at("this", &u, Position::new(4, col));
    assert_eq!(
        result.as_deref(),
        Some("User"),
        "this inside run lambda should be User not Vm, got: {result:?}"
    );
}

#[test]
fn this_as_named_arg_resolves_param_type() {
    // `.send(channel = this)` — `this` used as a named-arg value.
    // Should resolve to the expected parameter type: `SendChannel`.
    let src = concat!(
        "fun send(channel: SendChannel): Unit = TODO()\n",
        "fun go() {\n",
        "    something.send(channel = this)\n", // line 2, `this` at col 28
        "}\n",
    );
    let (u, idx) = indexed("/t.kt", src);
    let col = "    something.send(channel = ".len() as u32;
    let result = idx.infer_lambda_param_type_at("this", &u, Position::new(2, col));
    assert_eq!(
        result.as_deref(),
        Some("SendChannel"),
        "this as named arg should hint param type, got: {result:?}"
    );
}

#[test]
fn it_as_positional_arg_resolves_param_type() {
    // `process(it)` — `it` as positional arg 0.
    let src = concat!(
        "fun process(value: Item): Unit = TODO()\n",
        "fun go() {\n",
        "    list.forEach { process(it) }\n", // line 2, `it` at col 26
        "}\n",
    );
    let (u, idx) = indexed("/t.kt", src);
    let col = "    list.forEach { process(".len() as u32;
    let result = idx.infer_lambda_param_type_at("it", &u, Position::new(2, col));
    // Lambda inference for `list.forEach` fails (list not typed).
    // Positional arg fallback: `process(it)` → param 0 = `Item`.
    assert_eq!(
        result.as_deref(),
        Some("Item"),
        "it as positional arg should hint param type, got: {result:?}"
    );
}

#[test]
fn it_as_named_arg_resolves_param_type() {
    // `fn(value = it)` — `it` as named arg.
    let src = concat!(
        "fun process(value: Widget): Unit = TODO()\n",
        "fun go() {\n",
        "    process(value = it)\n", // line 2, `it` at col 20
        "}\n",
    );
    let (u, idx) = indexed("/t.kt", src);
    let col = "    process(value = ".len() as u32;
    let result = idx.infer_lambda_param_type_at("it", &u, Position::new(2, col));
    assert_eq!(
        result.as_deref(),
        Some("Widget"),
        "it as named arg should hint param type, got: {result:?}"
    );
}

#[test]
fn it_positional_second_arg() {
    // `fn(first, it)` — `it` as positional arg 1.
    let src = concat!(
        "fun pair(a: String, b: Number): Unit = TODO()\n",
        "fun go() {\n",
        "    pair(\"x\", it)\n", // line 2, `it` at col 14
        "}\n",
    );
    let (u, idx) = indexed("/t.kt", src);
    let col = "    pair(\"x\", ".len() as u32;
    let result = idx.infer_lambda_param_type_at("it", &u, Position::new(2, col));
    assert_eq!(
        result.as_deref(),
        Some("Number"),
        "it as second positional arg should be Number, got: {result:?}"
    );
}

#[test]
fn this_in_regular_lambda_no_lambda_hint() {
    // `this` inside a regular lambda `(T) -> R` should NOT get a lambda hint.
    // It refers to the enclosing class, not the lambda param.
    let src = concat!(
        "class Reducer {\n",
        "    fun reduce(event: String, block: (String) -> String): Unit = TODO()\n",
        "    fun go(event: String) {\n",
        "        reduce(event) { this }\n", // line 3, `this` at col 24
        "    }\n",
        "}\n",
    );
    let (u, idx) = indexed("/t.kt", src);
    let col = "        reduce(event) { ".len() as u32;
    let result = idx.infer_lambda_param_type_at("this", &u, Position::new(3, col));
    // `this` inside regular (T)->R lambda must NOT get a lambda-param hint.
    // Falls through to enclosing_class_at → returns enclosing class.
    assert_eq!(
        result.as_deref(),
        Some("Reducer"),
        "this in regular lambda should be enclosing class, got: {result:?}"
    );
}

#[test]
fn this_in_receiver_lambda_indexed_function() {
    // `this` inside a receiver lambda `T.() -> R` from an indexed function (concrete type).
    let src = concat!(
        "class Ctx\n",
        "fun withCtx(block: Ctx.() -> Unit): Unit = TODO()\n",
        "val ctx: Ctx = Ctx()\n",
        "val _ = ctx.withCtx { this }\n", // line 3, `this` after `{ `
    );
    let (u, idx) = indexed("/t.kt", src);
    let col = "val _ = ctx.withCtx { ".len() as u32;
    let result = idx.infer_lambda_param_type_at("this", &u, Position::new(3, col));
    assert_eq!(
        result.as_deref(),
        Some("Ctx"),
        "this inside receiver lambda withCtx should be Ctx, got: {result:?}"
    );
}

#[test]
fn named_arg_lambda_it_type_multiline() {
    // `SheetReloadActions(buildingSavings = { setEvent(it) })` — lambda on new line
    // after the constructor call. `it` should resolve to the first input type
    // of `buildingSavings`'s functional type.
    let src = concat!(
        "data class SaveInfo(val id: String)\n",
        "class SheetReloadActions(\n",
        "  val buildingSavings: (SaveInfo) -> Unit,\n",
        "  val cards: () -> Unit,\n",
        ")\n",
        "fun use() {\n",
        "  SheetReloadActions(\n",
        "    buildingSavings = { it },\n", // line 7, cursor on `it`
        "    cards = {},\n",
        "  )\n",
        "}\n",
    );
    let (u, idx) = indexed("/t.kt", src);
    // cursor is on line 7, col inside `it`
    let result = idx.infer_lambda_param_type_at("it", &u, Position::new(7, 25));
    assert_eq!(
        result.as_deref(),
        Some("SaveInfo"),
        "it in named-arg lambda should be SaveInfo, got: {result:?}"
    );
}

#[test]
fn named_arg_lambda_multi_param_type() {
    // `SheetReloadActions(loan = { loanId, isWustenrot -> ... })` — multi-param.
    // `loanId` should be String (1st input), `isWustenrot` should be Boolean (2nd).
    let src = concat!(
        "class LoanInfo\n",
        "class SheetReloadActions(\n",
        "  val loan: (String, Boolean) -> Unit,\n",
        ")\n",
        "fun use() {\n",
        "  SheetReloadActions(\n",
        "    loan = { loanId, isWustenrot -> loanId },\n", // line 6
        "  )\n",
        "}\n",
    );
    let (u, idx) = indexed("/t.kt", src);
    let result_loanid = idx.infer_lambda_param_type_at("loanId", &u, Position::new(6, 22));
    assert_eq!(
        result_loanid.as_deref(),
        Some("String"),
        "loanId should be String, got: {result_loanid:?}"
    );
    let result_is = idx.infer_lambda_param_type_at("isWustenrot", &u, Position::new(6, 30));
    assert_eq!(
        result_is.as_deref(),
        Some("Boolean"),
        "isWustenrot should be Boolean, got: {result_is:?}"
    );
}

// `extract_named_arg_name_test` was removed with `extract_named_arg_name` (swept
// away as dead once `lambda_receiver_type_named_arg_ml`, its only caller, went with
// receiver.rs). Named-arg lambda typing is covered by the CST tests below.

// ── LoanReducer-style patterns ────────────────────────────────────────────

#[test]
fn named_arg_lambda_extension_function_callee() {
    // Mirrors LoanReducer: `flow.lazyLoadProductBottomSheet(map = { mapSheet(it) })`
    // Extension function callee + double-paren `((T) -> R)` param type.
    // `it` inside `map = {` should resolve to the first input of `((LoanDetail) -> Sheet)`.
    let src = concat!(
        "class LoanDetail\n",                                  // line 0
        "class ProductDetailSheetModel\n",                     // line 1
        "class Flow\n",                                        // line 2
        "fun Flow.lazyLoadProductBottomSheet(\n",              // line 3
        "  reloadAction: () -> Unit,\n",                       // line 4
        "  map: ((LoanDetail) -> ProductDetailSheetModel),\n", // line 5
        ") {}\n",                                              // line 6
        "fun use(flow: Flow) {\n",                             // line 7
        "  flow.lazyLoadProductBottomSheet(\n",                // line 8
        "    reloadAction = { },\n",                           // line 9
        "    map = { it },\n",                                 // line 10
        "  )\n",                                               // line 11
        "}\n",                                                 // line 12
    );
    let (u, idx) = indexed("/LoanReducer.kt", src);
    // `it` on line 10, col inside the lambda body
    let result = idx.infer_lambda_param_type_at("it", &u, Position::new(10, 13));
    assert_eq!(
        result.as_deref(),
        Some("LoanDetail"),
        "it inside map lambda should be LoanDetail, got: {result:?}"
    );
}

#[test]
fn named_arg_reload_action_no_it() {
    // `reloadAction: () -> Unit` — lambda has no params, `it` should not resolve.
    let src = concat!(
        "class Flow\n",                           // line 0
        "fun Flow.lazyLoadProductBottomSheet(\n", // line 1
        "  reloadAction: () -> Unit,\n",          // line 2
        ") {}\n",                                 // line 3
        "fun use(flow: Flow) {\n",                // line 4
        "  flow.lazyLoadProductBottomSheet(\n",   // line 5
        "    reloadAction = { it },\n",           // line 6
        "  )\n",                                  // line 7
        "}\n",                                    // line 8
    );
    let (u, idx) = indexed("/t.kt", src);
    let result = idx.infer_lambda_param_type_at("it", &u, Position::new(6, 21));
    assert_eq!(
        result, None,
        "it inside reloadAction lambda should not resolve (no params), got: {result:?}"
    );
}

#[test]
fn named_arg_lambda_double_paren_function_type() {
    // Double-paren `((T) -> R)` type — should still extract T as first input.
    let src = concat!(
        "class Item\n",                    // line 0
        "fun process(\n",                  // line 1
        "  mapper: ((Item) -> String),\n", // line 2
        ") {}\n",                          // line 3
        "fun use() {\n",                   // line 4
        "  process(\n",                    // line 5
        "    mapper = { it },\n",          // line 6
        "  )\n",                           // line 7
        "}\n",                             // line 8
    );
    let (u, idx) = indexed("/t.kt", src);
    let result = idx.infer_lambda_param_type_at("it", &u, Position::new(6, 16));
    assert_eq!(
        result.as_deref(),
        Some("Item"),
        "it inside double-paren type lambda should be Item, got: {result:?}"
    );
}

// ── Full LoanReducer integration ─────────────────────────────────────────

// Mirrors the real structure:
//   flow.lazyLoadProductBottomSheet(
//     state = state(),
//     reloadAction = { reloadAction(...) },
//     map = { mapSheet(it) },            ← it: T (generic param)
//   ).collect { bottomSheetState ->       ← bottomSheetState: T (Flow element)
fn loan_reducer_src() -> &'static str {
    concat!(
        "class LoanDetail\n",                             // 0
        "class ProductDetailSheetModel\n",                // 1
        "class Flow\n",                                   // 2
        "class BottomSheetState\n",                       // 3
        "fun <T> Flow.lazyLoadProductBottomSheet(\n",     // 4
        "  state: BottomSheetState,\n",                   // 5
        "  reloadAction: () -> Unit,\n",                  // 6
        "  map: ((T) -> ProductDetailSheetModel),\n",     // 7
        "): Flow {}\n",                                   // 8
        "fun <T> Flow.collect(action: (T) -> Unit) {}\n", // 9
        "fun use(flow: Flow) {\n",                        // 10
        "  flow.lazyLoadProductBottomSheet(\n",           // 11
        "    state = flow,\n",                            // 12
        "    reloadAction = { },\n",                      // 13
        "    map = { mapSheet(it) },\n",                  // 14
        "  ).collect { bottomSheetState ->\n",            // 15
        "    use(bottomSheetState)\n",                    // 16
        "  }\n",                                          // 17
        "}\n",                                            // 18
    )
}

#[allow(non_snake_case)]
#[test]
fn loan_reducer_map_it_not_leaked_as_t() {
    let (u, idx) = indexed("/LoanReducer.kt", loan_reducer_src());
    // `it` in `map = { mapSheet(it) }` — line 14. The lambda param type is T
    // (generic from enclosing function). Without receiver context, T must not leak.
    let result = idx.infer_lambda_param_type_at("it", &u, Position::new(14, 20));
    assert_ne!(
        result.as_deref(),
        Some("T"),
        "it in map lambda must not leak bare generic T, got: {result:?}"
    );
}

#[test]
fn loan_reducer_reload_action_no_it() {
    let (u, idx) = indexed("/LoanReducer.kt", loan_reducer_src());
    // `reloadAction: () -> Unit` — empty param type, no `it`
    let result = idx.infer_lambda_param_type_at("it", &u, Position::new(13, 21));
    assert_eq!(
        result, None,
        "it in reloadAction lambda should be None (no params), got: {result:?}"
    );
}

#[allow(non_snake_case)]
#[test]
fn loan_reducer_collect_bottomsheetstate_not_leaked_as_t() {
    let (u, idx) = indexed("/LoanReducer.kt", loan_reducer_src());
    // `bottomSheetState` in `.collect { bottomSheetState -> ... }` — line 15
    // collect's lambda param type is T (generic placeholder from JAR signature).
    // Without receiver context, T must NOT be returned as a resolved type.
    let result = idx.infer_lambda_param_type_at("bottomSheetState", &u, Position::new(16, 8));
    assert_ne!(
        result.as_deref(),
        Some("T"),
        "bottomSheetState in collect lambda must not leak bare generic T, got: {:?}",
        result
    );
}

#[test]
fn suspend_param_type_resolves_it() {
    // `collectIn` has `block: suspend (T) -> Unit` — `suspend` prefix must not block inference.
    let src = concat!(
        "class Flow\n",                                            // 0
        "fun <T> Flow.collectIn(block: suspend (T) -> Unit) {}\n", // 1
        "fun use(flow: Flow) {\n",                                 // 2
        "  flow.collectIn { it.doSomething() }\n",                 // 3  col 19 = 'it'
        "}\n",                                                     // 4
    );
    let (u, idx) = indexed("/t.kt", src);
    let result = idx.infer_lambda_param_type_at("it", &u, Position::new(3, 19));
    assert_ne!(
        result.as_deref(),
        Some("T"),
        "it in suspend-param collectIn lambda must not leak bare generic T, got: {result:?}"
    );
}

#[test]
fn find_named_param_type_in_sig_test() {
    let sig = "val buildingSavings: (SaveInfo) -> Unit, val loan: (String, Boolean) -> Unit";
    assert_eq!(
        super::find_named_param_type_in_sig(sig, "loan"),
        Some("(String, Boolean) -> Unit".into())
    );
    assert_eq!(
        super::find_named_param_type_in_sig(sig, "buildingSavings"),
        Some("(SaveInfo) -> Unit".into())
    );
    assert_eq!(super::find_named_param_type_in_sig(sig, "unknown"), None);
}

#[test]
fn has_named_params_not_it_test() {
    // Single-param named → true
    assert!(super::has_named_params_not_it("item -> item.name"));
    // Multi-param named → true
    assert!(super::has_named_params_not_it(
        "loanId, isWustenrot -> setEvent(loanId)"
    ));
    // Implicit `it` → false
    assert!(!super::has_named_params_not_it("it.name"));
    // Block / empty → false
    assert!(!super::has_named_params_not_it("setEvent(something)"));
    assert!(!super::has_named_params_not_it(""));
    // `_` wildcard params — skip
    assert!(!super::has_named_params_not_it("_ -> something"));
}

#[test]
fn it_not_resolved_inside_multi_param_named_lambda() {
    // `it` inside `{ loanId, isWustenrot -> ... }` should return None,
    // NOT `Some("String")` from the first param type.
    let src = concat!(
        "class SheetReloadActions(\n",
        "  val loan: (String, Boolean) -> Unit,\n",
        ")\n",
        "fun use() {\n",
        "  SheetReloadActions(\n",
        "    loan = { loanId, isWustenrot ->\n", // line 5
        "      it\n",                            // line 6, cursor here
        "    }\n",
        "  )\n",
        "}\n",
    );
    let (u, idx) = indexed("/t.kt", src);
    // `it` inside the multi-param lambda body — should NOT resolve
    // (no implicit `it` when explicit params exist)
    let result = idx.infer_lambda_param_type_at("it", &u, Position::new(6, 6));
    assert!(
        result.is_none(),
        "it inside multi-param lambda should be None, got: {result:?}"
    );
}

// ── subtypes index (goToImplementation) ──────────────────────────────────

#[test]
fn subtypes_index_basic() {
    let idx = Indexer::new();
    let iface_uri = uri("/IAnimal.kt");
    idx.index_content(
        &iface_uri,
        "interface IAnimal {\n    fun speak(): String\n}",
    );
    let dog_uri = uri("/Dog.kt");
    idx.index_content(
        &dog_uri,
        "class Dog : IAnimal {\n    override fun speak() = \"woof\"\n}",
    );
    let cat_uri = uri("/Cat.kt");
    idx.index_content(
        &cat_uri,
        "class Cat : IAnimal {\n    override fun speak() = \"meow\"\n}",
    );

    let subs = idx
        .subtypes
        .get("IAnimal")
        .expect("should have subtypes for IAnimal");
    let sub_uris: Vec<_> = subs
        .iter()
        .filter_map(|l| idx.file_table.url(l.file).map(|u| u.to_string()))
        .collect();
    assert!(
        sub_uris.contains(&dog_uri.to_string()),
        "Dog should be a subtype"
    );
    assert!(
        sub_uris.contains(&cat_uri.to_string()),
        "Cat should be a subtype"
    );
    assert_eq!(subs.len(), 2);
}

#[test]
fn subtypes_index_multiple_supertypes() {
    let idx = Indexer::new();
    idx.index_content(&uri("/A.kt"), "interface Flyable");
    idx.index_content(&uri("/B.kt"), "interface Swimmable");
    idx.index_content(&uri("/Duck.kt"), "class Duck : Flyable, Swimmable {\n}");

    let fly_subs = idx.subtypes.get("Flyable").expect("Flyable subtypes");
    assert_eq!(fly_subs.len(), 1);
    let swim_subs = idx.subtypes.get("Swimmable").expect("Swimmable subtypes");
    assert_eq!(swim_subs.len(), 1);
}

#[test]
fn subtypes_index_reindex_cleans_stale() {
    let idx = Indexer::new();
    let u = uri("/Dog.kt");
    idx.index_content(&u, "class Dog : IAnimal {}");
    assert!(idx.subtypes.get("IAnimal").is_some());

    // Re-index same file without supertype — stale entry should be cleaned.
    idx.index_content(&u, "class Dog {}");
    let subs = idx.subtypes.get("IAnimal");
    let empty = subs.map(|s| s.is_empty()).unwrap_or(true);
    assert!(empty, "stale subtype entry should be removed on re-index");
}

#[test]
fn subtypes_no_false_positive_across_classes() {
    // File with two classes — each should only register its own supertypes.
    let idx = Indexer::new();
    idx.index_content(
        &uri("/multi.kt"),
        "\
class Foo : Alpha {\n}\n\
class Bar : Beta {\n}",
    );

    let alpha_subs = idx.subtypes.get("Alpha").map(|s| s.len()).unwrap_or(0);
    let beta_subs = idx.subtypes.get("Beta").map(|s| s.len()).unwrap_or(0);
    assert_eq!(alpha_subs, 1, "Alpha should have exactly 1 subtype (Foo)");
    assert_eq!(beta_subs, 1, "Beta should have exactly 1 subtype (Bar)");
    // Foo should NOT appear as subtype of Beta, and vice versa.
    if let Some(alpha) = idx.subtypes.get("Alpha") {
        let names: Vec<_> = alpha
            .iter()
            .filter_map(|l| {
                idx.file_table
                    .url(l.file)
                    .and_then(|url| idx.files.get(url.as_str()))
                    .and_then(|f| {
                        f.symbols
                            .iter()
                            .find(|s| s.selection_range == l.range)
                            .map(|s| s.name.clone())
                    })
            })
            .collect();
        assert!(
            names.contains(&"Foo".to_string()),
            "Alpha subtype should be Foo, got {names:?}"
        );
        assert!(
            !names.contains(&"Bar".to_string()),
            "Bar should NOT be Alpha subtype"
        );
    };
}

#[test]
fn subtypes_sealed_class_inner_objects() {
    // sealed class with inner subtypes — a common Kotlin MVI pattern.
    let idx = Indexer::new();
    idx.index_content(
        &uri("/StoreState.kt"),
        "\
sealed class StoreState {
object Uninitialized : StoreState()
data class Ready(val data: String) : StoreState()
data class Error(val msg: String) : StoreState()
}",
    );
    let subs = idx
        .subtypes
        .get("StoreState")
        .expect("should have subtypes for StoreState");
    let names: Vec<String> = subs
        .iter()
        .filter_map(|l| {
            idx.file_table
                .url(l.file)
                .and_then(|url| idx.files.get(url.as_str()))
                .and_then(|f| {
                    f.symbols
                        .iter()
                        .find(|s| s.selection_range == l.range)
                        .map(|s| s.name.clone())
                })
        })
        .collect();
    assert!(
        names.contains(&"Uninitialized".to_string()),
        "Uninitialized should be a subtype, got {names:?}"
    );
    assert!(
        names.contains(&"Ready".to_string()),
        "Ready should be a subtype, got {names:?}"
    );
    assert!(
        names.contains(&"Error".to_string()),
        "Error should be a subtype, got {names:?}"
    );
    assert_eq!(subs.len(), 3, "should find exactly 3 sealed subtypes");
}

#[test]
fn subtypes_generic_supertype() {
    // class extends a generic base: `class Concrete : Base<String>()`
    let idx = Indexer::new();
    idx.index_content(&uri("/ILoader.kt"), "interface ILoader<out T>");
    idx.index_content(
        &uri("/BaseLoader.kt"),
        "abstract class BaseLoader<T> : ILoader<T>",
    );
    idx.index_content(
        &uri("/StringLoader.kt"),
        "class StringLoader : BaseLoader<String>()",
    );

    // Direct: BaseLoader is subtype of ILoader
    let iloader_subs = idx.subtypes.get("ILoader").expect("ILoader subtypes");
    assert_eq!(
        iloader_subs.len(),
        1,
        "ILoader should have 1 direct subtype (BaseLoader)"
    );

    // Direct: StringLoader is subtype of BaseLoader
    let base_subs = idx.subtypes.get("BaseLoader").expect("BaseLoader subtypes");
    assert_eq!(
        base_subs.len(),
        1,
        "BaseLoader should have 1 direct subtype (StringLoader)"
    );
}

#[test]
fn subtypes_constructor_with_params() {
    // Class with constructor params before supertype: `class Foo(val x: Int) : Bar(x)`
    let idx = Indexer::new();
    idx.index_content(&uri("/Bar.kt"), "open class Bar(val x: Int)");
    idx.index_content(
        &uri("/Foo.kt"),
        "class Foo(val x: Int) : Bar(x) {\n    fun doStuff() {}\n}",
    );

    let subs = idx.subtypes.get("Bar").expect("Bar subtypes");
    assert_eq!(subs.len(), 1, "Bar should have 1 subtype (Foo)");
}

#[test]
fn subtypes_sealed_generic() {
    // Generic sealed class — subtypes use concrete type args: `StoreState<Nothing>()`
    let idx = Indexer::new();
    idx.index_content(
        &uri("/State.kt"),
        "\
sealed class StoreState<out T> {
object Uninitialized : StoreState<Nothing>()
data class Ready<out T>(val data: T) : StoreState<T>()
data class Error(val error: Throwable) : StoreState<Nothing>()
}",
    );
    let subs = idx
        .subtypes
        .get("StoreState")
        .expect("should have subtypes for generic StoreState");
    let names: Vec<String> = subs
        .iter()
        .filter_map(|l| {
            idx.file_table
                .url(l.file)
                .and_then(|url| idx.files.get(url.as_str()))
                .and_then(|f| {
                    f.symbols
                        .iter()
                        .find(|s| s.selection_range == l.range)
                        .map(|s| s.name.clone())
                })
        })
        .collect();
    assert!(
        names.contains(&"Uninitialized".to_string()),
        "Uninitialized missing, got {names:?}"
    );
    assert!(
        names.contains(&"Ready".to_string()),
        "Ready missing, got {names:?}"
    );
    assert!(
        names.contains(&"Error".to_string()),
        "Error missing, got {names:?}"
    );
    assert_eq!(subs.len(), 3, "should find exactly 3 sealed subtypes");
}

#[test]
fn subtypes_transitive_chain_realistic() {
    // Mimics Android interactor pattern:
    // ISimpleLoadDataInteractor <- SimpleLoadDataInteractor (abstract generic base)
    // SimpleLoadDataInteractor <- ConcreteInteractor1, ConcreteInteractor2, ...
    let idx = Indexer::new();
    idx.index_content(
        &uri("/ISimpleLoadDataInteractor.kt"),
        "\
interface ISimpleLoadDataInteractor<out T> {
suspend fun loadData(): T
}",
    );
    idx.index_content(
        &uri("/SimpleLoadDataInteractor.kt"),
        "\
abstract class SimpleLoadDataInteractor<out T>(
private val dispatcher: String
) : ISimpleLoadDataInteractor<T> {
override suspend fun loadData(): T = withContext(dispatcher) { doLoad() }
protected abstract suspend fun doLoad(): T
}",
    );
    idx.index_content(
        &uri("/ContactLoader.kt"),
        "\
class ContactAddressInteractor(
dispatcher: String
) : SimpleLoadDataInteractor<String>(dispatcher) {
override suspend fun doLoad(): String = \"contacts\"
}",
    );
    idx.index_content(
        &uri("/BalanceLoader.kt"),
        "\
class BalanceInteractor(
dispatcher: String,
private val repo: String
) : SimpleLoadDataInteractor<Int>(dispatcher) {
override suspend fun doLoad(): Int = 42
}",
    );

    // Direct subtypes of ISimpleLoadDataInteractor
    let direct = idx
        .subtypes
        .get("ISimpleLoadDataInteractor")
        .expect("ISimpleLoadDataInteractor should have direct subtypes");
    assert_eq!(
        direct.len(),
        1,
        "should have 1 direct subtype (SimpleLoadDataInteractor)"
    );

    // Direct subtypes of SimpleLoadDataInteractor
    let base_subs = idx
        .subtypes
        .get("SimpleLoadDataInteractor")
        .expect("SimpleLoadDataInteractor should have subtypes");
    assert_eq!(base_subs.len(), 2, "should have 2 direct subtypes");
}

#[test]
fn subtypes_multiline_constructor() {
    // Multi-line constructor where supertype is on a continuation line:
    // class Foo(
    //     val x: Int,
    //     val y: String
    // ) : Bar(x) {
    let idx = Indexer::new();
    idx.index_content(&uri("/Base.kt"), "open class Base");
    idx.index_content(
        &uri("/Sub.kt"),
        "\
class Sub(
val x: Int,
val y: String
) : Base() {
fun doStuff() {}
}",
    );
    let subs = idx.subtypes.get("Base").expect("Base subtypes");
    assert_eq!(subs.len(), 1, "Base should have 1 subtype (Sub)");
}

#[test]
fn subtypes_annotation_with_braces() {
    // Annotation on the class declaration that contains `{}`
    // should not stop header collection prematurely.
    let idx = Indexer::new();
    idx.index_content(
        &uri("/Mod.kt"),
        "\
@Module
@Provides({Foo::class, Bar::class})
class FooModule : BaseModule() {
fun provide() {}
}",
    );
    let subs = idx
        .subtypes
        .get("BaseModule")
        .expect("BaseModule should have subtypes");
    assert_eq!(
        subs.len(),
        1,
        "annotation braces should not prevent supertype extraction"
    );
}

#[test]
fn subtypes_survive_cache_roundtrip() {
    // Simulate cache restore: index a file, save its FileData, create a
    // fresh indexer, restore from the saved data, check subtypes populated.
    let idx1 = Indexer::new();
    let u = uri("/Dog.kt");
    idx1.index_content(&u, "class Dog : IAnimal {\n    fun bark() {}\n}");

    // Grab the FileData that index_content produced.
    let data = idx1.files.get(u.as_str()).unwrap().clone();
    assert!(
        idx1.subtypes.get("IAnimal").is_some(),
        "subtypes populated after index_content"
    );

    // Simulate loading from cache into a new indexer.
    let idx2 = Indexer::new();
    let entry = FileCacheEntry {
        mtime_secs: 0,
        file_size: 0,
        content_hash: 42,
        file_data: std::sync::Arc::clone(&data),
        qualified_keys: vec![],
    };
    // Use the pure pipeline: cache_entry_to_file_result → apply_file_result.
    let result = cache_entry_to_file_result(&u, &entry);
    idx2.apply_file_result(&result);

    // subtypes should be populated from cache restore.
    let subs = idx2
        .subtypes
        .get("IAnimal")
        .expect("subtypes should be populated after cache restore");
    assert_eq!(
        subs.len(),
        1,
        "Dog should be a subtype of IAnimal after cache restore"
    );
}

// ── real-world patterns from Moneta/android ──────────────────────────────

#[test]
fn real_sealed_interface_store_state() {
    let idx = Indexer::new();
    idx.index_content(
        &uri("/StoreState.kt"),
        "\
package cz.moneta.smartbanka.common.mvi.store

sealed interface StoreState<out S> : BusinessState {
  data object Uninitialized : StoreState<Nothing>
  data class Ready<S>(val state: S) : StoreState<S>

  fun readyOrNull(): S? {
return when (this) {
  is Ready -> this.state
  Uninitialized -> null
}
  }
}",
    );
    let subs = idx
        .subtypes
        .get("StoreState")
        .expect("StoreState should have subtypes");
    let names: Vec<String> = subs
        .iter()
        .filter_map(|l| {
            idx.file_table
                .url(l.file)
                .and_then(|url| idx.files.get(url.as_str()))
                .and_then(|f| {
                    f.symbols
                        .iter()
                        .find(|s| s.selection_range == l.range)
                        .map(|s| s.name.clone())
                })
        })
        .collect();
    assert!(
        names.contains(&"Uninitialized".to_string()),
        "Uninitialized missing: {names:?}"
    );
    assert!(
        names.contains(&"Ready".to_string()),
        "Ready missing: {names:?}"
    );
    assert_eq!(subs.len(), 2);
}

#[test]
fn real_isimpleloaddatainteractor_chain() {
    let idx = Indexer::new();
    idx.index_content(
        &uri("/IInteractor.kt"),
        "\
package cz.moneta.smartbanka.shared_logic.product
interface IInteractor<Output>",
    );
    idx.index_content(
        &uri("/ISimpleLoadDataInteractor.kt"),
        "\
package cz.moneta.smartbanka.shared_logic.product
interface ISimpleLoadDataInteractor<Output> : IInteractor<Output> {
  suspend fun loadData(): Output
}",
    );
    idx.index_content(
        &uri("/ContactAddressInteractor.kt"),
        "\
package cz.moneta.smartbanka.feature.gold_conversion.model.goldcard
internal class ContactAddressInteractor @Inject constructor(
  private val repo: IGoldConversionRepository,
) : ISimpleLoadDataInteractor<PersonalAddress> {
  override suspend fun loadData(): PersonalAddress =
requireNotNull(repo.contactAddressSetup().contactAddress)
}",
    );
    idx.index_content(
        &uri("/PermanentAddressInteractor.kt"),
        "\
package cz.moneta.smartbanka.feature.gold_conversion.model.goldcard
internal class PermanentAddressInteractor @Inject constructor(
  private val repo: IGoldConversionRepository,
) : ISimpleLoadDataInteractor<PersonalAddress> {
  override suspend fun loadData(): PersonalAddress =
requireNotNull(repo.permanentAddressSetup().permanentAddress)
}",
    );

    // Direct subtypes of ISimpleLoadDataInteractor
    let subs = idx
        .subtypes
        .get("ISimpleLoadDataInteractor")
        .expect("ISimpleLoadDataInteractor should have subtypes");
    assert_eq!(subs.len(), 2, "should find both interactors");

    // ISimpleLoadDataInteractor itself is a subtype of IInteractor
    let iinteractor_subs = idx
        .subtypes
        .get("IInteractor")
        .expect("IInteractor should have subtypes");
    assert_eq!(
        iinteractor_subs.len(),
        1,
        "ISimpleLoadDataInteractor is subtype of IInteractor"
    );
}

// ─── Pure function tests ──────────────────────────────────────────────────

fn make_result(uri_str: &str, pkg: &str, _sym_name: &str, content: &str) -> FileIndexResult {
    let u = Url::parse(uri_str).unwrap();
    let mut result = Indexer::parse_file(&u, content);
    // Ensure package is set for qualified-key tests.
    result.data.package = Some(pkg.to_string());
    result
}

#[test]
fn file_contributions_definitions() {
    let result = make_result(
        "file:///pkg/Foo.kt",
        "com.example",
        "Foo",
        "package com.example\nclass Foo",
    );
    let contrib = super::file_contributions(&result);
    assert!(
        contrib.definitions.contains_key("Foo"),
        "should have Foo in definitions"
    );
    let locs = &contrib.definitions["Foo"];
    assert_eq!(locs.len(), 1);
    assert_eq!(locs[0].uri.as_str(), "file:///pkg/Foo.kt");
}

#[test]
fn file_contributions_qualified_both_keys() {
    // file stem = "Foo", class = "Bar" → both pkg.Bar and pkg.Foo.Bar inserted
    let result = make_result(
        "file:///pkg/Foo.kt",
        "com.example",
        "Bar",
        "package com.example\nclass Bar",
    );
    let contrib = super::file_contributions(&result);
    assert!(
        contrib.qualified.contains_key("com.example.Bar"),
        "pkg.Sym key missing"
    );
    assert!(
        contrib.qualified.contains_key("com.example.Foo.Bar"),
        "pkg.Stem.Sym key missing"
    );
}

#[test]
fn file_contributions_qualified_stem_same_as_sym_no_alias() {
    // file stem = "Foo", class = "Foo" → only pkg.Foo, no pkg.Foo.Foo
    let result = make_result(
        "file:///pkg/Foo.kt",
        "com.example",
        "Foo",
        "package com.example\nclass Foo",
    );
    let contrib = super::file_contributions(&result);
    assert!(
        contrib.qualified.contains_key("com.example.Foo"),
        "pkg.Sym key missing"
    );
    assert!(
        !contrib.qualified.contains_key("com.example.Foo.Foo"),
        "alias should not appear when stem == sym"
    );
}

#[test]
fn stale_keys_includes_both_qualified_aliases() {
    use crate::types::FileData;
    let uri = Url::parse("file:///pkg/Foo.kt").unwrap();
    let mut data = FileData {
        package: Some("com.example".to_string()),
        ..FileData::default()
    };
    let sym = crate::types::SymbolEntry {
        name: "Bar".to_string(),
        kind: tower_lsp::lsp_types::SymbolKind::CLASS,
        visibility: crate::types::Visibility::Public,
        range: Default::default(),
        selection_range: Default::default(),
        detail: String::new(),
        cold: None,
        container: None,
        params: String::new(),
        param_counts: (0, 0),
        trailing_lambda: false,
        deprecated: false,
    };
    data.symbols.push(sym);
    let stale = super::stale_keys_for(&uri, &data);
    assert!(
        stale
            .qualified_keys
            .contains(&"com.example.Bar".to_string()),
        "pkg.Sym missing"
    );
    assert!(
        stale
            .qualified_keys
            .contains(&"com.example.Foo.Bar".to_string()),
        "pkg.Stem.Sym missing"
    );
}

#[test]
fn stale_keys_stem_equals_sym_no_alias() {
    use crate::types::FileData;
    let uri = Url::parse("file:///pkg/Foo.kt").unwrap();
    let mut data = FileData {
        package: Some("com.example".to_string()),
        ..FileData::default()
    };
    let sym = crate::types::SymbolEntry {
        name: "Foo".to_string(),
        kind: tower_lsp::lsp_types::SymbolKind::CLASS,
        visibility: crate::types::Visibility::Public,
        range: Default::default(),
        selection_range: Default::default(),
        detail: String::new(),
        cold: None,
        container: None,
        params: String::new(),
        param_counts: (0, 0),
        trailing_lambda: false,
        deprecated: false,
    };
    data.symbols.push(sym);
    let stale = super::stale_keys_for(&uri, &data);
    assert!(
        stale
            .qualified_keys
            .contains(&"com.example.Foo".to_string()),
        "pkg.Sym missing"
    );
    assert!(
        !stale
            .qualified_keys
            .contains(&"com.example.Foo.Foo".to_string()),
        "alias should not appear"
    );
}

#[test]
fn build_bare_names_sorted_deduped() {
    let defs: DashMap<String, Vec<tower_lsp::lsp_types::Location>> = DashMap::new();
    defs.insert("Zebra".to_string(), vec![]);
    defs.insert("Apple".to_string(), vec![]);
    defs.insert("Apple".to_string(), vec![]); // duplicate key — DashMap replaces
    let names = super::build_bare_names(&defs);
    assert_eq!(names, vec!["Apple", "Zebra"]);
}

// ── apply_workspace_result ────────────────────────────────────────────────

#[test]
fn debug_super_chain() {
    let bar_src = "package com.example\nopen class Bar {\n  open fun doIt() {}\n}\n";
    let foo_src = "package com.example\nimport com.example.Bar\nclass Foo : Bar() {\n  override fun doIt() {\n    super.doIt()\n  }\n}";
    let (_, idx) = indexed("/Bar.kt", bar_src);
    let foo_uri = uri("/Foo.kt");
    idx.index_content(&foo_uri, foo_src);

    let bar_locs = idx.find_definition_qualified("Bar", None, &foo_uri);
    assert!(
        !bar_locs.is_empty(),
        "Bar should resolve via same-package or import"
    );
}

// ── super / this go-to-def TDD tests ──────────────────────────────────────

fn two_file_idx(a_path: &str, a_src: &str, b_path: &str, b_src: &str) -> (Url, Url, Indexer) {
    let (_, idx) = indexed(a_path, a_src);
    let b_uri = uri(b_path);
    idx.index_content(&b_uri, b_src);
    (uri(a_path), b_uri, idx)
}

/// `super` (standalone) resolves to the parent class declaration.
#[test]
fn goto_super_resolves_to_parent_class() {
    let bar_src = "package com.example\nopen class Bar\n";
    let foo_src =
        "package com.example\nclass Foo : Bar() {\n  fun test() {\n    super.toString()\n  }\n}";
    let (bar_uri, foo_uri, idx) = two_file_idx("/Bar.kt", bar_src, "/Foo.kt", foo_src);

    // Simulate `super` keyword lookup: find parent type names, then resolve them.
    let enclosing = idx.enclosing_class_at(&foo_uri, 3);
    assert_eq!(enclosing.as_deref(), Some("Foo"), "enclosing class");

    let locs = idx.find_definition_qualified("Bar", None, &foo_uri);
    assert!(!locs.is_empty(), "super should resolve to Bar");
    assert_eq!(locs[0].uri, bar_uri, "resolved to wrong file");
}

/// `super.method` resolves to the method in the parent class file.
#[test]
fn goto_super_method_resolves_in_parent() {
    let bar_src = "package com.example\nopen class Bar {\n  open fun onCleared() {}\n}\n";
    let foo_src = "package com.example\nclass Foo : Bar() {\n  override fun onCleared() {\n    super.onCleared()\n  }\n}";
    let (bar_uri, foo_uri, idx) = two_file_idx("/Bar.kt", bar_src, "/Foo.kt", foo_src);

    // `super.onCleared` → resolve_qualified("onCleared", "super", foo_uri)
    // should find onCleared defined in Bar.kt, NOT Foo.kt.
    let locs = idx.find_definition_qualified("onCleared", Some("super"), &foo_uri);
    assert!(!locs.is_empty(), "super.onCleared should resolve");
    assert_eq!(
        locs[0].uri, bar_uri,
        "super.onCleared should resolve to Bar.kt, not Foo.kt"
    );
}

/// `this` (standalone) resolves to the enclosing class definition.
#[test]
fn goto_this_resolves_to_enclosing_class() {
    let src = "package com.example\nclass MyClass {\n  fun test() {\n    this.toString()\n  }\n}";
    let (u, idx) = indexed("/MyClass.kt", src);

    let enclosing = idx.enclosing_class_at(&u, 3);
    assert_eq!(
        enclosing.as_deref(),
        Some("MyClass"),
        "enclosing class for this"
    );

    let locs = idx.find_definition_qualified("MyClass", None, &u);
    assert!(!locs.is_empty(), "this should resolve to MyClass");
    assert_eq!(locs[0].uri, u);
}

/// `super.method` where parent is not indexed must NOT resolve to the current
/// class's override (which would be wrong). Should return empty or parent class.
#[test]
fn goto_super_method_no_fallthrough_to_override() {
    // Foo overrides doWork, but Base is NOT indexed.
    // super.doWork should NOT resolve to Foo.kt's override.
    let foo_src = "package com.example\nclass Foo : Base() {\n  override fun doWork() {\n    super.doWork()\n  }\n}";
    let (foo_uri, idx) = indexed("/Foo.kt", foo_src);

    // With super qualifier, result must NOT be in Foo.kt
    let locs = idx.find_definition_qualified("doWork", Some("super"), &foo_uri);
    for loc in &locs {
        assert_ne!(
            loc.uri, foo_uri,
            "super.doWork must not resolve to overriding file"
        );
    }
}

/// `super.method` with multi-line constructor still resolves correctly.
#[test]
fn goto_super_method_multiline_constructor() {
    let bar_src = "package com.example\nopen class Bar {\n  open fun doWork() {}\n}\n";
    let foo_src = "package com.example
class Foo @Inject constructor(
  private val dep: String,
) : Bar() {
  override fun doWork() {
super.doWork()
  }
}";
    let (bar_uri, foo_uri, idx) = two_file_idx("/Bar.kt", bar_src, "/Foo.kt", foo_src);

    // super.doWork at line 5 → should resolve to Bar.kt
    let locs = idx.find_definition_qualified("doWork", Some("super"), &foo_uri);
    assert!(!locs.is_empty(), "super.doWork should resolve");
    assert_eq!(locs[0].uri, bar_uri, "should resolve to Bar.kt");
}

// ── IgnoreMatcher ────────────────────────────────────────────────────────

#[test]
fn ignore_matcher_bare_pattern_matches_any_depth() {
    let root = Path::new("/workspace");
    let m = IgnoreMatcher::new(vec!["bazel-*".into()], root);
    assert!(m.matches(Path::new("bazel-bin/foo.kt")));
    assert!(m.matches(Path::new("sub/bazel-out/bar.kt")));
    assert!(!m.matches(Path::new("src/main.kt")));
}

#[test]
fn ignore_matcher_path_pattern_matches_relative() {
    let root = Path::new("/workspace");
    let m = IgnoreMatcher::new(vec!["third-party/**".into()], root);
    assert!(m.matches(Path::new("third-party/lib/Foo.kt")));
    assert!(!m.matches(Path::new("src/third-party-util.kt")));
}

#[cfg(unix)] // uses Unix absolute paths (/workspace); Windows paths have drive letters
#[test]
fn ignore_matcher_absolute_path_normalized() {
    let root = Path::new("/workspace");
    let m = IgnoreMatcher::new(vec!["/workspace/bazel-bin/**".into()], root);
    assert!(m.matches(Path::new("bazel-bin/foo.kt")));
    assert!(!m.matches(Path::new("src/main.kt")));
}

#[test]
fn ignore_matcher_absolute_outside_root_skipped() {
    let root = Path::new("/workspace");
    // Pattern outside root should be skipped without panic.
    let m = IgnoreMatcher::new(vec!["/other/path/**".into()], root);
    assert!(!m.matches(Path::new("src/main.kt")));
}

#[test]
fn ignore_matcher_empty_patterns() {
    let root = Path::new("/workspace");
    let m = IgnoreMatcher::new(vec![], root);
    assert!(m.is_empty());
    assert!(!m.matches(Path::new("src/main.kt")));
}

// ── E2E: ignorePatterns excludes files from the live index ───────────────

/// Full indexing pipeline: build a real temp workspace, set ignore patterns,
/// run `index_workspace_full`, and verify ignored symbols are absent.
#[tokio::test]
async fn e2e_ignore_patterns_excludes_symbols() {
    let dir = tempfile::TempDir::new().expect("create tempdir");
    let root = dir.path();

    // Opt out of real external sources to avoid scanning ~/.kmp-lsp/sources.
    std::fs::write(root.join("workspace.json"), r#"{"sourcePaths":[]}"#).unwrap();

    // Normal source file.
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(
        root.join("src/Main.kt"),
        "package com.example\nclass MainClass {\n    fun hello(): String = \"world\"\n}\n",
    )
    .unwrap();

    // File inside a directory that should be ignored.
    std::fs::create_dir_all(root.join("bazel-bin/src")).unwrap();
    std::fs::write(
        root.join("bazel-bin/src/Generated.kt"),
        "package com.generated\nclass BazelGenerated {\n    fun run(): Int = 42\n}\n",
    )
    .unwrap();

    let indexer = Arc::new(Indexer::new());
    let (event_tx, event_rx) = tokio::sync::mpsc::channel(16);
    let (completion_tx, completion_rx) = tokio::sync::oneshot::channel();
    let actor =
        crate::workspace::Actor::new(Arc::clone(&indexer), Arc::new(NoopReporter), event_rx, None);
    tokio::spawn(actor.run());
    event_tx
        .send(crate::workspace::Event::Initialize {
            config: crate::workspace::Config {
                root: root.to_path_buf(),
                explicit_source_paths: Vec::new(),
                ignore_patterns: vec!["bazel-bin/**".to_owned()],
                jar_paths: Vec::new(),
                pin_workspace: false,
            },
            completion_tx: Some(completion_tx),
        })
        .await
        .unwrap();
    completion_rx.await.unwrap();

    assert!(
        indexer.definitions.contains_key("MainClass"),
        "MainClass (in src/) must be indexed"
    );
    assert!(
        !indexer.definitions.contains_key("BazelGenerated"),
        "BazelGenerated (in bazel-bin/) must be excluded by ignorePatterns"
    );
}

/// Bare pattern without path separator should exclude at any depth.
#[tokio::test]
async fn e2e_ignore_patterns_bare_pattern_any_depth() {
    let dir = tempfile::TempDir::new().expect("create tempdir");
    let root = dir.path();

    // Opt out of real external sources to avoid scanning ~/.kmp-lsp/sources.
    std::fs::write(root.join("workspace.json"), r#"{"sourcePaths":[]}"#).unwrap();

    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(
        root.join("src/Keep.kt"),
        "package com.example\nclass KeepMe\n",
    )
    .unwrap();

    // Bare pattern "third-party" — should match nested dir at any depth.
    std::fs::create_dir_all(root.join("modules/third-party/lib")).unwrap();
    std::fs::write(
        root.join("modules/third-party/lib/Vendor.kt"),
        "package com.vendor\nclass VendorClass\n",
    )
    .unwrap();

    let indexer = Arc::new(Indexer::new());
    let (event_tx, event_rx) = tokio::sync::mpsc::channel(16);
    let (completion_tx, completion_rx) = tokio::sync::oneshot::channel();
    let actor =
        crate::workspace::Actor::new(Arc::clone(&indexer), Arc::new(NoopReporter), event_rx, None);
    tokio::spawn(actor.run());
    event_tx
        .send(crate::workspace::Event::Initialize {
            config: crate::workspace::Config {
                root: root.to_path_buf(),
                explicit_source_paths: Vec::new(),
                ignore_patterns: vec!["third-party".to_owned()],
                jar_paths: Vec::new(),
                pin_workspace: false,
            },
            completion_tx: Some(completion_tx),
        })
        .await
        .unwrap();
    completion_rx.await.unwrap();

    assert!(
        indexer.definitions.contains_key("KeepMe"),
        "KeepMe must be indexed"
    );
    assert!(
        !indexer.definitions.contains_key("VendorClass"),
        "VendorClass (under third-party/) must be excluded"
    );
}

// ── last_ident_in ────────────────────────────────────────────────────────

#[test]
fn last_ident_in_simple() {
    assert_eq!(crate::indexer::last_ident_in("foo.barBaz"), "barBaz");
}
#[test]
fn last_ident_in_whole_string() {
    assert_eq!(crate::indexer::last_ident_in("identifier"), "identifier");
}
#[test]
fn last_ident_in_empty() {
    assert_eq!(crate::indexer::last_ident_in(""), "");
}
#[test]
fn last_ident_in_no_ident() {
    assert_eq!(crate::indexer::last_ident_in("foo.bar("), "");
}
#[test]
fn last_ident_in_with_spaces() {
    assert_eq!(crate::indexer::last_ident_in("  someIdent"), "someIdent");
}

// ── Lambda `it` inference: method chain + plain-fn RHS ───────────────────
//
// These tests mirror the real-world patterns that triggered regression fixes:
//   1. `result.availableBanks.firstOrNull { it }` where `result` comes from
//      a plain function call (`val result = getConnectedAccounts(isRefresh)`)
//   2. `getAccountList(isRefresh).joinAllAccounts().firstOrNull { it }` —
//      method chain; guard must NOT infer from the first segment's return type

#[test]
fn it_infer_result_field_firstornull() {
    // Models:
    //   data class MultibankingBank(val code: String, val name: String)
    //   data class ConnectedAccountsResponse(val availableBanks: MutableList<MultibankingBank>)
    //   fun getConnectedAccounts(isRefresh: Boolean): ConnectedAccountsResponse
    //
    // Usage:
    //   val result = getConnectedAccounts(isRefresh)
    //   result.availableBanks.firstOrNull { it.code == "X" }
    //                                       ^^ should resolve to MultibankingBank
    let src = concat!(
        "data class MultibankingBank(val code: String, val name: String)\n", // 0
        "data class ConnectedAccountsResponse(\n",                           // 1
        "  val availableBanks: MutableList<MultibankingBank> = mutableListOf(),\n", // 2
        ")\n",                                                               // 3
        "fun getConnectedAccounts(isRefresh: Boolean): ConnectedAccountsResponse {}\n", // 4
        "fun use(isRefresh: Boolean) {\n",                                   // 5
        "  val result = getConnectedAccounts(isRefresh)\n",                  // 6
        "  result.availableBanks.firstOrNull { it.code == \"X\" }\n",        // 7
        "}\n",                                                               // 8
    );
    let (u, idx) = indexed("/ConnectedAccounts.kt", src);
    // `it` is on line 7, inside the firstOrNull lambda body
    let result = idx.infer_lambda_param_type_at("it", &u, Position::new(7, 38));
    assert_eq!(result.as_deref(), Some("MultibankingBank"),
        "it inside firstOrNull on a field of plain-fn result should be MultibankingBank, got: {result:?}");
}

#[test]
fn it_infer_method_chain_firstornull() {
    // Models:
    //   data class Account(val accountId: String)
    //   class AccountList
    //   fun getAccountList(isRefresh: Boolean): AccountList
    //   fun AccountList.joinAllAccounts(): List<Account>
    //
    // Usage:
    //   var account = getAccountList(isRefresh).joinAllAccounts().firstOrNull { it.accountId == id }
    //                                                                           ^^ should resolve to Account
    let src = concat!(
        "data class Account(val accountId: String)\n",                               // 0
        "class AccountList\n",                                                        // 1
        "fun getAccountList(isRefresh: Boolean): AccountList {}\n",                   // 2
        "fun AccountList.joinAllAccounts(): List<Account> {}\n",                      // 3
        "fun use(isRefresh: Boolean, id: String) {\n",                               // 4
        "  var account = getAccountList(isRefresh).joinAllAccounts().firstOrNull { it.accountId == id }\n", // 5
        "}\n",                                                                        // 6
    );
    let (u, idx) = indexed("/AccountChain.kt", src);
    // `it` is on line 5 at col 74 (0-indexed), inside the firstOrNull lambda
    let result = idx.infer_lambda_param_type_at("it", &u, Position::new(5, 74));
    assert_eq!(
        result.as_deref(),
        Some("Account"),
        "it inside method-chain firstOrNull should be Account, got: {result:?}"
    );
}

#[test]
fn account_var_type_not_inferred_from_wrong_chain_segment() {
    // Regression guard: `var account = getAccountList(...).joinAllAccounts().firstOrNull { }`
    // The plain-fn fallback must NOT pick getAccountList's return type (AccountList) for `account`.
    // infer_variable_type_raw for `account` should return None (can't trace the full chain)
    // rather than AccountList or some wrong type.
    let src = concat!(
        "data class Account(val accountId: String)\n",                               // 0
        "class AccountList\n",                                                        // 1
        "fun getAccountList(isRefresh: Boolean): AccountList {}\n",                   // 2
        "fun AccountList.joinAllAccounts(): List<Account> {}\n",                      // 3
        "fun use(isRefresh: Boolean, id: String) {\n",                               // 4
        "  var account = getAccountList(isRefresh).joinAllAccounts().firstOrNull { it.accountId == id }\n", // 5
        "  account\n",                                                                // 6
        "}\n",                                                                        // 7
    );
    let (u, idx) = indexed("/AccountChain.kt", src);
    // Hover on `account` (line 6). The variable's inferred type must not be "AccountList"
    // (regression: plain-fn fallback was picking the first segment).
    let inferred = crate::resolver::infer::infer_variable_type_raw(&idx, "account", &u);
    // We accept None (couldn't trace chain) OR the correct type.
    // We reject "AccountList" — that was the regression.
    if let Some(ref t) = inferred {
        assert!(
            !t.contains("AccountList"),
            "inferred type for `account` must not be AccountList (regression), got: {t}"
        );
    }
}

#[test]
fn lambda_param_dotted_nested_class_chain() {
    // End-to-end: `resultState.value.getOrNull()?.also { familyAccount -> }`
    // where resultState: ResultState.Success<Optional<FamilyAccount>>
    // Success has `val value: T`, Optional has `fun getOrNull(): T?`
    let idx = Indexer::new();
    let result_state_uri = uri("/ResultState.kt");
    idx.index_content(
        &result_state_uri,
        concat!(
            "package com.example\n",
            "sealed class ResultState<out T> {\n",
            "    data class Success<out T>(val value: T) : ResultState<T>()\n",
            "}\n",
        ),
    );
    let optional_uri = uri("/Optional.kt");
    idx.index_content(
        &optional_uri,
        concat!(
            "package com.example\n",
            "class Optional<out T>(private val value: T?) {\n",
            "    fun getOrNull(): T? = value\n",
            "}\n",
        ),
    );
    let vm_uri = uri("/FamilyViewModel.kt");
    idx.index_content(
        &vm_uri,
        concat!(
            "package com.example\n",
            "class FamilyAccount(val name: String)\n",
            "class FamilyViewModel {\n",
            "    private fun oneYearOlder(resultState: ResultState.Success<Optional<FamilyAccount>>) {\n",
            "        resultState.value.getOrNull()?.also { familyAccount ->\n",
            "            familyAccount.name\n",
            "        }\n",
            "    }\n",
            "}\n",
        ),
    );
    // Cursor on `familyAccount` at line 5 (0-based), col inside the lambda body
    let _col = "            ".len() as u32;

    // Step 1: find_var_type("resultState") should resolve the function param
    let var_type = crate::resolver::infer::infer_variable_type_raw(&idx, "resultState", &vm_uri);
    assert_eq!(
        var_type.as_deref(),
        Some("ResultState.Success<Optional<FamilyAccount>>"),
        "step1: resultState type"
    );

    // Step 2: find_field_type_in_class("Success", "value") should return "T"
    let field_type =
        crate::resolver::infer::find_field_type_in_class(&idx, "Success", "value", &vm_uri);
    assert_eq!(
        field_type
            .map(|(field_type, _declaring_uri)| field_type)
            .as_deref(),
        Some("T"),
        "step2: raw field type"
    );

    // Step 3: find_method_return_type("Optional", "getOrNull") returns "T" (? stripped by extract_type_with_generics)
    let method_ret =
        crate::resolver::infer::find_method_return_type(&idx, "Optional", "getOrNull", None);
    assert_eq!(
        method_ret.as_deref(),
        Some("T"),
        "step3: method return type (? stripped)"
    );

    // Step 4: Success type_params = ["T"]
    let success_params: Vec<String> = idx
        .definitions
        .get("Success")
        .and_then(|locs| {
            for loc in locs.iter() {
                let url = idx.file_table.url(loc.file)?;
                if let Some(data) = idx.files.get(url.as_str()) {
                    if let Some(sym) = data.symbols.iter().find(|s| s.name == "Success") {
                        return Some(sym.type_params().to_vec());
                    }
                }
            }
            None
        })
        .unwrap_or_default();
    assert_eq!(success_params, vec!["T"], "step4: Success type params");

    // Step 5: Optional type_params = ["T"]
    let optional_params: Vec<String> = idx
        .definitions
        .get("Optional")
        .and_then(|locs| {
            for loc in locs.iter() {
                let url = idx.file_table.url(loc.file)?;
                if let Some(data) = idx.files.get(url.as_str()) {
                    if let Some(sym) = data.symbols.iter().find(|s| s.name == "Optional") {
                        return Some(sym.type_params().to_vec());
                    }
                }
            }
            None
        })
        .unwrap_or_default();
    assert_eq!(optional_params, vec!["T"], "step5: Optional type params");

    // Final: full inference
    let col = "            ".len() as u32;
    let result = idx.infer_lambda_param_type_at("familyAccount", &vm_uri, Position::new(5, col));
    assert_eq!(
        result.as_deref(),
        Some("FamilyAccount"),
        "lambda param in dotted nested class chain should resolve to FamilyAccount, got: {result:?}"
    );
}

#[test]
fn find_var_type_resolves_a_chained_call_initializer_via_cst_fallback() {
    // `val local = this.userData` -- a chained (nav_expr) receiver that the
    // line-based heuristics in infer_variable_type_raw explicitly reject
    // (parser.rs's nav_expr_receiver_field rejects `this`/`super` receivers).
    // Only the CST-aware fallback (infer_variable_type_from_cst) can type this.
    let idx = Indexer::new();
    let repo_uri = uri("/Repository.kt");
    idx.index_content(
        &repo_uri,
        concat!(
            "package com.example\n",
            "data class UserData(val shouldHideOnboarding: Boolean)\n",
            "class Repository {\n",
            "    val userData: UserData = TODO()\n",
            "    fun use() {\n",
            "        val local = this.userData\n",
            "        val hasOnboarded = local.shouldHideOnboarding\n",
            "    }\n",
            "}\n",
        ),
    );
    idx.store_live_tree(
        &repo_uri,
        concat!(
            "package com.example\n",
            "data class UserData(val shouldHideOnboarding: Boolean)\n",
            "class Repository {\n",
            "    val userData: UserData = TODO()\n",
            "    fun use() {\n",
            "        val local = this.userData\n",
            "        val hasOnboarded = local.shouldHideOnboarding\n",
            "    }\n",
            "}\n",
        ),
    );

    let var_type = idx.find_var_type("local", &repo_uri);
    assert_eq!(
        var_type.as_deref(),
        Some("UserData"),
        "find_var_type must resolve a chained (this.userData-style) initializer \
         via the CST fallback when the line heuristic can't -- got {var_type:?}"
    );
}

#[test]
fn lambda_param_dotted_nested_class_chain_with_stdlib() {
    // Same as above but with stdlib sources indexed (simulates post-indexing state)
    let idx = Indexer::new();
    let result_state_uri = uri("/ResultState.kt");
    idx.index_content(
        &result_state_uri,
        concat!(
            "package com.example\n",
            "sealed class ResultState<out T> {\n",
            "    data class Success<out T>(val value: T) : ResultState<T>()\n",
            "}\n",
        ),
    );
    let optional_uri = uri("/Optional.kt");
    idx.index_content(
        &optional_uri,
        concat!(
            "package com.example\n",
            "class Optional<out T>(private val value: T?) {\n",
            "    fun getOrNull(): T? = value\n",
            "}\n",
        ),
    );
    // Index stdlib scope functions — after full indexing these exist
    let stdlib_uri = uri("/stdlib/Standard.kt");
    idx.index_content(
        &stdlib_uri,
        concat!(
            "package kotlin\n",
            "public inline fun <T> T.also(block: (T) -> Unit): T { block(this); return this }\n",
            "public inline fun <T> T.let(block: (T) -> T): T = block(this)\n",
            "public inline fun <T, R> T.run(block: T.() -> R): R = block()\n",
        ),
    );
    // Index kotlin.collections extensions — getOrNull might exist here too
    let collections_uri = uri("/stdlib/Collections.kt");
    idx.index_content(
        &collections_uri,
        concat!(
            "package kotlin.collections\n",
            "public fun <T> List<T>.getOrNull(index: Int): T? = if (index in indices) get(index) else null\n",
        ),
    );
    let vm_uri = uri("/FamilyViewModel.kt");
    idx.index_content(
        &vm_uri,
        concat!(
            "package com.example\n",
            "class FamilyAccount(val name: String)\n",
            "class FamilyViewModel {\n",
            "    private fun oneYearOlder(resultState: ResultState.Success<Optional<FamilyAccount>>) {\n",
            "        resultState.value.getOrNull()?.also { familyAccount ->\n",
            "            familyAccount.name\n",
            "        }\n",
            "    }\n",
            "}\n",
        ),
    );
    let col = "            ".len() as u32;
    let result = idx.infer_lambda_param_type_at("familyAccount", &vm_uri, Position::new(5, col));
    assert_eq!(
        result.as_deref(),
        Some("FamilyAccount"),
        "with stdlib indexed, lambda param should still resolve to FamilyAccount, got: {result:?}"
    );
}

#[test]
fn inline_lambda_first_arg_not_trailing() {
    // Factory pattern: create(arg, { it }, { it }, { it })
    // First inline lambda's `it` should be the 2nd param type, not the receiver type.
    let src = concat!(
        "class DepositAccountResult\n",                              // 0
        "class SheetState\n",                                        // 1
        "class DepositAccountReducer {\n",                           // 2
        "  class Factory {\n",                                       // 3
        "    fun create(\n",                                         // 4
        "      deposit: String,\n",                                  // 5
        "      mapper1: (DepositAccountResult) -> SheetState,\n",    // 6
        "      mapper2: (DepositAccountResult) -> SheetState,\n",    // 7
        "      mapper3: (DepositAccountResult) -> SheetState\n",     // 8
        "    ): DepositAccountReducer = TODO()\n",                   // 9
        "  }\n",                                                     // 10
        "}\n",                                                       // 11
        "class Vm {\n",                                              // 12
        "  private val factory = DepositAccountReducer.Factory()\n", // 13
        "  private val reducer by lazy {\n",                         // 14
        "    factory.create(\"dep\", {\n",                           // 15
        "      it.toString()\n",                                     // 16
        "    }, {\n",                                                // 17
        "      it.toString()\n",                                     // 18
        "    }, {\n",                                                // 19
        "      it.toString()\n",                                     // 20
        "    })\n",                                                  // 21
        "  }\n",                                                     // 22
        "}\n",                                                       // 23
    );
    let (u, idx) = indexed("/Vm.kt", src);
    // First lambda: line 16, col 6 (at `it`)
    let r1 = idx.infer_lambda_param_type_at("it", &u, Position::new(16, 6));
    assert_eq!(
        r1.as_deref(),
        Some("DepositAccountResult"),
        "first inline lambda it should be DepositAccountResult, got: {r1:?}"
    );
}

#[test]
fn inline_lambda_receiver_aware_disambiguates_create() {
    // When multiple classes have `create`, receiver-aware lookup picks the right one.
    let src = concat!(
        "class DepositAccountResult\n",
        "class OtherResult\n",
        "class OtherFactory {\n",
        "  fun create(mapper: (OtherResult) -> String): String = TODO()\n",
        "}\n",
        "class DepositAccountReducer {\n",
        "  class Factory {\n",
        "    fun create(\n",
        "      deposit: String,\n",
        "      mapper: (DepositAccountResult) -> String\n",
        "    ): DepositAccountReducer = TODO()\n",
        "  }\n",
        "}\n",
        "class Vm {\n",
        "  private val factory = DepositAccountReducer.Factory()\n",
        "  private val reducer by lazy {\n",
        "    factory.create(\"dep\", {\n",
        "      it.toString()\n",
        "    })\n",
        "  }\n",
        "}\n",
    );
    let (u, idx) = indexed("/Vm.kt", src);
    // `it` on line 17 (0-indexed), col 6
    let r = idx.infer_lambda_param_type_at("it", &u, Position::new(17, 6));
    assert_eq!(
        r.as_deref(),
        Some("DepositAccountResult"),
        "receiver-aware lookup should pick Factory.create, not OtherFactory.create: {r:?}"
    );
}

#[test]
fn inline_lambda_also_on_chain_resolves_it() {
    // `x.foo()?.bar?.also { it }` — `it` should be type of `bar`
    let src = concat!(
        "class Account { val accountId: String = \"\" }\n",
        "class RegularAccount { val account: Account = Account() }\n",
        "class Vm {\n",
        "  fun run(items: List<RegularAccount>) {\n",
        "    items.firstOrNull()?.account?.accountId?.also {\n",
        "      println(it)\n",
        "    }\n",
        "  }\n",
        "}\n",
    );
    let (u, idx) = indexed("/Vm.kt", src);
    // `it` on line 5 (0-indexed), col 14
    let r = idx.infer_lambda_param_type_at("it", &u, Position::new(5, 14));
    assert_eq!(
        r.as_deref(),
        Some("String"),
        "it inside .also on ?.accountId chain should be String: {r:?}"
    );
}

#[test]
fn inline_lambda_also_nested_in_outer_lambda() {
    // Nested lambda: outer collectEmit { ... inner .also { it } }
    let src = concat!(
        "class Account { val accountId: String = \"\" }\n",
        "class RegularAccount { val account: Account = Account() }\n",
        "class Flow<T> {\n",
        "  fun collect(action: (T) -> Unit) {}\n",
        "}\n",
        "class Vm {\n",
        "  fun run(flow: Flow<List<RegularAccount>>) {\n",
        "    flow.collect {\n",
        "      it.firstOrNull()?.account?.accountId?.also {\n",
        "        println(it)\n",
        "      }\n",
        "    }\n",
        "  }\n",
        "}\n",
    );
    let (u, idx) = indexed("/Vm.kt", src);
    // inner `it` on line 9 (println(it)), col 16
    let r = idx.infer_lambda_param_type_at("it", &u, Position::new(9, 16));
    assert_eq!(
        r.as_deref(),
        Some("String"),
        "inner it inside .also nested in collect lambda should be String: {r:?}"
    );
}

#[test]
fn cst_named_lambda_param_scope_fun_substitutes_receiver() {
    // Regression: CST path returned raw `T` from stdlib `let` signature
    // instead of substituting with the receiver's concrete type.
    let idx = Indexer::new();
    let stdlib_uri = uri("/stdlib/Standard.kt");
    idx.index_content(
        &stdlib_uri,
        concat!(
            "package kotlin\n",
            "public inline fun <T, R> T.let(block: (T) -> R): R = block(this)\n",
            "public inline fun <T> T.also(block: (T) -> Unit): T { block(this); return this }\n",
        ),
    );
    let src = concat!(
        "class SalesPointId(val value: String)\n",
        "class Foo {\n",
        "    val salesPointId: SalesPointId? = null\n",
        "    fun test() {\n",
        "        salesPointId?.let { spId ->\n",
        "            spId.value\n",
        "        }\n",
        "    }\n",
        "}\n",
    );
    let vm_uri = uri("/Foo.kt");
    idx.index_content(&vm_uri, src);
    // Store live tree so the CST path is exercised
    idx.store_live_tree(&vm_uri, src);
    let col = "            ".len() as u32;
    let result = idx.infer_lambda_param_type_at("spId", &vm_uri, Position::new(5, col));
    assert_eq!(
        result.as_deref(),
        Some("SalesPointId"),
        "CST path should substitute T with receiver type for .let, got: {result:?}"
    );
}

// ── Synthetic enum members ───────────────────────────────────────────────────

#[test]
fn synthetic_enum_entries_field_type() {
    let (_, idx) = indexed("/Color.kt", "enum class Color { RED, GREEN, BLUE }");
    let ty = idx.find_field_type("Color", "entries", &uri("/Color.kt"));
    assert_eq!(ty.map(|(t, _)| t).as_deref(), Some("List<Color>"));
}

#[test]
fn synthetic_enum_name_field_type() {
    let (_, idx) = indexed("/Color.kt", "enum class Color { RED, GREEN, BLUE }");
    let ty = idx.find_field_type("Color", "name", &uri("/Color.kt"));
    assert_eq!(ty.map(|(t, _)| t).as_deref(), Some("String"));
}

#[test]
fn synthetic_enum_ordinal_field_type() {
    let (_, idx) = indexed("/Color.kt", "enum class Color { RED, GREEN, BLUE }");
    let ty = idx.find_field_type("Color", "ordinal", &uri("/Color.kt"));
    assert_eq!(ty.map(|(t, _)| t).as_deref(), Some("Int"));
}

#[test]
fn synthetic_enum_values_method() {
    let (_, idx) = indexed("/Color.kt", "enum class Color { RED, GREEN, BLUE }");
    let ty = idx.find_method_return_type_for_type("Color", "values", &uri("/Color.kt"));
    assert_eq!(ty.as_deref(), Some("Array<Color>"));
}

#[test]
fn synthetic_enum_valueof_method() {
    let (_, idx) = indexed("/Color.kt", "enum class Color { RED, GREEN, BLUE }");
    let ty = idx.find_method_return_type_for_type("Color", "valueOf", &uri("/Color.kt"));
    assert_eq!(ty.as_deref(), Some("Color"));
}

#[test]
fn synthetic_not_applied_to_non_enum() {
    let (_, idx) = indexed("/Foo.kt", "class Foo { val entries: String = \"\" }");
    let ty = idx.find_field_type("Foo", "entries", &uri("/Foo.kt"));
    // Should resolve from actual source, not synthetic
    assert_ne!(ty.map(|(t, _)| t).as_deref(), Some("List<Foo>"));
}

#[test]
fn nullable_let_chain_it_type_resolves() {
    // Multi-line ?.let chain — `it` inside each lambda should get a type.
    //
    // Line 0: class IFamilySettings { var familyCreationDate: Long? = null }
    // Line 1: fun currentTimeMillis(): Long = 0L
    // Line 2: fun toMillis(days: Int): Long = 0L
    // Line 3: fun test(settings: IFamilySettings) {
    // Line 4:   val result = settings.familyCreationDate
    // Line 5:     ?.let {
    // Line 6:       if (it == 0L) currentTimeMillis().also {
    // Line 7:         settings.familyCreationDate = it
    // Line 8:       } else it
    // Line 9:     }
    // Line 10:    ?.let { currentTimeMillis() - it }
    // Line 11:    ?.let { it > toMillis(2) } ?: false
    // Line 12: }
    let src = concat!(
        "class IFamilySettings { var familyCreationDate: Long? = null }\n", // 0
        "fun currentTimeMillis(): Long = 0L\n",                             // 1
        "fun toMillis(days: Int): Long = 0L\n",                             // 2
        "fun test(settings: IFamilySettings) {\n",                          // 3
        "  val result = settings.familyCreationDate\n",                     // 4
        "    ?.let {\n",                                                    // 5
        "      if (it == 0L) currentTimeMillis().also {\n",                 // 6
        "        settings.familyCreationDate = it\n",                       // 7
        "      } else it\n",                                                // 8
        "    }\n",                                                          // 9
        "    ?.let { currentTimeMillis() - it }\n",                         // 10
        "    ?.let { it > toMillis(2) } ?: false\n",                        // 11
        "}\n",                                                              // 12
    );
    let (u, idx) = indexed("/chain.kt", src);
    idx.store_live_tree(&u, src);

    // Line 6: `it` inside first ?.let — should be Long (from familyCreationDate)
    let r6 = idx.infer_lambda_param_type_at("it", &u, Position::new(6, 10));
    assert_eq!(
        r6.as_deref(),
        Some("Long"),
        "it in first ?.let lambda should be Long: {r6:?}"
    );

    // Line 10: `it` inside second ?.let — result of first ?.let is Long?
    let r10 = idx.infer_lambda_param_type_at("it", &u, Position::new(10, 37));
    assert_eq!(
        r10.as_deref(),
        Some("Long"),
        "it in second ?.let lambda should be Long: {r10:?}"
    );

    // Line 11: `it` inside third ?.let — result of subtraction is Long
    let r11 = idx.infer_lambda_param_type_at("it", &u, Position::new(11, 12));
    assert_eq!(
        r11.as_deref(),
        Some("Long"),
        "it in third ?.let lambda should be Long: {r11:?}"
    );
}

#[test]
fn function_call_dot_let_named_param_resolves() {
    // `childCategory(child).let { categoryAge -> ... }` — categoryAge should get the
    // return type of childCategory(), not generic T from indexed `let`.
    // childCategory is a member function of the enclosing class.
    let src = concat!(
        "class Child { val ownerAge: Int = 0 }\n",              // 0
        "fun <T, R> T.let(block: (T) -> R): R = block(this)\n", // 1
        "class ShowChildNewTipsInteractor {\n",                 // 2
        "  fun childCategory(child: Child): Int = 0\n",         // 3
        "  fun test(child: Child) {\n",                         // 4
        "    childCategory(child)\n",                           // 5
        "      .let { categoryAge ->\n",                        // 6
        "        categoryAge + 1\n",                            // 7
        "      }\n",                                            // 8
        "  }\n",                                                // 9
        "}\n",                                                  // 10
    );
    let (u, idx) = indexed("/fn_call_let.kt", src);
    idx.store_live_tree(&u, src);

    // Line 7: `categoryAge` inside .let — should be Int (return type of childCategory)
    let r = idx.infer_lambda_param_type_at("categoryAge", &u, Position::new(7, 8));
    assert_eq!(
        r.as_deref(),
        Some("Int"),
        "categoryAge in .let after member function call should be Int: {r:?}"
    );
}

// ── named argument completions ────────────────────────────────────────────────

/// Index `src` and install a live tree so `call_info_at` works during completions.
/// Mirrors `setup_with_live_lines` from `signature_help_tests.rs`.
fn indexed_with_live(path: &str, src: &str) -> (Url, Indexer) {
    let (u, idx) = indexed(path, src);
    idx.store_live_tree(&u, src);
    (u, idx)
}

/// Col of the character immediately after the `(` that follows `fn_name` on `line_no` of `src`.
fn col_after_call_paren(src: &str, line_no: usize, fn_name: &str) -> u32 {
    let line = src.lines().nth(line_no).expect("line out of range");
    let needle = format!("{fn_name}(");
    let pos = line
        .find(&needle)
        .unwrap_or_else(|| panic!("no `{needle}` on line"));
    (pos + needle.len()) as u32
}

#[test]
fn named_arg_completion_top_level_fn() {
    // line 0: "package com.example"
    // line 1: "fun greet(name: String, age: Int) {}"
    // line 2: "fun main() {"
    // line 3: "    greet()"   ← cursor just after `(`
    // line 4: "}"
    let src =
        "package com.example\nfun greet(name: String, age: Int) {}\nfun main() {\n    greet()\n}\n";
    let (u, idx) = indexed_with_live("/Named.kt", src);

    let col = col_after_call_paren(src, 3, "greet");
    let (items, _) =
        crate::features::completion::run_completions(&idx, &u, Position::new(3, col), false);
    let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();

    assert!(
        labels.contains(&"name ="),
        "named arg `name =` missing; got: {labels:?}"
    );
    assert!(
        labels.contains(&"age ="),
        "named arg `age =` missing; got: {labels:?}"
    );
}

#[test]
fn named_arg_completion_all_params_present() {
    // line 0: "package com.example"
    // line 1: "fun show(title: String, subtitle: String, count: Int) {}"
    // line 2: "fun use() { show() }"   ← cursor just after `(`
    let src = "package com.example\nfun show(title: String, subtitle: String, count: Int) {}\nfun use() { show() }\n";
    let (u, idx) = indexed_with_live("/Filter.kt", src);

    let col = col_after_call_paren(src, 2, "show");
    let (items, _) =
        crate::features::completion::run_completions(&idx, &u, Position::new(2, col), false);
    let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();

    assert!(labels.contains(&"title ="), "title = missing; {labels:?}");
    assert!(
        labels.contains(&"subtitle ="),
        "subtitle = missing; {labels:?}"
    );
    assert!(labels.contains(&"count ="), "count = missing; {labels:?}");
}

#[test]
fn named_arg_completion_insert_text_has_space() {
    // line 0: "package com.example"
    // line 1: "fun create(id: Int) {}"
    // line 2: "fun use() { create() }"  ← cursor just after `(`
    let src = "package com.example\nfun create(id: Int) {}\nfun use() { create() }\n";
    let (u, idx) = indexed_with_live("/InsertText.kt", src);

    let col = col_after_call_paren(src, 2, "create");
    let (items, _) =
        crate::features::completion::run_completions(&idx, &u, Position::new(2, col), false);

    let item = items
        .iter()
        .find(|i| i.label == "id =")
        .expect("id = item not found");
    assert_eq!(
        item.insert_text.as_deref(),
        Some("id = "),
        "insert_text should end with space"
    );
}

// ── Signature help: no-closing-paren fallback ──────────────────────────────

#[test]
fn sig_help_no_closing_paren_text_fallback() {
    use crate::features::signature_help::compute_signature_help;
    // No closing `)` — CST can't build call_expression; text fallback must kick in.
    let src =
        "fun greet(name: String, age: Int) {}\nfun main() {\n    greet(name = \"Alice\", \n}\n";
    let (u, idx) = indexed_with_live("/SigNoClose.kt", src);
    let line2 = src.lines().nth(2).unwrap();
    let col = line2.len() as u32;
    let sh = compute_signature_help(&u, Position::new(2, col), &idx);
    assert!(
        sh.is_some(),
        "signature help must work even without closing paren"
    );
    let sh = sh.unwrap();
    assert_eq!(sh.signatures[0].label, "greet(name: String, age: Int)");
    // One named arg filled ("Alice"), cursor is after `,` → active_param 1
    assert_eq!(sh.active_parameter, Some(1));
}

#[test]
fn sig_help_no_closing_paren_first_param() {
    use crate::features::signature_help::compute_signature_help;
    // Cursor right after `(` — no args yet, no closing `)`.
    let src = "fun greet(name: String, age: Int) {}\nfun main() {\n    greet(\n}\n";
    let (u, idx) = indexed_with_live("/SigNoClose2.kt", src);
    let line2 = src.lines().nth(2).unwrap();
    let col = line2.len() as u32;
    let sh = compute_signature_help(&u, Position::new(2, col), &idx);
    assert!(sh.is_some(), "signature help must trigger right after (");
    assert_eq!(sh.unwrap().active_parameter, Some(0));
}

// ── Signature help: outer-call fallback when inner sig not found ────────────

#[test]
fn sig_help_outer_call_fallback_for_nested_stdlib() {
    use crate::features::signature_help::compute_signature_help;
    // Cursor inside `setOf()` — setOf is stdlib/unresolved, so outer UserData sig must show.
    let src = concat!(
        "data class UserData(\n",
        "    val bookmarkedNewsResources: Set<String> = emptySet(),\n",
        "    val followedTopics: Set<String> = emptySet(),\n",
        ")\n",
        "fun test() {\n",
        "    UserData(bookmarkedNewsResources = setOf(),  )\n",
        "}\n",
    );
    let (u, idx) = indexed_with_live("/UserData.kt", src);
    let call_line = src.lines().nth(5).unwrap();
    // Cursor inside `setOf(|)` — setOf signature not resolvable
    let col = (call_line.find("setOf(").unwrap() + "setOf(".len()) as u32;
    let sh = compute_signature_help(&u, Position::new(5, col), &idx);
    assert!(
        sh.is_some(),
        "outer-call fallback must provide UserData signature"
    );
    let label = &sh.unwrap().signatures[0].label;
    assert!(
        label.contains("UserData") || label.contains("bookmarkedNewsResources"),
        "expected UserData signature, got: {label}"
    );
}

#[test]
fn named_arg_completion_data_class_constructor() {
    use crate::features::signature_help::compute_signature_help;
    use crate::features::traits::LiveTreeAccess;
    let src = concat!(
        "data class UserData(\n",
        "    val bookmarkedNewsResources: Set<String> = emptySet(),\n",
        "    val followedTopics: Set<String> = emptySet(),\n",
        ")\n",
        "fun test() {\n",
        "    UserData(bookmarkedNewsResources = setOf(),  )\n",
        "}\n",
    );
    let (u, idx) = indexed_with_live("/UserDataCompl.kt", src);
    let call_line = src.lines().nth(5).unwrap();
    // Cursor between the two spaces before `)`
    let col = (call_line.rfind(')').unwrap() - 1) as u32;
    // Verify call_info_at returns UserData
    let ci = idx.call_info_at(Position::new(5, col), &u);
    assert!(ci.is_some(), "call_info_at must return Some");
    assert_eq!(ci.as_ref().unwrap().fn_name, "UserData");
    // Verify signature resolves
    let sh = compute_signature_help(&u, Position::new(5, col), &idx);
    assert!(
        sh.is_some(),
        "sig help must work for data class constructor"
    );
    // Verify named arg completion includes followedTopics
    let (items, _) =
        crate::features::completion::run_completions(&idx, &u, Position::new(5, col), false);
    let has_followed = items.iter().any(|i| i.label == "followedTopics =");
    assert!(
        has_followed,
        "must offer followedTopics = as named arg completion"
    );
}

#[test]
fn named_arg_completion_cross_file_data_class() {
    // UserData defined in one file, call site in another
    let u1 = uri("/UserData.kt");
    let src1 = concat!(
        "data class UserData(\n",
        "    val bookmarkedNewsResources: Set<String> = emptySet(),\n",
        "    val followedTopics: Set<String> = emptySet(),\n",
        ")\n",
    );
    let idx = Indexer::new();
    idx.index_content(&u1, src1);

    let u2 = uri("/Screen.kt");
    let src2 = "fun test() {\n    UserData(bookmarkedNewsResources = setOf(),  )\n}\n";
    idx.index_content(&u2, src2);
    idx.store_live_tree(&u2, src2);

    let call_line = src2.lines().nth(1).unwrap();
    let col = (call_line.rfind(')').unwrap() - 1) as u32;
    let (items, _) =
        crate::features::completion::run_completions(&idx, &u2, Position::new(1, col), false);
    let has_followed = items.iter().any(|i| i.label == "followedTopics =");
    assert!(
        has_followed,
        "must offer followedTopics = in cross-file named arg completion; got: {:?}",
        items.iter().map(|i| &i.label).collect::<Vec<_>>()
    );
}

#[test]
fn named_arg_completion_cross_package_data_class() {
    // Simulate: UserData in package com.example, imported in the call-site file
    let u1 = uri("/model/UserData.kt");
    let src1 = concat!(
        "package com.example.model\n",
        "\n",
        "data class UserData(\n",
        "    val bookmarkedNewsResources: Set<String> = emptySet(),\n",
        "    val followedTopics: Set<String> = emptySet(),\n",
        ")\n",
    );
    let idx = Indexer::new();
    idx.index_content(&u1, src1);

    let u2 = uri("/ui/Screen.kt");
    let src2 = concat!(
        "package com.example.ui\n",
        "import com.example.model.UserData\n",
        "fun test() {\n",
        "    UserData(bookmarkedNewsResources = setOf(),  )\n",
        "}\n",
    );
    idx.index_content(&u2, src2);
    idx.store_live_tree(&u2, src2);

    let call_line = src2.lines().nth(3).unwrap();
    let col = (call_line.rfind(',').unwrap() + 2) as u32; // after ", "
    let (items, _) =
        crate::features::completion::run_completions(&idx, &u2, Position::new(3, col), false);
    let has_followed = items.iter().any(|i| i.label == "followedTopics =");
    assert!(
        has_followed,
        "must offer followedTopics = from cross-package data class; got: {:?}",
        items.iter().map(|i| &i.label).collect::<Vec<_>>()
    );
}

#[test]
fn named_arg_completion_nia_userdata() {
    // Exact NowInAndroid UserData structure — no default values, cross-package
    let u1 = uri("/core/model/UserData.kt");
    let src1 = concat!(
        "package com.google.samples.apps.nowinandroid.core.model.data\n",
        "\n",
        "data class UserData(\n",
        "    val bookmarkedNewsResources: Set<String>,\n",
        "    val viewedNewsResources: Set<String>,\n",
        "    val followedTopics: Set<String>,\n",
        "    val themeBrand: ThemeBrand,\n",
        "    val darkThemeConfig: DarkThemeConfig,\n",
        "    val useDynamicColor: Boolean,\n",
        "    val shouldHideOnboarding: Boolean,\n",
        ")\n",
    );
    let idx = Indexer::new();
    idx.index_content(&u1, src1);

    let u2 = uri("/feature/bookmarks/BookmarksScreen.kt");
    let src2 = concat!(
        "package com.example\n",
        "import com.google.samples.apps.nowinandroid.core.model.data.UserData\n",
        "fun test() {\n",
        "    UserData(bookmarkedNewsResources = setOf(),  )\n",
        "}\n",
    );
    idx.index_content(&u2, src2);
    idx.store_live_tree(&u2, src2);

    let call_line = src2.lines().nth(3).unwrap();
    let col = (call_line.rfind(',').unwrap() + 2) as u32;
    let (items, _) =
        crate::features::completion::run_completions(&idx, &u2, Position::new(3, col), false);
    let named_args: Vec<_> = items.iter().filter(|i| i.label.ends_with(" =")).collect();
    assert!(
        !named_args.is_empty(),
        "must offer named arg completions for NIA UserData; all items: {:?}",
        items.iter().map(|i| &i.label).collect::<Vec<_>>()
    );
    let has_followed = named_args.iter().any(|i| i.label == "followedTopics =");
    assert!(
        has_followed,
        "must offer followedTopics = ; named args: {:?}",
        named_args.iter().map(|i| &i.label).collect::<Vec<_>>()
    );
}

#[test]
fn named_arg_completion_after_comma_no_space() {
    // Cursor immediately after the comma: `setOf(),|` (no space, no closing)
    let u1 = uri("/model/UserData2.kt");
    let src1 = concat!(
        "package com.example\n",
        "data class UserData(\n",
        "    val bookmarkedNewsResources: Set<String>,\n",
        "    val followedTopics: Set<String>,\n",
        ")\n",
    );
    let idx = Indexer::new();
    idx.index_content(&u1, src1);

    let u2 = uri("/ui/Screen2.kt");
    let src2 = concat!(
        "import com.example.UserData\n",
        "fun test() {\n",
        "    UserData(bookmarkedNewsResources = setOf(),)\n",
        "}\n",
    );
    idx.index_content(&u2, src2);
    idx.store_live_tree(&u2, src2);

    let call_line = src2.lines().nth(2).unwrap();
    // Cursor right after the comma (before closing `)`)
    let col = (call_line.rfind(',').unwrap() + 1) as u32;
    let (items, _) =
        crate::features::completion::run_completions(&idx, &u2, Position::new(2, col), false);
    let has_followed = items.iter().any(|i| i.label == "followedTopics =");
    assert!(
        has_followed,
        "must offer followedTopics = right after comma; got: {:?}",
        items.iter().map(|i| &i.label).collect::<Vec<_>>()
    );
}

#[test]
fn jar_symbol_resolved_via_import() {
    // Simulates what happens when the sidecar indexes a JAR and the user
    // imports a class from it.  resolve_symbol must find the JAR definition.
    use crate::types::{FileData, SourceSet, SymbolEntry, Visibility};
    use std::sync::Arc;
    use tower_lsp::lsp_types::{Location, Position, Range, Url};

    let jar_uri = Url::parse("jar:file:///lib/lifecycle-viewmodel.jar!/").unwrap();
    let caller_uri = uri("/workspace/src/main/kotlin/MyViewModel.kt");

    let idx = Indexer::new();

    // ── Simulate a JAR providing ViewModel class ──
    let viewmodel_symbol = SymbolEntry {
        name: "ViewModel".into(),
        kind: SymbolKind::CLASS,
        visibility: Visibility::Public,
        range: Range {
            start: Position {
                line: 0,
                character: 0,
            },
            end: Position {
                line: 0,
                character: 9,
            },
        },
        selection_range: Range {
            start: Position {
                line: 0,
                character: 0,
            },
            end: Position {
                line: 0,
                character: 9,
            },
        },
        detail: "class androidx.lifecycle.ViewModel".into(),
        params: String::new(),
        param_counts: (0, 0),
        container: None,
        cold: crate::types::pack_cold_fields(
            vec![],
            String::new(),
            String::new(),
            "A ViewModel class".into(),
        ),
        trailing_lambda: false,
        deprecated: false,
    };

    let package: Option<String> = Some("androidx.lifecycle".into());

    // Populate qualified index — mirrors build_jar_file_data.
    idx.qualified.insert(
        "androidx.lifecycle.ViewModel".into(),
        idx.intern_location(&Location {
            uri: jar_uri.clone(),
            range: viewmodel_symbol.range,
        }),
    );

    // JAR definitions
    idx.jar_definitions
        .entry("ViewModel".into())
        .or_default()
        .push(Location {
            uri: jar_uri.clone(),
            range: viewmodel_symbol.range,
        });

    // JAR file data
    idx.jar_files.insert(
        jar_uri.to_string(),
        Arc::new(FileData {
            symbols: vec![viewmodel_symbol],
            source_set: SourceSet::Library,
            lines: Arc::new(vec![]),
            package,
            ..Default::default()
        }),
    );

    // Caller file with explicit import
    idx.index_content(
        &caller_uri,
        "package com.example\n\
         import androidx.lifecycle.ViewModel\n\
         \n\
         class MyViewModel : ViewModel() {\n}\n",
    );

    // The real test: resolve "ViewModel" from the caller file
    let locs = idx.resolve_symbol("ViewModel", None, &caller_uri);
    assert!(
        !locs.is_empty(),
        "ViewModel imported from JAR must resolve, but locs is empty.\n\
         jar_definitions: {:?}\n\
         qualified: {:?}",
        idx.jar_definitions.get("ViewModel"),
        idx.qualified.get("androidx.lifecycle.ViewModel"),
    );
    assert_eq!(
        locs[0].uri, jar_uri,
        "Resolved URI must be the JAR URI, got: {}",
        locs[0].uri
    );
}

// ─── jar_declaration_scope / workspace_importers_of accessors ──────────────────

/// Build a sidecar symbol for the JAR accessor tests.
fn jar_test_symbol(
    name: &str,
    container: &str,
    pkg: &str,
    top_level: bool,
) -> crate::sidecar::SidecarSymbol {
    crate::sidecar::SidecarSymbol {
        name: name.into(),
        kind: "fun".into(),
        container: container.into(),
        detail: format!("fun {name}()"),
        doc: String::new(),
        type_params: vec![],
        extension_receiver_type: String::new(),
        trailing_lambda: false,
        deprecated: false,
        pkg: pkg.into(),
        top_level,
        supers: vec![],
    }
}

#[test]
fn jar_declaration_scope_returns_package_for_top_level_symbol() {
    let idx = Indexer::new();
    crate::indexer::jar::populate_from_symbols(
        &idx,
        std::path::Path::new("/fake/runtime.jar"),
        &[jar_test_symbol(
            "remember",
            "ComposablesKt",
            "androidx.compose.runtime",
            true,
        )],
    );

    let scope = idx.jar_declaration_scope("remember");
    assert_eq!(
        scope,
        Some(("androidx.compose.runtime".to_string(), None)),
        "top-level JAR fun must report its package with no container"
    );

    assert!(
        idx.jar_declaration_scope("notAJarSymbol").is_none(),
        "workspace-only / unknown names must return None"
    );
}

#[test]
fn jar_declaration_scope_returns_container_for_member_symbol() {
    let idx = Indexer::new();
    crate::indexer::jar::populate_from_symbols(
        &idx,
        std::path::Path::new("/fake/ui.jar"),
        &[jar_test_symbol(
            "padding",
            "Modifier",
            "androidx.compose.ui",
            false,
        )],
    );

    let scope = idx.jar_declaration_scope("padding");
    assert_eq!(
        scope,
        Some((
            "androidx.compose.ui".to_string(),
            Some("Modifier".to_string())
        )),
        "member JAR fun must report its package and declaring container"
    );
}

#[test]
fn workspace_importers_of_finds_explicit_plus_star_imports_excludes_non_importers() {
    let idx = Indexer::new();

    let explicit = uri("/Explicit.kt");
    idx.index_content(
        &explicit,
        "package app\nimport androidx.compose.runtime.remember\nfun a() { remember() }\n",
    );

    let star = uri("/Star.kt");
    idx.index_content(
        &star,
        "package app\nimport androidx.compose.runtime.*\nfun b() { remember() }\n",
    );

    let unrelated = uri("/Unrelated.kt");
    idx.index_content(&unrelated, "package other\nfun remember() {}\n");

    let mut importers = idx.workspace_importers_of("androidx.compose.runtime.remember");
    importers.sort_by(|a, b| a.as_str().cmp(b.as_str()));

    assert!(
        importers.contains(&explicit),
        "explicit import must be an importer; got {importers:?}"
    );
    assert!(
        importers.contains(&star),
        "star import of the package must be an importer; got {importers:?}"
    );
    assert!(
        !importers.contains(&unrelated),
        "a file that does not import the symbol must be excluded; got {importers:?}"
    );
}

#[test]
fn find_in_workspace_defs_invariants() {
    let idx = Indexer::new();
    let mk = |u: &Url| Location {
        uri: u.clone(),
        range: Range::default(),
    };

    // (1) Library/source-JAR definitions are skipped — only workspace defs reach `f`.
    let lib = uri("/lib/Lib.kt");
    let ws = uri("/ws/Ws.kt");
    idx.library_uris.insert(lib.as_str().to_owned());
    idx.definitions.insert(
        "create".to_owned(),
        [mk(&lib), mk(&ws)]
            .iter()
            .map(|l| idx.intern_location(l))
            .collect(),
    );
    let mut seen: Vec<String> = Vec::new();
    let _: Option<()> = idx.find_in_workspace_defs("create", |loc| {
        seen.push(loc.uri.to_string());
        None
    });
    assert_eq!(
        seen,
        vec![ws.to_string()],
        "library definitions must be skipped"
    );

    // (2) The scan is capped at MAX_BY_NAME_DEFS regardless of how many defs exist.
    let many: Vec<Location> = (0..(MAX_BY_NAME_DEFS + 25))
        .map(|i| mk(&uri(&format!("/ws/F{i}.kt"))))
        .collect();
    idx.definitions.insert(
        "many".to_owned(),
        many.iter().map(|l| idx.intern_location(l)).collect(),
    );
    let mut count = 0usize;
    let _: Option<()> = idx.find_in_workspace_defs("many", |_| {
        count += 1;
        None
    });
    assert_eq!(
        count, MAX_BY_NAME_DEFS,
        "scan must be capped at MAX_BY_NAME_DEFS"
    );
}

#[test]
fn indexer_has_jar_tier1_fields_initialized_empty() {
    let idx = Indexer::new();
    assert_eq!(idx.jar_qualified.len(), 0);
    assert_eq!(idx.jar_bare_names.len(), 0);
    assert_eq!(idx.materialized.len(), 0);
    assert_eq!(idx.materialization_failed.len(), 0);
    let id = idx.jar_table.intern("/some/path.jar");
    assert_eq!(idx.jar_table.path(id).as_deref(), Some("/some/path.jar"));
}

#[test]
fn find_class_type_params_falls_back_to_jar_indexed_classes() {
    // Simulates a JAR-provided generic class (e.g. kotlinx.coroutines.flow.Flow<T>)
    // whose own type parameter is needed for generic substitution elsewhere
    // (build_type_arg_subst). Before this fix, find_class_type_params only
    // ever read workspace-indexed classes and always returned an empty Vec
    // for any JAR-defined one.
    use crate::types::{FileData, SourceSet, SymbolEntry, Visibility};
    use std::sync::Arc;
    use tower_lsp::lsp_types::{Location, Position, Range, Url};

    let jar_uri = Url::parse("jar:file:///lib/fake-flow.jar!/").unwrap();
    let idx = Indexer::new();

    let range = Range {
        start: Position {
            line: 0,
            character: 0,
        },
        end: Position {
            line: 0,
            character: 4,
        },
    };
    let flow_symbol = SymbolEntry {
        name: "Flow".into(),
        kind: SymbolKind::CLASS,
        visibility: Visibility::Public,
        range,
        selection_range: range,
        detail: "interface kotlinx.coroutines.flow.Flow<out T>".into(),
        container: None,
        params: String::new(),
        param_counts: (0, 0),
        cold: crate::types::pack_cold_fields(
            vec!["T".to_owned()],
            String::new(),
            String::new(),
            "A cold asynchronous data stream".into(),
        ),
        trailing_lambda: false,
        deprecated: false,
    };

    idx.jar_definitions
        .entry("Flow".into())
        .or_default()
        .push(Location {
            uri: jar_uri.clone(),
            range,
        });
    idx.jar_files.insert(
        jar_uri.to_string(),
        Arc::new(FileData {
            symbols: vec![flow_symbol],
            source_set: SourceSet::Library,
            lines: Arc::new(vec![]),
            ..Default::default()
        }),
    );

    let type_params = idx.find_class_type_params("Flow");
    assert_eq!(
        type_params,
        vec!["T".to_owned()],
        "must find Flow's own type parameter via the JAR fallback -- got {type_params:?}"
    );

    // Decoy: a genuinely unknown class (neither workspace nor JAR-indexed)
    // must still return an empty Vec, not panic or find something spurious.
    assert!(
        idx.find_class_type_params("TotallyUnknownClass").is_empty(),
        "an unindexed class name must return an empty Vec, not panic"
    );
}

/// A ubiquitous name collides across the whole Gradle cache: `collect` has 175
/// JAR declarations in a real Android project, ~140 of them build tooling the
/// application can never import. Picking the first match made the answer depend
/// on JAR load order, which is on-demand and so varies between sessions.
#[test]
fn jar_callable_info_prefers_an_importable_declaration_over_build_tooling() {
    use crate::indexer::infer::deps::InferDeps as _;
    use crate::types::{SourceSet, SymbolEntry, Visibility};

    let idx = Indexer::new();
    let caller_uri = Url::parse("file:///app/Caller.kt").unwrap();

    // Two JARs declare `collect`. Only the coroutines one is importable here;
    // the compiler-internal one stands in for the ~140 build-tooling hits.
    let decoy_uri = Url::parse("jar:///kotlin-compiler-embeddable.jar").unwrap();
    let wanted_uri = Url::parse("jar:///kotlinx-coroutines-core.jar").unwrap();

    for (uri, package, type_param) in [
        (&decoy_uri, "org.jetbrains.kotlin.backend.common", "D"),
        (&wanted_uri, "kotlinx.coroutines.flow", "T"),
    ] {
        let zero = Range {
            start: Position {
                line: 0,
                character: 0,
            },
            end: Position {
                line: 0,
                character: 7,
            },
        };
        let symbol = SymbolEntry {
            name: "collect".into(),
            kind: SymbolKind::FUNCTION,
            visibility: Visibility::Public,
            range: zero,
            selection_range: zero,
            detail: format!("fun <{type_param}> collect()"),
            params: String::new(),
            param_counts: (0, 0),
            container: None,
            cold: crate::types::pack_cold_fields(
                vec![type_param.to_string()],
                String::new(),
                String::new(),
                String::new(),
            ),
            trailing_lambda: false,
            deprecated: false,
        };
        idx.jar_definitions
            .entry("collect".into())
            .or_default()
            .push(Location {
                uri: uri.clone(),
                range: symbol.range,
            });
        idx.jar_files.insert(
            uri.to_string(),
            Arc::new(FileData {
                symbols: vec![symbol],
                source_set: SourceSet::Library,
                lines: Arc::new(vec![]),
                package: Some(package.to_string()),
                ..Default::default()
            }),
        );
    }

    idx.index_content(
        &caller_uri,
        "package app\n\
         import kotlinx.coroutines.flow.collect\n\
         \n\
         fun use() {}\n",
    );

    let info = idx
        .find_fun_callable_info("collect", None, &caller_uri)
        .expect("one of the two declarations must resolve");
    assert_eq!(
        info.type_params,
        vec!["T".to_string()],
        "the imported coroutines `collect` must win over the compiler-internal \
         one that happens to be indexed first"
    );
}

/// Real Moneta gap (`textModel.required("textModel").title`): the parser stores
/// `extension_receiver_type` only when the receiver has generics, so the plain
/// `T?` receiver of `fun <T : Any> T?.required(...)` was empty and generic-return
/// substitution (`build_ext_fn_type_subst`) had nothing to bind `T` against —
/// `.required(...)` inferred the literal `"T"` and every member after it missed.
#[test]
fn callable_info_reports_a_non_generic_type_param_receiver() {
    let idx = Indexer::new();
    let uri = Url::parse("file:///t/NullableScope.kt").unwrap();
    idx.index_content(
        &uri,
        "package p\n\
         class NullableScope {\n\
             fun <T : Any> T?.required(field: String): T = this ?: error(field)\n\
         }\n",
    );

    let info = idx
        .find_fun_callable_info("required", None, &uri)
        .expect("`required` declares a type parameter");

    assert_eq!(info.type_params, vec!["T".to_string()]);
    assert_eq!(
        info.extension_receiver_type, "T?",
        "the receiver `T?` has no generics, but substitution still needs to know \
         the extension's own type parameter IS the whole receiver, and that it is nullable"
    );
}

#[test]
fn callable_info_reports_a_plain_type_param_receiver_without_a_nullable_marker() {
    let idx = Indexer::new();
    let uri = Url::parse("file:///t/Echo.kt").unwrap();
    idx.index_content(&uri, "package p\nfun <T> T.echo(): T = this\n");

    let info = idx
        .find_fun_callable_info("echo", None, &uri)
        .expect("`echo` declares a type parameter");

    assert_eq!(info.extension_receiver_type, "T");
}

/// Review finding on #328: callable metadata was the first generic same-named
/// workspace definition, regardless of which `foo` the call actually binds to.
/// Here the reachable `foo` (same package, non-generic) is NOT the generic one
/// in an unrelated package, so substituting from the latter's `<T> T.foo(): T`
/// would bind a type parameter the real callee never declared.
#[test]
fn callable_info_prefers_the_reachable_declaration_over_an_unrelated_generic_one() {
    let idx = Indexer::new();
    let unrelated = Url::parse("file:///t/a/Generic.kt").unwrap();
    idx.index_content(&unrelated, "package a\nfun <T> T.foo(): T = this\n");
    let reachable = Url::parse("file:///t/b/Reachable.kt").unwrap();
    idx.index_content(&reachable, "package b\nfun Int.foo(): String = \"\"\n");
    let caller = Url::parse("file:///t/b/Caller.kt").unwrap();
    idx.index_content(&caller, "package b\nfun use() { 1.foo() }\n");

    let info = idx.find_fun_callable_info("foo", None, &caller);

    assert!(
        info.is_none(),
        "the call binds to the non-generic same-package `foo`, which declares no \
         type parameters; got {info:?}"
    );
}

// ── Lambda parameter of a same-named, receiver-overloaded extension ─────────
//
// `mapIndexed` / `joinToString` exist for many receivers (`Iterable<T>`,
// `Array<out T>`, `CharSequence`, primitive arrays, ...). The lambda's
// parameter type must come from the overload the call's receiver binds to —
// the receiver's own type, else its nearest supertype — never from whichever
// same-named declaration a by-name scan meets first (JAR load order, which
// varies between sessions).

const OVERLOADED_EXTENSIONS_CALLER: &str = concat!(
    "package app\n",
    "import lib.Lst\n",
    "import lib.mapIndexed\n",
    "import lib.joinStr\n",
    "class Bullet(val text: String)\n",
    "class Texts(val bullets: Lst<Bullet>, val words: Lst<String>)\n",
    "fun render(texts: Texts) {\n",
    "    texts.bullets.mapIndexed { index, bullet ->\n",
    "        bullet.text\n",
    "    }\n",
    "    texts.words.joinStr(separator = \"\") {\n",
    "        it.length\n",
    "    }\n",
    "}\n",
);

/// Index `lib` with the competing `CharSequence`/`Array` overloads declared
/// before (`competing_first`) or after the `Iterable` ones the calls bind to.
fn index_overloaded_extensions(competing_first: bool) -> (Indexer, Url) {
    let idx = Indexer::new();
    let types = concat!(
        "package lib\n",
        "interface Iter<out T>\n",
        "interface Lst<out E> : Iter<E>\n",
        "class Arr<T>\n",
    );
    let competing = concat!(
        "fun <R> CharSequence.mapIndexed(transform: (Int, Char) -> R): Lst<R> = TODO()\n",
        "fun <T> Arr<out T>.joinStr(separator: CharSequence = \"\"): String = TODO()\n",
    );
    let bound = concat!(
        "fun <T, R> Iter<T>.mapIndexed(transform: (Int, T) -> R): Lst<R> = TODO()\n",
        "fun <T> Iter<T>.joinStr(separator: CharSequence = \"\", transform: ((T) -> CharSequence)? = null): String = TODO()\n",
    );
    let library = if competing_first {
        format!("{types}{competing}{bound}")
    } else {
        format!("{types}{bound}{competing}")
    };
    idx.index_content(&uri("/lib/Collections.kt"), &library);
    let caller = uri("/app/Render.kt");
    idx.index_content(&caller, OVERLOADED_EXTENSIONS_CALLER);
    idx.store_live_tree(&caller, OVERLOADED_EXTENSIONS_CALLER);
    (idx, caller)
}

fn assert_lambda_params_bind_to_receiver_overload(competing_first: bool) {
    let (idx, caller) = index_overloaded_extensions(competing_first);
    let bullet = idx.infer_lambda_param_type_at("bullet", &caller, Position::new(8, 8));
    assert_eq!(
        bullet.as_deref(),
        Some("Bullet"),
        "`Lst<Bullet>.mapIndexed` binds to `Iter<T>.mapIndexed` (Lst's supertype), \
         not `CharSequence.mapIndexed`; got {bullet:?}"
    );
    let it = idx.infer_lambda_param_type_at("it", &caller, Position::new(11, 8));
    assert_eq!(
        it.as_deref(),
        Some("String"),
        "`Lst<String>.joinStr {{ }}` binds to `Iter<T>.joinStr(.., transform)`, \
         not the lambda-less `Arr<out T>.joinStr`; got {it:?}"
    );
}

#[test]
fn lambda_param_binds_to_receiver_overload_when_competing_overload_is_declared_first() {
    assert_lambda_params_bind_to_receiver_overload(true);
}

#[test]
fn lambda_param_binds_to_receiver_overload_when_competing_overload_is_declared_last() {
    assert_lambda_params_bind_to_receiver_overload(false);
}

// ── Same-receiver extension overloads: signature and generics agree ─────────
//
// Two extensions on the same receiver differ only by call shape. The lambda's
// parameter type and the generic metadata that substitutes it must come from
// the SAME declaration — the one the call's shape selects.

/// `Iter<E>.visit(limit, action)` is declared before `Iter<T>.visit(action)`;
/// `items.visit { item -> }` binds the second, so `item` is the element type
/// (not an unsubstituted `T` read against the first overload's `E`).
fn lambda_param_for_same_receiver_overloads(first_declares_limit: bool) -> Option<String> {
    let idx = Indexer::new();
    let with_limit = "fun <E> Iter<E>.visit(limit: Int, action: (E) -> Unit) {}\n";
    let trailing = "fun <T> Iter<T>.visit(action: (T) -> Unit) {}\n";
    let functions = if first_declares_limit {
        format!("{with_limit}{trailing}")
    } else {
        format!("{trailing}{with_limit}")
    };
    let library =
        format!("package lib\ninterface Iter<out T>\ninterface Lst<out E> : Iter<E>\n{functions}");
    idx.index_content(&uri("/lib/Visit.kt"), &library);
    let caller_source = concat!(
        "package app\n",
        "import lib.Lst\n",
        "import lib.visit\n",
        "class Apple(val seeds: Int)\n",
        "fun render(items: Lst<Apple>) {\n",
        "    items.visit { item ->\n",
        "        item.seeds\n",
        "    }\n",
        "}\n",
    );
    let caller = uri("/app/Render.kt");
    idx.index_content(&caller, caller_source);
    idx.store_live_tree(&caller, caller_source);
    idx.infer_lambda_param_type_at("item", &caller, Position::new(6, 8))
}

#[test]
fn lambda_param_uses_generics_of_the_shape_selected_overload_declared_last() {
    assert_eq!(
        lambda_param_for_same_receiver_overloads(true).as_deref(),
        Some("Apple")
    );
}

#[test]
fn lambda_param_uses_generics_of_the_shape_selected_overload_declared_first() {
    assert_eq!(
        lambda_param_for_same_receiver_overloads(false).as_deref(),
        Some("Apple")
    );
}

/// `Lst<T>` declares a `consume(count: Int)` member-like candidate on its own
/// type that cannot take a trailing lambda; the inherited
/// `Iter<T>.consume(action)` extension is what the call binds.
#[test]
fn lambda_param_falls_through_to_inherited_extension_when_direct_candidate_cannot_take_a_lambda() {
    let idx = Indexer::new();
    let library = concat!(
        "package lib\n",
        "interface Iter<out T>\n",
        "interface Lst<out E> : Iter<E>\n",
        "fun <E> Lst<E>.consume(count: Int) {}\n",
        "fun <T> Iter<T>.consume(action: (T) -> Unit) {}\n",
    );
    idx.index_content(&uri("/lib/Consume.kt"), library);
    let caller_source = concat!(
        "package app\n",
        "import lib.Lst\n",
        "import lib.consume\n",
        "class Apple(val seeds: Int)\n",
        "fun render(items: Lst<Apple>) {\n",
        "    items.consume { item ->\n",
        "        item.seeds\n",
        "    }\n",
        "}\n",
    );
    let caller = uri("/app/Render.kt");
    idx.index_content(&caller, caller_source);
    idx.store_live_tree(&caller, caller_source);
    let item = idx.infer_lambda_param_type_at("item", &caller, Position::new(6, 8));
    assert_eq!(item.as_deref(), Some("Apple"));
}

/// A member applicable to the call wins over a same-named extension on a
/// supertype: its class-level `E` is substituted from the receiver, and the
/// extension's `T` metadata must not stand in.
#[test]
fn lambda_param_prefers_an_applicable_member_over_a_supertype_extension() {
    let idx = Indexer::new();
    let library = concat!(
        "package lib\n",
        "interface Iter<out T>\n",
        "interface Lst<out E> : Iter<E> { fun each(action: (E) -> Unit) }\n",
        "fun <T> Iter<T>.each(action: (T) -> Unit) {}\n",
    );
    idx.index_content(&uri("/lib/Each.kt"), library);
    let caller_source = concat!(
        "package app\n",
        "import lib.Lst\n",
        "import lib.each\n",
        "class Apple(val seeds: Int)\n",
        "fun render(items: Lst<Apple>) {\n",
        "    items.each { item ->\n",
        "        item.seeds\n",
        "    }\n",
        "}\n",
    );
    let caller = uri("/app/Render.kt");
    idx.index_content(&caller, caller_source);
    idx.store_live_tree(&caller, caller_source);
    let item = idx.infer_lambda_param_type_at("item", &caller, Position::new(6, 8));
    assert!(
        matches!(item.as_deref(), None | Some("Apple")),
        "the member's `E` is unknown or Apple, never a type parameter leaked \
         through the extension's metadata; got {item:?}"
    );
}

/// `Base.visit(block: (String) -> Unit)` is an inherited extension; the
/// receiver-lambda member-like extension `Child.visit(block: Child.() -> Unit)`
/// is applicable to `child.visit { }` and must win, so the lambda has no
/// `String` parameter.
#[test]
fn trailing_lambda_prefers_applicable_receiver_lambda_extension_over_inherited() {
    let idx = Indexer::new();
    let library = concat!(
        "package lib\n",
        "open class Base\n",
        "class Child : Base()\n",
        "fun Base.visit(block: (String) -> Unit) {}\n",
        "fun Child.visit(block: Child.() -> Unit) {}\n",
    );
    idx.index_content(&uri("/lib/Visit.kt"), library);
    let caller_source = concat!(
        "package app\n",
        "import lib.Child\n",
        "import lib.visit\n",
        "fun render(child: Child) {\n",
        "    child.visit { it }\n",
        "}\n",
    );
    let caller = uri("/app/Render.kt");
    idx.index_content(&caller, caller_source);
    idx.store_live_tree(&caller, caller_source);
    let implicit = idx.infer_lambda_param_type_at("it", &caller, Position::new(4, 18));
    assert_ne!(implicit.as_deref(), Some("String"), "{implicit:?}");
}

/// `KOTLIN_BUILTIN_TYPES` lists `kotlin.*` then `java.lang.*`: a lookup that
/// assumed one sorted run misses the second half.
#[test]
fn every_builtin_type_names_a_type_in_scope() {
    let idx = Indexer::new();
    let caller = uri("/app/Caller.kt");
    idx.index_content(&caller, "package app\n");
    for builtin in crate::text_utils::KOTLIN_BUILTIN_TYPES {
        assert!(
            idx.class_identity(builtin, &caller).is_some(),
            "{builtin} is a builtin type"
        );
    }
}
