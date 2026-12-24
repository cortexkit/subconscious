//! Owner-local control operations for the trusted-build list.

use super::*;
#[cfg(target_os = "macos")]
use crate::operator_apps::dev_builds::{self, IDENTIFIER};
use crate::operator_confirm::DeclineKey;
use crate::privileged_prompt::{home_folders, path_from_home, Question};
use subc_control::{
    AppTrustReply, AppTrustRequest, AppTrustedReply, AppTrustedRequest, AppUntrustReply,
};
#[cfg(target_os = "macos")]
use subc_control::{AppUntrustRequest, TrustedAppBuild};
#[cfg(target_os = "macos")]
use subc_os::local_peer::{check_dev_app_bundle, AppBundleError};

/// How long the trust prompt waits to learn which program asks.
#[cfg(target_os = "macos")]
const REQUESTER_WAIT: std::time::Duration = std::time::Duration::from_secs(3);
const DENIED: &str = "Only an owner-local connection can manage trusted app builds.";

#[derive(Debug)]
struct Refusal {
    code: &'static str,
    message: String,
    detail: Option<serde_json::Value>,
}

impl Refusal {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            detail: None,
        }
    }

    #[cfg(target_os = "macos")]
    fn with_detail(mut self, detail: serde_json::Value) -> Self {
        self.detail = Some(detail);
        self
    }

    fn store(message: &'static str) -> Self {
        Self::new("app_trust_store_unavailable", message)
    }
}

impl ControlHandler {
    #[cfg(target_os = "macos")]
    pub(super) async fn handle_app_trust_ops(
        &self,
        ctx: &RouteCtx,
        frame: Frame,
        op: &str,
    ) -> Result<Vec<Frame>, RouterError> {
        if !self.app_trust_owner(ctx.connection_id) {
            return Ok(vec![control_error_frame(
                &frame,
                "caller_not_authorized",
                DENIED,
            )?]);
        }
        if !self.operator_app_policy.macos_enabled {
            return Ok(vec![control_error_frame(
                &frame,
                "app_trust_disabled",
                "Operator apps are disabled on this service.",
            )?]);
        }
        let store = self.operator_app_policy.trusted_builds.clone();
        let reply = match op {
            ops::APP_TRUST => {
                match decode::<AppTrustRequest>(&frame, op).and_then(checked_trust_request) {
                    Ok(request) => return self.handle_app_trust(ctx, frame, request).await,
                    Err(error) => refusal(&frame, error),
                }
            }
            ops::APP_TRUSTED => match decode::<AppTrustedRequest>(&frame, op) {
                Ok(_) => reply(
                    &frame,
                    ops::APP_TRUSTED,
                    keychain_work(move || {
                        store
                            .list()
                            .map(AppTrustedReply::new)
                            .map_err(Refusal::store)
                    })
                    .await,
                ),
                Err(error) => refusal(&frame, error),
            },
            ops::APP_UNTRUST => match decode::<AppUntrustRequest>(&frame, op).and_then(|request| {
                dev_builds::checked_hash(&request.cdhash).ok_or_else(|| {
                    Refusal::new(
                        "invalid_control_body",
                        "cdhash must contain exactly 40 hexadecimal characters.",
                    )
                })
            }) {
                Ok(cdhash) => {
                    let handler = self.clone();
                    reply(
                        &frame,
                        ops::APP_UNTRUST,
                        keychain_work(move || {
                            let removed = store.remove(&cdhash).map_err(Refusal::store)?;
                            if removed {
                                handler.close_revoked_app_connections(&cdhash);
                            }
                            Ok(AppUntrustReply::new(removed))
                        })
                        .await,
                    )
                }
                Err(error) => refusal(&frame, error),
            },
            _ => unreachable!("the caller only dispatches trusted-build operations"),
        }?;
        Ok(vec![reply])
    }

    fn app_trust_owner(&self, connection: ConnectionId) -> bool {
        let local = self
            .local_connections
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains(&connection);
        local && self.config_owner_connection(connection)
    }

    #[cfg(target_os = "macos")]
    async fn handle_app_trust(
        &self,
        ctx: &RouteCtx,
        frame: Frame,
        request: AppTrustRequest,
    ) -> Result<Vec<Frame>, RouterError> {
        let store = self.operator_app_policy.trusted_builds.clone();
        let Ok(_approval) = store.approval.try_lock() else {
            return Ok(vec![control_error_frame(
                &frame,
                "app_trust_busy",
                "Another build is being reviewed; try again after that approval ends.",
            )?]);
        };
        let read_store = store.clone();
        let requested_path = request.path.clone();
        let checked = scan_bundle(&store, move || {
            let code = check_dev_app_bundle(std::path::Path::new(&request.path), IDENTIFIER)
                .map_err(|error| {
                    let message = if error == AppBundleError::WrongIdentifier {
                        format!("The signing identifier must be {IDENTIFIER}.")
                    } else {
                        error.message()
                    };
                    Refusal::new("app_build_ineligible", message)
                })?;
            let version = dev_builds::version(&code)
                .map_err(|message| Refusal::new("app_build_ineligible", message))?;
            let cdhash = dev_builds::format_hash(code.cdhash);
            if let Some(expected) = &request.expected_cdhash {
                if expected != &cdhash {
                    return Err(Refusal::new(
                        "build_changed",
                        "The app at this path is not the build you asked to trust. Check the build and try again.",
                    )
                    .with_detail(serde_json::json!({"cdhash": cdhash})));
                }
            }
            let entries = read_store.list().map_err(Refusal::store)?;
            if let Some(entry) = entries.iter().find(|entry| entry.cdhash == cdhash) {
                return Ok((entry.clone(), true));
            }
            dev_builds::check_capacity(&entries).map_err(Refusal::store)?;
            // Validate the candidate here, but commit the cdhash, never the
            // path. Swapping the bundle during the prompt grants nothing to
            // the replacement.
            let entry = TrustedAppBuild::new(
                IDENTIFIER.into(),
                cdhash,
                version.into(),
                dev_builds::build_time(&code).map(str::to_owned),
                0,
            );
            Ok((entry, false))
        })
        .await;
        let (entry, known) = match checked {
            Ok(value) => value,
            Err(error) => return Ok(vec![refusal(&frame, error)?]),
        };
        if known {
            return Ok(vec![reply(
                &frame,
                ops::APP_TRUST,
                Ok(AppTrustReply::new(entry)),
            )?]);
        }
        let capture = self
            .captured_peers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&ctx.connection_id)
            .cloned();
        let lane = crate::peer_identity_lane::PeerIdentityLane::native();
        #[cfg(test)]
        let lane = self
            .operator_app_policy
            .test_lane
            .as_deref()
            .unwrap_or(lane);
        let caller = CallerIdentity::from_lookup_result(match capture {
            // A person reads the answer in the prompt, so wait for a busy check
            // instead of showing "Unknown local program".
            Some(capture) => lane
                .run_with_admission(
                    std::time::Instant::now() + REQUESTER_WAIT,
                    crate::operator_apps::Admission::Wait,
                    move || capture.local_caller(),
                )
                .await
                .ok()
                .flatten(),
            None => None,
        });
        let prompt = Question::new(self.question_details(), |details| {
            trust_prompt(
                &entry,
                std::path::Path::new(&requested_path),
                &caller,
                home_folders(),
                details,
            )
        });
        let key = DeclineKey::for_caller(&caller, ctx.connection_id);
        let outcome = self
            .forwarding
            .operator_confirms()
            .approve_app_trust(ctx, &frame, prompt, caller.description(), key)
            .await;
        if outcome.code != "confirmed" {
            return Ok(vec![outcome.frame(&frame)]);
        }
        if !self.app_trust_owner(ctx.connection_id) {
            return Ok(vec![control_error_frame(
                &frame,
                "caller_not_authorized",
                DENIED,
            )?]);
        }
        let commit_store = store.clone();
        let result = keychain_work(move || {
            commit_store
                .add(entry)
                .map(AppTrustReply::new)
                .map_err(Refusal::store)
        })
        .await;
        Ok(vec![reply(&frame, ops::APP_TRUST, result)?])
    }
}

#[cfg(target_os = "macos")]
fn trust_prompt(
    entry: &TrustedAppBuild,
    bundle: &std::path::Path,
    caller: &CallerIdentity,
    homes: &[std::path::PathBuf],
    details: bool,
) -> String {
    let requester = prompt_requester(caller, homes);
    let hash = if details {
        format!("\nCode hash: {}", &entry.cdhash[..16])
    } else {
        String::new()
    };
    format!("Trust an Alfonso Desktop development build.\nApp: {}\nRequested by: {requester}\nVersion: {}\nBuild time: {}{hash}\nOnly approve a build you just built or installed",
        prompt_path(bundle, homes), entry.version, entry.build_time.as_deref().unwrap_or("unknown"))
}

fn prompt_requester(caller: &CallerIdentity, homes: &[std::path::PathBuf]) -> String {
    caller.executable().map_or_else(
        || "Unknown local program".into(),
        |path| {
            let name = path
                .file_name()
                .map(|name| prompt_text(&name.to_string_lossy()))
                .unwrap_or_else(|| "Unknown executable".into());
            format!("{name} ({})", prompt_path(path, homes))
        },
    )
}

fn prompt_path(path: &std::path::Path, homes: &[std::path::PathBuf]) -> String {
    prompt_text(&path_from_home(path, homes).to_string_lossy())
}

fn prompt_text(text: &str) -> String {
    // Render line breaks and invisible formatting as escapes rather than
    // allowing a path component to impersonate the fields below it.
    // Quotes can't do that, nor can the separators of a Windows path, so both
    // stay as the person knows them.
    let printable: String = text
        .chars()
        .map(|c| match c {
            '\'' | '"' => c.to_string(),
            '\\' if cfg!(windows) => c.to_string(),
            _ => c.escape_debug().to_string(),
        })
        .collect();
    let len = printable.chars().count();
    if len <= 160 {
        return printable;
    }
    let start: String = printable.chars().take(36).collect();
    let end: String = printable.chars().skip(len - 120).collect();
    format!("{start}…{end}")
}

fn decode<T: serde::de::DeserializeOwned>(frame: &Frame, op: &str) -> Result<T, Refusal> {
    serde_json::from_slice(&frame.body)
        .map_err(|_| Refusal::new("invalid_control_body", format!("malformed {op} body")))
}

#[cfg(target_os = "macos")]
fn checked_trust_request(mut request: AppTrustRequest) -> Result<AppTrustRequest, Refusal> {
    request.expected_cdhash = request
        .expected_cdhash
        .as_deref()
        .map(|text| {
            dev_builds::checked_hash(text).ok_or_else(|| {
                Refusal::new(
                    "invalid_control_body",
                    "cdhash must contain exactly 40 hexadecimal characters.",
                )
            })
        })
        .transpose()?;
    Ok(request)
}

fn reply<T: serde::Serialize>(
    frame: &Frame,
    op: &'static str,
    result: Result<T, Refusal>,
) -> Result<Frame, RouterError> {
    match result {
        Ok(body) => control_response_body_frame(frame, &body, op),
        Err(error) => refusal(frame, error),
    }
}

fn refusal(frame: &Frame, error: Refusal) -> Result<Frame, RouterError> {
    control_error_body_frame(
        frame,
        ErrorBody {
            code: error.code.into(),
            message: error.message,
            detail: error.detail,
        },
    )
}

#[cfg(target_os = "macos")]
fn scan_slots(store: &dev_builds::TrustedBuilds) -> &Arc<tokio::sync::Semaphore> {
    store
        .scan_slots
        .get_or_init(|| Arc::new(tokio::sync::Semaphore::new(4)))
}

#[cfg(target_os = "macos")]
async fn scan_bundle<T: Send + 'static>(
    store: &dev_builds::TrustedBuilds,
    work: impl FnOnce() -> Result<T, Refusal> + Send + 'static,
) -> Result<T, Refusal> {
    // Bundle scans are blocking. Bound them separately from peer recognition
    // so concurrent trust requests cannot occupy the accept-time workers.
    let permit = scan_slots(store).clone().try_acquire_owned().map_err(|_| {
        Refusal::new(
            "app_trust_busy",
            "Too many trusted-build operations are running; try again.",
        )
    })?;
    keychain_work(move || {
        let _permit = permit;
        work()
    })
    .await
}

async fn keychain_work<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, Refusal> + Send + 'static,
) -> Result<T, Refusal> {
    tokio::task::spawn_blocking(work).await.map_err(|_| {
        Refusal::new(
            "app_trust_store_unavailable",
            "The trusted-build operation could not finish.",
        )
    })?
}

#[cfg(all(test, target_os = "macos"))]
#[path = "trust_ops/tests.rs"]
mod tests;

#[cfg(any(windows, target_os = "linux"))]
#[path = "trust_ops/checksum.rs"]
mod checksum;
