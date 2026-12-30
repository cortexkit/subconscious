use std::{fs, io::Read, time::Duration};

use super::{
    file_modes, run_download, temporary_path, unix_index_download_command,
    windows_index_download_command, IndexWorkspace,
};

mod notes;
pub(in super::super) use notes::get_notes;

// Windows PowerShell throws for 304. Use the exception's response headers
// in that case, and dump separate header values rather than joining them.
pub(super) const SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
$headers = @{}
if ($env:CK_IF_NONE_MATCH) { $headers['If-None-Match'] = $env:CK_IF_NONE_MATCH }
try {
    $options = @{}
    if ($env:CK_INDEX_SINGLE_REQUEST -eq '1') { $options.MaximumRedirection = 0 }
    $r = Invoke-WebRequest @options -Uri $env:CK_URL -Headers $headers -OutFile $env:CK_BODY -PassThru -UseBasicParsing -TimeoutSec ([int]$env:CK_TIMEOUT_SECS)
    $response = $r.BaseResponse
} catch {
    $response = $_.Exception.Response
    if (!$response -or ([int]$response.StatusCode -ne 304)) { throw }
}
$lines = @("HTTP/1.1 $([int]$response.StatusCode)")
foreach ($name in $response.Headers.Keys) {
    foreach ($value in $response.Headers.GetValues($name)) { $lines += "${name}: $value" }
}
Set-Content -LiteralPath $env:CK_HEADERS -Value ($lines -join "`n")
"#;

pub(in super::super) struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

pub(in super::super) fn get(
    url: &str,
    deadline: Duration,
    etag: Option<&str>,
    body_limit: Option<usize>,
) -> Result<Response, String> {
    request(url, deadline, etag, body_limit, false, None)
}

pub(super) fn get_index(
    url: &str,
    deadline: Duration,
    follow_redirects: bool,
    stop: Option<&dyn Fn() -> bool>,
) -> Result<Response, String> {
    request(url, deadline, None, None, follow_redirects, stop)
}

fn request(
    url: &str,
    deadline: Duration,
    etag: Option<&str>,
    body_limit: Option<usize>,
    follow_redirects: bool,
    stop: Option<&dyn Fn() -> bool>,
) -> Result<Response, String> {
    let workspace = temporary_path("signed-response");
    file_modes::create_private_directory(&workspace)?;
    let _workspace = IndexWorkspace(workspace.clone());
    let body_path = workspace.join("body");
    let header_path = workspace.join("headers");
    #[cfg(unix)]
    for path in [&body_path, &header_path] {
        file_modes::create_new_file(path, 0o600)?;
    }
    let body = body_path.to_string_lossy();
    let headers = header_path.to_string_lossy();
    let command = if cfg!(windows) {
        let mut command =
            windows_index_download_command(url, &body, &headers, deadline, follow_redirects);
        command.env("CK_IF_NONE_MATCH", etag.unwrap_or_default());
        command
    } else {
        let mut command =
            unix_index_download_command(url, &body, &headers, deadline, follow_redirects);
        if let Some(etag) = etag {
            command.args(["--header", &format!("If-None-Match: {etag}")]);
        }
        if let Some(limit) = body_limit {
            command.args(["--max-filesize", &limit.to_string()]);
        }
        command
    };
    run_download(command, url, deadline, stop)?;
    let header_bytes = fs::read(header_path).map_err(|error| error.to_string())?;
    let mut response = final_response(&String::from_utf8_lossy(&header_bytes))?;
    if response.status == 200 {
        let file = fs::File::open(body_path).map_err(|error| error.to_string())?;
        let limit = body_limit.map_or(u64::MAX, |limit| limit as u64 + 1);
        file.take(limit)
            .read_to_end(&mut response.body)
            .map_err(|error| error.to_string())?;
        if body_limit.is_some_and(|limit| response.body.len() > limit) {
            return Err("response body is too large".into());
        }
    }
    Ok(response)
}

fn final_response(dump: &str) -> Result<Response, String> {
    let mut status = None;
    let mut headers = Vec::new();
    let mut in_headers = false;
    for line in dump.lines() {
        if line.starts_with("HTTP/") {
            status = line
                .split_ascii_whitespace()
                .nth(1)
                .and_then(|code| code.parse().ok());
            headers.clear();
            in_headers = true;
        } else if line.is_empty() {
            in_headers = false;
        } else if in_headers {
            let (name, value) = line.split_once(':').ok_or("invalid HTTP header")?;
            // Obsolete folded lines are not accepted as their own headers.
            if name.trim() != name {
                return Err("invalid HTTP header name".into());
            }
            headers.push((name.to_owned(), value.trim_matches([' ', '\t']).to_owned()));
        }
    }
    Ok(Response {
        status: status.ok_or("missing HTTP response status")?,
        headers,
        body: Vec::new(),
    })
}
