use std::{fs, io::Read, path::Path, time::Duration};

use super::super::{file_modes, temporary_path, IndexWorkspace};

pub(in crate::setup) fn get_notes(
    url: &str,
    deadline: Duration,
    limit: usize,
    stop: &dyn Fn() -> bool,
) -> Option<Vec<u8>> {
    if !(url.starts_with("https://") || url.starts_with("http://")) || stop() {
        return None;
    }
    let workspace = temporary_path("release-notes");
    file_modes::create_private_directory(&workspace).ok()?;
    let _workspace = IndexWorkspace(workspace.clone());
    let body = fetch(url, deadline, limit, stop, &workspace)?;
    (!stop()).then_some(body)
}

#[cfg(not(windows))]
fn fetch(
    url: &str,
    deadline: Duration,
    limit: usize,
    stop: &dyn Fn() -> bool,
    workspace: &Path,
) -> Option<Vec<u8>> {
    use std::{io::Write, process::Stdio};

    use super::{
        super::{tell_curl, unix_index_download_command},
        final_response,
    };

    let header_path = workspace.join("headers");
    #[cfg(unix)]
    file_modes::create_new_file(&header_path, 0o600).ok()?;
    let mut command =
        unix_index_download_command(url, "-", &header_path.to_string_lossy(), deadline, true);
    let proxy = tell_curl(&mut command, url).ok()?;
    // Nothing needs the effective URL for diagnostics. Keep stdout for the body.
    command.args([
        "--globoff",
        "--write-out",
        "",
        "--max-filesize",
        &limit.to_string(),
    ]);
    if stop() {
        return None;
    }
    let mut child = command
        .stdin(if proxy.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    if let Some(proxy) = proxy {
        let _ = child
            .stdin
            .take()
            .expect("proxy settings use piped stdin")
            .write_all(proxy.as_bytes());
    }
    // Older curl releases only enforce --max-filesize if the length is known.
    let mut bytes = Vec::new();
    let read = child
        .stdout
        .take()
        .expect("response uses piped stdout")
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes);
    if read.is_err() || bytes.len() > limit {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    }
    let status = child.wait().ok()?;
    let headers = fs::read(header_path).ok()?;
    if !status.success()
        || final_response(&String::from_utf8_lossy(&headers))
            .ok()?
            .status
            != 200
    {
        return None;
    }
    Some(bytes)
}

// Invoke-WebRequest buffers the response. Stream small optional files instead,
// with the same system proxy and TLS policy as the release list.
#[cfg(windows)]
const LIMITED_SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
$request = [Net.HttpWebRequest][Net.WebRequest]::Create($env:CK_URL)
$request.Timeout = [int]$env:CK_TIMEOUT_SECS * 1000
$request.ReadWriteTimeout = $request.Timeout
$response = $null; $inputFile = $null; $outputFile = $null
try {
    $response = $request.GetResponse()
    $limit = [int]$env:CK_BODY_LIMIT
    if ([int]$response.StatusCode -ne 200 -or $response.ContentLength -gt $limit) { throw 'Unexpected response' }
    $inputFile = $response.GetResponseStream()
    $outputFile = [IO.File]::Create($env:CK_BODY)
    $buffer = New-Object byte[] 4096
    while ($true) {
        $read = $inputFile.Read($buffer, 0, [Math]::Min($buffer.Length, $limit + 1))
        if ($read -eq 0) { break }
        if ($read -gt $limit) { throw 'Response body is too large' }
        $outputFile.Write($buffer, 0, $read)
        $limit -= $read
    }
} finally {
    foreach ($open in $outputFile, $inputFile, $response) { if ($open) { $open.Dispose() } }
}
"#;

#[cfg(windows)]
fn fetch(
    url: &str,
    deadline: Duration,
    limit: usize,
    stop: &dyn Fn() -> bool,
    workspace: &Path,
) -> Option<Vec<u8>> {
    use super::super::{run_download_until, windows_header_download_command};

    let body = workspace.join("body");
    let mut command =
        windows_header_download_command(url, &body.to_string_lossy(), "", deadline, LIMITED_SCRIPT);
    command.env("CK_BODY_LIMIT", limit.to_string());
    // The global notes deadline includes PowerShell startup, not just its request.
    run_download_until(command, url, deadline, Some(stop), 0, &mut |_| {}).ok()?;
    let mut bytes = Vec::new();
    fs::File::open(body)
        .ok()?
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() <= limit).then_some(bytes)
}

#[cfg(all(test, unix))]
#[test]
fn upgrade_check_notes_transport_caps_chunked_responses() {
    use std::{io::Write, net::TcpListener, thread, time::Instant};

    const LIMIT: usize = cortexkit_release_index::changelog::MAX_BYTES;
    for (bytes, accepted) in [(LIMIT, true), (33 * 1024, false)] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let budget = Duration::from_secs(3);
        let stop = Instant::now() + budget;
        let serve = thread::spawn(move || {
            let mut socket = loop {
                match listener.accept() {
                    Ok((socket, _)) => break socket,
                    Err(error)
                        if error.kind() == std::io::ErrorKind::WouldBlock
                            && Instant::now() < stop =>
                    {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("the local notes request did not arrive: {error}"),
                }
            };
            socket.set_read_timeout(Some(budget)).unwrap();
            socket.set_write_timeout(Some(budget)).unwrap();
            assert_ne!(socket.read(&mut [0; 1024]).unwrap(), 0);
            let _ = write!(socket, "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{bytes:x}\r\n{}\r\n0\r\n\r\n", "a".repeat(bytes));
        });
        let response = get_notes(
            &format!("http://{address}/CHANGELOG.md"),
            budget,
            LIMIT,
            &|| Instant::now() >= stop,
        );
        serve.join().unwrap();
        assert_eq!(response.map(|body| body.len()), accepted.then_some(bytes));
    }
}
