//! Filesystem abstraction for workspace exploration and atomic file persistence.

#[cfg(test)]
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    path::Component,
};
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

/// Maximum symlink traversal depth when resolving symlink targets.
const SYMLINK_MAX_DEPTH: usize = 40;

static SAVE_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Metadata for a single directory entry returned by [`WorkspaceFs::read_dir`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirEntryInfo {
    /// Entry path relative to the queried directory.
    pub path: PathBuf,
    /// Lossy UTF-8 display name of the entry.
    pub name: String,
    /// Whether the entry (following symlinks) resolves to a directory.
    pub is_dir: bool,
}

/// Filesystem seam used by the editor, explorer, and persistence routines.
pub trait WorkspaceFs {
    /// Returns the current working directory.
    fn current_dir(&self) -> io::Result<PathBuf>;
    /// Resolves symlinks and relative segments to an absolute canonical path.
    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf>;
    /// Returns `true` if `path` (following symlinks) exists and is a directory.
    #[must_use]
    fn is_dir(&self, path: &Path) -> bool;
    /// Returns `true` if `path` (following symlinks) exists and is a regular file.
    #[must_use]
    fn is_file(&self, path: &Path) -> bool;
    /// Returns `true` if `path` (following symlinks) exists as a directory or regular file.
    #[must_use]
    fn exists(&self, path: &Path) -> bool;
    /// Returns `true` if a filesystem entry (including a dangling symlink) exists at `path`.
    #[must_use]
    fn symlink_exists(&self, path: &Path) -> bool;
    /// Lists the immediate entries of directory `dir`.
    fn read_dir(&self, dir: &Path) -> io::Result<Vec<DirEntryInfo>>;
    /// Reads the entire contents of `path` as a UTF-8 string.
    fn read_to_string(&self, path: &Path) -> io::Result<String>;
    /// Atomically writes `content` to `path`, preserving existing symlinks and permissions.
    fn write_atomic(&self, path: &Path, content: &str) -> io::Result<()>;
}

/// Production [`WorkspaceFs`] backed by the operating system filesystem.
#[derive(Debug, Default, Clone, Copy)]
pub struct RealFs;

fn resolve_write_target(target: &Path) -> io::Result<PathBuf> {
    let meta = match fs::symlink_metadata(target) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(target.to_path_buf()),
        Err(err) => return Err(err),
    };
    if !meta.file_type().is_symlink() {
        return Ok(target.to_path_buf());
    }
    match fs::canonicalize(target) {
        Ok(resolved) => Ok(resolved),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let mut current = target.to_path_buf();
            for _ in 0..SYMLINK_MAX_DEPTH {
                let m = match fs::symlink_metadata(&current) {
                    Ok(m) => m,
                    Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(current),
                    Err(err) => return Err(err),
                };
                if !m.file_type().is_symlink() {
                    return Ok(current);
                }
                let link_dest = fs::read_link(&current)?;
                current = if link_dest.is_absolute() {
                    link_dest
                } else {
                    current
                        .parent()
                        .map(|p| p.join(&link_dest))
                        .unwrap_or(link_dest)
                };
            }
            Err(io::Error::other("too many levels of symbolic links"))
        }
        Err(err) => Err(err),
    }
}

impl WorkspaceFs for RealFs {
    fn current_dir(&self) -> io::Result<PathBuf> {
        std::env::current_dir()
    }

    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
        fs::canonicalize(path)
    }

    fn is_dir(&self, path: &Path) -> bool {
        path.is_dir()
    }

    fn is_file(&self, path: &Path) -> bool {
        path.is_file()
    }

    fn exists(&self, path: &Path) -> bool {
        path.exists()
    }

    fn symlink_exists(&self, path: &Path) -> bool {
        fs::symlink_metadata(path).is_ok()
    }

    fn read_dir(&self, dir: &Path) -> io::Result<Vec<DirEntryInfo>> {
        let mut entries = Vec::new();
        for entry_res in fs::read_dir(dir)? {
            let entry = entry_res?;
            let path = entry.path();
            let is_dir = fs::metadata(&path).map(|m| m.is_dir()).unwrap_or(false);
            let name = entry.file_name().to_string_lossy().into_owned();
            entries.push(DirEntryInfo { path, name, is_dir });
        }
        Ok(entries)
    }

    fn read_to_string(&self, path: &Path) -> io::Result<String> {
        fs::read_to_string(path)
    }

    fn write_atomic(&self, path: &Path, content: &str) -> io::Result<()> {
        let write_target = resolve_write_target(path)?;
        let existing_perms = match fs::metadata(&write_target) {
            Ok(m) => Some(m.permissions()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => return Err(err),
        };

        let seq = SAVE_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp_name = format!(
            ".{}.tuixt-tmp-{}-{}",
            write_target
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("file"),
            std::process::id(),
            seq
        );
        let tmp_path = write_target.with_file_name(tmp_name);

        let write_result = (|| -> io::Result<()> {
            let mut opts = fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
                if let Some(ref perms) = existing_perms {
                    // Create with restrictive bits immediately so sensitive files
                    // (e.g. 0600) are never momentarily world-readable.
                    opts.mode(perms.mode() & 0o777);
                }
            }
            let mut file = opts.open(&tmp_path)?;
            file.write_all(content.as_bytes())?;
            file.flush()?;
            if let Some(perms) = existing_perms {
                // Apply exact permissions (unaffected by process umask, preserving +x etc.)
                // before atomically renaming into place.
                file.set_permissions(perms)?;
            }
            drop(file);
            fs::rename(&tmp_path, &write_target)
        })();

        if let Err(err) = write_result {
            // INTENTIONAL: best-effort temp cleanup while preserving the primary write error.
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }
        Ok(())
    }
}

#[cfg(test)]
#[derive(Debug)]
struct MemoryFsState {
    cwd: PathBuf,
    dirs: BTreeSet<PathBuf>,
    files: BTreeMap<PathBuf, String>,
    symlinks: BTreeMap<PathBuf, PathBuf>,
    unreadable_dirs: BTreeSet<PathBuf>,
}

#[cfg(test)]
enum OwnedComp {
    Root,
    Parent,
    Normal(OsString),
}

#[cfg(test)]
fn pop_to_root(path: &mut PathBuf) {
    path.pop();
    if path.as_os_str().is_empty() {
        path.push("/");
    }
}

#[cfg(test)]
fn push_components_reversed(stack: &mut Vec<OwnedComp>, path: &Path) {
    let mut comps = Vec::new();
    for comp in path.components() {
        match comp {
            Component::RootDir => comps.push(OwnedComp::Root),
            Component::CurDir => {}
            Component::ParentDir => comps.push(OwnedComp::Parent),
            Component::Normal(name) => comps.push(OwnedComp::Normal(name.to_os_string())),
            Component::Prefix(prefix) => comps.push(OwnedComp::Normal(prefix.as_os_str().into())),
        }
    }
    stack.extend(comps.into_iter().rev());
}

#[cfg(test)]
fn normalize_path(cwd: &Path, path: &Path) -> PathBuf {
    let full = if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    };
    let mut out = PathBuf::new();
    for comp in full.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => pop_to_root(&mut out),
            Component::Normal(name) => out.push(name),
        }
    }
    if out.as_os_str().is_empty() {
        out.push("/");
    }
    out
}

#[cfg(test)]
fn ensure_dir_chain(dirs: &mut BTreeSet<PathBuf>, dir: &Path) {
    let mut cur = PathBuf::new();
    for comp in dir.components() {
        cur.push(comp.as_os_str());
        dirs.insert(cur.clone());
    }
    if dirs.is_empty() {
        dirs.insert(PathBuf::from("/"));
    }
}

#[cfg(test)]
fn resolve_memory_path(
    state: &MemoryFsState,
    path: &Path,
    follow_last: bool,
) -> io::Result<PathBuf> {
    let initial = if path.is_absolute() {
        path.to_path_buf()
    } else {
        state.cwd.join(path)
    };
    let mut stack = Vec::new();
    push_components_reversed(&mut stack, &initial);
    let mut resolved = PathBuf::from("/");
    let mut hops = 0usize;

    while let Some(comp) = stack.pop() {
        match comp {
            OwnedComp::Root => resolved = PathBuf::from("/"),
            OwnedComp::Parent => pop_to_root(&mut resolved),
            OwnedComp::Normal(name) => {
                resolved.push(name);
                if stack.is_empty() && !follow_last {
                    break;
                }
                if let Some(target) = state.symlinks.get(&resolved) {
                    hops += 1;
                    if hops > SYMLINK_MAX_DEPTH {
                        return Err(io::Error::other("too many levels of symbolic links"));
                    }
                    if target.is_absolute() {
                        resolved = PathBuf::from("/");
                    } else {
                        pop_to_root(&mut resolved);
                    }
                    push_components_reversed(&mut stack, target);
                }
            }
        }
    }
    Ok(resolved)
}

/// In-memory [`WorkspaceFs`] test double supporting files, directories, symlinks, and errors.
#[cfg(test)]
#[derive(Debug)]
pub struct MemoryFs {
    state: RefCell<MemoryFsState>,
}

#[cfg(test)]
impl Default for MemoryFs {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
impl MemoryFs {
    /// Creates an empty in-memory filesystem with `/` as the working directory.
    #[must_use]
    pub fn new() -> Self {
        Self::with_cwd("/")
    }

    /// Creates an empty in-memory filesystem rooted at working directory `cwd`.
    #[must_use]
    pub fn with_cwd(cwd: impl AsRef<Path>) -> Self {
        let mut dirs = BTreeSet::new();
        dirs.insert(PathBuf::from("/"));
        let normalized_cwd = normalize_path(Path::new("/"), cwd.as_ref());
        ensure_dir_chain(&mut dirs, &normalized_cwd);
        Self {
            state: RefCell::new(MemoryFsState {
                cwd: normalized_cwd,
                dirs,
                files: BTreeMap::new(),
                symlinks: BTreeMap::new(),
                unreadable_dirs: BTreeSet::new(),
            }),
        }
    }

    /// Creates directory `path` and any missing parent directories.
    pub fn add_dir(&self, path: impl AsRef<Path>) {
        let mut state = self.state.borrow_mut();
        let abs = normalize_path(&state.cwd, path.as_ref());
        ensure_dir_chain(&mut state.dirs, &abs);
    }

    /// Writes `content` to `path`, creating any missing parent directories.
    pub fn add_file(&self, path: impl AsRef<Path>, content: impl Into<String>) {
        let mut state = self.state.borrow_mut();
        let abs = normalize_path(&state.cwd, path.as_ref());
        if let Some(parent) = abs.parent() {
            ensure_dir_chain(&mut state.dirs, parent);
        }
        state.files.insert(abs, content.into());
    }

    /// Registers a symlink at `link` pointing to `target`.
    pub fn add_symlink(&self, link: impl AsRef<Path>, target: impl AsRef<Path>) {
        let mut state = self.state.borrow_mut();
        let abs = normalize_path(&state.cwd, link.as_ref());
        if let Some(parent) = abs.parent() {
            ensure_dir_chain(&mut state.dirs, parent);
        }
        state.symlinks.insert(abs, target.as_ref().to_path_buf());
    }

    /// Marks `dir` so [`WorkspaceFs::read_dir`] fails with `PermissionDenied`.
    pub fn mark_unreadable(&self, dir: impl AsRef<Path>) {
        let mut state = self.state.borrow_mut();
        let abs = normalize_path(&state.cwd, dir.as_ref());
        state.unreadable_dirs.insert(abs);
    }

    /// Reads `path` directly from the in-memory store, following symlinks.
    pub fn read_file(&self, path: impl AsRef<Path>) -> Option<String> {
        let state = self.state.borrow();
        let resolved = resolve_memory_path(&state, path.as_ref(), true).ok()?;
        state.files.get(&resolved).cloned()
    }

    /// Returns `true` if `path` resolves to an existing directory or file.
    pub fn exists(&self, path: impl AsRef<Path>) -> bool {
        let state = self.state.borrow();
        resolve_memory_path(&state, path.as_ref(), true).is_ok_and(|resolved| {
            state.dirs.contains(&resolved) || state.files.contains_key(&resolved)
        })
    }
}

#[cfg(test)]
impl WorkspaceFs for MemoryFs {
    fn current_dir(&self) -> io::Result<PathBuf> {
        Ok(self.state.borrow().cwd.clone())
    }

    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
        let state = self.state.borrow();
        let resolved = resolve_memory_path(&state, path, true)?;
        if state.dirs.contains(&resolved) || state.files.contains_key(&resolved) {
            Ok(resolved)
        } else {
            Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("path not found: {}", path.display()),
            ))
        }
    }

    fn is_dir(&self, path: &Path) -> bool {
        let state = self.state.borrow();
        resolve_memory_path(&state, path, true).is_ok_and(|resolved| state.dirs.contains(&resolved))
    }

    fn is_file(&self, path: &Path) -> bool {
        let state = self.state.borrow();
        resolve_memory_path(&state, path, true)
            .is_ok_and(|resolved| state.files.contains_key(&resolved))
    }

    fn exists(&self, path: &Path) -> bool {
        Self::exists(self, path)
    }

    fn symlink_exists(&self, path: &Path) -> bool {
        let state = self.state.borrow();
        resolve_memory_path(&state, path, false).is_ok_and(|resolved| {
            state.dirs.contains(&resolved)
                || state.files.contains_key(&resolved)
                || state.symlinks.contains_key(&resolved)
        })
    }

    fn read_dir(&self, dir: &Path) -> io::Result<Vec<DirEntryInfo>> {
        let state = self.state.borrow();
        let resolved = resolve_memory_path(&state, dir, true)?;
        if state.files.contains_key(&resolved) {
            return Err(io::Error::new(
                io::ErrorKind::NotADirectory,
                format!("not a directory: {}", dir.display()),
            ));
        }
        if !state.dirs.contains(&resolved) {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("directory not found: {}", dir.display()),
            ));
        }
        if state.unreadable_dirs.contains(&resolved) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("permission denied: {}", dir.display()),
            ));
        }

        let mut names = BTreeSet::new();
        for p in state
            .dirs
            .iter()
            .chain(state.files.keys())
            .chain(state.symlinks.keys())
        {
            if p != &resolved
                && p.parent() == Some(resolved.as_path())
                && let Some(name) = p.file_name()
            {
                names.insert(name.to_os_string());
            }
        }

        let entries = names
            .into_iter()
            .map(|name| {
                let entry_path = dir.join(&name);
                let logical_child = resolved.join(&name);
                let is_dir = resolve_memory_path(&state, &logical_child, true)
                    .is_ok_and(|target| state.dirs.contains(&target));
                DirEntryInfo {
                    path: entry_path,
                    name: name.to_string_lossy().into_owned(),
                    is_dir,
                }
            })
            .collect();
        Ok(entries)
    }

    fn read_to_string(&self, path: &Path) -> io::Result<String> {
        let state = self.state.borrow();
        let resolved = resolve_memory_path(&state, path, true)?;
        if state.dirs.contains(&resolved) {
            return Err(io::Error::new(
                io::ErrorKind::IsADirectory,
                format!("is a directory: {}", path.display()),
            ));
        }
        state.files.get(&resolved).cloned().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("file not found: {}", path.display()),
            )
        })
    }

    fn write_atomic(&self, path: &Path, content: &str) -> io::Result<()> {
        let mut state = self.state.borrow_mut();
        let resolved = resolve_memory_path(&state, path, true)?;
        if state.dirs.contains(&resolved) {
            return Err(io::Error::new(
                io::ErrorKind::IsADirectory,
                format!("is a directory: {}", path.display()),
            ));
        }
        if let Some(parent) = resolved.parent()
            && !parent.as_os_str().is_empty()
            && !state.dirs.contains(parent)
        {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("parent directory not found: {}", parent.display()),
            ));
        }
        state.files.insert(resolved, content.to_string());
        Ok(())
    }
}

#[cfg(test)]
pub struct TempDir(PathBuf);

#[cfg(test)]
impl TempDir {
    pub fn new(label: &str) -> Self {
        static TEMP_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);
        let seq = TEMP_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "tuixt-{label}-{}-{nanos}-{seq}",
            std::process::id(),
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

#[cfg(test)]
impl std::ops::Deref for TempDir {
    type Target = Path;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[cfg(test)]
impl AsRef<Path> for TempDir {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

#[cfg(test)]
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_fs_read_write_dir_and_canonicalize() {
        let fs = MemoryFs::with_cwd("/workspace");
        assert_eq!(fs.current_dir().unwrap(), PathBuf::from("/workspace"));
        assert!(fs.is_dir(Path::new("/workspace")));

        fs.add_file("src/main.rs", "fn main() {}\n");
        assert!(fs.exists("src/main.rs"));
        assert!(fs.symlink_exists(Path::new("src/main.rs")));
        assert!(fs.is_dir(Path::new("src")));
        assert!(!fs.is_dir(Path::new("src/main.rs")));
        assert_eq!(
            fs.read_to_string(Path::new("src/main.rs")).unwrap(),
            "fn main() {}\n"
        );
        assert_eq!(
            fs.canonicalize(Path::new("./src/../src/main.rs")).unwrap(),
            PathBuf::from("/workspace/src/main.rs")
        );

        let entries = fs.read_dir(Path::new("/workspace")).unwrap();
        assert_eq!(
            entries,
            vec![DirEntryInfo {
                path: PathBuf::from("/workspace/src"),
                name: "src".to_string(),
                is_dir: true,
            }]
        );

        fs.write_atomic(Path::new("/workspace/src/lib.rs"), "pub fn ok() {}\n")
            .unwrap();
        assert_eq!(
            fs.read_file("/workspace/src/lib.rs").as_deref(),
            Some("pub fn ok() {}\n")
        );

        let missing_parent = fs.write_atomic(Path::new("/workspace/nope/file.rs"), "x");
        assert_eq!(missing_parent.unwrap_err().kind(), io::ErrorKind::NotFound);
        let dir_write = fs.write_atomic(Path::new("/workspace/src"), "x");
        assert_eq!(dir_write.unwrap_err().kind(), io::ErrorKind::IsADirectory);
    }

    #[test]
    fn memory_fs_symlinks_and_dangling_targets() {
        let fs = MemoryFs::with_cwd("/ws");
        fs.add_file("/ws/real/file.txt", "real");
        fs.add_symlink("/ws/link_dir", "real");
        fs.add_symlink("/ws/dangling", "missing.txt");
        fs.add_symlink("/ws/loop_a", "loop_b");
        fs.add_symlink("/ws/loop_b", "loop_a");

        assert!(fs.is_dir(Path::new("/ws/link_dir")));
        assert_eq!(
            fs.canonicalize(Path::new("/ws/link_dir/file.txt")).unwrap(),
            PathBuf::from("/ws/real/file.txt")
        );
        assert_eq!(
            fs.read_to_string(Path::new("/ws/link_dir/file.txt"))
                .unwrap(),
            "real"
        );

        assert!(fs.symlink_exists(Path::new("/ws/dangling")));
        assert!(!fs.exists("/ws/dangling"));
        assert!(!fs.is_dir(Path::new("/ws/dangling")));
        assert_eq!(
            fs.canonicalize(Path::new("/ws/dangling"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );

        // Writing through a dangling symlink creates its target while preserving the link.
        fs.write_atomic(Path::new("/ws/dangling"), "created")
            .unwrap();
        assert_eq!(fs.read_file("/ws/missing.txt").as_deref(), Some("created"));
        assert_eq!(fs.read_file("/ws/dangling").as_deref(), Some("created"));

        // Symlink cycles terminate with an error instead of recursing forever.
        assert!(fs.canonicalize(Path::new("/ws/loop_a")).is_err());
        assert!(fs.write_atomic(Path::new("/ws/loop_a"), "x").is_err());
    }

    #[test]
    fn memory_fs_is_file_and_exists_cover_all_entry_kinds() {
        let mem = MemoryFs::with_cwd("/ws");
        mem.add_dir("/ws/dir");
        mem.add_file("/ws/file.txt", "hello");
        mem.add_symlink("/ws/link_file", "file.txt");
        mem.add_symlink("/ws/link_dir", "dir");
        mem.add_symlink("/ws/dangling", "nope.txt");
        mem.add_symlink("/ws/loop_a", "loop_b");
        mem.add_symlink("/ws/loop_b", "loop_a");

        let fs: &dyn WorkspaceFs = &mem;

        // Regular file
        assert!(fs.is_file(Path::new("/ws/file.txt")));
        assert!(fs.is_file(Path::new("file.txt")));
        assert!(fs.exists(Path::new("/ws/file.txt")));
        assert!(!fs.is_dir(Path::new("/ws/file.txt")));

        // Directory
        assert!(!fs.is_file(Path::new("/ws/dir")));
        assert!(fs.exists(Path::new("/ws/dir")));
        assert!(fs.is_dir(Path::new("/ws/dir")));

        // Symlink to regular file
        assert!(fs.is_file(Path::new("/ws/link_file")));
        assert!(fs.exists(Path::new("/ws/link_file")));
        assert!(!fs.is_dir(Path::new("/ws/link_file")));

        // Symlink to directory
        assert!(!fs.is_file(Path::new("/ws/link_dir")));
        assert!(fs.exists(Path::new("/ws/link_dir")));
        assert!(fs.is_dir(Path::new("/ws/link_dir")));

        // Dangling symlink
        assert!(!fs.is_file(Path::new("/ws/dangling")));
        assert!(!fs.exists(Path::new("/ws/dangling")));
        assert!(!fs.is_dir(Path::new("/ws/dangling")));
        assert!(fs.symlink_exists(Path::new("/ws/dangling")));

        // Missing path
        assert!(!fs.is_file(Path::new("/ws/missing.txt")));
        assert!(!fs.exists(Path::new("/ws/missing.txt")));
        assert!(!fs.is_dir(Path::new("/ws/missing.txt")));
        assert!(!fs.symlink_exists(Path::new("/ws/missing.txt")));

        // Symlink cycle
        assert!(!fs.is_file(Path::new("/ws/loop_a")));
        assert!(!fs.exists(Path::new("/ws/loop_a")));
        assert!(!fs.is_dir(Path::new("/ws/loop_a")));
        assert!(fs.symlink_exists(Path::new("/ws/loop_a")));
    }

    #[cfg(unix)]
    #[test]
    fn real_fs_write_atomic_preserves_symlinks_and_permissions() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let dir = TempDir::new("real-fs-atomic");
        let real_dir = dir.join("real");
        fs::create_dir_all(&real_dir).unwrap();

        let secret = dir.join("secret.txt");
        fs::write(&secret, "old\n").unwrap();
        fs::set_permissions(&secret, fs::Permissions::from_mode(0o600)).unwrap();

        let target = real_dir.join("target.txt");
        fs::write(&target, "before\n").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o750)).unwrap();

        let link = dir.join("link.txt");
        symlink(&target, &link).unwrap();

        let dangling = dir.join("dangling.txt");
        let dangling_target = real_dir.join("created.txt");
        symlink(&dangling_target, &dangling).unwrap();

        let real_fs = RealFs;
        real_fs.write_atomic(&secret, "new secret\n").unwrap();
        assert_eq!(fs::read_to_string(&secret).unwrap(), "new secret\n");
        assert_eq!(
            fs::metadata(&secret).unwrap().permissions().mode() & 0o777,
            0o600
        );

        real_fs.write_atomic(&link, "via link\n").unwrap();
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_to_string(&target).unwrap(), "via link\n");
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o750
        );

        real_fs.write_atomic(&dangling, "dangling ok\n").unwrap();
        assert!(
            fs::symlink_metadata(&dangling)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            fs::read_to_string(&dangling_target).unwrap(),
            "dangling ok\n"
        );
    }
}
