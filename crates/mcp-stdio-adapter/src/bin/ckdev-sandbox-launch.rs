//! The shared sandbox launcher, built for this crate's tests. Cargo doesn't
//! build a dependency's programs, so this repeats the entry point of the
//! sandbox crate's own `ck-sandbox-launch`; all of its behaviour is in the
//! library call. It is never shipped.

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn main() {
    // SAFETY: this dedicated, single-threaded process owns the descriptors it
    // inherited, and its arguments come from the test that started it.
    let result =
        unsafe { cortexkit_sandbox::run_launcher(std::env::args_os().skip(1), &[], false) };
    if let Err(reason) = result {
        eprintln!("ckdev-sandbox-launch: {reason}");
        std::process::exit(cortexkit_sandbox::SANDBOX_UNAVAILABLE_EXIT_CODE);
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn main() {
    std::process::exit(cortexkit_sandbox::SANDBOX_UNAVAILABLE_EXIT_CODE);
}
