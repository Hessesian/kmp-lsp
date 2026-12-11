//! Shared diagnostics coordinator: one source of truth for every diagnostics
//! surface (push `publishDiagnostics` on didOpen/didChange/republish, pull
//! `textDocument/diagnostic`, CLI `diagnose`).
//!
//! Previously each surface assembled its own list of per-feature calls, and
//! the lists drifted: the CLI never ran `unused-import` or `missing-package`,
//! and the pull request path did not exist at all, so pull-based clients
//! (oh-my-pi's "LSP diagnostics") always saw a clean bill. Every surface
//! below funnels through [`semantic_diagnostics`] / [`full_diagnostics`].

use std::sync::atomic::Ordering;

use tower_lsp::lsp_types::{Diagnostic, Url};

use crate::features::call_arg_diagnostics::call_arg_diagnostics;
use crate::features::code_actions::missing_package_diagnostic;
use crate::features::fill_when::when_diagnostics_with_doc;
use crate::features::missing_import_diagnostics::missing_import_diagnostics;
use crate::features::nullable_call_diagnostics::nullable_dot_call_diagnostics;
use crate::features::unused_import_diagnostics::unused_import_diagnostics;
use crate::indexer::live_tree::LiveDoc;
use crate::indexer::Indexer;
use crate::types::SyntaxError;

/// Convert indexed syntax errors to LSP diagnostics. Shared by the push
/// paths (workspace document/file-change handlers) and pull
/// ([`full_diagnostics`]) so every surface renders them identically.
pub(crate) fn syntax_diagnostics(errors: &[SyntaxError]) -> Vec<Diagnostic> {
    errors
        .iter()
        .map(|error| Diagnostic {
            range: error.range,
            severity: Some(tower_lsp::lsp_types::DiagnosticSeverity::ERROR),
            source: Some("kmp-lsp".into()),
            message: error.message.clone(),
            ..Default::default()
        })
        .collect()
}

/// Which semantic diagnostics to compute. The LSP surfaces run all of
/// them; the CLI `diagnose --only` filter maps its names onto these.
pub(crate) struct SemanticDiagnosticsOptions {
    pub(crate) call_arg: bool,
    pub(crate) nullable: bool,
    pub(crate) when: bool,
    pub(crate) missing_import: bool,
    pub(crate) unused_import: bool,
}

impl Default for SemanticDiagnosticsOptions {
    fn default() -> Self {
        Self {
            call_arg: true,
            nullable: true,
            when: true,
            missing_import: true,
            unused_import: true,
        }
    }
}

/// The CST/index diagnostics that share one parsed [`LiveDoc`].
///
/// `when` runs on the caller-provided document (not `indexer.live_doc`),
/// so pull requests for not-currently-open files still get `when` coverage.
pub(crate) fn semantic_diagnostics(indexer: &Indexer, uri: &Url, doc: &LiveDoc) -> Vec<Diagnostic> {
    semantic_diagnostics_filtered(indexer, uri, doc, &SemanticDiagnosticsOptions::default())
}

/// [`semantic_diagnostics`] restricted to the enabled categories.
pub(crate) fn semantic_diagnostics_filtered(
    indexer: &Indexer,
    uri: &Url,
    doc: &LiveDoc,
    options: &SemanticDiagnosticsOptions,
) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    if options.when {
        diagnostics.extend(when_diagnostics_with_doc(indexer, uri, doc));
    }
    if options.call_arg {
        diagnostics.extend(call_arg_diagnostics(indexer, uri, doc));
    }
    if options.nullable {
        diagnostics.extend(nullable_dot_call_diagnostics(indexer, uri, doc));
    }
    if options.missing_import {
        diagnostics.extend(missing_import_diagnostics(indexer, uri, doc));
    }
    if options.unused_import {
        diagnostics.extend(unused_import_diagnostics(doc));
    }
    diagnostics
}

/// Full diagnostics for one URI, as served by `textDocument/diagnostic`.
///
/// Ensures the file is indexed, then combines syntax errors from the index
/// with [`semantic_diagnostics`] over the current content plus the
/// missing-package hint. While the workspace scan is still in progress the
/// index is partial, so (mirroring the push path) only syntax + package
/// diagnostics are returned.
pub(crate) fn full_diagnostics(indexer: &Indexer, uri: &Url) -> Vec<Diagnostic> {
    indexer.ensure_indexed(uri);

    let mut diagnostics = indexer
        .file_data_for(uri.as_str())
        .map(|file_data| syntax_diagnostics(&file_data.syntax_errors))
        .unwrap_or_default();

    let indexing = indexer.indexing_in_progress.load(Ordering::Acquire);

    if !indexing {
        if let Some(doc) = indexer.live_doc_or_parse(uri) {
            diagnostics.extend(semantic_diagnostics(indexer, uri, &doc));
        }
    }

    let lines: Vec<String> = indexer
        .mem_lines_for(uri.as_str())
        .as_ref()
        .map(|lines| lines.as_ref().clone())
        .unwrap_or_default();
    if let Some(package_diagnostic) = missing_package_diagnostic(&lines, uri) {
        diagnostics.push(package_diagnostic);
    }

    diagnostics
}

#[cfg(test)]
#[path = "diagnostics_tests.rs"]
mod tests;
