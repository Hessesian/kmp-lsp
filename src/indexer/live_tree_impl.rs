use std::sync::Arc;
use tower_lsp::lsp_types::Url;

use super::live_tree::{lang_for_path, parse_live, LiveDoc};
use super::Indexer;

/// How many parsed unopened files `live_doc_or_parse` remembers.
const UNOPENED_PARSE_CAPACITY: usize = 32;

/// Soft cap on resident parse trees. Eviction prefers trees whose
/// document is no longer open; when more than this many documents are
/// open, residency grows with the open set (bounded by the editor, not
/// by session length) rather than evicting a live document's tree.
const MAX_OPEN_LIVE_TREES: usize = 64;

/// A tree parsed from one version of an indexed file: the version is its
/// source lines, which a `FileData` rebuild (source-set reclassification)
/// keeps and a re-index replaces.
pub(crate) struct UnopenedParse {
    uri: String,
    parsed_from: Arc<Vec<String>>,
    doc: Arc<LiveDoc>,
}

impl Indexer {
    /// The tree of `uri`'s indexed `lines`, parsed at most once per version
    /// for the most recently used files. A poisoned lock only loses the
    /// memo, never the answer.
    fn parse_unopened(&self, uri: &Url, lines: &Arc<Vec<String>>) -> Option<Arc<LiveDoc>> {
        let mut parses = self
            .unopened_parses
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let remembered_at = parses
            .iter()
            .position(|parse| Arc::ptr_eq(&parse.parsed_from, lines) && parse.uri == uri.as_str());
        if let Some(position) = remembered_at {
            let parse = parses.remove(position);
            let doc = Arc::clone(&parse.doc);
            parses.push(parse);
            return Some(doc);
        }
        let lang = lang_for_path(uri.path())?;
        let doc = Arc::new(parse_live(&lines.join("\n"), lang)?);
        parses.retain(|parse| parse.uri != uri.as_str());
        if parses.len() >= UNOPENED_PARSE_CAPACITY {
            parses.remove(0);
        }
        parses.push(UnopenedParse {
            uri: uri.to_string(),
            parsed_from: Arc::clone(lines),
            doc: Arc::clone(&doc),
        });
        Some(doc)
    }

    /// Parse `content` and store the resulting `LiveDoc` for `uri`.
    ///
    /// If the file extension is unsupported or parsing fails, any previously
    /// stored tree for `uri` is removed so consumers never read a stale doc.
    pub(crate) fn store_live_tree(&self, uri: &Url, content: &str) {
        let path = uri.path();
        match lang_for_path(path).and_then(|lang| parse_live(content, lang)) {
            Some(doc) => {
                self.insert_live_tree(uri, Arc::new(doc));
            }
            None => {
                self.live_trees.remove(uri.as_str());
            }
        }
        // The new content invalidates any memoized brace-repair candidates —
        // they're derived from the old bytes and would silently answer every
        // repair attempt against stale text otherwise.
        self.repair_candidates.remove(uri.as_str());
    }
    /// Store `doc` for `uri`, evicting another tree (with its repair
    /// candidates) while over [`MAX_OPEN_LIVE_TREES`]. Victims are
    /// preferred among entries whose document is no longer open (no
    /// `live_lines` record — closed-doc residue); the just-stored tree
    /// is never the victim, and when every resident tree belongs to an
    /// open document the cap yields (an open doc's tree is never evicted
    /// out from under `live_doc` callers).
    fn insert_live_tree(&self, uri: &Url, doc: Arc<LiveDoc>) {
        self.live_trees.insert(uri.to_string(), doc);
        while self.live_trees.len() > MAX_OPEN_LIVE_TREES {
            let victim_uri_string = self
                .live_trees
                .iter()
                .find(|entry| {
                    entry.key() != uri.as_str() && !self.live_lines.contains_key(entry.key())
                })
                .map(|entry| entry.key().clone());
            let Some(victim_uri_string) = victim_uri_string else {
                break;
            };
            let Ok(victim_uri) = Url::parse(&victim_uri_string) else {
                break;
            };
            self.remove_live_tree(&victim_uri);
        }
    }

    /// Return the `LiveDoc` for `uri`, or `None` if the file is not open.
    pub(crate) fn live_doc(&self, uri: &Url) -> Option<Arc<LiveDoc>> {
        self.live_trees.get(uri.as_str()).map(|r| Arc::clone(&*r))
    }

    /// Return the `LiveDoc` for `uri`, parsing on-demand if not already cached.
    ///
    /// Used by CST-based queries (e.g. `enclosing_class_at`) that are called
    /// before `textDocument/didOpen` has been fully processed — the actor
    /// receives `did_open` asynchronously so the live tree may not exist yet
    /// when a navigation request arrives.  Content is taken from `live_lines`
    /// (if present), the indexed file, or disk (cold-start fallback); the
    /// result is stored into `live_trees` **only when the file is currently open**
    /// (i.e. `live_lines` is present) so that `live_trees` does not accumulate
    /// parse trees for files that were never opened by the editor.
    pub(crate) fn live_doc_or_parse(&self, uri: &Url) -> Option<Arc<LiveDoc>> {
        if let Some(doc) = self.live_doc(uri) {
            return Some(doc);
        }

        let is_open = self.live_lines.contains_key(uri.as_str());
        if !is_open {
            let indexed_lines = self
                .files
                .get(uri.as_str())
                .map(|file| Arc::clone(&file.lines));
            if let Some(lines) = indexed_lines {
                return self.parse_unopened(uri, &lines);
            }
        }

        let content: String = if let Some(ll) = self.live_lines.get(uri.as_str()) {
            ll.join("\n")
        } else if let Ok(path) = uri.to_file_path() {
            std::fs::read_to_string(path).ok()?
        } else {
            return None;
        };

        let lang = lang_for_path(uri.path())?;
        let doc = parse_live(&content, lang)?;
        let doc = Arc::new(doc);
        if is_open {
            self.insert_live_tree(uri, Arc::clone(&doc));
        }
        Some(doc)
    }

    /// Remove the live parse tree for `uri` (called on `textDocument/didClose`).
    pub(crate) fn remove_live_tree(&self, uri: &Url) {
        self.live_trees.remove(uri.as_str());
        self.repair_candidates.remove(uri.as_str());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_trees_are_capped_and_newest_retained() {
        let indexer = Indexer::new();
        for index in 0..(MAX_OPEN_LIVE_TREES + 2) {
            let uri = Url::parse(&format!("file:///workspace/File{index}.kt")).unwrap();
            indexer.store_live_tree(&uri, "class Example {}");
        }
        assert!(
            indexer.live_trees.len() <= MAX_OPEN_LIVE_TREES,
            "resident live trees must stay capped; got {}",
            indexer.live_trees.len()
        );
        let newest_uri = Url::parse(&format!(
            "file:///workspace/File{}.kt",
            MAX_OPEN_LIVE_TREES + 1
        ))
        .unwrap();
        assert!(
            indexer.live_doc(&newest_uri).is_some(),
            "the just-stored tree must never be the eviction victim"
        );
    }
}
