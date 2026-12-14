//! JAR indexing integration tests.
//!
//! Simulate the full JAR indexing pipeline without a real sidecar:
//! create an Indexer, inject sidecar symbols via `populate_from_symbols`,
//! then verify that resolution, completion, and file_data lookups find them.

use std::io::Write;

use tower_lsp::lsp_types::Url;
use zip::write::SimpleFileOptions;

use crate::indexer::jar::populate_from_symbols;
use crate::sidecar::SidecarSymbol;
use crate::types::SourceSet;

// ── helpers ───────────────────────────────────────────────────────────────────

fn jar_uri(path: &str) -> Url {
    Url::parse(&format!("jar:file://{}", path)).unwrap()
}

fn make_sidecar_symbol(name: &str, kind: &str, detail: &str, container: &str) -> SidecarSymbol {
    SidecarSymbol {
        name: name.to_owned(),
        kind: kind.to_owned(),
        container: container.to_owned(),
        detail: detail.to_owned(),
        doc: String::new(),
        type_params: Vec::new(),
        extension_receiver_type: String::new(),
        trailing_lambda: false,
        deprecated: false,
        pkg: String::new(),
        top_level: container.is_empty(),
        supers: vec![],
    }
}

fn make_sidecar_extension(name: &str, receiver_type: &str, detail: &str) -> SidecarSymbol {
    SidecarSymbol {
        name: name.to_owned(),
        kind: "fun".to_owned(),
        container: String::new(),
        detail: detail.to_owned(),
        doc: String::new(),
        type_params: Vec::new(),
        extension_receiver_type: receiver_type.to_owned(),
        trailing_lambda: false,
        deprecated: false,
        pkg: String::new(),
        top_level: true,
        supers: vec![],
    }
}

fn idx() -> crate::indexer::Indexer {
    crate::indexer::Indexer::new()
}

// ============================================================================
// Compiled JAR tests (sidecar path via populate_from_symbols)
// ============================================================================

#[test]
fn jar_symbol_resolves_via_lookup() {
    let indexer = idx();
    let jar_path = "/home/test/.gradle/caches/coroutines-core-1.7.3.jar";

    let symbols = vec![
        make_sidecar_symbol(
            "launch",
            "fun",
            "fun CoroutineScope.launch(block: suspend () -> Unit): Job",
            "CoroutineScopeKt",
        ),
        make_sidecar_symbol(
            "async",
            "fun",
            "fun CoroutineScope.async(block: suspend () -> Unit): Deferred<T>",
            "CoroutineScopeKt",
        ),
        make_sidecar_symbol("Job", "interface", "interface kotlinx.coroutines.Job", ""),
    ];

    let count = populate_from_symbols(&indexer, jar_path.as_ref(), &symbols);
    assert_eq!(count, 3, "should have indexed 3 symbols");

    let launch_locs = indexer.lookup_definitions("launch");
    assert_eq!(
        launch_locs.len(),
        1,
        "launch should be found in JAR definitions"
    );
    assert!(
        launch_locs[0].uri.as_str().starts_with("jar:file://"),
        "launch location should be a JAR URI"
    );

    let job_locs = indexer.lookup_definitions("Job");
    assert_eq!(job_locs.len(), 1, "Job should be found");
}

/// A JAR path containing a space (e.g. Windows' default
/// `C:\Program Files\Android\Sdk\...`) must produce a well-formed URI: the
/// fake `jar:file://` URI has to percent-escape the space via
/// `Url::from_file_path` (the pattern the rest of this codebase already
/// uses — see `jar_extract.rs`), not interpolate `path.display()` raw. A raw
/// space makes the resulting `Location.uri` invalid per RFC 3986, breaking
/// go-to-definition/hover for every symbol from a JAR under a spaced path —
/// the overwhelming majority of real Windows Android SDK installs (default
/// `C:\Program Files\Android\Sdk`).
#[test]
fn jar_path_with_space_still_materializes() {
    let indexer = idx();
    let tmp = tempfile::tempdir().unwrap();
    let jar_dir = tmp.path().join("Program Files").join("Android").join("Sdk");
    std::fs::create_dir_all(&jar_dir).unwrap();
    let jar_path = jar_dir.join("android.jar");

    let symbols = vec![make_sidecar_symbol(
        "View",
        "class",
        "class android.view.View",
        "",
    )];

    let count = populate_from_symbols(&indexer, &jar_path, &symbols);
    assert_eq!(
        count, 1,
        "space in the JAR path must not silently drop all symbols"
    );

    let view_locs = indexer.lookup_definitions("View");
    assert_eq!(
        view_locs.len(),
        1,
        "View should be found despite the space in its JAR path"
    );
    let uri_str = view_locs[0].uri.as_str();
    assert!(
        uri_str.starts_with("jar:file://"),
        "View location should be a JAR URI, got {uri_str}"
    );
    assert!(
        !uri_str.contains(' '),
        "the space in the JAR path must be percent-escaped, not embedded raw: {uri_str}"
    );
    assert!(
        uri_str.contains("%20"),
        "expected the space to round-trip as %20 like Url::from_file_path produces: {uri_str}"
    );
}

/// A top-level Kotlin extension function still compiles to a synthetic
/// `PaddingKt`-style JVM wrapper class, so the sidecar reports a non-empty
/// `container` for it even though it is not a real Kotlin member.
/// `SymbolEntry.container` must stay `None` for it (matching
/// `SidecarSymbol::top_level`), or every compiled-JAR top-level extension
/// gets mistaken for a member extension of its own wrapper class.
#[test]
fn populate_from_symbols_treats_top_level_synthetic_container_as_no_container() {
    let indexer = idx();
    let padding = crate::sidecar::SidecarSymbol {
        name: "padding".to_owned(),
        kind: "fun".to_owned(),
        container: "PaddingKt".to_owned(),
        detail: "fun Modifier.padding(all: Dp): Modifier".to_owned(),
        doc: String::new(),
        type_params: Vec::new(),
        extension_receiver_type: "Modifier".to_owned(),
        trailing_lambda: false,
        deprecated: false,
        pkg: "lib".to_owned(),
        top_level: true,
        supers: vec![],
    };
    populate_from_symbols(
        &indexer,
        "/home/test/.gradle/caches/compose-foundation-1.0.jar".as_ref(),
        &[padding],
    );

    let entries = indexer
        .extension_by_receiver
        .get("Modifier")
        .expect("padding must be indexed as an extension of Modifier");
    let entry = entries
        .iter()
        .find(|e| e.name == "padding")
        .expect("padding entry must exist");
    assert_eq!(
        entry.container, None,
        "a top-level extension's synthetic JVM wrapper class must not be \
         mistaken for a real Kotlin member container"
    );
}

/// The crawl guarantees "sources-JAR data wins over compiled-JAR synthetic
/// data in `qualified`" by ORDER (compiled first, sources last — see the
/// crawl comment in scan_handler.rs). On-demand materialization runs
/// mid-session, AFTER the sources phase, so an unconditional
/// `qualified.insert` in `populate_from_symbols` inverts that invariant:
/// the compiled JAR's synthetic one-line-per-symbol location clobbers the
/// real parsed entry. Downstream, completion's member enumeration
/// (`symbols_from_nested_type`) range-nests inside the class's span — a
/// one-line synthetic class has no interior, so ALL members (e.g.
/// `setState` on a library base class) vanish from completion while hover
/// (name-keyed) keeps working. This pins the invariant order-independently.
#[test]
fn on_demand_materialization_must_not_clobber_parsed_qualified_entries() {
    let indexer = idx();

    // Simulate the sources-JAR pipeline having already parsed the real
    // class (multi-line body, real member ranges) into `files`/`qualified`.
    let sources_uri = Url::parse("file:///sources/com/lib/MviViewModel.kt").unwrap();
    indexer.index_content(
        &sources_uri,
        "package com.lib\nopen class MviViewModel {\n    fun setState() {}\n}\n",
    );
    let before = indexer
        .qualified
        .get("com.lib.MviViewModel")
        .and_then(|sym_loc| indexer.file_table.location(*sym_loc))
        .expect("sources-backed FQN entry must exist before materialization");
    assert_eq!(before.uri, sources_uri);

    // Now the compiled JAR containing the same class materializes on demand.
    let compiled = vec![crate::sidecar::SidecarSymbol {
        name: "MviViewModel".to_owned(),
        kind: "class".to_owned(),
        container: String::new(),
        detail: "class MviViewModel".to_owned(),
        doc: String::new(),
        type_params: Vec::new(),
        extension_receiver_type: String::new(),
        trailing_lambda: false,
        deprecated: false,
        pkg: "com.lib".to_owned(),
        top_level: true,
        supers: vec![],
    }];
    populate_from_symbols(
        &indexer,
        "/home/test/.gradle/caches/mvi-lib-1.0.jar".as_ref(),
        &compiled,
    );

    let after = indexer
        .qualified
        .get("com.lib.MviViewModel")
        .and_then(|sym_loc| indexer.file_table.location(*sym_loc))
        .expect("FQN entry must survive materialization");
    assert_eq!(
        after.uri, sources_uri,
        "a parsed (sources-backed) qualified entry must win over the \
         compiled JAR's synthetic location regardless of which pipeline \
         ran last — on-demand materialization must not clobber it"
    );
}

#[test]
fn jar_symbol_resolves_via_import() {
    let indexer = idx();
    let jar_path = "/home/test/.gradle/caches/coroutines-core-1.7.3.jar";

    let symbols = vec![make_sidecar_symbol(
        "Job",
        "interface",
        "interface kotlinx.coroutines.Job",
        "",
    )];
    populate_from_symbols(&indexer, jar_path.as_ref(), &symbols);

    let user_uri = Url::parse("file:///src/main/Main.kt").unwrap();
    let user_source =
        "package com.example.main\n\nimport kotlinx.coroutines.Job\n\nfun example(): Job = TODO()";
    indexer.index_content(&user_uri, user_source);

    let locs = crate::resolver::resolve_symbol(&indexer, "Job", None, &user_uri);
    assert!(
        !locs.is_empty(),
        "Job should resolve from user file via import; got 0 locations"
    );
}

#[test]
fn jar_file_data_accessible_via_file_data_for() {
    let indexer = idx();
    let jar_path = "/home/test/.gradle/caches/retrofit-2.9.0.jar";

    let symbols = vec![
        make_sidecar_symbol("Retrofit", "class", "class retrofit2.Retrofit", ""),
        make_sidecar_symbol(
            "Builder",
            "class",
            "class retrofit2.Retrofit.Builder",
            "Retrofit",
        ),
    ];
    populate_from_symbols(&indexer, jar_path.as_ref(), &symbols);

    let jar_uri_str = format!("jar:file://{}", jar_path);
    let file_data = indexer.file_data_for(&jar_uri_str);
    assert!(
        file_data.is_some(),
        "jar_files should be accessible via file_data_for"
    );

    let fd = file_data.unwrap();
    assert_eq!(fd.symbols.len(), 2);
    assert_eq!(fd.package.as_deref(), Some("retrofit2"));
}

#[test]
fn jar_extension_visible_in_dot_completion() {
    let indexer = idx();
    let jar_path = "/home/test/.gradle/caches/coroutines-core-1.7.3.jar";

    let symbols = vec![
        make_sidecar_extension(
            "launch",
            "CoroutineScope",
            "fun CoroutineScope.launch(block: suspend () -> Unit): Job",
        ),
        make_sidecar_extension(
            "async",
            "CoroutineScope",
            "fun CoroutineScope.async(block: suspend () -> Unit): Deferred<T>",
        ),
    ];
    populate_from_symbols(&indexer, jar_path.as_ref(), &symbols);

    let entries = indexer.extension_by_receiver.get("CoroutineScope");
    assert!(
        entries.is_some(),
        "CoroutineScope should be in extension_by_receiver"
    );
    let entries = entries.unwrap();
    let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
    assert!(
        names.contains(&"launch"),
        "launch should be in extension entries"
    );
    assert!(
        names.contains(&"async"),
        "async should be in extension entries"
    );
}

#[test]
fn jar_symbols_survive_reset_index_state() {
    let indexer = idx();
    let jar_path = "/home/test/.gradle/caches/coroutines-core-1.7.3.jar";

    let symbols = vec![make_sidecar_symbol(
        "Job",
        "interface",
        "interface kotlinx.coroutines.Job",
        "",
    )];
    populate_from_symbols(&indexer, jar_path.as_ref(), &symbols);

    assert_eq!(indexer.lookup_definitions("Job").len(), 1);

    indexer.reset_index_state();

    let jar_locs = indexer.lookup_definitions("Job");
    assert_eq!(
        jar_locs.len(),
        1,
        "JAR symbols should survive reset_index_state"
    );
}

#[test]
fn clear_jar_index_removes_jar_symbols() {
    let indexer = idx();
    let jar_path = "/home/test/.gradle/caches/coroutines-core-1.7.3.jar";

    let symbols = vec![make_sidecar_symbol(
        "Job",
        "interface",
        "interface kotlinx.coroutines.Job",
        "",
    )];
    populate_from_symbols(&indexer, jar_path.as_ref(), &symbols);
    assert_eq!(indexer.lookup_definitions("Job").len(), 1);

    indexer.clear_jar_index();

    assert!(
        indexer.lookup_definitions("Job").is_empty(),
        "JAR symbols should be gone after clear_jar_index"
    );
}

#[test]
fn jar_reindex_no_duplicates() {
    let indexer = idx();
    let jar_path = "/home/test/.gradle/caches/coroutines-core-1.7.3.jar";

    let symbols = vec![make_sidecar_symbol(
        "Job",
        "interface",
        "interface kotlinx.coroutines.Job",
        "",
    )];

    populate_from_symbols(&indexer, jar_path.as_ref(), &symbols);
    populate_from_symbols(&indexer, jar_path.as_ref(), &symbols);

    let locs = indexer.lookup_definitions("Job");
    assert_eq!(
        locs.len(),
        1,
        "re-indexing same JAR should not produce duplicate definitions"
    );
}

#[test]
fn jar_qualified_name_in_qualified_index() {
    let indexer = idx();
    let jar_path = "/home/test/.gradle/caches/retrofit-2.9.0.jar";

    let symbols = vec![make_sidecar_symbol(
        "Retrofit",
        "class",
        "class retrofit2.Retrofit",
        "",
    )];
    populate_from_symbols(&indexer, jar_path.as_ref(), &symbols);

    let loc = indexer.qualified.get("retrofit2.Retrofit");
    assert!(
        loc.is_some(),
        "retrofit2.Retrofit should be in qualified index"
    );
}

#[test]
fn jar_qualified_member_resolves_for_inferred_but_unimported_receiver_type() {
    // A variable's type can be correctly INFERRED (e.g. via a JAR function's
    // return type, `scope.async { ... }` returning `Deferred<T>`) without
    // ever being explicitly imported in the referencing file -- Kotlin
    // doesn't require an import for a type used only through inference.
    // `find_definition_qualified` is called with that inferred type name as
    // the qualifier (see `cst_symbol.rs`'s `receiver_type`), so qualified
    // member lookup must not depend on the file's own import list to resolve
    // the qualifier root -- real, measured gap: `Deferred<T>.await()` (and
    // any JAR type used only via inference) resolved to zero candidates.
    let indexer = idx();
    populate_from_symbols(
        &indexer,
        "/home/test/.gradle/caches/coroutines-core-1.7.3.jar".as_ref(),
        &[
            make_sidecar_symbol(
                "Deferred",
                "interface",
                "interface kotlinx.coroutines.Deferred",
                "",
            ),
            make_sidecar_symbol("await", "fun", "suspend fun await(): T", "Deferred"),
        ],
    );

    let user_uri = Url::parse("file:///src/main/Main.kt").unwrap();
    // Deliberately no `import kotlinx.coroutines.Deferred` -- the file only
    // ever uses `Deferred` via inference.
    indexer.index_content(&user_uri, "package com.example\nfun test() {}");

    let locs = indexer.find_definition_qualified("await", Some("Deferred"), &user_uri);
    assert!(
        !locs.is_empty(),
        "await should resolve on an inferred-but-unimported JAR receiver type; got 0 locations"
    );
}

#[test]
fn jar_qualified_member_ambiguous_root_narrowed_by_sibling_import_package() {
    // Real, measured Moneta collision: `kotlinx.coroutines.Deferred` and an
    // unrelated `com.google.firebase.components.Deferred` share a bare name.
    // A file that calls `.await()` on an inferred `Deferred` almost never
    // spells out `import kotlinx.coroutines.Deferred` (it's never written as
    // a literal type), but DOES import a sibling from the same package
    // (`kotlinx.coroutines.async`, the function that produced the inferred
    // value) -- real, available evidence the denylist/module-scoped
    // tie-breaks can't use (no denylist entry applies, and this workspace
    // has no `workspace.json` module-dependency data).
    let indexer = idx();
    populate_from_symbols(
        &indexer,
        "/home/test/.gradle/caches/coroutines-core-1.7.3.jar".as_ref(),
        &[
            make_sidecar_symbol(
                "Deferred",
                "interface",
                "interface kotlinx.coroutines.Deferred",
                "",
            ),
            make_sidecar_symbol("await", "fun", "suspend fun await(): T", "Deferred"),
        ],
    );
    populate_from_symbols(
        &indexer,
        "/home/test/.gradle/caches/firebase-components-19.0.0.aar".as_ref(),
        &[make_sidecar_symbol(
            "Deferred",
            "class",
            "class com.google.firebase.components.Deferred",
            "",
        )],
    );

    let user_uri = Url::parse("file:///src/main/Main.kt").unwrap();
    // No `import ...Deferred` at all (used only via inference) -- but DOES
    // import a sibling symbol from the real package.
    indexer.index_content(
        &user_uri,
        "package com.example\nimport kotlinx.coroutines.async\nfun test() {}",
    );

    let locs = indexer.find_definition_qualified("await", Some("Deferred"), &user_uri);
    assert_eq!(
        locs.len(),
        1,
        "await should resolve uniquely via the sibling-import package tie-break, \
         not decline as ambiguous; got: {:?}",
        locs
    );
    assert!(
        locs[0].uri.as_str().contains("coroutines-core"),
        "must resolve to the kotlinx.coroutines Deferred, not the unrelated \
         firebase-components one; got: {:?}",
        locs[0]
    );
}

#[test]
fn empty_sidecar_symbols_no_crash() {
    let indexer = idx();
    let jar_path = "/home/test/.gradle/caches/empty-1.0.jar";

    let symbols: Vec<SidecarSymbol> = vec![];
    let count = populate_from_symbols(&indexer, jar_path.as_ref(), &symbols);
    assert_eq!(count, 0, "empty symbols should produce 0 count");

    assert!(indexer.jar_files.is_empty());
    assert!(indexer.jar_definitions.is_empty());
}

#[test]
fn jar_symbol_in_no_rg_resolution() {
    let indexer = idx();
    populate_from_symbols(
        &indexer,
        "/home/test/.gradle/caches/coroutines-core-1.7.3.jar".as_ref(),
        &[make_sidecar_symbol(
            "Job",
            "interface",
            "interface kotlinx.coroutines.Job",
            "",
        )],
    );

    let user_uri = Url::parse("file:///src/main/Main.kt").unwrap();
    indexer.index_content(&user_uri, "package com.example\nfun test() {}");

    let locs = crate::resolver::resolve_symbol_no_rg(&indexer, "Job", &user_uri);
    assert!(
        !locs.is_empty(),
        "JAR symbol Job should be found via no-rg fallback; got: {:?}",
        locs
    );
}

#[test]
fn multiple_jars_same_symbol_name() {
    let indexer = idx();

    let jar1 = "/home/test/.gradle/caches/lib-a-1.0.jar";
    let jar2 = "/home/test/.gradle/caches/lib-b-2.0.jar";

    populate_from_symbols(
        &indexer,
        jar1.as_ref(),
        &[make_sidecar_symbol(
            "Builder",
            "class",
            "class com.lib_a.Builder",
            "",
        )],
    );
    populate_from_symbols(
        &indexer,
        jar2.as_ref(),
        &[make_sidecar_symbol(
            "Builder",
            "class",
            "class com.lib_b.Builder",
            "",
        )],
    );

    let locs = indexer.lookup_definitions("Builder");
    assert_eq!(
        locs.len(),
        2,
        "two different JARs with same symbol name should produce 2 locations"
    );
}

#[test]
fn jar_uri_registered_as_library() {
    let indexer = idx();
    let jar_path = "/home/test/.gradle/caches/retrofit-2.9.0.jar";

    populate_from_symbols(
        &indexer,
        jar_path.as_ref(),
        &[make_sidecar_symbol(
            "Retrofit",
            "class",
            "class retrofit2.Retrofit",
            "",
        )],
    );

    let jar_uri_str = format!("jar:file://{}", jar_path);
    assert!(
        indexer.is_library_uri(&Url::parse(&jar_uri_str).unwrap()),
        "JAR URI should be registered in library_uris"
    );
}

#[test]
fn ensure_file_data_returns_jar_file_data() {
    let indexer = idx();
    let jar_path = "/home/test/.gradle/caches/retrofit-2.9.0.jar";

    populate_from_symbols(
        &indexer,
        jar_path.as_ref(),
        &[make_sidecar_symbol(
            "Retrofit",
            "class",
            "class retrofit2.Retrofit",
            "",
        )],
    );

    let jar_uri = jar_uri(jar_path);
    let file_data = crate::resolver::ensure_file_data(&indexer, &jar_uri);
    assert!(
        file_data.is_some(),
        "ensure_file_data should return JAR FileData"
    );
    let fd = file_data.unwrap();
    assert_eq!(fd.source_set, SourceSet::Library);
    assert_eq!(fd.symbols.len(), 1);
}

#[test]
fn jar_package_inferred_from_detail() {
    let indexer = idx();
    let jar_path = "/home/test/.gradle/caches/compose-ui-1.5.0.jar";

    let symbols = vec![
        make_sidecar_symbol("Column", "fun", "fun Column(modifier: Modifier): Unit", ""),
        make_sidecar_symbol("Row", "fun", "fun Row(modifier: Modifier): Unit", ""),
    ];
    populate_from_symbols(&indexer, jar_path.as_ref(), &symbols);

    let jar_uri_str = format!("jar:file://{}", jar_path);
    let fd = indexer.jar_files.get(&jar_uri_str).unwrap();

    assert!(
        fd.package.is_none(),
        "package should be None when detail has no dotted FQN; got: {:?}",
        fd.package
    );
}

#[test]
fn jar_package_inferred_from_class_symbol_only() {
    // Regression: package must come from class-like symbols, not functions whose
    // detail contains a member-access dot (e.g. "fun CoroutineScope.launch(...)").
    // Previously a function detail with a dot could poison package inference to
    // pick "CoroutineScope" as the package.
    let indexer = idx();
    let jar_path = "/home/test/.gradle/caches/coroutines-core-1.7.3.jar";

    let symbols = vec![
        // Function detail has a dot that is NOT a package separator.
        make_sidecar_symbol(
            "launch",
            "fun",
            "fun CoroutineScope.launch(block: suspend () -> Unit): Job",
            "CoroutineScopeKt",
        ),
        // Class detail has the real package.
        make_sidecar_symbol("Job", "interface", "interface kotlinx.coroutines.Job", ""),
    ];
    populate_from_symbols(&indexer, jar_path.as_ref(), &symbols);

    let jar_uri_str = format!("jar:file://{}", jar_path);
    let fd = indexer.jar_files.get(&jar_uri_str).unwrap();
    assert_eq!(
        fd.package.as_deref(),
        Some("kotlinx.coroutines"),
        "package must be inferred from the class-like symbol, not the function"
    );

    // The qualified index must also reflect the correct package.
    let job_loc = indexer.qualified.get("kotlinx.coroutines.Job");
    assert!(
        job_loc.is_some(),
        "kotlinx.coroutines.Job must be in the qualified index"
    );
    // And the bad package candidate must NOT pollute the qualified index.
    let bad_loc = indexer.qualified.get("CoroutineScope.launch");
    assert!(
        bad_loc.is_none(),
        "CoroutineScope.launch must NOT be in the qualified index"
    );
}

#[test]
fn jar_package_none_when_only_function_details() {
    // If the JAR only exposes function symbols (no classes with FQN),
    // package inference should yield None — not a fake value from a function
    // detail that happens to contain dots.
    let indexer = idx();
    let jar_path = "/home/test/.gradle/caches/anonymous-fn-only-1.0.jar";

    let symbols = vec![make_sidecar_symbol(
        "doWork",
        "fun",
        "fun Worker.doWork(): Result",
        "Worker",
    )];
    populate_from_symbols(&indexer, jar_path.as_ref(), &symbols);

    let jar_uri_str = format!("jar:file://{}", jar_path);
    let fd = indexer.jar_files.get(&jar_uri_str).unwrap();
    assert!(
        fd.package.is_none(),
        "package must be None when only function/property details are present; got: {:?}",
        fd.package
    );
}

#[test]
fn jar_fqn_detail_populates_qualified_index() {
    let indexer = idx();
    let jar_path = "/home/test/.gradle/caches/core-ktx-1.12.0.jar";

    let symbols = vec![make_sidecar_symbol(
        "ComponentActivity",
        "class",
        "class androidx.activity.ComponentActivity",
        "",
    )];
    populate_from_symbols(&indexer, jar_path.as_ref(), &symbols);

    let loc = indexer.qualified.get("androidx.activity.ComponentActivity");
    assert!(
        loc.is_some(),
        "FQN from detail should be in qualified index"
    );
}

// ============================================================================
// End-to-end smoke tests (real I/O — kept small)
// ============================================================================

/// Create a sources JAR on disk in the standard Gradle cache layout
/// `caches/modules-2/files-2.1/group/artifact/version/hash/artifact-version-sources.jar`.
/// This is the I/O path the production `index_sources_jars` walks; the unit
/// tests above bypass it via `mock_jar_entries` for speed.
fn write_sources_jar(
    gradle_home: &std::path::Path,
    group: &str,
    artifact: &str,
    version: &str,
    sources: &[(&str, &str)],
) -> std::path::PathBuf {
    let jar_dir = gradle_home
        .join("caches")
        .join("modules-2")
        .join("files-2.1")
        .join(group)
        .join(artifact)
        .join(version)
        .join("abc123");
    std::fs::create_dir_all(&jar_dir).unwrap();

    let jar_path = jar_dir.join(format!("{artifact}-{version}-sources.jar"));
    let file = std::fs::File::create(&jar_path).unwrap();
    let mut writer = zip::ZipWriter::new(file);
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);

    for (path, content) in sources {
        writer.start_file_from_path(path, options).unwrap();
        writer.write_all(content.as_bytes()).unwrap();
    }
    writer.finish().unwrap();
    jar_path
}

#[test]
fn scan_gradle_jars_split_dedups_to_latest_version() {
    // Sets up a tempdir mimicking the Gradle module cache layout with two
    // versions of the same artifact (one compiled, one sources).  Asserts
    // that the scan keeps only the latest version of each.
    let tmpdir = tempfile::tempdir().unwrap();
    write_sources_jar(
        tmpdir.path(),
        "com.example",
        "lib-core",
        "1.0.0",
        &[("META-INF/foo", "ignored")],
    );
    write_sources_jar(
        tmpdir.path(),
        "com.example",
        "lib-core",
        "2.0.0",
        &[("META-INF/foo", "ignored")],
    );

    let (compiled, sources) = crate::indexer::jar::scan_gradle_jars_split(Some(tmpdir.path()));

    // Two sources JARs found total, but only the latest version survives.
    assert_eq!(
        sources.len(),
        1,
        "scan must dedup two versions of the same artifact to the latest"
    );
    assert!(
        sources[0].to_string_lossy().contains("2.0.0"),
        "latest version (2.0.0) should win, got: {}",
        sources[0].display()
    );
    assert!(
        compiled.is_empty(),
        "no compiled JARs were created in this test"
    );
}

/// Create a compiled (non-sources) JAR on disk in the standard Gradle cache
/// layout, mirroring [`write_sources_jar`] but without the `-sources` suffix
/// so it lands in `scan_gradle_jars_split`'s compiled-JAR result instead of
/// its sources-JAR result.
fn write_compiled_jar(
    gradle_home: &std::path::Path,
    group: &str,
    artifact: &str,
    version: &str,
    entries: &[(&str, &str)],
) -> std::path::PathBuf {
    let jar_dir = gradle_home
        .join("caches")
        .join("modules-2")
        .join("files-2.1")
        .join(group)
        .join(artifact)
        .join(version)
        .join("abc123");
    std::fs::create_dir_all(&jar_dir).unwrap();

    let jar_path = jar_dir.join(format!("{artifact}-{version}.jar"));
    let file = std::fs::File::create(&jar_path).unwrap();
    let mut writer = zip::ZipWriter::new(file);
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);

    for (path, content) in entries {
        writer.start_file_from_path(*path, options).unwrap();
        writer.write_all(content.as_bytes()).unwrap();
    }
    writer.finish().unwrap();
    jar_path
}

#[test]
fn scan_gradle_jars_split_excludes_known_build_tooling_jars() {
    // A synthetic Gradle-cache-shaped tempdir holding: a real runtime jar, a
    // build-tooling jar excluded by groupId (`com.intellij`), a build-tooling
    // jar excluded by a specific groupId/artifactId pair
    // (`org.jetbrains.kotlin:kotlin-compiler-embeddable`), and a REAL runtime
    // jar from that same groupId (`kotlin-stdlib`) to prove the filter is
    // artifact-scoped rather than dropping the whole group.
    let tmpdir = tempfile::tempdir().unwrap();
    write_compiled_jar(
        tmpdir.path(),
        "androidx.core",
        "core-ktx",
        "1.13.0",
        &[("androidx/core/content/ContextCompat.class", "stub")],
    );
    write_compiled_jar(
        tmpdir.path(),
        "com.intellij",
        "annotations",
        "12.0",
        &[("org/jetbrains/annotations/NotNull.class", "stub")],
    );
    write_compiled_jar(
        tmpdir.path(),
        "org.jetbrains.kotlin",
        "kotlin-compiler-embeddable",
        "2.2.21",
        &[(
            "org/jetbrains/kotlin/com/intellij/diagnostic/Activity.class",
            "stub",
        )],
    );
    write_compiled_jar(
        tmpdir.path(),
        "org.jetbrains.kotlin",
        "kotlin-stdlib",
        "2.2.21",
        &[("kotlin/collections/CollectionsKt.class", "stub")],
    );

    let (compiled, _) = crate::indexer::jar::scan_gradle_jars_split(Some(tmpdir.path()));

    let survivors: Vec<String> = compiled
        .iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect();
    assert!(
        survivors.iter().any(|path| path.contains("core-ktx")),
        "real runtime jar core-ktx must survive the scan, got: {survivors:?}"
    );
    assert!(
        survivors.iter().any(|path| path.contains("kotlin-stdlib")),
        "real runtime jar kotlin-stdlib must survive the scan even though its \
         groupId also hosts an excluded artifact, got: {survivors:?}"
    );
    assert!(
        !survivors
            .iter()
            .any(|path| path.contains("com.intellij") || path.contains("annotations-12.0")),
        "com.intellij:annotations is a known build-tooling groupId and must be excluded, got: {survivors:?}"
    );
    assert!(
        !survivors
            .iter()
            .any(|path| path.contains("kotlin-compiler-embeddable")),
        "kotlin-compiler-embeddable is a known build-tooling artifact and must be excluded, got: {survivors:?}"
    );
    assert_eq!(
        survivors.len(),
        2,
        "expected exactly the two real runtime jars to survive, got: {survivors:?}"
    );
}

#[test]
fn scan_gradle_jars_split_keeps_lint_api_but_excludes_lint_tooling() {
    // `com.android.tools.lint` was excluded as a whole group, but `lint-api`
    // (com.android.tools.lint.detector.api.Detector/Issue/...) is a genuine
    // compile-time dependency for any project that writes custom Android
    // Lint rules, and `lint-tests` (`checks.infrastructure.TestLintTask`)
    // is the standard `testImplementation` harness for testing them —
    // unlike `lint-checks` (AOSP's own bundled built-in check
    // implementations), which really is tooling-only. Mirrors the
    // artifact-scoped precedent `kotlin-compiler-embeddable` already sets:
    // narrow the exclusion within the group instead of dropping it whole.
    // All three artifact names are real, verified against a live Gradle
    // cache (`com.android.tools.lint:{lint-api,lint-tests,lint-checks}`).
    let tmpdir = tempfile::tempdir().unwrap();
    write_compiled_jar(
        tmpdir.path(),
        "com.android.tools.lint",
        "lint-api",
        "31.0.0",
        &[("com/android/tools/lint/detector/api/Detector.class", "stub")],
    );
    write_compiled_jar(
        tmpdir.path(),
        "com.android.tools.lint",
        "lint-tests",
        "31.0.0",
        &[(
            "com/android/tools/lint/checks/infrastructure/TestLintTask.class",
            "stub",
        )],
    );
    write_compiled_jar(
        tmpdir.path(),
        "com.android.tools.lint",
        "lint-checks",
        "31.0.0",
        &[("com/android/tools/lint/checks/ApiDetector.class", "stub")],
    );

    let (compiled, _) = crate::indexer::jar::scan_gradle_jars_split(Some(tmpdir.path()));

    let survivors: Vec<String> = compiled
        .iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect();
    assert!(
        survivors.iter().any(|path| path.contains("lint-api")),
        "lint-api is a real compile-time dependency for custom Lint rule authors \
         and must survive the scan, got: {survivors:?}"
    );
    assert!(
        survivors.iter().any(|path| path.contains("lint-tests")),
        "lint-tests is the real testImplementation harness for custom Lint rule tests \
         and must survive the scan, got: {survivors:?}"
    );
    assert!(
        !survivors.iter().any(|path| path.contains("lint-checks")),
        "lint-checks (AOSP's own bundled built-in check implementations) is \
         tooling-only and must still be excluded, got: {survivors:?}"
    );
}

#[test]
fn scan_gradle_jars_split_excludes_internal_only_build_tooling_artifacts() {
    // `kotlin-gradle-plugin` embeds internal compiler machinery under
    // shaded common names (`Serializable`, `Comparable`, `Enum`, ...) that
    // collide with real app hierarchy walks in 48% of measured ambiguous
    // cases, but it is deliberately NOT excluded (it is genuinely imported
    // by real build-logic convention-plugin source, see the comment above
    // `KNOWN_BUILD_TOOLING_ARTIFACTS`). Its internal-only siblings
    // (`kotlin-gradle-plugin-idea-proto`, `kotlin-build-tools-cri-impl`,
    // `kotlin-build-tools-impl`) and the repackaged legacy Android dexer
    // (`dalvik-dx`) have no such legitimate use and must still be excluded.
    let tmpdir = tempfile::tempdir().unwrap();
    write_compiled_jar(
        tmpdir.path(),
        "org.jetbrains.kotlin",
        "kotlin-stdlib",
        "2.2.21",
        &[("kotlin/collections/CollectionsKt.class", "stub")],
    );
    write_compiled_jar(
        tmpdir.path(),
        "org.jetbrains.kotlin",
        "kotlin-gradle-plugin",
        "1.9.24",
        &[(
            "org/jetbrains/kotlin/gradle/tasks/KotlinCompile.class",
            "stub",
        )],
    );
    write_compiled_jar(
        tmpdir.path(),
        "org.jetbrains.kotlin",
        "kotlin-gradle-plugin-idea-proto",
        "2.4.10",
        &[("org/jetbrains/kotlin/gradle/idea/proto/Enum.class", "stub")],
    );
    write_compiled_jar(
        tmpdir.path(),
        "org.jetbrains.kotlin",
        "kotlin-build-tools-cri-impl",
        "2.4.10",
        &[(
            "org/jetbrains/kotlin/buildtools/internal/cri/Serializable.class",
            "stub",
        )],
    );
    write_compiled_jar(
        tmpdir.path(),
        "org.jetbrains.kotlin",
        "kotlin-build-tools-impl",
        "2.4.10",
        &[(
            "org/jetbrains/kotlin/buildtools/internal/Type.class",
            "stub",
        )],
    );
    write_compiled_jar(
        tmpdir.path(),
        "com.jakewharton.android.repackaged",
        "dalvik-dx",
        "9.0.0_r3",
        &[("com/android/dx/Type.class", "stub")],
    );

    let (compiled, _) = crate::indexer::jar::scan_gradle_jars_split(Some(tmpdir.path()));

    let survivors: Vec<String> = compiled
        .iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect();
    assert!(
        survivors.iter().any(|path| path.contains("kotlin-stdlib")),
        "real runtime jar kotlin-stdlib must survive the scan, got: {survivors:?}"
    );
    assert!(
        survivors
            .iter()
            .any(|path| path.contains("kotlin-gradle-plugin-1.9.24")),
        "kotlin-gradle-plugin itself must survive the scan -- it is genuinely \
         imported by real build-logic convention-plugin source, got: {survivors:?}"
    );
    assert!(
        !survivors
            .iter()
            .any(|path| path.contains("kotlin-gradle-plugin-idea-proto")),
        "kotlin-gradle-plugin-idea-proto is internal-only and must be excluded, got: {survivors:?}"
    );
    assert!(
        !survivors
            .iter()
            .any(|path| path.contains("kotlin-build-tools-cri-impl")),
        "kotlin-build-tools-cri-impl is internal-only and must be excluded, got: {survivors:?}"
    );
    assert!(
        !survivors
            .iter()
            .any(|path| path.contains("kotlin-build-tools-impl")),
        "kotlin-build-tools-impl is internal-only and must be excluded, got: {survivors:?}"
    );
    assert!(
        !survivors.iter().any(|path| path.contains("dalvik-dx")),
        "dalvik-dx is the repackaged legacy Android dexer and must be excluded, got: {survivors:?}"
    );
    assert_eq!(
        survivors.len(),
        2,
        "expected exactly kotlin-stdlib and kotlin-gradle-plugin to survive, got: {survivors:?}"
    );
}

#[test]
fn index_sources_jars_end_to_end_with_real_jar() {
    // End-to-end smoke: walk the real Gradle cache + extract + parse + insert.
    // One small JAR, one .kt file.  Exercises the slow I/O path that
    // `index_jar_entries` bypasses.
    let tmpdir = tempfile::tempdir().unwrap();
    write_sources_jar(
        tmpdir.path(),
        "com.example",
        "e2e",
        "1.0.0",
        &[(
            "com/example/e2e/Core.kt",
            "package com.example.e2e\n\nclass Core\n",
        )],
    );

    let indexer = idx();
    let cache_dir = tempfile::tempdir().unwrap();
    let total = crate::indexer::jar::index_sources_jars(
        &indexer,
        Some(tmpdir.path()),
        Some(cache_dir.path()),
    );
    assert!(total > 0, "end-to-end index should parse the JAR");

    let core_locs = indexer.definitions.get("Core");
    assert!(
        core_locs.is_some(),
        "Core class from real JAR should be in definitions"
    );
}

/// Cold (parse-miss) and warm (parse-cache-hit) indexing of the same
/// sources JAR must agree on which symbols are indexed: contributions are
/// built from the stripped resident copy on both paths, so
/// private/internal members appear on neither and public/extension
/// members on both.
#[test]
fn sources_jar_cold_and_warm_indexing_agree_on_visible_symbols() {
    let tmpdir = tempfile::tempdir().unwrap();
    write_sources_jar(
        tmpdir.path(),
        "com.example",
        "e2e",
        "1.0.0",
        &[(
            "com/example/e2e/Core.kt",
            "package com.example.e2e\n\nclass PublicCore {\n    fun visibleFun(): Int = 1\n    private fun hiddenFun(): Int = 2\n    internal fun moduleFun(): Int = 3\n}\n\nfun String.libraryExt(): String = this\n",
        )],
    );
    let cache_dir = tempfile::tempdir().unwrap();

    let cold_indexer = idx();
    let cold_total = crate::indexer::jar::index_sources_jars(
        &cold_indexer,
        Some(tmpdir.path()),
        Some(cache_dir.path()),
    );
    let warm_indexer = idx();
    let warm_total = crate::indexer::jar::index_sources_jars(
        &warm_indexer,
        Some(tmpdir.path()),
        Some(cache_dir.path()),
    );
    assert!(cold_total > 0 && warm_total > 0);
    assert_eq!(cold_total, warm_total);

    for symbol_name in ["PublicCore", "visibleFun", "libraryExt"] {
        assert!(
            cold_indexer.definitions.contains_key(symbol_name),
            "cold index must contain {symbol_name}"
        );
        assert!(
            warm_indexer.definitions.contains_key(symbol_name),
            "warm index must contain {symbol_name}"
        );
    }
    for hidden_name in ["hiddenFun", "moduleFun"] {
        assert!(
            !cold_indexer.definitions.contains_key(hidden_name),
            "cold index must exclude non-public {hidden_name} (stripped)"
        );
        assert!(
            !warm_indexer.definitions.contains_key(hidden_name),
            "warm index must exclude non-public {hidden_name} (stripped)"
        );
    }
    assert!(cold_indexer
        .qualified
        .contains_key("com.example.e2e.PublicCore"));
    assert!(warm_indexer
        .qualified
        .contains_key("com.example.e2e.PublicCore"));
    for extensions_indexer in [&cold_indexer, &warm_indexer] {
        let has_library_extension = extensions_indexer
            .extension_by_receiver
            .get("String")
            .is_some_and(|entries| {
                entries
                    .iter()
                    .any(|extension| extension.name == "libraryExt")
            });
        assert!(
            has_library_extension,
            "libraryExt must be registered on String in both indexes"
        );
    }
}

// ============================================================================
// Mocked-entry unit tests (fast — no I/O, no zip crate)
// ============================================================================

/// Build a `Vec<(Url, String)>` representing sources-JAR entries — used to
/// exercise `index_jar_entries` without filesystem I/O.  Tests that need the
/// real Gradle cache walk + ZIP extraction should call `index_sources_jars`
/// directly (see the integration test at the bottom of this file).
fn mock_jar_entries(jar_path: &str, files: &[(&str, &str)]) -> Vec<(Url, String)> {
    let jar_uri = format!("jar:file://{}", jar_path);
    files
        .iter()
        .map(|(path, content)| {
            let entry_uri_str = format!("{}!/{}", jar_uri, path);
            let entry_uri = Url::parse(&entry_uri_str).expect("mock_jar_entries: valid URL");
            (entry_uri, content.to_string())
        })
        .collect()
}

#[test]
fn sources_jar_auto_mount_indexes_kotlin_files() {
    let indexer = idx();
    let jar_path = "/home/test/.gradle/caches/lib-core-1.0.jar";
    let entries = mock_jar_entries(
        jar_path,
        &[
            (
                "com/example/lib/Core.kt",
                "package com.example.lib\n\nclass Core {\n    fun greet(): String = \"hello\"\n}\n",
            ),
            (
                "com/example/lib/Utils.kt",
                "package com.example.lib\n\nfun utility() {}\n",
            ),
        ],
    );

    let total = crate::indexer::jar::index_jar_entries(&indexer, entries);

    assert!(total > 0, "should have indexed some symbols");

    // Verify the symbols landed in the main definitions index (not jar_definitions).
    let core_locs = indexer.definitions.get("Core");
    assert!(
        core_locs.is_some(),
        "Core should be in main definitions index"
    );
    let core_locs_vec = core_locs.unwrap().clone();
    assert_eq!(core_locs_vec.len(), 1);

    let greet_locs = indexer.definitions.get("greet");
    assert!(
        greet_locs.is_some(),
        "greet function should be in main definitions index"
    );

    // Verify the URI scheme is jar:file://
    let core_loc = indexer.file_table.location(core_locs_vec[0]).unwrap();
    assert!(
        core_loc.uri.as_str().starts_with("jar:file://"),
        "Core URI should be jar:file:// scheme; got: {}",
        core_loc.uri
    );
    // Verify it contains the !/ separator for the entry path.
    assert!(
        core_loc.uri.as_str().contains("!/"),
        "URI should contain !/ separator; got: {}",
        core_loc.uri
    );

    // Verify the file is a library file (not in jar_files).
    let uri_str = core_loc.uri.to_string();
    assert!(
        indexer.files.contains_key(&uri_str),
        "sources JAR entry should be in main files map"
    );
    assert!(
        !indexer.jar_files.contains_key(&uri_str),
        "sources JAR entry should NOT be in jar_files"
    );

    // Verify library_uris registration.
    assert!(
        indexer.is_library_uri(&core_loc.uri),
        "sources JAR entry URI should be in library_uris"
    );
}

#[test]
fn sources_jar_strips_lines_but_backfills_kdoc() {
    let indexer = idx();
    crate::indexer::jar::index_jar_entries(
        &indexer,
        mock_jar_entries(
            "/home/test/.gradle/caches/lib-core-1.0.jar",
            &[(
                "com/example/lib/Greeter.kt",
                "package com.example.lib\n\n/**\n * Greets the user.\n */\nfun greetUser(): String = \"hello\"\n",
            )],
        ),
    );

    let greet_locations: Vec<_> = indexer
        .definitions
        .get("greetUser")
        .expect("greetUser should be indexed")
        .clone();
    let location = indexer.file_table.location(greet_locations[0]).unwrap();
    let file_data = indexer
        .files
        .get(location.uri.as_str())
        .expect("sources JAR file should be retained without source text");
    assert!(
        file_data.lines.is_empty(),
        "sources JAR source text must be stripped from the resident copy"
    );
    let symbol = file_data
        .symbols
        .iter()
        .find(|symbol| symbol.name == "greetUser")
        .expect("greetUser symbol should be retained");
    assert!(
        symbol.doc().contains("Greets the user"),
        "KDoc must be backfilled into the cold fields before stripping; got: {:?}",
        symbol.doc()
    );
}

#[test]
fn sources_jar_scope_keeps_only_workspace_dependencies() {
    let indexer = idx();
    let kept_jar = std::path::PathBuf::from(
        "/home/test/.gradle/caches/modules-2/files-2.1/com.example/lib-core/1.0.0/abc123/lib-core-1.0.0-sources.jar",
    );
    let dropped_jar = std::path::PathBuf::from(
        "/home/test/.gradle/caches/modules-2/files-2.1/org.other/lib-other/2.0.0/def456/lib-other-2.0.0-sources.jar",
    );

    // No dependency data: keep everything (today's full scan).
    let unscoped = crate::indexer::jar::scope_sources_jars_to_workspace(
        &indexer,
        vec![kept_jar.clone(), dropped_jar.clone()],
    );
    assert_eq!(
        unscoped.len(),
        2,
        "empty dependency set must not filter any JAR"
    );

    // With dependency data: keep only the depended-on JAR.
    {
        let mut guard = indexer.module_dependencies.write().unwrap();
        guard.insert(
            std::path::PathBuf::from("/workspace/app"),
            std::collections::HashSet::from([crate::gradle_cache::GradleMeta {
                group: "com.example".to_owned(),
                artifact: "lib-core".to_owned(),
                version: "1.0.0".to_owned(),
            }]),
        );
    }
    let scoped = crate::indexer::jar::scope_sources_jars_to_workspace(
        &indexer,
        vec![kept_jar.clone(), dropped_jar],
    );
    assert_eq!(
        scoped,
        vec![kept_jar.clone()],
        "only the workspace dependency's sources JAR must be kept"
    );
    // Older pinned version: the scan dedups to the highest CACHED version
    // per (group, artifact) before filtering, so matching must ignore
    // version — a workspace pinning lib-core 0.0.1 must still keep the
    // cached 1.0.0 sources JAR for that artifact.
    {
        let mut guard = indexer.module_dependencies.write().unwrap();
        guard.insert(
            std::path::PathBuf::from("/workspace/app"),
            std::collections::HashSet::from([crate::gradle_cache::GradleMeta {
                group: "com.example".to_owned(),
                artifact: "lib-core".to_owned(),
                version: "0.0.1".to_owned(),
            }]),
        );
    }
    let scoped_older_version =
        crate::indexer::jar::scope_sources_jars_to_workspace(&indexer, vec![kept_jar.clone()]);
    assert_eq!(
        scoped_older_version,
        vec![kept_jar],
        "version must not participate in scope matching (scan already deduped by group+artifact)"
    );
}

#[test]
fn sources_jar_auto_mount_resolvable_via_import() {
    let indexer = idx();
    crate::indexer::jar::index_jar_entries(
        &indexer,
        mock_jar_entries(
            "/home/test/.gradle/caches/lib-core-1.0.jar",
            &[(
                "com/example/lib/Core.kt",
                "package com.example.lib\n\nclass Core {}\n",
            )],
        ),
    );

    // Write a user file that imports from the sources JAR.
    let user_uri = Url::parse("file:///src/main/Main.kt").unwrap();
    let user_source =
        "package com.example.main\n\nimport com.example.lib.Core\n\nfun example(): Core = Core()";
    indexer.index_content(&user_uri, user_source);

    let locs = crate::resolver::resolve_symbol(&indexer, "Core", None, &user_uri);
    assert!(
        !locs.is_empty(),
        "Core from sources JAR should resolve via import; got 0 locations"
    );

    // Verify the location points to the sources JAR entry.
    let loc = &locs[0];
    assert!(
        loc.uri.as_str().contains("!/com/example/lib/Core.kt"),
        "resolved location should point to the source file inside the JAR; got: {}",
        loc.uri
    );
}

#[test]
fn sources_jar_empty_entries_no_crash() {
    // No entries at all (the "empty JAR" case).  No .kt/.java files means
    // nothing to index.  We can express this directly with the mocked
    // helper without creating a real empty JAR.
    let indexer = idx();
    let total = crate::indexer::jar::index_jar_entries(&indexer, vec![]);
    assert_eq!(total, 0, "empty entries list should produce 0 symbols");
}

#[test]
fn sources_jar_dedup_latest_version() {
    // The dedup-to-latest-version happens in `scan_gradle_jars_split` at the
    // filesystem-discovery layer, not in the indexing layer.  This test
    // verifies that the indexing layer behaves correctly given the latest
    // version's entries (the older version's entries never reach it).
    //
    // For the scan-time dedup test, see `scan_gradle_jars_split` tests in
    // `indexer/scan_tests.rs` (or run `cargo test scan_gradle`).
    let indexer = idx();
    let total = crate::indexer::jar::index_jar_entries(
        &indexer,
        mock_jar_entries(
            "/home/test/.gradle/caches/lib-core-2.0.0-sources.jar",
            &[(
                "com/example/lib/New.kt",
                "package com.example.lib\n\nclass New {}\n",
            )],
        ),
    );
    assert!(total > 0);

    // Latest version is indexed.
    assert!(
        indexer.definitions.get("New").is_some(),
        "New class from v2.0.0 should be indexed"
    );
    // Older version never made it through scan, so it can't be in the index.
    assert!(
        indexer.definitions.get("Old").is_none(),
        "Old class from v1.0.0 should NOT be indexed (never reached this layer)"
    );
}

#[test]
fn sources_jar_extension_survives_reset_index_state() {
    // Regression F2: a sources-JAR extension entry must survive `reset_index_state`.
    //
    // Previously, `reset_index_state` checked `jar_files.contains_key(uri)` for
    // every `jar:file://` extension entry.  Sources-JAR entries live in the
    // main `files` map (not `jar_files`), so they were silently dropped, leaving
    // dot-completion for `viewModelScope.launch`-style extensions broken after
    // every workspace re-index.
    let indexer = idx();
    let total = crate::indexer::jar::index_jar_entries(
        &indexer,
        mock_jar_entries(
            "/home/test/.gradle/caches/lib-core-1.0.0-sources.jar",
            &[
                (
                    "com/example/lib/ViewModel.kt",
                    "package com.example.lib\n\nclass ViewModel\n",
                ),
                (
                    "com/example/lib/ViewModelExt.kt",
                    "package com.example.lib\n\nfun ViewModel.greet(): String = \"hi\"\n",
                ),
            ],
        ),
    );
    assert!(total > 0, "should have indexed some symbols");

    // Sanity check: extension entry for ViewModel exists with a jar:file://!/ URI.
    let entries = indexer
        .extension_by_receiver
        .get("ViewModel")
        .expect("ViewModel should have extension entries after index_sources_jars");
    let greet_entry = entries
        .iter()
        .find(|e| e.name == "greet")
        .expect("greet extension should be present");
    let greet_uri = greet_entry.file_uri.clone();
    assert!(
        greet_uri.starts_with("jar:file://") && greet_uri.contains("!/"),
        "greet entry URI should be a sources-JAR entry URI; got: {greet_uri}"
    );

    // The URI must live in the main `files` map (not `jar_files`) so that
    // `with_classified_source_set` + tree-sitter can re-derive metadata if needed.
    assert!(
        indexer.files.contains_key(&greet_uri),
        "sources-JAR entry URI must be in the main `files` map, not `jar_files`"
    );
    assert!(
        !indexer.jar_files.contains_key(&greet_uri),
        "sources-JAR entry URI must NOT be in `jar_files`"
    );

    // The actual reset: clear workspace-derived state.  JAR/sources entries
    // should survive (per the design intent: JAR symbols live in separate maps
    // and are only cleared on `clear_jar_index`).
    indexer.reset_index_state();

    let entries_after = indexer.extension_by_receiver.get("ViewModel");
    assert!(
        entries_after.is_some(),
        "sources-JAR extension entries must survive reset_index_state (F2 fix)"
    );
    let entries_after = entries_after.unwrap();
    let greet_entry = entries_after
        .iter()
        .find(|e| e.name == "greet")
        .expect("greet extension entry must still be present after reset");
    assert_eq!(
        greet_entry.file_uri, greet_uri,
        "greet entry URI must be unchanged after reset"
    );

    // The companion file_data must also be retained so the entry resolves
    // to real line numbers (not a synthetic 0,0).
    let fd = indexer
        .files
        .get(&greet_uri)
        .expect("sources-JAR FileData must still be in main `files` after reset");
    assert_eq!(
        fd.source_set,
        SourceSet::Library,
        "sources-JAR FileData must be classified as Library"
    );
    assert!(
        !fd.symbols.is_empty(),
        "sources-JAR FileData must still contain parsed symbols"
    );
}

#[test]
fn jar_pipeline_order_sources_wins_over_compiled() {
    // Regression F3: when both compiled-JAR and sources-JAR contribute the same
    // FQN to `qualified` / `extension_by_receiver`, the sources-JAR entry (real
    // line numbers from tree-sitter) must win over the compiled-JAR entry
    // (synthetic line indices from the sidecar).
    //
    // Simulates the order produced by `spawn_jar_indexing`: compiled-JAR first,
    // then sources-JAR.  Sources-JAR runs last and overwrites the synthetic
    // compiled-JAR entry with a real tree-sitter-parsed location.
    let indexer = idx();

    // Step 1: simulated compiled-JAR path.  In real code this is the sidecar
    // emitting a synthetic symbol with the same FQN.  We call
    // `populate_from_symbols` directly, which is the unit-level hook the
    // sidecar path uses to insert sidecar output.
    let compiled_jar_path = "/home/test/.gradle/caches/shared-compiled-1.0.jar";
    populate_from_symbols(
        &indexer,
        compiled_jar_path.as_ref(),
        &[make_sidecar_symbol(
            "Core",
            "class",
            "class com.example.shared.Core",
            "",
        )],
    );

    // Compiled path should have written a synthetic qualified entry.
    let compiled_uri = format!("jar:file://{}", compiled_jar_path);
    let compiled_sym_loc = *indexer
        .qualified
        .get("com.example.shared.Core")
        .expect("compiled-JAR should have populated qualified[com.example.shared.Core]");
    let compiled_loc = indexer
        .file_table
        .location(compiled_sym_loc)
        .expect("file_table must resolve the interned qualified entry");
    assert_eq!(
        compiled_loc.uri.as_str(),
        compiled_uri,
        "compiled-JAR qualified entry should use the compiled-JAR URI"
    );
    assert_eq!(
        compiled_loc.range.start.line, 0,
        "compiled entry has synthetic line 0"
    );

    // Step 2: sources-JAR path.  Real tree-sitter parse → real line numbers.
    crate::indexer::jar::index_jar_entries(
        &indexer,
        mock_jar_entries(
            "/home/test/.gradle/caches/shared-1.0.0-sources.jar",
            &[(
                "com/example/shared/Core.kt",
                "package com.example.shared\n\nclass Core {\n    fun hello(): String = \"hi\"\n}\n",
            )],
        ),
    );

    // Sources-JAR must have OVERWRITTEN the qualified entry.
    let sources_sym_loc = *indexer
        .qualified
        .get("com.example.shared.Core")
        .expect("qualified[com.example.shared.Core] must still exist after sources run");
    let sources_loc = indexer
        .file_table
        .location(sources_sym_loc)
        .expect("file_table must resolve the interned qualified entry");
    assert!(
        sources_loc.uri.as_str().contains("!/"),
        "qualified entry must now point to a sources-JAR entry URI (with !/); got: {}",
        sources_loc.uri
    );
    assert!(
        sources_loc.uri.as_str() != compiled_uri,
        "qualified entry must NOT still be the compiled-JAR URI"
    );
    // Real source has Core.kt starting at line 0 with `package`, then class on
    // line 2.  We don't assert exact line (tree-sitter indexing may vary) but
    // it must not be the synthetic "line 0, char 0..4" produced by the sidecar
    // adapter.
    assert_ne!(
        sources_loc.range.start.line, 0,
        "sources-JAR qualified entry must not have synthetic line 0"
    );
}

#[test]
fn sources_jar_reindex_no_duplicates() {
    // Regression F1: re-running `index_jar_entries` with the same set of
    // entries must not duplicate symbol entries.  Previously, the parallel
    // insert used `extend` on `definitions` / `packages` / `subtypes` /
    // `extension_by_receiver`, so a second run would double-count.
    let indexer = idx();
    let entries = mock_jar_entries(
        "/home/test/.gradle/caches/lib-core-1.0.0-sources.jar",
        &[
            (
                "com/example/lib/Core.kt",
                "package com.example.lib\n\nclass Core {\n    fun greet(): String = \"hi\"\n}\n",
            ),
            (
                "com/example/lib/Utils.kt",
                "package com.example.lib\n\nfun utility() {}\n",
            ),
        ],
    );

    // First run.
    let first = crate::indexer::jar::index_jar_entries(&indexer, entries.clone());
    assert!(first > 0, "first run should index some symbols");

    // Snapshot symbol counts after first run.
    let core_count_first = indexer
        .definitions
        .get("Core")
        .map(|v| v.len())
        .unwrap_or(0);
    let utils_pkg_count_first = indexer
        .packages
        .get("com.example.lib")
        .map(|v| v.len())
        .unwrap_or(0);
    let greet_count_first = indexer
        .definitions
        .get("greet")
        .map(|v| v.len())
        .unwrap_or(0);
    let utility_count_first = indexer
        .definitions
        .get("utility")
        .map(|v| v.len())
        .unwrap_or(0);

    assert_eq!(
        core_count_first, 1,
        "Core should have 1 location after first run"
    );
    assert_eq!(
        greet_count_first, 1,
        "greet should have 1 location after first run"
    );
    assert_eq!(
        utility_count_first, 1,
        "utility should have 1 location after first run"
    );
    assert_eq!(
        utils_pkg_count_first, 2,
        "com.example.lib package should have 2 URIs (Core.kt, Utils.kt)"
    );

    // Second run with the same entries — must not duplicate.
    let second = crate::indexer::jar::index_jar_entries(&indexer, entries);
    assert_eq!(
        second, first,
        "second run should re-index the same number of symbols"
    );

    let core_count_second = indexer
        .definitions
        .get("Core")
        .map(|v| v.len())
        .unwrap_or(0);
    let greet_count_second = indexer
        .definitions
        .get("greet")
        .map(|v| v.len())
        .unwrap_or(0);
    let utility_count_second = indexer
        .definitions
        .get("utility")
        .map(|v| v.len())
        .unwrap_or(0);
    let utils_pkg_count_second = indexer
        .packages
        .get("com.example.lib")
        .map(|v| v.len())
        .unwrap_or(0);

    assert_eq!(
        core_count_second, 1,
        "Core must still have exactly 1 location after re-run (was {core_count_first} before)"
    );
    assert_eq!(
        greet_count_second, 1,
        "greet must still have exactly 1 location after re-run"
    );
    assert_eq!(
        utility_count_second, 1,
        "utility must still have exactly 1 location after re-run"
    );
    assert_eq!(
        utils_pkg_count_second, 2,
        "com.example.lib package must still have 2 URIs after re-run"
    );
}

// ============================================================================
// Regression: package inference + import resolution
// ============================================================================

#[test]
fn jar_symbol_resolves_via_import_without_fqn_detail() {
    // Simulates a real JAR where sidecar details lack dotted FQNs.
    // Package inference should still work from other symbols.
    let indexer = idx();
    let jar_path = "/home/test/.gradle/caches/coroutines-core-1.7.3.jar";

    let symbols = vec![
        make_sidecar_symbol(
            "launch",
            "fun",
            "fun CoroutineScope.launch(block: suspend () -> Unit): Job",
            "CoroutineScopeKt",
        ),
        make_sidecar_symbol("Job", "interface", "interface kotlinx.coroutines.Job", ""),
    ];
    populate_from_symbols(&indexer, jar_path.as_ref(), &symbols);

    let user_uri = Url::parse("file:///src/main/Main.kt").unwrap();
    let user_source =
        "package com.example.main\n\nimport kotlinx.coroutines.Job\n\nfun example(): Job = TODO()";
    indexer.index_content(&user_uri, user_source);

    let locs = crate::resolver::resolve_symbol(&indexer, "Job", None, &user_uri);
    assert!(
        !locs.is_empty(),
        "Job should resolve via import even when other symbols lack FQN details; got 0 locations"
    );
}

#[test]
fn jar_symbol_resolves_via_import_with_no_fqn_at_all() {
    // Worst case: NO symbol has a dotted FQN in detail.
    // Package will be None, but import resolution should still work.
    let indexer = idx();
    let jar_path = "/home/test/.gradle/caches/mystery-lib-1.0.jar";

    let symbols = vec![make_sidecar_symbol(
        "doThing",
        "fun",
        "fun doThing(): Unit",
        "",
    )];
    populate_from_symbols(&indexer, jar_path.as_ref(), &symbols);

    let user_uri = Url::parse("file:///src/main/Main.kt").unwrap();
    let user_source =
        "package com.example.main\n\nimport mystery_lib.doThing\n\nfun example() = doThing()";
    indexer.index_content(&user_uri, user_source);

    let locs = crate::resolver::resolve_symbol(&indexer, "doThing", None, &user_uri);
    assert!(
        !locs.is_empty(),
        "doThing should resolve via import even with no FQN in detail; got 0 locations"
    );
}

#[test]
fn jar_nested_class_fqn_in_qualified_index() {
    let indexer = idx();
    let jar_path = "/home/test/.gradle/caches/retrofit-2.9.0.jar";

    let symbols = vec![
        make_sidecar_symbol("Retrofit", "class", "class retrofit2.Retrofit", ""),
        make_sidecar_symbol(
            "Builder",
            "class",
            "class retrofit2.Retrofit.Builder",
            "Retrofit",
        ),
    ];
    populate_from_symbols(&indexer, jar_path.as_ref(), &symbols);

    let loc = indexer.qualified.get("retrofit2.Retrofit.Builder");
    assert!(
        loc.is_some(),
        "retrofit2.Retrofit.Builder should be in qualified index"
    );

    let wrong_loc = indexer.qualified.get("retrofit2.Builder");
    assert!(
        wrong_loc.is_none(),
        "retrofit2.Builder (without container) should NOT be in qualified index"
    );
}

#[test]
fn nested_type_member_access_resolves_through_outer_type() {
    // `R.drawable.ic_account`: `R` is a top-level class, `drawable` a nested
    // CLASS of `R` (not a field), `ic_account` a property of `drawable`.
    // Regression for the #1 concentrated member-ref Gap in the
    // resolution-accuracy benchmark (Android's generated `R` class, but the
    // shape is general: any `Outer.Nested.leaf` chain where `Nested` is
    // itself a nested type, not a value).
    let indexer = idx();
    let jar_path = "/home/test/.gradle/caches/app-r-jar/R.jar";

    let symbols = vec![
        make_sidecar_symbol("R", "class", "class com.example.R", ""),
        make_sidecar_symbol("drawable", "class", "class com.example.R.drawable", "R"),
        // Matches the sidecar's real Java-fallback output for a plain
        // `public static int` field: the JVM primitive name is lowercase
        // ("int"), not the Kotlin-visible "Int" — see
        // `kotlin_primitive_type_name` in `resolver::infer_lines`.
        make_sidecar_symbol("ic_account", "val", "val ic_account: int", "drawable"),
    ];
    populate_from_symbols(&indexer, jar_path.as_ref(), &symbols);

    let uri = Url::parse("file:///src/Caller.kt").unwrap();

    // `drawable` is a nested TYPE of `R`, not a field — `field_type("R",
    // "drawable", ...)` must resolve to that nested type, not None.
    let nested_type = crate::resolver::Resolver::field_type(&indexer, "R", "drawable", &uri);
    assert!(
        nested_type.is_some(),
        "R.drawable must resolve as a nested-type receiver, got None"
    );
    let (nested_type_name, _) = nested_type.unwrap();

    // And the final hop, `.ic_account` on that nested type, must resolve too
    // — to "Int", the Kotlin-visible name for the field's raw Java "int".
    let leaf_type =
        crate::resolver::Resolver::field_type(&indexer, &nested_type_name, "ic_account", &uri);
    assert_eq!(
        leaf_type.map(|(t, _)| t).as_deref(),
        Some("Int"),
        "R.drawable.ic_account must resolve through the nested type {nested_type_name:?}, got None"
    );
}

#[test]
fn jar_enum_constant_resolves_with_enum_member_kind() {
    // The sidecar now emits an "enum_member" SymbolEntry for each of a
    // JAR-compiled enum class's own constants (see KotlinClassIndexer.kt's
    // `entriesFromClass`, which iterates `klass.enumEntries`). Confirms the
    // Rust side both resolves `BufferOverflow.DROP_OLDEST` as a qualified
    // member (same container-name matching already proven for JAR functions/
    // properties) and maps its kind to `SymbolKind::ENUM_MEMBER`, not the
    // `NULL` sentinel an unrecognized kind string would fall back to.
    let indexer = idx();
    let jar_path = "/home/test/.gradle/caches/kotlinx-coroutines-core-jvm-1.11.0.jar";

    let symbols = vec![
        make_sidecar_symbol(
            "BufferOverflow",
            "class",
            "class kotlinx.coroutines.channels.BufferOverflow",
            "",
        ),
        make_sidecar_symbol(
            "DROP_OLDEST",
            "enum_member",
            "BufferOverflow.DROP_OLDEST",
            "BufferOverflow",
        ),
    ];
    populate_from_symbols(&indexer, jar_path.as_ref(), &symbols);

    let user_uri = Url::parse("file:///src/main/Main.kt").unwrap();
    indexer.index_content(
        &user_uri,
        "package com.example.main\n\nimport kotlinx.coroutines.channels.BufferOverflow\n\nfun example() = BufferOverflow.DROP_OLDEST",
    );

    let locs =
        crate::resolver::resolve_symbol(&indexer, "DROP_OLDEST", Some("BufferOverflow"), &user_uri);
    assert!(
        !locs.is_empty(),
        "BufferOverflow.DROP_OLDEST should resolve via container-name matching"
    );

    let fd = indexer
        .file_data_for(&format!("jar:file://{jar_path}"))
        .expect("jar file data should be populated");
    let drop_oldest = fd
        .symbols
        .iter()
        .find(|s| s.name == "DROP_OLDEST")
        .expect("DROP_OLDEST symbol should be present");
    assert_eq!(
        drop_oldest.kind,
        tower_lsp::lsp_types::SymbolKind::ENUM_MEMBER,
        "enum_member sidecar kind must map to SymbolKind::ENUM_MEMBER, not fall back to NULL"
    );
}

#[test]
fn jar_extension_has_package_for_same_package_resolution() {
    let indexer = idx();
    let jar_path = "/home/test/.gradle/caches/coroutines-core-1.7.3.jar";

    let symbols = vec![
        make_sidecar_extension(
            "launch",
            "CoroutineScope",
            "fun CoroutineScope.launch(block: suspend () -> Unit): Job",
        ),
        make_sidecar_symbol("Job", "interface", "interface kotlinx.coroutines.Job", ""),
    ];
    populate_from_symbols(&indexer, jar_path.as_ref(), &symbols);

    let entries = indexer.extension_by_receiver.get("CoroutineScope");
    assert!(entries.is_some(), "CoroutineScope should have extensions");
    let entries = entries.unwrap();
    assert!(!entries.is_empty());
    assert!(
        entries[0].package.is_some(),
        "extension entry should have package set for same-package resolution"
    );
}

// ============================================================================
// Sources-JAR parse cache integration
// ============================================================================

/// First run writes the cache file; the entry fingerprint matches the JAR.
#[test]
fn index_sources_jars_writes_parse_cache() {
    let gradle_dir = tempfile::tempdir().expect("gradle dir");
    let cache_dir = tempfile::tempdir().expect("cache dir");
    let jar_path = write_sources_jar(
        gradle_dir.path(),
        "com.example",
        "cached",
        "1.0.0",
        &[(
            "com/example/cached/CachedCore.kt",
            "package com.example.cached\n\nclass CachedCore\n",
        )],
    );

    let indexer = idx();
    let total = crate::indexer::jar::index_sources_jars(
        &indexer,
        Some(gradle_dir.path()),
        Some(cache_dir.path()),
    );
    assert!(total > 0, "first run should parse and index");

    let cache = crate::indexer::sources_jar_cache::load_sources_jar_cache(Some(cache_dir.path()));
    let entry = cache
        .get(jar_path.to_string_lossy().as_ref())
        .expect("cache entry written for the JAR");
    assert!(!entry.files.is_empty(), "entry holds parsed files");
    assert_eq!(
        entry.files[0].file_data.source_set,
        crate::types::SourceSet::Library,
        "cached file data is pre-marked Library"
    );
    let current =
        crate::indexer::sources_jar_cache::jar_fingerprint(&jar_path).expect("fingerprint");
    assert!(
        crate::indexer::sources_jar_cache::entry_is_fresh(entry, &current),
        "entry fingerprint matches the JAR on disk"
    );
}

/// A fresh cache entry is served WITHOUT touching the JAR contents: the file
/// on disk is garbage (not a ZIP), so any symbols in the index must have come
/// from the cache.
#[test]
fn index_sources_jars_serves_fresh_entry_from_cache_without_extraction() {
    let gradle_dir = tempfile::tempdir().expect("gradle dir");
    let cache_dir = tempfile::tempdir().expect("cache dir");

    let jar_dir = gradle_dir
        .path()
        .join("caches")
        .join("modules-2")
        .join("files-2.1")
        .join("com.example")
        .join("garbage")
        .join("1.0.0")
        .join("abc123");
    std::fs::create_dir_all(&jar_dir).expect("mkdir");
    let jar_path = jar_dir.join("garbage-1.0.0-sources.jar");
    std::fs::write(&jar_path, b"definitely not a zip archive").expect("write garbage jar");

    let uri_text = format!(
        "jar:file://{}!/com/example/garbage/FromCache.kt",
        jar_path.display()
    );
    let uri = tower_lsp::lsp_types::Url::parse(&uri_text).expect("uri");
    let mut parsed = crate::indexer::Indexer::parse_file(
        &uri,
        "package com.example.garbage\n\nclass FromCache\n",
    );
    parsed.data.source_set = crate::types::SourceSet::Library;
    let fingerprint =
        crate::indexer::sources_jar_cache::jar_fingerprint(&jar_path).expect("fingerprint");
    let mut entries = std::collections::HashMap::new();
    entries.insert(
        jar_path.to_string_lossy().to_string(),
        crate::indexer::sources_jar_cache::SourcesJarEntry {
            mtime_secs: fingerprint.mtime_secs,
            mtime_nanos: fingerprint.mtime_nanos,
            file_size: fingerprint.file_size,
            files: vec![crate::indexer::sources_jar_cache::SourcesFileEntry {
                uri: uri_text.clone(),
                content_hash: parsed.content_hash,
                file_data: std::sync::Arc::new(parsed.data),
            }],
        },
    );
    crate::indexer::sources_jar_cache::save_sources_jar_cache(Some(cache_dir.path()), &entries);

    let indexer = idx();
    let total = crate::indexer::jar::index_sources_jars(
        &indexer,
        Some(gradle_dir.path()),
        Some(cache_dir.path()),
    );

    assert!(total > 0, "cache hit should contribute symbols");
    assert!(
        indexer.definitions.get("FromCache").is_some(),
        "FromCache must be resolvable purely from the cache (the JAR is garbage)"
    );
    assert!(
        indexer.library_uris.contains(&uri_text),
        "cache-hit files are registered as library URIs"
    );
}

/// A stale entry (fingerprint mismatch) is re-parsed from the real JAR and
/// the cache is updated with the new content.
#[test]
fn index_sources_jars_stale_entry_reparses_and_updates_cache() {
    let gradle_dir = tempfile::tempdir().expect("gradle dir");
    let cache_dir = tempfile::tempdir().expect("cache dir");
    let jar_path = write_sources_jar(
        gradle_dir.path(),
        "com.example",
        "staleness",
        "1.0.0",
        &[(
            "com/example/staleness/NewSymbol.kt",
            "package com.example.staleness\n\nclass NewSymbol\n",
        )],
    );

    let stale_uri_text = format!(
        "jar:file://{}!/com/example/staleness/OldSymbol.kt",
        jar_path.display()
    );
    let stale_uri = tower_lsp::lsp_types::Url::parse(&stale_uri_text).expect("uri");
    let stale_parsed = crate::indexer::Indexer::parse_file(
        &stale_uri,
        "package com.example.staleness\n\nclass OldSymbol\n",
    );
    let mut entries = std::collections::HashMap::new();
    entries.insert(
        jar_path.to_string_lossy().to_string(),
        crate::indexer::sources_jar_cache::SourcesJarEntry {
            mtime_secs: 1,
            mtime_nanos: 2,
            file_size: 3,
            files: vec![crate::indexer::sources_jar_cache::SourcesFileEntry {
                uri: stale_uri_text,
                content_hash: stale_parsed.content_hash,
                file_data: std::sync::Arc::new(stale_parsed.data),
            }],
        },
    );
    crate::indexer::sources_jar_cache::save_sources_jar_cache(Some(cache_dir.path()), &entries);

    let indexer = idx();
    crate::indexer::jar::index_sources_jars(
        &indexer,
        Some(gradle_dir.path()),
        Some(cache_dir.path()),
    );

    assert!(
        indexer.definitions.get("NewSymbol").is_some(),
        "stale entry must be re-parsed from the real JAR"
    );
    assert!(
        indexer.definitions.get("OldSymbol").is_none(),
        "stale cached symbols must not leak into the index"
    );

    let reloaded =
        crate::indexer::sources_jar_cache::load_sources_jar_cache(Some(cache_dir.path()));
    let entry = reloaded
        .get(jar_path.to_string_lossy().as_ref())
        .expect("cache entry refreshed");
    let current =
        crate::indexer::sources_jar_cache::jar_fingerprint(&jar_path).expect("fingerprint");
    assert!(
        crate::indexer::sources_jar_cache::entry_is_fresh(entry, &current),
        "refreshed entry matches the real JAR"
    );
}

/// Entries for JARs that no longer exist are pruned from the cache on save.
#[test]
fn index_sources_jars_prunes_deleted_jar_entries() {
    let gradle_dir = tempfile::tempdir().expect("gradle dir");
    let cache_dir = tempfile::tempdir().expect("cache dir");
    write_sources_jar(
        gradle_dir.path(),
        "com.example",
        "alive",
        "1.0.0",
        &[(
            "com/example/alive/Alive.kt",
            "package com.example.alive\n\nclass Alive\n",
        )],
    );

    let mut entries = std::collections::HashMap::new();
    entries.insert(
        "/nonexistent/path/gone-0.1-sources.jar".to_owned(),
        crate::indexer::sources_jar_cache::SourcesJarEntry {
            mtime_secs: 1,
            mtime_nanos: 2,
            file_size: 3,
            files: Vec::new(),
        },
    );
    crate::indexer::sources_jar_cache::save_sources_jar_cache(Some(cache_dir.path()), &entries);

    let indexer = idx();
    crate::indexer::jar::index_sources_jars(
        &indexer,
        Some(gradle_dir.path()),
        Some(cache_dir.path()),
    );

    let reloaded =
        crate::indexer::sources_jar_cache::load_sources_jar_cache(Some(cache_dir.path()));
    assert!(
        !reloaded.contains_key("/nonexistent/path/gone-0.1-sources.jar"),
        "entry for the deleted JAR is pruned"
    );
    assert_eq!(reloaded.len(), 1, "only the live JAR remains");
}

// ── params_from_detail: arity parsing from sidecar signature strings ──────────

#[test]
fn params_from_detail_counts_required_plus_total() {
    use crate::indexer::jar::params_from_detail;
    // No params.
    assert_eq!(params_from_detail("interface WindowInsets").1, (0, 0));
    assert_eq!(
        params_from_detail("fun WindowInsets(): WindowInsets").1,
        (0, 0)
    );
    // All required.
    assert_eq!(
        params_from_detail(
            "fun WindowInsets(left: Int, top: Int, right: Int, bottom: Int): WindowInsets"
        )
        .1,
        (4, 4)
    );
    // Defaults → optional (required < total).
    assert_eq!(
        params_from_detail("fun WindowInsets(left: Int = 0, top: Int = 0, right: Int = 0, bottom: Int = 0): WindowInsets").1,
        (0, 4)
    );
    // Function-type param must not terminate the list early.
    assert_eq!(
        params_from_detail("fun launch(context: CoroutineContext, block: suspend () -> Unit): Job")
            .1,
        (2, 2)
    );
    // Generic commas don't inflate the count.
    assert_eq!(
        params_from_detail("fun put(entry: Map<String, Int>): Unit").1,
        (1, 1)
    );
}

/// Regression: a JAR function (e.g. compose `WindowInsets`) must carry real
/// arities parsed from its sidecar detail, not the old hardcoded (0,0) that
/// produced call-arg false positives like `WindowInsets(0,0,0,0)`.
#[test]
fn jar_symbol_gets_real_param_counts() {
    let indexer = idx();
    crate::indexer::jar::populate_from_symbols(
        &indexer,
        std::path::Path::new("/fake/foundation-layout.jar"),
        &[SidecarSymbol {
            name: "WindowInsets".to_owned(),
            kind: "fun".to_owned(),
            container: String::new(),
            detail: "fun WindowInsets(left: Int, top: Int, right: Int, bottom: Int): WindowInsets"
                .to_owned(),
            doc: String::new(),
            type_params: vec![],
            extension_receiver_type: String::new(),
            trailing_lambda: false,
            deprecated: false,
            pkg: String::new(),
            top_level: true,
            supers: vec![],
        }],
    );
    let found = indexer
        .jar_files
        .iter()
        .flat_map(|f| f.value().symbols.clone())
        .find(|s| s.name == "WindowInsets")
        .expect("WindowInsets indexed");
    assert_eq!(found.param_counts, (4, 4), "expected real arity, not (0,0)");
}

fn sym_with_pkg(name: &str, container: &str, pkg: &str, top_level: bool) -> SidecarSymbol {
    SidecarSymbol {
        name: name.to_owned(),
        kind: "fun".to_owned(),
        container: container.to_owned(),
        detail: format!("fun {name}()"),
        doc: String::new(),
        type_params: vec![],
        extension_receiver_type: String::new(),
        trailing_lambda: false,
        deprecated: false,
        pkg: pkg.to_owned(),
        top_level,
        supers: vec![],
    }
}

/// A top-level JAR function registers in `qualified` as `pkg.name` (not
/// `pkg.Facade.name`), while a class member registers as `pkg.Container.name`.
/// This is what lets `import androidx.compose.runtime.remember` resolve to the
/// public top-level overload via the exact-FQN path.
#[test]
fn jar_top_level_plus_member_register_distinct_fqns() {
    let indexer = idx();
    populate_from_symbols(
        &indexer,
        std::path::Path::new("/fake/runtime.jar"),
        &[
            sym_with_pkg(
                "remember",
                "ComposablesKt",
                "androidx.compose.runtime",
                true,
            ),
            sym_with_pkg("remember", "Composer", "androidx.compose.runtime", false),
        ],
    );

    let top = indexer
        .qualified
        .get("androidx.compose.runtime.remember")
        .expect("top-level FQN registered");
    assert_eq!(top.range.start.line, 0, "top-level remember is symbol 0");

    let member = indexer
        .qualified
        .get("androidx.compose.runtime.Composer.remember")
        .expect("member FQN registered");
    assert_eq!(member.range.start.line, 1, "member remember is symbol 1");
}

/// Task 14 (post-plan perf fix): `index_jars` used to call
/// `jar_cache::load_jar_cache()` — a full on-disk deserialize of a
/// potentially multi-hundred-MB bincode blob — unconditionally, on *every*
/// invocation, with no memoization anywhere. `materialize_jar_on_demand`
/// (the on-demand Tier-2 promotion path used by hover/completion/goto-def/
/// file-open) calls `index_jars` once per JAR, so a burst of on-demand
/// promotions (e.g. many distinct not-yet-materialized imports touched by
/// one completion request) paid this full reload cost once per promotion —
/// a real, measured multi-second-per-promotion stall. This test proves the
/// fix: decoding the disk cache happens at most once per `Indexer`, with
/// later `index_jars` calls served from the in-memory memoization.
#[test]
fn index_jars_loads_disk_cache_at_most_once_per_indexer() {
    // `index_jars` calls `load_jar_cache`, which reads `XDG_CACHE_HOME` --
    // process-global state. Without `with_xdg_cache`'s isolation + shared
    // lock, this test raced against every OTHER test that mutates
    // `XDG_CACHE_HOME` (observed live: this test's on-disk cache reads/writes
    // could land in a concurrently-running `with_xdg_cache`-wrapped test's
    // temp directory, or vice versa, corrupting the module-global
    // `CACHE_FILE_FINGERPRINTS` state either test relies on).
    let tmp = tempfile::tempdir().expect("tempdir");
    crate::indexer::test_helpers::with_xdg_cache(tmp.path(), || {
        let idx = crate::indexer::Indexer::new();
        let mut sidecar: Option<crate::sidecar::SidecarHandle> = None;
        // A nonexistent path is fine here: the assertion is about how many times
        // the on-disk cache is *decoded*, not about what gets found in it.
        let path = std::path::PathBuf::from("/nonexistent/memoization-fixture.jar");

        let calls_before = crate::indexer::jar_cache::LOAD_JAR_CACHE_CALLS.with(|c| c.get());
        let _ = crate::indexer::jar::index_jars(&idx, std::slice::from_ref(&path), &mut sidecar);
        let _ = crate::indexer::jar::index_jars(&idx, std::slice::from_ref(&path), &mut sidecar);
        let _ = crate::indexer::jar::index_jars(&idx, std::slice::from_ref(&path), &mut sidecar);
        let calls_after = crate::indexer::jar_cache::LOAD_JAR_CACHE_CALLS.with(|c| c.get());

        assert_eq!(
            calls_after - calls_before,
            1,
            "the on-disk JAR symbol cache must be decoded at most once per \
             Indexer, not once per index_jars call — three calls for the same \
             Indexer must trigger exactly one `load_jar_cache` disk \
             read/deserialize, with the rest served from the in-memory \
             `jar_symbol_cache` memoization"
        );
    });
}

#[test]
fn index_jars_no_longer_clears_existing_entries() {
    // See `index_jars_loads_disk_cache_at_most_once_per_indexer`: `index_jars`
    // touches the process-global `XDG_CACHE_HOME`-derived disk cache, so this
    // must be isolated + serialized against other XDG-cache-mutating tests.
    let tmp = tempfile::tempdir().expect("tempdir");
    crate::indexer::test_helpers::with_xdg_cache(tmp.path(), || {
        let idx = crate::indexer::Indexer::new();
        // Simulate one JAR already materialized by a prior on-demand call.
        idx.jar_definitions.insert("PreExisting".to_owned(), vec![]);
        let mut sidecar: Option<crate::sidecar::SidecarHandle> = None;
        // NON-EMPTY path list naming a JAR that isn't cached and can't be
        // resolved (no sidecar) — this is deliberate. `index_jars` returns
        // early (`if paths.is_empty() { return 0; }`) before it ever reaches
        // the clearing code, so a test calling it with `&[]` would pass
        // against the OLD, unfixed `index_jars` (which cleared unconditionally
        // right after that guard) just as much as the new additive one — it
        // wouldn't actually exercise the behavior this test claims to check.
        // A non-empty path forces execution past the guard and into the body
        // where the four `.clear()` calls used to live.
        let count = crate::indexer::jar::index_jars(
            &idx,
            &[std::path::PathBuf::from("/nonexistent/other.jar")],
            &mut sidecar,
        );
        // No sidecar and no cache entry for this path: `index_jars` skips the
        // batch-sidecar branch entirely (see src/indexer/jar.rs — the
        // `if let Some(ref mut sidecar_guard) = sidecar` block is only entered
        // when a sidecar is present) and `total` never gets incremented, so
        // this call contributes 0 symbols.
        assert_eq!(count, 0);
        assert!(
            idx.jar_definitions.contains_key("PreExisting"),
            "index_jars must be additive — it must not clear entries for JARs \
             not in its own `paths` argument"
        );
    });
}

#[test]
fn materialize_jar_on_demand_is_idempotent() {
    // `materialize_jar_on_demand` calls `index_jars` unconditionally (even on
    // a nonexistent-path failure path) — see the two tests above for why this
    // needs the same disk-cache isolation + serialization.
    let tmp = tempfile::tempdir().expect("tempdir");
    crate::indexer::test_helpers::with_xdg_cache(tmp.path(), || {
        let idx = crate::indexer::Indexer::new();
        let jar_id = idx.jar_table.intern("/nonexistent/test-fixture.jar");
        let mut sidecar: Option<crate::sidecar::SidecarHandle> = None;
        // No sidecar and a nonexistent path: materialization fails cleanly.
        let ok = crate::indexer::jar::materialize_jar_on_demand(&idx, jar_id, &mut sidecar);
        assert!(
            !ok,
            "materializing a nonexistent jar with no sidecar must fail, not panic"
        );
        assert!(
            idx.materialization_failed.contains(&jar_id),
            "a failed attempt must be recorded so callers don't retry in a loop"
        );
        assert!(!idx.materialized.contains(&jar_id));
        // A second call must not re-attempt (still failed, still no sidecar call).
        //
        // NOTE on test strength: this assertion (and the repeated one below) can't
        // distinguish "short-circuited on `materialization_failed` before doing
        // anything" from "naively called `index_jars` again and failed for the
        // same external reason (no sidecar)" — both produce `false` here, since
        // this fixture has no sidecar either way. A true short-circuit-vs-retry
        // distinction would need an observable side effect that only a genuine
        // retry triggers (e.g. a sidecar call-counter or a spy in place of
        // `index_jars`), which is new mock infrastructure disproportionate to
        // this fixture-free test style. The short-circuit ordering itself
        // (`materialized` checked, then `materialization_failed`, then attempt)
        // is verified directly by reading `materialize_jar_on_demand` in
        // src/indexer/jar.rs — see PR review discussion. What repeated calls
        // below DO verify: the failure state is stable and doesn't flap or panic
        // under repeated querying, which is the externally-visible contract
        // callers (Task 8's `ensure_jar_materialized`) depend on.
        let ok_again = crate::indexer::jar::materialize_jar_on_demand(&idx, jar_id, &mut sidecar);
        assert!(!ok_again);
        for _ in 0..3 {
            assert!(!crate::indexer::jar::materialize_jar_on_demand(
                &idx,
                jar_id,
                &mut sidecar
            ));
            assert!(idx.materialization_failed.contains(&jar_id));
            assert!(!idx.materialized.contains(&jar_id));
        }
    });
}

#[test]
fn build_jar_manifest_returns_zero_for_empty_paths() {
    // Exercises the real `build_jar_manifest` entry point directly (its
    // early-return branch) without touching the global, process-wide
    // manifest cache file on disk — see the note in the test below on why a
    // full cache-hit round trip through that shared file isn't exercised
    // here.
    let idx = crate::indexer::Indexer::new();
    let mut sidecar: Option<crate::sidecar::SidecarHandle> = None;
    let count = crate::indexer::jar::build_jar_manifest(&idx, &[], &mut sidecar);
    assert_eq!(count, 0);
}

#[test]
fn build_jar_manifest_populates_tier1_without_materializing_tier2() {
    let idx = crate::indexer::Indexer::new();
    let jar_id = idx.jar_table.intern("/gradle/caches/fixture-1.0.jar");
    let names = vec![crate::indexer::jar_manifest_cache::JarManifestName {
        name: "FixtureClass".to_owned(),
        kind: "class".to_owned(),
        container: None,
        package: Some("com.fixture.pkg".to_owned()),
        extension_receiver: None,
    }];
    // Exercise `populate_tier1_from_manifest` — the routine `build_jar_manifest`
    // delegates to on both its cache-hit and sidecar-response paths — directly.
    // This pins the *contract* (real FQNs into `jar_qualified`, never a bare
    // name; Tier 2 maps untouched) without going through the on-disk
    // (mtime,size) freshness gate or `jar-manifest-v1.bin`, which is a single
    // global file shared by the whole test binary (see
    // `jar_manifest_cache_tests.rs`, which writes/reads it with no test
    // isolation) — racing a second test file against that same file for a
    // save-then-immediately-load round trip would be flaky under parallel
    // test execution. A full end-to-end freshness+cache-hit test belongs in a
    // follow-up test using an isolated tempfile fixture and its own cache
    // directory, out of scope for this unit-level check.
    let count = crate::indexer::jar::populate_tier1_from_manifest(&idx, jar_id, &names);
    assert_eq!(count, 1);

    assert!(idx.jar_bare_names.contains_key("FixtureClass"));
    assert_eq!(
        idx.jar_qualified
            .get("com.fixture.pkg.FixtureClass")
            .map(|e| *e),
        Some(jar_id),
        "jar_qualified must hold the real FQN, built from the manifest's package field"
    );
    assert!(
        idx.jar_definitions.is_empty(),
        "populating Tier 1 must never touch Tier 2's jar_definitions map"
    );
    assert!(
        !idx.materialized.contains(&jar_id),
        "Tier 1 population must not mark the jar materialized"
    );
}

#[test]
fn build_jar_manifest_fqn_respects_container_for_class_members() {
    // Review finding: `populate_tier1_from_manifest` built every FQN as
    // `pkg.name`, ignoring `entry.container` entirely — unlike the
    // pre-existing Tier-2 FQN logic a few hundred lines above in this same
    // file (`effective_pkg`/`sym.container`), which correctly distinguishes
    // top-level symbols (`pkg.Name`) from class members (`pkg.Container.Name`).
    // A member with a non-empty container must land in `jar_qualified` keyed
    // by its real FQN `pkg.Container.name`, not the wrong/colliding `pkg.name`.
    let idx = crate::indexer::Indexer::new();
    let jar_id = idx.jar_table.intern("/gradle/caches/fixture-2.0.jar");
    let names = vec![crate::indexer::jar_manifest_cache::JarManifestName {
        name: "member".to_owned(),
        kind: "fun".to_owned(),
        container: Some("OuterClass".to_owned()),
        package: Some("com.fixture.pkg".to_owned()),
        extension_receiver: None,
    }];
    let count = crate::indexer::jar::populate_tier1_from_manifest(&idx, jar_id, &names);
    assert_eq!(count, 1);

    assert_eq!(
        idx.jar_qualified
            .get("com.fixture.pkg.OuterClass.member")
            .map(|e| *e),
        Some(jar_id),
        "jar_qualified must hold pkg.Container.name for a class member, not a bare pkg.name"
    );
    assert!(
        idx.jar_qualified.get("com.fixture.pkg.member").is_none(),
        "jar_qualified must never hold the container-less FQN for a symbol with a real container"
    );
}

// ── ensure_jar_materialized (Task 8) ────────────────────────────────────────

#[test]
fn ensure_jar_materialized_promotes_a_tier1_only_candidate() {
    let idx = crate::indexer::Indexer::new();
    let jar_id = idx.jar_table.intern("/nonexistent/fixture.jar");
    idx.jar_bare_names
        .entry("SomeLibType".to_owned())
        .or_default()
        .push(jar_id);
    // No real sidecar — materialization will fail, but the function must
    // attempt it (not just silently return false for an unknown reason) and
    // record the attempt via materialization_failed, proving it took the
    // promote path rather than short-circuiting.
    let _ = crate::indexer::jar::ensure_jar_materialized(&idx, "SomeLibType");
    assert!(
        idx.materialization_failed.contains(&jar_id) || idx.materialized.contains(&jar_id),
        "ensure_jar_materialized must attempt promotion for a known Tier-1 \
         candidate, landing in either materialized or materialization_failed \
         — not leave the jar in limbo"
    );
}

#[test]
fn ensure_jar_materialized_no_op_for_unknown_name() {
    let idx = crate::indexer::Indexer::new();
    let result = crate::indexer::jar::ensure_jar_materialized(&idx, "TotallyUnknownName");
    assert!(
        !result,
        "a name with no Tier-1 candidate must be a cheap no-op"
    );
}

/// Regression test for the "extension methods on Modifier missing" post-ship
/// report. `jar_extension_receivers["Modifier"]` fans out to more JARs than
/// `MAX_SYNC_JAR_PROMOTIONS_PER_COMPLETION` on a real Compose project, and the
/// budget throttled ALL candidates equally — but after the jar-symbol-cache
/// memoization fix, a fresh-cache-backed materialization is a pure in-memory
/// `populate_from_symbols` (no sidecar IPC, milliseconds), so budgeting it
/// starves completion of most of the receiver's extensions for no latency
/// benefit. Cache-fresh candidates must materialize even with zero remaining
/// budget; only genuinely sidecar-requiring (cache-miss) candidates spend it.
#[test]
fn cache_backed_promotion_bypasses_the_sync_promotion_budget() {
    let tmp = tempfile::tempdir().expect("tempdir");
    crate::indexer::test_helpers::with_xdg_cache(tmp.path(), || {
        // A real file on disk so `make_cache_entry`/`cache_entry_is_fresh`
        // agree on its (mtime, size) fingerprint.
        let jar_path = tmp.path().join("cached-lib.jar");
        std::fs::write(&jar_path, b"fake jar bytes").expect("write fake jar");
        let jar_path_key = jar_path.to_string_lossy().to_string();

        let symbols = vec![make_sidecar_extension(
            "pad",
            "Widget",
            "fun Widget.pad(): Widget",
        )];
        let entry = crate::indexer::jar_cache::make_cache_entry(&jar_path, symbols)
            .expect("cache entry for existing file");
        let mut entries = std::collections::HashMap::new();
        entries.insert(jar_path_key.clone(), entry);
        crate::indexer::jar_cache::save_jar_cache(&entries);

        let idx = crate::indexer::Indexer::new();
        let cached_jar_id = idx.jar_table.intern(&jar_path_key);
        let missing_jar_id = idx.jar_table.intern("/nonexistent/uncached-lib.jar");
        idx.jar_extension_receivers
            .entry("Widget".to_owned())
            .or_default()
            .extend([cached_jar_id, missing_jar_id]);

        let mut budget = 0usize;
        let promoted = crate::indexer::jar::ensure_jar_materialized_for_extension_receiver(
            &idx,
            "Widget",
            &mut budget,
        );

        assert!(
            promoted && idx.materialized.contains(&cached_jar_id),
            "a fresh-cache-backed candidate costs no sidecar IPC and must \
             materialize even with zero remaining promotion budget"
        );
        assert!(
            !idx.materialized.contains(&missing_jar_id)
                && !idx.materialization_failed.contains(&missing_jar_id),
            "a cache-miss candidate with zero budget must be skipped \
             retryably (neither materialized nor marked failed)"
        );
    });
}

/// Regression test for a real production data-loss incident: `save_jar_cache`
/// wrote the calling process's memoized map WHOLESALE — last-writer-wins.
/// With several kmp-lsp processes alive (editor + CLI + tests), a process
/// whose memoized map was loaded earlier (or was still sparse) clobbered
/// ~70MB of another process's entries from the shared on-disk cache; every
/// subsequent on-demand promotion for a wiped JAR missed the cache and paid
/// a real sidecar round trip — observed live as an avalanche of sequential
/// one-JAR materializations and a 22s inlay-hint stall. Saves must MERGE
/// with the current on-disk state: union, our entries winning conflicts.
#[test]
fn save_jar_cache_merges_with_on_disk_entries_instead_of_clobbering() {
    let tmp = tempfile::tempdir().expect("tempdir");
    crate::indexer::test_helpers::with_xdg_cache(tmp.path(), || {
        let jar_a = tmp.path().join("lib-a.jar");
        let jar_b = tmp.path().join("lib-b.jar");
        std::fs::write(&jar_a, b"a bytes").expect("write a");
        std::fs::write(&jar_b, b"b bytes").expect("write b");

        // "Process 1" saves a map containing only A.
        let entry_a = crate::indexer::jar_cache::make_cache_entry(
            &jar_a,
            vec![make_sidecar_symbol("TypeA", "class", "class TypeA", "")],
        )
        .expect("entry a");
        let mut process_one = std::collections::HashMap::new();
        process_one.insert(jar_a.to_string_lossy().to_string(), entry_a);
        crate::indexer::jar_cache::save_jar_cache(&process_one);

        // "Process 2" (whose memoized map never saw A) saves only B.
        // Simulate its fresh fingerprint table: a genuinely separate process
        // has no record of the file process 1 wrote, so its save takes the
        // merge path rather than the same-process fast path.
        crate::indexer::jar_cache::forget_cache_file_fingerprint_for_test();
        let entry_b = crate::indexer::jar_cache::make_cache_entry(
            &jar_b,
            vec![make_sidecar_symbol("TypeB", "class", "class TypeB", "")],
        )
        .expect("entry b");
        let mut process_two = std::collections::HashMap::new();
        process_two.insert(jar_b.to_string_lossy().to_string(), entry_b);
        crate::indexer::jar_cache::save_jar_cache(&process_two);

        let loaded = crate::indexer::jar_cache::load_jar_cache();
        assert!(
            loaded.contains_key(&jar_b.to_string_lossy().to_string()),
            "the saving process's own entries must be present"
        );
        assert!(
            loaded.contains_key(&jar_a.to_string_lossy().to_string()),
            "entries saved by another process must SURVIVE a save from a \
             process that never loaded them — the on-disk cache must grow \
             monotonically, not last-writer-wins"
        );
    });
}

/// The merge-on-save fix for the cross-process clobber added a FULL decode
/// of the on-disk cache to every save — on a real ~228MB cache that roughly
/// DOUBLED per-save cost (decode ≈ serialize+write), reported live as "jar
/// indexing now takes about twice the time". The reload is only needed when
/// some OTHER process wrote the file since we last loaded/saved it; the
/// common single-process save must skip it. Proven via the test-only decode
/// counter: a save when the file is unchanged since OUR OWN previous write
/// must not decode the file again.
#[test]
fn save_jar_cache_skips_the_reload_when_the_file_is_unchanged() {
    let tmp = tempfile::tempdir().expect("tempdir");
    crate::indexer::test_helpers::with_xdg_cache(tmp.path(), || {
        let jar_a = tmp.path().join("lib-a.jar");
        std::fs::write(&jar_a, b"a bytes").expect("write a");
        let entry_a = crate::indexer::jar_cache::make_cache_entry(
            &jar_a,
            vec![make_sidecar_symbol("TypeA", "class", "class TypeA", "")],
        )
        .expect("entry a");
        let mut map = std::collections::HashMap::new();
        map.insert(jar_a.to_string_lossy().to_string(), entry_a);

        // First save establishes the file and records its fingerprint.
        crate::indexer::jar_cache::save_jar_cache(&map);

        let decodes_before =
            crate::indexer::jar_cache::LOAD_JAR_CACHE_CALLS.with(|count| count.get());
        // Second save from the same process, nobody wrote in between: the
        // merge reload must be skipped.
        crate::indexer::jar_cache::save_jar_cache(&map);
        let decodes_after =
            crate::indexer::jar_cache::LOAD_JAR_CACHE_CALLS.with(|count| count.get());
        assert_eq!(
            decodes_after, decodes_before,
            "a save with the cache file unchanged since our own previous \
             write must not pay a full decode of the on-disk cache"
        );
    });
}

#[test]
fn jar_cache_ignores_a_stale_pre_field_extraction_version() {
    // Sibling of `jar_manifest_cache_ignores_a_stale_pre_field_extraction_version`:
    // pins the same fix for the FULL JAR-symbol cache. `13` is deliberately
    // hardcoded (not `JAR_CACHE_VERSION - 1`) — it is the exact version this
    // cache shipped with immediately before field-symbol extraction was
    // added, i.e. what a real user's on-disk `jar-symbols-v13.bin` is
    // actually stamped with today. If the constant were still 13, this
    // stale, field-less cache entry would sit at the loader's own path and
    // be served as fresh — the JAR's own (mtime, size) fingerprint alone
    // never changes when the sidecar's extraction logic changes.
    let tmp = tempfile::tempdir().expect("tempdir");
    crate::indexer::test_helpers::with_xdg_cache(tmp.path(), || {
        let mut stale_entries = std::collections::HashMap::new();
        stale_entries.insert(
            "/gradle/caches/android.jar".to_owned(),
            crate::indexer::jar_cache::JarCacheEntry {
                mtime_secs: 1_700_000_000,
                mtime_nanos: 0,
                file_size: 999,
                symbols: vec![make_sidecar_symbol(
                    "Activity",
                    "class",
                    "class android.app.Activity",
                    "",
                )],
            },
        );
        crate::indexer::jar_cache::write_versioned_cache_for_test(13, &stale_entries);

        let loaded = crate::indexer::jar_cache::load_jar_cache();
        assert!(
            loaded.is_empty(),
            "a JAR-symbol cache written by the pre-field-extraction version must be ignored, \
             not served stale — the version constant must have been bumped past 13"
        );
    });
}

/// Build a one-entry cache map backed by a real file under `dir`, for the
/// save-throttle tests below.
fn one_entry_cache_map(
    dir: &std::path::Path,
    jar_file_name: &str,
) -> std::collections::HashMap<String, crate::indexer::jar_cache::JarCacheEntry> {
    let jar_path = dir.join(jar_file_name);
    std::fs::write(&jar_path, b"jar bytes").expect("write fake jar");
    let entry = crate::indexer::jar_cache::make_cache_entry(
        &jar_path,
        vec![make_sidecar_symbol("TypeA", "class", "class TypeA", "")],
    )
    .expect("cache entry");
    let mut map = std::collections::HashMap::new();
    map.insert(jar_path.to_string_lossy().to_string(), entry);
    map
}

/// [`one_entry_cache_map`] wrapped in an unbounded [`JarSymbolCache`] for
/// the save-throttle tests below (the production budget is irrelevant to
/// throttle accounting).
fn one_entry_symbol_cache(
    dir: &std::path::Path,
    jar_file_name: &str,
) -> crate::indexer::jar_cache::JarSymbolCache {
    crate::indexer::jar_cache::JarSymbolCache::with_budget(
        one_entry_cache_map(dir, jar_file_name),
        usize::MAX,
    )
}

fn save_calls() -> usize {
    crate::indexer::jar_cache::SAVE_JAR_CACHE_CALLS.with(|count| count.get())
}

/// Wave-7 amplifier regression: on-demand materialization saved the ENTIRE
/// multi-hundred-MB cache map once per cold JAR — during a cache-heal storm
/// (40+ cold promotions in a minute) that meant 40+ whole-map serialize+write
/// cycles, each inside an interactive request's promotion, pushing completion
/// past the editor's timeout. Saves must be throttled: immediate on the first
/// dirty entries, then coalesced until enough entries accumulate or the
/// debounce window elapses.
#[test]
fn jar_cache_save_throttle_coalesces_saves_within_the_debounce_window() {
    let tmp = tempfile::tempdir().expect("tempdir");
    crate::indexer::test_helpers::with_xdg_cache(tmp.path(), || {
        let idx = crate::indexer::Indexer::new();
        let cache = one_entry_symbol_cache(tmp.path(), "lib-a.jar");

        let before = save_calls();
        crate::indexer::jar_cache::maybe_save_jar_cache_throttled(&idx, &cache, 1);
        assert_eq!(
            save_calls(),
            before + 1,
            "the first dirty entries of a session must save immediately \
             (nothing persisted yet)"
        );

        for _ in 0..5 {
            crate::indexer::jar_cache::maybe_save_jar_cache_throttled(&idx, &cache, 1);
        }
        assert_eq!(
            save_calls(),
            before + 1,
            "follow-up single-entry saves inside the debounce window must \
             coalesce, not rewrite the whole map per promoted JAR"
        );
    });
}

#[test]
fn jar_cache_save_throttle_saves_when_enough_entries_accumulate() {
    let tmp = tempfile::tempdir().expect("tempdir");
    crate::indexer::test_helpers::with_xdg_cache(tmp.path(), || {
        let idx = crate::indexer::Indexer::new();
        let cache = one_entry_symbol_cache(tmp.path(), "lib-a.jar");

        crate::indexer::jar_cache::maybe_save_jar_cache_throttled(&idx, &cache, 1);
        let after_first = save_calls();

        // Accumulate to the pending limit inside the debounce window: the
        // throttle must flush rather than let an unbounded backlog build up.
        crate::indexer::jar_cache::maybe_save_jar_cache_throttled(
            &idx,
            &cache,
            crate::indexer::jar_cache::JAR_CACHE_SAVE_PENDING_LIMIT,
        );
        assert_eq!(
            save_calls(),
            after_first + 1,
            "reaching the pending-entry limit must force a save even inside \
             the debounce window"
        );
    });
}

#[test]
fn jar_cache_save_throttle_saves_again_after_the_debounce_elapses() {
    let tmp = tempfile::tempdir().expect("tempdir");
    crate::indexer::test_helpers::with_xdg_cache(tmp.path(), || {
        let idx = crate::indexer::Indexer::new();
        let cache = one_entry_symbol_cache(tmp.path(), "lib-a.jar");

        crate::indexer::jar_cache::maybe_save_jar_cache_throttled(&idx, &cache, 1);
        let after_first = save_calls();

        // Rewind the recorded last-save instant past the debounce window —
        // equivalent to real time passing without sleeping in the test.
        {
            let mut throttle = idx
                .jar_cache_save_throttle
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            throttle.last_save = std::time::Instant::now()
                .checked_sub(crate::indexer::jar_cache::JAR_CACHE_SAVE_DEBOUNCE * 2);
        }

        crate::indexer::jar_cache::maybe_save_jar_cache_throttled(&idx, &cache, 1);
        assert_eq!(
            save_calls(),
            after_first + 1,
            "once the debounce window has elapsed, the next dirty entries \
             must persist"
        );
    });
}

/// Entries suppressed by the throttle must not be stranded in memory when the
/// editor shuts down: the LSP `shutdown` handler flushes the tail.
#[test]
fn flush_pending_jar_cache_save_persists_the_suppressed_tail() {
    let tmp = tempfile::tempdir().expect("tempdir");
    crate::indexer::test_helpers::with_xdg_cache(tmp.path(), || {
        let idx = crate::indexer::Indexer::new();
        let cache = one_entry_symbol_cache(tmp.path(), "lib-a.jar");

        crate::indexer::jar_cache::maybe_save_jar_cache_throttled(&idx, &cache, 1);
        // Second single entry: suppressed by the debounce, left pending.
        crate::indexer::jar_cache::maybe_save_jar_cache_throttled(&idx, &cache, 1);
        *idx.jar_symbol_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(cache);

        let before = save_calls();
        crate::indexer::jar_cache::flush_pending_jar_cache_save(&idx);
        assert_eq!(
            save_calls(),
            before + 1,
            "a flush with pending suppressed entries must write the cache"
        );

        crate::indexer::jar_cache::flush_pending_jar_cache_save(&idx);
        assert_eq!(
            save_calls(),
            before + 1,
            "a flush with nothing pending must be a no-op"
        );
    });
}

#[test]
fn jar_symbol_cache_evicts_least_recently_used_over_budget() {
    fn entry_with_long_symbol_name() -> crate::indexer::jar_cache::JarCacheEntry {
        crate::indexer::jar_cache::JarCacheEntry {
            mtime_secs: 0,
            mtime_nanos: 0,
            file_size: 0,
            symbols: vec![make_sidecar_symbol(
                &"x".repeat(4096),
                "class",
                "class X",
                "",
            )],
        }
    }

    // Budget fits exactly one such entry (each is ~4.4 KB resident).
    let mut cache = crate::indexer::jar_cache::JarSymbolCache::with_budget(
        std::collections::HashMap::new(),
        8192,
    );
    cache.insert("/jars/a.jar".to_owned(), entry_with_long_symbol_name());
    cache.insert("/jars/b.jar".to_owned(), entry_with_long_symbol_name());
    assert_eq!(cache.len(), 1, "second insert must evict the first entry");
    assert!(
        cache.get_mut("/jars/a.jar").is_none(),
        "LRU entry a evicted"
    );
    assert!(
        cache.get_mut("/jars/b.jar").is_some(),
        "most-recent entry b retained"
    );

    // Re-inserting a evicts b; merging into an on-disk map still preserves
    // b there — the on-disk file never shrinks.
    cache.insert("/jars/a.jar".to_owned(), entry_with_long_symbol_name());
    assert!(cache.get_mut("/jars/b.jar").is_none(), "b evicted by a");
    let mut on_disk = std::collections::HashMap::new();
    on_disk.insert("/jars/b.jar".to_owned(), entry_with_long_symbol_name());
    cache.merge_into(&mut on_disk);
    assert!(
        on_disk.contains_key("/jars/a.jar") && on_disk.contains_key("/jars/b.jar"),
        "merge must keep resident a and on-disk-only b"
    );
}

#[test]
fn materialized_cap_evicts_oldest_jar_tier2_but_keeps_tier1() {
    let indexer = idx();
    let jar_a_path = "/home/test/.gradle/caches/lib-a-1.0.jar";
    let jar_b_path = "/home/test/.gradle/caches/lib-b-1.0.jar";
    let jar_a_id = indexer.jar_table.intern(jar_a_path);
    let jar_b_id = indexer.jar_table.intern(jar_b_path);
    // Tier-1 manifest entries must survive Tier-2 eviction.
    indexer
        .jar_bare_names
        .entry("AlphaType".to_owned())
        .or_default()
        .push(jar_a_id);
    indexer
        .jar_bare_names
        .entry("BetaType".to_owned())
        .or_default()
        .push(jar_b_id);

    let jar_a_symbols = vec![
        make_sidecar_symbol("AlphaType", "class", "class com.example.AlphaType", ""),
        make_sidecar_extension("alphaExt", "String", "fun String.alphaExt(): Unit"),
    ];
    populate_from_symbols(&indexer, jar_a_path.as_ref(), &jar_a_symbols);
    populate_from_symbols(
        &indexer,
        jar_b_path.as_ref(),
        &[make_sidecar_symbol(
            "BetaType",
            "class",
            "class com.example.BetaType",
            "",
        )],
    );
    indexer.materialized.insert(jar_a_id);
    indexer.materialized.insert(jar_b_id);
    {
        let mut recency = indexer
            .materialized_recency
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        recency.push(jar_a_id);
        recency.push(jar_b_id);
    }
    let jar_a_uri_str = format!("jar:file://{jar_a_path}");
    let jar_b_uri_str = format!("jar:file://{jar_b_path}");
    assert!(indexer.jar_files.contains_key(&jar_a_uri_str));
    assert!(indexer.qualified.contains_key("com.example.AlphaType"));
    assert!(
        indexer
            .extension_by_receiver
            .get("String")
            .is_some_and(|entries| entries.iter().any(|extension| extension.name == "alphaExt")),
        "precondition: alphaExt registered before eviction"
    );

    crate::indexer::jar::enforce_materialized_cap(&indexer, 1);

    // Oldest JAR (A) fully evicted from Tier 2…
    assert!(!indexer.materialized.contains(&jar_a_id));
    assert!(!indexer.jar_files.contains_key(&jar_a_uri_str));
    assert!(indexer.jar_definitions.get("AlphaType").is_none());
    assert!(!indexer.jar_symbol_packages.contains_key(&jar_a_uri_str));
    assert!(
        indexer.extension_by_receiver.get("String").is_none(),
        "emptied extension receiver slot must be dropped"
    );
    assert!(!indexer.qualified.contains_key("com.example.AlphaType"));
    assert!(
        !indexer.is_library_uri(&Url::parse(&jar_a_uri_str).unwrap()),
        "evicted JAR must leave library_uris"
    );
    // …while Tier 1 still knows A, and B is untouched.
    assert!(
        indexer
            .jar_bare_names
            .get("AlphaType")
            .is_some_and(|candidates| candidates.contains(&jar_a_id)),
        "Tier-1 bare-name entry for A must survive eviction"
    );
    assert!(indexer.materialized.contains(&jar_b_id));
    assert!(indexer.jar_files.contains_key(&jar_b_uri_str));
    assert!(indexer.qualified.contains_key("com.example.BetaType"));

    // Re-materializing A restores its symbols intact.
    populate_from_symbols(&indexer, jar_a_path.as_ref(), &jar_a_symbols);
    indexer.materialized.insert(jar_a_id);
    assert!(indexer.jar_files.contains_key(&jar_a_uri_str));
    assert!(indexer.jar_definitions.get("AlphaType").is_some());
    assert!(indexer.qualified.contains_key("com.example.AlphaType"));
}

/// Eviction recomputes qualified keys from stored `SymbolEntry`s, whose
/// `container` is `None` exactly when the build-side FQN rule
/// (`sym.top_level || sym.container.is_empty()`) chose the `pkg.name`
/// form. Pin both forms end-to-end: a top-level function whose JVM
/// container is non-empty must register (and evict) as `pkg.name`, and a
/// member as `pkg.Container.name` — neither key may leak after eviction.
#[test]
fn tier2_eviction_removes_top_level_and_member_qualified_keys() {
    let indexer = idx();
    let jar_path = "/home/test/.gradle/caches/lib-fqn-1.0.jar";
    let jar_id = indexer.jar_table.intern(jar_path);

    let top_level_function = SidecarSymbol {
        name: "topLevelFun".to_owned(),
        kind: "fun".to_owned(),
        container: "LibKt".to_owned(),
        detail: "fun topLevelFun(): Unit".to_owned(),
        doc: String::new(),
        type_params: Vec::new(),
        extension_receiver_type: String::new(),
        trailing_lambda: false,
        deprecated: false,
        pkg: "com.example.fqn".to_owned(),
        top_level: true,
        supers: Vec::new(),
    };
    let mut member_function =
        make_sidecar_symbol("memberFun", "fun", "fun memberFun(): Unit", "Outer");
    member_function.pkg = "com.example.fqn".to_owned();
    populate_from_symbols(
        &indexer,
        jar_path.as_ref(),
        &[top_level_function, member_function],
    );

    assert!(indexer
        .qualified
        .contains_key("com.example.fqn.topLevelFun"));
    assert!(
        !indexer
            .qualified
            .contains_key("com.example.fqn.LibKt.topLevelFun"),
        "top-level symbols register under pkg.name, not pkg.Container.name"
    );
    assert!(indexer
        .qualified
        .contains_key("com.example.fqn.Outer.memberFun"));

    indexer.materialized.insert(jar_id);
    indexer
        .materialized_recency
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push(jar_id);
    crate::indexer::jar::enforce_materialized_cap(&indexer, 0);

    assert!(
        !indexer.materialized.contains(&jar_id),
        "cap 0 must evict the only materialized JAR"
    );
    assert!(
        !indexer
            .qualified
            .contains_key("com.example.fqn.topLevelFun"),
        "top-level qualified key must not leak after eviction"
    );
    assert!(
        !indexer
            .qualified
            .contains_key("com.example.fqn.Outer.memberFun"),
        "member qualified key must not leak after eviction"
    );
}

// ── workspace_has_jvm_sources (Gradle-cache scan gate) ──────────────────────

/// A Swift-only workspace must NOT trigger the global Gradle-cache JAR
/// pipeline: on a real machine that pipeline manifested 1.28M names from
/// 755 compiled JARs and parsed 1.66M symbols out of 521 sources JARs —
/// pure waste for a project that cannot reference any of them (observed
/// live on an iOS repo). The gate asks the INDEX (via
/// `wait_for_jvm_sources_gate`, which waits out the workspace-scan race)
/// rather than probing build files: build-marker
/// heuristics wrongly excluded non-Gradle JVM projects (Maven/Bazel) and
/// Gradle repos opened at a deep subdirectory, and duplicated the root
/// detection that already lives in document_handler.
#[test]
fn jvm_source_probe_rejects_a_swift_only_workspace() {
    let idx = crate::indexer::Indexer::new();
    idx.index_content(
        &tower_lsp::lsp_types::Url::parse("file:///ios/App.swift").unwrap(),
        "struct App {}",
    );
    assert!(
        !crate::indexer::jar::workspace_has_jvm_sources(&idx),
        "a Swift-only workspace must not opt into the Gradle-cache scan"
    );
}

#[test]
fn jvm_source_probe_accepts_kotlin_sources_regardless_of_build_system() {
    let idx = crate::indexer::Indexer::new();
    idx.index_content(
        &tower_lsp::lsp_types::Url::parse("file:///ios/App.swift").unwrap(),
        "struct App {}",
    );
    idx.index_content(
        &tower_lsp::lsp_types::Url::parse("file:///shared/Model.kt").unwrap(),
        "package shared\nclass Model",
    );
    assert!(
        crate::indexer::jar::workspace_has_jvm_sources(&idx),
        "any indexed Kotlin/Java source opts in — Maven/Bazel projects and \
         deep-subdirectory opens of Gradle repos have no root build markers \
         but still reference libraries"
    );
}

#[test]
fn jvm_source_probe_ignores_library_sources() {
    // Library-source-set files (sourcePaths / extracted jar sources) are not
    // the workspace's own code — they must not opt a Swift project into the
    // JVM pipeline on their own.
    let idx = crate::indexer::Indexer::new();
    let uri = tower_lsp::lsp_types::Url::parse("file:///sdk/lib/Api.kt").unwrap();
    idx.index_content(&uri, "package lib\nclass Api");
    if let Some(mut file) = idx.files.get_mut(uri.as_str()) {
        let mut data = (**file.value()).clone();
        data.source_set = crate::types::SourceSet::Library;
        *file.value_mut() = std::sync::Arc::new(data);
    }
    assert!(!crate::indexer::jar::workspace_has_jvm_sources(&idx));
}

// ── wait_for_jvm_sources_gate (scan-race fix) ───────────────────────────────

/// THE regression this function exists for: `spawn_jar_indexing` fires right
/// after the workspace scan is ENQUEUED, so evaluating the gate immediately
/// reads an EMPTY index and skips the whole Gradle pipeline on a Kotlin
/// repo (observed live: "jar: no Kotlin/Java sources in the workspace" on
/// Moneta → Tier-1 never populated → auto-import/docs dead for jar classes).
/// The gate must keep waiting while the scan runs and flip to `true` as soon
/// as the scan indexes the first JVM source.
#[test]
fn gate_waits_for_the_scan_to_index_the_first_jvm_source() {
    let idx = crate::indexer::Indexer::new();
    let polls = std::sync::atomic::AtomicUsize::new(0);
    let verdict = crate::indexer::jar::wait_for_jvm_sources_gate(
        &idx,
        || {
            // Scan "runs" for two polls; the second poll indexes a Kotlin file
            // (mid-scan), exactly like the real prioritized scan does.
            let n = polls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n == 1 {
                idx.index_content(
                    &tower_lsp::lsp_types::Url::parse("file:///app/Main.kt").unwrap(),
                    "package app\nclass Main",
                );
            }
            n < 3
        },
        || true,
        std::time::Duration::from_millis(1),
    );
    assert_eq!(
        verdict,
        Some(true),
        "a JVM source indexed while the scan is still running must open the gate"
    );
}

/// A genuinely JVM-free workspace: the gate must return `false` only AFTER
/// the scan queue drains (the scan has proven there is nothing to find),
/// not before.
#[test]
fn gate_rejects_a_swift_only_workspace_only_after_the_scan_drains() {
    let idx = crate::indexer::Indexer::new();
    idx.index_content(
        &tower_lsp::lsp_types::Url::parse("file:///ios/App.swift").unwrap(),
        "struct App {}",
    );
    let polls = std::sync::atomic::AtomicUsize::new(0);
    let verdict = crate::indexer::jar::wait_for_jvm_sources_gate(
        &idx,
        || polls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 3,
        || true,
        std::time::Duration::from_millis(1),
    );
    assert_eq!(verdict, Some(false));
    assert!(
        polls.load(std::sync::atomic::Ordering::SeqCst) >= 3,
        "the negative verdict must wait for the scan queue to drain"
    );
}

/// A JVM source that is already indexed when the gate is consulted (warm
/// path, or a didOpen that beat the jar task) must open the gate immediately
/// — even if a scan is still in flight — preserving the old scan/jar
/// concurrency for JVM repos.
#[test]
fn gate_opens_immediately_when_a_jvm_source_is_already_indexed() {
    let idx = crate::indexer::Indexer::new();
    idx.index_content(
        &tower_lsp::lsp_types::Url::parse("file:///shared/Model.kt").unwrap(),
        "package shared\nclass Model",
    );
    let verdict = crate::indexer::jar::wait_for_jvm_sources_gate(
        &idx,
        || panic!("gate must not poll the scan state when the index already answers"),
        || true,
        std::time::Duration::from_millis(1),
    );
    assert_eq!(verdict, Some(true));
}

/// A workspace-root change mid-wait supersedes this jar task; the gate must
/// report that instead of answering for the wrong root.
#[test]
fn gate_bails_out_when_the_generation_changes_mid_wait() {
    let idx = crate::indexer::Indexer::new();
    let verdict = crate::indexer::jar::wait_for_jvm_sources_gate(
        &idx,
        || true,
        || false,
        std::time::Duration::from_millis(1),
    );
    assert_eq!(verdict, None, "stale generation must abort, not answer");
}

// ── atomic promotion accessors (refactor PR1) ───────────────────────────────

/// The dotted-name gate mismatch (PR #215 follow-up #13), now fixed inside
/// the named accessor: `jar_qualified_or_bare_has_candidate` passes for a
/// QUALIFIED-only spelling (`com.lib.Base` in `class X : com.lib.Base()`),
/// but promotion keyed the raw string into `jar_bare_names` — which only
/// holds bare names — so the gate passed and the promotion silently
/// no-oped. The accessor must fall back to the bare leaf segment.
#[test]
fn promotion_accessor_promotes_dotted_qualified_names_via_their_leaf() {
    let tmp = tempfile::tempdir().expect("tempdir");
    crate::indexer::test_helpers::with_xdg_cache(tmp.path(), || {
        let jar_path = tmp.path().join("base-lib.jar");
        std::fs::write(&jar_path, b"jar bytes").expect("write fake jar");
        let jar_path_key = jar_path.to_string_lossy().to_string();
        let entry = crate::indexer::jar_cache::make_cache_entry(
            &jar_path,
            vec![make_sidecar_symbol(
                "Base",
                "class",
                "class com.lib.Base",
                "",
            )],
        )
        .expect("cache entry");
        let mut entries = std::collections::HashMap::new();
        entries.insert(jar_path_key.clone(), entry);
        crate::indexer::jar_cache::save_jar_cache(&entries);

        let idx = crate::indexer::Indexer::new();
        let jar_id = idx.jar_table.intern(&jar_path_key);
        idx.jar_bare_names
            .entry("Base".to_owned())
            .or_default()
            .push(jar_id);
        idx.jar_qualified.insert("com.lib.Base".to_owned(), jar_id);

        // The caller-side spelling is the QUALIFIED name.
        let mut budget = 0usize; // cache-backed, so zero IPC budget suffices
        crate::indexer::jar::ensure_jar_definitions_for(&idx, "com.lib.Base", &mut budget);
        assert!(
            idx.materialized.contains(&jar_id),
            "a dotted qualified spelling must promote via its bare leaf — \
             the gate already passes for it, so a silent no-op is a latent \
             dead-end for hierarchy walks over qualified super types"
        );
    });
}

/// The atomic read accessor: gate + promote + read in ONE call, so no caller
/// can reintroduce the promote-AFTER-read ordering bug class (two instances
/// of which shipped and were caught by review during the lazy-loading work).
#[test]
fn extension_entries_accessor_promotes_before_reading() {
    let tmp = tempfile::tempdir().expect("tempdir");
    crate::indexer::test_helpers::with_xdg_cache(tmp.path(), || {
        let jar_path = tmp.path().join("ext-lib.jar");
        std::fs::write(&jar_path, b"jar bytes").expect("write fake jar");
        let jar_path_key = jar_path.to_string_lossy().to_string();
        let entry = crate::indexer::jar_cache::make_cache_entry(
            &jar_path,
            vec![make_sidecar_extension(
                "pad",
                "Widget",
                "fun Widget.pad(): Widget",
            )],
        )
        .expect("cache entry");
        let mut entries = std::collections::HashMap::new();
        entries.insert(jar_path_key.clone(), entry);
        crate::indexer::jar_cache::save_jar_cache(&entries);

        let idx = crate::indexer::Indexer::new();
        let jar_id = idx.jar_table.intern(&jar_path_key);
        idx.jar_extension_receivers
            .entry("Widget".to_owned())
            .or_default()
            .push(jar_id);

        let mut budget = 0usize;
        let entries = crate::indexer::jar::extension_entries_for(&idx, "Widget", &mut budget);
        let found = entries.is_some_and(|extension_entries| {
            extension_entries
                .iter()
                .any(|extension_entry| extension_entry.name == "pad")
        });
        assert!(
            found,
            "one atomic call must materialize the Tier-1-only jar AND return \
             its extension entries"
        );
    });
}

/// A JAR-compiled extension on a nullable receiver (`fun String?.orEmpty()`)
/// must key into `extension_by_receiver` under the BASE type `"String"`, the
/// same key the parser (source side) already uses for a source-defined
/// `fun String?.foo()` — every lookup site (`resolve_extension_in_scope`,
/// completion, nullable-call diagnostics) asks for the base type, never the
/// `?`-suffixed spelling. Before the fix, the JAR indexer keyed this on the
/// raw `"String?"` string instead, so the extension was indexed but never
/// found.
#[test]
fn jar_nullable_receiver_extension_is_keyed_on_the_base_type() {
    let indexer = idx();
    let symbols = vec![make_sidecar_extension(
        "orEmpty",
        "String?",
        "fun String?.orEmpty(): String",
    )];
    populate_from_symbols(
        &indexer,
        "/gradle/caches/kotlin-stdlib.jar".as_ref(),
        &symbols,
    );

    assert!(
        indexer
            .extension_by_receiver
            .get("String")
            .is_some_and(|entries| entries.iter().any(|e| e.name == "orEmpty")),
        "a nullable-receiver JAR extension must key on the base type \"String\""
    );
    assert!(
        indexer.extension_by_receiver.get("String?").is_none(),
        "the raw \"String?\" key must never appear — no lookup site asks for it"
    );
}

/// A JAR-compiled extension on a nested-type receiver (`fun Outer.Inner
/// .foo()`) must key on the LEAF type `"Inner"`, matching every lookup site
/// (which resolves a receiver expression down to its own leaf type name).
/// The sidecar's `KmType.render` does `substringAfterLast('/')`, which strips
/// the package but keeps dot-separated nesting (`"Outer.Inner"`) — before the
/// fix, the JAR indexer kept that whole dotted string as the key instead of
/// reducing it to `"Inner"`.
#[test]
fn jar_nested_type_receiver_extension_is_keyed_on_the_leaf_type() {
    let indexer = idx();
    let symbols = vec![make_sidecar_extension(
        "leaf",
        "Outer.Inner",
        "fun Outer.Inner.leaf(): Unit",
    )];
    populate_from_symbols(
        &indexer,
        "/gradle/caches/nested-types.jar".as_ref(),
        &symbols,
    );

    assert!(
        indexer
            .extension_by_receiver
            .get("Inner")
            .is_some_and(|entries| entries.iter().any(|e| e.name == "leaf")),
        "a nested-type-receiver JAR extension must key on the leaf type \"Inner\""
    );
    assert!(
        indexer.extension_by_receiver.get("Outer.Inner").is_none(),
        "the raw dotted \"Outer.Inner\" key must never appear"
    );
}

/// The Tier-1 manifest path (`populate_tier1_from_manifest` /
/// `jar_extension_receivers`) must key extensions identically to the Tier-2
/// path above — `jar::extension_receiver_key` is the single shared helper
/// both call sites (`build_jar_file_data` and
/// `sidecar_symbols_to_manifest_names`, which `build_jar_manifest`'s
/// sidecar-batch loop delegates to) use, so this pins the second call site's
/// contract directly.
///
/// Goes through `sidecar_symbols_to_manifest_names` itself — the exact
/// mapping `build_jar_manifest` wires to its real sidecar response — rather
/// than building an already-normalized `JarManifestName` by calling
/// `extension_receiver_key` in the test (review finding: that shape can
/// never fail even if the production call site's own normalization were
/// reverted, since the test would have pre-normalized either way). Feeding
/// raw `SidecarSymbol`s (the sidecar's own un-normalized wire shape, same as
/// Tier 2's fixtures above) through the real mapping function is what makes
/// this test able to catch a regression in that call site.
#[test]
fn jar_manifest_tier1_receiver_key_matches_tier2() {
    let indexer = idx();
    let jar_id = indexer.jar_table.intern("/gradle/caches/kotlin-stdlib.jar");
    let symbols = vec![
        make_sidecar_extension("orEmpty", "String?", "fun String?.orEmpty(): String"),
        make_sidecar_extension("leaf", "Outer.Inner", "fun Outer.Inner.leaf(): Unit"),
    ];
    let names = crate::indexer::jar::sidecar_symbols_to_manifest_names(&symbols);
    crate::indexer::jar::populate_tier1_from_manifest(&indexer, jar_id, &names);

    assert!(
        indexer.jar_extension_receivers.contains_key("String"),
        "Tier 1 must key the nullable-receiver extension on \"String\""
    );
    assert!(
        indexer.jar_extension_receivers.contains_key("Inner"),
        "Tier 1 must key the nested-type-receiver extension on \"Inner\""
    );
    assert!(
        !indexer.jar_extension_receivers.contains_key("String?"),
        "Tier 1 must never key on the raw \"String?\" spelling"
    );
    assert!(
        !indexer.jar_extension_receivers.contains_key("Outer.Inner"),
        "Tier 1 must never key on the raw dotted \"Outer.Inner\" spelling"
    );
}

/// Pins the fix for this task's schema-meaning change: `extension_receiver`
/// entries written by a pre-fix build are keyed on the OLD (buggy)
/// derivation, not `jar::extension_receiver_key`'s. Neither a JAR's own
/// (mtime, size) fingerprint nor an unbumped version constant would notice
/// that, so a user upgrading kmp-lsp would silently keep serving stale,
/// wrongly-keyed Tier-1 extension data forever. `3` is deliberately
/// hardcoded (matching the sibling `..._ignores_a_stale_pre_field_extraction_
/// version` test's own rationale for hardcoding `2`): it is the exact
/// version this manifest cache shipped with immediately before this fix.
#[test]
fn jar_manifest_cache_ignores_a_stale_v3_version() {
    let tmp = tempfile::tempdir().expect("tempdir");
    crate::indexer::test_helpers::with_xdg_cache(tmp.path(), || {
        let mut stale_entries: std::collections::HashMap<
            String,
            crate::indexer::jar_manifest_cache::JarManifestEntry,
        > = std::collections::HashMap::new();
        stale_entries.insert(
            "/gradle/caches/kotlin-stdlib.jar".to_owned(),
            crate::indexer::jar_manifest_cache::JarManifestEntry {
                mtime_secs: 1_700_000_000,
                mtime_nanos: 0,
                file_size: 999,
                names: vec![crate::indexer::jar_manifest_cache::JarManifestName {
                    name: "orEmpty".to_owned(),
                    kind: "fun".to_owned(),
                    container: None,
                    package: None,
                    extension_receiver: Some("String?".to_owned()),
                }],
            },
        );
        crate::indexer::jar_manifest_cache::write_versioned_manifest_cache_for_test(
            3,
            &stale_entries,
        );

        let loaded = crate::indexer::jar_manifest_cache::load_jar_manifest_cache();
        assert!(
            loaded.is_empty(),
            "a manifest cache written by the pre-key-fix version (3) must be ignored, \
             not served stale — the version constant must have been bumped past 3"
        );
    });
}

/// PR3 regression test (unwired Tier-2 reads): `resolve_via_imports` read
/// `jar_definitions` with NO preceding promotion, so an explicitly imported
/// symbol whose JAR was Tier-1-only (manifest known, Tier-2 cache-backed but
/// not yet materialized) was silently invisible to goto-definition/hover —
/// the exact promote-AFTER-read shape that shipped as the first ordering bug.
/// A cache-backed candidate must materialize even on the zero-budget path
/// and resolve through the import.
#[test]
fn resolve_via_imports_promotes_a_tier1_only_cache_backed_import_target() {
    let tmp = tempfile::tempdir().expect("tempdir");
    crate::indexer::test_helpers::with_xdg_cache(tmp.path(), || {
        let jar_path = tmp.path().join("import-target-lib.jar");
        std::fs::write(&jar_path, b"fake jar bytes").expect("write fake jar");
        let jar_path_key = jar_path.to_string_lossy().to_string();

        let mut symbol =
            make_sidecar_symbol("CachedImportType", "class", "class CachedImportType", "");
        symbol.pkg = "com.fixture.pkg".to_owned();
        let entry = crate::indexer::jar_cache::make_cache_entry(&jar_path, vec![symbol])
            .expect("cache entry for existing file");
        let mut entries = std::collections::HashMap::new();
        entries.insert(jar_path_key.clone(), entry);
        crate::indexer::jar_cache::save_jar_cache(&entries);

        let indexer = idx();
        let jar_id = indexer.jar_table.intern(&jar_path_key);
        indexer
            .jar_bare_names
            .entry("CachedImportType".to_owned())
            .or_default()
            .push(jar_id);

        let caller_uri = Url::parse("file:///workspace/src/Caller.kt").expect("caller uri");
        indexer.index_content(
            &caller_uri,
            "package com.app\n\
             import com.fixture.pkg.CachedImportType\n\
             val holder = CachedImportType()\n",
        );

        let locations =
            crate::resolver::resolve_symbol_no_rg(&indexer, "CachedImportType", &caller_uri);
        assert!(
            !locations.is_empty(),
            "an explicitly imported, cache-backed Tier-1-only JAR symbol must \
             be visible to resolution — the read must promote first"
        );
        assert!(
            locations[0].uri.as_str().starts_with("jar:"),
            "the resolved location must point into the JAR, got {}",
            locations[0].uri
        );
    });
}

/// PR3 regression test (unwired Tier-2 reads): `Indexer::lookup_definitions`
/// merged `jar_definitions` into its result with NO preceding promotion, so
/// every consumer of `definition_locations` (references, rename, highlight,
/// semantic tokens, the NoRg/IndexOnly resolution tails) missed symbols whose
/// JAR was Tier-1-only. A cache-backed candidate must materialize even on the
/// zero-budget path and appear in the merged result.
#[test]
fn lookup_definitions_promotes_a_tier1_only_cache_backed_name() {
    let tmp = tempfile::tempdir().expect("tempdir");
    crate::indexer::test_helpers::with_xdg_cache(tmp.path(), || {
        let jar_path = tmp.path().join("bare-name-lib.jar");
        std::fs::write(&jar_path, b"fake jar bytes").expect("write fake jar");
        let jar_path_key = jar_path.to_string_lossy().to_string();

        let mut symbol = make_sidecar_symbol("CachedBareType", "class", "class CachedBareType", "");
        symbol.pkg = "com.fixture.pkg".to_owned();
        let entry = crate::indexer::jar_cache::make_cache_entry(&jar_path, vec![symbol])
            .expect("cache entry for existing file");
        let mut entries = std::collections::HashMap::new();
        entries.insert(jar_path_key.clone(), entry);
        crate::indexer::jar_cache::save_jar_cache(&entries);

        let indexer = idx();
        let jar_id = indexer.jar_table.intern(&jar_path_key);
        indexer
            .jar_bare_names
            .entry("CachedBareType".to_owned())
            .or_default()
            .push(jar_id);

        let locations = indexer.definition_locations("CachedBareType");
        assert!(
            !locations.is_empty(),
            "a cache-backed Tier-1-only JAR symbol must be visible through \
             lookup_definitions — the read must promote first"
        );
        assert!(
            locations[0].uri.as_str().starts_with("jar:"),
            "the resolved location must point into the JAR, got {}",
            locations[0].uri
        );
    });
}

/// Regression guard: `Url::from_file_path` requires a path that is
/// "absolute" per the CURRENT OS's own convention (e.g. a Unix-style
/// `/home/...` string is not absolute on Windows — it has no drive letter).
/// Many existing fixtures in this file use such OS-agnostic-looking strings
/// purely as opaque map keys (the JAR never actually needs to exist on
/// disk), which broke on Windows CI once `populate_from_symbols` started
/// requiring `Url::from_file_path` to succeed for the (real) space-escaping
/// fix. `populate_from_symbols` must fall back to the previous naive URI
/// construction rather than dropping the JAR's symbols entirely — real
/// production paths always come from this OS's own filesystem and never
/// hit the fallback branch.
#[test]
fn populate_from_symbols_falls_back_for_a_non_absolute_path() {
    let indexer = idx();
    // Not absolute on ANY OS — deterministically exercises the fallback
    // branch everywhere, unlike a Unix-style string (only non-absolute on
    // Windows) or Windows-style string (only non-absolute on Unix).
    let jar_path = "relative/path/to/some.jar";
    let symbols = vec![make_sidecar_symbol("Probe", "class", "class Probe", "")];

    let count = populate_from_symbols(&indexer, jar_path.as_ref(), &symbols);

    assert_eq!(
        count, 1,
        "a non-absolute path must fall back to indexing the JAR's symbols, not drop them"
    );
    let probe_locs = indexer.lookup_definitions("Probe");
    assert_eq!(probe_locs.len(), 1, "Probe should still be found");
}

#[test]
fn scan_gradle_jars_split_returns_jars_in_path_order() {
    // 40 artifacts: a HashMap-ordered result matches the sorted order with
    // probability 1/40!, so an unsorted implementation fails reliably.
    let tmpdir = tempfile::tempdir().unwrap();
    for index in 0..40 {
        let artifact = format!("lib-{index:02}");
        write_compiled_jar(
            tmpdir.path(),
            "com.example",
            &artifact,
            "1.0.0",
            &[("a", "x")],
        );
        write_sources_jar(
            tmpdir.path(),
            "com.example",
            &artifact,
            "1.0.0",
            &[("a", "x")],
        );
    }

    let (compiled, sources) = crate::indexer::jar::scan_gradle_jars_split(Some(tmpdir.path()));

    assert_eq!(compiled.len(), 40);
    assert_eq!(sources.len(), 40);
    for (label, jars) in [("compiled", compiled), ("sources", sources)] {
        let mut sorted = jars.clone();
        sorted.sort();
        assert_eq!(jars, sorted, "{label} JARs must come back in path order");
    }
}
