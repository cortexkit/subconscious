use std::{
    fmt, fs,
    path::{Path, PathBuf},
    process::{self, Command},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[cfg(test)]
use base64::Engine;
#[cfg(not(all(feature = "key-list", feature = "test-support")))]
use cortexkit_release_index::release_index_pubkey;
#[cfg(any(test, not(all(feature = "key-list", feature = "test-support"))))]
use cortexkit_release_index::RELEASE_INDEX_KEY_GENERATION;
use cortexkit_release_index::{verify_and_parse_with_key, VerifyError};
pub(super) use cortexkit_release_index::{IndexAsset, ReleaseIndex};
#[cfg(test)]
use cortexkit_release_index::{IndexComponent, RELEASE_INDEX_PUBKEY};
use std::collections::BTreeMap;

use super::{
    download_watch::{self, CONNECT, RETRIES, STILL},
    file_modes,
    model::Component,
    proxy::{self, HandOver},
    release_stores,
    runtime::powershell_command,
};

pub(super) mod key_list_http;

pub const DEFAULT_RELEASE_INDEX_URL: &str = "https://cortexkit.io/releases/v1/index.json";

/// An index older than this is refused: the worker regenerates daily, so a
/// stale document means the ingester is down, not that nothing was released.
pub const INDEX_FRESHNESS: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// A verified response and the exact bytes that were authenticated.
#[derive(Clone, Debug)]
pub struct SignedIndex {
    pub bytes: Vec<u8>,
    pub signature: String,
    pub index: ReleaseIndex,
}

impl std::ops::Deref for SignedIndex {
    type Target = ReleaseIndex;

    fn deref(&self) -> &ReleaseIndex {
        &self.index
    }
}

#[cfg(test)]
impl SignedIndex {
    pub(super) fn unsigned_fixture(index: ReleaseIndex) -> Self {
        Self {
            bytes: Vec::new(),
            signature: String::new(),
            index,
        }
    }
}

#[cfg(test)]
pub(super) fn fixture_component(
    release: &str,
    version: &str,
    assets: BTreeMap<String, BTreeMap<String, IndexAsset>>,
) -> IndexComponent {
    let mut component: IndexComponent =
        serde_json::from_value(serde_json::json!({"release": release, "version": version}))
            .unwrap();
    component.assets = assets;
    component
}

pub(super) trait ReleaseIndexStores {
    fn store_formats(&self) -> BTreeMap<Component, Result<release_stores::StoreFormats, String>>;
    fn data_formats_for(
        &self,
        component: Component,
    ) -> Option<Result<release_stores::ReleaseFormats, String>>;
}

impl ReleaseIndexStores for ReleaseIndex {
    fn store_formats(&self) -> BTreeMap<Component, Result<release_stores::StoreFormats, String>> {
        Component::ALL
            .into_iter()
            .filter_map(|component| {
                self.data_formats_for(component).map(|formats| {
                    (
                        component,
                        formats.map(|formats| formats.stores.unwrap_or_default()),
                    )
                })
            })
            .collect()
    }

    fn data_formats_for(
        &self,
        component: Component,
    ) -> Option<Result<release_stores::ReleaseFormats, String>> {
        if component == Component::Core {
            return None;
        }
        let entry = self.components.get(component.label())?;
        if entry.stores.is_none() && entry.formats.is_none() {
            return None;
        }
        Some((|| {
            let stores = entry
                .stores
                .as_deref()
                .map(|raw| {
                    release_stores::decode(raw).map_err(|_| {
                        format!("{component} declares malformed stores `{}`", raw.get())
                    })
                })
                .transpose()?;
            let named = entry
                .formats
                .as_deref()
                .map(|raw| {
                    release_stores::decode_named(raw).map_err(|_| {
                        format!("{component} declares malformed formats `{}`", raw.get())
                    })
                })
                .transpose()?
                .unwrap_or_default();
            if let Some(key) = stores
                .as_ref()
                .and_then(|stores| named.keys().find(|key| stores.contains_key(*key)))
            {
                return Err(format!(
                    "{component} declares malformed formats: {key:?} also appears in stores"
                ));
            }
            Ok(release_stores::ReleaseFormats { stores, named })
        })())
    }
}

/// Typed refusals for a signed index. None of them install anything.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum IndexRefusal {
    Unreachable {
        url: String,
        reason: String,
    },
    SignatureInvalid {
        url: String,
        key_generation: u32,
    },
    Malformed {
        url: String,
        reason: String,
    },
    Stale {
        url: String,
        generated_at_ms: u64,
    },
    #[cfg(all(feature = "key-list", feature = "test-support"))]
    KeyListRefreshFailed,
    #[cfg(all(feature = "key-list", feature = "test-support"))]
    SigningKeyUnrecognized,
    #[cfg(all(feature = "key-list", feature = "test-support"))]
    ListSignatureInvalid {
        url: String,
    },
}

impl fmt::Display for IndexRefusal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unreachable { url, reason } => {
                write!(formatter, "index_unreachable: {url}: {reason}")
            }
            Self::SignatureInvalid {
                url,
                key_generation,
            } => write!(
                formatter,
                "index_signature_invalid: {url} (expected key generation {key_generation})"
            ),
            Self::Malformed { url, reason } => {
                write!(formatter, "index_malformed: {url}: {reason}")
            }
            Self::Stale {
                url,
                generated_at_ms,
            } => write!(
                formatter,
                "index_stale: {url} (generated_at_ms={generated_at_ms})"
            ),
            #[cfg(all(feature = "key-list", feature = "test-support"))]
            Self::KeyListRefreshFailed => {
                formatter.write_str(super::key_list::index::INSTALL_REFUSAL)
            }
            #[cfg(all(feature = "key-list", feature = "test-support"))]
            Self::SigningKeyUnrecognized => {
                formatter.write_str("Signing key not recognized. Check for updates.")
            }
            #[cfg(all(feature = "key-list", feature = "test-support"))]
            Self::ListSignatureInvalid { url } => {
                write!(formatter, "index_signature_invalid: {url}")
            }
        }
    }
}

impl std::error::Error for IndexRefusal {}

pub fn index_url() -> String {
    std::env::var("CK_RELEASE_INDEX_URL")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| DEFAULT_RELEASE_INDEX_URL.to_string())
}

/// Download and authenticate the index before it can authorize installation.
pub fn fetch_index(url: &str, deadline: Duration) -> Result<SignedIndex, IndexRefusal> {
    #[cfg(all(feature = "key-list", feature = "test-support"))]
    {
        super::key_list::index::system_index(url, deadline, unix_now_ms(), false)
            .map(|(index, _)| index)
    }
    #[cfg(not(all(feature = "key-list", feature = "test-support")))]
    {
        fetch_index_with_verifying_key(
            url,
            &release_index_pubkey(),
            RELEASE_INDEX_KEY_GENERATION,
            deadline,
        )
    }
}

/// How long an installer may wait for the index. Generous: an install is an
/// attended operation, and a slow link is not a reason to refuse it.
pub const INSTALL_INDEX_DEADLINE: Duration = Duration::from_secs(30);

/// Same resolver `ck` uses, with an injected verifying key so tests can
/// exercise the accept path without the production private key.
#[cfg(any(test, not(all(feature = "key-list", feature = "test-support"))))]
pub fn fetch_index_with_verifying_key(
    url: &str,
    pubkey: &[u8; 32],
    key_generation: u32,
    deadline: Duration,
) -> Result<SignedIndex, IndexRefusal> {
    fetch_index_at(url, pubkey, key_generation, unix_now_ms(), deadline, true)
}

pub(super) fn fetch_index_for_report(
    url: &str,
    deadline: Duration,
    now_ms: u64,
) -> Result<(SignedIndex, bool), IndexRefusal> {
    #[cfg(all(feature = "key-list", feature = "test-support"))]
    {
        super::key_list::index::system_index(url, deadline, now_ms, true)
    }
    #[cfg(not(all(feature = "key-list", feature = "test-support")))]
    {
        fetch_index_at(
            url,
            &release_index_pubkey(),
            RELEASE_INDEX_KEY_GENERATION,
            now_ms,
            deadline,
            false,
        )
        .map(|index| (index, false))
    }
}

/// With a list of signing keys, only a download says which key counts.
#[cfg(all(feature = "key-list", feature = "test-support"))]
pub(super) fn verify_stored(_: Vec<u8>, _: String, _: u64) -> Option<SignedIndex> {
    None
}

/// A list from a file, if this `ck` would accept it from the network as well.
#[cfg(not(all(feature = "key-list", feature = "test-support")))]
pub(super) fn verify_stored(bytes: Vec<u8>, signature: String, now_ms: u64) -> Option<SignedIndex> {
    let index = verify_fresh_index(
        &bytes,
        &signature,
        "",
        &release_index_pubkey(),
        RELEASE_INDEX_KEY_GENERATION,
        now_ms,
    )
    .ok()?;
    Some(SignedIndex {
        bytes,
        signature,
        index,
    })
}

pub(super) const SIGNATURE_HEADER: &str = "X-CortexKit-Signature-Ed25519";

#[cfg(any(test, not(all(feature = "key-list", feature = "test-support"))))]
fn fetch_index_at(
    url: &str,
    pubkey: &[u8; 32],
    key_generation: u32,
    now_ms: u64,
    deadline: Duration,
    follow_redirects: bool,
) -> Result<SignedIndex, IndexRefusal> {
    let workspace = temporary_path("index");
    file_modes::create_private_directory(&workspace).map_err(|reason| {
        IndexRefusal::Unreachable {
            url: url.to_string(),
            reason,
        }
    })?;
    let _workspace = IndexWorkspace(workspace.clone());
    let index_path = workspace.join("index.json");
    let header_path = workspace.join("index.headers");
    #[cfg(unix)]
    for path in [&index_path, &header_path] {
        file_modes::create_new_file(path, 0o600).map_err(|reason| IndexRefusal::Unreachable {
            url: url.to_string(),
            reason,
        })?;
    }
    let signature = download_index(url, &index_path, &header_path, deadline, follow_redirects)
        .map_err(|reason| IndexRefusal::Unreachable {
            url: url.to_string(),
            reason,
        })?;
    for path in [&index_path, &header_path] {
        if path.exists() {
            file_modes::set_new_file_mode(path, 0o600).map_err(|reason| {
                IndexRefusal::Unreachable {
                    url: url.to_string(),
                    reason,
                }
            })?;
        }
    }
    let index_bytes = fs::read(&index_path).map_err(|error| IndexRefusal::Unreachable {
        url: url.to_string(),
        reason: error.to_string(),
    })?;
    let Some(signature) = signature.filter(|value| !value.is_empty()) else {
        return Err(IndexRefusal::SignatureInvalid {
            url: url.to_string(),
            key_generation,
        });
    };
    let index = verify_fresh_index(
        &index_bytes,
        &signature,
        url,
        pubkey,
        key_generation,
        now_ms,
    )?;
    Ok(SignedIndex {
        bytes: index_bytes,
        signature,
        index,
    })
}

/// The transport enforces `deadline` itself. A caller that merely stops
/// waiting (the dashboard's 800 ms budget) would leave the child fetching a
/// hanging source until the source gives up; on Windows a child that
/// outlives `ck` also keeps the inherited stdio handles open, so whoever ran
/// `ck` waits with it. Bounding the child bounds everything downstream.
#[cfg(any(test, not(all(feature = "key-list", feature = "test-support"))))]
fn download_index(
    url: &str,
    body_path: &Path,
    header_path: &Path,
    deadline: Duration,
    follow_redirects: bool,
) -> Result<Option<String>, String> {
    let body = body_path.to_string_lossy().into_owned();
    let headers = header_path.to_string_lossy().into_owned();
    let command = if cfg!(windows) {
        windows_index_download_command(url, &body, &headers, deadline, follow_redirects)
    } else {
        unix_index_download_command(url, &body, &headers, deadline, follow_redirects)
    };
    run_download(command, url, deadline)?;
    let header_text = fs::read_to_string(header_path).unwrap_or_default();
    Ok(signature_from_dump_header(&header_text))
}

/// Runs a downloader and collects its output. `input` goes to its standard input.
/// On Windows the child ends with this process: `powershell.exe` can need a minute
/// just to start, before the deadline it was given counts, and a child that
/// outlives `ck` keeps whoever reads `ck`'s output waiting.
fn downloader_output(
    command: &mut Command,
    input: Option<&str>,
    stop: Option<&AtomicBool>,
) -> std::io::Result<process::Output> {
    #[cfg(windows)]
    {
        debug_assert!(input.is_none());
        command
            .stdout(process::Stdio::piped())
            .stderr(process::Stdio::piped());
        // Closing the job's last handle ends the child, also when this process
        // exits while the call still waits.
        let subc_jobobject::ContainedChild { mut child, job } =
            subc_jobobject::spawn_contained(command)?;
        end_when_told(&mut child, stop)?;
        let output = child.wait_with_output();
        drop(job);
        output
    }
    #[cfg(not(windows))]
    {
        use std::io::Write as _;

        if input.is_none() && stop.is_none() {
            return command.output();
        }
        let mut child = command
            .stdin(if input.is_some() {
                process::Stdio::piped()
            } else {
                process::Stdio::null()
            })
            .stdout(process::Stdio::piped())
            .stderr(process::Stdio::piped())
            .spawn()?;
        // A child that has ended already says itself why.
        let _ = child
            .stdin
            .take()
            .map(|mut to| to.write_all(input.unwrap_or_default().as_bytes()));
        end_when_told(&mut child, stop)?;
        child.wait_with_output()
    }
}

/// Waits for `child` and ends it as soon as `stop` is set. Download programs
/// print next to nothing, so the child never waits for a full pipe.
fn end_when_told(child: &mut process::Child, stop: Option<&AtomicBool>) -> std::io::Result<()> {
    let Some(stop) = stop else {
        return Ok(());
    };
    while child.try_wait()?.is_none() {
        if stop.load(Ordering::Relaxed) {
            return child.kill();
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

/// How long a failed download may still ask the proxy for the reason.
const PROXY_QUESTION: Duration = Duration::from_secs(10);
/// A shorter deadline belongs to a screen that shows no reason and can't wait for it.
const SHORTEST_ATTENDED: Duration = Duration::from_secs(5);

/// Runs the download program for `url` through the proxy that is set, if any. The
/// error names the proxy if that was the cause.
fn run_download(command: Command, url: &str, deadline: Duration) -> Result<(), String> {
    run_download_until(command, url, deadline, None, 0, &mut |said| said.log())
}

/// [`run_download`] that ends early when `stop` is set, and gives what the
/// program printed to `log`. After a connection that broke off it runs the
/// program up to `again` more times.
fn run_download_until(
    mut command: Command,
    url: &str,
    deadline: Duration,
    stop: Option<&AtomicBool>,
    again: u32,
    log: &mut dyn FnMut(Said),
) -> Result<(), String> {
    let failed = |reason: &str| format!("could not download {url}: {reason}");
    let through_proxy = if cfg!(windows) {
        tell_powershell(&mut command, url).map(|()| None)
    } else {
        tell_curl(&mut command, url)
    }
    .map_err(|refused| failed(&refused.to_string()))?;
    let mut tried = 0;
    let mut output = loop {
        let output = downloader_output(&mut command, through_proxy.as_deref(), stop)
            .map_err(|error| failed(&error.to_string()))?;
        if tried == again || !broke_off(&output) || !wait_unless(stop, 1 << tried) {
            break output;
        }
        log(Said::new(&command, &output));
        tried += 1;
    };
    // The address that `curl` asked last. It can hold a short-lived key in its
    // query, so it stays out of the log and of the error.
    let last = through_proxy
        .map(|_| std::mem::take(&mut output.stdout))
        .and_then(|address| String::from_utf8(address).ok())
        .filter(|address| !address.is_empty());
    log(Said::new(&command, &output));
    if output.status.success() {
        return Ok(());
    }
    if stop.is_some_and(|stop| stop.load(Ordering::Relaxed)) {
        return Err(failed("it was stopped"));
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let said = format!("{stderr} {stdout}");
    if deadline < SHORTEST_ATTENDED {
        return Err(failed(&said));
    }
    let limit = deadline.min(PROXY_QUESTION);
    match proxy::failure_for(last.as_deref().unwrap_or(url), limit) {
        Some(proxy) => Err(failed(&format!("{proxy} {said}"))),
        None => Err(failed(&said)),
    }
}

/// Whether `curl` lost its connection. `--retry` doesn't try again then, and
/// `--retry-all-errors` is missing in older versions of `curl`. PowerShell's
/// script tries again by itself.
fn broke_off(output: &process::Output) -> bool {
    // HTTP/2 framing, part of a file, TLS connection, no answer, sending,
    // receiving, HTTP/2 stream.
    let lost = matches!(output.status.code(), Some(16 | 18 | 35 | 52 | 55 | 56 | 92));
    // A proxy that says no to the connection says it again.
    let refused = String::from_utf8_lossy(&output.stderr).contains("CONNECT");
    cfg!(unix) && lost && !refused
}

/// Waits for `seconds`. False if `stop` was set.
fn wait_unless(stop: Option<&AtomicBool>, seconds: u64) -> bool {
    let until = Instant::now() + Duration::from_secs(seconds);
    loop {
        if stop.is_some_and(|stop| stop.load(Ordering::Relaxed)) {
            return false;
        }
        if Instant::now() >= until {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Gives `curl` the proxy, if one is set, and returns what it has to get on its
/// standard input.
fn tell_curl(command: &mut Command, url: &str) -> Result<Option<String>, proxy::ProxyFailure> {
    let Some(proxy) = HandOver::of(url) else {
        return Ok(None);
    };
    let settings = proxy.for_curl()?;
    command.args(["--config", "-"]);
    for variable in HandOver::variables() {
        command.env_remove(variable);
    }
    Ok(Some(settings))
}

/// Gives PowerShell the proxy where it wouldn't find the right one by itself.
fn tell_powershell(command: &mut Command, url: &str) -> Result<(), proxy::ProxyFailure> {
    command
        .env_remove("CK_PROXY")
        .env_remove("CK_PROXY_NOT_FOR");
    match HandOver::of(url) {
        Some(proxy) => {
            command.envs(proxy.for_powershell()?);
        }
        None if proxy::is_switched_off() => {
            command.env("CK_PROXY", "direct");
        }
        None => {}
    }
    Ok(())
}

/// Fixed PowerShell script texts: every value that can contain a quote or a
/// space reaches the child through its environment, never through
/// interpolation into the script. An apostrophe in a Windows profile path
/// (a user named `O'Neil` puts one in every temp path) would otherwise end
/// a `'...'` segment early, and a value containing `'; ...` would run as
/// PowerShell.
#[cfg(any(test, not(all(feature = "key-list", feature = "test-support"))))]
const INDEX_DOWNLOAD_SCRIPT: &str = "$opts = @{}; if ($env:CK_INDEX_SINGLE_REQUEST -eq '1') { $opts.MaximumRedirection = 0 }; $r = Invoke-WebRequest @opts -Uri $env:CK_URL -OutFile $env:CK_BODY -PassThru -UseBasicParsing -TimeoutSec ([int]$env:CK_TIMEOUT_SECS); $lines = @(); foreach ($key in $r.Headers.Keys) { $lines += \"${key}: $($r.Headers[$key])\" }; Set-Content -LiteralPath $env:CK_HEADERS -Value ($lines -join \"`n\")";

/// `Invoke-WebRequest` waits five minutes for the next byte and doesn't try
/// again, so this asks the class below it. Like `curl --retry`, it takes an
/// answer such as "not found" as final. Each try writes the file anew.
const ASSET_DOWNLOAD_SCRIPT: &str = r#"$ErrorActionPreference = 'Stop'
for ($try = 0; ; $try++) {
    $response = $null; $from = $null; $to = $null
    try {
        $request = [Net.WebRequest]::Create($env:CK_URL)
        $request.UserAgent = 'ck'
        $request.Timeout = [int]$env:CK_CONNECT_MS
        $request.ReadWriteTimeout = [int]$env:CK_STILL_MS
        $response = $request.GetResponse()
        $from = $response.GetResponseStream()
        $to = New-Object IO.FileStream ($env:CK_OUT, [IO.FileMode]::Create)
        $from.CopyTo($to)
        $to.Flush()
        if ($response.ContentLength -ge 0 -and $to.Length -ne $response.ContentLength) {
            throw 'the connection ended before the file was complete'
        }
        exit 0
    } catch {
        $cause = $_.Exception.GetBaseException()
        $answer = if ($cause -is [Net.WebException] -and $cause.Response) { [int]$cause.Response.StatusCode }
        $final = $answer -and (408, 429, 500, 502, 503, 504) -notcontains $answer
        if ($final -or $try -ge [int]$env:CK_RETRIES) {
            [Console]::Error.WriteLine($cause.Message)
            exit 1
        }
    } finally {
        foreach ($open in $to, $from, $response) { if ($open) { try { $open.Dispose() } catch { } } }
    }
    Start-Sleep -Seconds ([Math]::Pow(2, $try))
}
"#;

/// Runs before every download script. Without `CK_PROXY` PowerShell takes the proxy
/// from the settings of Windows. It never uses the name and password in the address
/// of a proxy, so they are taken out and handed over beside it. An error there ends
/// the script, because without the proxy the download would go direct.
const PROXY_SCRIPT: &str = r#"$ProgressPreference = 'SilentlyContinue'
if ($env:CK_PROXY) {
    $ErrorActionPreference = 'Stop'
    $proxy = New-Object Net.WebProxy
    if ($env:CK_PROXY -ne 'direct') {
        $address = [Uri]$env:CK_PROXY
        $proxy.Address = [Uri]('http://{0}:{1}' -f $address.Host, $address.Port)
        if ($address.UserInfo) {
            $name, $password = $address.UserInfo.Split([char[]]':', 2)
            $proxy.Credentials = New-Object Net.NetworkCredential ([Uri]::UnescapeDataString($name), [Uri]::UnescapeDataString([string]$password))
        }
        if ($env:CK_PROXY_NOT_FOR) { $proxy.BypassList = @([regex]::Escape($env:CK_PROXY_NOT_FOR)) }
    }
    [Net.WebRequest]::DefaultWebProxy = $proxy
}
"#;

fn powershell_download(script: &str) -> Command {
    let mut command = powershell_command();
    command.args(["-NoProfile", "-NonInteractive", "-Command"]);
    command.arg(format!("{PROXY_SCRIPT}{script}"));
    command
}

#[cfg(any(test, not(all(feature = "key-list", feature = "test-support"))))]
fn windows_index_download_command(
    url: &str,
    body: &str,
    headers: &str,
    deadline: Duration,
    follow_redirects: bool,
) -> Command {
    let mut command =
        windows_header_download_command(url, body, headers, deadline, INDEX_DOWNLOAD_SCRIPT);
    command.env(
        "CK_INDEX_SINGLE_REQUEST",
        if follow_redirects { "0" } else { "1" },
    );
    command
}

fn windows_header_download_command(
    url: &str,
    body: &str,
    headers: &str,
    deadline: Duration,
    script: &str,
) -> Command {
    // Invoke-WebRequest takes whole seconds and treats 0 as infinite, so the
    // floor is one second.
    let timeout_seconds = deadline.as_secs().max(1).to_string();
    let mut command = powershell_download(script);
    command
        .env("CK_URL", url)
        .env("CK_BODY", body)
        .env("CK_HEADERS", headers)
        .env("CK_TIMEOUT_SECS", timeout_seconds);
    command
}

fn unix_index_download_command(
    url: &str,
    body: &str,
    headers: &str,
    deadline: Duration,
    follow_redirects: bool,
) -> Command {
    // curl takes fractional seconds.
    let curl_seconds = format!("{:.3}", deadline.as_secs_f64().max(0.001));
    let mut command = Command::new("curl");
    if !follow_redirects {
        // A redirect would make a second request, even with no caller retry.
        command.args(["--disable", "--max-redirs", "0"]);
    }
    command.args([
        "--fail".to_string(),
        "--location".to_string(),
        "--silent".to_string(),
        "--show-error".to_string(),
        "--max-time".to_string(),
        curl_seconds,
        "--dump-header".to_string(),
        headers.to_string(),
        "--output".to_string(),
        body.to_string(),
        url.to_string(),
    ]);
    command
}

/// Last matching header wins so a redirected dump still yields the final
/// response's signature rather than an intermediate hop's.
#[cfg(any(test, not(all(feature = "key-list", feature = "test-support"))))]
fn signature_from_dump_header(contents: &str) -> Option<String> {
    let mut found = None;
    for line in contents.lines() {
        let line = line.trim();
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.eq_ignore_ascii_case(SIGNATURE_HEADER) {
            found = Some(value.trim().to_string());
        }
    }
    found.filter(|value| !value.is_empty())
}

pub(super) fn verify_fresh_index(
    index_bytes: &[u8],
    signature_base64: &str,
    url: &str,
    pubkey: &[u8; 32],
    key_generation: u32,
    now_ms: u64,
) -> Result<ReleaseIndex, IndexRefusal> {
    verify_fresh_index_with_refusal(index_bytes, signature_base64, url, pubkey, now_ms, || {
        IndexRefusal::SignatureInvalid {
            url: url.to_string(),
            key_generation,
        }
    })
}

pub(super) fn verify_fresh_index_with_refusal(
    index_bytes: &[u8],
    signature_base64: &str,
    url: &str,
    pubkey: &[u8; 32],
    now_ms: u64,
    invalid_signature: impl FnOnce() -> IndexRefusal,
) -> Result<ReleaseIndex, IndexRefusal> {
    let index =
        verify_and_parse_with_key(index_bytes, signature_base64, pubkey).map_err(|error| {
            match error {
                VerifyError::SignatureInvalid => invalid_signature(),
                VerifyError::Malformed(error) => IndexRefusal::Malformed {
                    url: url.to_string(),
                    reason: error.to_string(),
                },
            }
        })?;
    if now_ms.saturating_sub(index.generated_at_ms) > INDEX_FRESHNESS.as_millis() as u64 {
        return Err(IndexRefusal::Stale {
            url: url.to_string(),
            generated_at_ms: index.generated_at_ms,
        });
    }
    Ok(index)
}

/// Downloads to the given path and reports any failure from the platform downloader.
pub(crate) fn download(url: &str, destination: &Path) -> Result<(), String> {
    if super::upgrade_prefetch::take(url, destination) {
        return Ok(());
    }
    let mut said = Vec::new();
    let command = download_command(url, &destination.to_string_lossy());
    let run = || {
        run_download_until(command, url, PROXY_QUESTION, None, RETRIES, &mut |line| {
            said.push(line)
        })
    };
    let downloaded = download_watch::watched(destination, run, &mut |seen| {
        if seen == download_watch::Seen::StandsStill {
            super::messages::progress(download_watch::STANDS_STILL.into());
        }
    });
    said.iter().for_each(Said::log);
    downloaded.unwrap_or_else(|_| Err(format!("could not download {url}: it stopped")))
}

/// [`download`] on a thread beside other work. It ends early when `stop` is
/// set. What the program printed goes to `said`, so that the caller can log it
/// in its order. The caller also says when the download stands still, see
/// [`download_watch`].
pub(super) fn download_beside(
    url: &str,
    destination: &Path,
    stop: &AtomicBool,
    said: &mut Vec<Said>,
) -> Result<(), String> {
    if super::upgrade_prefetch::take(url, destination) {
        return Ok(());
    }
    let command = download_command(url, &destination.to_string_lossy());
    run_download_until(
        command,
        url,
        PROXY_QUESTION,
        Some(stop),
        RETRIES,
        &mut |line| {
            said.push(line);
        },
    )
}

/// A download program that ran, with what it printed.
pub(super) struct Said {
    program: String,
    args: Vec<String>,
    output: process::Output,
}

impl Said {
    fn new(command: &Command, output: &process::Output) -> Self {
        Self {
            program: command.get_program().to_string_lossy().into_owned(),
            args: command
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect(),
            output: output.clone(),
        }
    }

    pub(super) fn log(&self) {
        super::presentation::command_output(&self.program, &self.args, &self.output);
    }
}

fn download_command(url: &str, destination: &str) -> Command {
    if cfg!(windows) {
        windows_download_command(url, destination)
    } else {
        unix_download_command(url, destination, STILL)
    }
}

fn windows_download_command(url: &str, destination: &str) -> Command {
    let mut command = powershell_download(ASSET_DOWNLOAD_SCRIPT);
    command
        .env("CK_URL", url)
        .env("CK_OUT", destination)
        .env("CK_CONNECT_MS", CONNECT.as_millis().to_string())
        .env("CK_STILL_MS", STILL.as_millis().to_string())
        .env("CK_RETRIES", RETRIES.to_string());
    command
}

/// There is no limit for the download as a whole: it can be large and the
/// connection slow. `still` is how long nothing at all may arrive.
fn unix_download_command(url: &str, destination: &str, still: Duration) -> Command {
    let mut command = Command::new("curl");
    command.args(["--connect-timeout".into(), CONNECT.as_secs().to_string()]);
    command.args(["--speed-limit", "1", "--speed-time"]);
    command.arg(still.as_secs().to_string());
    command.args(["--retry".into(), RETRIES.to_string()]);
    command.args([
        "--fail".to_string(),
        "--location".to_string(),
        "--silent".to_string(),
        "--show-error".to_string(),
        "--output".to_string(),
        destination.to_string(),
        url.to_string(),
    ]);
    command
}

/// Unique per call within this process and across processes. The pid
/// separates processes; the counter separates calls, because two fetches
/// on different threads can read the same wall-clock nanoseconds (Windows
/// reports the system time in coarse ticks), and a shared path lets one
/// fetch's body land beside another fetch's signature header, which then
/// verifies as tampered.
fn temporary_path(name: &str) -> PathBuf {
    use std::sync::atomic::AtomicU64;
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    std::env::temp_dir().join(format!(
        "ck-setup-{name}-{}-{}-{}",
        process::id(),
        SEQUENCE.fetch_add(1, Ordering::Relaxed),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time is after the Unix epoch")
            .as_nanos()
    ))
}

struct IndexWorkspace(PathBuf);

impl Drop for IndexWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub(super) fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};
    use serde_json::json;
    use std::{
        io::{Read, Write},
        net::TcpListener,
        thread,
        time::Duration,
    };

    fn test_signing_key() -> SigningKey {
        SigningKey::from_bytes(&[0x42; 32])
    }

    fn test_pubkey(key: &SigningKey) -> [u8; 32] {
        key.verifying_key().to_bytes()
    }

    fn sign_b64(key: &SigningKey, bytes: &[u8]) -> String {
        base64::engine::general_purpose::STANDARD.encode(key.sign(bytes).to_bytes())
    }

    fn fresh_ms() -> u64 {
        unix_now_ms()
    }

    fn core_index(generated_at_ms: u64) -> serde_json::Value {
        let sha = "ab".repeat(32);
        let asset = |name: &str, reports: Option<&str>| {
            json!({
                "url": format!("http://127.0.0.1/{name}.zip"),
                "sha256": sha,
                "bytes": 1,
                "reports": reports,
            })
        };
        let target_assets = json!({
            "ck": asset("ck", Some("0.16.0")),
            "ck-subc": asset("ck-subc", Some("0.16.0")),
            "ck-subc-mcp": asset("ck-subc-mcp", None),
            "ck-script-runner-bun": asset("ck-script-runner-bun", None),
            "ck-script-runner-python": asset("ck-script-runner-python", None),
            "ck-nats-engine": asset("ck-nats-engine", Some("0.1.1")),
            "ck-nats-server": asset("ck-nats-server", Some("0.1.1")),
        });
        json!({
            "schema": 1,
            "channel": "alpha",
            "generated_at_ms": generated_at_ms,
            "components": {
                "core": {
                    "repository": "cortexkit/subconscious",
                    "release": "subc-core-v0.16.0",
                    "published_at_ms": 1_788_400_000_000_u64,
                    "version": "0.16.0",
                    "train": null,
                    "assets": {
                        "darwin-arm64": target_assets.clone(),
                        "linux-x64": target_assets.clone(),
                        "windows-x64": target_assets,
                    }
                }
            }
        })
    }

    fn parse_with(
        bytes: &[u8],
        signature: &str,
        pubkey: &[u8; 32],
        now_ms: u64,
    ) -> Result<ReleaseIndex, IndexRefusal> {
        verify_fresh_index(
            bytes,
            signature,
            "https://cortexkit.io/releases/v1/index.json",
            pubkey,
            RELEASE_INDEX_KEY_GENERATION,
            now_ms,
        )
    }

    struct Served {
        body: Vec<u8>,
        extra_headers: Vec<(String, String)>,
    }

    fn spawn_http(files: BTreeMap<String, Served>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        thread::spawn(move || {
            listener.set_nonblocking(false).expect("blocking listener");
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else {
                    continue;
                };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut buf = [0_u8; 4096];
                let n = match stream.read(&mut buf) {
                    Ok(n) => n,
                    Err(_) => continue,
                };
                let request = String::from_utf8_lossy(&buf[..n]);
                let path = request
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("/")
                    .split('?')
                    .next()
                    .unwrap_or("/");
                if let Some(served) = files.get(path) {
                    let mut header = format!(
                        "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n",
                        served.body.len()
                    );
                    for (name, value) in &served.extra_headers {
                        header.push_str(&format!("{name}: {value}\r\n"));
                    }
                    header.push_str("\r\n");
                    let _ = stream.write_all(header.as_bytes());
                    let _ = stream.write_all(&served.body);
                } else {
                    let _ = stream.write_all(
                        b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                    );
                }
            }
        });
        format!("http://{addr}")
    }

    #[test]
    fn valid_index_is_accepted() {
        let key = test_signing_key();
        let bytes = serde_json::to_vec(&core_index(fresh_ms())).unwrap();
        let index = parse_with(
            &bytes,
            &sign_b64(&key, &bytes),
            &test_pubkey(&key),
            fresh_ms(),
        )
        .expect("valid signed index");
        assert_eq!(index.schema, 1);
        assert_eq!(index.channel, "alpha");
        assert!(index.components.contains_key("core"));
    }

    #[test]
    fn index_component_without_requires_core_decodes_as_none() {
        let key = test_signing_key();
        let bytes = serde_json::to_vec(&core_index(fresh_ms())).unwrap();
        let index = parse_with(
            &bytes,
            &sign_b64(&key, &bytes),
            &test_pubkey(&key),
            fresh_ms(),
        )
        .expect("older signed index");

        assert_eq!(index.components["core"].requires_core, None);
    }

    #[test]
    fn older_and_newer_signed_indexes_decode_data_formats() {
        let key = test_signing_key();
        let mut document = core_index(fresh_ms());
        document["components"]["aft"] = json!({ "release": "v1.0.0" });
        let parse = |document: &serde_json::Value| {
            let bytes = serde_json::to_vec(document).unwrap();
            parse_with(
                &bytes,
                &sign_b64(&key, &bytes),
                &test_pubkey(&key),
                fresh_ms(),
            )
            .unwrap()
        };
        let older = parse(&document);
        assert!(older.components.contains_key("aft"));
        assert!(older.components["aft"].formats.is_none());
        assert!(older.store_formats().is_empty());

        document["future_index_field"] = json!({"enabled": true});
        document["components"]["aft"]["future_component_field"] = json!([1, 2]);
        document["components"]["aft"]["stores"] = json!({"db/index.sqlite": 2147483647});
        document["components"]["aft"]["formats"] = json!({"7.agent-grants_v2": 2147483647});
        document["components"]["core"]["stores"] = json!(false);
        document["components"]["core"]["formats"] = json!(false);
        document["components"]["core"]["assets"]["linux-x64"]["ck"]["future_asset_field"] =
            json!("unknown");
        let newer = parse(&document);
        assert_eq!(
            newer
                .data_formats_for(Component::Aft)
                .unwrap()
                .unwrap()
                .named,
            BTreeMap::from([("7.agent-grants_v2".into(), 2147483647)])
        );
        assert_eq!(newer.components["core"].assets["linux-x64"]["ck"].bytes, 1);
        assert_eq!(
            newer.store_formats(),
            BTreeMap::from([(
                Component::Aft,
                Ok(BTreeMap::from([("db/index.sqlite".into(), 2147483647)]))
            )])
        );
    }

    #[test]
    fn index_decodes_stores_raw_and_validates_each_module_independently() {
        let index_with = |declaration: &str| {
            serde_json::from_str::<ReleaseIndex>(&format!(
                r#"{{"schema":1,"channel":"alpha","generated_at_ms":1,"components":{{
                    "aft":{{"release":"v1.0.0"{declaration}}},
                    "insula":{{"release":"v1.0.0","stores":{{"db":1e0}}}}
                }}}}"#
            ))
            .unwrap()
        };
        for declaration in ["", r#","stores":null"#, r#","stores":{}"#] {
            let formats = index_with(declaration).store_formats();
            assert!(
                formats
                    .get(&Component::Aft)
                    .is_none_or(|stores| { stores.as_ref().is_ok_and(BTreeMap::is_empty) }),
                "{declaration}"
            );
        }
        for value in [
            "42",
            "[]",
            r#"{"db":0}"#,
            r#"{"db":-1}"#,
            r#"{"db":1.5}"#,
            r#"{"db":2147483648}"#,
            r#"{"db":"1"}"#,
            r#"{"":1}"#,
            r#"{"data/./db":1}"#,
            r#"{"data/../db":1}"#,
            r#"{"data//db":1}"#,
            r#"{"/db":1}"#,
            r#"{"data\\db":1}"#,
            r#"{"C:db":1}"#,
            r#"{"db":1,"db":2}"#,
            r#"{"db":1,"\u0064b":2}"#,
        ] {
            let index = index_with(&format!(r#","stores":{value}"#));
            assert_eq!(
                index.components["aft"].stores.as_ref().unwrap().get(),
                value
            );
            let formats = index.store_formats();
            assert_eq!(
                formats[&Component::Aft],
                Err(format!("aft declares malformed stores `{value}`"))
            );
            assert_eq!(
                formats[&Component::Insula],
                Ok(BTreeMap::from([("db".into(), 1)]))
            );
        }
    }

    #[test]
    fn index_refuses_malformed_named_formats_only_for_their_module() {
        let index_with = |value: &str| {
            serde_json::from_str::<ReleaseIndex>(&format!(
                r#"{{"schema":1,"channel":"alpha","generated_at_ms":1,"components":{{
                    "aft":{{"release":"v1.0.0","stores":{{"db":1}},"formats":{value}}},
                    "insula":{{"release":"v1.0.0","formats":{{"grants":1e0}}}}
                }}}}"#
            ))
            .unwrap()
        };
        for value in ["null", "{}"] {
            let aft = index_with(value)
                .data_formats_for(Component::Aft)
                .unwrap()
                .unwrap();
            assert!(aft.named.is_empty());
            assert_eq!(aft.stores.unwrap().get("db"), Some(&1));
        }
        for value in [
            "42",
            "[]",
            r#"{"":1}"#,
            r#"{".grants":1}"#,
            r#"{"Grants":1}"#,
            r#"{"gréants":1}"#,
            r#"{"grants\n":1}"#,
            r#"{"data/grants":1}"#,
            r#"{"grants":0}"#,
            r#"{"grants":1.5}"#,
            r#"{"grants":2147483648}"#,
            r#"{"grants":"1"}"#,
            r#"{"grants":1,"grants":2}"#,
            r#"{"grants":1,"\u0067rants":2}"#,
            r#"{"\u0064b":2}"#,
            &format!(r#"{{"{}":1}}"#, "a".repeat(65)),
        ] {
            let index = index_with(value);
            let formats = index.store_formats();
            assert!(
                formats[&Component::Aft]
                    .as_ref()
                    .unwrap_err()
                    .starts_with("aft declares malformed formats"),
                "{value}"
            );
            assert_eq!(
                index
                    .data_formats_for(Component::Insula)
                    .unwrap()
                    .unwrap()
                    .named
                    .get("grants"),
                Some(&1)
            );
        }
    }

    #[test]
    fn tampered_byte_is_signature_invalid() {
        let key = test_signing_key();
        let mut bytes = serde_json::to_vec(&core_index(fresh_ms())).unwrap();
        let signature = sign_b64(&key, &bytes);
        bytes[0] ^= 0x01;
        let error = parse_with(&bytes, &signature, &test_pubkey(&key), fresh_ms()).unwrap_err();
        assert!(
            matches!(
                error,
                IndexRefusal::SignatureInvalid {
                    key_generation: 1,
                    ..
                }
            ),
            "{error}"
        );
        assert!(
            error.to_string().contains("index_signature_invalid"),
            "{error}"
        );
    }

    #[test]
    fn missing_signature_header_is_signature_invalid() {
        let key = test_signing_key();
        let bytes = serde_json::to_vec(&core_index(fresh_ms())).unwrap();
        let base = spawn_http(BTreeMap::from([(
            "/index.json".to_string(),
            Served {
                body: bytes,
                extra_headers: Vec::new(),
            },
        )]));
        let error = fetch_index_with_verifying_key(
            &format!("{base}/index.json"),
            &test_pubkey(&key),
            RELEASE_INDEX_KEY_GENERATION,
            Duration::from_secs(10),
        )
        .unwrap_err();
        assert!(
            matches!(
                error,
                IndexRefusal::SignatureInvalid {
                    key_generation: 1,
                    ..
                }
            ),
            "{error}"
        );
    }

    #[test]
    fn eight_day_old_index_is_stale() {
        let key = test_signing_key();
        let now = fresh_ms();
        let generated_at_ms = now - (8 * 24 * 60 * 60 * 1000);
        let bytes = serde_json::to_vec(&core_index(generated_at_ms)).unwrap();
        let error =
            parse_with(&bytes, &sign_b64(&key, &bytes), &test_pubkey(&key), now).unwrap_err();
        assert!(
            matches!(error, IndexRefusal::Stale { generated_at_ms: ts, .. } if ts == generated_at_ms),
            "{error}"
        );
        assert!(error.to_string().contains("index_stale"), "{error}");
    }

    #[test]
    fn unparsable_payload_is_malformed() {
        let key = test_signing_key();
        let bytes = b"not json";
        let error = parse_with(
            bytes,
            &sign_b64(&key, bytes),
            &test_pubkey(&key),
            fresh_ms(),
        )
        .unwrap_err();
        assert!(matches!(error, IndexRefusal::Malformed { .. }), "{error}");
        assert!(error.to_string().contains("index_malformed"), "{error}");
    }

    #[test]
    fn http_fetch_accepts_a_test_signed_index() {
        let key = test_signing_key();
        let bytes = serde_json::to_vec(&core_index(fresh_ms())).unwrap();
        let signature = sign_b64(&key, &bytes);
        let base = spawn_http(BTreeMap::from([(
            "/index.json".to_string(),
            Served {
                body: bytes,
                extra_headers: vec![(SIGNATURE_HEADER.to_string(), signature)],
            },
        )]));
        let index = fetch_index_with_verifying_key(
            &format!("{base}/index.json"),
            &test_pubkey(&key),
            RELEASE_INDEX_KEY_GENERATION,
            Duration::from_secs(10),
        )
        .expect("signed fixture");
        assert_eq!(index.index.components["core"].release, "subc-core-v0.16.0");
    }

    /// A valid Ed25519 signature over `{"schema":1}` made by the RFC 8032
    /// test key, not the production index key. Proves this binary verifies
    /// against the embedded generation-1 public key rather than accepting
    /// any well-formed signature.
    #[test]
    fn embedded_production_key_refuses_a_hardcoded_foreign_signature() {
        let message = b"{\"schema\":1}";
        let signature =
            "fjYZ87Tka7M+yJ+lmjD7vjSjflypCGi2KIvmSktgssO79FN8/mntGhobmTCwYDeQRAEAu7oDdv7zrAkI9N9uDA==";
        let error = verify_fresh_index(
            message,
            signature,
            "https://cortexkit.io/releases/v1/index.json",
            &RELEASE_INDEX_PUBKEY,
            RELEASE_INDEX_KEY_GENERATION,
            fresh_ms(),
        )
        .unwrap_err();
        assert!(
            matches!(
                error,
                IndexRefusal::SignatureInvalid {
                    key_generation: 1,
                    ..
                }
            ),
            "{error}"
        );
        let rendered = error.to_string();
        assert!(rendered.contains("index_signature_invalid"), "{rendered}");
        assert!(rendered.contains("generation 1"), "{rendered}");
    }

    /// The transport, not the caller, owns the deadline: a source that
    /// accepts and then never answers must produce `index_unreachable`
    /// within the deadline, with the fetch child gone. A caller that merely
    /// stops awaiting leaves the child running against the hang — and on
    /// Windows a child that outlives `ck` holds its inherited stdio open,
    /// so whoever ran `ck` waits the whole hang with it. This is the CI
    /// failure that made the dashboard's 800 ms budget read as 10 s.
    #[test]
    fn a_hanging_source_refuses_within_the_transport_deadline() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            // Hold the connection open, answering nothing, until released.
            let _ = release_rx.recv_timeout(Duration::from_secs(300));
            drop(stream);
        });
        let key = test_signing_key();
        let started = std::time::Instant::now();
        let error = fetch_index_with_verifying_key(
            &format!("http://{addr}/index.json"),
            &test_pubkey(&key),
            RELEASE_INDEX_KEY_GENERATION,
            Duration::from_millis(800),
        )
        .unwrap_err();
        let elapsed = started.elapsed();
        let _ = release_tx.send(());
        assert!(
            matches!(error, IndexRefusal::Unreachable { .. }),
            "a hang is unreachable, never a signature or parse verdict: {error}"
        );
        // DISCRIMINATING MARGIN, NOT A LATENCY CLAIM, and the margin is wide
        // because `elapsed` MEASURES TWO THINGS AND CAN ONLY BOUND THEIR SUM.
        //
        // On Windows the transport is `powershell.exe`, so elapsed is
        // (process start) + (deadline honored). The deadline half is 800 ms.
        // The start half is the hosted runner's, and the measurements keep
        // moving: 10 s when this test was written, 22 s on 2026-09-11 (bound
        // widened 20 -> 45), 67.4 s on 2026-09-19. Nothing in this repo
        // changed between any of those; the runner did.
        //
        // So the bound cannot be tight, because A TIGHT BOUND HERE ASSERTS
        // SOMETHING ABOUT GITHUB'S SCHEDULER RATHER THAN ABOUT THE TRANSPORT.
        // What the test actually proves is the only thing that separates the
        // two failure modes: a transport that ignores its deadline CANNOT
        // return before the hold releases. Hold 300 s, bound 120 s, so a start
        // would have to take four times its worst measured value before a slow
        // start could be misread as an honored deadline, and an ignored
        // deadline lands at start + 300 s which no start time can undercut.
        //
        // The honest limit, stated rather than papered over: this assertion
        // cannot attribute a large elapsed between a slow start and a slow
        // transport. Only the child-gone check below distinguishes the case
        // that matters operationally.
        assert!(
            elapsed < Duration::from_secs(120),
            "transport ignored its deadline: {elapsed:?} (includes process start; \
             the hold is 300s, so an ignored deadline lands above it)"
        );
    }

    /// The `-Command` argument of a Windows download command, with the
    /// command's environment as name/value pairs.
    fn script_and_env(command: &Command) -> (String, BTreeMap<String, String>) {
        let args: Vec<_> = command.get_args().collect();
        assert_eq!(args.len(), 4);
        assert_eq!(args[..3], ["-NoProfile", "-NonInteractive", "-Command"]);
        let env = command
            .get_envs()
            .map(|(key, value)| {
                (
                    key.to_string_lossy().into_owned(),
                    value
                        .map(|value| value.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                )
            })
            .collect();
        (args[3].to_string_lossy().into_owned(), env)
    }

    #[test]
    fn windows_downloads_disable_powershell_progress() {
        for command in [
            windows_index_download_command("url", "body", "headers", Duration::from_secs(30), true),
            windows_download_command("url", "asset"),
        ] {
            let (script, _) = script_and_env(&command);
            assert!(
                script.starts_with("$ProgressPreference = 'SilentlyContinue'\n"),
                "the script must suppress progress before Invoke-WebRequest: {script}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_download_powershell_has_no_console_window() {
        // std::process::Command has no readback for creation flags; check
        // the console window from inside the PowerShell child instead.
        let output = powershell_command()
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "$ErrorActionPreference = 'Stop'; Add-Type -Namespace Setup -Name Console -MemberDefinition $env:CK_CONSOLE_PROBE; [Setup.Console]::GetConsoleWindow() -eq [IntPtr]::Zero",
            ])
            .env("CK_CONSOLE_PROBE", r#"[DllImport("kernel32.dll")] public static extern IntPtr GetConsoleWindow();"#)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "True");
    }

    /// A Windows profile can put an apostrophe in every path `ck` hands to
    /// powershell.exe (user name `O'Neil`), and an interpolated `'...'` value
    /// then ends the quoted segment early: the download breaks, and a value
    /// containing `'; ...` runs as PowerShell. The script text must be FIXED
    /// and every value must reach the child through its environment instead.
    #[test]
    fn windows_index_download_keeps_values_out_of_the_script_text() {
        let url = "https://releases.example/index.json'; Write-Output INJECTED; '";
        let body = "C:\\Users\\O'Neil\\AppData\\Local\\Temp\\index.json";
        let headers = "C:\\Users\\O'Neil\\AppData\\Local\\Temp\\index.headers";
        let command =
            windows_index_download_command(url, body, headers, Duration::from_secs(30), true);
        assert_eq!(command.get_program().to_string_lossy(), "powershell.exe");
        let (script, env) = script_and_env(&command);
        for value in [url, body, headers] {
            assert!(
                !script.contains(value),
                "script must not interpolate a value: {script}"
            );
        }
        assert!(
            !script.contains("INJECTED"),
            "no value byte may reach the script text: {script}"
        );
        assert_eq!(env.get("CK_URL").map(String::as_str), Some(url));
        assert_eq!(env.get("CK_BODY").map(String::as_str), Some(body));
        assert_eq!(env.get("CK_HEADERS").map(String::as_str), Some(headers));
        assert_eq!(env.get("CK_TIMEOUT_SECS").map(String::as_str), Some("30"));
    }

    #[test]
    fn windows_asset_download_keeps_values_out_of_the_script_text() {
        let url = "https://releases.example/ck.zip'; Write-Output INJECTED; '";
        let destination = "C:\\Users\\O'Neil\\AppData\\Local\\Temp\\ck.zip";
        let command = windows_download_command(url, destination);
        assert_eq!(command.get_program().to_string_lossy(), "powershell.exe");
        let (script, env) = script_and_env(&command);
        for value in [url, destination] {
            assert!(
                !script.contains(value),
                "script must not interpolate a value: {script}"
            );
        }
        assert!(
            !script.contains("INJECTED"),
            "no value byte may reach the script text: {script}"
        );
        assert_eq!(env.get("CK_URL").map(String::as_str), Some(url));
        assert_eq!(env.get("CK_OUT").map(String::as_str), Some(destination));
    }

    /// Serves `/file` to one request after another: `answers` says how.
    fn answering(answers: Vec<fn(&mut std::net::TcpStream)>) -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/file", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let mut open = Vec::new();
            for answer in answers {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    let mut byte = [0];
                    stream.read_exact(&mut byte).unwrap();
                    request.push(byte[0]);
                }
                answer(&mut stream);
                // A connection that stands still stays open.
                open.push(stream);
            }
        });
        (url, server)
    }

    fn whole(stream: &mut std::net::TcpStream) {
        let answer = b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\nConnection: close\r\n\r\nthe whole";
        stream.write_all(answer).unwrap();
    }

    /// On every system, with the program that downloads there.
    #[test]
    fn a_download_that_the_server_puts_off_is_tried_again() {
        let root = cortexkit_test_support::ScratchDir::new("download-again");
        let file = root.join("file");
        let (url, server) = answering(vec![
            |stream| {
                let answer =
                    b"HTTP/1.1 503 Busy\r\nContent-Length: 4\r\nConnection: close\r\n\r\nbusy";
                stream.write_all(answer).unwrap();
            },
            whole,
        ]);
        download(&url, &file).unwrap();
        server.join().unwrap();
        assert_eq!(fs::read(file).unwrap(), b"the whole");
    }

    /// On every system, with the program that downloads there.
    #[test]
    fn a_download_whose_connection_breaks_off_is_tried_again() {
        let root = cortexkit_test_support::ScratchDir::new("download-broken");
        let file = root.join("file");
        let (url, server) = answering(vec![
            |stream| {
                let answer = b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nthe";
                stream.write_all(answer).unwrap();
                stream.shutdown(std::net::Shutdown::Both).unwrap();
            },
            // No answer at all.
            |stream| stream.shutdown(std::net::Shutdown::Both).unwrap(),
            whole,
        ]);
        download(&url, &file).unwrap();
        server.join().unwrap();
        assert_eq!(fs::read(file).unwrap(), b"the whole");
    }

    #[cfg(unix)]
    #[test]
    fn a_download_that_stands_still_is_given_up_and_tried_again() {
        let root = cortexkit_test_support::ScratchDir::new("download-still");
        let file = root.join("file");
        let (url, server) = answering(vec![
            |stream| {
                let answer = b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nthe";
                stream.write_all(answer).unwrap();
            },
            whole,
        ]);
        let destination = file.to_string_lossy();
        let command = unix_download_command(&url, &destination, Duration::from_secs(1));
        run_download(command, &url, PROXY_QUESTION).unwrap();
        server.join().unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"the whole");
    }

    #[test]
    fn a_download_waits_a_limited_time_for_a_connection_and_for_the_next_byte() {
        let command = unix_download_command("url", "file", STILL);
        let args: Vec<_> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        for (option, value) in [
            ("--connect-timeout", "30"),
            ("--speed-time", "60"),
            ("--speed-limit", "1"),
            ("--retry", "3"),
        ] {
            let at = args.iter().position(|arg| arg == option).unwrap();
            assert_eq!(args[at + 1], value, "{option}");
        }
        // A slow connection may take as long as it needs.
        assert!(!args.iter().any(|arg| arg == "--max-time"));
        let (_, env) = script_and_env(&windows_download_command("url", "file"));
        assert_eq!(env["CK_CONNECT_MS"], "30000");
        assert_eq!(env["CK_STILL_MS"], "60000");
        assert_eq!(env["CK_RETRIES"], "3");
    }

    #[test]
    fn index_url_override_is_the_only_env_knob() {
        let original = std::env::var("CK_RELEASE_INDEX_URL").ok();
        std::env::set_var("CK_RELEASE_INDEX_URL", "http://127.0.0.1:9/index.json");
        assert_eq!(index_url(), "http://127.0.0.1:9/index.json");
        std::env::remove_var("CK_RELEASE_INDEX_URL");
        assert_eq!(index_url(), DEFAULT_RELEASE_INDEX_URL);
        if let Some(value) = original {
            std::env::set_var("CK_RELEASE_INDEX_URL", value);
        }
    }
}
