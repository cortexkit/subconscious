use super::*;
use crate::{windows_spawn, ExecutableCapture};
use cortexkit_test_support::ScratchDir;
use std::{
    fs,
    os::windows::{
        ffi::OsStrExt as _,
        io::{AsHandle as _, OwnedHandle},
        process::CommandExt as _,
    },
    path::{Path, PathBuf},
    process::{Child, Command},
};
use windows_sys::Win32::{
    Foundation::DuplicateHandle,
    Storage::FileSystem::{
        DefineDosDeviceW, GetLogicalDrives, DDD_EXACT_MATCH_ON_REMOVE, DDD_NO_BROADCAST_SYSTEM,
        DDD_REMOVE_DEFINITION,
    },
    System::Threading::{
        GetCurrentProcess, CREATE_SUSPENDED, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    },
};

/// A child that never runs an instruction and ends with the test.
struct Suspended(Child);

impl Suspended {
    fn start(program: &Path) -> Self {
        Self(
            Command::new(program)
                .creation_flags(CREATE_SUSPENDED)
                .spawn()
                .unwrap(),
        )
    }
}

impl Drop for Suspended {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn copy_of_this_program(path: &Path) {
    fs::copy(std::env::current_exe().unwrap(), path).unwrap();
}

fn whoami() -> PathBuf {
    PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32/whoami.exe")
}

#[test]
fn windows_image_check_accepts_only_the_file_that_runs() {
    let scratch = ScratchDir::new("windows-image-check");
    let program = scratch.join("program.exe");
    let same_bytes = scratch.join("same-bytes.exe");
    copy_of_this_program(&program);
    copy_of_this_program(&same_bytes);
    let child = Suspended::start(&program);
    let runs = |path: &Path| runs_file(child.0.as_handle(), &File::open(path).unwrap()).unwrap();
    assert!(runs(&program), "the running file");
    assert!(!runs(&same_bytes), "a copy of the same bytes");
    assert!(!runs(&whoami()), "another program");
}

#[test]
fn windows_image_check_fails_closed_without_the_needed_access() {
    let scratch = ScratchDir::new("windows-image-access");
    let program = scratch.join("program.exe");
    copy_of_this_program(&program);
    let child = Suspended::start(&program);
    let held = File::open(&program).unwrap();
    assert!(runs_file(child.0.as_handle(), &held).unwrap());

    // A process handle that cannot answer the query.
    let mut limited = null_mut();
    // SAFETY: Both process handles are live for the call and limited is a
    // writable output.
    let limited = unsafe {
        let this = GetCurrentProcess();
        assert_ne!(
            DuplicateHandle(
                this,
                child.0.as_raw_handle(),
                this,
                &mut limited,
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                0,
                0,
            ),
            0
        );
        OwnedHandle::from_raw_handle(limited)
    };
    let error = runs_file(limited.as_handle(), &held).unwrap_err();
    assert!(error.to_string().contains("0xc0000022"), "{error}");

    // A file whose access list no longer allows the held handle to be
    // reopened for the comparison.
    let denied = Command::new("icacls")
        .arg(&program)
        .args(["/deny", "*S-1-1-0:(X)"])
        .output()
        .unwrap();
    assert!(denied.status.success(), "{denied:?}");
    let error = runs_file(child.0.as_handle(), &held).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{error}");
}

#[test]
fn windows_bind_refuses_a_child_that_runs_another_file() {
    let scratch = ScratchDir::new("windows-bind-image");
    let captured = scratch.join("captured.exe");
    let other = scratch.join("other.exe");
    copy_of_this_program(&captured);
    copy_of_this_program(&other);
    let capture = ExecutableCapture::open(&captured).unwrap();
    for program in [other, whoami()] {
        let child = Suspended::start(&program);
        let error = capture.bind_held(&child.0).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{error}");
    }

    let environment = windows_spawn::Environment::from_entries([], []).unwrap();
    let start =
        |program: &Path| windows_spawn::spawn_app(program, [], &environment, &scratch, 0).unwrap();
    let child = start(capture.path());
    let image = capture.bind_protected(&child).unwrap();
    assert!(image.runs_file(&File::open(&captured).unwrap()).unwrap());
    let capture = ExecutableCapture::open(&captured).unwrap();
    let error = capture
        .bind_protected(&start(&scratch.join("other.exe")))
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{error}");
}

/// A drive letter nothing else uses, pointed at a scratch folder. It is
/// removed on drop, which also runs when an assertion fails.
struct ScratchDrive {
    name: [u16; 3],
    target: Option<Vec<u16>>,
}

impl ScratchDrive {
    fn new(folder: &Path) -> Self {
        // SAFETY: GetLogicalDrives takes no arguments and returns a bit mask.
        let used = unsafe { GetLogicalDrives() };
        let letter = (b'H'..=b'Z')
            .rev()
            .find(|letter| used & (1 << (letter - b'A')) == 0)
            .expect("a free drive letter");
        let mut drive = Self {
            name: [u16::from(letter), u16::from(b':'), 0],
            target: None,
        };
        drive.point_at(folder);
        drive
    }

    fn root(&self) -> PathBuf {
        PathBuf::from(format!(r"{}:\", self.name[0] as u8 as char))
    }

    fn point_at(&mut self, folder: &Path) {
        self.remove();
        let target: Vec<u16> = folder.as_os_str().encode_wide().chain([0]).collect();
        // SAFETY: Both names are NUL terminated and live for the call.
        let defined = unsafe {
            DefineDosDeviceW(DDD_NO_BROADCAST_SYSTEM, self.name.as_ptr(), target.as_ptr())
        };
        assert_ne!(defined, 0, "{}", io::Error::last_os_error());
        self.target = Some(target);
    }

    fn remove(&mut self) {
        let Some(target) = self.target.take() else {
            return;
        };
        // SAFETY: Both names are NUL terminated and live for the call. The
        // exact match removes only the definition this value created.
        unsafe {
            DefineDosDeviceW(
                DDD_NO_BROADCAST_SYSTEM | DDD_REMOVE_DEFINITION | DDD_EXACT_MATCH_ON_REMOVE,
                self.name.as_ptr(),
                target.as_ptr(),
            );
        }
    }
}

impl Drop for ScratchDrive {
    fn drop(&mut self) {
        self.remove();
    }
}

#[test]
fn windows_private_copy_refuses_another_program_started_under_its_path() {
    let scratch = ScratchDir::new("windows-image-same-path");
    let (genuine, replaced) = (scratch.join("genuine"), scratch.join("replaced"));
    fs::create_dir(&genuine).unwrap();
    crate::windows_acl::create_private_dir(&genuine.join("copies")).unwrap();
    let source = scratch.join("app.exe");
    copy_of_this_program(&source);

    // Declared before the copy and children so it is removed after them.
    let mut drive = ScratchDrive::new(&genuine);
    let copies = drive.root().join("copies");
    let copy = ExecutableCapture::open_local_immutable(&source)
        .unwrap()
        .copy_private(&copies, &copies, u64::MAX)
        .unwrap();
    let environment = windows_spawn::Environment::from_entries([], []).unwrap();
    let start =
        || windows_spawn::spawn_app(copy.path(), [], &environment, copy.folder(), 0).unwrap();
    assert!(copy.is_image_of(&start()).unwrap(), "the held copy");

    // The same path text, naming first another program and then another file
    // with the same bytes. Afterwards the path leads to the held copy again.
    let below_root = copy.path().strip_prefix(drive.root()).unwrap();
    let stand_in = replaced.join(below_root);
    fs::create_dir_all(stand_in.parent().unwrap()).unwrap();
    for program in [whoami(), source] {
        fs::copy(&program, &stand_in).unwrap();
        drive.point_at(&replaced);
        let child = start();
        drive.point_at(&genuine);
        assert_eq!(
            crate::retained_file_identity(&File::open(copy.path()).unwrap()).unwrap(),
            crate::retained_file_identity(copy.file()).unwrap(),
            "the path names the held copy again"
        );
        assert!(!copy.is_image_of(&child).unwrap(), "{}", program.display());
        drop(child);
        // The ended process can keep its image file busy for a moment.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while fs::remove_file(&stand_in).is_err() {
            assert!(
                std::time::Instant::now() < deadline,
                "the image stayed busy"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
}
