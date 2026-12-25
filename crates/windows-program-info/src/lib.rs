//! Version information and an icon for Windows programs.
//!
//! Windows takes the name it shows for a program (in the notice that a
//! program starts at login, in Task Manager, in firewall and "Do you want to
//! allow this app" questions) from the version information inside the file.
//! Without it, a person reads a file name such as `ck-menu`.
//!
//! The usual way there is a resource compiler: `rc.exe` from the Windows SDK,
//! or `windres` for a GNU cross build. This crate needs neither. It writes the
//! resources as a COFF object, the format both linkers read directly, so the
//! released build and the cross build get the same bytes. The Go linker reads
//! it too (as a `.syso` file).

mod coff;
mod resources;

#[cfg(windows)]
mod read;
#[cfg(windows)]
pub use read::{icon_count, version_text};

use std::path::PathBuf;

/// CortexKit's mark, in the sizes Windows asks for. Made from the picture that
/// the macOS menu app uses, with white inside the ring so that the mark can
/// also be seen on a dark background.
const ICON: &[u8] = include_bytes!("../assets/cortexkit.ico");

/// The daemon's table of module names, which `ck module list` shows.
const MODULE_NAMES: &str = include_str!("../../subc-daemon/src/cortexkit_modules.rs");

/// What Windows can say about one program.
#[derive(Clone, Copy, Debug)]
pub struct Program<'a> {
    /// The program's file name without `.exe`.
    pub file: &'a str,
    /// The name a person reads.
    pub description: &'a str,
    /// The version that the program's `--version` prints.
    pub version: &'a str,
}

/// The processor a program is built for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Machine {
    X64,
    Arm64,
}

impl Machine {
    /// From the name Rust (`x86_64`, `aarch64`) or Go (`amd64`, `arm64`) uses.
    pub fn from_arch(arch: &str) -> Option<Machine> {
        match arch {
            "x86_64" | "amd64" => Some(Machine::X64),
            "aarch64" | "arm64" => Some(Machine::Arm64),
            _ => None,
        }
    }
}

/// The COFF object that holds `program`'s version information and the icon.
pub fn object(program: &Program<'_>, machine: Machine) -> Vec<u8> {
    let (section, addresses) = resources::section(program, ICON);
    coff::object(&section, &addresses, machine)
}

/// The plain name of the CortexKit module `id`.
///
/// A build script can't call the daemon's own function without building the
/// whole daemon first, so this reads the table from its source.
///
/// # Panics
///
/// If the table has no such module.
pub fn module_name(id: &str) -> &'static str {
    let entry = format!("Module::new(\"{id}\", \"");
    MODULE_NAMES
        .split_once(&entry)
        .and_then(|(_, rest)| rest.split_once('"'))
        .map(|(name, _)| name)
        .unwrap_or_else(|| panic!("subc-daemon's cortexkit_modules.rs names no module {id:?}"))
}

/// For build scripts: gives the package's program `file` its version
/// information and icon when the build is for Windows, and does nothing for
/// another system.
///
/// # Panics
///
/// If the object can't be written, or for a processor that CortexKit has no
/// Windows programs for. The build stops then, because a program without
/// version information would otherwise go out unnoticed.
pub fn embed(program: &Program<'_>) {
    // Without this line cargo runs the script again after any change in the
    // package.
    println!("cargo:rerun-if-changed=build.rs");
    let var = |name: &str| std::env::var(name).unwrap_or_default();
    if var("CARGO_CFG_TARGET_OS") != "windows" {
        return;
    }
    let arch = var("CARGO_CFG_TARGET_ARCH");
    let machine = Machine::from_arch(&arch)
        .unwrap_or_else(|| panic!("no version information for Windows on {arch}"));
    let path = PathBuf::from(var("OUT_DIR")).join(format!("{}-info.o", program.file));
    std::fs::write(&path, object(program, machine))
        .unwrap_or_else(|error| panic!("write {}: {error}", path.display()));
    println!(
        "cargo:rustc-link-arg-bin={}={}",
        program.file,
        path.display()
    );
}

#[cfg(test)]
mod tests;
