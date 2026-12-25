//! What a macOS program has to set up before it starts others from threads.

/// Makes the system's notification library ready in this process, so that a
/// process forked later can't break on it. Call it at the start of `main`.
///
/// A `Command` with a `pre_exec` step forks. In the forked process, macOS calls
/// that library before the step runs. If another thread was in the middle of
/// the library's first use at that moment, the copy stays half set up, and macOS
/// ends the process ("os_once_t is corrupt") before the program has started. The
/// caller sees a program that crashed at once. Many system calls use the library,
/// a name lookup for example. Once it is set up, forking is safe.
#[allow(unsafe_code)]
pub fn settle_before_forks() {
    unsafe extern "C" {
        fn notify_is_valid_token(token: libc::c_int) -> bool;
    }
    // SAFETY: this only asks whether a number names a registration of this
    // process. It waits until the library is set up and changes nothing else.
    unsafe { notify_is_valid_token(0) };
}
