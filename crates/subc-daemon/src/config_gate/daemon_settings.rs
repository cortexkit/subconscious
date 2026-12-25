//! The daemon's own user settings are declared by the running binary.

use super::capture::{CapturedFile, CapturedModule, ConfigCapturer};
use super::{CapturedInput, GateError, GateSnapshot, InputKey, Result};
use crate::config_store::{DeliverySnapshot, StoreBody};
use crate::daemon_config::ScreenReaderActions;
use crate::proxy_setting::{self, ProxySetting};
use serde_json::Value;
use std::path::PathBuf;
use std::sync::LazyLock;
use subc_config::{InputState, Refusal, RefusalCode, Schema};
use subc_protocol::config::{ConfigDeclareRequest, ConfigStatus, ConfigView};

pub const DAEMON_SETTINGS_MODULE: &str = "daemon";

static SCHEMA: LazyLock<Schema> = LazyLock::new(|| {
    Schema::new(serde_json::from_str(include_str!("daemon_settings.json")).expect("built-in JSON"))
        .expect("built-in settings schema")
});

pub(super) fn schema() -> &'static Schema {
    &SCHEMA
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SettingsChanges {
    NoPrompt,
    PromptLoosening,
    PromptAlways,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoutineActions {
    NoPrompt,
    AppOnly,
    Prompt,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ActiveDaemonSettings {
    pub confirm_module_control: bool,
    pub routine_actions: RoutineActions,
    pub refuse_dangerous_from_terminal: bool,
}

pub(super) fn settings_changes(view: Option<&ConfigView>) -> SettingsChanges {
    match values(view)["settings_changes"].as_str() {
        Some("no_prompt") => SettingsChanges::NoPrompt,
        Some("prompt_always") => SettingsChanges::PromptAlways,
        _ => SettingsChanges::PromptLoosening,
    }
}

pub(super) fn active_settings(view: Option<&ConfigView>) -> ActiveDaemonSettings {
    let value = values(view);
    ActiveDaemonSettings {
        confirm_module_control: value["confirm_module_control"] == true,
        routine_actions: match value["routine_actions"].as_str() {
            Some("no_prompt") => RoutineActions::NoPrompt,
            Some("prompt") => RoutineActions::Prompt,
            _ => RoutineActions::AppOnly,
        },
        refuse_dangerous_from_terminal: value["dangerous_from_terminal"] == "refuse",
    }
}

pub(super) fn screen_reader_actions(view: Option<&ConfigView>) -> ScreenReaderActions {
    match values(view)["screen_reader_actions"].as_str() {
        Some("check_each_action") => ScreenReaderActions::CheckEachAction,
        _ => ScreenReaderActions::OneCheckPerWindow,
    }
}

/// Whether questions to the person show checksums and process numbers.
pub(super) fn question_details(view: Option<&ConfigView>) -> bool {
    values(view)["question_details"] == true
}

/// The proxy that modules get at their start.
pub(super) fn proxy(view: Option<&ConfigView>) -> Option<ProxySetting> {
    ProxySetting::in_settings(values(view))
}

/// The rules of `proxy` that the schema can't say in words that help a person. This
/// runs before the schema's own check of `document`, whose text would be less clear.
pub(super) fn check_proxy(module: &str, document: &Value) -> Option<GateError> {
    let problem = (module == DAEMON_SETTINGS_MODULE)
        .then(|| proxy_setting::problem_in(document))
        .flatten()?;
    let refusal = Refusal::new(RefusalCode::ValueInvalid, problem.pointer(), None);
    Some(
        GateError::new("value_invalid", problem.message)
            .with_settings_refusal(refusal)
            .with_view_problem_detail(problem.message.to_owned()),
    )
}

fn values(view: Option<&ConfigView>) -> &Value {
    static DEFAULTS: LazyLock<Value> = LazyLock::new(|| schema().defaults());
    view.map_or(&*DEFAULTS, |view| &view.effective)
}

pub(super) fn path(capturer: &ConfigCapturer) -> PathBuf {
    capturer.config_home.join("cortexkit").join("daemon.jsonc")
}

pub(super) fn declaration(capturer: &ConfigCapturer) -> ConfigDeclareRequest {
    ConfigDeclareRequest::new(
        schema().normalized().clone(),
        path(capturer).to_string_lossy(),
        vec![],
    )
}

pub(super) fn default_view() -> ConfigView {
    let reviewed = schema().settings_defaults();
    ConfigView::new(
        0,
        reviewed.effective,
        reviewed.sources,
        vec![],
        ConfigStatus::Active,
    )
}

pub(super) fn user_key(capturer: &ConfigCapturer) -> InputKey {
    InputKey::Layer {
        module: DAEMON_SETTINGS_MODULE.into(),
        path: path(capturer).to_string_lossy().into_owned(),
    }
}

/// Old deliveries may have used a different schema for the `daemon` module.
/// Only its raw user layer is relevant; validate it against the built-in schema.
pub(super) fn approved_file(
    capturer: &ConfigCapturer,
    target: &GateSnapshot,
    delivery: &DeliverySnapshot,
) -> CapturedFile {
    let path = path(capturer);
    let bytes = delivery
        .modules
        .get(DAEMON_SETTINGS_MODULE)
        .and_then(|view| {
            view.layers
                .iter()
                .find(|layer| layer.layer == subc_protocol::config::ConfigLayer::User)
        })
        .and_then(|layer| layer.bytes.clone());
    let state = target.inputs.get(&user_key(capturer)).map_or_else(
        || {
            bytes
                .as_deref()
                .map_or(InputState::Absent, |bytes| InputState::Present {
                    digest: subc_config::raw_digest(bytes),
                })
        },
        |input| input.state.clone(),
    );
    CapturedFile::retained(path, bytes, state)
}

pub(super) fn approved_capture(
    capturer: &ConfigCapturer,
    file: CapturedFile,
) -> Result<(CapturedModule, CapturedInput)> {
    capturer.capture_module(DAEMON_SETTINGS_MODULE, &declaration(capturer), |_| Ok(file))
}

pub(super) fn approved_view(capturer: &ConfigCapturer, body: &StoreBody) -> Result<ConfigView> {
    let target = GateSnapshot::from_store(&body.approved)?;
    let delivery = body
        .generations
        .get(&super::runtime::placement::last_approved_generation(body))
        .and_then(|entry| entry.delivery.as_ref());
    let Some(delivery) = delivery else {
        if target.inputs.contains_key(&user_key(capturer)) {
            return Err(GateError::new(
                "approved_layer_unavailable",
                "the approved daemon settings layer is unavailable",
            ));
        }
        return Ok(default_view());
    };
    let (mut module, _) = approved_capture(capturer, approved_file(capturer, &target, delivery))?;
    module.view.generation = super::module_base_generation(body, DAEMON_SETTINGS_MODULE);
    Ok(module.view)
}

pub(super) fn reserved() -> GateError {
    GateError::new(
        "reserved_module",
        "daemon is reserved for the built-in settings module",
    )
}
