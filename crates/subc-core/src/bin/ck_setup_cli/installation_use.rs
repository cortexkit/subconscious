use std::path::{Path, PathBuf};

use ck_ui::setup::Question;
use subc_core::setup::{
    self,
    installation_use::{UseFor, OWN_APPS_OFFERED},
    presentation::{SetupSession, StreamQuestion},
    Component, SetupBackend, SetupRequest,
};

use super::{ask_on_terminal, setup_preflight_error, CkError};

const CANNOT_REMOVE: &str =
    "Setup doesn't remove parts. This computer already has the parts for Alfonso.";

#[derive(Clone, Copy, PartialEq, Eq)]
enum FoundApps {
    OpenCode,
    Pi,
    Both,
}

impl FoundApps {
    fn name(self) -> &'static str {
        match self {
            Self::OpenCode => "OpenCode",
            Self::Pi => "Pi",
            Self::Both => "OpenCode and Pi",
        }
    }
}

fn find_apps() -> Option<FoundApps> {
    let variable = |name| {
        std::env::var_os(name)
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
    };
    let home = variable(if cfg!(windows) { "USERPROFILE" } else { "HOME" });
    find_in(
        home.as_deref(),
        variable("OPENCODE_CONFIG_DIR"),
        variable("PI_CODING_AGENT_DIR"),
    )
}

fn find_in(
    home: Option<&Path>,
    open_code: Option<PathBuf>,
    pi: Option<PathBuf>,
) -> Option<FoundApps> {
    let exists = |path: Option<PathBuf>, relative| {
        path.or_else(|| home.map(|home| home.join(relative)))
            .is_some_and(|path| path.is_dir())
    };
    match (
        exists(open_code, ".config/opencode"),
        exists(pi, ".pi/agent"),
    ) {
        (true, true) => Some(FoundApps::Both),
        (true, false) => Some(FoundApps::OpenCode),
        (false, true) => Some(FoundApps::Pi),
        (false, false) => None,
    }
}

fn use_question(
    first_install: bool,
    new_computer: bool,
    apps: impl FnOnce() -> Option<FoundApps>,
) -> Option<(Question, &'static [UseFor])> {
    if !new_computer {
        return None;
    }
    let apps = apps()?.name();
    if first_install {
        let mut question = Question::new(
            &format!("Use CortexKit in your own {apps}, too?"),
            &[],
            &["Yes", "Not now"],
        );
        question.selected = 1;
        Some((question, &[UseFor::Both, UseFor::Alfonso]))
    } else {
        let own = format!("In my own {apps}.");
        Some((
            Question::paragraphs(
                "Where do you want to use CortexKit?",
                &[
                    "With Alfonso. CortexKit runs the chats of your Fonsos and their workers.",
                    &format!("{own} You keep your app and get one plugin. Smaller installation."),
                ],
                &["With Alfonso.", &own, "Both"],
            ),
            &[UseFor::Alfonso, UseFor::OwnApps, UseFor::Both],
        ))
    }
}

fn search_question(bytes: u64, small_model: bool) -> (Question, [bool; 2]) {
    let mb = bytes
        .saturating_add(setup::own_apps::MODEL_PAIR_ESTIMATED_BYTES)
        .div_ceil(1_000_000);
    let engine = format!("Install the Local AI Engine ({mb} MB)");
    let better = vec!["Better results, and other languages than English.".into()];
    let mut body = vec!["Finds code by what it does, not only by its exact words. Everything runs on this computer."];
    let (labels, details, answers) = if small_model {
        body.push("Your plugin has this already.");
        (
            ["Keep it as it is", engine.as_str()],
            vec![
                vec!["A small model, best with English text. No download.".into()],
                better,
            ],
            [false, true],
        )
    } else {
        (
            [engine.as_str(), "Use a small model"],
            vec![
                better,
                vec!["Best with English text. About 110 MB, loaded with the first search.".into()],
            ],
            [true, false],
        )
    };
    (
        Question::paragraphs("Search by meaning", &body, &labels).with_choice_details(details),
        answers,
    )
}

fn ask(
    backend: &mut SetupBackend,
    session: &SetupSession,
    question: Question,
    kind: &'static str,
) -> Result<Option<usize>, CkError> {
    if let Some(stream) = session.stream() {
        let version = backend.use_question_version().map_err(CkError::Message)?;
        stream.start(version.as_deref());
    }
    let snapshot = backend.begin_question().map_err(CkError::Message)?;
    let answer = match session.stream() {
        Some(stream) => stream
            .try_ask(question, StreamQuestion::new(kind, "Cancel setup"))
            .map_err(|error| CkError::Message(error.to_string())),
        None => Ok(ask_on_terminal(Some(session), &question)),
    };
    backend
        .end_question(snapshot)
        .map_err(|error| setup_preflight_error(session.stream(), error))?;
    answer
}

/// Choose the installation's parts before probing their install prerequisites.
pub(super) fn prepare(
    backend: &mut SetupBackend,
    session: &SetupSession,
    request: &mut SetupRequest,
    may_ask: bool,
) -> Result<bool, CkError> {
    if !OWN_APPS_OFFERED || request.choose || !setup::is_bare_setup(request) {
        return Ok(true);
    }
    let current = backend.read_use();
    let previous = current.as_ref().ok().and_then(Option::as_ref);
    let current_parts = backend.installation_parts(previous);
    let mut answer = request.use_for;
    if let Some(flag) = answer {
        if flag == UseFor::OwnApps && current_parts.has_alfonso() {
            if let Some(stream) = session.stream() {
                stream.important(CANNOT_REMOVE);
                return Err(CkError::RenderedExit { exit_code: 1 });
            }
            return Err(CkError::rejected(CANNOT_REMOVE.into()));
        }
        if let Err(error) = &current {
            return Err(CkError::Message(error.clone()));
        }
    } else if may_ask && !request.dry_run && matches!(&current, Ok(None)) {
        if let Some((question, choices)) = use_question(
            request.first_install,
            current_parts.first_install(),
            find_apps,
        ) {
            let Some(picked) = ask(backend, session, question, "use")? else {
                return Ok(false);
            };
            answer = choices.get(picked).copied();
        }
    }
    let mut file = answer.map_or_else(
        || previous.cloned(),
        |answer| Some(previous.cloned().unwrap_or_default().with_use(answer)),
    );
    let mut parts = backend.installation_parts(file.as_ref());
    if let Some(choice) = &mut file {
        if parts.own_apps_only()
            && choice.search_by_meaning().is_none()
            && may_ask
            && !request.dry_run
        {
            if backend.engine_known_unusable() {
                *choice = std::mem::take(choice).with_search(false);
                parts = backend.installation_parts(Some(choice));
            } else if let Some(bytes) = backend.install_download_bytes(Component::Synapse) {
                let (question, answers) =
                    search_question(bytes, setup::own_apps::legacy_small_model());
                let Some(picked) = ask(backend, session, question, "search_by_meaning")? else {
                    return Ok(false);
                };
                *choice = std::mem::take(choice).with_search(answers[picked]);
                parts = backend.installation_parts(Some(choice));
            }
        }
    }
    if let Some(file) = &file {
        if !request.dry_run && Some(file) != previous {
            backend.save_use(file).map_err(CkError::Message)?;
        }
    }
    request.installation_parts = Some(parts);
    Ok(true)
}

pub(in super::super) fn small(request: &SetupRequest) -> bool {
    request
        .installation_parts
        .as_ref()
        .is_some_and(|parts| parts.own_apps_only())
}

#[cfg(test)]
mod tests {
    use super::*;
    use cortexkit_test_support::ScratchDir;
    use std::{ffi::OsString, fs};

    #[test]
    fn setup_use_search_choice_includes_the_rounded_two_model_download() {
        let (new, answers) = search_question(80_000_000, false);
        assert_eq!(
            new.choices,
            ["Install the Local AI Engine (2480 MB)", "Use a small model"]
        );
        assert!(answers[new.selected]);
        assert_eq!(
            new.choice_detail(1),
            ["Best with English text. About 110 MB, loaded with the first search."]
        );

        let (old, answers) = search_question(80_000_000, true);
        assert_eq!(
            old.choices,
            ["Keep it as it is", "Install the Local AI Engine (2480 MB)"]
        );
        assert_eq!(old.body.last().unwrap(), "Your plugin has this already.");
        assert!(!answers[old.selected]);
    }

    #[test]
    fn setup_use_asks_only_with_an_app_and_alfonso_setup_defaults_to_not_now() {
        let home = ScratchDir::new("setup-use-apps");
        let find = || find_in(Some(home.path()), None, None);
        assert!(use_question(false, true, find).is_none());

        let open_code = home.join(".config/opencode");
        fs::create_dir_all(&open_code).unwrap();
        let (question, choices) = use_question(true, true, find).unwrap();
        assert_eq!(question.title, "Use CortexKit in your own OpenCode, too?");
        assert_eq!(question.choices, ["Yes", "Not now"]);
        assert_eq!(choices[question.selected], UseFor::Alfonso);
        assert!(use_question(false, false, find).is_none());

        let pi = home.join("Projekt Größe");
        fs::create_dir_all(&pi).unwrap();
        let (question, _) =
            use_question(false, true, || find_in(Some(home.path()), None, Some(pi))).unwrap();
        assert_eq!(question.choices[1], "In my own OpenCode and Pi.");
    }

    #[test]
    fn setup_use_flag_is_for_bare_setup_only() {
        let parse = |arguments: &[&str]| {
            super::super::parse_setup_command(
                &arguments.iter().map(OsString::from).collect::<Vec<_>>(),
            )
        };
        for (flag, expected) in [
            ("own-apps", UseFor::OwnApps),
            ("alfonso", UseFor::Alfonso),
            ("both", UseFor::Both),
        ] {
            assert_eq!(
                parse(&["--for", flag, "--yes"]).unwrap().use_for,
                Some(expected)
            );
        }
        for args in [
            &["--for"][..],
            &["--for", "unknown"],
            &["--for", "both", "--for", "own-apps"],
            &["--for", "both", "--choose"],
            &["--for", "both", "--uninstall"],
            &["--for", "both", "--with", "aft"],
            &["--for", "both", "aft"],
        ] {
            assert!(parse(args).is_err(), "{args:?}");
        }
    }
}
