//! Lightweight Git `HEAD` discovery and parsing via [`WorkspaceFs`].

use std::{
    fmt,
    path::{Path, PathBuf},
};

use crate::fs::WorkspaceFs;

/// Short commit hash length shown when `HEAD` is detached.
const DETACHED_SHORT_OID_LEN: usize = 7;

/// The current `HEAD` state of a Git repository.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum GitHead {
    /// Attached to a branch or symbolic reference (e.g. `main`, `feature/foo`).
    Branch(String),
    /// Detached at a specific commit object ID, shortened to 7 lowercase hex characters.
    Detached(String),
}

impl GitHead {
    /// Returns the raw branch name or shortened commit hash without any prefix.
    #[must_use]
    pub fn name(&self) -> &str {
        match self {
            Self::Branch(name) | Self::Detached(name) => name,
        }
    }

    /// Returns `true` when `HEAD` is detached from any branch.
    #[must_use]
    pub const fn is_detached(&self) -> bool {
        matches!(self, Self::Detached(_))
    }
}

impl fmt::Display for GitHead {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Branch(name) => f.write_str(name),
            Self::Detached(oid) => write!(f, "@{oid}"),
        }
    }
}

fn sanitize_ref_name(raw: &str) -> String {
    if !raw.chars().any(char::is_control) {
        return raw.to_owned();
    }
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\x1b' => match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(c) = chars.next() {
                        if c == '\x07' {
                            break;
                        }
                        if c == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                _ => {}
            },
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// Parses the contents of a Git `HEAD` file into a [`GitHead`].
///
/// Recognizes symbolic references (`ref: refs/heads/...`, `ref: refs/...`) and
/// detached SHA-1 (40-hex) or SHA-256 (64-hex) commit hashes. Returns `None`
/// for empty, malformed, or reftable placeholder (`.invalid`) `HEAD` files.
#[must_use]
pub fn parse_head(contents: &str) -> Option<GitHead> {
    let line = contents
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;

    if let Some(rest) = line.strip_prefix("ref:") {
        let reference = rest.trim();
        if reference.is_empty() {
            return None;
        }
        let name = reference
            .strip_prefix("refs/heads/")
            .or_else(|| reference.strip_prefix("refs/"))
            .unwrap_or(reference);
        // Git's reftable backend writes `ref: refs/heads/.invalid` as a dummy HEAD.
        if name.is_empty() || name == ".invalid" {
            return None;
        }
        let sanitized = sanitize_ref_name(name);
        if sanitized.is_empty() {
            return None;
        }
        return Some(GitHead::Branch(sanitized));
    }

    if (line.len() == 40 || line.len() == 64) && line.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Some(GitHead::Detached(
            line[..DETACHED_SHORT_OID_LEN].to_ascii_lowercase(),
        ));
    }

    None
}

fn parse_gitdir_file(contents: &str) -> Option<&str> {
    let line = contents
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    let raw = line.strip_prefix("gitdir:")?.trim();
    if raw.is_empty() { None } else { Some(raw) }
}

fn git_search_start(start_path: &Path, fs: &dyn WorkspaceFs) -> Option<PathBuf> {
    let abs = if start_path.is_absolute() {
        start_path.to_path_buf()
    } else {
        fs.current_dir()
            .ok()
            .map(|cwd| cwd.join(start_path))
            .unwrap_or_else(|| start_path.to_path_buf())
    };
    let resolved = fs.canonicalize(&abs).unwrap_or_else(|_| {
        abs.parent()
            .and_then(|parent| fs.canonicalize(parent).ok())
            .unwrap_or(abs)
    });
    if fs.is_dir(&resolved) {
        Some(resolved)
    } else if fs.is_file(&resolved) || !fs.exists(&resolved) {
        let parent = resolved.parent()?;
        if parent.as_os_str().is_empty() {
            Some(PathBuf::from("."))
        } else {
            Some(parent.to_path_buf())
        }
    } else {
        Some(resolved)
    }
}

/// Discovers the enclosing Git repository for `start_path` and parses its `HEAD`.
///
/// Walks upward from `start_path` (or its parent directory when `start_path` is a
/// file or unsaved path) looking for a `.git` directory or `.git` file
/// (worktrees and submodules). Stops at the first `.git` entry encountered so a
/// broken inner repository never falls through to an outer repository.
#[must_use]
pub fn detect_head(start_path: &Path, fs: &dyn WorkspaceFs) -> Option<GitHead> {
    let start_dir = git_search_start(start_path, fs)?;
    let mut dot_git = PathBuf::new();

    for current in start_dir.ancestors() {
        if current.as_os_str().is_empty() {
            break;
        }
        dot_git.clear();
        dot_git.push(current);
        dot_git.push(".git");

        if fs.is_dir(&dot_git) {
            let contents = fs.read_to_string(&dot_git.join("HEAD")).ok()?;
            return parse_head(&contents);
        }

        if fs.is_file(&dot_git) {
            let pointer = fs.read_to_string(&dot_git).ok()?;
            let raw_gitdir = parse_gitdir_file(&pointer)?;
            let git_dir = {
                let candidate = Path::new(raw_gitdir);
                if candidate.is_absolute() {
                    candidate.to_path_buf()
                } else {
                    current.join(candidate)
                }
            };
            let contents = fs.read_to_string(&git_dir.join("HEAD")).ok()?;
            return parse_head(&contents);
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::{MemoryFs, RealFs, TempDir};
    use std::fs;

    #[test]
    fn parse_head_handles_branches_detached_commits_and_invalid_inputs() {
        assert_eq!(
            parse_head("ref: refs/heads/main\n"),
            Some(GitHead::Branch("main".to_string()))
        );
        assert_eq!(
            parse_head("ref: refs/heads/feature/sub/branch\r\n"),
            Some(GitHead::Branch("feature/sub/branch".to_string()))
        );
        assert_eq!(
            parse_head("ref: refs/tags/v1.0.0\n"),
            Some(GitHead::Branch("tags/v1.0.0".to_string()))
        );
        assert_eq!(
            parse_head("1a56cd2f09a8b7c6d5e4f3a2b1c0d9e8f7a6b5c4\n"),
            Some(GitHead::Detached("1a56cd2".to_string()))
        );
        // SHA-256 (64 hex chars) and uppercase normalization
        let sha256 = "ABCDEF0123456789abcdef0123456789ABCDEF0123456789abcdef0123456789\n";
        assert_eq!(
            parse_head(sha256),
            Some(GitHead::Detached("abcdef0".to_string()))
        );

        // Display & accessors
        let branch = GitHead::Branch("thermo_nuclear".to_string());
        assert_eq!(branch.name(), "thermo_nuclear");
        assert!(!branch.is_detached());
        assert_eq!(branch.to_string(), "thermo_nuclear");

        let detached = GitHead::Detached("1a56cd2".to_string());
        assert_eq!(detached.name(), "1a56cd2");
        assert!(detached.is_detached());
        assert_eq!(detached.to_string(), "@1a56cd2");

        // Invalid / empty / reftable placeholder
        assert_eq!(parse_head(""), None);
        assert_eq!(parse_head("   \n"), None);
        assert_eq!(parse_head("ref:\n"), None);
        assert_eq!(parse_head("ref: refs/heads/\n"), None);
        assert_eq!(parse_head("ref: refs/heads/.invalid\n"), None);
        assert_eq!(parse_head("not-a-valid-oid\n"), None);
        assert_eq!(parse_head("1a56cd2\n"), None);
    }

    #[test]
    fn parse_head_sanitizes_terminal_escape_sequences() {
        assert_eq!(
            parse_head("ref: refs/heads/feat/\x1b[31mred\x1b[0m\x07\n"),
            Some(GitHead::Branch("feat/red".to_string()))
        );
        assert_eq!(parse_head("ref: refs/heads/\x1b[31m\x07\n"), None);
    }

    #[test]
    fn detect_head_walks_ancestors_from_files_dirs_and_unsaved_paths() {
        let mem = MemoryFs::with_cwd("/repo/src");
        mem.add_file("/repo/.git/HEAD", "ref: refs/heads/main\n");
        mem.add_file("/repo/src/app/ui.rs", "fn draw() {}\n");

        // Existing nested file (absolute and relative)
        assert_eq!(
            detect_head(Path::new("/repo/src/app/ui.rs"), &mem),
            Some(GitHead::Branch("main".to_string()))
        );
        assert_eq!(
            detect_head(Path::new("app/ui.rs"), &mem),
            Some(GitHead::Branch("main".to_string()))
        );

        // Directory and empty path (resolves to cwd)
        assert_eq!(
            detect_head(Path::new("/repo/src"), &mem),
            Some(GitHead::Branch("main".to_string()))
        );
        assert_eq!(
            detect_head(Path::new(""), &mem),
            Some(GitHead::Branch("main".to_string()))
        );

        // Unsaved new file in existing or not-yet-created subdir
        assert_eq!(
            detect_head(Path::new("/repo/src/new_file.rs"), &mem),
            Some(GitHead::Branch("main".to_string()))
        );
        assert_eq!(
            detect_head(Path::new("/repo/new_dir/sub/new_file.rs"), &mem),
            Some(GitHead::Branch("main".to_string()))
        );

        // Path outside any git repo
        mem.add_file("/scratch/notes.txt", "hi\n");
        assert_eq!(detect_head(Path::new("/scratch/notes.txt"), &mem), None);
    }

    #[test]
    fn detect_head_supports_worktree_and_submodule_gitdir_files() {
        let mem = MemoryFs::with_cwd("/worktree");
        // Absolute gitdir (typical git worktree)
        mem.add_file(
            "/main_repo/.git/worktrees/wt1/HEAD",
            "ref: refs/heads/wt-branch\n",
        );
        mem.add_file("/worktree/.git", "gitdir: /main_repo/.git/worktrees/wt1\n");
        mem.add_file("/worktree/src/lib.rs", "");

        assert_eq!(
            detect_head(Path::new("/worktree/src/lib.rs"), &mem),
            Some(GitHead::Branch("wt-branch".to_string()))
        );

        // Relative gitdir (typical git submodule)
        mem.add_file(
            "/parent/.git/modules/sub/HEAD",
            "deadbeef0123456789abcdef0123456789abcdef\n",
        );
        mem.add_file("/parent/.git/HEAD", "ref: refs/heads/parent-main\n");
        mem.add_file("/parent/sub/.git", "gitdir: ../.git/modules/sub\n");
        mem.add_file("/parent/sub/src/mod.rs", "");

        assert_eq!(
            detect_head(Path::new("/parent/sub/src/mod.rs"), &mem),
            Some(GitHead::Detached("deadbee".to_string()))
        );
    }

    #[test]
    fn detect_head_stops_at_corrupt_inner_git_instead_of_leaking_outer_repo() {
        let mem = MemoryFs::with_cwd("/outer/inner");
        mem.add_file("/outer/.git/HEAD", "ref: refs/heads/outer-main\n");
        mem.add_file("/outer/inner/.git", "not a valid gitdir\n");
        mem.add_file("/outer/inner/file.rs", "");

        assert_eq!(detect_head(Path::new("/outer/inner/file.rs"), &mem), None);
    }

    #[test]
    fn detect_head_follows_symlink_into_git_repo() {
        let mem = MemoryFs::with_cwd("/other");
        mem.add_file("/repo/.git/HEAD", "ref: refs/heads/symlink-branch\n");
        mem.add_file("/repo/src/main.rs", "");
        mem.add_symlink("/other/link.rs", "/repo/src/main.rs");

        assert_eq!(
            detect_head(Path::new("/other/link.rs"), &mem),
            Some(GitHead::Branch("symlink-branch".to_string()))
        );
    }

    #[test]
    fn detect_head_works_with_real_fs() {
        let dir = TempDir::new("git-head");
        fs::create_dir_all(dir.join(".git")).unwrap();
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(dir.join(".git/HEAD"), "ref: refs/heads/real-fs-branch\n").unwrap();
        let file = dir.join("src/main.rs");
        fs::write(&file, "fn main() {}\n").unwrap();

        assert_eq!(
            detect_head(&file, &RealFs),
            Some(GitHead::Branch("real-fs-branch".to_string()))
        );
    }
}
