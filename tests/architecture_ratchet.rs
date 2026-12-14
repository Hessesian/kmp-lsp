//! Architecture ratchet: feature code asks the resolution catalogue; it does
//! not reach into resolver internals or raw index maps.
//!
//! Each entry lists the files that reached past the catalogue when the
//! ratchet was introduced, and how many times. A count only goes down: remove
//! a bypass and lower its number (or drop the file) in the same change. Never
//! raise one or add a file — ask `CstQuery` (`src/indexer/infer/mod.rs`) or
//! the `Resolver` trait (`src/resolver/api.rs`) instead, and extend them when
//! they cannot answer.
//!
//! The scan is literal text, so a reach spelled through a re-export or split
//! across lines escapes it, and a removal can hide an addition inside the
//! same file. Once `resolver::infer::` reaches zero, make that module private
//! and let the compiler hold the line instead.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const FEATURE_ROOTS: &[&str] = &["src/features", "src/semantic_tokens", "src/inlay_hints.rs"];

/// Literal text feature code should not contain, and the files that still do.
struct Bypass {
    pattern: &'static str,
    /// `(file, occurrences)` for every file allowed to contain `pattern`.
    allowed: &'static [(&'static str, usize)],
}

const BYPASSES: &[Bypass] = &[
    Bypass {
        pattern: "resolver::infer::",
        allowed: &[
            ("src/features/fill_when.rs", 2),
            ("src/features/hover.rs", 1),
            ("src/features/nullable_call_diagnostics.rs", 1),
            ("src/semantic_tokens/resolve.rs", 1),
        ],
    },
    Bypass {
        pattern: "resolver::infer_lines::",
        allowed: &[],
    },
    Bypass {
        pattern: "infer_variable_type",
        allowed: &[("src/features/hover.rs", 1)],
    },
    Bypass {
        pattern: "infer_type_in_lines",
        allowed: &[],
    },
    Bypass {
        pattern: ".definitions.",
        allowed: &[],
    },
    Bypass {
        pattern: ".jar_definitions.",
        allowed: &[],
    },
    Bypass {
        pattern: ".files.",
        allowed: &[
            ("src/features/references.rs", 1),
            ("src/features/references_verify.rs", 1),
        ],
    },
    Bypass {
        pattern: ".jar_files.",
        allowed: &[
            ("src/features/hover.rs", 1),
            ("src/features/references.rs", 1),
        ],
    },
    Bypass {
        pattern: ".live_lines",
        allowed: &[
            ("src/features/completion.rs", 1),
            ("src/features/references_verify.rs", 1),
        ],
    },
    Bypass {
        pattern: ".extension_by_receiver",
        allowed: &[("src/features/nullable_call_diagnostics.rs", 1)],
    },
];

/// Type-string surgery, counted over all production source: a type is a
/// `ResolvedType` (`src/kotlin_type.rs`), so ask it instead of reading its
/// text. `kotlin_type.rs` (the one parser) and `str_ext.rs` are not counted.
const LITERAL_PATTERNS: &[Bypass] = &[
    Bypass {
        pattern: "trim_matches('?')",
        allowed: &[("src/detail_text.rs", 1)],
    },
    Bypass {
        pattern: "trim_end_matches('?')",
        allowed: &[("src/rg.rs", 2)],
    },
    Bypass {
        pattern: "strip_suffix('?')",
        allowed: &[],
    },
    Bypass {
        pattern: "ends_with('?')",
        allowed: &[
            ("src/indexer/infer/chain.rs", 1),
            ("src/indexer/lookup.rs", 1),
        ],
    },
    Bypass {
        pattern: "push('?')",
        allowed: &[],
    },
    Bypass {
        pattern: "}?\"",
        allowed: &[("src/parser.rs", 1), ("src/resolver/infer_lines.rs", 1)],
    },
    Bypass {
        pattern: "split('<')",
        allowed: &[
            ("src/features/hover.rs", 1),
            ("src/indexer/infer/type_subst.rs", 1),
            ("src/indexer/jar.rs", 1),
            ("src/parser.rs", 1),
            ("src/resolver/infer.rs", 2),
        ],
    },
    Bypass {
        pattern: "find('<')",
        allowed: &[
            ("src/detail_text.rs", 1),
            ("src/indexer/html_md.rs", 1),
            ("src/indexer/infer/chain.rs", 1),
            ("src/indexer/infer/type_subst.rs", 1),
            ("src/node_ext.rs", 1),
            ("src/parser.rs", 1),
            ("src/rg.rs", 1),
        ],
    },
    Bypass {
        pattern: "rfind('>')",
        allowed: &[
            ("src/detail_text.rs", 1),
            ("src/indexer/infer/type_subst.rs", 1),
        ],
    },
    Bypass {
        pattern: "type_args_inner(",
        allowed: &[("src/indexer/infer/type_subst.rs", 7)],
    },
    Bypass {
        pattern: "split_top_level_commas(",
        allowed: &[
            ("src/indexer/infer/chain.rs", 1),
            ("src/indexer/infer/type_subst.rs", 6),
        ],
    },
    Bypass {
        pattern: "apply_type_subst(",
        allowed: &[
            ("src/features/hover.rs", 1),
            ("src/indexer/infer/chain.rs", 4),
            ("src/indexer/infer/cst_lambda.rs", 1),
            ("src/indexer/infer/expr_type.rs", 1),
            ("src/indexer/infer/type_subst.rs", 2),
            ("src/indexer/lookup.rs", 1),
            ("src/indexer/resolution.rs", 2),
            ("src/inlay_hints.rs", 1),
            ("src/resolver/infer.rs", 1),
        ],
    },
    Bypass {
        pattern: "is_generic_param(",
        allowed: &[
            ("src/indexer/infer/chain.rs", 4),
            ("src/indexer/infer/cst_lambda.rs", 4),
            ("src/indexer/infer/it_this.rs", 1),
            ("src/indexer/infer/type_subst.rs", 2),
        ],
    },
    Bypass {
        pattern: "build_ext_fn_type_subst(",
        allowed: &[
            ("src/indexer/infer/chain.rs", 1),
            ("src/indexer/infer/cst_lambda.rs", 2),
            ("src/indexer/infer/expr_type.rs", 1),
            ("src/indexer/infer/type_subst.rs", 2),
        ],
    },
    Bypass {
        pattern: "build_type_arg_subst(",
        allowed: &[
            ("src/indexer/infer/chain.rs", 1),
            ("src/indexer/infer/type_subst.rs", 2),
            ("src/resolver/infer.rs", 1),
        ],
    },
    Bypass {
        pattern: "same_type_in_scopes(",
        allowed: &[
            ("src/indexer/infer/cst_lambda.rs", 2),
            ("src/indexer/infer/deps.rs", 1),
            ("src/indexer/infer/expr_type.rs", 2),
            ("src/resolver/infer_deps.rs", 1),
        ],
    },
    Bypass {
        pattern: "names_type_in_scope(",
        allowed: &[
            ("src/indexer/infer/cst_lambda.rs", 1),
            ("src/indexer/infer/deps.rs", 1),
            ("src/indexer/infer/expr_type.rs", 2),
            ("src/resolver/infer_deps.rs", 1),
        ],
    },
    Bypass {
        pattern: "\"->\"",
        allowed: &[
            ("src/indexer/infer/it_this.rs", 1),
            ("src/indexer/infer/lambda.rs", 1),
            ("src/indexer/scope.rs", 1),
            ("src/resolver/infer_lines.rs", 1),
            ("src/stdlib.rs", 1),
        ],
    },
    Bypass {
        pattern: "starts_with('(')",
        allowed: &[
            ("src/indexer/infer/lambda.rs", 2),
            ("src/resolver/infer_lines.rs", 2),
        ],
    },
    Bypass {
        pattern: "strip_prefix(\"suspend",
        allowed: &[("src/indexer/infer/lambda.rs", 1)],
    },
    Bypass {
        pattern: "starts_with('?')",
        allowed: &[
            ("src/detail_text.rs", 1),
            ("src/resolver/infer_lines.rs", 1),
        ],
    },
    Bypass {
        pattern: "'?' =>",
        allowed: &[],
    },
];

const LITERAL_EXCLUDED: &[&str] = &["src/kotlin_type.rs", "src/str_ext.rs"];

struct SourceFile {
    /// Path from the crate root, `/`-separated on every platform.
    relative_path: String,
    text: String,
}

fn is_production_source(path: &Path) -> bool {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    file_name.ends_with(".rs") && !file_name.ends_with("tests.rs")
}

fn relative_path(crate_root: &Path, path: &Path) -> String {
    let relative = path
        .strip_prefix(crate_root)
        .expect("path is under the crate root");
    let segments: Vec<_> = relative
        .components()
        .map(|component| component.as_os_str().to_string_lossy())
        .collect();
    segments.join("/")
}

fn sources_under(roots: &[&str]) -> Vec<SourceFile> {
    let crate_root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut pending: Vec<PathBuf> = Vec::new();
    for root in roots {
        let root_path = crate_root.join(root);
        assert!(
            root_path.exists(),
            "scanned root `{root}` no longer exists — update the ratchet so it stays scanned"
        );
        pending.push(root_path);
    }
    let mut sources = Vec::new();
    while let Some(path) = pending.pop() {
        if path.is_dir() {
            let entries = std::fs::read_dir(&path).expect("feature directory is readable");
            pending.extend(entries.map(|entry| entry.expect("directory entry").path()));
        } else if is_production_source(&path) {
            let text = std::fs::read_to_string(&path).expect("feature source is readable");
            sources.push(SourceFile {
                relative_path: relative_path(crate_root, &path),
                text,
            });
        }
    }
    sources
}

/// The 1-based lines of `source` containing `pattern`, once per occurrence,
/// outside `//` comment lines.
fn lines_containing(source: &SourceFile, pattern: &str) -> Vec<usize> {
    let mut lines = Vec::new();
    for (line_index, line) in source.text.lines().enumerate() {
        if line.trim_start().starts_with("//") {
            continue;
        }
        lines.extend(std::iter::repeat_n(
            line_index + 1,
            line.matches(pattern).count(),
        ));
    }
    lines
}

/// One message per file whose occurrences of `bypass.pattern` differ from
/// its allowed count.
fn drift_of(bypass: &Bypass, sources: &[SourceFile]) -> Vec<String> {
    let mut allowed: BTreeMap<&str, usize> = bypass.allowed.iter().copied().collect();
    let mut drift = Vec::new();
    for source in sources {
        let lines = lines_containing(source, bypass.pattern);
        let baseline = allowed.remove(source.relative_path.as_str()).unwrap_or(0);
        if lines.len() != baseline {
            drift.push(format!(
                "`{}` in {}: baseline {baseline}, found {} (lines {lines:?})",
                bypass.pattern,
                source.relative_path,
                lines.len()
            ));
        }
    }
    for (file, baseline) in allowed {
        drift.push(format!(
            "`{}` in {file}: baseline {baseline}, but the file was not scanned",
            bypass.pattern
        ));
    }
    drift
}

#[test]
fn feature_code_gains_no_new_resolver_bypasses() {
    let sources = sources_under(FEATURE_ROOTS);
    let drift: Vec<String> = BYPASSES
        .iter()
        .flat_map(|bypass| drift_of(bypass, &sources))
        .collect();
    assert!(
        drift.is_empty(),
        "feature code drifted from the bypass baselines in tests/architecture_ratchet.rs.\n\
         More than baseline: ask `CstQuery` or the `Resolver` trait instead of reaching in.\n\
         Fewer than baseline: lower the baseline to the new count.\n\n{}",
        drift.join("\n")
    );
}

#[test]
fn production_code_gains_no_new_type_string_surgery() {
    let mut sources = sources_under(&["src"]);
    sources.retain(|source| !LITERAL_EXCLUDED.contains(&source.relative_path.as_str()));
    let drift: Vec<String> = LITERAL_PATTERNS
        .iter()
        .flat_map(|bypass| drift_of(bypass, &sources))
        .collect();
    assert!(
        drift.is_empty(),
        "type-string literals drifted from the baselines in tests/architecture_ratchet.rs.\n\
         More than baseline: use `ResolvedType` instead of reading the type's text.\n\
         Fewer than baseline: lower the baseline to the new count.\n\n{}",
        drift.join("\n")
    );
}
