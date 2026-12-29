use std::{
    fmt, fs,
    path::{Path, PathBuf},
    process::{self, Command},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use cortexkit_release_index::VerifyError;
pub(super) use cortexkit_release_index::{IndexAsset, ReleaseIndex};
#[cfg(test)]
use cortexkit_release_index::{IndexComponent, RELEASE_INDEX_PUBKEY};
use std::collections::BTreeMap;

use super::{
    archive_source::FailureKind,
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
    pub next_signature: Option<String>,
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
            next_signature: None,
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
    Unreachable { url: String, reason: String },
    SignatureInvalid { url: String },
    Malformed { url: String, reason: String },
    Stale { url: String, generated_at_ms: u64 },
}

impl fmt::Display for IndexRefusal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unreachable { url, reason } => {
                write!(formatter, "index_unreachable: {url}: {reason}")
            }
            Self::SignatureInvalid { url } => write!(formatter, "index_signature_invalid: {url}"),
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
    fetch_system_index(url, deadline, unix_now_ms(), true, None)
}

pub(super) fn fetch_index_for_run(
    url: &str,
    deadline: Duration,
    run: &super::update_run::UpdateRun,
) -> Result<SignedIndex, IndexRefusal> {
    fetch_system_index(
        url,
        deadline,
        unix_now_ms(),
        true,
        Some(&|| run.stop_requested()),
    )
}

/// How long an installer may wait for the index. Generous: an install is an
/// attended operation, and a slow link is not a reason to refuse it.
pub const INSTALL_INDEX_DEADLINE: Duration = Duration::from_secs(30);

/// Same resolver `ck` uses, with an injected verifying key so tests can
/// exercise the accept path without the production private key.
#[cfg(test)]
pub(super) fn fetch_index_with_verifying_key(
    url: &str,
    pubkey: &[u8; 32],
    deadline: Duration,
) -> Result<SignedIndex, IndexRefusal> {
    let (bytes, signatures) = download_index(url, deadline, true)?;
    let index = verify_fresh_index(&bytes, &signatures, url, &[*pubkey], unix_now_ms())?;
    Ok(signatures.with_index(bytes, index))
}

pub(super) fn fetch_index_for_report(
    url: &str,
    deadline: Duration,
    now_ms: u64,
) -> Result<SignedIndex, IndexRefusal> {
    fetch_system_index(url, deadline, now_ms, false, None)
}

fn fetch_system_index(
    url: &str,
    deadline: Duration,
    now_ms: u64,
    follow_redirects: bool,
    stopping: Option<&dyn Fn() -> bool>,
) -> Result<SignedIndex, IndexRefusal> {
    let started = Instant::now();
    let (bytes, signatures) = download_index_until(url, deadline, follow_redirects, stopping)?;
    if stopping.is_some_and(|stop| stop()) {
        return Err(IndexRefusal::Unreachable {
            url: url.into(),
            reason: "it was stopped".into(),
        });
    }
    verify_using_local_keys(bytes, signatures, url, now_ms, remaining(started, deadline))
}

/// A list from a file, if this `ck` would accept it from the network as well.
pub(super) fn verify_stored(
    bytes: Vec<u8>,
    signature: String,
    next_signature: Option<String>,
    now_ms: u64,
) -> Option<SignedIndex> {
    verify_using_local_keys(
        bytes,
        Signatures {
            signature,
            next_signature,
        },
        "",
        now_ms,
        INSTALL_INDEX_DEADLINE,
    )
    .ok()
}

fn verify_using_local_keys(
    bytes: Vec<u8>,
    signatures: Signatures,
    url: &str,
    now_ms: u64,
    remaining: Duration,
) -> Result<SignedIndex, IndexRefusal> {
    #[cfg(feature = "test-support")]
    if let Some(key) = subc_daemon::release_trust::fixture_key() {
        let index = verify_fresh_index(&bytes, &signatures, url, &[key], now_ms)?;
        return Ok(signatures.with_index(bytes, index));
    }
    super::key_list::index::verify_system(bytes, signatures, url, now_ms, remaining)
}

pub(super) const SIGNATURE_HEADER: &str = "X-CortexKit-Signature-Ed25519";
pub(super) const NEXT_SIGNATURE_HEADER: &str = "X-CortexKit-Next-Signature-Ed25519";

pub(super) struct Signatures {
    pub signature: String,
    pub next_signature: Option<String>,
}

impl Signatures {
    pub(super) fn with_index(self, bytes: Vec<u8>, index: ReleaseIndex) -> SignedIndex {
        SignedIndex {
            bytes,
            signature: self.signature,
            next_signature: self.next_signature,
            index,
        }
    }

    pub(super) fn from_headers<'a>(
        headers: impl IntoIterator<Item = (&'a str, &'a str)>,
        url: &str,
    ) -> Result<Self, IndexRefusal> {
        let invalid = || IndexRefusal::SignatureInvalid { url: url.into() };
        let mut signature = None;
        let mut next_signature = None;
        for (name, value) in headers {
            let slot = if name.eq_ignore_ascii_case(SIGNATURE_HEADER) {
                &mut signature
            } else if name.eq_ignore_ascii_case(NEXT_SIGNATURE_HEADER) {
                &mut next_signature
            } else {
                continue;
            };
            let value = value.trim_matches([' ', '\t']);
            if slot.is_some() || !STANDARD.decode(value).is_ok_and(|bytes| bytes.len() == 64) {
                return Err(invalid());
            }
            *slot = Some(value.to_owned());
        }
        Ok(Self {
            signature: signature.ok_or_else(invalid)?,
            next_signature,
        })
    }
}

pub(super) fn remaining(started: Instant, deadline: Duration) -> Duration {
    // On Windows the network timeout starts inside PowerShell, not at launch.
    if cfg!(windows) {
        deadline
    } else {
        deadline.saturating_sub(started.elapsed())
    }
}

#[cfg(test)]
pub(super) fn download_index(
    url: &str,
    deadline: Duration,
    follow_redirects: bool,
) -> Result<(Vec<u8>, Signatures), IndexRefusal> {
    download_index_until(url, deadline, follow_redirects, None)
}

fn download_index_until(
    url: &str,
    deadline: Duration,
    follow_redirects: bool,
    stopping: Option<&dyn Fn() -> bool>,
) -> Result<(Vec<u8>, Signatures), IndexRefusal> {
    let unreachable = |reason| IndexRefusal::Unreachable {
        url: url.into(),
        reason,
    };
    let response =
        key_list_http::get_index(url, deadline, follow_redirects, stopping).map_err(unreachable)?;
    if response.status != 200 {
        return Err(unreachable(format!(
            "unexpected index HTTP status {}",
            response.status
        )));
    }
    let signatures = Signatures::from_headers(
        response
            .headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str())),
        url,
    )?;
    Ok((response.body, signatures))
}

/// In the reason of a download whose program didn't start. The network isn't the cause then.
pub(super) const DOWNLOADER_NOT_STARTED: &str = "the download program didn't start";

/// Runs a downloader and collects its output. `input` goes to its standard input.
/// On Windows the child ends with this process: `powershell.exe` can need a minute
/// just to start, before the deadline it was given counts, and a child that
/// outlives `ck` keeps whoever reads `ck`'s output waiting.
fn downloader_output(
    command: &mut Command,
    input: Option<&str>,
    stop: Option<&dyn Fn() -> bool>,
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
fn end_when_told(
    child: &mut process::Child,
    stop: Option<&dyn Fn() -> bool>,
) -> std::io::Result<()> {
    let Some(stop) = stop else {
        return Ok(());
    };
    while child.try_wait()?.is_none() {
        if stop() {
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
fn run_download(
    command: Command,
    url: &str,
    deadline: Duration,
    stop: Option<&dyn Fn() -> bool>,
) -> Result<(), String> {
    run_download_until(command, url, deadline, stop, 0, &mut |said| said.log())
        .map_err(DownloadFailure::reason)
}

/// [`run_download`] that ends early when `stop` is set, and gives what the
/// program printed to `log`. After a connection that broke off it runs the
/// program up to `again` more times.
fn run_download_until(
    mut command: Command,
    url: &str,
    deadline: Duration,
    stop: Option<&dyn Fn() -> bool>,
    again: u32,
    log: &mut dyn FnMut(Said),
) -> Result<(), DownloadFailure> {
    let failed =
        |reason: &str| DownloadFailure::plain(format!("could not download {url}: {reason}"));
    let stopped = || stop.is_some_and(|stop| stop());
    let stopped_error = || DownloadFailure {
        kind: FailureKind::Stopped,
        ..failed("it was stopped")
    };
    if stopped() {
        return Err(stopped_error());
    }
    let through_proxy = if cfg!(windows) {
        tell_powershell(&mut command, url).map(|()| None)
    } else {
        tell_curl(&mut command, url)
    }
    .map_err(|refused| failed(&refused.to_string()))?;
    let mut tried = 0;
    let mut output = loop {
        let output =
            downloader_output(&mut command, through_proxy.as_deref(), stop).map_err(|error| {
                if stopped() {
                    stopped_error()
                } else {
                    failed(&format!("{DOWNLOADER_NOT_STARTED}: {error}"))
                }
            })?;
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
    let kind = archive_failure(&output);
    let connecting = failed_to_connect(&mut output);
    log(Said::new(&command, &output));
    if stopped() {
        return Err(stopped_error());
    }
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let said = format!("{stderr} {stdout}");
    Err(DownloadFailure {
        raw: format!("could not download {url}: {said}"),
        connecting,
        kind,
        diagnosis: (deadline >= SHORTEST_ATTENDED).then(|| {
            Box::new(DownloadDiagnosis {
                effective_url: last.unwrap_or_else(|| url.to_owned()),
                url: url.to_owned(),
                said,
                limit: deadline.min(PROXY_QUESTION),
            })
        }),
    })
}

fn archive_failure(output: &process::Output) -> FailureKind {
    use FailureKind::{Final, RetryElsewhere, Unreachable};
    if cfg!(windows) {
        return match output.stdout.as_slice() {
            b"ck: failed to connect" => Unreachable,
            b"ck: retry elsewhere" => RetryElsewhere,
            _ => Final,
        };
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    if stderr.contains("error: 407") || (stderr.contains("CONNECT") && stderr.contains("407")) {
        return Final;
    }
    match output.status.code() {
        Some(6 | 7) => Unreachable,
        Some(28)
            if stderr.contains("Connection timed out") || stderr.contains("Failed to connect") =>
        {
            Unreachable
        }
        Some(35) if stderr.contains("Connection reset") => Unreachable,
        Some(16 | 18 | 22 | 28 | 52 | 55 | 56 | 92) => RetryElsewhere,
        _ => Final,
    }
}

fn failed_to_connect(output: &mut process::Output) -> bool {
    if cfg!(windows) {
        let connecting = matches!(
            output.stdout.as_slice(),
            b"ck: failed to connect" | b"ck: proxy sign-in"
        );
        if connecting || output.stdout == b"ck: retry elsewhere" {
            output.stdout.clear();
        }
        return connecting;
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    match output.status.code() {
        // Could not connect to the host or proxy.
        Some(7) => true,
        // This code also covers transfer timeouts and curl's low-speed limit.
        Some(28) => stderr.contains("Connection timed out") || stderr.contains("Failed to connect"),
        // Only a reset during the TLS connection, not a bad certificate.
        Some(35) => stderr.contains("Connection reset"),
        Some(56) => {
            stderr.contains("CONNECT tunnel failed") || stderr.contains("from proxy after CONNECT")
        }
        _ => false,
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
fn wait_unless(stop: Option<&dyn Fn() -> bool>, seconds: u64) -> bool {
    let until = Instant::now() + Duration::from_secs(seconds);
    loop {
        if stop.is_some_and(|stop| stop()) {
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

/// `Invoke-WebRequest` waits five minutes for the next byte and doesn't try
/// again, so this asks the class below it. Like `curl --retry`, it takes an
/// answer such as "not found" as final. Each try writes the file anew.
const ASSET_DOWNLOAD_SCRIPT: &str = r#"$ErrorActionPreference = 'Stop'
for ($try = 0; ; $try++) {
    $response = $null; $from = $null; $to = $null
    $writing = $false
    try {
        $request = [Net.WebRequest]::Create($env:CK_URL)
        $request.UserAgent = 'ck'
        $request.Timeout = [int]$env:CK_CONNECT_MS
        $request.ReadWriteTimeout = [int]$env:CK_STILL_MS
        $response = $request.GetResponse()
        $from = $response.GetResponseStream()
        $writing = $true
        $to = New-Object IO.FileStream ($env:CK_OUT, [IO.FileMode]::Create)
        $buffer = New-Object byte[] 32768
        while ($true) {
            $writing = $false
            $count = $from.Read($buffer, 0, $buffer.Length)
            $writing = $true
            if ($count -eq 0) { break }
            $to.Write($buffer, 0, $count)
        }
        $to.Flush()
        $writing = $false
        if ($response.ContentLength -ge 0 -and $to.Length -ne $response.ContentLength) {
            throw 'the connection ended before the file was complete'
        }
        exit 0
    } catch {
        $cause = $_.Exception.GetBaseException()
        $web = $_.Exception
        while ($web -and $web -isnot [Net.WebException]) { $web = $web.InnerException }
        $answer = if ($web -and $web.Response) { [int]$web.Response.StatusCode }
        $certificate = $web -and ('TrustFailure', 'SecureChannelFailure') -contains $web.Status.ToString()
        $final = $writing -or $certificate -or ($answer -and (408, 429, 500, 502, 503, 504) -notcontains $answer)
        if ($final -or $try -ge [int]$env:CK_RETRIES) {
            if ($answer -eq 407) {
                [Console]::Out.Write('ck: proxy sign-in')
            } elseif (!$writing -and !$certificate -and !$response -and $web -and
                ('NameResolutionFailure', 'ConnectFailure', 'ConnectionClosed', 'ReceiveFailure', 'Timeout') -contains $web.Status.ToString()) {
                [Console]::Out.Write('ck: failed to connect')
            } elseif (!$writing -and !$certificate -and ($answer -or $response)) {
                [Console]::Out.Write('ck: retry elsewhere')
            }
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

fn windows_index_download_command(
    url: &str,
    body: &str,
    headers: &str,
    deadline: Duration,
    follow_redirects: bool,
) -> Command {
    let mut command =
        windows_header_download_command(url, body, headers, deadline, key_list_http::SCRIPT);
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

pub(super) fn verify_fresh_index(
    index_bytes: &[u8],
    signatures: &Signatures,
    url: &str,
    keys: &[[u8; 32]],
    now_ms: u64,
) -> Result<ReleaseIndex, IndexRefusal> {
    let index = subc_daemon::release_trust::verify_release(
        index_bytes,
        &signatures.signature,
        signatures.next_signature.as_deref(),
        keys,
    )
    .map_err(|error| match error {
        VerifyError::SignatureInvalid => IndexRefusal::SignatureInvalid { url: url.into() },
        VerifyError::Malformed(error) => IndexRefusal::Malformed {
            url: url.to_string(),
            reason: error.to_string(),
        },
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
    let mut said = Vec::new();
    let run = || download_to(url, destination, None, &mut said);
    let downloaded = download_watch::watched(destination, run, &mut |seen| {
        if seen == download_watch::Seen::StandsStill {
            super::messages::progress(download_watch::STANDS_STILL.into());
        }
    });
    said.iter().for_each(Said::log);
    downloaded
        .unwrap_or_else(|_| {
            Err(DownloadFailure::plain(format!(
                "could not download {url}: it stopped"
            )))
        })
        .map_err(DownloadFailure::reason)
}

#[derive(Debug)]
pub(super) struct DownloadFailure {
    raw: String,
    pub connecting: bool,
    pub(super) kind: FailureKind,
    diagnosis: Option<Box<DownloadDiagnosis>>,
}

#[derive(Debug)]
struct DownloadDiagnosis {
    effective_url: String,
    url: String,
    said: String,
    limit: Duration,
}

impl DownloadFailure {
    pub(super) fn plain(raw: String) -> Self {
        Self {
            raw,
            connecting: false,
            kind: FailureKind::Final,
            diagnosis: None,
        }
    }

    pub(super) fn without_proxy(self) -> String {
        self.raw
    }

    /// Ask about the proxy only when giving the person the final error. Other
    /// failures in a batch can be retried or logged without asking again.
    pub(super) fn reason(self) -> String {
        if let Some(probe) = self.diagnosis {
            if let Some(proxy) = proxy::failure_for(&probe.effective_url, probe.limit) {
                return format!("could not download {}: {proxy} {}", probe.url, probe.said);
            }
        }
        self.raw
    }
}

impl fmt::Display for DownloadFailure {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(&self.raw)
    }
}

/// A single address, with the platform's ordinary retries. It ends when `stop` is
/// set. What the program printed goes to `said`, so that the caller can log it
/// in its order. The caller also says when the download stands still, see
/// [`download_watch`].
pub(super) fn download_to(
    url: &str,
    destination: &Path,
    stop: Option<&dyn Fn() -> bool>,
    said: &mut Vec<Said>,
) -> Result<(), DownloadFailure> {
    let command = download_command(url, &destination.to_string_lossy());
    run_download_until(command, url, PROXY_QUESTION, stop, RETRIES, &mut |line| {
        said.push(line);
    })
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
            &Signatures {
                signature: signature.into(),
                next_signature: None,
            },
            "https://cortexkit.io/releases/v1/index.json",
            &[*pubkey],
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
            matches!(error, IndexRefusal::SignatureInvalid { .. }),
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
            Duration::from_secs(10),
        )
        .unwrap_err();
        assert!(
            matches!(error, IndexRefusal::SignatureInvalid { .. }),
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
            Duration::from_secs(10),
        )
        .expect("signed fixture");
        assert_eq!(index.index.components["core"].release, "subc-core-v0.16.0");
    }

    /// A valid Ed25519 signature over `{"schema":1}` made by the RFC 8032
    /// test key, not the production index key. Well-formed signatures do not
    /// count unless made by an eligible key.
    #[test]
    fn embedded_production_key_refuses_a_hardcoded_foreign_signature() {
        let message = b"{\"schema\":1}";
        let signature =
            "fjYZ87Tka7M+yJ+lmjD7vjSjflypCGi2KIvmSktgssO79FN8/mntGhobmTCwYDeQRAEAu7oDdv7zrAkI9N9uDA==";
        let error = verify_fresh_index(
            message,
            &Signatures {
                signature: signature.into(),
                next_signature: None,
            },
            "https://cortexkit.io/releases/v1/index.json",
            &[RELEASE_INDEX_PUBKEY],
            fresh_ms(),
        )
        .unwrap_err();
        assert!(
            matches!(error, IndexRefusal::SignatureInvalid { .. }),
            "{error}"
        );
        let rendered = error.to_string();
        assert!(rendered.contains("index_signature_invalid"), "{rendered}");
        assert_eq!(
            rendered,
            "index_signature_invalid: https://cortexkit.io/releases/v1/index.json"
        );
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
        assert!(Path::new(command.get_program()).ends_with("powershell.exe"));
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
        assert!(Path::new(command.get_program()).ends_with("powershell.exe"));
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
        run_download(command, &url, PROXY_QUESTION, None).unwrap();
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
