//! The process around the gateway: its async runtime and how it ends.

use std::{process, sync::atomic::Ordering};

use crate::{manifest, run_from_env, LOGGER_INSTALLED};

pub(crate) fn run() -> ! {
    runtime(subc_os::protect_current_thread)
        .expect("build the runtime")
        .block_on(run_gateway())
}

/// The async runtime, in which every thread runs `protect` before anything
/// else. On Windows, another program of the same account could otherwise take
/// over one of them.
fn runtime(protect: fn() -> std::io::Result<()>) -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .on_thread_start(move || protect().expect("protect runtime thread"))
        .enable_all()
        .build()
}

async fn run_gateway() -> ! {
    if manifest::print_offline_probe() {
        process::exit(0);
    }

    let code = match run_from_env().await {
        Ok(()) => 0,
        Err(error) => {
            if LOGGER_INSTALLED.load(Ordering::Relaxed) {
                tracing::error!("subc-mcp: {error}");
            } else {
                // Argument and attestation refusals precede logger initialization.
                eprintln!("subc-mcp: {error}");
            }
            let mut source = error.source();
            while let Some(err) = source {
                if LOGGER_INSTALLED.load(Ordering::Relaxed) {
                    tracing::error!("caused by: {err}");
                } else {
                    // Startup refusals still need a channel before logging exists.
                    eprintln!("  caused by: {err}");
                }
                source = err.source();
            }
            1
        }
    };
    // Terminate via an explicit exit instead of returning into the tokio runtime's
    // drop. The shim pipes the host's stdin through `tokio::io::stdin()`, which is
    // backed by an UNCANCELLABLE blocking-read thread parked on fd 0; when the
    // socket side closes first (e.g. the module rejects the attach), the async body
    // finishes but runtime shutdown would block forever waiting for that stranded
    // stdin thread, so the process would not exit until the host closed stdin. A
    // host waiting for a response never closes stdin, so fail-closed would hang the
    // host. stdout is already flushed in `app_pipe` before this point.
    process::exit(code);
}

#[cfg(test)]
mod runtime_tests {
    use std::cell::Cell;

    thread_local!(static PROTECTED: Cell<bool> = const { Cell::new(false) });

    #[test]
    fn every_thread_of_the_runtime_is_protected_before_it_works() {
        let runtime = super::runtime(|| {
            PROTECTED.set(true);
            Ok(())
        })
        .unwrap();
        let (task, blocking) = runtime.block_on(async {
            (
                tokio::spawn(async { PROTECTED.get() }).await.unwrap(),
                tokio::task::spawn_blocking(|| PROTECTED.get())
                    .await
                    .unwrap(),
            )
        });
        assert!(task && blocking);
    }
}
