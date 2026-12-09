//! Protected Windows DACLs for private files, directories, processes and threads.
//!
//! New objects receive a protected DACL at creation, rather than exposing a
//! secret under an inherited DACL before tightening it. Readers inspect the
//! opened handle and never repair an untrusted file.

#![allow(unsafe_code)]

use std::{
    fs::File,
    io,
    mem::{size_of, size_of_val, zeroed},
    os::windows::{ffi::OsStrExt, io::AsRawHandle, io::FromRawHandle},
    path::Path,
    ptr::{null, null_mut},
};

use windows_sys::Win32::{
    Foundation::{CloseHandle, LocalFree, ERROR_ALREADY_EXISTS, HANDLE, INVALID_HANDLE_VALUE},
    Security::{
        AddAccessAllowedAceEx,
        Authorization::{GetSecurityInfo, SetSecurityInfo, SE_FILE_OBJECT, SE_KERNEL_OBJECT},
        CreateWellKnownSid, EqualSid, GetAce, GetLengthSid, GetTokenInformation, InitializeAcl,
        InitializeSecurityDescriptor, IsWellKnownSid, SetSecurityDescriptorControl,
        SetSecurityDescriptorDacl, SetSecurityDescriptorOwner, TokenUser,
        WinBuiltinAdministratorsSid, WinCreatorOwnerRightsSid, WinLocalSystemSid,
        ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_REVISION, CONTAINER_INHERIT_ACE,
        DACL_SECURITY_INFORMATION, OBJECT_INHERIT_ACE, OWNER_SECURITY_INFORMATION,
        PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES,
        SECURITY_DESCRIPTOR, SECURITY_MAX_SID_SIZE, SE_DACL_PROTECTED, TOKEN_QUERY, TOKEN_USER,
    },
    Storage::FileSystem::{
        CreateDirectoryW, CreateFileW, GetFileInformationByHandle, GetFileType,
        BY_HANDLE_FILE_INFORMATION, CREATE_NEW, DELETE, FILE_ALL_ACCESS, FILE_ATTRIBUTE_DIRECTORY,
        FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT, FILE_DELETE_CHILD,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_EXECUTE,
        FILE_GENERIC_READ, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_READ_EA,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TRAVERSE, FILE_TYPE_DISK,
        OPEN_EXISTING, READ_CONTROL, WRITE_DAC,
    },
    System::Threading::{
        GetCurrentProcess, GetCurrentThread, OpenProcessToken, PROCESS_ALL_ACCESS,
        PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE as SYNCHRONIZE, PROCESS_TERMINATE,
        THREAD_ALL_ACCESS, THREAD_QUERY_LIMITED_INFORMATION,
    },
};

struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: Handle owns a valid handle returned by a successful Win32 call.
        unsafe { CloseHandle(self.0) };
    }
}

pub(crate) fn wide(path: &Path) -> io::Result<Vec<u16>> {
    // Verbatim Win32 paths bypass MAX_PATH and disable Windows normalization,
    // so resolve relative paths and normalize separators and dot components
    // before prefixing. std::path::absolute preserves already-verbatim inputs.
    let path = std::path::absolute(path)?;
    let mut value: Vec<u16> = path.as_os_str().encode_wide().collect();
    if value.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path contains NUL",
        ));
    }
    // A device path (`\\.\...`, such as a named pipe) is already exempt from
    // MAX_PATH and must never be rewritten as a UNC share.
    let verbatim: Vec<u16> = r"\\?\".encode_utf16().collect();
    let device: Vec<u16> = r"\\.\".encode_utf16().collect();
    if !value.starts_with(&verbatim) && !value.starts_with(&device) {
        value = if value.starts_with(&[b'\\' as u16, b'\\' as u16]) {
            r"\\?\UNC\"
                .encode_utf16()
                .chain(value.into_iter().skip(2))
                .collect()
        } else {
            verbatim.into_iter().chain(value).collect()
        };
    }
    value.push(0);
    Ok(value)
}

struct User(Vec<usize>);

fn call_error(call: &str, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{call}: {error}"))
}

impl User {
    fn current() -> io::Result<Self> {
        let mut token = null_mut();
        // SAFETY: The pseudo process handle is valid and token is a writable output.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return Err(call_error("OpenProcessToken", io::Error::last_os_error()));
        }
        let token = Handle(token);
        let mut bytes = 0;
        // SAFETY: A null buffer with length zero requests the required buffer size.
        unsafe { GetTokenInformation(token.0, TokenUser, null_mut(), 0, &mut bytes) };
        if (bytes as usize) < size_of::<TOKEN_USER>() {
            return Err(call_error(
                "GetTokenInformation(TokenUser size)",
                io::Error::last_os_error(),
            ));
        }
        let mut user = Self(vec![0; (bytes as usize).div_ceil(size_of::<usize>())]);
        // SAFETY: The pointer-aligned buffer has at least bytes bytes and retains
        // the embedded SID for the lifetime of User.
        if unsafe {
            GetTokenInformation(
                token.0,
                TokenUser,
                user.0.as_mut_ptr().cast(),
                bytes,
                &mut bytes,
            )
        } == 0
        {
            return Err(call_error(
                "GetTokenInformation(TokenUser)",
                io::Error::last_os_error(),
            ));
        }
        Ok(user)
    }

    fn sid(&self) -> PSID {
        // SAFETY: current initialized an aligned TOKEN_USER and its embedded SID.
        unsafe { (*(self.0.as_ptr().cast::<TOKEN_USER>())).User.Sid }
    }
}

/// Restricts newly opened handles to this process using a protected DACL.
///
/// Exactly two allowed ACEs grant only `PROCESS_QUERY_LIMITED_INFORMATION`,
/// `SYNCHRONIZE` and `PROCESS_TERMINATE`: one for the token user and one for
/// OWNER RIGHTS (`S-1-3-4`). OWNER RIGHTS replaces the owner's implicit
/// `READ_CONTROL` and `WRITE_DAC`, preventing the user from restoring a broader
/// DACL. These are deliberately the only rights kept: the daemon's process
/// queries, launch-nonce checks and job-object handling open module processes
/// with exactly these rights. The daemon's own spawn handle predates this change
/// and keeps its original rights; do not broaden the DACL to accommodate it.
///
/// Call at the top of `main`, before reading any secrets. This is defense in
/// depth, not a security boundary: any process holding enabled
/// `SeDebugPrivilege` (such as an elevated administrator) bypasses the process
/// DACL and can still access memory, and memory exposed before the
/// call is not protected. Handles already opened retain their access rights.
/// The entire DACL is built before a single `SetSecurityInfo` call applies it;
/// failures identify the failing Win32 call and never apply a partial DACL.
/// On other operating systems, this function does nothing and returns `Ok(())`.
pub fn restrict_current_process() -> io::Result<()> {
    let user = User::current()?;
    let mut acl = kernel_acl(&user, PROCESS_USER_ACCESS, None)?;
    // SAFETY: GetCurrentProcess supplies a valid pseudo handle with WRITE_DAC.
    // The completed ACL stays live for the single call that replaces the DACL;
    // no owner, group or SACL pointers are used with these security flags.
    let status = unsafe {
        SetSecurityInfo(
            GetCurrentProcess(),
            SE_KERNEL_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            acl.as_mut_ptr().cast(),
            null_mut(),
        )
    };
    if status != 0 {
        return Err(call_error(
            "SetSecurityInfo(process DACL)",
            io::Error::from_raw_os_error(status as i32),
        ));
    }
    Ok(())
}

const PROCESS_USER_ACCESS: u32 =
    PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE | PROCESS_TERMINATE;

pub(crate) fn protect_current_thread() -> io::Result<()> {
    let mut acl = thread_acl(&User::current()?)?;
    // SAFETY: GetCurrentThread supplies a valid pseudo handle with WRITE_DAC.
    // The ACL stays live for the call, which does not use owner, group or SACL pointers.
    let status = unsafe {
        SetSecurityInfo(
            GetCurrentThread(),
            SE_KERNEL_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            acl.as_mut_ptr().cast(),
            null_mut(),
        )
    };
    if status != 0 {
        return Err(call_error(
            "SetSecurityInfo(thread DACL)",
            io::Error::from_raw_os_error(status as i32),
        ));
    }
    Ok(())
}

fn kernel_acl(user: &User, user_access: u32, system_access: Option<u32>) -> io::Result<Vec<u32>> {
    let mut owner = [0u32; (SECURITY_MAX_SID_SIZE as usize).div_ceil(size_of::<u32>())];
    let mut system = owner;
    let mut owner_bytes = size_of_val(&owner) as u32;
    let mut system_bytes = size_of_val(&system) as u32;
    let owner_sid = owner.as_mut_ptr().cast();
    let system_sid = system.as_mut_ptr().cast();
    // SAFETY: The aligned buffers are large enough for either well-known SID.
    if unsafe {
        CreateWellKnownSid(
            WinCreatorOwnerRightsSid,
            null_mut(),
            owner_sid,
            &mut owner_bytes,
        )
    } == 0
    {
        return Err(call_error(
            "CreateWellKnownSid(OWNER RIGHTS)",
            io::Error::last_os_error(),
        ));
    }
    let system_ace = if let Some(access) = system_access {
        // SAFETY: The aligned SID buffer stays live until the ACE is copied.
        if unsafe {
            CreateWellKnownSid(WinLocalSystemSid, null_mut(), system_sid, &mut system_bytes)
        } == 0
        {
            return Err(call_error(
                "CreateWellKnownSid(SYSTEM)",
                io::Error::last_os_error(),
            ));
        }
        Some((system_sid, access, system_bytes))
    } else {
        None
    };
    // OWNER RIGHTS removes the owner's implicit WRITE_DAC and READ_CONTROL.
    // Without it, another process under the same account could restore a wider DACL.
    // SAFETY: User retains the SID from GetTokenInformation.
    let user_bytes = unsafe { GetLengthSid(user.sid()) };
    let aces = system_ace.into_iter().chain([
        (user.sid(), user_access, user_bytes),
        (owner_sid, user_access, owner_bytes),
    ]);
    let bytes = size_of::<ACL>()
        + aces
            .clone()
            .map(|(_, _, bytes)| {
                size_of::<ACCESS_ALLOWED_ACE>() - size_of::<u32>() + bytes as usize
            })
            .sum::<usize>();
    let mut acl = vec![0u32; bytes.div_ceil(size_of::<u32>())];
    let acl_ptr = acl.as_mut_ptr().cast();
    // SAFETY: The aligned buffer has room for an ACL header and all the ACEs.
    if unsafe { InitializeAcl(acl_ptr, size_of_val(acl.as_slice()) as u32, ACL_REVISION) } == 0 {
        return Err(call_error(
            "InitializeAcl(kernel object)",
            io::Error::last_os_error(),
        ));
    }
    for (sid, access, _) in aces {
        // SAFETY: The SID is live and copied into the initialized ACL.
        if unsafe { AddAccessAllowedAceEx(acl_ptr, ACL_REVISION, 0, access, sid) } == 0 {
            return Err(call_error(
                "AddAccessAllowedAceEx(kernel object)",
                io::Error::last_os_error(),
            ));
        }
    }
    Ok(acl)
}

fn thread_acl(user: &User) -> io::Result<Vec<u32>> {
    kernel_acl(
        user,
        SYNCHRONIZE | THREAD_QUERY_LIMITED_INFORMATION,
        Some(THREAD_ALL_ACCESS),
    )
}

pub(crate) fn with_child_security<T>(
    create: impl FnOnce(&SECURITY_ATTRIBUTES, &SECURITY_ATTRIBUTES) -> io::Result<T>,
) -> io::Result<T> {
    let user = User::current()?;
    let mut process_acl = kernel_acl(&user, PROCESS_USER_ACCESS, Some(PROCESS_ALL_ACCESS))?;
    let mut thread_acl = thread_acl(&user)?;
    with_descriptor(&user, &mut process_acl, |process| {
        with_descriptor(&user, &mut thread_acl, |thread| create(process, thread))
    })
}

/// What the user (and the owner, through OWNER RIGHTS) keeps on a sealed
/// launch copy: read and run it, and delete it once it is no longer in use.
pub(crate) const SEALED_FILE_ACCESS: u32 = FILE_GENERIC_READ | FILE_GENERIC_EXECUTE | DELETE;

/// What the user keeps on a sealed launch folder: list, traverse and read it,
/// and remove it and its entries. Not add a file or folder, or change its DACL.
pub(crate) const SEALED_FOLDER_ACCESS: u32 = FILE_LIST_DIRECTORY
    | FILE_TRAVERSE
    | FILE_READ_ATTRIBUTES
    | FILE_READ_EA
    | READ_CONTROL
    | SYNCHRONIZE
    | DELETE
    | FILE_DELETE_CHILD;

/// Replace the DACL of an open file or folder, through that handle (opened
/// with `WRITE_DAC`), with a protected one: SYSTEM full access, and only
/// `user_access` for the token user and for OWNER RIGHTS. The OWNER RIGHTS
/// entry removes the owner's implicit `WRITE_DAC`, so another program running
/// as the same user cannot widen it again.
pub(crate) fn seal_handle_dacl(handle: HANDLE, user_access: u32) -> io::Result<()> {
    let user = User::current()?;
    let mut acl = kernel_acl(&user, user_access, Some(FILE_ALL_ACCESS))?;
    // SAFETY: handle is live with WRITE_DAC and the ACL stays live for the
    // call; no owner, group or SACL pointers are passed.
    let error = unsafe {
        SetSecurityInfo(
            handle,
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            acl.as_mut_ptr().cast(),
            null(),
        )
    };
    if error != 0 {
        return Err(call_error(
            "SetSecurityInfo(sealed DACL)",
            io::Error::from_raw_os_error(error as i32),
        ));
    }
    Ok(())
}

/// Check that a child created under `with_child_security` still carries
/// those DACLs: only SYSTEM may hold more than the narrow user rights, and an
/// OWNER RIGHTS entry must be present so the owner cannot regain `WRITE_DAC`.
/// Denials are accepted; unknown entry types and a null DACL are refused.
pub(crate) fn verify_child_security(process: HANDLE, thread: HANDLE) -> io::Result<()> {
    verify_kernel_dacl(process, PROCESS_USER_ACCESS)
        .map_err(|error| call_error("process DACL", error))?;
    verify_kernel_dacl(thread, SYNCHRONIZE | THREAD_QUERY_LIMITED_INFORMATION)
        .map_err(|error| call_error("thread DACL", error))
}

fn verify_kernel_dacl(handle: HANDLE, user_access: u32) -> io::Result<()> {
    let mut security = Security {
        descriptor: null_mut(),
        owner: null_mut(),
        dacl: null_mut(),
    };
    // SAFETY: The handle is a live creation handle with READ_CONTROL; the
    // output pointers are writable and the descriptor retains the DACL.
    let error = unsafe {
        GetSecurityInfo(
            handle,
            SE_KERNEL_OBJECT,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            &mut security.dacl,
            null_mut(),
            &mut security.descriptor,
        )
    };
    if error != 0 {
        return Err(io::Error::from_raw_os_error(error as i32));
    }
    if security.dacl.is_null() {
        return Err(insecure("null DACL grants unrestricted access"));
    }
    let mut owner_rights = false;
    // SAFETY: GetSecurityInfo returned a valid ACL in the live descriptor.
    let count = unsafe { (*security.dacl).AceCount };
    for index in 0..u32::from(count) {
        let mut raw = null_mut();
        // SAFETY: index is within this live ACL's ACE count.
        if unsafe { GetAce(security.dacl, index, &mut raw) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: GetAce returned a valid ACE header inside the descriptor.
        let header = unsafe { &*raw.cast::<ACE_HEADER>() };
        match header.AceType {
            1 => continue,
            0 => {}
            _ => return Err(insecure("unsupported DACL entry type")),
        }
        if usize::from(header.AceSize) < size_of::<ACCESS_ALLOWED_ACE>() {
            return Err(insecure("truncated DACL entry"));
        }
        // SAFETY: This is a validated access-allowed ACE whose SID lies
        // inside the descriptor returned by Windows.
        let ace = unsafe { &*raw.cast::<ACCESS_ALLOWED_ACE>() };
        let sid: PSID = std::ptr::addr_of!(ace.SidStart).cast_mut().cast();
        // SAFETY: The SID stays live with the descriptor.
        if unsafe { IsWellKnownSid(sid, WinLocalSystemSid) } != 0 {
            continue;
        }
        // SAFETY: As above.
        if unsafe { IsWellKnownSid(sid, WinCreatorOwnerRightsSid) } != 0 {
            owner_rights = true;
        }
        if ace.Mask & !user_access != 0 {
            return Err(insecure("DACL grants more than the protected rights"));
        }
    }
    if !owner_rights {
        return Err(insecure("DACL has no OWNER RIGHTS entry"));
    }
    Ok(())
}

struct OwnerAcl(Vec<u32>);

impl OwnerAcl {
    fn new(user: &User, directory: bool) -> io::Result<Self> {
        // SAFETY: user owns a valid token SID for the duration of this call.
        let sid_bytes = unsafe { GetLengthSid(user.sid()) } as usize;
        let bytes =
            size_of::<ACL>() + size_of::<ACCESS_ALLOWED_ACE>() - size_of::<u32>() + sid_bytes;
        let mut acl = Self(vec![0; bytes.div_ceil(size_of::<u32>())]);
        let flags = if directory {
            OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE
        } else {
            0
        };
        // SAFETY: The aligned ACL buffer fits its header and one ACE. The SID is
        // copied into the ACL by AddAccessAllowedAceEx.
        if unsafe {
            InitializeAcl(
                acl.as_mut_ptr(),
                (acl.0.len() * size_of::<u32>()) as u32,
                ACL_REVISION,
            ) == 0
                || AddAccessAllowedAceEx(
                    acl.as_mut_ptr(),
                    ACL_REVISION,
                    flags,
                    FILE_ALL_ACCESS,
                    user.sid(),
                ) == 0
        } {
            return Err(io::Error::last_os_error());
        }
        Ok(acl)
    }

    fn as_mut_ptr(&mut self) -> *mut ACL {
        self.0.as_mut_ptr().cast()
    }
}

pub(crate) fn with_security<T>(
    directory: bool,
    create: impl FnOnce(&SECURITY_ATTRIBUTES) -> io::Result<T>,
) -> io::Result<T> {
    let user = User::current()?;
    let mut acl = OwnerAcl::new(&user, directory)?;
    with_descriptor(&user, &mut acl.0, create)
}

fn with_descriptor<T>(
    user: &User,
    acl: &mut [u32],
    create: impl FnOnce(&SECURITY_ATTRIBUTES) -> io::Result<T>,
) -> io::Result<T> {
    // SAFETY: SECURITY_DESCRIPTOR is a plain Win32 output structure.
    let mut descriptor: SECURITY_DESCRIPTOR = unsafe { zeroed() };
    let descriptor_ptr = (&mut descriptor as *mut SECURITY_DESCRIPTOR).cast();
    // SAFETY: All buffers are aligned and remain live until create returns. The
    // owner is explicit because an elevated token can default to Administrators.
    if unsafe {
        InitializeSecurityDescriptor(descriptor_ptr, 1) == 0
            || SetSecurityDescriptorOwner(descriptor_ptr, user.sid(), 0) == 0
            || SetSecurityDescriptorDacl(descriptor_ptr, 1, acl.as_mut_ptr().cast(), 0) == 0
            || SetSecurityDescriptorControl(descriptor_ptr, SE_DACL_PROTECTED, SE_DACL_PROTECTED)
                == 0
    } {
        return Err(io::Error::last_os_error());
    }
    create(&SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor_ptr,
        bInheritHandle: 0,
    })
}

/// Create a new file with a protected DACL granting only the current user full
/// access. An existing path is never opened or truncated.
pub fn create_private_file(path: &Path) -> io::Result<File> {
    let name = wide(path)?;
    with_security(false, |attributes| {
        // SAFETY: name is terminated and attributes references live security
        // storage. CREATE_NEW prevents opening an existing file or reparse point.
        let raw = unsafe {
            CreateFileW(
                name.as_ptr(),
                FILE_ALL_ACCESS,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                attributes,
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
                null_mut(),
            )
        };
        if raw == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: CreateFileW returned a new owned handle; File takes ownership.
        Ok(unsafe { File::from_raw_handle(raw) })
    })
}

fn open_directory(path: &Path, access: u32) -> io::Result<Handle> {
    let name = wide(path)?;
    // SAFETY: name is terminated. OPEN_REPARSE_POINT opens the final link itself.
    let raw = unsafe {
        CreateFileW(
            name.as_ptr(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            null(),
            OPEN_EXISTING,
            FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS,
            null_mut(),
        )
    };
    if raw == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let handle = Handle(raw);
    let attributes = disk_attributes(handle.0)?;
    if attributes & FILE_ATTRIBUTE_DIRECTORY == 0 || attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not an ordinary directory",
        ));
    }
    Ok(handle)
}

fn disk_attributes(handle: HANDLE) -> io::Result<u32> {
    // SAFETY: BY_HANDLE_FILE_INFORMATION is a plain Win32 output structure.
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { zeroed() };
    // SAFETY: handle is live and info is a correctly sized writable output.
    if unsafe { GetFileInformationByHandle(handle, &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: handle is live; GetFileType has no output pointers.
    if unsafe { GetFileType(handle) } != FILE_TYPE_DISK {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a disk file",
        ));
    }
    Ok(info.dwFileAttributes)
}

pub(crate) fn create_private_directory_exclusive(path: &Path) -> io::Result<()> {
    let name = wide(path)?;
    with_security(true, |attributes| {
        // SAFETY: name is terminated and the descriptor/ACL outlive this call.
        if unsafe { CreateDirectoryW(name.as_ptr(), attributes) } != 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    })
}

fn create_all(path: &Path) -> io::Result<bool> {
    if path.as_os_str().is_empty() {
        return Ok(false);
    }
    match std::fs::symlink_metadata(path) {
        Ok(_) => return open_directory(path, READ_CONTROL).map(|_| false),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    if let Some(parent) = path.parent() {
        create_all(parent)?;
    }
    match create_private_directory_exclusive(path) {
        Ok(()) => Ok(true),
        Err(error) if error.raw_os_error() == Some(ERROR_ALREADY_EXISTS as i32) => {
            open_directory(path, READ_CONTROL).map(|_| false)
        }
        Err(error) => Err(error),
    }
}

/// Create missing directories with a protected DACL granting only the current
/// user access. Existing directories are left untouched; an existing path
/// inspected by this operation must be an ordinary directory, not a reparse point.
pub fn create_missing_private_dirs(path: &Path) -> io::Result<()> {
    create_all(path).map(|_| ())
}

/// Create missing directories with a protected owner-only DACL and tighten the
/// requested directory if it already exists. Foreign owners and reparse points
/// are refused. Unprotected descendants lose broad inherited grants too;
/// protected child DACLs are deliberately preserved by Windows.
pub fn create_private_dir(path: &Path) -> io::Result<()> {
    // New directories have their final DACL from first visibility. Only an
    // existing directory needs its permissions narrowed after opening it.
    if create_all(path)? {
        return Ok(());
    }
    let handle = open_directory(path, READ_CONTROL | WRITE_DAC)?;
    let user = User::current()?;
    let security = Security::query(handle.0)?;
    security.verify_owner(&user)?;
    let mut acl = OwnerAcl::new(&user, true)?;
    // Windows can bypass directory traversal checks, so narrowing only the
    // parent would not protect existing descendants. SetSecurityInfo propagates
    // the inheritable ACE while preserving explicitly protected child DACLs.
    // SAFETY: handle and ACL are live. Owner, group and SACL are unchanged.
    let error = unsafe {
        SetSecurityInfo(
            handle.0,
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            acl.as_mut_ptr(),
            null(),
        )
    };
    if error != 0 {
        return Err(io::Error::from_raw_os_error(error as i32));
    }
    Ok(())
}

struct Security {
    descriptor: PSECURITY_DESCRIPTOR,
    owner: PSID,
    dacl: *mut ACL,
}

impl Drop for Security {
    fn drop(&mut self) {
        // SAFETY: GetSecurityInfo allocated this descriptor with LocalAlloc.
        unsafe { LocalFree(self.descriptor) };
    }
}

fn insecure(reason: &str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, reason)
}

impl Security {
    fn query(handle: HANDLE) -> io::Result<Self> {
        let mut security = Self {
            descriptor: null_mut(),
            owner: null_mut(),
            dacl: null_mut(),
        };
        // SAFETY: The handle is borrowed from a live File or Handle. Output
        // pointers are writable, and the descriptor retains its owner and DACL.
        let error = unsafe {
            GetSecurityInfo(
                handle,
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                &mut security.owner,
                null_mut(),
                &mut security.dacl,
                null_mut(),
                &mut security.descriptor,
            )
        };
        if error != 0 {
            return Err(io::Error::from_raw_os_error(error as i32));
        }
        Ok(security)
    }

    fn verify_owner(&self, user: &User) -> io::Result<()> {
        // SYSTEM and Administrators are accepted as owners for the same reason
        // they are accepted in the DACL: they can bypass file security anyway.
        // A file written by an elevated process is owned by Administrators, so
        // refusing that owner would lock out files an older daemon wrote while
        // adding no protection.
        // SAFETY: Both SIDs belong to live Win32 token/security buffers.
        let trusted = !self.owner.is_null()
            && unsafe {
                EqualSid(self.owner, user.sid()) != 0
                    || IsWellKnownSid(self.owner, WinLocalSystemSid) != 0
                    || IsWellKnownSid(self.owner, WinBuiltinAdministratorsSid) != 0
            };
        if !trusted {
            return Err(insecure(
                "owner is not the current user, SYSTEM or Administrators",
            ));
        }
        Ok(())
    }

    fn verify(&self, user: &User) -> io::Result<()> {
        self.verify_owner(user)?;
        // A null or absent DACL grants unrestricted access, unlike an empty DACL.
        if self.dacl.is_null() {
            return Err(insecure("null DACL grants unrestricted access"));
        }
        // SAFETY: GetSecurityInfo returned a valid ACL in the live descriptor.
        let count = unsafe { (*self.dacl).AceCount };
        for index in 0..u32::from(count) {
            let mut raw = null_mut();
            // SAFETY: index is within this live ACL's ACE count.
            if unsafe { GetAce(self.dacl, index, &mut raw) } == 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: GetAce returned a valid ACE header inside the descriptor.
            let header = unsafe { &*raw.cast::<ACE_HEADER>() };
            // Native ACE types 0 and 1 are ACCESS_ALLOWED and ACCESS_DENIED.
            // Denials cannot widen access. Unrecognized grant types (including
            // conditional/object ACEs) are refused rather than guessed at.
            match header.AceType {
                1 => continue,
                0 => {}
                _ => return Err(insecure("unsupported DACL entry type")),
            }
            if usize::from(header.AceSize) < size_of::<ACCESS_ALLOWED_ACE>() {
                return Err(insecure("truncated DACL entry"));
            }
            // SAFETY: This is a validated access-allowed ACE; its variable SID
            // is part of the valid security descriptor returned by Windows.
            let ace = unsafe { &*raw.cast::<ACCESS_ALLOWED_ACE>() };
            let sid: PSID = std::ptr::addr_of!(ace.SidStart).cast_mut().cast();
            // SAFETY: The SID and token user buffers remain live.
            // SYSTEM and Administrators may hold grants: both can already take
            // ownership of any file and rewrite its ACL, so refusing their
            // entries would add no protection and would reject every file an
            // elevated process wrote.
            let trusted = unsafe {
                EqualSid(sid, user.sid()) != 0
                    || IsWellKnownSid(sid, WinLocalSystemSid) != 0
                    || IsWellKnownSid(sid, WinBuiltinAdministratorsSid) != 0
            };
            if ace.Mask != 0 && !trusted {
                return Err(insecure("DACL grants access to another user or group"));
            }
        }
        Ok(())
    }
}

/// Verify the owner and DACL of an already opened credential file. Grants may
/// name only the current user, SYSTEM or Administrators. Null DACLs and unknown
/// ACE types fail closed. This function does not change security or reopen a path.
pub fn verify_owner_only(file: &File) -> io::Result<()> {
    let handle = file.as_raw_handle();
    if disk_attributes(handle)? & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
        return Err(insecure("not an ordinary file"));
    }
    Security::query(handle)?.verify(&User::current()?)
}

/// Verify an existing publication directory without changing its security.
/// This prevents publishing into a redirected directory another user controls.
pub fn verify_private_dir(path: &Path) -> io::Result<()> {
    let handle = open_directory(path, READ_CONTROL)?;
    Security::query(handle.0)?.verify(&User::current()?)
}

pub(crate) fn verify_private_dir_handle(file: &File) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    Security::query(file.as_raw_handle())?.verify(&User::current()?)
}

/// Check the owner of a regular file or directory without following its final
/// component or requiring a private access control list. Only the token user is accepted.
pub fn verify_current_owner(path: &Path, directory: bool) -> io::Result<()> {
    let security = if directory {
        Security::query(open_directory(path, READ_CONTROL)?.0)?
    } else {
        use std::os::windows::fs::OpenOptionsExt;
        let file = std::fs::OpenOptions::new()
            .access_mode(READ_CONTROL)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        let handle = file.as_raw_handle();
        if disk_attributes(handle)? & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT) != 0
        {
            return Err(insecure("not an ordinary file"));
        }
        Security::query(handle)?
    };
    let user = User::current()?;
    // SAFETY: Both security identifiers belong to live Win32 token/security buffers.
    if security.owner.is_null() || unsafe { EqualSid(security.owner, user.sid()) } == 0 {
        return Err(insecure("owner is not the current user"));
    }
    Ok(())
}

#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
#[cfg(test)]
mod tests;

#[cfg(test)]
mod process_restriction_tests;
