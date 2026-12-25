//! Whether this computer has NVIDIA's driver.
//!
//! The Local AI Engine's program for NVIDIA cards can't start without the
//! driver's own library, and its download is hundreds of megabytes. This is the
//! only place that looks for the driver: setup, updates, repair and
//! `ck doctor` all ask here, so that none of them misses a program that another
//! left out.
//!
//! What is looked for is exactly the library that the engine's program loads. A
//! driver that is too old still counts, because the engine tells the person
//! about that itself.

#[cfg(any(target_os = "linux", test))]
use std::{
    fs::File,
    io::{self, Read},
    path::Path,
};

/// The answer stays the same for the life of the process, so that a command
/// can't plan with one answer and act on another.
#[cfg(not(test))]
pub(in crate::setup) fn present() -> bool {
    static PRESENT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    // Published programs are built without this feature, so nothing in a
    // person's environment can change what they do.
    #[cfg(feature = "test-support")]
    if let Some(answer) = std::env::var_os("CK_TEST_NVIDIA_DRIVER") {
        return answer == "present";
    }
    *PRESENT.get_or_init(look)
}

#[cfg(all(target_os = "linux", not(test)))]
fn look() -> bool {
    library_is_known(
        Path::new("/etc/ld.so.cache"),
        Path::new("/usr/lib/wsl/lib/libcuda.so.1"),
    )
}

#[cfg(all(windows, not(test)))]
fn look() -> bool {
    system_folder().is_some_and(|folder| holds_library(&folder))
}

/// The folder comes from Windows itself. `SystemRoot` in the environment
/// belongs to whoever started this program.
#[cfg(windows)]
fn system_folder() -> Option<std::path::PathBuf> {
    let locations = subc_os::windows_spawn::system_locations().ok()?;
    let (_, windows) = locations
        .into_iter()
        .find(|(name, _)| name == "SystemRoot")?;
    Some(std::path::PathBuf::from(windows).join("System32"))
}

#[cfg(windows)]
fn holds_library(system_folder: &std::path::Path) -> bool {
    system_folder.join("nvcuda.dll").is_file()
}

#[cfg(all(not(any(target_os = "linux", windows)), not(test)))]
fn look() -> bool {
    false
}

/// Caches of ordinary systems have a few hundred kilobytes. The limit only
/// keeps a file that is no such cache from filling the memory.
#[cfg(any(target_os = "linux", test))]
const CACHE_LIMIT: u64 = 16 * 1024 * 1024;

/// Linux's loader finds the driver's library through its cache. WSL adds the
/// library from Windows in a folder of its own, which not every distribution
/// has in the cache.
#[cfg(any(target_os = "linux", test))]
fn library_is_known(cache: &Path, wsl_library: &Path) -> bool {
    read_cache(cache).is_ok_and(|cache| names_library(&cache)) || wsl_library.is_file()
}

#[cfg(any(target_os = "linux", test))]
fn read_cache(path: &Path) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    File::open(path)?
        .take(CACHE_LIMIT)
        .read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// The cache holds library names and their full paths as strings that end with
/// a zero byte. Both ends are compared: `libcuda.so.10` and `mylibcuda.so.1`
/// are other libraries.
#[cfg(any(target_os = "linux", test))]
fn names_library(cache: &[u8]) -> bool {
    const NAME: &[u8] = b"libcuda.so.1\0";
    cache
        .windows(NAME.len())
        .enumerate()
        .any(|(at, window)| window == NAME && (at == 0 || matches!(cache[at - 1], 0 | b'/')))
}

#[cfg(test)]
thread_local! {
    static PRESENT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Unit tests never depend on the computer that runs them: there is no driver
/// unless a test says so with [`with`].
#[cfg(test)]
pub(in crate::setup) fn present() -> bool {
    PRESENT.get()
}

/// Run `f` as on a computer with or without the driver.
#[cfg(test)]
pub(in crate::setup) fn with<T>(present: bool, f: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            PRESENT.set(self.0);
        }
    }
    let _restore = Restore(PRESENT.replace(present));
    f()
}

#[cfg(test)]
mod tests {
    use super::*;
    use cortexkit_test_support::ScratchDir;

    /// The strings of a cache as `ldconfig` writes them, after a header.
    fn cache(libraries: &[&str]) -> Vec<u8> {
        let mut bytes = b"glibc-ld.so.cache1.1\x02\0\0\0\x03\0\0\0".to_vec();
        for name in libraries {
            bytes.extend(format!("{name}\0/usr/lib/x86_64-linux-gnu/{name}\0").bytes());
        }
        bytes
    }

    #[test]
    fn nvidia_driver_is_found_only_by_the_exact_name_of_its_library() {
        let root = ScratchDir::new("nvidia-driver-cache");
        let path = root.join("ld.so.cache");
        let no_wsl = root.join("no-wsl");
        for (libraries, found) in [
            (&["libc.so.6", "libcuda.so.1", "libz.so.1"][..], true),
            (&["libcuda.so.1"], true),
            (&["libc.so.6", "libz.so.1"], false),
            (&["libcuda.so.10"], false),
            (&["mylibcuda.so.1"], false),
            (&["libcuda.so"], false),
        ] {
            std::fs::write(&path, cache(libraries)).unwrap();
            assert_eq!(library_is_known(&path, &no_wsl), found, "{libraries:?}");
        }
    }

    #[test]
    fn nvidia_driver_is_absent_without_a_readable_cache_and_found_in_wsl() {
        let root = ScratchDir::new("nvidia-driver-wsl");
        let missing = root.join("missing");
        assert!(!library_is_known(&missing, &missing));
        // A folder can't be read as a cache, and is no library either.
        assert!(!library_is_known(root.path(), root.path()));

        let wsl = root.join("libcuda.so.1");
        std::fs::write(&wsl, b"library").unwrap();
        assert!(library_is_known(&missing, &wsl));
    }

    #[test]
    fn nvidia_driver_lookup_stops_reading_at_its_limit() {
        let root = ScratchDir::new("nvidia-driver-limit");
        let path = root.join("ld.so.cache");
        let file = File::create(&path).unwrap();
        file.set_len(CACHE_LIMIT + 1).unwrap();
        assert_eq!(read_cache(&path).unwrap().len() as u64, CACHE_LIMIT);
    }

    #[cfg(windows)]
    #[test]
    fn nvidia_driver_is_looked_for_in_the_folder_that_windows_names() {
        let system = system_folder().unwrap();
        assert!(system.join("kernel32.dll").is_file());

        let root = ScratchDir::new("nvidia-driver-windows");
        assert!(!holds_library(root.path()));
        std::fs::write(root.join("nvcuda.dll"), b"library").unwrap();
        assert!(holds_library(root.path()));
    }
}
