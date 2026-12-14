use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;

use tower_lsp::lsp_types::Url;
use tower_lsp::Client;

use crate::backend::helpers::syntax_diagnostics;
use crate::features::call_arg_diagnostics::call_arg_diagnostics;
use crate::features::code_actions::missing_package_diagnostic;
use crate::features::fill_when::when_diagnostics;
use crate::features::missing_import_diagnostics::missing_import_diagnostics;
use crate::features::nullable_call_diagnostics::nullable_dot_call_diagnostics;
use crate::features::unused_import_diagnostics::unused_import_diagnostics;
use crate::indexer::live_tree::{lang_for_path, parse_live};
use crate::indexer::{Indexer, ProgressReporter};

use super::file_change_handler::FileChangeHandler;
use super::scan_handler::ScanHandler;

const STRONG_BUILD_MARKERS: [&str; 6] = [
    "build.gradle",
    "settings.gradle",
    "build.gradle.kts",
    "Cargo.toml",
    "pom.xml",
    "settings.gradle.kts",
];
const WEAK_BUILD_MARKERS: [&str; 1] = ["Package.swift"];

/// Throttle counters for the `spawn_blocking`/`tokio::spawn` join-panic
/// warnings below — see [`crate::util::throttled_warn`]. Each names a
/// distinct background task, so a panic in one doesn't spend the budget of
/// an unrelated one.
static FILE_SAVED_REINDEX_JOIN_FAILURES: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
static STORE_LIVE_TREE_JOIN_FAILURES: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
static OPEN_DOC_INDEX_JOIN_FAILURES: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
static OPEN_DOC_SEMANTIC_DIAGS_JOIN_FAILURES: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
static REPUBLISH_PROMOTION_JOIN_FAILURES: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
static REPUBLISH_SEMANTIC_DIAGS_JOIN_FAILURES: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
static OUTSIDE_ROOT_INDEX_JOIN_FAILURES: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
static LIVE_TREES_URI_PARSE_FAILURES: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

pub(crate) struct DocumentHandler {
    indexer: Arc<Indexer>,
    client: Option<Client>,
}

impl DocumentHandler {
    pub(crate) fn new(indexer: Arc<Indexer>, client: Option<Client>) -> Self {
        Self { indexer, client }
    }

    pub(crate) async fn handle_file_opened<R: ProgressReporter + 'static>(
        &self,
        scan_handler: &ScanHandler<R>,
        uri: Url,
        _language_id: String,
        content: String,
    ) {
        let opened_file_path = uri.to_file_path().ok();
        let workspace_pinned = self.indexer.workspace_pinned.load(Ordering::Relaxed);

        // A library source we extracted from a jar for go-to-definition: its symbols
        // are already indexed under the original `jar:` URI, so store live state for
        // in-file hover/completion but do NOT re-index it (would duplicate every
        // library definition).
        if crate::jar_extract::is_extracted_jar_source(&uri) {
            self.store_live_document_state(&uri, &content).await;
            return;
        }

        if let Some(workspace_root) =
            self.detect_workspace_root_switch(workspace_pinned, opened_file_path.as_deref())
        {
            scan_handler
                .switch_workspace_root_for_opened_document(workspace_root, opened_file_path.clone())
                .await;
        }

        if self.is_outside_pinned_workspace_root(workspace_pinned, opened_file_path.as_deref()) {
            log::info!(
                "Outside-root file — indexing content only: {}",
                opened_file_path
                    .as_deref()
                    .map(|path| path.display().to_string())
                    .unwrap_or_default()
            );
            self.store_live_document_state(&uri, &content).await;
            self.spawn_outside_root_document_indexing(uri, content);
            return;
        }

        self.store_live_document_state(&uri, &content).await;
        self.spawn_open_document_indexing(uri, content);
    }

    pub(crate) async fn handle_file_saved(&self, uri: Url) {
        let indexer = Arc::clone(&self.indexer);
        let semaphore = indexer.parse_sem();
        tokio::task::spawn(async move {
            let Ok(path) = uri.to_file_path() else {
                return;
            };
            let Ok(content) = tokio::fs::read_to_string(&path).await else {
                return;
            };
            let Ok(permit) = semaphore.acquire_owned().await else {
                return;
            };
            let display_path = path.display().to_string();
            let join_result = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                indexer.index_content(&uri, &content);
            })
            .await;
            if let Err(ref e) = join_result {
                crate::util::throttled_warn(&FILE_SAVED_REINDEX_JOIN_FAILURES, 5, || {
                    crate::util::join_failure_message(
                        &format!("re-indexing {display_path} after didSave"),
                        e,
                    )
                });
            }
        });
    }

    pub(crate) async fn handle_file_closed(
        &self,
        file_change_handler: &mut FileChangeHandler,
        uri: Url,
    ) {
        file_change_handler.cancel_pending_reindex(&uri);
        self.indexer.remove_live_tree(&uri);
        self.indexer.remove_live_lines(&uri);
        self.indexer.completion_cache.remove(uri.as_str());
        if let Some(client) = &self.client {
            client.publish_diagnostics(uri, Vec::new(), None).await;
        }
    }

    pub(crate) async fn handle_file_deleted(&self, uri: Url) {
        self.indexer.remove_stale_for_uri(uri.as_str());
        self.indexer.remove_indexed_file(&uri);
        self.indexer.remove_live_tree(&uri);
        self.indexer.remove_content_hash(&uri);
        self.indexer.completion_cache.remove(uri.as_str());
        self.indexer.remove_live_lines(&uri);
        if let Some(client) = &self.client {
            client.publish_diagnostics(uri, Vec::new(), None).await;
        }
    }

    async fn store_live_document_state(&self, uri: &Url, content: &str) {
        self.indexer.set_live_lines(uri, content);

        let indexer = Arc::clone(&self.indexer);
        let uri_for_log = uri.clone();
        let uri = uri.clone();
        let content = content.to_owned();
        let join_result =
            tokio::task::spawn_blocking(move || indexer.store_live_tree(&uri, &content)).await;
        if let Err(ref e) = join_result {
            crate::util::throttled_warn(&STORE_LIVE_TREE_JOIN_FAILURES, 5, || {
                crate::util::join_failure_message(
                    &format!("parsing the live tree for {}", uri_for_log.path()),
                    e,
                )
            });
        }
    }

    fn spawn_open_document_indexing(&self, uri: Url, content: String) {
        let indexer = Arc::clone(&self.indexer);
        let diag_indexer = Arc::clone(&self.indexer);
        let client = self.client.clone();
        let semaphore = indexer.parse_sem();
        tokio::task::spawn(async move {
            let diagnostics_uri = uri.clone();
            let Ok(permit) = semaphore.acquire_owned().await else {
                return;
            };
            // Return `content` from the closure so the second spawn_blocking
            // can reuse it without an upfront full-file clone.
            //
            // The parse permit covers ONLY `index_content`: import promotion
            // is sidecar IPC, not parsing, and since the promotion became
            // uncapped a cold import list can take seconds — holding a
            // `parse_sem` permit (a single permit on 2-core machines) across
            // it stalled every other parse task in the process.
            let parse_result = tokio::task::spawn_blocking({
                let indexer = Arc::clone(&indexer);
                let uri = uri.clone();
                move || {
                    let _permit = permit;
                    let data = indexer.index_content(&uri, &content);
                    (data, content)
                }
            })
            .await;
            // Eagerly promote the file's own imports before the diagnostics
            // pass below runs, so call-arg/nullable diagnostics against a
            // freshly-opened file's own imported library types see real
            // signatures on first publish rather than degrading to Task 7's
            // suppression path for the common case.
            let result = match parse_result {
                Ok(parsed) => {
                    tokio::task::spawn_blocking(move || {
                        promote_file_imports(&indexer, &uri);
                        Arc::clone(&indexer).prewarm_completion_cache(&uri);
                        parsed
                    })
                    .await
                }
                Err(join_error) => Err(join_error),
            };
            if let Err(ref e) = result {
                crate::util::throttled_warn(&OPEN_DOC_INDEX_JOIN_FAILURES, 5, || {
                    crate::util::join_failure_message(
                        &format!(
                            "indexing freshly-opened document {}",
                            diagnostics_uri.path()
                        ),
                        e,
                    )
                });
            }

            let (index_result, diagnostics_text) = match result {
                Ok((data, text)) => (Ok(data), text),
                Err(_) => (Err(()), String::new()),
            };
            let mut diagnostics = match index_result {
                Ok(Some(indexed_file_data)) => syntax_diagnostics(&indexed_file_data.syntax_errors),
                Ok(None) => diag_indexer
                    .files
                    .get(diagnostics_uri.as_str())
                    .map(|file_data| syntax_diagnostics(&file_data.syntax_errors))
                    .unwrap_or_default(),
                Err(()) => Vec::new(),
            };

            // Move all CPU-bound diagnostic work into spawn_blocking so the async
            // runtime thread is not stalled — when_diagnostics over large nested
            // sealed-class when expressions can take O(100 ms) or more.
            let indexing_in_progress = diag_indexer.indexing_in_progress.load(Ordering::Acquire);
            let semantic_diags = tokio::task::spawn_blocking({
                let indexer = Arc::clone(&diag_indexer);
                let uri = diagnostics_uri.clone();
                move || {
                    // Parse the live tree here — tree-sitter is CPU work.
                    let live_doc = lang_for_path(uri.path())
                        .and_then(|lang| parse_live(&diagnostics_text, lang));
                    let mut d = Vec::new();
                    // Skip semantic diagnostics while the workspace scan is still in
                    // progress — the index is partial and would produce false positives
                    // (e.g. sealed subtypes not yet indexed).  `on_became_ready` in the
                    // actor will call `republish_open_file_diagnostics` once the scan
                    // completes to fill in the diagnostics for all open files.
                    if !indexing_in_progress {
                        d.extend(when_diagnostics(&indexer, &uri));
                        if let Some(ref doc) = live_doc {
                            d.extend(call_arg_diagnostics(&indexer, &uri, doc));
                            d.extend(nullable_dot_call_diagnostics(&indexer, &uri, doc));
                            d.extend(missing_import_diagnostics(&indexer, &uri, doc));
                            d.extend(unused_import_diagnostics(doc));
                        }
                    }
                    let lines = indexer.mem_lines_for(uri.as_str());
                    let lines: Vec<String> = lines
                        .as_ref()
                        .map(|l| l.as_ref().clone())
                        .unwrap_or_default();
                    if let Some(pkg_diag) = missing_package_diagnostic(&lines, &uri) {
                        d.push(pkg_diag);
                    }
                    d
                }
            })
            .await;
            if let Err(ref e) = semantic_diags {
                crate::util::throttled_warn(&OPEN_DOC_SEMANTIC_DIAGS_JOIN_FAILURES, 5, || {
                    crate::util::join_failure_message(
                        &format!(
                            "computing semantic diagnostics for freshly-opened {}",
                            diagnostics_uri.path()
                        ),
                        e,
                    )
                });
            }
            diagnostics.extend(semantic_diags.unwrap_or_default());

            if let Some(client) = client {
                client
                    .publish_diagnostics(diagnostics_uri, diagnostics, None)
                    .await;
            }
        });
    }

    /// Re-publish diagnostics for every currently-open file.
    ///
    /// Called by the actor's `on_became_ready` after the workspace scan
    /// completes so that files opened during the scan get their semantic
    /// diagnostics (which were suppressed while the index was partial).
    pub(crate) fn republish_open_file_diagnostics(&self) {
        let open_uris: Vec<Url> = self
            .indexer
            .live_trees
            .iter()
            .filter_map(|entry| match Url::parse(entry.key()) {
                Ok(uri) => Some(uri),
                Err(e) => {
                    // `live_trees` keys are always `Url::to_string()` of a URI this
                    // process itself inserted (see `live_tree_impl.rs`) — this should
                    // never fail to round-trip. A hit here means the key was
                    // corrupted, and that open file silently drops out of this
                    // republish pass (its diagnostics stay stale/suppressed).
                    crate::util::throttled_warn(&LIVE_TREES_URI_PARSE_FAILURES, 5, || {
                        format!(
                            "republish_open_file_diagnostics: live_trees key {:?} failed to \
                             parse as a URI ({e}) — skipping; this file's diagnostics will not \
                             be republished",
                            entry.key()
                        )
                    });
                    None
                }
            })
            .collect();

        // Re-attempt import promotion for EVERY open file, SEQUENTIALLY in
        // one blocking task, before any per-file diagnostics run. This
        // republish fires when the jar scan completes, and any file opened
        // BEFORE that ran its didOpen promotion against an empty Tier-1
        // manifest (no candidates, silent no-op) — on a cold start that is
        // every initially open file, and nothing else ever retries.
        // Sequential on purpose: per-file CONCURRENT promotions raced on the
        // immediate-or-nothing sidecar `try_lock`, and a contended candidate
        // is skipped with no memo and no retry — an arbitrary subset of a
        // file's imports silently never materialized (review finding H1).
        // Idempotent and cheap when already promoted (`materialized` /
        // `materialization_failed` memoize per JAR).
        let handler_indexer = Arc::clone(&self.indexer);
        let handler_client = self.client.clone();
        tokio::task::spawn(async move {
            let promotion_indexer = Arc::clone(&handler_indexer);
            let promotion_uris = open_uris.clone();
            let promotion_uri_count = promotion_uris.len();
            let join_result = tokio::task::spawn_blocking(move || {
                for uri in &promotion_uris {
                    promote_file_imports(&promotion_indexer, uri);
                }
            })
            .await;
            if let Err(ref e) = join_result {
                crate::util::throttled_warn(&REPUBLISH_PROMOTION_JOIN_FAILURES, 5, || {
                    crate::util::join_failure_message(
                        &format!(
                            "re-promoting imports for {promotion_uri_count} open file(s) after \
                             the JAR scan completed"
                        ),
                        e,
                    )
                });
            }

            for uri in open_uris {
                let indexer = Arc::clone(&handler_indexer);
                let client = handler_client.clone();
                tokio::task::spawn(async move {
                    let syntax_diags = indexer
                        .files
                        .get(uri.as_str())
                        .map(|f| syntax_diagnostics(&f.syntax_errors))
                        .unwrap_or_default();
                    let semantic_diags = tokio::task::spawn_blocking({
                        let indexer = Arc::clone(&indexer);
                        let uri = uri.clone();
                        move || {
                            let mut d = Vec::new();
                            d.extend(when_diagnostics(&indexer, &uri));
                            if let Some(doc) = indexer.live_doc(&uri) {
                                d.extend(call_arg_diagnostics(&indexer, &uri, &doc));
                                d.extend(nullable_dot_call_diagnostics(&indexer, &uri, &doc));
                                d.extend(missing_import_diagnostics(&indexer, &uri, &doc));
                                d.extend(unused_import_diagnostics(&doc));
                            }
                            let lines = indexer.mem_lines_for(uri.as_str());
                            let lines: Vec<String> = lines
                                .as_ref()
                                .map(|l| l.as_ref().clone())
                                .unwrap_or_default();
                            if let Some(pkg_diag) = missing_package_diagnostic(&lines, &uri) {
                                d.push(pkg_diag);
                            }
                            d
                        }
                    })
                    .await;
                    if let Err(ref e) = semantic_diags {
                        crate::util::throttled_warn(
                            &REPUBLISH_SEMANTIC_DIAGS_JOIN_FAILURES,
                            5,
                            || {
                                crate::util::join_failure_message(
                                    &format!(
                                        "computing republished semantic diagnostics for {}",
                                        uri.path()
                                    ),
                                    e,
                                )
                            },
                        );
                    }
                    let mut diagnostics = syntax_diags;
                    diagnostics.extend(semantic_diags.unwrap_or_default());
                    if let Some(client) = client {
                        client.publish_diagnostics(uri, diagnostics, None).await;
                    }
                });
            }
        });
    }

    fn spawn_outside_root_document_indexing(&self, uri: Url, content: String) {
        let indexer = Arc::clone(&self.indexer);
        let semaphore = indexer.parse_sem();
        tokio::task::spawn(async move {
            if let Ok(permit) = semaphore.acquire_owned().await {
                let display_path = uri.path().to_owned();
                let join_result = tokio::task::spawn_blocking(move || {
                    let _permit = permit;
                    indexer.index_content(&uri, &content);
                })
                .await;
                if let Err(ref e) = join_result {
                    crate::util::throttled_warn(&OUTSIDE_ROOT_INDEX_JOIN_FAILURES, 5, || {
                        crate::util::join_failure_message(
                            &format!("indexing outside-root document {display_path}"),
                            e,
                        )
                    });
                }
            }
        });
    }

    fn detect_workspace_root_switch(
        &self,
        workspace_pinned: bool,
        opened_file_path: Option<&Path>,
    ) -> Option<PathBuf> {
        if workspace_pinned {
            return None;
        }

        let opened_file_path = opened_file_path?;
        let candidate_workspace_root = Self::auto_detect_workspace_root(opened_file_path)?;
        self.should_switch_workspace_root(opened_file_path, &candidate_workspace_root)
            .then_some(candidate_workspace_root)
    }

    fn auto_detect_workspace_root(opened_file_path: &Path) -> Option<PathBuf> {
        let mut current_directory = opened_file_path.parent().map(Path::to_path_buf);
        let mut nearest_strong_marker_root: Option<PathBuf> = None;
        let mut git_root: Option<PathBuf> = None;
        let mut nearest_weak_marker_root: Option<PathBuf> = None;

        while let Some(directory) = current_directory {
            if nearest_strong_marker_root.is_none()
                && has_any_marker(&directory, &STRONG_BUILD_MARKERS)
            {
                nearest_strong_marker_root = Some(directory.clone());
            }
            if directory.join(".git").exists() {
                git_root = Some(directory.clone());
                break;
            }
            if nearest_weak_marker_root.is_none() && has_any_marker(&directory, &WEAK_BUILD_MARKERS)
            {
                nearest_weak_marker_root = Some(directory.clone());
            }
            current_directory = directory.parent().map(Path::to_path_buf);
        }

        nearest_strong_marker_root
            .or(git_root)
            .or(nearest_weak_marker_root)
            .or_else(|| opened_file_path.parent().map(Path::to_path_buf))
    }

    fn should_switch_workspace_root(
        &self,
        opened_file_path: &Path,
        candidate_workspace_root: &Path,
    ) -> bool {
        let candidate_workspace_root = Self::canonicalize_or_clone(candidate_workspace_root);
        match self.current_root() {
            None => true,
            Some(current_workspace_root) => {
                let current_workspace_root = Self::canonicalize_or_clone(&current_workspace_root);
                let opened_file_path = Self::canonicalize_or_clone(opened_file_path);
                !opened_file_path.starts_with(&current_workspace_root)
                    && candidate_workspace_root != current_workspace_root
            }
        }
    }

    fn is_outside_pinned_workspace_root(
        &self,
        workspace_pinned: bool,
        opened_file_path: Option<&Path>,
    ) -> bool {
        if !workspace_pinned {
            return false;
        }

        match (opened_file_path, self.current_root()) {
            (Some(opened_file_path), Some(current_workspace_root)) => {
                let opened_file_path = Self::canonicalize_or_clone(opened_file_path);
                let current_workspace_root =
                    Self::canonicalize_or_clone(current_workspace_root.as_path());
                !opened_file_path.starts_with(&current_workspace_root)
            }
            _ => false,
        }
    }

    fn current_root(&self) -> Option<PathBuf> {
        self.indexer.workspace_root.get()
    }

    fn canonicalize_or_clone(path: &Path) -> PathBuf {
        std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
    }
}

fn has_any_marker(directory: &Path, markers: &[&str]) -> bool {
    markers.iter().any(|marker| directory.join(marker).exists())
}

/// Eagerly promote every JAR a file's own imports reference, before that
/// file's first diagnostics pass runs. Without this, call-arg/nullable
/// diagnostics on the file's own imported library types would fall back to
/// the Tier-1-suppression path (Task 7) on every fresh open — correct, but
/// unnecessarily degraded for the common case (design §Import-scoped eager
/// promotion: "briefly incomplete, then correct" is the intended gap, not
/// "always degraded by default").
///
/// Reads `FileData::imports` (already populated by `index_content`, which
/// must have been called for `uri` before this runs) and attempts promotion
/// once per non-star import's local name.
/// Star imports are skipped: the design defers package-keyed Tier-1 lookups
/// to v2 (`ImportEntry::local_name` is `"*"` for a star import, which is not
/// a usable `jar_bare_names` key).
///
/// NOT budget-capped, deliberately. This function is the designated safety
/// net the zero-IPC inference sites lean on ("uncached JARs are covered by
/// file-open import promotion") — a cap of 5 across a whole import list
/// silently broke that contract for every cold import past the fifth, and a
/// real Compose file imports dozens of names: with a partially wiped disk
/// cache, an explicitly imported `padding` never materialized and
/// chained-call completion (`Modifier.padding().padd…`) returned nothing,
/// with no later request able to repair it (chain inference is zero-IPC and
/// completion's own promotion is keyed on other names). It runs inside
/// `spawn_blocking` on didOpen — a notification, not a user-facing request —
/// so per-import blocking IPC costs background time, not request latency,
/// and the per-JAR sidecar lock scoping lets interactive promotions
/// interleave between imports.
pub(crate) fn promote_file_imports(indexer: &Indexer, uri: &Url) {
    let imports: Vec<crate::types::ImportEntry> = match indexer.files.get(uri.as_str()) {
        Some(file_data) => file_data
            .imports
            .iter()
            .filter(|import| !import.is_star)
            .cloned()
            .collect(),
        None => return,
    };
    for import in &imports {
        crate::indexer::jar::ensure_jar_materialized(indexer, &import.local_name);
    }
}

#[cfg(test)]
#[path = "document_handler_tests.rs"]
mod tests;
