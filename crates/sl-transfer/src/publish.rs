use std::fs::File;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use sl_protocol::validate_relative_segments;

use crate::TransferError;

const MAX_COLLISION_SUFFIX: u32 = 999;

/// Build candidate filename for attempt `0..=999` (`name.ext`, `name (1).ext`, ..., `name (999).ext`).
pub(crate) fn candidate_file_name(file_name: &str, attempt: u32) -> String {
    if attempt == 0 {
        return file_name.to_string();
    }
    let path = Path::new(file_name);
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(file_name);
    match path.extension().and_then(|e| e.to_str()) {
        Some(ext) if !ext.is_empty() => format!("{stem} ({attempt}).{ext}"),
        _ => format!("{stem} ({attempt})"),
    }
}

/// Build candidate directory name for attempt `0..=999` (`dir`, `dir (1)`, ..., `dir (999)`).
pub(crate) fn candidate_dir_name(dir_name: &str, attempt: u32) -> String {
    if attempt == 0 {
        dir_name.to_string()
    } else {
        format!("{dir_name} ({attempt})")
    }
}

/// Normalize path components for boundary comparison.
/// On Windows, strips extended-length `\\?\` prefix noise when comparing raw vs canonical,
/// and compares components case-insensitively on Windows (exact on Unix).
pub(crate) fn path_within_root(candidate: &Path, root: &Path) -> bool {
    let cand_comps = normalized_components(candidate);
    let root_comps = normalized_components(root);
    if cand_comps.len() < root_comps.len() || root_comps.is_empty() {
        return false;
    }
    cand_comps
        .iter()
        .zip(root_comps.iter())
        .all(|(a, b)| component_eq(a, b))
}

pub(crate) fn paths_equivalent(a: &Path, b: &Path) -> bool {
    let a_comps = normalized_components(a);
    let b_comps = normalized_components(b);
    a_comps.len() == b_comps.len()
        && a_comps
            .iter()
            .zip(b_comps.iter())
            .all(|(x, y)| component_eq(x, y))
}

#[derive(Debug, Clone)]
enum NormComp {
    Prefix(String),
    Root,
    Normal(String),
}

fn normalized_components(path: &Path) -> Vec<NormComp> {
    let mut out = Vec::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => {
                let raw = p.as_os_str().to_string_lossy();
                let stripped = raw
                    .strip_prefix(r"\\?\UNC\")
                    .map(|rest| format!(r"\\{rest}"))
                    .or_else(|| raw.strip_prefix(r"\\?\").map(str::to_string))
                    .unwrap_or_else(|| raw.into_owned());
                out.push(NormComp::Prefix(stripped));
            }
            Component::RootDir => out.push(NormComp::Root),
            Component::CurDir => {}
            Component::ParentDir => out.push(NormComp::Normal("..".to_string())),
            Component::Normal(s) => out.push(NormComp::Normal(s.to_string_lossy().into_owned())),
        }
    }
    out
}

fn component_eq(a: &NormComp, b: &NormComp) -> bool {
    match (a, b) {
        (NormComp::Root, NormComp::Root) => true,
        (NormComp::Prefix(x), NormComp::Prefix(y)) | (NormComp::Normal(x), NormComp::Normal(y)) => {
            #[cfg(windows)]
            {
                x.eq_ignore_ascii_case(y) || x.to_lowercase() == y.to_lowercase()
            }
            #[cfg(not(windows))]
            {
                x == y
            }
        }
        _ => false,
    }
}

/// Opaque handle pinning an authorized directory boundary using native OS directory handles.
///
/// Stays handle-bound through subdirectory creation, exclusive `.screenlink-<transfer_id>.slpart`
/// staging, atomic no-replace publication, and cleanup without falling back to unverified path strings.
#[derive(Clone, Debug)]
pub struct AuthorizedDirHandle {
    root_canonical: PathBuf,
    dir_path: PathBuf,
    inner: Arc<platform::PlatformDirHandle>,
}

/// Exclusive staging file bound to an [`AuthorizedDirHandle`].
///
/// Automatically cleans up the underlying `.slpart` file via handle-bound deletion if dropped
/// before successful publication.
#[derive(Debug)]
pub struct StagedFile {
    transfer_id: u64,
    file: Option<File>,
    inner: platform::PlatformStagedMeta,
    armed: bool,
}

impl StagedFile {
    pub fn transfer_id(&self) -> u64 {
        self.transfer_id
    }

    pub fn write_all(&mut self, buf: &[u8]) -> Result<(), TransferError> {
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| TransferError::InvalidState("staged file handle already closed".into()))?;
        file.write_all(buf)?;
        Ok(())
    }

    pub fn sync_all(&self) -> Result<(), TransferError> {
        let file = self
            .file
            .as_ref()
            .ok_or_else(|| TransferError::InvalidState("staged file handle already closed".into()))?;
        file.sync_all()?;
        Ok(())
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        if self.armed {
            platform::cleanup_staged_on_drop(self);
            self.armed = false;
        }
    }
}

impl AuthorizedDirHandle {
    pub fn path(&self) -> &Path {
        &self.dir_path
    }

    pub fn root_canonical(&self) -> &Path {
        &self.root_canonical
    }

    /// Open a pinned root directory handle (validating that `dir` exists, is not a symlink/reparse
    /// point, and resolving its canonical path).
    pub(crate) fn open_root(dir: &Path) -> Result<Self, TransferError> {
        let canonical = std::fs::canonicalize(dir)?;
        let (handle, verified_path) = platform::open_dir_handle_no_follow(&canonical, &canonical)?;
        if !paths_equivalent(&verified_path, &canonical) {
            return Err(TransferError::BoundaryEscape(format!(
                "root path drifted during open: expected {}, got {}",
                canonical.display(),
                verified_path.display()
            )));
        }
        Ok(Self {
            root_canonical: verified_path.clone(),
            dir_path: verified_path,
            inner: Arc::new(handle),
        })
    }

    /// Verify that the underlying OS handle is still bound to `dir_path` within `root_canonical`.
    pub(crate) fn verify_still_bound(&self) -> Result<(), TransferError> {
        platform::verify_dir_bound(&self.inner, &self.dir_path, &self.root_canonical)
    }

    /// Open an existing immediate child directory safely without following symlinks/reparse points.
    pub(crate) fn open_existing_child_dir(&self, segment: &str) -> Result<Self, TransferError> {
        if segment.is_empty()
            || segment == "."
            || segment == ".."
            || segment.contains('/')
            || segment.contains('\\')
            || segment.contains('\0')
        {
            return Err(TransferError::InvalidPath(format!(
                "invalid directory segment: {segment:?}"
            )));
        }
        self.verify_still_bound()?;
        let (child_handle, child_path) =
            platform::open_existing_child_dir(&self.inner, &self.dir_path, segment, &self.root_canonical)?;
        Ok(Self {
            root_canonical: self.root_canonical.clone(),
            dir_path: child_path,
            inner: Arc::new(child_handle),
        })
    }

    /// Open an existing immediate child regular file safely without following symlinks/reparse
    /// points and without blocking on FIFOs.
    pub(crate) fn open_existing_child_regular_file(
        &self,
        segment: &str,
    ) -> Result<File, TransferError> {
        if segment.is_empty()
            || segment == "."
            || segment == ".."
            || segment.contains('/')
            || segment.contains('\\')
            || segment.contains('\0')
        {
            return Err(TransferError::InvalidPath(format!(
                "invalid file segment: {segment:?}"
            )));
        }
        self.verify_still_bound()?;
        platform::open_existing_child_regular_file(
            &self.inner,
            &self.dir_path,
            segment,
            &self.root_canonical,
        )
    }

    /// Read immediate child entry names from this handle-bound directory.
    pub(crate) fn read_child_names(&self) -> Result<Vec<String>, TransferError> {
        self.verify_still_bound()?;
        platform::read_child_names(&self.inner, &self.dir_path)
    }

    /// Walk `segments` segment-by-segment checking [`validate_relative_segments`], creating missing
    /// directories without following existing symlinks, and rejecting any component redirected
    /// outside `root_canonical`.
    pub fn open_subdir_safe(&self, segments: &[String]) -> Result<AuthorizedDirHandle, TransferError> {
        validate_relative_segments(segments)?;
        self.verify_still_bound()?;

        let mut current = self.clone();
        for seg in segments {
            current.verify_still_bound()?;
            let (next_handle, next_path) = platform::open_or_create_child_dir(
                &current.inner,
                &current.dir_path,
                seg,
                &self.root_canonical,
            )?;
            current = AuthorizedDirHandle {
                root_canonical: self.root_canonical.clone(),
                dir_path: next_path,
                inner: Arc::new(next_handle),
            };
        }
        Ok(current)
    }

    /// Atomically create a collision-safe child directory (`folder`, `folder (1)`, ..., `folder (999)`)
    /// inside this pinned directory without following symlinks.
    pub fn create_collision_safe_subdir(
        &self,
        folder_name: &str,
    ) -> Result<AuthorizedDirHandle, TransferError> {
        validate_relative_segments(&[folder_name.to_string()])?;
        self.verify_still_bound()?;

        for attempt in 0..=MAX_COLLISION_SUFFIX {
            let candidate = candidate_dir_name(folder_name, attempt);
            match platform::create_exclusive_child_dir(
                &self.inner,
                &self.dir_path,
                &candidate,
                &self.root_canonical,
            ) {
                Ok((child_handle, child_path)) => {
                    return Ok(AuthorizedDirHandle {
                        root_canonical: self.root_canonical.clone(),
                        dir_path: child_path,
                        inner: Arc::new(child_handle),
                    });
                }
                Err(TransferError::Io(err)) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                    continue;
                }
                Err(err) => return Err(err),
            }
        }

        Err(TransferError::PublishExhausted(folder_name.to_string()))
    }

    /// Create an exclusive `.screenlink-<transfer_id>.slpart` staging file bound to this directory handle.
    pub fn create_exclusive_staging(&self, transfer_id: u64) -> Result<StagedFile, TransferError> {
        self.verify_still_bound()?;
        platform::create_exclusive_staging(
            &self.inner,
            &self.dir_path,
            &self.root_canonical,
            transfer_id,
        )
    }

    /// Atomically publish `staged` into this directory without ever replacing an existing file.
    ///
    /// Retries suffixes `name (1).ext` .. `name (999).ext` on `AlreadyExists`. Deletes staging
    /// on failure (and unlinks staging entry after Unix `linkat`).
    pub fn publish_no_replace(
        &self,
        staged: StagedFile,
        file_name: &str,
    ) -> Result<PathBuf, TransferError> {
        validate_relative_segments(&[file_name.to_string()])?;
        self.verify_still_bound()?;
        platform::publish_no_replace(
            &self.inner,
            &self.dir_path,
            &self.root_canonical,
            staged,
            file_name,
        )
    }

    /// Explicitly delete a staging file via its handle-bound cleanup path.
    pub fn remove_staging(&self, mut staged: StagedFile) {
        if staged.armed {
            platform::cleanup_staged_on_drop(&mut staged);
            staged.disarm();
        }
    }
}

#[cfg(windows)]
mod platform {
    use std::ffi::c_void;
    use std::fs::File;
    use std::io::ErrorKind;
    use std::mem::{offset_of, size_of};
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::path::{Path, PathBuf};

    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{
        BOOLEAN, ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS, ERROR_INVALID_FUNCTION,
        ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED, GENERIC_READ, GENERIC_WRITE, HANDLE,
        WIN32_ERROR,
    };
    use windows::Win32::Storage::FileSystem::{
        CreateDirectoryW, CreateFileW, FileBasicInfo, FileDispositionInfo, FileRenameInfo,
        GetFileInformationByHandleEx, GetFileType, GetFinalPathNameByHandleW,
        SetFileInformationByHandle, CREATE_NEW, DELETE, FILE_ATTRIBUTE_DIRECTORY,
        FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT, FILE_BASIC_INFO,
        FILE_DISPOSITION_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_FLAG_SEQUENTIAL_SCAN, FILE_LIST_DIRECTORY, FILE_NAME_NORMALIZED, FILE_READ_ATTRIBUTES,
        FILE_READ_DATA, FILE_RENAME_INFO, FILE_SHARE_DELETE, FILE_SHARE_MODE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, FILE_TRAVERSE, FILE_TYPE_DISK, GETFINALPATHNAMEBYHANDLE_FLAGS,
        OPEN_EXISTING, SYNCHRONIZE, VOLUME_NAME_DOS,
    };

    use super::{
        candidate_file_name, path_within_root, paths_equivalent, StagedFile, MAX_COLLISION_SUFFIX,
    };
    use crate::TransferError;

    #[derive(Debug)]
    pub(crate) struct PlatformDirHandle {
        handle: OwnedHandle,
    }

    impl PlatformDirHandle {
        fn raw(&self) -> HANDLE {
            HANDLE(self.handle.as_raw_handle())
        }
    }

    #[derive(Debug)]
    pub(crate) struct PlatformStagedMeta {
        staging_path: PathBuf,
    }

    fn to_wide_null(path: &Path) -> Vec<u16> {
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    fn win_err_to_io(err: windows::core::Error) -> std::io::Error {
        if let Some(code) = WIN32_ERROR::from_error(&err) {
            std::io::Error::from_raw_os_error(code.0 as i32)
        } else {
            std::io::Error::other(err.to_string())
        }
    }

    fn query_basic_info(handle: HANDLE) -> Result<FILE_BASIC_INFO, TransferError> {
        let mut info = FILE_BASIC_INFO::default();
        // SAFETY: `info` is a properly sized, aligned stack buffer for `FileBasicInfo`.
        unsafe {
            GetFileInformationByHandleEx(
                handle,
                FileBasicInfo,
                (&mut info as *mut FILE_BASIC_INFO).cast::<c_void>(),
                size_of::<FILE_BASIC_INFO>() as u32,
            )
            .map_err(win_err_to_io)?;
        }
        Ok(info)
    }

    fn final_path_from_handle(handle: HANDLE) -> Result<PathBuf, TransferError> {
        let flags = GETFINALPATHNAMEBYHANDLE_FLAGS(VOLUME_NAME_DOS.0 | FILE_NAME_NORMALIZED.0);
        let mut buf = vec![0u16; 512];
        loop {
            // SAFETY: `buf` is valid writable UTF-16 storage for the duration of the Win32 call.
            let len = unsafe { GetFinalPathNameByHandleW(handle, &mut buf, flags) };
            if len == 0 {
                return Err(TransferError::Io(std::io::Error::last_os_error()));
            }
            let len = len as usize;
            if len < buf.len() {
                let os = std::ffi::OsString::from_wide(&buf[..len]);
                return Ok(PathBuf::from(os));
            }
            buf.resize(len + 1, 0);
        }
    }

    fn mark_handle_delete_on_close(handle: HANDLE) {
        let disp = FILE_DISPOSITION_INFO {
            DeleteFile: BOOLEAN(1),
        };
        // SAFETY: `disp` is valid for the duration of the `SetFileInformationByHandle` call.
        let _ = unsafe {
            SetFileInformationByHandle(
                handle,
                FileDispositionInfo,
                (&disp as *const FILE_DISPOSITION_INFO).cast::<c_void>(),
                size_of::<FILE_DISPOSITION_INFO>() as u32,
            )
        };
    }

    pub(crate) fn open_dir_handle_no_follow(
        path: &Path,
        root_canonical: &Path,
    ) -> Result<(PlatformDirHandle, PathBuf), TransferError> {
        let wide = to_wide_null(path);
        // SAFETY: `wide` is a valid NUL-terminated UTF-16 path.
        let raw = unsafe {
            CreateFileW(
                PCWSTR(wide.as_ptr()),
                (FILE_LIST_DIRECTORY | FILE_TRAVERSE | FILE_READ_ATTRIBUTES | SYNCHRONIZE).0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                None,
            )
            .map_err(win_err_to_io)?
        };
        // SAFETY: `CreateFileW` returned a newly opened valid OS handle.
        let owned = unsafe { OwnedHandle::from_raw_handle(raw.0) };
        let h = HANDLE(owned.as_raw_handle());

        let basic = query_basic_info(h)?;
        if (basic.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
            return Err(TransferError::SymlinkRejected(path.display().to_string()));
        }
        if (basic.FileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) == 0 {
            return Err(TransferError::InvalidPath(format!(
                "path is not a directory: {}",
                path.display()
            )));
        }

        let final_path = final_path_from_handle(h)?;
        if !path_within_root(&final_path, root_canonical) {
            return Err(TransferError::BoundaryEscape(format!(
                "directory {} resolves outside root {}",
                final_path.display(),
                root_canonical.display()
            )));
        }

        Ok((PlatformDirHandle { handle: owned }, final_path))
    }

    pub(crate) fn verify_dir_bound(
        dir: &PlatformDirHandle,
        expected_dir_path: &Path,
        root_canonical: &Path,
    ) -> Result<(), TransferError> {
        let h = dir.raw();
        let basic = query_basic_info(h)?;
        if (basic.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
            return Err(TransferError::SymlinkRejected(
                expected_dir_path.display().to_string(),
            ));
        }
        if (basic.FileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) == 0 {
            return Err(TransferError::BoundaryEscape(format!(
                "pinned handle is no longer a directory: {}",
                expected_dir_path.display()
            )));
        }
        let live_path = final_path_from_handle(h)?;
        if !path_within_root(&live_path, root_canonical) {
            return Err(TransferError::BoundaryEscape(format!(
                "pinned handle escaped root: {} outside {}",
                live_path.display(),
                root_canonical.display()
            )));
        }
        if !paths_equivalent(&live_path, expected_dir_path) {
            return Err(TransferError::BoundaryEscape(format!(
                "directory component was moved/redirected: expected {}, live handle at {}",
                expected_dir_path.display(),
                live_path.display()
            )));
        }
        Ok(())
    }

    pub(crate) fn open_existing_child_dir(
        parent: &PlatformDirHandle,
        parent_path: &Path,
        segment: &str,
        root_canonical: &Path,
    ) -> Result<(PlatformDirHandle, PathBuf), TransferError> {
        verify_dir_bound(parent, parent_path, root_canonical)?;
        let expected_child = parent_path.join(segment);
        let (child_handle, final_path) = open_dir_handle_no_follow(&expected_child, root_canonical)?;
        if !paths_equivalent(&final_path, &expected_child) {
            return Err(TransferError::BoundaryEscape(format!(
                "child directory {} resolved unexpectedly to {}",
                expected_child.display(),
                final_path.display()
            )));
        }
        Ok((child_handle, final_path))
    }

    pub(crate) fn open_or_create_child_dir(
        parent: &PlatformDirHandle,
        parent_path: &Path,
        segment: &str,
        root_canonical: &Path,
    ) -> Result<(PlatformDirHandle, PathBuf), TransferError> {
        verify_dir_bound(parent, parent_path, root_canonical)?;
        let expected_child = parent_path.join(segment);
        match open_dir_handle_no_follow(&expected_child, root_canonical) {
            Ok((child, final_path)) => {
                if !paths_equivalent(&final_path, &expected_child) {
                    return Err(TransferError::BoundaryEscape(format!(
                        "subdir {} redirected to {}",
                        expected_child.display(),
                        final_path.display()
                    )));
                }
                Ok((child, final_path))
            }
            Err(TransferError::Io(err)) if err.kind() == ErrorKind::NotFound => {
                verify_dir_bound(parent, parent_path, root_canonical)?;
                let wide = to_wide_null(&expected_child);
                // SAFETY: `wide` is a valid NUL-terminated UTF-16 path.
                let created = unsafe { CreateDirectoryW(PCWSTR(wide.as_ptr()), None) };
                if let Err(err) = created {
                    let io_err = win_err_to_io(err);
                    if io_err.kind() != ErrorKind::AlreadyExists {
                        return Err(TransferError::Io(io_err));
                    }
                }
                let (child, final_path) = open_dir_handle_no_follow(&expected_child, root_canonical)?;
                if !paths_equivalent(&final_path, &expected_child) {
                    return Err(TransferError::BoundaryEscape(format!(
                        "created subdir {} redirected to {}",
                        expected_child.display(),
                        final_path.display()
                    )));
                }
                Ok((child, final_path))
            }
            Err(err) => Err(err),
        }
    }

    pub(crate) fn create_exclusive_child_dir(
        parent: &PlatformDirHandle,
        parent_path: &Path,
        segment: &str,
        root_canonical: &Path,
    ) -> Result<(PlatformDirHandle, PathBuf), TransferError> {
        verify_dir_bound(parent, parent_path, root_canonical)?;
        let expected_child = parent_path.join(segment);
        let wide = to_wide_null(&expected_child);
        // SAFETY: `wide` is a valid NUL-terminated UTF-16 path.
        unsafe {
            CreateDirectoryW(PCWSTR(wide.as_ptr()), None).map_err(win_err_to_io)?;
        }
        let (child, final_path) = open_dir_handle_no_follow(&expected_child, root_canonical)?;
        if !paths_equivalent(&final_path, &expected_child) {
            return Err(TransferError::BoundaryEscape(format!(
                "exclusive subdir {} redirected to {}",
                expected_child.display(),
                final_path.display()
            )));
        }
        Ok((child, final_path))
    }

    pub(crate) fn open_existing_child_regular_file(
        parent: &PlatformDirHandle,
        parent_path: &Path,
        segment: &str,
        root_canonical: &Path,
    ) -> Result<File, TransferError> {
        verify_dir_bound(parent, parent_path, root_canonical)?;
        let target_path = parent_path.join(segment);
        let wide = to_wide_null(&target_path);
        // SAFETY: `wide` is a valid NUL-terminated UTF-16 path.
        let raw = unsafe {
            CreateFileW(
                PCWSTR(wide.as_ptr()),
                (FILE_READ_DATA | FILE_READ_ATTRIBUTES | SYNCHRONIZE).0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_SEQUENTIAL_SCAN,
                None,
            )
            .map_err(win_err_to_io)?
        };
        // SAFETY: `CreateFileW` returned a newly opened valid OS handle.
        let owned = unsafe { OwnedHandle::from_raw_handle(raw.0) };
        let h = HANDLE(owned.as_raw_handle());

        // Reject pipes, character devices, and unknown handle types.
        // SAFETY: `h` is a valid open handle.
        let file_type = unsafe { GetFileType(h) };
        if file_type != FILE_TYPE_DISK {
            return Err(TransferError::NonRegularFile(
                target_path.display().to_string(),
            ));
        }

        let basic = query_basic_info(h)?;
        if (basic.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
            return Err(TransferError::SymlinkRejected(
                target_path.display().to_string(),
            ));
        }
        if (basic.FileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) != 0 {
            return Err(TransferError::NonRegularFile(format!(
                "expected regular file, found directory: {}",
                target_path.display()
            )));
        }

        let final_path = final_path_from_handle(h)?;
        if !path_within_root(&final_path, root_canonical)
            || !paths_equivalent(&final_path, &target_path)
        {
            return Err(TransferError::BoundaryEscape(format!(
                "opened file {} resolved outside expected boundary {}",
                final_path.display(),
                target_path.display()
            )));
        }

        let file = File::from(owned);
        if !file.metadata()?.is_file() {
            return Err(TransferError::NonRegularFile(
                target_path.display().to_string(),
            ));
        }
        Ok(file)
    }

    pub(crate) fn read_child_names(
        dir: &PlatformDirHandle,
        dir_path: &Path,
    ) -> Result<Vec<String>, TransferError> {
        let live_path = final_path_from_handle(dir.raw())?;
        if !paths_equivalent(&live_path, dir_path) {
            return Err(TransferError::BoundaryEscape(format!(
                "directory moved before read_dir: expected {}, got {}",
                dir_path.display(),
                live_path.display()
            )));
        }
        let mut names = Vec::new();
        for entry in std::fs::read_dir(&live_path)? {
            let entry = entry?;
            if let Some(name) = entry.file_name().to_str() {
                names.push(name.to_string());
            }
        }
        names.sort();
        Ok(names)
    }

    pub(crate) fn create_exclusive_staging(
        dir: &PlatformDirHandle,
        dir_path: &Path,
        root_canonical: &Path,
        transfer_id: u64,
    ) -> Result<StagedFile, TransferError> {
        verify_dir_bound(dir, dir_path, root_canonical)?;
        let staging_name = format!(".screenlink-{transfer_id}.slpart");
        let staging_path = dir_path.join(&staging_name);
        let wide = to_wide_null(&staging_path);

        // Open exclusively (share mode 0) with DELETE right so the staging file cannot be modified,
        // renamed, or removed externally before atomic FileRenameInfo publication or FileDispositionInfo cleanup.
        // SAFETY: `wide` is a valid NUL-terminated UTF-16 path.
        let raw = unsafe {
            CreateFileW(
                PCWSTR(wide.as_ptr()),
                GENERIC_READ.0 | GENERIC_WRITE.0 | DELETE.0,
                FILE_SHARE_MODE(0),
                None,
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
                None,
            )
            .map_err(win_err_to_io)?
        };
        // SAFETY: `CreateFileW` returned a newly opened valid OS handle.
        let owned = unsafe { OwnedHandle::from_raw_handle(raw.0) };
        let h = HANDLE(owned.as_raw_handle());

        let verify_res = (|| -> Result<PathBuf, TransferError> {
            let basic = query_basic_info(h)?;
            if (basic.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
                return Err(TransferError::SymlinkRejected(
                    staging_path.display().to_string(),
                ));
            }
            if (basic.FileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) != 0 {
                return Err(TransferError::NonRegularFile(
                    staging_path.display().to_string(),
                ));
            }
            let live_staged = final_path_from_handle(h)?;
            let parent_match = live_staged
                .parent()
                .is_some_and(|p| paths_equivalent(p, dir_path));
            if !parent_match || !path_within_root(&live_staged, root_canonical) {
                return Err(TransferError::BoundaryEscape(format!(
                    "staging file {} created outside pinned dir {}",
                    live_staged.display(),
                    dir_path.display()
                )));
            }
            verify_dir_bound(dir, dir_path, root_canonical)?;
            Ok(live_staged)
        })();

        let live_staged = match verify_res {
            Ok(p) => p,
            Err(err) => {
                mark_handle_delete_on_close(h);
                drop(owned);
                return Err(err);
            }
        };

        Ok(StagedFile {
            transfer_id,
            file: Some(File::from(owned)),
            inner: PlatformStagedMeta {
                staging_path: live_staged,
            },
            armed: true,
        })
    }

    fn try_rename_handle_no_replace(
        staged_handle: HANDLE,
        root_directory: HANDLE,
        target_utf16: &[u16],
    ) -> Result<(), windows::core::Error> {
        let header_offset = offset_of!(FILE_RENAME_INFO, FileName);
        let name_byte_len = std::mem::size_of_val(target_utf16);
        let total_bytes = header_offset + name_byte_len + size_of::<u16>();
        let mut aligned_buf = vec![0u64; total_bytes.div_ceil(size_of::<u64>())];

        // SAFETY: `aligned_buf` is 8-byte aligned (>= align_of::<FILE_RENAME_INFO>()) and has
        // enough bytes for the header, UTF-16 filename, and trailing NUL terminator.
        unsafe {
            let info_ptr = aligned_buf.as_mut_ptr().cast::<FILE_RENAME_INFO>();
            (*info_ptr).Anonymous.ReplaceIfExists = BOOLEAN(0);
            (*info_ptr).RootDirectory = root_directory;
            (*info_ptr).FileNameLength = name_byte_len as u32;
            let dst_name = aligned_buf
                .as_mut_ptr()
                .cast::<u8>()
                .add(header_offset)
                .cast::<u16>();
            std::ptr::copy_nonoverlapping(target_utf16.as_ptr(), dst_name, target_utf16.len());

            SetFileInformationByHandle(
                staged_handle,
                FileRenameInfo,
                aligned_buf.as_ptr().cast::<c_void>(),
                total_bytes as u32,
            )
        }
    }

    pub(crate) fn publish_no_replace(
        dir: &PlatformDirHandle,
        dir_path: &Path,
        root_canonical: &Path,
        mut staged: StagedFile,
        file_name: &str,
    ) -> Result<PathBuf, TransferError> {
        verify_dir_bound(dir, dir_path, root_canonical)?;
        staged.sync_all()?;

        let staged_handle = {
            let file = staged.file.as_ref().ok_or_else(|| {
                TransferError::InvalidState("staged file handle missing during publish".into())
            })?;
            HANDLE(file.as_raw_handle())
        };

        // Verify staging handle still belongs inside pinned dir_path before rename.
        let live_staged = final_path_from_handle(staged_handle)?;
        if !live_staged
            .parent()
            .is_some_and(|p| paths_equivalent(p, dir_path))
            || !path_within_root(&live_staged, root_canonical)
        {
            return Err(TransferError::BoundaryEscape(format!(
                "staging file {} drifted outside {}",
                live_staged.display(),
                dir_path.display()
            )));
        }

        let live_dir = final_path_from_handle(dir.raw())?;
        if !paths_equivalent(&live_dir, dir_path) {
            return Err(TransferError::BoundaryEscape(format!(
                "destination dir drifted before publish: {}",
                live_dir.display()
            )));
        }

        let mut use_root_dir_handle = true;
        for attempt in 0..=MAX_COLLISION_SUFFIX {
            let candidate = candidate_file_name(file_name, attempt);
            let candidate_full = live_dir.join(&candidate);

            // Re-verify pinned directory before each rename attempt.
            verify_dir_bound(dir, dir_path, root_canonical)?;

            let rename_res = if use_root_dir_handle {
                let rel_utf16: Vec<u16> = std::ffi::OsStr::new(&candidate).encode_wide().collect();
                match try_rename_handle_no_replace(staged_handle, dir.raw(), &rel_utf16) {
                    Err(err)
                        if WIN32_ERROR::from_error(&err) == Some(ERROR_INVALID_PARAMETER) =>
                    {
                        // Win32 SetFileInformationByHandle on some Windows builds requires
                        // RootDirectory == NULL with full path. Retry same candidate with verified canonical path.
                        use_root_dir_handle = false;
                        let full_utf16: Vec<u16> =
                            candidate_full.as_os_str().encode_wide().collect();
                        try_rename_handle_no_replace(staged_handle, HANDLE::default(), &full_utf16)
                    }
                    other => other,
                }
            } else {
                let full_utf16: Vec<u16> = candidate_full.as_os_str().encode_wide().collect();
                try_rename_handle_no_replace(staged_handle, HANDLE::default(), &full_utf16)
            };

            match rename_res {
                Ok(()) => {
                    // Verify post-rename final path directly on the still-open handle!
                    let final_published = final_path_from_handle(staged_handle)?;
                    if !path_within_root(&final_published, root_canonical)
                        || !paths_equivalent(&final_published, &candidate_full)
                    {
                        mark_handle_delete_on_close(staged_handle);
                        staged.disarm();
                        drop(staged);
                        return Err(TransferError::BoundaryEscape(format!(
                            "post-rename path {} escaped expected target {}",
                            final_published.display(),
                            candidate_full.display()
                        )));
                    }
                    staged.disarm();
                    drop(staged);
                    return Ok(final_published);
                }
                Err(err) => match WIN32_ERROR::from_error(&err) {
                    Some(ERROR_ALREADY_EXISTS) | Some(ERROR_FILE_EXISTS) => continue,
                    Some(ERROR_NOT_SUPPORTED) | Some(ERROR_INVALID_FUNCTION) => {
                        return Err(TransferError::PublishUnsupported(format!(
                            "FileRenameInfo no-replace unsupported on {}: {err}",
                            dir_path.display()
                        )));
                    }
                    _ => return Err(TransferError::Io(win_err_to_io(err))),
                },
            }
        }

        Err(TransferError::PublishExhausted(file_name.to_string()))
    }

    pub(crate) fn cleanup_staged_on_drop(staged: &mut StagedFile) {
        if let Some(file) = staged.file.take() {
            let h = HANDLE(file.as_raw_handle());
            mark_handle_delete_on_close(h);
            drop(file);
        } else {
            let _ = &staged.inner.staging_path;
        }
    }
}

#[cfg(unix)]
mod platform {
    use std::ffi::{CStr, CString, OsStr};
    use std::fs::File;
    use std::io::ErrorKind;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::unix::ffi::OsStrExt;
    #[cfg(target_os = "macos")]
    use std::os::unix::ffi::OsStringExt;
    use std::path::{Path, PathBuf};

    use super::{
        candidate_file_name, path_within_root, paths_equivalent, StagedFile, MAX_COLLISION_SUFFIX,
    };
    use crate::TransferError;

    const STAGING_SUBDIR_NAME: &str = ".screenlink-staging";

    #[derive(Debug)]
    pub(crate) struct PlatformDirHandle {
        fd: OwnedFd,
    }

    impl PlatformDirHandle {
        fn raw_fd(&self) -> RawFd {
            self.fd.as_raw_fd()
        }
    }

    #[derive(Debug)]
    pub(crate) struct PlatformStagedMeta {
        staging_dir_fd: OwnedFd,
        staging_name: CString,
    }

    fn to_cstring(s: &OsStr) -> Result<CString, TransferError> {
        CString::new(s.as_bytes())
            .map_err(|_| TransferError::InvalidPath("path contains interior NUL byte".into()))
    }

    fn fstat_fd(fd: RawFd) -> Result<libc::stat, TransferError> {
        let mut st = std::mem::MaybeUninit::<libc::stat>::zeroed();
        // SAFETY: `st` is valid writable storage for `libc::fstat`.
        let rc = unsafe { libc::fstat(fd, st.as_mut_ptr()) };
        if rc != 0 {
            return Err(TransferError::Io(std::io::Error::last_os_error()));
        }
        // SAFETY: `fstat` succeeded and initialized `st`.
        Ok(unsafe { st.assume_init() })
    }

    #[cfg(target_os = "linux")]
    fn live_path_for_fd(fd: RawFd) -> Option<PathBuf> {
        std::fs::read_link(format!("/proc/self/fd/{fd}")).ok()
    }

    #[cfg(target_os = "macos")]
    fn live_path_for_fd(fd: RawFd) -> Option<PathBuf> {
        let mut buf = vec![0u8; libc::PATH_MAX as usize];
        // SAFETY: `F_GETPATH` writes a NUL-terminated path up to `PATH_MAX` bytes into `buf`.
        let rc = unsafe { libc::fcntl(fd, libc::F_GETPATH, buf.as_mut_ptr()) };
        if rc != 0 {
            return None;
        }
        let cstr = CStr::from_bytes_until_nul(&buf).ok()?;
        Some(PathBuf::from(std::ffi::OsString::from_vec(
            cstr.to_bytes().to_vec(),
        )))
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn live_path_for_fd(_fd: RawFd) -> Option<PathBuf> {
        None
    }

    fn map_open_err(err: std::io::Error, label: &str) -> TransferError {
        if err.raw_os_error() == Some(libc::ELOOP) {
            TransferError::SymlinkRejected(label.to_string())
        } else {
            TransferError::Io(err)
        }
    }

    pub(crate) fn open_dir_handle_no_follow(
        path: &Path,
        root_canonical: &Path,
    ) -> Result<(PlatformDirHandle, PathBuf), TransferError> {
        let c_path = to_cstring(path.as_os_str())?;
        // SAFETY: `c_path` is a valid NUL-terminated string.
        let raw = unsafe {
            libc::open(
                c_path.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if raw < 0 {
            return Err(map_open_err(
                std::io::Error::last_os_error(),
                &path.display().to_string(),
            ));
        }
        // SAFETY: `raw` is a newly opened valid file descriptor.
        let owned = unsafe { OwnedFd::from_raw_fd(raw) };
        let st = fstat_fd(owned.as_raw_fd())?;
        if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
            return Err(TransferError::InvalidPath(format!(
                "path is not a directory: {}",
                path.display()
            )));
        }

        let verified = live_path_for_fd(owned.as_raw_fd()).unwrap_or_else(|| path.to_path_buf());
        if !path_within_root(&verified, root_canonical) {
            return Err(TransferError::BoundaryEscape(format!(
                "directory {} resolves outside root {}",
                verified.display(),
                root_canonical.display()
            )));
        }
        Ok((PlatformDirHandle { fd: owned }, verified))
    }

    pub(crate) fn verify_dir_bound(
        dir: &PlatformDirHandle,
        expected_dir_path: &Path,
        root_canonical: &Path,
    ) -> Result<(), TransferError> {
        let st = fstat_fd(dir.raw_fd())?;
        if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
            return Err(TransferError::BoundaryEscape(format!(
                "pinned fd is no longer a directory: {}",
                expected_dir_path.display()
            )));
        }
        if let Some(live_path) = live_path_for_fd(dir.raw_fd()) {
            if !path_within_root(&live_path, root_canonical)
                || !paths_equivalent(&live_path, expected_dir_path)
            {
                return Err(TransferError::BoundaryEscape(format!(
                    "directory component was moved/redirected: expected {}, live fd at {}",
                    expected_dir_path.display(),
                    live_path.display()
                )));
            }
        }
        Ok(())
    }

    pub(crate) fn open_existing_child_dir(
        parent: &PlatformDirHandle,
        parent_path: &Path,
        segment: &str,
        root_canonical: &Path,
    ) -> Result<(PlatformDirHandle, PathBuf), TransferError> {
        verify_dir_bound(parent, parent_path, root_canonical)?;
        let c_seg = to_cstring(OsStr::new(segment))?;
        // SAFETY: `parent.raw_fd()` is an open dir fd and `c_seg` is valid NUL-terminated.
        let raw = unsafe {
            libc::openat(
                parent.raw_fd(),
                c_seg.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if raw < 0 {
            return Err(map_open_err(std::io::Error::last_os_error(), segment));
        }
        // SAFETY: `raw` is a newly opened valid file descriptor.
        let owned = unsafe { OwnedFd::from_raw_fd(raw) };
        let st = fstat_fd(owned.as_raw_fd())?;
        if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
            return Err(TransferError::InvalidPath(format!(
                "not a directory: {segment}"
            )));
        }
        let child_path = parent_path.join(segment);
        let handle = PlatformDirHandle { fd: owned };
        verify_dir_bound(&handle, &child_path, root_canonical)?;
        Ok((handle, child_path))
    }

    pub(crate) fn open_or_create_child_dir(
        parent: &PlatformDirHandle,
        parent_path: &Path,
        segment: &str,
        root_canonical: &Path,
    ) -> Result<(PlatformDirHandle, PathBuf), TransferError> {
        verify_dir_bound(parent, parent_path, root_canonical)?;
        match open_existing_child_dir(parent, parent_path, segment, root_canonical) {
            Ok(res) => Ok(res),
            Err(TransferError::Io(err)) if err.kind() == ErrorKind::NotFound => {
                let c_seg = to_cstring(OsStr::new(segment))?;
                // SAFETY: `parent.raw_fd()` is a valid dir fd and `c_seg` is NUL-terminated.
                let rc = unsafe { libc::mkdirat(parent.raw_fd(), c_seg.as_ptr(), 0o755) };
                if rc != 0 {
                    let io_err = std::io::Error::last_os_error();
                    if io_err.kind() != ErrorKind::AlreadyExists {
                        return Err(TransferError::Io(io_err));
                    }
                }
                open_existing_child_dir(parent, parent_path, segment, root_canonical)
            }
            Err(err) => Err(err),
        }
    }

    pub(crate) fn create_exclusive_child_dir(
        parent: &PlatformDirHandle,
        parent_path: &Path,
        segment: &str,
        root_canonical: &Path,
    ) -> Result<(PlatformDirHandle, PathBuf), TransferError> {
        verify_dir_bound(parent, parent_path, root_canonical)?;
        let c_seg = to_cstring(OsStr::new(segment))?;
        // SAFETY: `parent.raw_fd()` is a valid dir fd and `c_seg` is NUL-terminated.
        let rc = unsafe { libc::mkdirat(parent.raw_fd(), c_seg.as_ptr(), 0o755) };
        if rc != 0 {
            return Err(TransferError::Io(std::io::Error::last_os_error()));
        }
        open_existing_child_dir(parent, parent_path, segment, root_canonical)
    }

    pub(crate) fn open_existing_child_regular_file(
        parent: &PlatformDirHandle,
        parent_path: &Path,
        segment: &str,
        root_canonical: &Path,
    ) -> Result<File, TransferError> {
        verify_dir_bound(parent, parent_path, root_canonical)?;
        let c_seg = to_cstring(OsStr::new(segment))?;
        // O_NOFOLLOW rejects symlinks; O_NONBLOCK prevents blocking when encountering a FIFO.
        // SAFETY: `parent.raw_fd()` is an open dir fd and `c_seg` is NUL-terminated.
        let raw = unsafe {
            libc::openat(
                parent.raw_fd(),
                c_seg.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if raw < 0 {
            return Err(map_open_err(std::io::Error::last_os_error(), segment));
        }
        // SAFETY: `raw` is a newly opened valid file descriptor.
        let owned = unsafe { OwnedFd::from_raw_fd(raw) };
        let file = File::from(owned);
        if !file.metadata()?.is_file() {
            return Err(TransferError::NonRegularFile(
                parent_path.join(segment).display().to_string(),
            ));
        }
        // Clear O_NONBLOCK after verifying it is a regular file.
        // SAFETY: `file.as_raw_fd()` is a valid open file descriptor.
        unsafe {
            let flags = libc::fcntl(file.as_raw_fd(), libc::F_GETFL);
            if flags >= 0 {
                let _ = libc::fcntl(file.as_raw_fd(), libc::F_SETFL, flags & !libc::O_NONBLOCK);
            }
        }
        Ok(file)
    }

    pub(crate) fn read_child_names(
        dir: &PlatformDirHandle,
        _dir_path: &Path,
    ) -> Result<Vec<String>, TransferError> {
        let dot = CString::new(".").expect("dot cstr");
        // Open a fresh fd on "." relative to `dir` so `fdopendir` has an independent seek offset.
        // SAFETY: `dir.raw_fd()` is a valid open directory fd.
        let dup_raw = unsafe {
            libc::openat(
                dir.raw_fd(),
                dot.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        if dup_raw < 0 {
            return Err(TransferError::Io(std::io::Error::last_os_error()));
        }
        // SAFETY: `dup_raw` transfers ownership to `fdopendir` on success.
        let dir_ptr = unsafe { libc::fdopendir(dup_raw) };
        if dir_ptr.is_null() {
            let err = std::io::Error::last_os_error();
            // SAFETY: `fdopendir` failed so we still own `dup_raw`.
            unsafe {
                libc::close(dup_raw);
            }
            return Err(TransferError::Io(err));
        }

        let mut names = Vec::new();
        loop {
            // SAFETY: standard POSIX `readdir` loop on a valid `DIR*`.
            let entry = unsafe { libc::readdir(dir_ptr) };
            if entry.is_null() {
                break;
            }
            // SAFETY: `d_name` is a NUL-terminated C string inside the returned `dirent`.
            let name_c = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
            if let Ok(name) = name_c.to_str() {
                if name != "." && name != ".." {
                    names.push(name.to_string());
                }
            }
        }
        // SAFETY: closes `DIR*` and underlying `dup_raw`.
        unsafe {
            libc::closedir(dir_ptr);
        }
        names.sort();
        Ok(names)
    }

    fn open_or_create_staging_dir(parent: &PlatformDirHandle) -> Result<OwnedFd, TransferError> {
        let c_name = CString::new(STAGING_SUBDIR_NAME).expect("staging subdir cstr");
        // SAFETY: `parent.raw_fd()` is a valid dir fd and `c_name` is NUL-terminated.
        let rc = unsafe { libc::mkdirat(parent.raw_fd(), c_name.as_ptr(), 0o700) };
        if rc != 0 {
            let io_err = std::io::Error::last_os_error();
            if io_err.kind() != ErrorKind::AlreadyExists {
                return Err(TransferError::Io(io_err));
            }
        }
        // SAFETY: `parent.raw_fd()` is valid and `O_NOFOLLOW | O_DIRECTORY` rejects symlinks.
        let raw = unsafe {
            libc::openat(
                parent.raw_fd(),
                c_name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if raw < 0 {
            return Err(map_open_err(
                std::io::Error::last_os_error(),
                STAGING_SUBDIR_NAME,
            ));
        }
        // SAFETY: `raw` is a newly opened valid file descriptor.
        let owned = unsafe { OwnedFd::from_raw_fd(raw) };
        let parent_st = fstat_fd(parent.raw_fd())?;
        let staging_st = fstat_fd(owned.as_raw_fd())?;
        if (staging_st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
            return Err(TransferError::BoundaryEscape(
                "staging path is not a directory".into(),
            ));
        }
        if staging_st.st_dev != parent_st.st_dev {
            return Err(TransferError::BoundaryEscape(
                "staging directory is not on destination filesystem".into(),
            ));
        }
        // SAFETY: `geteuid` has no preconditions.
        let euid = unsafe { libc::geteuid() };
        if staging_st.st_uid != euid {
            return Err(TransferError::BoundaryEscape(
                "staging directory is not owned by current user".into(),
            ));
        }
        // Enforce mode 0700 on app-owned staging directory.
        // SAFETY: `owned.as_raw_fd()` is a valid directory fd owned by current user.
        if unsafe { libc::fchmod(owned.as_raw_fd(), 0o700) } != 0 {
            return Err(TransferError::Io(std::io::Error::last_os_error()));
        }
        Ok(owned)
    }

    pub(crate) fn create_exclusive_staging(
        dir: &PlatformDirHandle,
        dir_path: &Path,
        root_canonical: &Path,
        transfer_id: u64,
    ) -> Result<StagedFile, TransferError> {
        verify_dir_bound(dir, dir_path, root_canonical)?;
        let staging_dir_fd = open_or_create_staging_dir(dir)?;

        let staging_name_str = format!(".screenlink-{transfer_id}.slpart");
        let staging_name = CString::new(staging_name_str.as_bytes()).expect("staging name cstr");

        // SAFETY: `staging_dir_fd` is a valid mode-0700 directory fd and `staging_name` is NUL-terminated.
        let raw = unsafe {
            libc::openat(
                staging_dir_fd.as_raw_fd(),
                staging_name.as_ptr(),
                libc::O_RDWR | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600 as libc::c_uint,
            )
        };
        if raw < 0 {
            return Err(map_open_err(
                std::io::Error::last_os_error(),
                &staging_name_str,
            ));
        }
        // SAFETY: `raw` is a newly opened valid file descriptor.
        let file = File::from(unsafe { OwnedFd::from_raw_fd(raw) });
        Ok(StagedFile {
            transfer_id,
            file: Some(file),
            inner: PlatformStagedMeta {
                staging_dir_fd,
                staging_name,
            },
            armed: true,
        })
    }

    pub(crate) fn publish_no_replace(
        dir: &PlatformDirHandle,
        dir_path: &Path,
        root_canonical: &Path,
        mut staged: StagedFile,
        file_name: &str,
    ) -> Result<PathBuf, TransferError> {
        verify_dir_bound(dir, dir_path, root_canonical)?;
        staged.sync_all()?;

        for attempt in 0..=MAX_COLLISION_SUFFIX {
            let candidate = candidate_file_name(file_name, attempt);
            let c_cand = to_cstring(OsStr::new(&candidate))?;

            verify_dir_bound(dir, dir_path, root_canonical)?;

            // Atomic no-replace publication via directory-relative linkat (fails with EEXIST if target exists).
            // SAFETY: both fds are open directory fds and both C strings are NUL-terminated.
            let rc = unsafe {
                libc::linkat(
                    staged.inner.staging_dir_fd.as_raw_fd(),
                    staged.inner.staging_name.as_ptr(),
                    dir.raw_fd(),
                    c_cand.as_ptr(),
                    0,
                )
            };
            if rc == 0 {
                // Remove staging hardlink entry; destination entry now owns the inode.
                // Leave the mode-0700 `.screenlink-staging` directory in place to avoid racing
                // with concurrent transfers creating sibling `.slpart` entries inside it.
                // SAFETY: `staging_dir_fd` is valid and `staging_name` is NUL-terminated.
                unsafe {
                    libc::unlinkat(
                        staged.inner.staging_dir_fd.as_raw_fd(),
                        staged.inner.staging_name.as_ptr(),
                        0,
                    );
                }
                staged.disarm();
                drop(staged);
                return Ok(dir_path.join(candidate));
            }

            let err = std::io::Error::last_os_error();
            match err.raw_os_error() {
                Some(libc::EEXIST) => continue,
                Some(libc::EPERM) | Some(libc::EOPNOTSUPP) | Some(libc::EXDEV) => {
                    return Err(TransferError::PublishUnsupported(format!(
                        "linkat atomic no-replace unsupported on {}: {err}",
                        dir_path.display()
                    )));
                }
                _ => return Err(TransferError::Io(err)),
            }
        }

        Err(TransferError::PublishExhausted(file_name.to_string()))
    }

    pub(crate) fn cleanup_staged_on_drop(staged: &mut StagedFile) {
        let _ = staged.file.take();
        // SAFETY: `staging_dir_fd` is a valid open dir fd and `staging_name` is NUL-terminated.
        unsafe {
            libc::unlinkat(
                staged.inner.staging_dir_fd.as_raw_fd(),
                staged.inner.staging_name.as_ptr(),
                0,
            );
        }
    }
}
