//! Single source of truth for supported programming languages, project-root
//! discovery, tree-sitter grammars, and editor language labels.

use std::path::{Path, PathBuf};

use crate::fs::WorkspaceFs;

const C_PROJECT_MARKERS: &[&str] = &[
    "compile_commands.json",
    "compile_flags.txt",
    "CMakeLists.txt",
    "Makefile",
    "makefile",
    "GNUmakefile",
    "meson.build",
    ".clangd",
    ".git",
];

const RUST_COMMENT_AND_STRING_KINDS: &[&str] = &[
    "comment",
    "line_comment",
    "block_comment",
    "string_literal",
    "raw_string_literal",
    "char_literal",
    "byte_string_literal",
    "raw_byte_string_literal",
];

const C_COMMENT_AND_STRING_KINDS: &[&str] = &[
    "comment",
    "string_literal",
    "system_lib_string",
    "char_literal",
];

/// Supported programming languages for LSP and syntax-highlighting routing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Language {
    Rust,
    C,
    Cpp,
}

impl Language {
    /// Detects a supported language from a file path extension.
    #[must_use]
    pub fn from_path(path: impl AsRef<Path>) -> Option<Self> {
        let ext = path.as_ref().extension()?.to_str()?;
        if ext.eq_ignore_ascii_case("rs") {
            Some(Self::Rust)
        } else if ext.eq_ignore_ascii_case("c") || ext.eq_ignore_ascii_case("h") {
            Some(Self::C)
        } else if ext.eq_ignore_ascii_case("cc")
            || ext.eq_ignore_ascii_case("cpp")
            || ext.eq_ignore_ascii_case("cxx")
            || ext.eq_ignore_ascii_case("hh")
            || ext.eq_ignore_ascii_case("hpp")
            || ext.eq_ignore_ascii_case("hxx")
        {
            Some(Self::Cpp)
        } else {
            None
        }
    }

    /// Parses a language identifier string (e.g. `"rust"`, `"c"`, `"cpp"`).
    #[must_use]
    pub fn from_id(id: &str) -> Option<Self> {
        match id {
            "rust" => Some(Self::Rust),
            "c" => Some(Self::C),
            "cpp" => Some(Self::Cpp),
            _ => None,
        }
    }

    /// Returns the LSP `languageId` string for this language.
    #[must_use]
    pub const fn lsp_id(self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::C => "c",
            Self::Cpp => "cpp",
        }
    }

    /// Returns the default language server executable name for this language.
    #[must_use]
    pub const fn server_command(self) -> &'static str {
        match self {
            Self::Rust => "rust-analyzer",
            Self::C | Self::Cpp => "clangd",
        }
    }

    /// Returns the short uppercase status-line label for this language.
    #[must_use]
    pub const fn display_label(self) -> &'static str {
        match self {
            Self::Rust => "RUST",
            Self::C => "C",
            Self::Cpp => "C++",
        }
    }

    /// Returns the status-line label for any file path, including non-LSP formats.
    #[must_use]
    pub fn display_label_for_path(path: impl AsRef<Path>) -> &'static str {
        if let Some(lang) = Self::from_path(path.as_ref()) {
            return lang.display_label();
        }
        let Some(ext) = path.as_ref().extension().and_then(|ext| ext.to_str()) else {
            return "PLAIN";
        };
        if ext.eq_ignore_ascii_case("toml") {
            "TOML"
        } else if ext.eq_ignore_ascii_case("md") {
            "MARKDOWN"
        } else if ext.eq_ignore_ascii_case("json") {
            "JSON"
        } else if ext.eq_ignore_ascii_case("js") || ext.eq_ignore_ascii_case("jsx") {
            "JAVASCRIPT"
        } else if ext.eq_ignore_ascii_case("ts") || ext.eq_ignore_ascii_case("tsx") {
            "TYPESCRIPT"
        } else if ext.eq_ignore_ascii_case("py") {
            "PYTHON"
        } else if ext.eq_ignore_ascii_case("go") {
            "GO"
        } else if ext.eq_ignore_ascii_case("sh")
            || ext.eq_ignore_ascii_case("bash")
            || ext.eq_ignore_ascii_case("zsh")
        {
            "SHELL"
        } else if ext.eq_ignore_ascii_case("yaml") || ext.eq_ignore_ascii_case("yml") {
            "YAML"
        } else if ext.eq_ignore_ascii_case("html") {
            "HTML"
        } else if ext.eq_ignore_ascii_case("css") {
            "CSS"
        } else if ext.eq_ignore_ascii_case("txt") {
            "TEXT"
        } else {
            "PLAIN"
        }
    }

    /// Finds the workspace/project root directory containing `start_path`.
    #[must_use]
    pub fn find_project_root(self, start_path: &Path, fs: &dyn WorkspaceFs) -> Option<PathBuf> {
        match self {
            Self::Rust => find_rust_project_root(start_path, fs),
            Self::C | Self::Cpp => find_c_project_root(start_path, fs),
        }
    }

    /// Returns the bundled tree-sitter grammar and highlights query, if available.
    #[must_use]
    pub fn tree_sitter_grammar(self) -> Option<(tree_sitter::Language, &'static str)> {
        match self {
            Self::Rust => Some((
                tree_sitter_rust::LANGUAGE.into(),
                tree_sitter_rust::HIGHLIGHTS_QUERY,
            )),
            Self::C => Some((
                tree_sitter_c::LANGUAGE.into(),
                tree_sitter_c::HIGHLIGHT_QUERY,
            )),
            // No tree-sitter-cpp grammar is bundled yet.
            Self::Cpp => None,
        }
    }

    /// Returns tree-sitter node kinds considered comments or string literals.
    #[must_use]
    pub const fn comment_and_string_node_kinds(self) -> &'static [&'static str] {
        match self {
            Self::Rust => RUST_COMMENT_AND_STRING_KINDS,
            Self::C | Self::Cpp => C_COMMENT_AND_STRING_KINDS,
        }
    }
}

fn is_workspace_table_header(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.starts_with('#') {
        return false;
    }
    let trimmed = trimmed.split('#').next().unwrap_or("").trim();
    trimmed
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .is_some_and(|table| table.trim() == "workspace")
}

fn project_search_start(start_path: &Path, fs: &dyn WorkspaceFs) -> Option<PathBuf> {
    let absolute_start = if start_path.is_absolute() {
        start_path.to_path_buf()
    } else {
        fs.current_dir()
            .ok()
            .map(|cwd| cwd.join(start_path))
            .unwrap_or_else(|| start_path.to_path_buf())
    };
    let resolved = fs.canonicalize(&absolute_start).unwrap_or(absolute_start);
    if fs.is_file(&resolved) || (!fs.exists(&resolved) && resolved.extension().is_some()) {
        let parent = resolved.parent()?;
        if parent.as_os_str().is_empty() {
            Some(PathBuf::from("."))
        } else {
            Some(parent.to_path_buf())
        }
    } else if resolved.as_os_str().is_empty() {
        Some(PathBuf::from("."))
    } else {
        Some(resolved)
    }
}

/// Error returned when parsing a [`Language`] from an unrecognized identifier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseLanguageError(String);

impl std::fmt::Display for ParseLanguageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "unknown language identifier '{}'", self.0)
    }
}

impl std::error::Error for ParseLanguageError {}

impl std::str::FromStr for Language {
    type Err = ParseLanguageError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::from_id(s).ok_or_else(|| ParseLanguageError(s.to_owned()))
    }
}

/// Finds the enclosing Cargo workspace root or nearest `Cargo.toml` directory.
#[must_use]
pub fn find_rust_project_root(start_path: &Path, fs: &dyn WorkspaceFs) -> Option<PathBuf> {
    let start = project_search_start(start_path, fs)?;
    let mut found_manifest_dir: Option<PathBuf> = None;
    let mut manifest_path = PathBuf::new();

    for current in start.ancestors() {
        if current.as_os_str().is_empty() {
            break;
        }
        manifest_path.clear();
        manifest_path.push(current);
        manifest_path.push("Cargo.toml");
        if fs.is_file(&manifest_path) {
            if found_manifest_dir.is_none() {
                found_manifest_dir = Some(current.to_path_buf());
            }

            if let Ok(contents) = fs.read_to_string(&manifest_path)
                && contents.lines().any(is_workspace_table_header)
            {
                return Some(current.to_path_buf());
            }
        }
    }

    found_manifest_dir
}

/// Finds the enclosing C/C++ project root directory using common build markers.
#[must_use]
pub fn find_c_project_root(start_path: &Path, fs: &dyn WorkspaceFs) -> Option<PathBuf> {
    let start = project_search_start(start_path, fs)?;
    let mut candidate = PathBuf::new();
    for current in start.ancestors() {
        if current.as_os_str().is_empty() {
            break;
        }
        candidate.clear();
        candidate.push(current);
        if C_PROJECT_MARKERS.iter().any(|marker| {
            candidate.push(marker);
            let found = if *marker == ".git" {
                fs.exists(&candidate)
            } else {
                fs.is_file(&candidate)
            };
            candidate.pop();
            found
        }) {
            return Some(current.to_path_buf());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::MemoryFs;

    #[test]
    fn language_from_path_and_display_label() {
        assert_eq!(Language::from_path("main.c"), Some(Language::C));
        assert_eq!(Language::from_path("include/header.h"), Some(Language::C));
        assert_eq!(Language::from_path("MAIN.C"), Some(Language::C));
        assert_eq!(Language::from_path("src/main.cpp"), Some(Language::Cpp));
        assert_eq!(Language::from_path("src/main.cxx"), Some(Language::Cpp));
        assert_eq!(Language::from_path("src/main.hh"), Some(Language::Cpp));
        assert_eq!(Language::from_path("src/main.hxx"), Some(Language::Cpp));
        assert_eq!(Language::from_path("src/main.rs"), Some(Language::Rust));
        assert_eq!(Language::from_path("notes.txt"), None);

        assert_eq!(Language::display_label_for_path("src/main.cxx"), "C++");
        assert_eq!(Language::display_label_for_path("src/main.hh"), "C++");
        assert_eq!(Language::display_label_for_path("src/main.hxx"), "C++");
        assert_eq!(Language::display_label_for_path("src/main.rs"), "RUST");
        assert_eq!(Language::display_label_for_path("Cargo.toml"), "TOML");
        assert_eq!(Language::display_label_for_path("README.md"), "MARKDOWN");
        assert_eq!(Language::display_label_for_path("data.bin"), "PLAIN");
    }

    #[test]
    fn language_round_trips_id_and_server_command() {
        for (id, expected_lang, expected_cmd) in [
            ("rust", Language::Rust, "rust-analyzer"),
            ("c", Language::C, "clangd"),
            ("cpp", Language::Cpp, "clangd"),
        ] {
            let lang = Language::from_id(id).expect("known language id");
            assert_eq!(lang, expected_lang, "id {id:?}");
            assert_eq!(lang.lsp_id(), id, "lsp_id for {lang:?}");
            assert_eq!(lang.server_command(), expected_cmd, "server for {lang:?}");
        }
        assert_eq!(Language::from_id("python"), None);
        assert_eq!(Language::from_id(""), None);
    }

    #[test]
    fn tree_sitter_grammar_covers_rust_and_c() {
        assert!(Language::Rust.tree_sitter_grammar().is_some());
        assert!(Language::C.tree_sitter_grammar().is_some());
        assert!(Language::Cpp.tree_sitter_grammar().is_none());
    }

    #[test]
    fn workspace_header_matching_rejects_comments_and_strings() {
        assert!(is_workspace_table_header("[workspace]"));
        assert!(is_workspace_table_header("  [workspace] # root"));
        assert!(is_workspace_table_header("[ workspace ]"));
        assert!(!is_workspace_table_header("# [workspace]"));
        assert!(!is_workspace_table_header("name = \"[workspace]\""));
        assert!(!is_workspace_table_header("[workspace.package]"));
    }

    #[test]
    fn find_rust_project_root_prefers_workspace_over_member_crate() {
        let fs = MemoryFs::with_cwd("/ws");
        fs.add_file(
            "/ws/Cargo.toml",
            "[workspace]\nmembers = [\"crates/app\"]\n",
        );
        fs.add_file("/ws/crates/app/Cargo.toml", "[package]\nname = \"app\"\n");
        fs.add_file("/ws/crates/app/src/main.rs", "fn main() {}\n");

        let root = Language::Rust
            .find_project_root(Path::new("/ws/crates/app/src/main.rs"), &fs)
            .unwrap();
        assert_eq!(root, PathBuf::from("/ws"));
    }

    #[test]
    fn find_rust_project_root_handles_single_crate_nested_file() {
        let fs = MemoryFs::with_cwd("/demo");
        fs.add_file("/demo/Cargo.toml", "[package]\nname = \"demo\"\n");
        fs.add_file("/demo/src/lib.rs", "");

        let root = Language::Rust
            .find_project_root(Path::new("src/lib.rs"), &fs)
            .unwrap();
        assert_eq!(root, PathBuf::from("/demo"));
    }

    #[test]
    fn find_c_project_root_finds_build_markers_and_ignores_unrelated_files() {
        let fs = MemoryFs::with_cwd("/c_proj");
        fs.add_file("/c_proj/CMakeLists.txt", "project(demo C)\n");
        fs.add_file("/c_proj/src/nested/main.c", "");

        let root = Language::C
            .find_project_root(Path::new("/c_proj/src/nested/main.c"), &fs)
            .unwrap();
        assert_eq!(root, PathBuf::from("/c_proj"));
    }

    #[test]
    fn find_c_project_root_ignores_makefile_directory_and_accepts_git_dir() {
        let fs = MemoryFs::with_cwd("/c_git");
        fs.add_dir("/c_git/.git");
        fs.add_dir("/c_git/sub/Makefile");
        fs.add_file("/c_git/sub/main.c", "");

        let root = Language::C
            .find_project_root(Path::new("/c_git/sub/main.c"), &fs)
            .unwrap();
        assert_eq!(root, PathBuf::from("/c_git"));
    }
}
