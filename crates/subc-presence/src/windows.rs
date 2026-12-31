use std::{
    mem::size_of,
    sync::{mpsc, Arc, Mutex, OnceLock},
    thread,
    time::Duration,
};

use windows::{
    core::{factory, w, HSTRING, PCWSTR, PWSTR},
    Security::Credentials::UI::{
        UserConsentVerificationResult, UserConsentVerifier, UserConsentVerifierAvailability,
    },
    Win32::{
        Foundation::{CloseHandle, ERROR_CANCELLED, ERROR_SUCCESS, HANDLE, HWND, WIN32_ERROR},
        Graphics::Gdi::{
            GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTOPRIMARY,
        },
        Security::{
            Credentials::{
                CredUIParseUserNameW, CredUIPromptForWindowsCredentialsW,
                CredUnPackAuthenticationBufferW, CREDUIWIN_ENUMERATE_CURRENT_USER,
                CREDUIWIN_SECURE_PROMPT, CREDUI_INFOW, CRED_PACK_FLAGS,
                CRED_PACK_PROTECTED_CREDENTIALS,
            },
            EqualSid, GetTokenInformation, LogonUserW, TokenUser, LOGON32_LOGON_INTERACTIVE,
            LOGON32_PROVIDER_DEFAULT, TOKEN_QUERY, TOKEN_USER,
        },
        System::{
            Com::CoTaskMemFree,
            StationsAndDesktops::{CloseDesktop, OpenInputDesktop, DESKTOP_READOBJECTS},
            Threading::{GetCurrentProcess, OpenProcessToken},
            WinRT::{
                IUserConsentVerifierInterop, RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED,
            },
        },
        UI::{
            Input::KeyboardAndMouse::{SendInput, INPUT, INPUT_MOUSE},
            WindowsAndMessaging::{
                CreateWindowExW, DestroyWindow, DispatchMessageW, GetForegroundWindow,
                PeekMessageW, SetForegroundWindow, TranslateMessage, MSG, PM_REMOVE, WS_EX_TOPMOST,
                WS_OVERLAPPED,
            },
        },
    },
};
use windows_future::{AsyncOperationCompletedHandler, AsyncStatus, IAsyncOperation};

#[allow(unsafe_code)]
pub(super) fn display_language() -> Option<String> {
    use windows::Win32::Globalization::{GetUserDefaultUILanguage, LCIDToLocaleName};

    let mut tag = [0; 85]; // LOCALE_NAME_MAX_LENGTH, including the terminating NUL.
                           // SAFETY: the first call takes no pointers. The second writes only within the slice.
    let len = unsafe { LCIDToLocaleName(u32::from(GetUserDefaultUILanguage()), Some(&mut tag), 0) };
    let chars = usize::try_from(len).ok()?.checked_sub(1)?;
    String::from_utf16(tag.get(..chars)?).ok()
}
use zeroize::{Zeroize, Zeroizing};

use crate::{
    no_presence, quick_decline::BeforePrompt, refused_password_outcome, Outcome, Publish, Withdraw,
};

// The availability check must finish within 5 s (a CI test asserts this).
// Waiting at most 4 s for its answer leaves room for thread startup, so even a
// stalled COM activation can't hold the caller past that limit.
const PRECHECK_LIMIT: Duration = Duration::from_secs(4);

#[derive(Debug)]
struct Precheck {
    hello: bool,
    input_desktop: bool,
}

struct Apartment;
impl Apartment {
    #[allow(unsafe_code)]
    fn new() -> windows::core::Result<Self> {
        // SAFETY: this blocking worker uses MTA WinRT and balances each
        // successful initialization on the same thread in Drop.
        unsafe { RoInitialize(RO_INIT_MULTITHREADED)? };
        Ok(Self)
    }
}
impl Drop for Apartment {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        // SAFETY: paired with this thread's successful RoInitialize.
        unsafe { RoUninitialize() };
    }
}

#[allow(unsafe_code)]
fn probe_input_desktop() -> bool {
    // SAFETY: request only read access; a successful handle is owned and closed
    // here. No desktop switch and no window is performed by the pre-check.
    unsafe {
        match OpenInputDesktop(Default::default(), false, DESKTOP_READOBJECTS) {
            Ok(desktop) => {
                let _ = CloseDesktop(desktop);
                true
            }
            Err(_) => false,
        }
    }
}

fn real_precheck() -> Result<Precheck, ()> {
    precheck_within(PRECHECK_LIMIT)
}

fn precheck_within(limit: Duration) -> Result<Precheck, ()> {
    // A COM server can stall even during activation. Bound both the caller's
    // wait and the number of probe threads: reuse one worker with a one-entry
    // queue, rather than leaking another thread on every timed-out request.
    type Reply = mpsc::SyncSender<Precheck>;
    static WORKER: OnceLock<Result<mpsc::SyncSender<Reply>, ()>> = OnceLock::new();
    let worker = WORKER.get_or_init(|| {
        let (requests, receiver) = mpsc::sync_channel::<Reply>(1);
        thread::Builder::new()
            .name("subc-presence-precheck".into())
            .spawn(move || {
                // Stays open as long as the program. The `windows` crate keeps
                // what it got from Windows Hello's library for good, and Windows
                // may unload that library once nobody uses COM any more: the next
                // look would then call into nothing and end the program.
                let mut apartment = None;
                while let Ok(reply) = receiver.recv() {
                    let input_desktop = probe_input_desktop();
                    if apartment.is_none() {
                        apartment = Apartment::new().ok();
                    }
                    let hello = apartment.is_some()
                        && UserConsentVerifier::CheckAvailabilityAsync()
                            .and_then(|look| look.join())
                            .is_ok_and(|availability| {
                                availability == UserConsentVerifierAvailability::Available
                            });
                    let _ = reply.send(Precheck {
                        hello,
                        input_desktop,
                    });
                }
            })
            .map(|_| requests)
            .map_err(|_| ())
    });
    let (sender, receiver) = mpsc::sync_channel(1);
    worker
        .as_ref()
        .map_err(|_| ())?
        .try_send(sender)
        .map_err(|_| ())?;
    receiver.recv_timeout(limit).map_err(|_| ())
}

#[derive(Default)]
struct State {
    withdrawn: bool,
    // HWND is deliberately stored as an integer, never dereferenced in Rust.
    // It is either kept alive by our window thread or borrowed from the caller.
    window: Option<usize>,
    operation: Option<IAsyncOperation<UserConsentVerificationResult>>,
}

struct Handle {
    state: Arc<Mutex<State>>,
    close: Option<mpsc::Sender<()>>,
}
impl Withdraw for Handle {
    fn withdraw(&self) {
        let operation = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.withdrawn = true;
            state.operation.clone()
        };
        // Only the creating thread can destroy our hidden window. The app's
        // window is borrowed and must never be destroyed by withdrawal.
        if let Some(close) = &self.close {
            let _ = close.send(());
        }
        if let Some(operation) = operation {
            let _ = operation.Cancel();
        }
    }
}

/// The middle of the screen with the window that a person uses now.
#[allow(unsafe_code)]
fn middle_of_screen() -> (i32, i32) {
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: both calls only read; info is writable and names its own size. A
    // null window, when nothing is in front, gives the first screen.
    let read = unsafe {
        let monitor = MonitorFromWindow(GetForegroundWindow(), MONITOR_DEFAULTTOPRIMARY);
        GetMonitorInfoW(monitor, &mut info)
    };
    if !read.as_bool() {
        return (0, 0);
    }
    let area = info.rcWork;
    ((area.left + area.right) / 2, (area.top + area.bottom) / 2)
}

/// Let the question that opens over `window` have the keyboard. Otherwise it stands
/// in front, but what the person types for it, even a PIN, goes to the program they
/// used before.
///
/// Windows lets a background program take the keyboard only if the last input was
/// for it. An empty mouse event counts as such an input and moves nothing. Somebody
/// who is typing or clicking at that moment can still win, so this tries again for a
/// moment. If Windows goes on refusing, the question opens anyway: without it nobody
/// could confirm anything.
#[allow(unsafe_code)]
fn take_keyboard(window: HWND) {
    let nothing = INPUT {
        r#type: INPUT_MOUSE,
        ..Default::default()
    };
    for _ in 0..10 {
        // SAFETY: the array holds initialized values of the size that is passed, and
        // the window belongs to the calling thread.
        unsafe {
            SendInput(&[nothing], size_of::<INPUT>() as i32);
            let _ = SetForegroundWindow(window);
            if GetForegroundWindow() == window {
                return;
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    tracing::warn!("Windows didn't give the keyboard to the question");
}

struct Owner {
    close: mpsc::Sender<()>,
    thread: Option<thread::JoinHandle<()>>,
}
impl Owner {
    #[allow(unsafe_code)]
    fn new(state: Arc<Mutex<State>>) -> Result<Self, ()> {
        let (close, requests) = mpsc::channel();
        let (ready, initialized) = mpsc::sync_channel(1);
        let worker = thread::Builder::new()
            .name("subc-presence-window".into())
            .spawn(move || {
                // SAFETY: STATIC is a system-registered class. This hidden
                // top-level window belongs to this thread, which pumps its
                // messages and destroys it before exiting. No Rust pointers
                // are installed in a window procedure or passed to Win32.
                //
                // Windows puts its question over the middle of this window and
                // keeps it in front of it. Otherwise the question would open in
                // the corner of the screen, and any other window could cover it.
                // It isn't in the taskbar, so nobody would find it again.
                let (x, y) = middle_of_screen();
                let window = unsafe {
                    CreateWindowExW(
                        WS_EX_TOPMOST,
                        w!("STATIC"),
                        w!("Verify it's you"),
                        WS_OVERLAPPED,
                        x,
                        y,
                        0,
                        0,
                        None,
                        None,
                        None,
                        None,
                    )
                };
                let Ok(window) = window else {
                    let _ = ready.send(Err(()));
                    return;
                };
                take_keyboard(window);
                state.lock().unwrap_or_else(|e| e.into_inner()).window = Some(window.0 as usize);
                let _ = ready.send(Ok(()));
                loop {
                    if !matches!(requests.try_recv(), Err(mpsc::TryRecvError::Empty)) {
                        break;
                    }
                    let mut message = MSG::default();
                    // SAFETY: message is a valid writable MSG; the pump is on
                    // the window's owning thread and never reads Rust userdata.
                    unsafe {
                        while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                            let _ = TranslateMessage(&message);
                            DispatchMessageW(&message);
                        }
                    }
                    if requests.recv_timeout(Duration::from_millis(10)).is_ok() {
                        break;
                    }
                }
                let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
                state.window = None;
                // SAFETY: destroy on the creating thread while holding the
                // lock that prevents a concurrent Hello launch using this HWND.
                unsafe {
                    let _ = DestroyWindow(window);
                }
            })
            .map_err(|_| ())?;
        match initialized.recv() {
            Ok(Ok(())) => Ok(Self {
                close,
                thread: Some(worker),
            }),
            _ => {
                let _ = worker.join();
                Err(())
            }
        }
    }
}
impl Drop for Owner {
    fn drop(&mut self) {
        let _ = self.close.send(());
        if let Some(worker) = self.thread.take() {
            let _ = worker.join();
        }
    }
}

fn hello_outcome(result: UserConsentVerificationResult) -> Outcome {
    match result {
        UserConsentVerificationResult::Verified => Outcome::Approved,
        UserConsentVerificationResult::Canceled => Outcome::Declined,
        _ => Outcome::ProviderError,
    }
}

fn ended(operation: &IAsyncOperation<UserConsentVerificationResult>) -> bool {
    operation
        .Status()
        .is_ok_and(|status| status != AsyncStatus::Started)
}

#[allow(unsafe_code)]
fn hello(text: &str, state: &Mutex<State>, before_prompt: BeforePrompt<'_>) -> Outcome {
    let Ok(interop) = factory::<UserConsentVerifier, IUserConsentVerifierInterop>() else {
        return Outcome::ProviderError;
    };
    if !before_prompt() {
        return Outcome::ProviderError;
    }
    let operation = {
        let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
        if state.withdrawn {
            return Outcome::ProviderError;
        }
        let Some(window) = state.window else {
            return Outcome::ProviderError;
        };
        // SAFETY: the HWND is opaque. Our hidden owner cannot be destroyed
        // under this lock; a supplied owner is kept alive by the caller.
        let operation: windows::core::Result<IAsyncOperation<UserConsentVerificationResult>> = unsafe {
            interop.RequestVerificationForWindowAsync(HWND(window as *mut _), &HSTRING::from(text))
        };
        let Ok(operation) = operation else {
            return Outcome::ProviderError;
        };
        state.operation = Some(operation.clone());
        operation
    };
    let (sender, receiver) = mpsc::sync_channel(1);
    if operation
        .SetCompleted(&AsyncOperationCompletedHandler::new(move |_, _| {
            let _ = sender.send(());
            Ok(())
        }))
        .is_err()
    {
        let _ = operation.Cancel();
        // A failed callback registration does not prove that the dialog ended.
        // Wait for the actual operation to stop; an unqueryable operation stays
        // stuck rather than releasing the daemon's slot on a guess.
        while !ended(&operation) {
            thread::sleep(Duration::from_millis(10));
        }
    } else {
        // Windows doesn't call back when a question is withdrawn. The operation
        // itself says that it ended, so look at it, too. Without that, no other
        // question could be asked until somebody closed the old window.
        //
        // That window belongs to a system program and stays open; nothing that runs
        // as the person can close it. What they still enter there reaches nobody.
        // The next question opens in front of it.
        loop {
            match receiver.recv_timeout(Duration::from_millis(100)) {
                Ok(()) => break,
                Err(mpsc::RecvTimeoutError::Timeout) if ended(&operation) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return Outcome::ProviderError,
            }
        }
    }
    let result = operation
        .GetResults()
        .map(hello_outcome)
        .unwrap_or(Outcome::ProviderError);
    let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
    state.operation = None;
    if state.withdrawn {
        Outcome::ProviderError
    } else {
        result
    }
}

struct Token(HANDLE);
impl Drop for Token {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        // SAFETY: this wrapper is constructed only for an owned successful token.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

#[allow(unsafe_code)]
fn token_user(token: &Token) -> windows::core::Result<Vec<usize>> {
    let mut bytes = 0;
    // SAFETY: the initial call queries the size without a writable buffer.
    let _ = unsafe { GetTokenInformation(token.0, TokenUser, None, 0, &mut bytes) };
    if bytes < size_of::<TOKEN_USER>() as u32 || bytes > 65536 {
        return Err(windows::core::Error::from_thread());
    }
    // A word buffer provides TOKEN_USER's pointer alignment as well as room for
    // the embedded SID. It stays alive until EqualSid has read both SIDs.
    let mut buffer = vec![0usize; (bytes as usize).div_ceil(size_of::<usize>())];
    // SAFETY: the aligned allocation holds at least bytes writable bytes.
    unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            Some(buffer.as_mut_ptr().cast()),
            bytes,
            &mut bytes,
        )?;
    }
    Ok(buffer)
}

#[allow(unsafe_code)]
fn same_user(token: &Token) -> windows::core::Result<bool> {
    let mut current = HANDLE::default();
    // SAFETY: query the current process token, never impersonate the supplied
    // identity. Each successful handle is owned by a Token and promptly closed.
    unsafe {
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut current)?;
    }
    let current = Token(current);
    let supplied = token_user(token)?;
    let logged_on = token_user(&current)?;
    // SAFETY: both aligned buffers contain validated TOKEN_USER records and
    // their referenced SIDs remain allocated throughout EqualSid.
    unsafe {
        let supplied = &*supplied.as_ptr().cast::<TOKEN_USER>();
        let logged_on = &*logged_on.as_ptr().cast::<TOKEN_USER>();
        Ok(EqualSid(supplied.User.Sid, logged_on.User.Sid).is_ok())
    }
}

struct AuthBuffer {
    pointer: *mut std::ffi::c_void,
    bytes: u32,
}
impl Drop for AuthBuffer {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        if self.pointer.is_null() {
            return;
        }
        // SAFETY: CredUI allocated exactly bytes writable bytes with COM's
        // allocator. Volatile stores prevent removal of the credential wipe.
        unsafe {
            for index in 0..self.bytes as usize {
                self.pointer.cast::<u8>().add(index).write_volatile(0);
            }
            CoTaskMemFree(Some(self.pointer));
        }
    }
}

struct Secrets {
    user: Vec<u16>,
    domain: Vec<u16>,
    password: Vec<u16>,
}

impl Secrets {
    #[allow(unsafe_code)]
    fn parse_user_name(&mut self) -> bool {
        let Some(end) = self.user.iter().position(|&unit| unit == 0) else {
            return false;
        };
        let name = &self.user[..end];
        let down_level = name.contains(&u16::from(b'\\'));
        let upn = !down_level && name.contains(&u16::from(b'@'));
        if !down_level && !upn {
            // CredUnPack can already return the account and domain separately.
            return true;
        }
        let mut user = Zeroizing::new(vec![0; end + 1]);
        let mut domain = Zeroizing::new(vec![0; end + 1]);
        // SAFETY: the input is terminated at `end`; the slices are disjoint,
        // writable, and each fits the entire input including its terminator.
        if unsafe {
            CredUIParseUserNameW(PCWSTR(self.user.as_ptr()), &mut user[..], &mut domain[..])
        } != ERROR_SUCCESS
        {
            return false;
        }
        if upn {
            // The parser keeps the whole UPN as the user. LogonUserW requires a
            // null domain pointer for that form, not an empty wide string.
            domain.zeroize();
        }
        std::mem::swap(&mut self.user, &mut user);
        std::mem::swap(&mut self.domain, &mut domain);
        true
    }

    fn logon_domain(&self) -> PCWSTR {
        if self.domain.is_empty() {
            PCWSTR::null()
        } else {
            PCWSTR(self.domain.as_ptr())
        }
    }
}

impl Drop for Secrets {
    fn drop(&mut self) {
        self.user.zeroize();
        self.domain.zeroize();
        self.password.zeroize();
    }
}

/// The account and the password that the person entered. `None` if Windows can't
/// read the buffer with these flags.
#[allow(unsafe_code)]
fn unpack(buffer: &AuthBuffer, flags: CRED_PACK_FLAGS) -> Option<Secrets> {
    // A password has at most 256 characters, a protected one a few hundred more.
    const CAPACITY: usize = 4096;
    let mut secrets = Secrets {
        user: vec![0; CAPACITY],
        domain: vec![0; CAPACITY],
        password: vec![0; CAPACITY],
    };
    let mut lengths = [CAPACITY as u32; 3];
    let [user_len, domain_len, password_len] = &mut lengths;
    // SAFETY: each buffer has the capacity that its length names. The immutable
    // blob is owned for the duration of unpacking.
    unsafe {
        CredUnPackAuthenticationBufferW(
            flags,
            buffer.pointer,
            buffer.bytes,
            Some(PWSTR(secrets.user.as_mut_ptr())),
            user_len,
            Some(PWSTR(secrets.domain.as_mut_ptr())),
            Some(domain_len),
            Some(PWSTR(secrets.password.as_mut_ptr())),
            password_len,
        )
    }
    .ok()?;
    // The lengths aren't used: Windows leaves the domain's as it was if the
    // domain stands in the account's name. All three texts end with a NUL.
    for text in [
        &mut secrets.user,
        &mut secrets.domain,
        &mut secrets.password,
    ] {
        text[CAPACITY - 1] = 0;
    }
    Some(secrets)
}

/// A sign-in to this computer with the account in `secrets`, or Windows' error.
#[allow(unsafe_code)]
fn log_on(secrets: &Secrets, password: PCWSTR) -> windows::core::Result<Token> {
    let mut token = HANDLE::default();
    // SAFETY: the non-null strings are NUL-terminated and remain live through
    // LogonUser. No credentials are persisted, logged or used for impersonation.
    unsafe {
        LogonUserW(
            PCWSTR(secrets.user.as_ptr()),
            secrets.logon_domain(),
            password,
            LOGON32_LOGON_INTERACTIVE,
            LOGON32_PROVIDER_DEFAULT,
            &mut token,
        )
    }?;
    Ok(Token(token))
}

fn check_credentials(buffer: &AuthBuffer) -> Outcome {
    // Windows' own screen protects the password. A newer Windows lets only
    // itself undo that and refuses to unpack it here (error 775, seen with
    // 10.0.26300). Without the flag the password stays protected, and LogonUser
    // takes it that way.
    let Some(mut secrets) = unpack(buffer, CRED_PACK_PROTECTED_CREDENTIALS)
        .or_else(|| unpack(buffer, CRED_PACK_FLAGS(0)))
    else {
        return Outcome::ProviderError;
    };
    if !secrets.parse_user_name() {
        return Outcome::Declined;
    }
    let token = match log_on(&secrets, PCWSTR(secrets.password.as_ptr())) {
        Ok(token) => token,
        Err(error) => {
            let code =
                |error: &windows::core::Error| WIN32_ERROR::from_error(error).map(|code| code.0);
            // A protected password doesn't show whether it's empty. Windows gives
            // an account without a password the same error for an empty one, and
            // another error to an account that has one.
            return refused_password_outcome(code(&error), || {
                log_on(&secrets, w!("")).err().as_ref().and_then(code)
            });
        }
    };
    match same_user(&token) {
        Ok(true) => Outcome::Approved,
        Ok(false) => Outcome::Declined,
        Err(_) => Outcome::ProviderError,
    }
}

#[allow(unsafe_code)]
fn credentials(text: &str, state: &Mutex<State>, before_prompt: BeforePrompt<'_>) -> Outcome {
    if !before_prompt() {
        return Outcome::ProviderError;
    }
    let window = {
        let state = state.lock().unwrap_or_else(|e| e.into_inner());
        if state.withdrawn {
            return Outcome::ProviderError;
        }
        let Some(window) = state.window else {
            return Outcome::ProviderError;
        };
        HWND(window as *mut _)
    };
    let text: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
    let info = CREDUI_INFOW {
        cbSize: size_of::<CREDUI_INFOW>() as u32,
        hwndParent: window,
        pszMessageText: PCWSTR(text.as_ptr()),
        pszCaptionText: w!("Verify it's you"),
        ..Default::default()
    };
    let mut package = 0;
    let mut buffer = AuthBuffer {
        pointer: std::ptr::null_mut(),
        bytes: 0,
    };
    // SAFETY: the input and output buffers live through the call. The HWND is
    // opaque: withdrawal closes our hidden parent but leaves a borrowed app
    // parent alone. Use the secure desktop, with no save checkbox.
    let result = unsafe {
        CredUIPromptForWindowsCredentialsW(
            Some(&info),
            0,
            &mut package,
            None,
            0,
            &mut buffer.pointer,
            &mut buffer.bytes,
            None,
            CREDUIWIN_SECURE_PROMPT | CREDUIWIN_ENUMERATE_CURRENT_USER,
        )
    };
    if result == ERROR_CANCELLED.0 {
        return Outcome::Declined;
    }
    if result != ERROR_SUCCESS.0 || buffer.pointer.is_null() || buffer.bytes == 0 {
        return Outcome::ProviderError;
    }
    if state.lock().unwrap_or_else(|e| e.into_inner()).withdrawn {
        return Outcome::ProviderError;
    }
    check_credentials(&buffer)
}

pub(super) fn prompt(
    text: &str,
    parent: Option<u64>,
    before_prompt: BeforePrompt<'_>,
    publish: Publish,
) -> Outcome {
    if text.is_empty() || text.contains('\0') {
        return Outcome::ProviderError;
    }
    let Ok(precheck) = real_precheck() else {
        return Outcome::ProviderError;
    };
    let parent = match parent {
        Some(handle) => match usize::try_from(handle) {
            Ok(handle) if handle != 0 => Some(handle),
            _ => return Outcome::ProviderError,
        },
        None => None,
    };
    let text = crate::own_sentence(text);
    after_precheck(precheck, &text, parent, before_prompt, publish)
}

fn after_precheck(
    precheck: Precheck,
    text: &str,
    parent: Option<usize>,
    before_prompt: BeforePrompt<'_>,
    publish: Publish,
) -> Outcome {
    if no_presence(precheck.hello, precheck.input_desktop) {
        return Outcome::NoPresence;
    }
    let Ok(_apartment) = Apartment::new() else {
        return Outcome::ProviderError;
    };
    let state = Arc::new(Mutex::new(State {
        window: parent,
        ..State::default()
    }));
    let owner = if parent.is_none() {
        let Ok(owner) = Owner::new(state.clone()) else {
            return Outcome::ProviderError;
        };
        Some(owner)
    } else {
        None
    };
    publish(Arc::new(Handle {
        state: state.clone(),
        close: owner.as_ref().map(|owner| owner.close.clone()),
    }));
    if precheck.hello {
        hello(text, &state, before_prompt)
    } else {
        credentials(text, &state, before_prompt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn windows_parses_credential_logon_names() {
        let wide = |text: &str| text.encode_utf16().chain(Some(0)).collect::<Vec<_>>();
        let text = |value: &[u16]| {
            String::from_utf16(&value[..value.iter().position(|&unit| unit == 0).unwrap()]).unwrap()
        };
        for (packed_user, packed_domain, user, domain) in [
            (r"DOMAIN\alice", "", "alice", Some("DOMAIN")),
            (r"MACHINE\alice", "", "alice", Some("MACHINE")),
            (
                "alice@domain.example",
                "IGNORED",
                "alice@domain.example",
                None,
            ),
            ("alice", "MACHINE", "alice", Some("MACHINE")),
            ("alice", "", "alice", Some("")),
        ] {
            let mut secrets = Secrets {
                user: wide(packed_user),
                domain: wide(packed_domain),
                password: Vec::new(),
            };
            assert!(secrets.parse_user_name(), "{packed_user}");
            assert_eq!(text(&secrets.user), user);
            assert_eq!(secrets.logon_domain().is_null(), domain.is_none());
            if let Some(domain) = domain {
                assert_eq!(text(&secrets.domain), domain);
            }
        }
    }

    /// Windows takes a library out of the program some time after its last use. In a
    /// program of its own, because the other tests here use COM meanwhile.
    #[test]
    fn windows_one_look_after_another_does_not_end_the_program() {
        const ALONE: &str = "SUBC_PRESENCE_TEST_LOOKS_ALONE";
        if std::env::var_os(ALONE).is_some() {
            for _ in 0..3 {
                precheck_within(Duration::from_secs(60)).unwrap();
                thread::sleep(Duration::from_secs(2));
            }
            return;
        }
        let name = "windows::tests::windows_one_look_after_another_does_not_end_the_program";
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture"])
            .env(ALONE, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn windows_real_precheck_finishes_within_five_seconds() {
        // The promise is the bound: even the first check, which pays for
        // starting Windows Hello's COM (Component Object Model) server,
        // returns within 5 s whatever the operating system does.
        let start = Instant::now();
        let cold = real_precheck();
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "cold pre-check took {:?}: {cold:?}",
            start.elapsed()
        );
        // How long that first activation takes depends on the machine: on a
        // busy shared runner it can outlast the 4 s wait, and the bound above
        // is what the caller relies on. Let any activation still in progress
        // finish before requiring an answer from the real operating system.
        if cold.is_err() {
            let _ = precheck_within(Duration::from_secs(60));
        }
        let start = Instant::now();
        let warm = real_precheck();
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "pre-check took {:?}: {warm:?}",
            start.elapsed()
        );
        warm.expect("the real OS pre-check must complete, not merely hit its timeout wrapper");
    }

    #[test]
    fn windows_no_presence_returns_before_creating_a_window() {
        assert_eq!(
            after_precheck(
                Precheck {
                    hello: false,
                    input_desktop: false
                },
                "no prompt",
                None,
                &mut || panic!("no_presence must not ask for a prompt"),
                Box::new(|_| panic!("no_presence must not create a window or withdraw handle"))
            ),
            Outcome::NoPresence
        );
    }

    #[test]
    #[allow(unsafe_code)]
    fn windows_withdraw_destroys_the_owner_on_its_creating_thread() {
        let state = Arc::new(Mutex::new(State::default()));
        let owner = Owner::new(state.clone()).expect("create owner");
        let handle = Handle {
            state: state.clone(),
            close: Some(owner.close.clone()),
        };
        let window = state.lock().unwrap().window.expect("owner has a window");
        handle.withdraw();
        drop(owner);
        let state = state.lock().unwrap();
        assert!(state.withdrawn);
        assert!(state.window.is_none());
        // SAFETY: IsWindow accepts an opaque, possibly stale HWND and does not
        // dereference it. Check the real OS object, not just our cleared field.
        assert!(!unsafe {
            windows::Win32::UI::WindowsAndMessaging::IsWindow(Some(HWND(window as *mut _)))
                .as_bool()
        });
    }

    #[test]
    #[allow(unsafe_code)]
    fn windows_withdraw_leaves_the_borrowed_app_owner_alive() {
        let state = Arc::new(Mutex::new(State::default()));
        let _app = Owner::new(state.clone()).expect("create app window");
        let window = state.lock().unwrap().window.expect("app has a window");
        assert_eq!(
            after_precheck(
                Precheck {
                    hello: false,
                    input_desktop: true
                },
                "withdraw before showing the dialog",
                Some(window),
                &mut || true,
                Box::new(|handle| handle.withdraw()),
            ),
            Outcome::ProviderError
        );
        // SAFETY: IsWindow tests an opaque handle without dereferencing it.
        assert!(unsafe {
            windows::Win32::UI::WindowsAndMessaging::IsWindow(Some(HWND(window as *mut _)))
                .as_bool()
        });
    }

    #[test]
    fn windows_only_verified_hello_approves() {
        assert_eq!(
            hello_outcome(UserConsentVerificationResult::Verified),
            Outcome::Approved
        );
        assert_eq!(
            hello_outcome(UserConsentVerificationResult::Canceled),
            Outcome::Declined
        );
        for result in [
            UserConsentVerificationResult::DeviceNotPresent,
            UserConsentVerificationResult::NotConfiguredForUser,
            UserConsentVerificationResult::DisabledByPolicy,
            UserConsentVerificationResult::DeviceBusy,
            UserConsentVerificationResult::RetriesExhausted,
            UserConsentVerificationResult(123),
        ] {
            assert_eq!(hello_outcome(result), Outcome::ProviderError);
        }
    }
}
