//! Operator prompt summaries naming the daemon operation, its target, and the
//! OS-resolved process that requested it, within the prompt's text budget.
//!
//! People can't check a program's checksum or a process number, so a question
//! leaves both out unless the live `question_details` setting asks for them.
//! The audit always gets them.

use crate::caller_identity::CallerIdentity;
use crate::prompt_words::{service_phrase, NativeWords};
use cortexkit_causes::{Phrase, Value};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use subc_protocol::operator_review::{OperatorReview, OperatorReviewEntry, OperatorReviewSection};

const SUMMARY_LIMIT: usize = 200;
/// The most that a question with a list of changes may hold. A terminal still
/// shows that at once.
const LIST_LIMIT: usize = 1500;
const TARGET_LIMIT: usize = 64;
pub(crate) const UNIDENTIFIED_PROGRAM: &str = "a program that CortexKit can't identify";
const ALFONSO: &str = "Alfonso";

/// One question to the person, in the words they read and in the words that the
/// audit keeps.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Question {
    pub(crate) shown: String,
    /// Always holds the checksum and the process number, if the question is
    /// about any.
    pub(crate) record: String,
    /// The requester label in a settings question that can also be shown on a device.
    pub(crate) asked_by: Option<String>,
    pub(crate) native: NativeWords,
}

impl Question {
    /// `text` words the question with (`true`) or without the technical details.
    pub(crate) fn new(details: bool, text: impl Fn(bool) -> String) -> Self {
        Self {
            shown: text(details),
            record: text(true),
            asked_by: None,
            native: NativeWords::default(),
        }
    }

    pub(crate) fn with_words(mut self, words: Option<Phrase>) -> Self {
        self.native.phrase = words;
        self
    }

    /// Add the requester facts used in the settings question without technical details.
    pub(crate) fn with_gate_words(
        mut self,
        words: Option<Phrase>,
        caller: &CallerIdentity,
        details: bool,
    ) -> Self {
        if !details {
            self.native.phrase =
                words.and_then(|phrase| with_requester(phrase, caller, self.asked_by.as_deref()));
        }
        self
    }
}

/// A text without technical details, or one that a module or an app supplied.
/// It is never changed.
impl From<String> for Question {
    fn from(text: String) -> Self {
        Self {
            record: text.clone(),
            shown: text,
            asked_by: None,
            native: NativeWords::default(),
        }
    }
}

impl From<&str> for Question {
    fn from(text: &str) -> Self {
        text.to_owned().into()
    }
}

/// Operation facts selected by the daemon's control dispatcher. There is no
/// free-form summary or caller description for a client to supply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrivilegedOperation<'a> {
    /// The caller names the new program by its SHA-256. The upgrade starts
    /// only a program with that checksum. The staged form shows its own text.
    UpgradeInPlace {
        executable_sha256: Option<&'a str>,
    },
    Restart {
        module_id: &'a str,
    },
    Swap {
        module_id: &'a str,
    },
    Reload {
        module_id: &'a str,
    },
    Rescan,
    SetEnabled {
        module_id: &'a str,
        enabled: bool,
    },
    ReleaseReserved {
        module_id: &'a str,
    },
}

impl<'a> PrivilegedOperation<'a> {
    pub(crate) fn named_target(self) -> Option<&'a str> {
        match self {
            Self::Restart { module_id }
            | Self::Swap { module_id }
            | Self::Reload { module_id }
            | Self::SetEnabled { module_id, .. }
            | Self::ReleaseReserved { module_id } => Some(module_id),
            Self::UpgradeInPlace { .. } | Self::Rescan => None,
        }
    }
    pub(crate) fn is_module_control(self) -> bool {
        match self {
            Self::Restart { .. }
            | Self::Swap { .. }
            | Self::Reload { .. }
            | Self::Rescan
            | Self::SetEnabled { .. } => true,
            Self::UpgradeInPlace { .. } | Self::ReleaseReserved { .. } => false,
        }
    }

    fn description(self) -> String {
        let description = self.description_with(None, true);
        match self {
            Self::UpgradeInPlace {
                executable_sha256: Some(digest),
            } => format!(
                "{description} to the program with SHA-256 {}",
                shown_digest(digest)
            ),
            _ => description,
        }
    }

    fn description_with(self, display_name: Option<&str>, details: bool) -> String {
        let (verb, target) = match self {
            Self::UpgradeInPlace { .. } if details => {
                return "Upgrade the CortexKit service in place".into()
            }
            Self::UpgradeInPlace { .. } => {
                return "Update the CortexKit service without a restart".into()
            }
            Self::Restart { module_id } => ("Restart module", module_id),
            Self::Swap { module_id } => ("Swap module", module_id),
            Self::Reload { module_id } => ("Reload module", module_id),
            Self::SetEnabled { module_id, enabled } => (
                if enabled {
                    "Start module"
                } else {
                    "Stop module"
                },
                module_id,
            ),
            Self::ReleaseReserved { module_id } => ("Release reserved module id", module_id),
            Self::Rescan => {
                // Approval covers the config read after approval, not a preview
                // whose contents might have changed while the prompt was open.
                return "Apply the service config file as it reads when approved (rescan)".into();
            }
        };
        format!(
            "{verb} {}",
            truncate_target(&sanitize(display_name.unwrap_or(target)))
        )
    }
}

/// How a review names a program that nothing more is known of. The review is also
/// shown on other devices, where "this computer" would be another one.
pub(crate) fn program_on(computer: &str) -> String {
    format!("a program on {}", sanitize(computer))
}

/// The whole review of a service question, for the desktop app and for paired
/// devices alike: all of them show the same bytes. `computer` is the name
/// in the review's title.
pub(crate) fn service_review_document(
    operation: Option<PrivilegedOperation<'_>>,
    target_name: Option<&str>,
    caller: &CallerIdentity,
    computer: &str,
    details: bool,
) -> OperatorReview {
    fn entry(label: &str, detail: String) -> OperatorReviewEntry {
        OperatorReviewEntry {
            label: label.into(),
            detail: Some(detail),
        }
    }

    let title = operation.map_or_else(
        || "Authorize module control".into(),
        |operation| {
            operation
                .description_with(target_name, details)
                .trim_end()
                .to_owned()
        },
    );
    let mut entries = vec![OperatorReviewEntry {
        label: title.clone(),
        detail: None,
    }];
    if let (
        true,
        Some(PrivilegedOperation::UpgradeInPlace {
            executable_sha256: Some(digest),
        }),
    ) = (details, operation)
    {
        entries.push(entry(
            "SHA-256 of the new program",
            shown_digest(digest).into(),
        ));
    }
    if let Some(target) = operation.and_then(PrivilegedOperation::named_target) {
        let safe_id = sanitize(target);
        let safe_id = safe_id.trim();
        let safe_id = if safe_id.is_empty() {
            "(blank)"
        } else {
            safe_id
        };
        // Registered identifiers fit this limit; a rejected request can still
        // name an oversized or malformed target before dispatch validates it.
        let id = safe_id.chars().take(255).collect::<String>();
        entries.push(entry("Module id", id.trim_end().into()));
        if let Some(name) = target_name.filter(|name| *name != target) {
            let safe_name = sanitize(name);
            if !safe_name.trim().is_empty() {
                entries.push(entry("Module", safe_name.trim().into()));
            }
        }
    } else if operation.is_none() {
        entries.push(entry(
            "Scope",
            "Restart, stop, start, swap, reload and rescan modules".into(),
        ));
        entries.push(entry(
            "Lifetime",
            "30 minutes or until the requesting connection closes".into(),
        ));
    }
    // The program's own name would be a claim that anybody can choose, so only
    // its whole path is shown.
    let requester = match caller.pid().zip(caller.executable()) {
        Some((pid, path)) => entry(
            &format!("A program on {}", sanitize(computer)),
            if details {
                let path = shorten_path(&sanitize(&path.to_string_lossy()), SUMMARY_LIMIT);
                format!("{path} (process {pid})")
            } else {
                shown_path(path, home_folders(), SUMMARY_LIMIT)
            },
        ),
        None => OperatorReviewEntry {
            label: if details || caller.is_daemon_settings() {
                caller.description()
            } else {
                "A program that CortexKit can't identify".into()
            },
            detail: None,
        },
    };
    OperatorReview::new(
        &title,
        vec![
            OperatorReviewSection {
                heading: "What will happen".into(),
                entries,
            },
            OperatorReviewSection {
                heading: "Who asked".into(),
                entries: vec![requester],
            },
        ],
    )
}

/// The question whether `caller` may have `operation` done.
pub(crate) fn operation_question(
    operation: PrivilegedOperation<'_>,
    caller: &CallerIdentity,
    details: bool,
) -> Question {
    let record = prompt_text(operation, caller);
    if details {
        return record.into();
    }
    let description = operation.description_with(None, false);
    let (shown, requester) = plain_request_with_asker(&description, caller, home_folders())
        .expect("every operation leaves room for the requester");
    let question = Question {
        shown,
        record,
        asked_by: None,
        native: NativeWords::default(),
    };
    let code = match operation {
        PrivilegedOperation::UpgradeInPlace { .. } => "ask_update_service",
        PrivilegedOperation::Restart { .. } => "ask_restart",
        PrivilegedOperation::Swap { .. } => "ask_swap",
        PrivilegedOperation::Reload { .. } => "ask_reload",
        PrivilegedOperation::Rescan => "ask_rescan",
        PrivilegedOperation::SetEnabled { enabled: true, .. } => "ask_start",
        PrivilegedOperation::SetEnabled { enabled: false, .. } => "ask_stop",
        PrivilegedOperation::ReleaseReserved { .. } => "ask_release_name",
    };
    question.with_words(service_phrase(code).and_then(|mut phrase| {
        if let Some(id) = operation.named_target() {
            let name = crate::cortexkit_modules::display_name(id)?;
            phrase = phrase.with_value("module", Value::thing_named(id, name));
        }
        with_requester(phrase, caller, Some(&requester))
    }))
}

/// `<description> — requested by <path>`, or `None` if `description` leaves no
/// room for that.
#[cfg(test)]
fn plain_request(description: &str, caller: &CallerIdentity, homes: &[PathBuf]) -> Option<String> {
    plain_request_with_asker(description, caller, homes).map(|(text, _)| text)
}

fn with_requester(phrase: Phrase, caller: &CallerIdentity, shown: Option<&str>) -> Option<Phrase> {
    use icu_properties::{
        props::{BidiControl, QuotationMark},
        CodePointSetData,
    };

    if caller.is_alfonso() {
        return Some(phrase.with_value("who", Value::choice("alfonso")));
    }
    let Some(path) = caller.executable() else {
        return Some(phrase.with_value("who", Value::choice("unknown")));
    };
    let raw = path.to_str()?;
    let quotes = CodePointSetData::new::<QuotationMark>();
    let bidi = CodePointSetData::new::<BidiControl>();
    // Test the whole path, before its display form can replace or hide a character.
    if raw.chars().any(|c| {
        quotes.contains(c)
            || bidi.contains(c)
            || matches!(
                c,
                '\n' | '\r' | '\u{b}' | '\u{c}' | '\u{85}' | '\u{2028}' | '\u{2029}'
            )
    }) {
        return Some(phrase.with_value("who", Value::choice("unknown")));
    }
    if raw.chars().any(forbidden) {
        return None;
    }
    Some(
        phrase
            .with_value("who", Value::choice("program"))
            .with_value("program", Value::quote(shown?)),
    )
}

fn plain_request_with_asker(
    description: &str,
    caller: &CallerIdentity,
    homes: &[PathBuf],
) -> Option<(String, String)> {
    let prefix = format!("{description} — requested by ");
    let budget = SUMMARY_LIMIT.checked_sub(prefix.chars().count())?;
    let requester = match caller.executable() {
        _ if caller.is_alfonso() && budget >= ALFONSO.len() => ALFONSO.to_owned(),
        Some(path) if budget >= 3 => shown_path(path, homes, budget),
        Some(_) => return None,
        // The shorter words are those of the question with details. They keep a
        // long description from fitting only with that setting on.
        None => [UNIDENTIFIED_PROGRAM, "an unidentified local process"]
            .into_iter()
            .find(|name| name.chars().count() <= budget)?
            .to_owned(),
    };
    Some((format!("{prefix}{requester}"), requester))
}

/// The person's home folder, as the environment names it and as the system
/// resolves it. Both can appear in a program's path, for example where `/home`
/// is a link.
pub(crate) fn home_folders() -> &'static [PathBuf] {
    static HOMES: OnceLock<Vec<PathBuf>> = OnceLock::new();
    HOMES.get_or_init(|| {
        let name = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
        let Some(home) = std::env::var_os(name).map(PathBuf::from) else {
            return Vec::new();
        };
        // Without a name it would be the root folder, and every path is below that.
        if !home.is_absolute() || home.file_name().is_none() {
            return Vec::new();
        }
        let resolved = std::fs::canonicalize(&home).ok();
        std::iter::once(home).chain(resolved).collect()
    })
}

/// `path` with `~` for the person's home folder.
pub(crate) fn path_from_home(path: &Path, homes: &[PathBuf]) -> PathBuf {
    homes
        .iter()
        .find_map(|home| path.strip_prefix(home).ok())
        .map_or_else(|| path.to_owned(), |below| Path::new("~").join(below))
}

fn shown_path(path: &Path, homes: &[PathBuf], budget: usize) -> String {
    shorten_path(
        &sanitize(&path_from_home(path, homes).to_string_lossy()),
        budget,
    )
}

/// Build a summary with checksum and process number from a typed operation and
/// an OS-resolved connection caller. The path, rather than the operation or
/// pid, pays for the 200-scalar budget.
fn prompt_text(operation: PrivilegedOperation<'_>, caller: &CallerIdentity) -> String {
    match caller.pid().zip(caller.executable()) {
        Some((pid, path)) => resolved_prompt_text(operation, pid, path),
        None => format!(
            "{} — requested by an unidentified local process",
            operation.description()
        ),
    }
}

pub(crate) fn module_control_question(caller: &CallerIdentity, details: bool) -> Question {
    let question = Question::new(details, |details| {
        module_control_text(caller, home_folders(), details)
    });
    let words = (!details)
        .then(|| service_phrase("ask_control_parts"))
        .flatten()
        .and_then(|phrase| {
            let path = caller
                .executable()
                .map(|path| shown_path(path, home_folders(), module_control_path_budget()));
            with_requester(phrase, caller, path.as_deref())
        });
    question.with_words(words)
}

const MODULE_CONTROL_TAIL: &str = " to restart, stop, start, swap, reload and rescan modules for up to 30 minutes, until it disconnects?";

fn module_control_path_budget() -> usize {
    SUMMARY_LIMIT - "Allow ".len() - MODULE_CONTROL_TAIL.chars().count()
}

fn module_control_text(caller: &CallerIdentity, homes: &[PathBuf], details: bool) -> String {
    let tail = MODULE_CONTROL_TAIL;
    match caller.pid().zip(caller.executable()) {
        Some((_, path)) if !details => {
            format!(
                "Allow {}{tail}",
                shown_path(path, homes, module_control_path_budget())
            )
        }
        None if !details => format!("Allow {UNIDENTIFIED_PROGRAM}{tail}"),
        Some((pid, path)) => {
            let prefix = format!("Allow process {pid} (");
            let budget = SUMMARY_LIMIT - prefix.chars().count() - 1 - tail.chars().count();
            let path = shorten_path(&sanitize(&path.to_string_lossy()), budget);
            format!("{prefix}{path}){tail}")
        }
        None => format!("Allow an unidentified local process{tail}"),
    }
}

fn resolved_prompt_text(operation: PrivilegedOperation<'_>, pid: u32, path: &Path) -> String {
    let prefix = format!("{} — requested by process {pid} (", operation.description());
    let path_budget = SUMMARY_LIMIT - prefix.chars().count() - 1;
    let path = shorten_path(&sanitize(&path.to_string_lossy()), path_budget);
    format!("{prefix}{path})")
}

/// A caller can send any text here. Only a real checksum is shown.
fn shown_digest(digest: &str) -> &str {
    let valid = digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit());
    if valid {
        digest
    } else {
        "(not a valid checksum)"
    }
}

fn sanitize(text: &str) -> String {
    text.chars()
        .map(|c| if forbidden(c) { '?' } else { c })
        .collect()
}

/// A settings question or an update's question. `plain` words the description
/// without a checksum, if `description` holds one. `None` means that the
/// question can't be asked in the system's prompt. `details` never decides that:
/// the text without them fits wherever the other one does.
pub(crate) fn gate_question(
    description: &str,
    plain: Option<&str>,
    targets: &[&str],
    caller: &CallerIdentity,
    details: bool,
) -> Option<Question> {
    let (record, requester) = gate_prompt_with_asker(description, targets, caller)?;
    let (shown, asked_by) = if details && caller.is_alfonso() && caller.executable().is_none() {
        // The service recognised Alfonso, although the system can't name its program.
        let asked_by = ALFONSO.to_owned();
        (format!("{description} — requested by {asked_by}"), asked_by)
    } else if details {
        (record.clone(), requester)
    } else {
        plain_request_with_asker(plain.unwrap_or(description), caller, home_folders())?
    };
    Some(Question {
        shown,
        record,
        asked_by: Some(asked_by),
        native: NativeWords::default(),
    })
}

/// A question about several changes, one on each line under `title`, or `None` if
/// it isn't shorter than [`LIST_LIMIT`]. The caller has checked every line with
/// [`gate_prompt_text`]. As in [`gate_question`], `details` never decides whether
/// it fits.
pub(crate) fn gate_list_question(
    title: &str,
    lines: &[String],
    caller: &CallerIdentity,
    details: bool,
) -> Option<Question> {
    let requester = |details: bool| match caller.pid().zip(caller.executable()) {
        Some((pid, path)) if details => {
            let path = shorten_path(&sanitize(&path.to_string_lossy()), SUMMARY_LIMIT);
            format!("process {pid} ({path})")
        }
        Some((_, path)) => shown_path(path, home_folders(), SUMMARY_LIMIT),
        None if details => "an unidentified local process".into(),
        None => UNIDENTIFIED_PROGRAM.into(),
    };
    let text = |details: bool, line_break: &str| {
        let requester = requester(details);
        format!(
            "{title}{line_break}{}{line_break}Requested by: {requester}",
            lines.join(line_break)
        )
    };
    let fits = [true, false]
        .iter()
        .all(|details| text(*details, "\n").chars().count() < LIST_LIMIT);
    fits.then(|| Question {
        shown: text(details, "\n"),
        // The audit writes one line for each question.
        record: text(true, " | "),
        asked_by: Some(requester(details)),
        native: NativeWords::default(),
    })
}

/// A setting must survive the native prompt unchanged, including whitespace.
/// macOS rewrites only the start and punctuation of the complete sentence;
/// Windows takes the sentence verbatim. Polkit rewrites text within values too.
pub(crate) fn setting_text_fits(text: &str) -> bool {
    use icu_properties::{props::DefaultIgnorableCodePoint, CodePointSetData};

    let ignorable = CodePointSetData::new::<DefaultIgnorableCodePoint>();
    !text.contains("  ")
        && !text.chars().any(|c| {
            (c.is_whitespace() && c != ' ')
                || forbidden(c)
                || ignorable.contains(c)
                || c == '\u{2800}'
        })
        && gate_prompt_text(text, &[], &CallerIdentity::default()).is_some()
        && native_setting_text_fits(text)
}

#[cfg(target_os = "linux")]
fn native_setting_text_fits(text: &str) -> bool {
    subc_presence::polkit::shown_text(text) == text
}

#[cfg(not(target_os = "linux"))]
fn native_setting_text_fits(_: &str) -> bool {
    true
}

/// Gate descriptions must survive the legacy sanitizer and target limit intact.
/// Only the OS-observed requester path may lose a suffix to fit the prompt.
pub(crate) fn gate_prompt_text(
    description: &str,
    targets: &[&str],
    caller: &CallerIdentity,
) -> Option<String> {
    gate_prompt_with_asker(description, targets, caller).map(|(text, _)| text)
}

fn gate_prompt_with_asker(
    description: &str,
    targets: &[&str],
    caller: &CallerIdentity,
) -> Option<(String, String)> {
    if sanitize(description) != description
        || targets
            .iter()
            .any(|target| target.chars().count() > TARGET_LIMIT || sanitize(target) != *target)
    {
        return None;
    }
    let requester = match caller.pid().zip(caller.executable()) {
        Some((pid, path)) => {
            let prefix = format!("process {pid} (");
            let budget = SUMMARY_LIMIT.checked_sub(
                description.chars().count() + " — requested by ".chars().count() + prefix.len() + 1,
            )?;
            if budget < 3 {
                return None;
            }
            format!(
                "{prefix}{})",
                shorten_path(&sanitize(&path.to_string_lossy()), budget)
            )
        }
        None => "an unidentified local process".into(),
    };
    let text = format!("{description} — requested by {requester}");
    (text.chars().count() <= SUMMARY_LIMIT).then_some((text, requester))
}

fn forbidden(c: char) -> bool {
    // The operator.confirm API rejects control and invisible format characters
    // in operator_confirm::valid_summary. Replace those and other invisible
    // format characters so a module id or executable cannot hide or reorder
    // any part of the prompt.
    c.is_control()
        || matches!(c,
            '\u{00ad}' | '\u{034f}' | '\u{061c}' | '\u{115f}' | '\u{1160}' |
            '\u{17b4}' | '\u{17b5}' | '\u{180b}'..='\u{180f}' |
            '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' |
            '\u{2060}'..='\u{206f}' | '\u{3164}' | '\u{fe00}'..='\u{fe0f}' |
            '\u{feff}' | '\u{ffa0}' | '\u{fff9}'..='\u{fffb}' |
            '\u{1bca0}'..='\u{1bca3}' | '\u{1d173}'..='\u{1d17a}' |
            '\u{e0000}'..='\u{e0fff}')
}

fn truncate_target(target: &str) -> String {
    if target.chars().count() <= TARGET_LIMIT {
        target.to_owned()
    } else {
        target.chars().take(TARGET_LIMIT - 1).chain(['…']).collect()
    }
}

fn shorten_path(path: &str, budget: usize) -> String {
    let count = path.chars().count();
    if count <= budget {
        return path.to_owned();
    }
    let component = path.rsplit(['/', '\\']).next().unwrap_or(path);
    if component.chars().count() < budget {
        // Keep as much of the suffix as fits, including the whole final component.
        std::iter::once('…')
            .chain(path.chars().skip(count - (budget - 1)))
            .collect()
    } else {
        // Both markers matter: directories were omitted and the filename was cut.
        std::iter::once('…')
            .chain(component.chars().take(budget - 2))
            .chain(['…'])
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safety_line_and_privileged_prompt_forbidden_sets_agree() {
        for scalar in (0..=0x10ffff).filter_map(char::from_u32) {
            assert_eq!(
                forbidden(scalar),
                subc_config::safety_line_forbidden(scalar),
                "U+{:04X}",
                scalar as u32
            );
        }
    }

    const DIGEST: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const PID: u32 = 55005;

    fn asked_by(path: &str) -> CallerIdentity {
        CallerIdentity::from_lookup_result(Some(subc_os::socket_peer::SocketPeer {
            pid: PID,
            executable: path.into(),
        }))
    }

    fn operations() -> Vec<PrivilegedOperation<'static>> {
        use PrivilegedOperation::*;
        let module_id = "aft";
        let all = vec![
            UpgradeInPlace {
                executable_sha256: Some(DIGEST),
            },
            Restart { module_id },
            Swap { module_id },
            Reload { module_id },
            Rescan,
            SetEnabled {
                module_id,
                enabled: true,
            },
            SetEnabled {
                module_id,
                enabled: false,
            },
            ReleaseReserved { module_id },
        ];
        for operation in &all {
            // A new operation must join the list above.
            match operation {
                UpgradeInPlace { .. }
                | Restart { .. }
                | Swap { .. }
                | Reload { .. }
                | Rescan
                | SetEnabled { .. }
                | ReleaseReserved { .. } => {}
            }
        }
        all
    }

    /// Every question that this file writes, as text or as the whole review.
    fn all_questions(caller: &CallerIdentity, details: bool) -> Vec<(bool, String)> {
        let review = |operation| {
            serde_json::to_string(&service_review_document(
                operation,
                None,
                caller,
                "Ada's laptop",
                details,
            ))
            .unwrap()
        };
        let gate = |description: &str, plain| {
            gate_question(description, plain, &[], caller, details)
                .unwrap()
                .shown
        };
        let mut questions = vec![
            (false, module_control_question(caller, details).shown),
            (false, review(None)),
            (
                true,
                gate(
                    &format!("Approve config plan sha256:{DIGEST}"),
                    Some("Approve the settings change"),
                ),
            ),
            (false, gate("Set aft /limit from 1 to 2; live", None)),
        ];
        for operation in operations() {
            let has_checksum = matches!(operation, PrivilegedOperation::UpgradeInPlace { .. });
            questions.push((
                has_checksum,
                operation_question(operation, caller, details).shown,
            ));
            questions.push((has_checksum, review(Some(operation))));
        }
        questions
    }

    fn longest_hex_run(text: &str) -> usize {
        text.split(|c: char| !c.is_ascii_hexdigit())
            .map(str::len)
            .max()
            .unwrap_or_default()
    }

    #[test]
    fn questions_show_no_checksum_and_no_process_number_by_default() {
        for caller in [asked_by("/opt/tools/ck"), CallerIdentity::default()] {
            for (_, text) in all_questions(&caller, false) {
                assert!(!text.contains(&PID.to_string()), "{text}");
                assert!(longest_hex_run(&text) < 12, "{text}");
                assert!(!text.contains("process") && !text.contains("SHA"), "{text}");
                let requester = if caller.executable().is_some() {
                    "/opt/tools/ck"
                } else {
                    "program that CortexKit can't identify"
                };
                assert!(text.contains(requester), "{text}");
            }
        }
    }

    #[test]
    fn a_question_from_a_recognised_alfonso_names_alfonso() {
        for caller in [asked_by("/opt/tools/alfonso"), CallerIdentity::default()] {
            let ask = |details| {
                let caller = caller.clone().recognised_alfonso();
                let plain = Some("Approve the settings change");
                gate_question("Approve config plan 1", plain, &[], &caller, details).unwrap()
            };
            let question = ask(false);
            assert_eq!(
                question.shown,
                "Approve the settings change — requested by Alfonso"
            );
            // The audit keeps what the system knows. The technical details show it,
            // unless that's less than what the service knows.
            let (known, detailed) = match caller.executable() {
                Some(_) => {
                    let known = format!("process {PID} (/opt/tools/alfonso)");
                    (known, question.record.clone())
                }
                None => (
                    "an unidentified local process".into(),
                    "Approve config plan 1 — requested by Alfonso".into(),
                ),
            };
            assert!(question.record.ends_with(&known), "{}", question.record);
            assert_eq!(ask(true).shown, detailed);
        }
    }

    #[test]
    fn prompt_words_program_paths_cannot_end_the_quote_or_reorder_the_sentence() {
        let ask = |path| {
            operation_question(
                PrivilegedOperation::Restart {
                    module_id: "insula",
                },
                &asked_by(path),
                false,
            )
        };
        let question = ask("/opt/bin/ck");
        let words = question.native.phrase.unwrap();
        assert_eq!(words.values["who"], Value::choice("program"));
        assert_eq!(words.values["program"], Value::quote("/opt/bin/ck"));
        assert_eq!(
            question.shown,
            "Restart module insula — requested by /opt/bin/ck"
        );
        assert_eq!(
            question.record,
            "Restart module insula — requested by process 55005 (/opt/bin/ck)"
        );
        for unsafe_path in [
            "/bin/‘fake’",
            "/bin/\"fake\"",
            "/bin/«fake»",
            "/bin/fake\n",
            "/bin/fake\u{202e}",
        ] {
            let words = ask(unsafe_path).native.phrase.unwrap();
            assert_eq!(
                words.values["who"],
                Value::choice("unknown"),
                "{unsafe_path}"
            );
            assert!(!words.values.contains_key("program"));
        }
        assert!(ask("/bin/fa\u{200b}ke").native.phrase.is_none());
        let details = operation_question(
            PrivilegedOperation::Restart {
                module_id: "insula",
            },
            &asked_by("/opt/bin/ck"),
            true,
        );
        assert!(details.native.phrase.is_none());
        assert_eq!(details.shown, question.record);
        assert_eq!(details.record, question.record);
    }

    #[test]
    fn prompt_words_privileged_operations_keep_the_audit_text() {
        let expected = [
            (
                "ask_update_service",
                format!(
                    "Upgrade the CortexKit service in place to the program with SHA-256 {DIGEST}"
                ),
            ),
            ("ask_restart", "Restart module aft".into()),
            ("ask_swap", "Swap module aft".into()),
            ("ask_reload", "Reload module aft".into()),
            (
                "ask_rescan",
                "Apply the service config file as it reads when approved (rescan)".into(),
            ),
            ("ask_start", "Start module aft".into()),
            ("ask_stop", "Stop module aft".into()),
            ("ask_release_name", "Release reserved module id aft".into()),
        ];
        let caller = asked_by("/opt/bin/ck");
        let operations = operations();
        assert_eq!(expected.len(), operations.len());
        for (operation, (code, description)) in operations.into_iter().zip(expected) {
            let question = operation_question(operation, &caller, false);
            assert_eq!(question.native.phrase.unwrap().code, code);
            assert_eq!(
                question.record,
                format!("{description} — requested by process {PID} (/opt/bin/ck)")
            );
        }
        let grant = module_control_question(&caller, false);
        assert_eq!(grant.native.phrase.unwrap().code, "ask_control_parts");
        assert_eq!(grant.record, "Allow process 55005 (/opt/bin/ck) to restart, stop, start, swap, reload and rescan modules for up to 30 minutes, until it disconnects?");
    }

    #[test]
    fn technical_details_show_checksum_and_process_number_again() {
        let caller = asked_by("/opt/tools/ck");
        for (has_checksum, text) in all_questions(&caller, true) {
            assert!(text.contains(&format!("process {PID}")), "{text}");
            assert!(text.contains("/opt/tools/ck"), "{text}");
            assert_eq!(text.contains(DIGEST), has_checksum, "{text}");
        }
    }

    #[test]
    fn the_record_for_the_audit_never_loses_checksum_and_process_number() {
        let caller = asked_by("/opt/tools/ck");
        for operation in operations() {
            let plain = operation_question(operation, &caller, false);
            assert_eq!(plain.record, prompt_text(operation, &caller));
            assert_ne!(plain.record, plain.shown);
        }
        let grant = module_control_question(&caller, false);
        assert!(grant.record.contains(&format!("process {PID}")));
        let plan = format!("Approve config plan sha256:{DIGEST}");
        let gate = gate_question(&plan, Some("Approve"), &[], &caller, false).unwrap();
        assert!(gate.record.contains(DIGEST) && gate.record.contains(&PID.to_string()));
    }

    #[test]
    fn a_review_names_the_computer_that_asks() {
        for operation in operations().into_iter().map(Some).chain([None]) {
            for details in [false, true] {
                let caller = asked_by("/opt/tools/ck");
                let review =
                    service_review_document(operation, None, &caller, "Ada's laptop", details);
                assert_eq!(
                    review.sections[1].entries[0].label,
                    "A program on Ada's laptop"
                );
                let text = serde_json::to_string(&review).unwrap();
                assert!(!text.contains("this computer"), "{text}");
            }
        }
        assert_eq!(program_on("Ada's laptop"), "a program on Ada's laptop");
    }

    #[test]
    fn an_update_reads_as_one_plain_sentence() {
        let operation = PrivilegedOperation::UpgradeInPlace {
            executable_sha256: Some(DIGEST),
        };
        let text = plain_request(
            &operation.description_with(None, false),
            &asked_by("/Users/ada/.local/bin/ck"),
            &["/Users/ada".into()],
        );
        let shown = below_home(".local/bin/ck");
        assert_eq!(
            text.unwrap(),
            format!("Update the CortexKit service without a restart — requested by {shown}")
        );
    }

    /// The tilde is joined with the system's own separator.
    fn below_home(rest: &str) -> String {
        format!("~{}{rest}", std::path::MAIN_SEPARATOR)
    }

    #[test]
    fn only_a_path_below_the_home_folder_starts_with_a_tilde() {
        let homes = ["/home/ada".into(), "/var/home/ada".into()];
        for (path, shown) in [
            ("/home/ada/.local/bin/ck", below_home(".local/bin/ck")),
            ("/var/home/ada/bin/ck", below_home("bin/ck")),
            ("/home/adam/bin/ck", "/home/adam/bin/ck".into()),
            ("/usr/bin/ck", "/usr/bin/ck".into()),
        ] {
            assert_eq!(shown_path(Path::new(path), &homes, 200), shown);
            assert_eq!(
                plain_request("Restart module aft", &asked_by(path), &homes).unwrap(),
                format!("Restart module aft — requested by {shown}")
            );
            assert!(module_control_text(&asked_by(path), &homes, false)
                .starts_with(&format!("Allow {shown} to restart, stop, start,")));
        }
        assert_eq!(
            shown_path(Path::new("/usr/bin/ck"), &[], 200),
            "/usr/bin/ck"
        );
    }

    #[test]
    fn a_question_without_details_keeps_the_limits_and_the_replaced_characters() {
        let (target, path) = oversized_facts();
        let caller = asked_by(&path);
        let restart = PrivilegedOperation::Restart { module_id: &target };
        for question in [
            operation_question(restart, &caller, false),
            module_control_question(&caller, false),
        ] {
            assert_eq!(question.shown.chars().count(), 200);
            assert!(question.shown.contains("…"));
            assert!(question.shown.contains("?/bin/node"), "{}", question.shown);
            assert!(!question.shown.chars().any(forbidden));
        }
    }

    /// The setting changes words, never which questions this computer can ask.
    #[test]
    fn details_do_not_decide_whether_a_settings_question_fits() {
        for caller in [
            CallerIdentity::default(),
            asked_by("/opt/tools/ck"),
            asked_by("/a"),
        ] {
            for length in 100..=SUMMARY_LIMIT {
                let description = "x".repeat(length);
                let fits = |details| gate_question(&description, None, &[], &caller, details);
                assert_eq!(fits(false).is_some(), fits(true).is_some(), "{length}");
                if let Some(question) = fits(false) {
                    assert!(question.shown.chars().count() <= SUMMARY_LIMIT);
                }
            }
        }
    }

    fn resolved(operation: PrivilegedOperation<'_>) -> String {
        resolved_prompt_text(operation, 4121, Path::new("/bin/node"))
    }

    #[test]
    fn operation_and_target_precede_the_resolved_caller() {
        let cases = [
            (
                PrivilegedOperation::Restart { module_id: "aft" },
                "Restart module aft",
            ),
            (
                PrivilegedOperation::Swap { module_id: "aft" },
                "Swap module aft",
            ),
            (
                PrivilegedOperation::Reload { module_id: "aft" },
                "Reload module aft",
            ),
            (
                PrivilegedOperation::SetEnabled {
                    module_id: "aft",
                    enabled: true,
                },
                "Start module aft",
            ),
            (
                PrivilegedOperation::SetEnabled {
                    module_id: "aft",
                    enabled: false,
                },
                "Stop module aft",
            ),
            (
                PrivilegedOperation::ReleaseReserved { module_id: "aft" },
                "Release reserved module id aft",
            ),
        ];
        for (operation, description) in cases {
            assert_eq!(
                resolved(operation),
                format!("{description} — requested by process 4121 (/bin/node)")
            );
        }
    }

    #[test]
    fn an_upgrade_names_the_checksum_of_the_program_it_starts() {
        let digest = "0123456789abcdef".repeat(4);
        let upgrade = |digest| PrivilegedOperation::UpgradeInPlace {
            executable_sha256: Some(digest),
        };
        assert_eq!(
            resolved(upgrade(&digest)),
            format!("Upgrade the CortexKit service in place to the program with SHA-256 {digest} — requested by process 4121 (/bin/node)")
        );
        for wrong in ["", "abc", &"g".repeat(64), &"a".repeat(65)] {
            let text = resolved(upgrade(wrong));
            assert!(
                text.contains("SHA-256 (not a valid checksum) — requested by"),
                "{text}"
            );
        }
    }

    #[test]
    fn rescan_covers_the_config_read_after_approval_without_a_module_count() {
        assert_eq!(
            resolved(PrivilegedOperation::Rescan),
            "Apply the service config file as it reads when approved (rescan) — requested by process 4121 (/bin/node)"
        );
    }

    #[test]
    fn failed_lookup_names_an_unidentified_local_process() {
        assert_eq!(
            prompt_text(
                PrivilegedOperation::Restart { module_id: "aft" },
                &CallerIdentity::default()
            ),
            "Restart module aft — requested by an unidentified local process"
        );
    }

    /// Holds the connecting end of the caller socket in its own process. On
    /// Linux and macOS the lookup leaves a caller unresolved when it finds
    /// more than one process holding the socket, and on Unix a test process
    /// running other tests in parallel lends copies of its descriptors to
    /// every child it spawns until that child execs. A connecting socket that
    /// lives in the test process can therefore read as unidentified whenever
    /// another test happens to be spawning; one that lives here cannot.
    #[test]
    #[ignore = "re-exec socket owner fixture"]
    fn prompt_caller_child_holds_socket() {
        use std::io::{Read, Write};
        let address = std::env::var("SUBC_TEST_PROMPT_CALLER_ADDRESS").unwrap();
        let mut socket = std::net::TcpStream::connect(address).unwrap();
        socket.write_all(b"R").unwrap();
        let mut byte = [0];
        assert_eq!(socket.read(&mut byte).unwrap(), 0);
    }

    struct KilledOnDrop(std::process::Child);

    impl Drop for KilledOnDrop {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    #[tokio::test]
    async fn resolved_connection_identity_flows_into_the_public_prompt_builder() {
        use tokio::io::AsyncReadExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let caller = KilledOnDrop(
            std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "privileged_prompt::tests::prompt_caller_child_holds_socket",
                    "--ignored",
                ])
                .env(
                    "SUBC_TEST_PROMPT_CALLER_ADDRESS",
                    listener.local_addr().unwrap().to_string(),
                )
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap(),
        );
        let (mut accepted, _) =
            tokio::time::timeout(std::time::Duration::from_secs(10), listener.accept())
                .await
                .expect("socket owner child connects")
                .unwrap();
        let mut ready = [0];
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            accepted.read_exact(&mut ready),
        )
        .await
        .expect("socket owner child signals readiness")
        .unwrap();
        assert_eq!(&ready, b"R");
        let accepted = accepted.into_std().unwrap();

        // Another process holding a copy of everything this test process
        // holds, as a child mid-spawn does. It must not make the caller
        // ambiguous, because the caller's socket is not among those copies.
        #[cfg(unix)]
        let _mid_spawn_copy = KilledOnDrop(
            std::process::Command::new("/bin/sleep")
                .arg("30")
                .stdin(std::process::Stdio::from(std::os::fd::OwnedFd::from(
                    accepted.try_clone().unwrap(),
                )))
                .spawn()
                .unwrap(),
        );

        let accepted = tokio::net::TcpStream::from_std(accepted).unwrap();
        let caller_identity = CallerIdentity::lookup(&accepted);
        let summary = prompt_text(
            PrivilegedOperation::Restart { module_id: "aft" },
            &caller_identity,
        );
        assert!(
            summary.starts_with(&format!(
                "Restart module aft — requested by process {} (",
                caller.0.id()
            )),
            "{summary}"
        );
        let executable = std::env::current_exe().unwrap();
        let filename = executable.file_name().unwrap().to_string_lossy();
        assert!(summary.ends_with(&format!("{filename})")), "{summary}");
        drop(accepted);
    }

    #[test]
    fn target_limits_count_scalars_and_mark_only_a_cut_target() {
        for count in [63, 64, 65, 300] {
            let target = "界".repeat(count);
            let expected = if count <= 64 {
                target.clone()
            } else {
                format!("{}…", "界".repeat(63))
            };
            assert_eq!(
                resolved(PrivilegedOperation::Restart { module_id: &target }),
                format!("Restart module {expected} — requested by process 4121 (/bin/node)")
            );
        }
    }

    #[test]
    fn controls_zero_width_and_bidi_are_replaced_in_target_and_path() {
        let bad: String = (0..=0x9f)
            .filter_map(char::from_u32)
            .filter(|c| c.is_control())
            .chain(['\u{00ad}', '\u{034f}', '\u{061c}', '\u{180e}', '\u{feff}'])
            .chain(('\u{200b}'..='\u{200f}').chain('\u{2028}'..='\u{202e}'))
            .chain('\u{2060}'..='\u{206f}')
            .collect();
        for c in bad.chars() {
            let target = format!("a{c}ft");
            let path = format!("/bin/n{c}de");
            assert_eq!(
                resolved_prompt_text(
                    PrivilegedOperation::Restart { module_id: &target },
                    4121,
                    Path::new(&path)
                ),
                "Restart module a?ft — requested by process 4121 (/bin/n?de)"
            );
        }
    }

    #[test]
    fn path_shortening_keeps_the_final_component_for_unix_and_windows_paths() {
        assert_eq!(shorten_path("/bin/node", 9), "/bin/node");
        assert_eq!(shorten_path("/long/directory/bin/node", 10), "…/bin/node");
        assert_eq!(
            shorten_path(r"C:\long\directory\bin\node.exe", 14),
            r"…\bin\node.exe"
        );
        assert_eq!(
            shorten_path("/long/path/界界界界界界界界界界", 10),
            "…界界界界界界界界…"
        );
        assert_eq!(shorten_path("/path/abcdefghij", 10), "…abcdefgh…");
    }

    fn oversized_facts() -> (String, String) {
        let target = format!("{}\u{202e}{}", "界".repeat(31), "界".repeat(268));
        let path = format!("/{}\u{200b}/bin/node", "路".repeat(489));
        assert_eq!(target.chars().count(), 300);
        assert_eq!(path.chars().count(), 500);
        (target, path)
    }

    #[test]
    fn oversized_unicode_facts_fit_without_losing_operation_or_pid() {
        let (target, path) = oversized_facts();
        let summary = resolved_prompt_text(
            PrivilegedOperation::Restart { module_id: &target },
            4121,
            Path::new(&path),
        );
        assert_eq!(summary.chars().count(), 200);
        assert!(summary.starts_with(&format!(
            "Restart module {}?{}… — requested by process 4121 (…",
            "界".repeat(31),
            "界".repeat(31)
        )));
        assert!(summary.ends_with("/bin/node)"));
        assert!(!summary.chars().any(forbidden));

        let long_filename = format!("/{}", "路".repeat(499));
        for operation in [
            PrivilegedOperation::ReleaseReserved { module_id: &target },
            PrivilegedOperation::Rescan,
        ] {
            let summary = resolved_prompt_text(operation, u32::MAX, Path::new(&long_filename));
            assert_eq!(summary.chars().count(), 200);
            assert!(summary.contains(" — requested by process 4294967295 (…"));
            assert!(summary.ends_with("…)"));
        }
    }

    #[tokio::test]
    async fn oversized_unicode_summary_passes_operator_confirm_admission_rule() {
        use crate::{
            forwarding::{ChannelFlow, ModuleEndpointId, RouteBinding},
            operator_confirm::{
                OperatorConfirms, OperatorLimits, OperatorProvider, OperatorWithdraw,
                ProviderResult,
            },
            router::{FrameSink, RouteCtx},
            ConnectionId, Frame,
        };
        use std::sync::Arc;
        use subc_protocol::{
            error_codes, session::OperatorConfirmRequest, Flags, FrameType, Principal, Priority,
            PROTOCOL_VERSION,
        };

        struct UnavailableProvider;
        impl OperatorProvider for UnavailableProvider {
            fn prompt(
                &self,
                _: &str,
                _: Box<dyn FnOnce(Arc<dyn OperatorWithdraw>) + Send>,
            ) -> ProviderResult {
                ProviderResult::Unavailable
            }
        }

        let confirms = Arc::new(OperatorConfirms::default());
        confirms.configure(Arc::new(UnavailableProvider), OperatorLimits::default());
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let ctx = RouteCtx {
            connection_id: ConnectionId::new(1),
            egress: FrameSink::new(tx),
        };
        let binding = RouteBinding {
            client_connection_id: ConnectionId::new(2),
            client_sink: ctx.egress.clone(),
            client_negotiated_ver: PROTOCOL_VERSION,
            client_channel: 1,
            client_epoch: 1,
            module_id: "fixture".into(),
            module_endpoint: ModuleEndpointId {
                connection_id: ctx.connection_id,
                generation: 1,
            },
            module_sink: ctx.egress.clone(),
            module_negotiated_ver: PROTOCOL_VERSION,
            module_channel: 1,
            module_epoch: 1,
            principal: Principal::Direct,
            harness: "fixture".into(),
            build_class: None,
            operator_app: None,
            project_root: None,
            bound_at: tokio::time::Instant::now(),
            flow: Arc::new(ChannelFlow::new(64 * 1024)),
            scope: None,
            caller_authority: None,
            unmarked_own_caller: false,
            target_authority: None,
            accepts_close_reasons: None,
        };
        let frame = Frame::build(
            FrameType::Request,
            Flags::new(false, Priority::Passive, false),
            0,
            0,
            1,
            b"{}".to_vec(),
        )
        .unwrap();

        // Use operator.confirm admission to check its summary length and character
        // restrictions without duplicating the validation predicate. Rejections of
        // overlong and bidi-bearing summaries prove the fixture reaches that gate.
        for invalid in ["界".repeat(201), "hidden\u{202e}text".into()] {
            let refusal = confirms.admit(
                &ctx,
                frame.clone(),
                "fixture".into(),
                true,
                OperatorConfirmRequest::new(invalid, 1, 1),
                Some(&binding),
            );
            assert_eq!(refusal.len(), 1);
            let body: serde_json::Value = serde_json::from_slice(&refusal[0].body).unwrap();
            assert_eq!(body["code"], error_codes::OPERATOR_SUMMARY_INVALID);
        }

        let (target, path) = oversized_facts();
        let summary = resolved_prompt_text(
            PrivilegedOperation::Restart { module_id: &target },
            4121,
            Path::new(&path),
        );
        assert!(confirms
            .admit(
                &ctx,
                frame,
                "fixture".into(),
                true,
                OperatorConfirmRequest::new(summary, 1, 1),
                Some(&binding),
            )
            .is_empty());
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(4), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&outcome.frame.body).unwrap();
        assert_eq!(body["code"], error_codes::OPERATOR_PRESENCE_UNAVAILABLE);
        assert_eq!(body["detail"]["reason"], "provider_error");
    }
}
