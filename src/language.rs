//! Single source of truth for supported programming languages, project-root
//! discovery, tree-sitter grammars, and editor language labels.

use std::path::{Path, PathBuf};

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
        match path
            .as_ref()
            .extension()
            .and_then(|ext| ext.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("toml") => "TOML",
            Some("md") => "MARKDOWN",
            Some("json") => "JSON",
            Some("js" | "jsx") => "JAVASCRIPT",
            Some("ts" | "tsx") => "TYPESCRIPT",
            Some("py") => "PYTHON",
            Some("go") => "GO",
            Some("sh" | "bash" | "zsh") => "SHELL",
            Some("yaml" | "yml") => "YAML",
            Some("html") => "HTML",
            Some("css") => "CSS",
            Some("txt") => "TEXT",
            _ => "PLAIN",
        }
    }

    /// Finds the workspace/project root directory containing `start_path`.
    #[must_use]
    pub fn find_project_root(self, start_path: &Path) -> Option<PathBuf> {
        match self {
            Self::Rust => find_rust_project_root(start_path),
            Self::C | Self::Cpp => find_c_project_root(start_path),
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

fn project_search_start(start_path: &Path) -> Option<PathBuf> {
    let absolute_start = if start_path.is_absolute() {
        start_path.to_path_buf()
    } else {
        std::env::current_dir()
            .ok()
            .map(|cwd| cwd.join(start_path))
            .unwrap_or_else(|| start_path.to_path_buf())
    };
    let resolved = std::fs::canonicalize(&absolute_start).unwrap_or(absolute_start);
    if resolved.is_file() || (!resolved.exists() && resolved.extension().is_some()) {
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

/// Finds the enclosing Cargo workspace root or nearest `Cargo.toml` directory.
#[must_use]
pub fn find_rust_project_root(start_path: &Path) -> Option<PathBuf> {
    let mut current = project_search_start(start_path)?;
    let mut found_manifest_dir: Option<PathBuf> = None;

    loop {
        let manifest_path = current.join("Cargo.toml");
        if manifest_path.is_file() {
            if found_manifest_dir.is_none() {
                found_manifest_dir = Some(current.clone());
            }

            if let Ok(contents) = std::fs::read_to_string(&manifest_path)
                && contents.lines().any(is_workspace_table_header)
            {
                return Some(current);
            }
        }

        match current.parent() {
            Some(parent) if parent != current.as_path() && !parent.as_os_str().is_empty() => {
                current = parent.to_path_buf();
            }
            _ => break,
        }
    }

    found_manifest_dir
}

/// Finds the enclosing C/C++ project root directory using common build markers.
#[must_use]
pub fn find_c_project_root(start_path: &Path) -> Option<PathBuf> {
    let mut current = project_search_start(start_path)?;
    loop {
        if C_PROJECT_MARKERS.iter().any(|marker| {
            let candidate = current.join(marker);
            if *marker == ".git" {
                candidate.exists()
            } else {
                candidate.is_file()
            }
        }) {
            return Some(current);
        }
        match current.parent() {
            Some(parent) if parent != current.as_path() && !parent.as_os_str().is_empty() => {
                current = parent.to_path_buf();
            }
            _ => break,
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicUsize = AtomicUsize::new(0);
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "tuixt_lang_test_{}_{}_{}",
                std::process::id(),
                label,
                id
            ));
            std::fs::create_dir_all(&dir).expect("create temp test dir");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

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
        let dir = TempDir::new("rust_ws");
        let member_src = dir.path().join("crates").join("app").join("src");
        std::fs::create_dir_all(&member_src).unwrap();
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/app\"]\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("crates").join("app").join("Cargo.toml"),
            "[package]\nname = \"app\"\n",
        )
        .unwrap();
        let file = member_src.join("main.rs");
        std::fs::write(&file, "fn main() {}\n").unwrap();

        let root = Language::Rust.find_project_root(&file).unwrap();
        assert_eq!(root, std::fs::canonicalize(dir.path()).unwrap());
    }

    #[test]
    fn find_rust_project_root_handles_single_crate_nested_file() {
        let dir = TempDir::new("rust_single");
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"demo\"\n",
        )
        .unwrap();
        let file = src.join("lib.rs");
        std::fs::write(&file, "").unwrap();

        let root = Language::Rust.find_project_root(&file).unwrap();
        assert_eq!(root, std::fs::canonicalize(dir.path()).unwrap());
    }

    #[test]
    fn find_c_project_root_finds_build_markers_and_ignores_unrelated_files() {
        let dir = TempDir::new("c_root");
        let src = dir.path().join("src").join("nested");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(dir.path().join("CMakeLists.txt"), "project(demo C)\n").unwrap();
        let file = src.join("main.c");
        std::fs::write(&file, "").unwrap();

        let root = Language::C.find_project_root(&file).unwrap();
        assert_eq!(root, std::fs::canonicalize(dir.path()).unwrap());
    }

    #[test]
    fn find_c_project_root_ignores_makefile_directory_and_accepts_git_dir() {
        let dir = TempDir::new("c_root_git");
        let sub = dir.path().join("sub");
        std::fs::create_dir_all(dir.path().join(".git")).unwrap();
        std::fs::create_dir_all(sub.join("Makefile")).unwrap();
        let file = sub.join("main.c");
        std::fs::write(&file, "").unwrap();

        let root = Language::C.find_project_root(&file).unwrap();
        assert_eq!(root, std::fs::canonicalize(dir.path()).unwrap());
    }
}
