//! Starts one MCP server inside the sandbox the adapter describes. Setup
//! installs this program beside `ck-mcp-stdio-adapter`, which looks for it
//! nowhere else. All of its behaviour is in the shared sandbox crate; Cargo
//! doesn't build a dependency's programs, so this crate builds its own.

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn main() {
    // Release packaging and setup run `--version` to check that the installed
    // file starts. The adapter's first argument is always `--profile-fd`.
    if std::env::args_os()
        .nth(1)
        .is_some_and(|argument| argument == "--version")
    {
        cortexkit_cli_output::outln!("ck-sandbox-launch {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    // SAFETY: this dedicated, single-threaded process owns the descriptors it
    // inherited, and its arguments come from the adapter that started it.
    let result =
        unsafe { cortexkit_sandbox::run_launcher(std::env::args_os().skip(1), &[], false) };
    if let Err(reason) = result {
        eprintln!("ck-sandbox-launch: {reason}");
        std::process::exit(cortexkit_sandbox::SANDBOX_UNAVAILABLE_EXIT_CODE);
    }
}

// Limited access isn't available on other systems. Cargo can't leave a program
// out for one target, so it still builds there, but no release ships it.
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn main() {
    eprintln!("ck-sandbox-launch: unsupported_platform");
    std::process::exit(cortexkit_sandbox::SANDBOX_UNAVAILABLE_EXIT_CODE);
}
