use std::collections::VecDeque;
use std::fs::File;
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

use sl_protocol::{validate_relative_segments, DirEntry, SkippedEntry};

use crate::publish::{path_within_root, AuthorizedDirHandle};
use crate::TransferError;

/// Result of recursively walking an authorized directory using handle-bound traversal.
#[derive(Debug)]
pub struct FolderWalkResult {
    pub root_folder_name: String,
    pub dirs: Vec<Vec<String>>,
    pub files: Vec<(Vec<String>, File, u64)>,
    pub skipped: Vec<SkippedEntry>,
}

#[derive(Clone, Debug)]
struct RootEntry {
    raw: PathBuf,
    canonical: PathBuf,
}

/// Enforces explicit `allowed_roots` confinement using handle-based safe-open traversal
/// consistently across `list_dir`, `open_authorized_regular_file`, `open_authorized_dir_handle`,
/// and `walk_authorized_folder`.
#[derive(Clone, Debug)]
pub struct AllowedRootsPolicy {
    roots: Vec<RootEntry>,
    canonical_roots: Vec<PathBuf>,
    default_receive: RootEntry,
}

impl AllowedRootsPolicy {
    pub fn new(
        roots: Vec<PathBuf>,
        default_receive_dir: PathBuf,
    ) -> Result<Self, TransferError> {
        let mut root_entries = Vec::with_capacity(roots.len());
        let mut canonical_roots = Vec::with_capacity(roots.len());

        for raw in roots {
            let canonical = std::fs::canonicalize(&raw)?;
            if !std::fs::metadata(&canonical)?.is_dir() {
                return Err(TransferError::InvalidPath(format!(
                    "allowed root is not a directory: {}",
                    raw.display()
                )));
            }
            canonical_roots.push(canonical.clone());
            root_entries.push(RootEntry { raw, canonical });
        }

        if !default_receive_dir.exists() {
            std::fs::create_dir_all(&default_receive_dir)?;
        }
        let recv_canonical = std::fs::canonicalize(&default_receive_dir)?;
        if !std::fs::metadata(&recv_canonical)?.is_dir() {
            return Err(TransferError::InvalidPath(format!(
                "default receive dir is not a directory: {}",
                default_receive_dir.display()
            )));
        }

        Ok(Self {
            roots: root_entries,
            canonical_roots,
            default_receive: RootEntry {
                raw: default_receive_dir,
                canonical: recv_canonical,
            },
        })
    }

    pub fn allowed_roots(&self) -> &[PathBuf] {
        &self.canonical_roots
    }

    pub fn default_receive_dir(&self) -> &Path {
        &self.default_receive.canonical
    }

    /// List entries inside an authorized directory, or return the configured `allowed_roots`
    /// shortcut entries when `path` is `None`.
    pub fn list_dir(&self, path: Option<&str>) -> Result<(String, Vec<DirEntry>), TransferError> {
        let Some(raw_path) = path.filter(|s| !s.trim().is_empty()) else {
            let mut root_entries = Vec::with_capacity(self.canonical_roots.len());
            for root in &self.canonical_roots {
                let meta = std::fs::metadata(root)?;
                let display = display_path(root);
                let name = root
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(str::to_string)
                    .unwrap_or_else(|| display.clone());
                root_entries.push(DirEntry {
                    name,
                    path: display,
                    is_dir: true,
                    size: 0,
                    modified_unix: modified_unix_secs(&meta),
                });
            }
            return Ok((String::new(), root_entries));
        };

        let dir_handle = self.resolve_authorized_dir(Path::new(raw_path), false)?;
        let names = dir_handle.read_child_names()?;
        let mut entries = Vec::new();

        for name in names {
            if name == ".screenlink-staging" {
                continue;
            }
            match dir_handle.open_existing_child_dir(&name) {
                Ok(child_dir) => {
                    if let Ok(meta) = std::fs::symlink_metadata(child_dir.path()) {
                        if meta.is_dir() && !meta.file_type().is_symlink() {
                            entries.push(DirEntry {
                                name,
                                path: display_path(child_dir.path()),
                                is_dir: true,
                                size: 0,
                                modified_unix: modified_unix_secs(&meta),
                            });
                        }
                    }
                }
                Err(TransferError::SymlinkRejected(_)) | Err(TransferError::BoundaryEscape(_)) => {
                    // Never expose symlink/reparse entries in directory listings.
                    continue;
                }
                Err(_) => {
                    if let Ok(file) = dir_handle.open_existing_child_regular_file(&name) {
                        if let Ok(meta) = file.metadata() {
                            if meta.is_file() {
                                entries.push(DirEntry {
                                    name: name.clone(),
                                    path: display_path(&dir_handle.path().join(&name)),
                                    is_dir: false,
                                    size: meta.len(),
                                    modified_unix: modified_unix_secs(&meta),
                                });
                            }
                        }
                    }
                }
            }
        }

        entries.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| a.name.cmp(&b.name)));
        Ok((display_path(dir_handle.path()), entries))
    }

    /// Open a regular file strictly inside `allowed_roots` via handle-bound segment traversal
    /// without following symlinks and without blocking on FIFOs.
    pub fn open_authorized_regular_file(&self, path: &Path) -> Result<File, TransferError> {
        let (root_canonical, segments) = self.match_root_and_segments(path, false)?;
        if segments.is_empty() {
            return Err(TransferError::NonRegularFile(format!(
                "path points to a root directory, not a regular file: {}",
                path.display()
            )));
        }

        let mut dir_handle = AuthorizedDirHandle::open_root(&root_canonical)?;
        for seg in &segments[..segments.len() - 1] {
            dir_handle = dir_handle.open_existing_child_dir(seg)?;
        }
        let file_name = &segments[segments.len() - 1];
        dir_handle.open_existing_child_regular_file(file_name)
    }

    /// Open a pinned [`AuthorizedDirHandle`] for `target_dir`, or for `default_receive_dir`
    /// when `target_dir` is `None`.
    pub fn open_authorized_dir_handle(
        &self,
        target_dir: Option<&str>,
    ) -> Result<AuthorizedDirHandle, TransferError> {
        match target_dir.filter(|s| !s.trim().is_empty()) {
            None => AuthorizedDirHandle::open_root(&self.default_receive.canonical),
            Some(dir) => self.resolve_authorized_dir(Path::new(dir), true),
        }
    }

    /// Recursively walk an authorized directory via handle-bound safe opens, preserving nested
    /// empty directories, returning already-opened handle-verified regular files, and recording
    /// symlinks / non-regular / invalid entries in `skipped`.
    pub fn walk_authorized_folder(
        &self,
        root_folder: &Path,
    ) -> Result<FolderWalkResult, TransferError> {
        let root_handle = self.resolve_authorized_dir(root_folder, false)?;
        let root_folder_name = root_handle
            .path()
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| {
                TransferError::InvalidPath(format!(
                    "cannot determine UTF-8 folder name for {}",
                    root_folder.display()
                ))
            })?
            .to_string();
        validate_relative_segments(std::slice::from_ref(&root_folder_name))?;

        let mut dirs = Vec::new();
        let mut files = Vec::new();
        let mut skipped = Vec::new();
        let mut queue = VecDeque::new();
        queue.push_back((Vec::<String>::new(), root_handle));

        while let Some((prefix, current_dir)) = queue.pop_front() {
            let names = current_dir.read_child_names()?;
            for name in names {
                if name == ".screenlink-staging" {
                    continue;
                }
                let mut rel_segments = prefix.clone();
                rel_segments.push(name.clone());
                let rel_display = rel_segments.join("/");

                if let Err(err) = validate_relative_segments(std::slice::from_ref(&name)) {
                    skipped.push(SkippedEntry {
                        relative_path: rel_display,
                        reason: err.to_string(),
                    });
                    continue;
                }

                match current_dir.open_existing_child_dir(&name) {
                    Ok(child_dir) => {
                        dirs.push(rel_segments.clone());
                        queue.push_back((rel_segments, child_dir));
                    }
                    Err(TransferError::SymlinkRejected(_)) => {
                        skipped.push(SkippedEntry {
                            relative_path: rel_display,
                            reason: "symlink or reparse point skipped".to_string(),
                        });
                    }
                    Err(TransferError::BoundaryEscape(_)) => {
                        skipped.push(SkippedEntry {
                            relative_path: rel_display,
                            reason: "directory redirected outside allowed root".to_string(),
                        });
                    }
                    Err(_) => match current_dir.open_existing_child_regular_file(&name) {
                        Ok(file) => match file.metadata() {
                            Ok(meta) if meta.is_file() => {
                                files.push((rel_segments, file, meta.len()));
                            }
                            Ok(_) => {
                                skipped.push(SkippedEntry {
                                    relative_path: rel_display,
                                    reason: "non-regular file skipped".to_string(),
                                });
                            }
                            Err(err) => {
                                skipped.push(SkippedEntry {
                                    relative_path: rel_display,
                                    reason: err.to_string(),
                                });
                            }
                        },
                        Err(TransferError::SymlinkRejected(_)) => {
                            skipped.push(SkippedEntry {
                                relative_path: rel_display,
                                reason: "symlink or reparse point skipped".to_string(),
                            });
                        }
                        Err(TransferError::NonRegularFile(_)) => {
                            skipped.push(SkippedEntry {
                                relative_path: rel_display,
                                reason: "non-regular file skipped".to_string(),
                            });
                        }
                        Err(err) => {
                            skipped.push(SkippedEntry {
                                relative_path: rel_display,
                                reason: err.to_string(),
                            });
                        }
                    },
                }
            }
        }

        Ok(FolderWalkResult {
            root_folder_name,
            dirs,
            files,
            skipped,
        })
    }

    fn resolve_authorized_dir(
        &self,
        path: &Path,
        include_default_receive: bool,
    ) -> Result<AuthorizedDirHandle, TransferError> {
        let (root_canonical, segments) =
            self.match_root_and_segments(path, include_default_receive)?;
        let mut handle = AuthorizedDirHandle::open_root(&root_canonical)?;
        for seg in &segments {
            handle = handle.open_existing_child_dir(seg)?;
        }
        Ok(handle)
    }

    fn match_root_and_segments(
        &self,
        path: &Path,
        include_default_receive: bool,
    ) -> Result<(PathBuf, Vec<String>), TransferError> {
        if path.as_os_str().is_empty() {
            return Err(TransferError::InvalidPath("path must not be empty".into()));
        }
        if path.to_string_lossy().contains('\0') {
            return Err(TransferError::InvalidPath(
                "path contains interior NUL byte".into(),
            ));
        }

        // Reject any `..` traversal component unconditionally before root matching.
        for comp in path.components() {
            if matches!(comp, Component::ParentDir) {
                return Err(TransferError::InvalidPath(format!(
                    "parent traversal '..' rejected: {}",
                    path.display()
                )));
            }
        }

        if !path.is_absolute() {
            return Err(TransferError::UnauthorizedPath(format!(
                "relative path is outside allowed roots: {}",
                path.display()
            )));
        }

        let mut candidates: Vec<&RootEntry> = self.roots.iter().collect();
        if include_default_receive {
            candidates.push(&self.default_receive);
        }

        // Select the most specific matching allowed root (comparing against both canonical and
        // original raw root so OS aliases like macOS `/var` -> `/private/var` or Windows non-`\\?\`
        // paths match cleanly without ever following untrusted symlinks in the relative suffix).
        let mut best_match: Option<(usize, PathBuf, Vec<String>)> = None;

        for entry in candidates {
            for root_base in [&entry.canonical, &entry.raw] {
                if path_within_root(path, root_base) {
                    if let Some(rel_segments) = extract_relative_segments(path, root_base) {
                        let depth = root_base.components().count();
                        let replace = best_match
                            .as_ref()
                            .is_none_or(|(best_depth, _, _)| depth > *best_depth);
                        if replace {
                            best_match = Some((depth, entry.canonical.clone(), rel_segments));
                        }
                    }
                }
            }
        }

        best_match
            .map(|(_, canonical_root, segs)| (canonical_root, segs))
            .ok_or_else(|| TransferError::UnauthorizedPath(path.display().to_string()))
    }
}

fn extract_relative_segments(target: &Path, base: &Path) -> Option<Vec<String>> {
    let base_count = base
        .components()
        .filter(|c| !matches!(c, Component::CurDir))
        .count();
    let target_comps: Vec<Component<'_>> = target
        .components()
        .filter(|c| !matches!(c, Component::CurDir))
        .collect();
    if target_comps.len() < base_count {
        return None;
    }

    let mut segments = Vec::with_capacity(target_comps.len() - base_count);
    for comp in &target_comps[base_count..] {
        match comp {
            Component::Normal(os) => {
                let s = os.to_str()?;
                if s.is_empty() || s == "." || s == ".." {
                    return None;
                }
                segments.push(s.to_string());
            }
            _ => return None,
        }
    }
    Some(segments)
}

fn modified_unix_secs(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn display_path(path: &Path) -> String {
    let s = path.to_string_lossy();
    #[cfg(windows)]
    {
        if let Some(unc) = s.strip_prefix(r"\\?\UNC\") {
            return format!(r"\\{unc}");
        }
        if let Some(stripped) = s.strip_prefix(r"\\?\") {
            return stripped.to_string();
        }
    }
    s.into_owned()
}
