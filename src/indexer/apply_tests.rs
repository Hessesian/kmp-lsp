//! Tests for `indexer::apply` — the "write path" of the index.
//!
//! `super` = `crate::indexer::apply`
//! `crate::indexer` = the parent `indexer` module.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use dashmap::DashMap;
use tower_lsp::lsp_types::*;

use super::super::cache::{cache_entry_to_file_result, FileCacheEntry};
use crate::indexer::{build_bare_names, file_contributions, stale_keys_for, Indexer};
use crate::types::{IndexStats, WorkspaceIndexResult};

// ── Test helpers ──────────────────────────────────────────────────────────────

/// Build a `file://` URL rooted under the system temp directory.
fn uri(name: &str) -> Url {
    let path = std::env::temp_dir().join(name.trim_start_matches('/'));
    Url::from_file_path(path).unwrap()
}

/// Convenience: create an Indexer and call `index_content` once.
fn indexed(name: &str, src: &str) -> (Url, Indexer) {
    let u = uri(name);
    let idx = Indexer::new();
    idx.index_content(&u, src);
    (u, idx)
}

// ─────────────────────────────────────────────────────────────────────────────
//  Migrated tests (originally in indexer.rs inline test module)
// ─────────────────────────────────────────────────────────────────────────────

/// `parse_file` must return the URI, package, and both symbols from the source.
#[test]
fn parse_file_returns_symbols_issue_apply() {
    let src = r#"
package com.example

class Foo {
    fun bar(): String = "test"
}
"#;
    let u = uri("/Foo.kt");
    let result = Indexer::parse_file(&u, src);

    assert_eq!(result.uri, u);
    assert_eq!(result.data.package, Some("com.example".to_string()));
    assert_eq!(
        result.data.symbols.len(),
        2,
        "expected class + fun, got: {:?}",
        result
            .data
            .symbols
            .iter()
            .map(|s| &s.name)
            .collect::<Vec<_>>()
    );
    assert!(
        result.data.symbols.iter().any(|s| s.name == "Foo"),
        "Foo missing"
    );
    assert!(
        result.data.symbols.iter().any(|s| s.name == "bar"),
        "bar missing"
    );
    assert!(result.error.is_none());
}

/// `parse_file` must populate `supertypes` when a class extends an interface.
#[test]
fn parse_file_extracts_supertypes_issue_apply() {
    let src = r#"
interface Base
class Child : Base
"#;
    let u = uri("/Child.kt");
    let result = Indexer::parse_file(&u, src);

    assert!(
        result.supertypes.iter().any(|(name, _)| name == "Base"),
        "expected (\"Base\", _) in supertypes; got: {:?}",
        result.supertypes,
    );
}

/// `apply_file_result` must insert the symbol into `definitions` with the file's URI.
#[test]
fn apply_file_result_updates_index_issue_apply() {
    let u = uri("/Test.kt");
    let result = Indexer::parse_file(&u, "class TestClass");

    let idx = Indexer::new();
    idx.apply_file_result(&result);

    assert!(
        idx.definitions.contains_key("TestClass"),
        "TestClass missing from definitions"
    );
    let locs = idx.definitions.get("TestClass").unwrap();
    assert_eq!(locs.len(), 1);
    assert_eq!(idx.file_table.location(locs[0]).unwrap().uri, u);
}

/// Re-indexing the same file with new content must remove the old symbol.
#[test]
fn apply_file_result_clears_stale_entries_issue_apply() {
    let u = uri("/Test.kt");
    let idx = Indexer::new();

    // First pass: OldName
    idx.apply_file_result(&Indexer::parse_file(&u, "class OldName"));
    assert!(
        idx.definitions.contains_key("OldName"),
        "OldName must exist after first apply"
    );

    // Second pass: NewName (same URI)
    idx.apply_file_result(&Indexer::parse_file(&u, "class NewName"));

    let old_empty = idx
        .definitions
        .get("OldName")
        .map(|v| v.is_empty())
        .unwrap_or(true);
    assert!(
        old_empty,
        "OldName locations should be cleared after re-index"
    );
    assert!(
        idx.definitions.contains_key("NewName"),
        "NewName should be present"
    );
}

/// When file `Foo.kt` declares `class Bar`, `apply_file_result` must insert
/// *both* `com.example.Bar` (pkg.Sym) and `com.example.Foo.Bar` (pkg.FileStem.Sym).
/// After re-indexing with Bar removed, both qualified keys must be gone.
#[test]
fn apply_file_result_removes_both_stale_qualified_keys_issue_apply() {
    let idx = Indexer::new();
    let u = Url::parse("file:///pkg/Foo.kt").unwrap();

    // First index: Bar exists
    idx.index_content(&u, "package com.example\nclass Bar {}");
    assert!(
        idx.qualified.contains_key("com.example.Bar"),
        "initial pkg.Sym missing"
    );
    assert!(
        idx.qualified.contains_key("com.example.Foo.Bar"),
        "initial pkg.Stem.Sym missing"
    );

    // Re-index: Bar removed
    idx.index_content(&u, "package com.example\n// empty");
    assert!(
        !idx.qualified.contains_key("com.example.Bar"),
        "stale pkg.Sym not removed"
    );
    assert!(
        !idx.qualified.contains_key("com.example.Foo.Bar"),
        "stale pkg.Stem.Sym not removed"
    );
}

/// `apply_workspace_result` must index files that were cache-hits (not just freshly parsed).
#[test]
fn apply_workspace_result_includes_cached_files_issue_apply() {
    let u = uri("/Cached.kt");

    // Simulate a cache hit: parse first, then wrap in a FileCacheEntry.
    let parsed = Indexer::parse_file(&u, "class CachedClass");
    let entry = FileCacheEntry {
        mtime_secs: 0,
        file_size: 0,
        content_hash: 0,
        file_data: std::sync::Arc::new(parsed.data.clone()),
        qualified_keys: vec![],
    };
    let cached_result = cache_entry_to_file_result(&u, &entry);

    let workspace_result = WorkspaceIndexResult {
        files: vec![cached_result],
        stats: IndexStats {
            cache_hits: 1,
            ..Default::default()
        },
        workspace_root: std::path::PathBuf::from("/"),
        aborted: false,
        complete_scan: true,
    };

    let idx = Indexer::new();
    idx.apply_workspace_result(workspace_result);

    assert!(
        idx.definitions.contains_key("CachedClass"),
        "CachedClass from cache hit should be in definitions index",
    );
    assert!(
        idx.files.contains_key(u.as_str()),
        "CachedClass file should be in files map",
    );
}

/// Switching workspaces: `apply_workspace_result` must clear symbols from the
/// previous workspace before applying the new one.
#[test]
fn apply_workspace_result_clears_stale_workspace_issue_apply() {
    let idx = Indexer::new();

    // First workspace: ClassA
    let u1 = uri("/A.kt");
    idx.apply_workspace_result(WorkspaceIndexResult {
        files: vec![Indexer::parse_file(&u1, "class ClassA")],
        stats: IndexStats::default(),
        workspace_root: std::path::PathBuf::from("/workspace_a"),
        aborted: false,
        complete_scan: true,
    });
    assert!(
        idx.definitions.contains_key("ClassA"),
        "ClassA must be present after first apply"
    );

    // Second workspace: ClassB only
    let u2 = uri("/B.kt");
    idx.apply_workspace_result(WorkspaceIndexResult {
        files: vec![Indexer::parse_file(&u2, "class ClassB")],
        stats: IndexStats::default(),
        workspace_root: std::path::PathBuf::from("/workspace_b"),
        aborted: false,
        complete_scan: true,
    });

    assert!(
        !idx.definitions.contains_key("ClassA"),
        "ClassA must be gone after workspace switch",
    );
    assert!(
        idx.definitions.contains_key("ClassB"),
        "ClassB must be present after workspace switch",
    );
}

/// `apply_workspace_result` must combine both cache-hit and freshly-parsed files.
#[test]
fn apply_workspace_result_mixed_cache_and_parsed_issue_apply() {
    let u_cached = uri("/Cached.kt");
    let u_parsed = uri("/Parsed.kt");

    let cached_parse = Indexer::parse_file(&u_cached, "class CachedClass");
    let entry = FileCacheEntry {
        mtime_secs: 0,
        file_size: 0,
        content_hash: 0,
        file_data: std::sync::Arc::new(cached_parse.data.clone()),
        qualified_keys: vec![],
    };
    let cached_result = cache_entry_to_file_result(&u_cached, &entry);
    let parsed_result = Indexer::parse_file(&u_parsed, "class ParsedClass");

    let idx = Indexer::new();
    idx.apply_workspace_result(WorkspaceIndexResult {
        files: vec![cached_result, parsed_result],
        stats: IndexStats {
            cache_hits: 1,
            files_parsed: 1,
            ..Default::default()
        },
        workspace_root: std::path::PathBuf::from("/"),
        aborted: false,
        complete_scan: true,
    });

    assert!(
        idx.definitions.contains_key("CachedClass"),
        "CachedClass (from cache) should be in index"
    );
    assert!(
        idx.definitions.contains_key("ParsedClass"),
        "ParsedClass (freshly parsed) should be in index"
    );
    assert_eq!(idx.files.len(), 2, "exactly 2 files in index");
}

// ─────────────────────────────────────────────────────────────────────────────
//  New tests: `file_contributions` (pure)
// ─────────────────────────────────────────────────────────────────────────────

/// `file_contributions` must map each symbol name to a location in `definitions`.
#[test]
fn file_contributions_produces_definitions_issue_apply() {
    let u = uri("/Bar.kt");
    let result = Indexer::parse_file(&u, "class Bar");
    let contrib = file_contributions(&result);

    assert!(
        contrib.definitions.contains_key("Bar"),
        "definitions must contain the symbol name",
    );
    let locs = &contrib.definitions["Bar"];
    assert_eq!(locs.len(), 1);
    assert_eq!(locs[0].uri, u);
}

/// `file_contributions` must insert `pkg.Sym` into the qualified map.
#[test]
fn file_contributions_produces_qualified_pkg_sym_issue_apply() {
    let u = uri("/Bar.kt");
    let result = Indexer::parse_file(&u, "package com.example\nclass Bar");
    let contrib = file_contributions(&result);

    assert!(
        contrib.qualified.contains_key("com.example.Bar"),
        "qualified must contain pkg.Sym; keys: {:?}",
        contrib.qualified.keys().collect::<Vec<_>>(),
    );
}

/// When the file stem differs from the symbol name, `file_contributions` must
/// insert BOTH `pkg.Sym` and `pkg.FileStem.Sym` into the qualified map.
#[test]
fn file_contributions_dual_qualified_keys_when_stem_differs_issue_apply() {
    // File is Foo.kt but defines class Bar → stem("Foo") ≠ name("Bar")
    let u = uri("/Foo.kt");
    let result = Indexer::parse_file(&u, "package com.example\nclass Bar");
    let contrib = file_contributions(&result);

    assert!(
        contrib.qualified.contains_key("com.example.Bar"),
        "pkg.Sym key missing; keys: {:?}",
        contrib.qualified.keys().collect::<Vec<_>>(),
    );
    assert!(
        contrib.qualified.contains_key("com.example.Foo.Bar"),
        "pkg.FileStem.Sym key missing; keys: {:?}",
        contrib.qualified.keys().collect::<Vec<_>>(),
    );
}

/// When the symbol name equals the file stem, NO extra `pkg.Stem.Sym` key
/// should be produced (it would duplicate the primary `pkg.Sym` key).
#[test]
fn file_contributions_no_stem_key_when_sym_equals_stem_issue_apply() {
    // File is Foo.kt and defines class Foo → stem == name
    let u = uri("/Foo.kt");
    let result = Indexer::parse_file(&u, "package com.example\nclass Foo");
    let contrib = file_contributions(&result);

    // Primary key must exist
    assert!(
        contrib.qualified.contains_key("com.example.Foo"),
        "pkg.Sym key must be present",
    );
    // Duplicate stem key must NOT exist
    assert!(
        !contrib.qualified.contains_key("com.example.Foo.Foo"),
        "pkg.Stem.Sym must NOT be inserted when stem == sym",
    );
}

/// `file_contributions` must populate `subtypes` from `result.supertypes`.
#[test]
fn file_contributions_populates_subtypes_from_supertypes_issue_apply() {
    let u = uri("/Child.kt");
    // Child : Base  →  supertypes = [("Base", location-of-Child)]
    let result = Indexer::parse_file(&u, "class Child : Base");
    let contrib = file_contributions(&result);

    assert!(
        contrib.subtypes.contains_key("Base"),
        "subtypes must contain the supertype name; keys: {:?}",
        contrib.subtypes.keys().collect::<Vec<_>>(),
    );
    let locs = &contrib.subtypes["Base"];
    assert!(
        !locs.is_empty(),
        "subtypes[\"Base\"] must have at least one location"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
//  New tests: `stale_keys_for` (pure)
// ─────────────────────────────────────────────────────────────────────────────

/// `stale_keys_for` must return every symbol name from the old FileData.
#[test]
fn stale_keys_returns_definition_names_issue_apply() {
    let u = uri("/Foo.kt");
    let result = Indexer::parse_file(&u, "class Foo\nfun bar() {}");
    let stale = stale_keys_for(&u, &result.data);

    assert!(
        stale.definition_names.contains(&"Foo".to_string()),
        "Foo missing from stale definition_names: {:?}",
        stale.definition_names,
    );
    assert!(
        stale.definition_names.contains(&"bar".to_string()),
        "bar missing from stale definition_names: {:?}",
        stale.definition_names,
    );
}

/// When stem ≠ symbol, `stale_keys_for` must return both `pkg.Sym` and `pkg.Stem.Sym`.
#[test]
fn stale_keys_returns_both_qualified_keys_when_stem_differs_issue_apply() {
    // File Foo.kt declares class Bar in package com.example
    let u = uri("/Foo.kt");
    let result = Indexer::parse_file(&u, "package com.example\nclass Bar");
    let stale = stale_keys_for(&u, &result.data);

    assert!(
        stale
            .qualified_keys
            .contains(&"com.example.Bar".to_string()),
        "pkg.Sym key missing from stale keys: {:?}",
        stale.qualified_keys,
    );
    assert!(
        stale
            .qualified_keys
            .contains(&"com.example.Foo.Bar".to_string()),
        "pkg.Stem.Sym key missing from stale keys: {:?}",
        stale.qualified_keys,
    );
}

/// When stem == symbol, `stale_keys_for` must NOT produce a duplicate stem key.
#[test]
fn stale_keys_no_stem_key_when_sym_equals_stem_issue_apply() {
    // File Foo.kt declares class Foo — stem == name
    let u = uri("/Foo.kt");
    let result = Indexer::parse_file(&u, "package com.example\nclass Foo");
    let stale = stale_keys_for(&u, &result.data);

    assert!(
        stale
            .qualified_keys
            .contains(&"com.example.Foo".to_string()),
        "pkg.Sym must be present: {:?}",
        stale.qualified_keys,
    );
    assert!(
        !stale
            .qualified_keys
            .contains(&"com.example.Foo.Foo".to_string()),
        "duplicate pkg.Stem.Sym must NOT appear when stem == sym: {:?}",
        stale.qualified_keys,
    );
}

/// `stale_keys_for` must propagate the package from the old FileData.
#[test]
fn stale_keys_propagates_package_issue_apply() {
    let u = uri("/Foo.kt");
    let result = Indexer::parse_file(&u, "package com.example\nclass Foo");
    let stale = stale_keys_for(&u, &result.data);

    assert_eq!(
        stale.package.as_deref(),
        Some("com.example"),
        "package field should match the parsed package",
    );
}

// ─────────────────────────────────────────────────────────────────────────────
//  New tests: `build_bare_names` (pure)
// ─────────────────────────────────────────────────────────────────────────────

/// `build_bare_names` must return a sorted, deduplicated list of keys.
#[test]
fn build_bare_names_sorted_and_deduped_issue_apply() {
    let map: DashMap<String, Vec<Location>> = DashMap::new();
    map.insert("Zebra".to_string(), vec![]);
    map.insert("Alpha".to_string(), vec![]);
    map.insert("Zebra".to_string(), vec![]); // duplicate key — DashMap overwrites

    let names = build_bare_names(&map);

    // Sorted
    assert!(
        names.windows(2).all(|w| w[0] <= w[1]),
        "names must be sorted; got: {names:?}",
    );
    // No duplicates
    let unique_count = {
        let mut v = names.clone();
        v.dedup();
        v.len()
    };
    assert_eq!(
        names.len(),
        unique_count,
        "names must be deduplicated; got: {names:?}"
    );

    // Contains both symbols
    assert!(
        names.contains(&"Alpha".to_string()),
        "Alpha missing: {names:?}"
    );
    assert!(
        names.contains(&"Zebra".to_string()),
        "Zebra missing: {names:?}"
    );
}

/// `build_bare_names` on an empty map must return an empty vec.
#[test]
fn build_bare_names_empty_map_returns_empty_issue_apply() {
    let map: DashMap<String, Vec<Location>> = DashMap::new();
    let names = build_bare_names(&map);
    assert!(
        names.is_empty(),
        "expected empty vec for empty map; got: {names:?}"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
//  New tests: `Indexer::index_content`
// ─────────────────────────────────────────────────────────────────────────────

/// `index_content` must return `None` (and NOT increment `parse_count`) when the
/// content hash is identical to the previously indexed content.
#[test]
fn index_content_returns_none_on_unchanged_content_issue_apply() {
    let u = uri("/Foo.kt");
    let idx = Indexer::new();
    let src = "class Foo";

    // First call: parsed
    let result1 = idx.index_content(&u, src);
    assert!(result1.is_some(), "first index_content must return Some");
    let count_after_first = idx.parse_count.load(Ordering::Relaxed);

    // Second call: identical content → should skip
    let result2 = idx.index_content(&u, src);
    assert!(
        result2.is_none(),
        "second index_content with same content must return None"
    );
    assert_eq!(
        idx.parse_count.load(Ordering::Relaxed),
        count_after_first,
        "parse_count must NOT increase when content is unchanged",
    );
}

/// `index_content` must return `Some` and increment `parse_count` when the content
/// has changed since the last index.
#[test]
fn index_content_returns_some_and_increments_parse_count_on_change_issue_apply() {
    let u = uri("/Foo.kt");
    let idx = Indexer::new();

    idx.index_content(&u, "class Foo");
    let count_after_first = idx.parse_count.load(Ordering::Relaxed);

    let result = idx.index_content(&u, "class FooUpdated");
    assert!(result.is_some(), "changed content must yield Some(data)");
    assert_eq!(
        idx.parse_count.load(Ordering::Relaxed),
        count_after_first + 1,
        "parse_count must increment by 1 on content change",
    );
}

/// `index_content` must remove the URI's entry from `completion_cache` so that
/// stale completions are not served after a file changes.
#[test]
fn index_content_clears_completion_cache_for_uri_issue_apply() {
    let u = uri("/Foo.kt");
    let idx = Indexer::new();

    // Seed the cache with a fake entry for this URI.
    idx.completion_cache.insert(u.to_string(), Arc::new(vec![]));
    assert!(
        idx.completion_cache.contains_key(u.as_str()),
        "pre-condition: completion_cache should have the entry",
    );

    // Indexing new content must evict the cache entry.
    idx.index_content(&u, "class Foo");

    assert!(
        !idx.completion_cache.contains_key(u.as_str()),
        "completion_cache entry must be removed after index_content",
    );
}

// ─────────────────────────────────────────────────────────────────────────────
//  New tests: `Indexer::rebuild_bare_name_cache`
// ─────────────────────────────────────────────────────────────────────────────

/// After indexing a file, `bare_name_cache` must contain the symbol names from
/// that file.
#[test]
fn rebuild_bare_name_cache_contains_symbol_names_issue_apply() {
    let u = uri("/MyClass.kt");
    let idx = Indexer::new();
    idx.index_content(&u, "class MyClass\nfun helperFn() {}");
    // Cache is now lazy — ensure it's rebuilt before reading.
    idx.ensure_bare_names_fresh();

    let cache = idx.bare_name_cache.read().unwrap();
    assert!(
        cache.contains(&"MyClass".to_string()),
        "bare_name_cache must contain MyClass; cache: {cache:?}",
    );
    assert!(
        cache.contains(&"helperFn".to_string()),
        "bare_name_cache must contain helperFn; cache: {cache:?}",
    );
}

/// `rebuild_bare_name_cache` is idempotent: calling it twice produces the same result.
#[test]
fn rebuild_bare_name_cache_is_idempotent_issue_apply() {
    let (_, idx) = indexed("/X.kt", "class X\nfun x() {}");

    idx.rebuild_bare_name_cache();
    let first: Vec<String> = idx.bare_name_cache.read().unwrap().clone();

    idx.rebuild_bare_name_cache();
    let second: Vec<String> = idx.bare_name_cache.read().unwrap().clone();

    assert_eq!(first, second, "rebuild_bare_name_cache must be idempotent");
}

/// Regression: `reset_index_state` must not self-deadlock when an extension
/// receiver carries BOTH a library and a workspace entry.
///
/// The old code inserted into `extension_by_receiver` *while iterating it*
/// (`iter()` holds a read guard on the current shard; `insert(entry.key())`
/// then requests a write lock on that same shard). parking_lot RwLocks are
/// non-reentrant, so the thread deadlocks on itself. It only fires when the
/// retained set differs from the original (`entries.len() != before`), i.e. a
/// receiver with mixed library+workspace entries — data-dependent, which is why
/// it surfaced only on large real workspaces and looked intermittent.
///
/// Runs `reset_index_state` under a watchdog so a regression fails via timeout
/// instead of hanging the whole test binary.
#[test]
fn reset_index_state_mixed_extension_receiver_no_deadlock() {
    use crate::types::{ExtensionEntry, FileData, Visibility};
    use std::sync::mpsc;
    use std::time::Duration;

    let lib_uri = "jar:file:///dep-sources.jar!/com/example/Lib.kt".to_string();
    let ws_uri = uri("/Workspace.kt").to_string();

    let idx = Arc::new(Indexer::new());
    // The library file is registered so the is_library check retains its entry;
    // both files live in `files` so they survive the earlier `files.retain` pass.
    idx.library_uris.insert(lib_uri.clone());
    idx.files
        .insert(lib_uri.clone(), Arc::new(FileData::default()));
    idx.files
        .insert(ws_uri.clone(), Arc::new(FileData::default()));

    let mk = |file_uri: &str, name: &str| ExtensionEntry {
        file_uri: file_uri.to_string(),
        name: name.to_string(),
        kind: SymbolKind::FUNCTION,
        detail: String::new(),
        visibility: Visibility::Public,
        package: None,
        trailing_lambda: false,
        deprecated: false,
        container: None,
    };
    // Mixed receiver: reset keeps the library entry and drops the workspace one,
    // forcing the `entries.len() != before` insert branch — the deadlock trigger.
    idx.extension_by_receiver.insert(
        "Foo".to_string(),
        vec![mk(&lib_uri, "libExt"), mk(&ws_uri, "wsExt")],
    );

    let (tx, rx) = mpsc::channel();
    let idx2 = Arc::clone(&idx);
    let handle = std::thread::spawn(move || {
        idx2.reset_index_state();
        let _ = tx.send(());
    });
    match rx.recv_timeout(Duration::from_secs(10)) {
        Ok(()) => handle.join().unwrap(),
        Err(_) => panic!(
            "reset_index_state deadlocked on a mixed extension receiver \
             (insert while iterating extension_by_receiver)"
        ),
    }

    let entries = idx
        .extension_by_receiver
        .get("Foo")
        .expect("Foo receiver should be retained");
    assert_eq!(
        entries.len(),
        1,
        "only the library extension entry should remain after reset"
    );
    assert_eq!(entries[0].file_uri, lib_uri);
}

/// Regression: Android flavored test source sets (`testDemo`, `testProd`,
/// `androidTestDemo`) and KMP target test sets (`commonTest`, `jvmTest`,
/// `iosTest`) must classify as `Test`, so test-only symbols don't leak into
/// main-code resolution (e.g. a `testDemo` `WindowInsets` extension shadowing
/// the real library factory and producing arg-count false positives).
#[test]
fn classify_source_set_handles_flavored_kmp_test_sets() {
    use crate::types::SourceSet;
    let classify = |path: &str| super::classify_source_set(path, &[]);
    assert_eq!(
        classify("file:///p/app/src/main/kotlin/A.kt"),
        SourceSet::Main
    );
    assert_eq!(
        classify("file:///p/app/src/test/kotlin/A.kt"),
        SourceSet::Test
    );
    assert_eq!(
        classify("file:///p/app/src/testDemo/kotlin/A.kt"),
        SourceSet::Test
    );
    assert_eq!(
        classify("file:///p/app/src/testProd/kotlin/A.kt"),
        SourceSet::Test
    );
    assert_eq!(
        classify("file:///p/app/src/androidTest/kotlin/A.kt"),
        SourceSet::Test
    );
    assert_eq!(
        classify("file:///p/app/src/androidTestDemo/kotlin/A.kt"),
        SourceSet::Test
    );
    assert_eq!(
        classify("file:///p/shared/src/commonTest/kotlin/A.kt"),
        SourceSet::Test
    );
    assert_eq!(
        classify("file:///p/shared/src/iosTest/kotlin/A.kt"),
        SourceSet::Test
    );
}

/// Tier 1 (`jar_bare_names`) names must be offered by bare-word completion
/// even before the owning JAR is materialized — otherwise completion
/// silently loses coverage for anything not yet promoted to Tier 2.
#[test]
fn rebuild_bare_name_cache_includes_tier1_only_jar_names() {
    let idx = Indexer::new();
    let jar_id = idx.jar_table.intern("/fake/lib.jar");
    idx.jar_bare_names
        .entry("LazyLibType".to_owned())
        .or_default()
        .push(jar_id);
    idx.bare_names_dirty.store(true, Ordering::Release);
    idx.rebuild_bare_name_cache();
    let cache = idx.bare_name_cache.read().unwrap();
    assert!(
        cache.contains(&"LazyLibType".to_owned()),
        "bare-word completion must offer a name that only exists in an \
         unmaterialized JAR's Tier-1 manifest, not just already-materialized names"
    );
}

/// Auto-import must offer a Tier-1-only candidate's real FQN even before its
/// JAR is materialized — this is the case that categorically cannot be
/// covered by import-scoped eager promotion (no `ImportEntry` exists yet for
/// a symbol nobody has imported).
#[test]
fn rebuild_importable_fqns_includes_tier1_only_candidates() {
    let idx = Indexer::new();
    let jar_id = idx.jar_table.intern("/fake/lib.jar");
    // Seed both maps exactly as build_jar_manifest (Task 6) would for a
    // symbol whose manifest entry carries a package: jar_bare_names always,
    // jar_qualified keyed by the real FQN.
    idx.jar_bare_names
        .entry("LazyLibType".to_owned())
        .or_default()
        .push(jar_id);
    idx.jar_qualified
        .insert("com.fake.lib.LazyLibType".to_owned(), jar_id);
    idx.bare_names_dirty.store(true, Ordering::Release);
    idx.rebuild_bare_name_cache(); // calls rebuild_importable_fqns internally
    let fqns = idx.importable_fqns.read().unwrap();
    assert!(
        fqns.get("LazyLibType")
            .is_some_and(|v| v.contains(&"com.fake.lib.LazyLibType".to_owned())),
        "auto-import must offer a Tier-1-only candidate's real FQN even \
         before its JAR is materialized — this is the case that categorically \
         cannot be covered by import-scoped eager promotion (no ImportEntry \
         exists yet for a symbol nobody has imported)"
    );
}

/// Regression: build-layout roots (`<root>/src/main/kotlin`) are auto-added to
/// `source_paths_raw`, but the workspace's own files under them must stay
/// `Main` — otherwise the JVM-sources gate sees no workspace sources and skips
/// the Gradle-cache JAR pipeline.
#[test]
fn workspace_files_under_layout_source_roots_are_not_library() {
    use crate::indexer::jar::workspace_has_jvm_sources;
    use crate::types::SourceSet;

    let root = std::env::temp_dir().join("kmp-lsp-layout-root-test");
    let layout_root = root.join("src/main/kotlin");
    let library_root = std::env::temp_dir().join("kmp-lsp-layout-root-test-lib");

    let idx = Indexer::new();
    idx.workspace_root.set(root.clone());
    *idx.source_paths_raw.write().unwrap() = vec![
        layout_root.to_string_lossy().into_owned(),
        library_root.to_string_lossy().into_owned(),
    ];

    let workspace_uri = Url::from_file_path(layout_root.join("demo/Example.kt")).unwrap();
    let library_uri = Url::from_file_path(library_root.join("demo/Lib.kt")).unwrap();
    idx.index_content(&workspace_uri, "package demo\nclass Example");
    idx.index_content(&library_uri, "package demo\nclass Lib");

    assert_eq!(
        idx.files.get(workspace_uri.as_str()).unwrap().source_set,
        SourceSet::Main
    );
    assert_eq!(
        idx.files.get(library_uri.as_str()).unwrap().source_set,
        SourceSet::Library,
        "source paths outside the workspace must stay Library"
    );
    assert!(workspace_has_jvm_sources(&idx));
}

/// Relative source paths resolve against the workspace root: one that stays
/// inside it is workspace code, one that is absolute and outside stays Library.
#[test]
fn outside_workspace_resolves_relative_paths_against_root() {
    let root = std::env::temp_dir().join("kmp-lsp-outside-workspace-test");
    let external = std::env::temp_dir().join("kmp-lsp-outside-workspace-external");
    let source_paths = vec![
        "src/main/kotlin".to_owned(),
        external.to_string_lossy().into_owned(),
    ];

    let library_paths = super::outside_workspace(&source_paths, &root);

    assert_eq!(library_paths, vec![external.to_string_lossy().into_owned()]);
}

/// Regression (#371): library files restored from the cache have `lines`
/// stripped; `lines_for` must read them from disk instead of returning an
/// empty vec (which made the cursor word lookup, and so find-references, fail).
#[test]
fn lines_for_falls_back_to_disk_when_indexed_lines_are_stripped() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("StoreClient.java");
    std::fs::write(
        &path,
        "interface StoreClient {\n    String fetchItem(long id);\n}\n",
    )
    .unwrap();
    let file_uri = Url::from_file_path(&path).unwrap();

    let idx = Indexer::new();
    let mut stripped = (*idx
        .index_content(&file_uri, "interface StoreClient {}")
        .unwrap())
    .clone();
    stripped.lines = Arc::new(Vec::new());
    idx.files.insert(file_uri.to_string(), Arc::new(stripped));

    let lines = idx.lines_for(&file_uri).unwrap();
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[1], "    String fetchItem(long id);");
}

/// Regression (#371): `enclosing_class_at` on a library file restored with
/// stripped `lines` must still find the class (it parses the file from disk).
#[test]
fn enclosing_class_at_works_when_indexed_lines_are_stripped() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("StoreClient.java");
    std::fs::write(
        &path,
        "package demo.api;\npublic interface StoreClient {\n    String fetchItem(long id);\n}\n",
    )
    .unwrap();
    let file_uri = Url::from_file_path(&path).unwrap();

    let idx = Indexer::new();
    let mut stripped = (*idx
        .index_content(&file_uri, "interface StoreClient {}")
        .unwrap())
    .clone();
    stripped.lines = Arc::new(Vec::new());
    idx.files.insert(file_uri.to_string(), Arc::new(stripped));

    assert_eq!(
        idx.enclosing_class_at(&file_uri, 2).as_deref(),
        Some("StoreClient")
    );
}

/// Documents the half-applied-file window: `apply_file_result` first removes a
/// file's old entries from `definitions`/`qualified`, then inserts the new ones,
/// with no lock spanning both steps. A reader running between the two sees a
/// symbol that exists in both the old and the new content as missing.
#[test]
#[ignore = "documents the half-applied window; fixed by IndexSnapshot"]
fn concurrent_reader_never_sees_a_symbol_present_in_both_versions_go_missing() {
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    const UPDATES: usize = 2_000;
    const READERS: usize = 4;

    let file_uri = uri("half_applied_window/Stable.kt");
    let indexer = Arc::new(Indexer::new());
    let version = |round: usize| {
        format!(
            "package com.example\n\nclass Stable\n\nclass Extra{}\n",
            round % 2
        )
    };
    indexer.index_content(&file_uri, &version(0));

    let writer_done = Arc::new(AtomicBool::new(false));
    let reads = Arc::new(AtomicUsize::new(0));
    let missing_definition = Arc::new(AtomicUsize::new(0));
    let missing_qualified = Arc::new(AtomicUsize::new(0));

    let readers: Vec<_> = (0..READERS)
        .map(|_| {
            let indexer = Arc::clone(&indexer);
            let writer_done = Arc::clone(&writer_done);
            let reads = Arc::clone(&reads);
            let missing_definition = Arc::clone(&missing_definition);
            let missing_qualified = Arc::clone(&missing_qualified);
            std::thread::spawn(move || {
                while !writer_done.load(Ordering::Acquire) {
                    let has_definition = indexer
                        .definitions
                        .get("Stable")
                        .is_some_and(|locations| !locations.is_empty());
                    let has_qualified = indexer.qualified.contains_key("com.example.Stable");
                    if !has_definition {
                        missing_definition.fetch_add(1, Ordering::Relaxed);
                    }
                    if !has_qualified {
                        missing_qualified.fetch_add(1, Ordering::Relaxed);
                    }
                    reads.fetch_add(1, Ordering::Relaxed);
                }
            })
        })
        .collect();

    for round in 1..=UPDATES {
        indexer.index_content(&file_uri, &version(round));
        // Between applies the index is whole: every miss below is mid-apply.
        assert!(indexer.qualified.contains_key("com.example.Stable"));
    }
    writer_done.store(true, Ordering::Release);
    for reader in readers {
        reader.join().unwrap();
    }

    let reads = reads.load(Ordering::Relaxed);
    let missing_definition = missing_definition.load(Ordering::Relaxed);
    let missing_qualified = missing_qualified.load(Ordering::Relaxed);
    assert!(
        missing_definition == 0 && missing_qualified == 0,
        "over {UPDATES} updates and {reads} reads, `Stable` was missing from \
         `definitions` {missing_definition} times and from `qualified` {missing_qualified} times"
    );
}
