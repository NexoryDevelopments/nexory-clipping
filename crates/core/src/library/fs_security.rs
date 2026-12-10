use std::cell::RefCell;
use std::fs;
use std::os::windows::{fs::MetadataExt, io::AsRawHandle};
use std::path::{Component, Path, PathBuf};

use windows::Win32::Foundation::HANDLE;
use windows::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_SHARE_READ, GetFileInformationByHandle,
};

use crate::Result;

use super::*;

/// Opens a preview target through the same handle-relative checks as `Library::open_preview`.
pub fn open_library_preview(target: &PreviewTarget) -> Result<(PathBuf, fs::File)> {
    use windows::Win32::Storage::FileSystem::{
        FILE_GENERIC_READ, FILE_SHARE_DELETE, FILE_SHARE_WRITE,
    };
    let handle = open_library_file_in(
        &target.root,
        &target.parent_rel,
        &target.leaf,
        FILE_GENERIC_READ.0,
        FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0 | FILE_SHARE_DELETE.0,
    )?;
    Ok((target.path.clone(), handle))
}

impl Library {
    pub(super) fn open_media(&self, file: &str, delete: bool) -> Result<(PathBuf, fs::File)> {
        use windows::Win32::Storage::FileSystem::{
            DELETE, FILE_GENERIC_READ, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE,
        };
        let path = self.path(file)?;
        let (parents, name) = file.rsplit_once('/').unwrap_or(("", file));
        let (access, share) = if delete {
            (
                DELETE.0 | FILE_READ_ATTRIBUTES.0,
                FILE_SHARE_READ.0 | FILE_SHARE_DELETE.0,
            )
        } else {
            (FILE_GENERIC_READ.0, FILE_SHARE_READ.0)
        };
        let handle = self.open_library_file(Path::new(parents), name, access, share)?;
        Ok((path, handle))
    }

    pub(super) fn verify_entry(entry: &Entry, handle: &fs::File) -> Result<()> {
        if revision_of(&handle.metadata()?)? != (entry.size, entry.mtime)
            || entry
                .file_id
                .is_some_and(|id| handle_identity(handle) != Some(id))
        {
            return Err("The file changed. Refresh the library and try again.".into());
        }
        Ok(())
    }

    pub(super) fn checked_entry(&self, file: &str) -> Result<(PathBuf, Entry)> {
        let path = self.path(file)?;
        let entry = self
            .loaded()
            .entries
            .get(file)
            .ok_or("Refresh the library first")?;
        if stat(&path)? != (entry.size, entry.mtime)
            || entry
                .file_id
                .is_some_and(|id| file_identity(&path) != Some(id))
        {
            return Err("The clip changed. Refresh the library and try again.".into());
        }
        Ok((path, entry.clone()))
    }

    pub(super) fn open_library_file(
        &self,
        parent_rel: &Path,
        leaf: &str,
        access: u32,
        share: u32,
    ) -> Result<fs::File> {
        open_library_file_in(&self.root, parent_rel, leaf, access, share)
    }
}

pub(super) fn mark_deleted(file: &fs::File) -> windows::core::Result<()> {
    use windows::Win32::Storage::FileSystem::{
        FILE_DISPOSITION_INFO, FileDispositionInfo, SetFileInformationByHandle,
    };
    let delete = FILE_DISPOSITION_INFO { DeleteFile: true };
    // The checked handle prevents deleting a replacement placed at the same path.
    unsafe {
        SetFileInformationByHandle(
            HANDLE(file.as_raw_handle()),
            FileDispositionInfo,
            (&raw const delete).cast(),
            size_of_val(&delete) as u32,
        )
    }
}

pub(super) fn plain_directory(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(info) => {
            Ok(info.is_dir() && info.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

pub(super) fn plain_file_metadata(path: &Path) -> Result<Option<fs::Metadata>> {
    let info = fs::symlink_metadata(path)?;
    Ok(
        (info.is_file() && info.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0)
            .then_some(info),
    )
}

pub(super) fn plain_file(path: &Path) -> Result<bool> {
    Ok(plain_file_metadata(path)?.is_some())
}

pub(super) fn final_path_of(handle: &fs::File) -> Result<std::ffi::OsString> {
    use std::os::windows::ffi::OsStringExt;
    use windows::Win32::Storage::FileSystem::{FILE_NAME_NORMALIZED, GetFinalPathNameByHandleW};

    thread_local! {
        static LONG_PATH_BUF: RefCell<Vec<u16>> = const { RefCell::new(Vec::new()) };
    }
    // SAFETY: the handle and the writable UTF-16 buffer stay valid through the call.
    let query = |buffer: &mut [u16]| unsafe {
        GetFinalPathNameByHandleW(HANDLE(handle.as_raw_handle()), buffer, FILE_NAME_NORMALIZED)
    } as usize;
    let mut stack = [0u16; 512];
    let len = query(&mut stack);
    if len > 0 && len < stack.len() {
        return Ok(std::ffi::OsString::from_wide(&stack[..len]));
    }
    // A too-small buffer reports the required size, terminator included.
    if len == 0 || len > 32_768 {
        return Err("Could not verify the opened library path".into());
    }
    LONG_PATH_BUF.with_borrow_mut(|buffer| {
        if buffer.len() < len + 1 {
            buffer.resize((len + 1).min(32_768), 0);
        }
        let len = query(buffer);
        if len == 0 || len >= buffer.len() {
            return Err("Could not verify the opened library path".into());
        }
        Ok(std::ffi::OsString::from_wide(&buffer[..len]))
    })
}

pub(super) fn open_library_file_in(
    root: &Path,
    parent_rel: &Path,
    leaf: &str,
    access: u32,
    share: u32,
) -> Result<fs::File> {
    let root_dir = open_plain_dir(root)?;
    let root_id = handle_identity(&root_dir);
    let root_final = final_path_of(&root_dir)?;
    let (parent_final, parent_handle) = open_plain_subpath(&root_dir, &root_final, parent_rel)?
        .ok_or("Library folder is missing")?;
    let handle = open_file_in(&parent_handle, leaf, access, share)?;
    let info = handle.metadata()?;
    let actual = final_path_of(&handle)?;
    let actual = Path::new(&actual);
    let parent_final_after = final_path_of(&parent_handle)?;
    let root_final_after = final_path_of(&root_dir)?;
    let root_id_after = handle_identity(&root_dir);
    let leaf_os = std::ffi::OsStr::new(leaf);
    let leaf_matches = actual.file_name().is_some_and(|actual_leaf| {
        actual_leaf == leaf_os
            || (!dir_is_case_sensitive(&parent_handle) && nt_eq_ignore_case(actual_leaf, leaf_os))
    });
    if !info.is_file()
        || info.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
        || actual.parent() != Some(parent_final.as_path())
        || !leaf_matches
        || parent_final_after != parent_final.as_os_str()
        || root_final_after != root_final
        || root_id.is_none()
        || root_id_after != root_id
    {
        return Err("The file changed. Refresh the library and try again.".into());
    }
    Ok(handle)
}

pub(super) fn open_plain_dir(path: &Path) -> Result<fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        FILE_SHARE_DELETE, FILE_SHARE_WRITE,
    };

    let handle = fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES.0)
        .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0 | FILE_SHARE_DELETE.0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0 | FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(path)?;
    let info = handle.metadata()?;
    if !info.is_dir() || info.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        return Err("The folder is not a regular directory.".into());
    }
    Ok(handle)
}

#[repr(C)]
pub(super) struct IoStatusBlock {
    pub(super) status: i32,
    pub(super) information: usize,
}

#[repr(C)]
pub(super) struct UnicodeString {
    pub(super) length: u16,
    pub(super) maximum_length: u16,
    pub(super) buffer: *mut u16,
}

#[repr(C)]
pub(super) struct ObjectAttributes {
    pub(super) length: u32,
    pub(super) root_directory: HANDLE,
    pub(super) object_name: *mut UnicodeString,
    pub(super) attributes: u32,
    pub(super) security_descriptor: *const std::ffi::c_void,
    pub(super) security_quality_of_service: *const std::ffi::c_void,
}

#[link(name = "ntdll")]
unsafe extern "system" {
    pub(super) fn NtCreateFile(
        file_handle: *mut HANDLE,
        desired_access: u32,
        object_attributes: *mut ObjectAttributes,
        io_status_block: *mut IoStatusBlock,
        allocation_size: *const i64,
        file_attributes: u32,
        share_access: u32,
        create_disposition: u32,
        create_options: u32,
        ea_buffer: *const std::ffi::c_void,
        ea_length: u32,
    ) -> i32;

    pub(super) fn NtSetInformationFile(
        file_handle: HANDLE,
        io_status_block: *mut IoStatusBlock,
        file_information: *const std::ffi::c_void,
        length: u32,
        file_information_class: u32,
    ) -> i32;

    pub(super) fn NtQueryInformationFile(
        file_handle: HANDLE,
        io_status_block: *mut IoStatusBlock,
        file_information: *mut std::ffi::c_void,
        length: u32,
        file_information_class: u32,
    ) -> i32;

    pub(super) fn RtlCompareUnicodeString(
        string1: *const UnicodeString,
        string2: *const UnicodeString,
        case_in_sensitive: u8,
    ) -> i32;
}

pub(super) fn nt_eq_ignore_case(a: &std::ffi::OsStr, b: &std::ffi::OsStr) -> bool {
    if a == b {
        return true;
    }
    let compare = |wa: &mut [u16], wb: &mut [u16]| -> bool {
        let (Ok(len_a), Ok(len_b)) = (
            wa.len()
                .checked_mul(size_of::<u16>())
                .ok_or(())
                .and_then(|n| u16::try_from(n).map_err(|_| ())),
            wb.len()
                .checked_mul(size_of::<u16>())
                .ok_or(())
                .and_then(|n| u16::try_from(n).map_err(|_| ())),
        ) else {
            return a == b;
        };
        let ua = UnicodeString {
            length: len_a,
            maximum_length: len_a,
            buffer: wa.as_mut_ptr(),
        };
        let ub = UnicodeString {
            length: len_b,
            maximum_length: len_b,
            buffer: wb.as_mut_ptr(),
        };
        // SAFETY: `wa` and `wb` live across the call, and `RtlCompareUnicodeString` only reads
        // `length` bytes from each buffer.
        unsafe { RtlCompareUnicodeString(&ua, &ub, 1) == 0 }
    };
    with_wide_stack(a, |wa| with_wide_stack(b, |wb| compare(wa, wb)))
}

fn with_wide_stack<R>(s: &std::ffi::OsStr, f: impl FnOnce(&mut [u16]) -> R) -> R {
    use std::os::windows::ffi::OsStrExt;
    const STACK_LEN: usize = 260;
    let mut stack = [0u16; STACK_LEN];
    let mut iter = s.encode_wide();
    let mut len = 0;
    while len < STACK_LEN {
        match iter.next() {
            Some(unit) => {
                stack[len] = unit;
                len += 1;
            }
            None => return f(&mut stack[..len]),
        }
    }
    let mut heap = Vec::with_capacity(STACK_LEN + 64);
    heap.extend_from_slice(&stack);
    heap.extend(iter);
    f(&mut heap)
}

pub(super) const NT_SYNCHRONIZE: u32 = 0x0010_0000;
pub(super) const OBJ_CASE_INSENSITIVE: u32 = 0x0000_0040;
pub(super) const FILE_DIRECTORY_FILE: u32 = 0x0000_0001;
pub(super) const FILE_SYNCHRONOUS_IO_NONALERT: u32 = 0x0000_0020;
pub(super) const FILE_NON_DIRECTORY_FILE: u32 = 0x0000_0040;
pub(super) const FILE_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
pub(super) const FILE_OPEN: u32 = 1;
pub(super) const FILE_CREATE: u32 = 2;
pub(super) const FILE_OPEN_IF: u32 = 3;
pub(super) const STATUS_PENDING: i32 = 0x0000_0103;
pub(super) const STATUS_OBJECT_NAME_NOT_FOUND: i32 = 0xC000_0034u32 as i32;
pub(super) const STATUS_OBJECT_NAME_COLLISION: i32 = 0xC000_0035u32 as i32;
pub(super) const STATUS_OBJECT_PATH_NOT_FOUND: i32 = 0xC000_003Au32 as i32;

pub(super) fn ntstatus_to_io_error(status: i32) -> std::io::Error {
    match status {
        STATUS_OBJECT_NAME_COLLISION => {
            std::io::Error::new(std::io::ErrorKind::AlreadyExists, "Object already exists")
        }
        STATUS_OBJECT_NAME_NOT_FOUND | STATUS_OBJECT_PATH_NOT_FOUND => {
            std::io::Error::new(std::io::ErrorKind::NotFound, "Object not found")
        }
        STATUS_PENDING => std::io::Error::other("Unexpected STATUS_PENDING on synchronous NT call"),
        _ => {
            if let Err(err) = windows::Win32::Foundation::NTSTATUS(status).ok() {
                std::io::Error::other(err.to_string())
            } else {
                std::io::Error::other(format!(
                    "Unexpected non-zero NTSTATUS 0x{:08x}",
                    status as u32
                ))
            }
        }
    }
}

pub(super) fn nt_create_relative(
    parent: &fs::File,
    leaf: &str,
    desired_access: u32,
    file_attributes: u32,
    share_access: u32,
    create_disposition: u32,
    create_options: u32,
) -> std::io::Result<fs::File> {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::FromRawHandle;

    if leaf.is_empty() || leaf.contains(['\\', '/', ':', '\0']) || leaf == "." || leaf == ".." {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "Invalid relative leaf name",
        ));
    }
    let mut wide: Vec<u16> = std::ffi::OsStr::new(leaf).encode_wide().collect();
    let byte_len = wide
        .len()
        .checked_mul(size_of::<u16>())
        .and_then(|len| u16::try_from(len).ok())
        .ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "Leaf name too long")
        })?;
    let mut unicode = UnicodeString {
        length: byte_len,
        maximum_length: byte_len,
        buffer: wide.as_mut_ptr(),
    };
    let mut attrs = ObjectAttributes {
        length: size_of::<ObjectAttributes>() as u32,
        root_directory: HANDLE(parent.as_raw_handle()),
        object_name: &mut unicode,
        attributes: OBJ_CASE_INSENSITIVE,
        security_descriptor: std::ptr::null(),
        security_quality_of_service: std::ptr::null(),
    };
    let mut iosb = IoStatusBlock {
        status: 0,
        information: 0,
    };
    let mut handle = HANDLE::default();
    // SAFETY: `wide`, `unicode`, `attrs`, `iosb`, and `handle` stay valid across the
    // synchronous `NtCreateFile` call, and `parent` remains open for the duration.
    let status = unsafe {
        NtCreateFile(
            &mut handle,
            desired_access | NT_SYNCHRONIZE,
            &mut attrs,
            &mut iosb,
            std::ptr::null(),
            file_attributes,
            share_access,
            create_disposition,
            create_options | FILE_SYNCHRONOUS_IO_NONALERT | FILE_OPEN_REPARSE_POINT,
            std::ptr::null(),
            0,
        )
    };
    if status != 0 {
        return Err(ntstatus_to_io_error(status));
    }
    if handle.is_invalid() {
        return Err(std::io::Error::other(
            "NtCreateFile returned invalid handle",
        ));
    }
    // SAFETY: `NtCreateFile` succeeded with status 0 and returned a valid owned handle.
    Ok(unsafe { fs::File::from_raw_handle(handle.0) })
}

pub(super) fn open_dir_in(parent: &fs::File, leaf: &str) -> Result<fs::File> {
    use windows::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_WRITE,
    };

    let handle = nt_create_relative(
        parent,
        leaf,
        FILE_READ_ATTRIBUTES.0,
        FILE_ATTRIBUTE_DIRECTORY.0,
        FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0 | FILE_SHARE_DELETE.0,
        FILE_OPEN,
        FILE_DIRECTORY_FILE,
    )?;
    let info = handle.metadata()?;
    if !info.is_dir() || info.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        return Err("The folder is not a regular directory.".into());
    }
    Ok(handle)
}

pub(super) fn ensure_dir_in(parent: &fs::File, leaf: &str) -> Result<fs::File> {
    use windows::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_DIRECTORY, FILE_BASIC_INFO, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE,
        FILE_SHARE_WRITE, FILE_WRITE_ATTRIBUTES, FileBasicInfo, SetFileInformationByHandle,
    };

    let access = if leaf == ".nexory-cache" {
        FILE_READ_ATTRIBUTES.0 | FILE_WRITE_ATTRIBUTES.0
    } else {
        FILE_READ_ATTRIBUTES.0
    };
    let handle = nt_create_relative(
        parent,
        leaf,
        access,
        FILE_ATTRIBUTE_DIRECTORY.0,
        FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0 | FILE_SHARE_DELETE.0,
        FILE_OPEN_IF,
        FILE_DIRECTORY_FILE,
    )?;
    let info = handle.metadata()?;
    if !info.is_dir() || info.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        return Err("The folder is not a regular directory.".into());
    }
    if leaf == ".nexory-cache" {
        let attributes = info.file_attributes();
        if attributes & FILE_ATTRIBUTE_HIDDEN.0 == 0 {
            let basic = FILE_BASIC_INFO {
                CreationTime: 0,
                LastAccessTime: 0,
                LastWriteTime: 0,
                ChangeTime: 0,
                FileAttributes: attributes | FILE_ATTRIBUTE_HIDDEN.0,
            };
            // SAFETY: `handle` is open with `FILE_WRITE_ATTRIBUTES` and `basic` is valid.
            unsafe {
                SetFileInformationByHandle(
                    HANDLE(handle.as_raw_handle()),
                    FileBasicInfo,
                    (&raw const basic).cast(),
                    size_of_val(&basic) as u32,
                )?;
            }
        }
    }
    Ok(handle)
}

pub(super) fn open_file_in(
    parent: &fs::File,
    leaf: &str,
    desired_access: u32,
    share_access: u32,
) -> std::io::Result<fs::File> {
    use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_NORMAL;

    nt_create_relative(
        parent,
        leaf,
        desired_access,
        FILE_ATTRIBUTE_NORMAL.0,
        share_access,
        FILE_OPEN,
        FILE_NON_DIRECTORY_FILE,
    )
}

pub(super) fn create_new_file_in(
    parent: &fs::File,
    leaf: &str,
    desired_access: u32,
    share_access: u32,
) -> std::io::Result<fs::File> {
    use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_NORMAL;

    nt_create_relative(
        parent,
        leaf,
        desired_access,
        FILE_ATTRIBUTE_NORMAL.0,
        share_access,
        FILE_CREATE,
        FILE_NON_DIRECTORY_FILE,
    )
}

pub(super) fn dir_is_case_sensitive(dir: &fs::File) -> bool {
    const FILE_CASE_SENSITIVE_INFORMATION: u32 = 71;
    const FILE_CS_FLAG_CASE_SENSITIVE_DIR: u32 = 1;

    let mut iosb = IoStatusBlock {
        status: 0,
        information: 0,
    };
    let mut flags: u32 = 0;
    // SAFETY: `dir` is an open directory handle, and `iosb` and `flags` (4 bytes)
    // stay valid for the synchronous `NtQueryInformationFile` call.
    let status = unsafe {
        NtQueryInformationFile(
            HANDLE(dir.as_raw_handle()),
            &mut iosb,
            (&raw mut flags).cast(),
            size_of_val(&flags) as u32,
            FILE_CASE_SENSITIVE_INFORMATION,
        )
    };
    status == 0 && (flags & FILE_CS_FLAG_CASE_SENSITIVE_DIR) != 0
}

pub(super) struct ResolvedMovePath {
    pub(super) ancestor_components: Vec<std::ffi::OsString>,
    pub(super) ancestor_case_sensitive: bool,
    pub(super) tail: Vec<std::ffi::OsString>,
}

pub(super) fn resolve_move_path(path: &Path) -> Result<ResolvedMovePath> {
    let absolute = if path.is_relative() {
        std::env::current_dir()?.join(path)
    } else {
        path.to_path_buf()
    };
    let first_err = match fs::canonicalize(&absolute) {
        Ok(resolved) => {
            let dir = open_plain_dir(&resolved)?;
            let final_path = final_path_of(&dir)?;
            let ancestor_components = Path::new(&final_path)
                .components()
                .map(|c| c.as_os_str().to_os_string())
                .collect();
            return Ok(ResolvedMovePath {
                ancestor_components,
                ancestor_case_sensitive: dir_is_case_sensitive(&dir),
                tail: Vec::new(),
            });
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => error,
        Err(error) => return Err(error.into()),
    };

    enum TailPart {
        Normal(std::ffi::OsString),
        Parent,
    }

    let mut current = absolute;
    let mut raw_tail = Vec::new();
    let mut ancestor = loop {
        match current.components().next_back() {
            Some(Component::Normal(part)) => {
                raw_tail.push(TailPart::Normal(part.to_os_string()));
                current.pop();
            }
            Some(Component::CurDir) => {
                current.pop();
            }
            Some(Component::ParentDir) => {
                raw_tail.push(TailPart::Parent);
                current.pop();
            }
            _ => return Err(first_err.into()),
        }
        match fs::canonicalize(&current) {
            Ok(resolved) => break resolved,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        }
    };

    let mut had_parent = false;
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    for part in raw_tail.into_iter().rev() {
        match part {
            TailPart::Normal(name) => tail.push(name),
            TailPart::Parent => {
                had_parent = true;
                if tail.pop().is_none() && !ancestor.pop() {
                    return Err("Invalid folder path.".into());
                }
            }
        }
    }
    if had_parent {
        let mut normalized = ancestor.clone();
        for part in &tail {
            normalized.push(part);
        }
        if let Ok(resolved) = fs::canonicalize(&normalized) {
            let dir = open_plain_dir(&resolved)?;
            let final_path = final_path_of(&dir)?;
            let ancestor_components = Path::new(&final_path)
                .components()
                .map(|c| c.as_os_str().to_os_string())
                .collect();
            return Ok(ResolvedMovePath {
                ancestor_components,
                ancestor_case_sensitive: dir_is_case_sensitive(&dir),
                tail: Vec::new(),
            });
        }
        ancestor = fs::canonicalize(&ancestor)?;
    }

    let dir = open_plain_dir(&ancestor)?;
    let final_path = final_path_of(&dir)?;
    let ancestor_components = Path::new(&final_path)
        .components()
        .map(|c| c.as_os_str().to_os_string())
        .collect();
    Ok(ResolvedMovePath {
        ancestor_components,
        ancestor_case_sensitive: dir_is_case_sensitive(&dir),
        tail,
    })
}

pub(super) fn open_plain_subpath(
    root_dir: &fs::File,
    root_final: &std::ffi::OsStr,
    relative: &Path,
) -> Result<Option<(PathBuf, fs::File)>> {
    walk_plain_subpath(root_dir, root_final, relative, false)
}

pub(super) fn ensure_plain_folder_handle(
    root_dir: &fs::File,
    root_final: &std::ffi::OsStr,
    relative: &Path,
) -> Result<(PathBuf, fs::File)> {
    walk_plain_subpath(root_dir, root_final, relative, true)?
        .ok_or_else(|| "Library folder could not be created.".into())
}

fn walk_plain_subpath(
    root_dir: &fs::File,
    root_final: &std::ffi::OsStr,
    relative: &Path,
    create: bool,
) -> Result<Option<(PathBuf, fs::File)>> {
    let mut owned_handle: Option<fs::File> = None;
    let mut current_final = root_final.to_os_string();
    for component in relative.components() {
        let name = match component {
            Component::Normal(name) => name,
            Component::CurDir => continue,
            _ => return Err("Invalid relative folder path.".into()),
        };
        let name_str = name.to_str().ok_or("Invalid relative folder path.")?;
        let current_handle = owned_handle.as_ref().unwrap_or(root_dir);
        let next_handle = if create {
            ensure_dir_in(current_handle, name_str)?
        } else {
            match open_dir_in(current_handle, name_str) {
                Ok(handle) => handle,
                Err(error)
                    if error
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
                {
                    return Ok(None);
                }
                Err(error) => return Err(error),
            }
        };
        let next_final = final_path_of(&next_handle)?;
        let current_final_after = final_path_of(current_handle)?;
        if Path::new(&next_final).parent().map(Path::as_os_str) != Some(current_final.as_os_str())
            || current_final_after != current_final
        {
            return Err(if create {
                "Library folder changed during creation."
            } else {
                "Library folder changed during access."
            }
            .into());
        }
        owned_handle = Some(next_handle);
        current_final = next_final;
    }
    let handle = match owned_handle {
        Some(handle) => handle,
        None => root_dir.try_clone()?,
    };
    Ok(Some((PathBuf::from(current_final), handle)))
}

pub(super) fn rename_handle_into(
    file: &fs::File,
    target_dir: &fs::File,
    leaf_name: &str,
) -> windows::core::Result<()> {
    rename_handle_into_with_replace(file, target_dir, leaf_name, false)
}

pub(super) fn rename_handle_into_with_replace(
    file: &fs::File,
    target_dir: &fs::File,
    leaf_name: &str,
    replace: bool,
) -> windows::core::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Foundation::{E_FAIL, ERROR_IO_PENDING, NTSTATUS};
    use windows::Win32::Storage::FileSystem::{FILE_RENAME_INFO, FILE_RENAME_INFO_0};

    const FILE_RENAME_INFORMATION: u32 = 10;
    const FILE_RENAME_INFORMATION_EX: u32 = 65;
    const FILE_RENAME_REPLACE_IF_EXISTS: u32 = 0x0000_0001;
    const FILE_RENAME_POSIX_SEMANTICS: u32 = 0x0000_0002;
    const STATUS_INVALID_INFO_CLASS: i32 = 0xC000_0003u32 as i32;
    const STATUS_INVALID_PARAMETER: i32 = 0xC000_000Du32 as i32;
    const STATUS_NOT_SUPPORTED: i32 = 0xC000_00BBu32 as i32;

    let wide: Vec<u16> = std::ffi::OsStr::new(leaf_name).encode_wide().collect();
    let name_bytes = wide
        .len()
        .checked_mul(size_of::<u16>())
        .and_then(|len| u32::try_from(len).ok())
        .ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_INVALIDARG))?;
    let header_size = std::mem::offset_of!(FILE_RENAME_INFO, FileName);
    let buffer_bytes =
        (header_size + wide.len() * size_of::<u16>()).max(size_of::<FILE_RENAME_INFO>());
    let mut buffer = vec![0u64; buffer_bytes.div_ceil(size_of::<u64>())];
    let ptr = buffer.as_mut_ptr().cast::<u8>();
    let mut iosb = IoStatusBlock {
        status: 0,
        information: 0,
    };
    // SAFETY: `buffer` is 8-byte aligned (>= align_of::<FILE_RENAME_INFO>()) and large enough for
    // the header plus `wide`, `iosb` is valid for the synchronous call, and both handles remain
    // valid across `NtSetInformationFile(FileRenameInformationEx / FileRenameInformation)`.
    let status = unsafe {
        let info = ptr.cast::<FILE_RENAME_INFO>();
        (*info).RootDirectory = HANDLE(target_dir.as_raw_handle());
        (*info).FileNameLength = name_bytes;
        std::ptr::copy_nonoverlapping(
            wide.as_ptr(),
            ptr.add(header_size).cast::<u16>(),
            wide.len(),
        );
        if replace {
            (*info).Anonymous = FILE_RENAME_INFO_0 {
                Flags: FILE_RENAME_REPLACE_IF_EXISTS | FILE_RENAME_POSIX_SEMANTICS,
            };
            let ex_status = NtSetInformationFile(
                HANDLE(file.as_raw_handle()),
                &mut iosb,
                ptr.cast(),
                buffer_bytes as u32,
                FILE_RENAME_INFORMATION_EX,
            );
            if matches!(
                ex_status,
                STATUS_INVALID_PARAMETER | STATUS_NOT_SUPPORTED | STATUS_INVALID_INFO_CLASS
            ) {
                iosb = IoStatusBlock {
                    status: 0,
                    information: 0,
                };
                (*info).Anonymous = FILE_RENAME_INFO_0 { Flags: 0 };
                (*info).Anonymous = FILE_RENAME_INFO_0 {
                    ReplaceIfExists: true,
                };
                NtSetInformationFile(
                    HANDLE(file.as_raw_handle()),
                    &mut iosb,
                    ptr.cast(),
                    buffer_bytes as u32,
                    FILE_RENAME_INFORMATION,
                )
            } else {
                ex_status
            }
        } else {
            (*info).Anonymous = FILE_RENAME_INFO_0 {
                ReplaceIfExists: false,
            };
            NtSetInformationFile(
                HANDLE(file.as_raw_handle()),
                &mut iosb,
                ptr.cast(),
                buffer_bytes as u32,
                FILE_RENAME_INFORMATION,
            )
        }
    };
    if status != 0 {
        if status == STATUS_PENDING {
            return Err(windows::core::Error::from(ERROR_IO_PENDING));
        }
        NTSTATUS(status).ok()?;
        return Err(windows::core::Error::from(E_FAIL));
    }
    Ok(())
}

#[cfg(test)]
pub(super) fn path_within_root(actual: &std::ffi::OsStr, root: &Path) -> bool {
    let actual_path = Path::new(actual);
    let mut actual_components = actual_path.components();
    for expected in root.components() {
        let Some(component) = actual_components.next() else {
            return false;
        };
        if component.as_os_str() != expected.as_os_str() {
            return false;
        }
    }
    actual_components.next().is_some()
}

pub(super) fn file_identity(path: &Path) -> Option<[u64; 3]> {
    let file = fs::File::open(path).ok()?;
    handle_identity(&file)
}

pub(crate) fn handle_identity(file: &fs::File) -> Option<[u64; 3]> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info).ok()? };
    let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    let created = (u64::from(info.ftCreationTime.dwHighDateTime) << 32)
        | u64::from(info.ftCreationTime.dwLowDateTime);
    (index != 0).then_some([u64::from(info.dwVolumeSerialNumber), index, created])
}
