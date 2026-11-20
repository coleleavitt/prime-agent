//! The languages rules read, their tree-sitter grammars, and the parsed
//! document a rule runs over.

use std::path::Path;

use serde::Deserialize;
use tree_sitter::{Parser, Tree};

/// A language a `scope: code` rule names (a `cell` reads Python, a `bash`
/// rule reads bash).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Language {
    Rust,
    Python,
    Typescript,
    Tsx,
    Bash,
}

impl Language {
    /// The tree-sitter grammar.
    pub(crate) fn grammar(self) -> tree_sitter::Language {
        match self {
            Language::Rust => tree_sitter_rust::LANGUAGE.into(),
            Language::Python => tree_sitter_python::LANGUAGE.into(),
            Language::Typescript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            Language::Tsx => tree_sitter_typescript::LANGUAGE_TSX.into(),
            Language::Bash => tree_sitter_bash::LANGUAGE.into(),
        }
    }

    /// The YAML spelling.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Language::Rust => "rust",
            Language::Python => "python",
            Language::Typescript => "typescript",
            Language::Tsx => "tsx",
            Language::Bash => "bash",
        }
    }

    /// The language a source file is written in, by its extension.
    pub(crate) fn from_path(path: &Path) -> Option<Self> {
        match path.extension().and_then(|extension| extension.to_str())? {
            "rs" => Some(Language::Rust),
            "py" | "pyi" => Some(Language::Python),
            "ts" | "mts" | "cts" => Some(Language::Typescript),
            "tsx" => Some(Language::Tsx),
            "sh" | "bash" => Some(Language::Bash),
            _ => None,
        }
    }

    /// The node kinds an `enclosing-function` predicate stops at.
    pub(crate) fn function_kinds(self) -> &'static [&'static str] {
        match self {
            Language::Rust => &["function_item"],
            Language::Python | Language::Bash => &["function_definition"],
            Language::Typescript | Language::Tsx => &[
                "function_declaration",
                "function_expression",
                "generator_function_declaration",
                "method_definition",
                "arrow_function",
            ],
        }
    }

    /// The call node kinds and the field naming what each calls (a
    /// `calls` / `calls-not` predicate reads that field's text).
    pub(crate) fn call_kinds(self) -> &'static [(&'static str, &'static str)] {
        match self {
            Language::Rust => &[
                ("call_expression", "function"),
                ("macro_invocation", "macro"),
            ],
            Language::Python => &[("call", "function")],
            Language::Typescript | Language::Tsx => &[
                ("call_expression", "function"),
                ("new_expression", "constructor"),
            ],
            Language::Bash => &[("command", "name")],
        }
    }
}

/// Whether `path` (relative to the tree root, `/`-separated) is test code
/// by its location: a `tests`/`test`/`benches` directory or a `*_tests`
/// directory, a `tests.rs`/`*_tests.rs`/`*_test.rs` file, a Python
/// `test_*.py`/`*_test.py`, a TypeScript `*.test.ts`/`*.spec.ts`.
pub(crate) fn is_test_path(path: &str) -> bool {
    let mut components: Vec<&str> = path.split('/').collect();
    let file = components.pop().unwrap_or_default();
    let in_test_dir = components.iter().any(|component| {
        matches!(*component, "tests" | "test" | "benches" | "__tests__")
            || component.ends_with("_tests")
    });
    let stem = file.split('.').next().unwrap_or_default();
    in_test_dir
        || stem == "tests"
        || stem == "test"
        || stem.ends_with("_tests")
        || stem.ends_with("_test")
        || (Path::new(file)
            .extension()
            .is_some_and(|extension| extension == "py")
            && stem.starts_with("test_"))
        || file.contains(".test.")
        || file.contains(".spec.")
}

/// One text a rule runs over, parsed once for every rule of its language.
pub(crate) struct Document<'a> {
    pub(crate) text: &'a str,
    pub(crate) language: Option<Language>,
    pub(crate) tree: Option<Tree>,
    /// The whole document is test code (by its path).
    pub(crate) test_file: bool,
    /// The file's tree-relative path, when the text is a file (built-in
    /// checks read it).
    pub(crate) path: Option<String>,
    /// The workspace root (built-in checks run against it); `None` reads
    /// as `/`.
    pub(crate) cwd: Option<std::path::PathBuf>,
}

impl<'a> Document<'a> {
    /// Parse `text` as `language` (`None`: plain text, regex rules only).
    pub(crate) fn new(text: &'a str, language: Option<Language>, test_file: bool) -> Self {
        let tree = language.and_then(|language| {
            let mut parser = Parser::new();
            parser.set_language(&language.grammar()).ok()?;
            parser.parse(text, None)
        });
        Self {
            text,
            language,
            tree,
            test_file,
            path: None,
            cwd: None,
        }
    }

    /// The same document read as the file `path` under the workspace `cwd`.
    #[must_use]
    pub(crate) fn located(mut self, path: Option<&str>, cwd: Option<&Path>) -> Self {
        self.path = path.map(str::to_string);
        self.cwd = cwd.map(Path::to_path_buf);
        self
    }
}

/// The 1-based line and column of byte `offset` in `text` (the column
/// counts characters).
pub(crate) fn line_col(text: &str, offset: usize) -> (usize, usize) {
    let offset = offset.min(text.len());
    let before = &text[..floor_char_boundary(text, offset)];
    let line = before.matches('\n').count() + 1;
    let column = before
        .rsplit('\n')
        .next()
        .map_or(0, |tail| tail.chars().count())
        + 1;
    (line, column)
}

fn floor_char_boundary(text: &str, mut offset: usize) -> usize {
    while offset > 0 && !text.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_paths_are_recognized_by_location() {
        let tests: Vec<bool> = [
            "crates/pa-core/tests/kernel.rs",
            "crates/pa-daemon/src/worker/turn_stream_tests/a.rs",
            "crates/pa-core/src/features/tests.rs",
            "crates/pa-cli/src/interactive_mode_tests.rs",
            "prime-agent-runtime/test/test_lsp.py",
            "web/app.spec.ts",
            "crates/pa-core/src/features/mod.rs",
            "crates/pa-core/src/attest.rs",
            "prime-agent-runtime/src/rlm/repl.py",
        ]
        .iter()
        .map(|path| is_test_path(path))
        .collect();
        assert_eq!(
            tests,
            vec![true, true, true, true, true, true, false, false, false]
        );
    }

    #[test]
    fn line_col_counts_characters_from_one() {
        let text = "ab\ncdé f\n";
        assert_eq!(line_col(text, 0), (1, 1));
        assert_eq!(line_col(text, 3), (2, 1));
        assert_eq!(line_col(text, "ab\ncdé ".len()), (2, 5));
    }
}
