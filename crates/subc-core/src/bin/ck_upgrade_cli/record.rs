use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    path::PathBuf,
};

use subc_core::window::{journal::Role, RecordRequest, WindowError, Windows};

use super::CkError;

pub(crate) enum Action {
    Begin {
        title: String,
        owner: u32,
    },
    Current,
    Step {
        id: String,
        owner: u32,
        request: RecordRequest,
    },
    Done {
        id: String,
        owner: u32,
        index: usize,
    },
    End(String),
    /// Delete what earlier updates replaced, once nobody needs it. The service
    /// runs this, so it says nothing.
    CleanUp,
    Finish,
}

pub(super) fn parse(flag: &OsStr, args: &[OsString]) -> Result<Action, CkError> {
    match (flag.to_str(), args) {
        (Some("--record-begin"), [title, flags @ ..]) if !is_flag(title) => {
            let options = Options::parse(flags, &["--owner-pid"])?;
            Ok(Action::Begin {
                title: text(title, "update title")?,
                owner: options.owner()?,
            })
        }
        (Some("--clean-up"), []) => Ok(Action::CleanUp),
        (Some("--finish"), []) => Ok(Action::Finish),
        (Some("--record-current"), []) => Ok(Action::Current),
        (Some("--record-step"), [kind, flags @ ..]) => parse_record(kind, flags),
        (Some("--record-done"), [index, flags @ ..]) => {
            let options = Options::parse(flags, &["--update", "--owner-pid"])?;
            let index = index
                .to_str()
                .and_then(|value| value.parse::<usize>().ok())
                .filter(|index| *index > 0)
                .ok_or_else(|| {
                    CkError::Usage("--record-done requires a positive step index".into())
                })?;
            Ok(Action::Done {
                id: options.id()?,
                owner: options.owner()?,
                index,
            })
        }
        (Some("--record-end"), flags) => {
            Ok(Action::End(Options::parse(flags, &["--update"])?.id()?))
        }
        _ => Err(CkError::Usage(format!(
            "invalid arguments for {}",
            flag.to_string_lossy()
        ))),
    }
}

fn is_flag(arg: &OsStr) -> bool {
    arg.as_encoded_bytes().starts_with(b"-")
}

fn text(arg: &OsStr, name: &str) -> Result<String, CkError> {
    arg.to_str()
        .map(str::to_owned)
        .ok_or_else(|| CkError::Usage(format!("{name} must be UTF-8")))
}

fn parse_record(kind: &OsStr, flags: &[OsString]) -> Result<Action, CkError> {
    let fields: &[&str] = match kind.to_str() {
        Some("file") => &[
            "--update",
            "--owner-pid",
            "--target",
            "--new",
            "--remove",
            "--module",
            "--role",
        ],
        Some("bundle") => &["--update", "--owner-pid", "--target", "--new"],
        Some("store") => &[
            "--update",
            "--owner-pid",
            "--store",
            "--snapshot",
            "--module",
        ],
        Some("activation") => &["--update", "--owner-pid", "--target"],
        _ => {
            return Err(CkError::Usage(
                "--record-step needs file, bundle, store or activation".into(),
            ))
        }
    };
    let options = Options::parse(flags, fields)?;
    let (id, owner) = (options.id()?, options.owner()?);
    let request = match kind.to_str() {
        Some("file") => {
            let new = match (options.get("--new"), options.get("--remove").is_some()) {
                (Some(path), false) => Some(PathBuf::from(path)),
                (None, true) => None,
                _ => {
                    return Err(CkError::Usage(
                        "record file needs exactly one of --new or --remove".into(),
                    ))
                }
            };
            let module = options
                .get("--module")
                .map(|arg| text(arg, "--module"))
                .transpose()?;
            let role = match options.get("--role") {
                None => None,
                Some(arg) if arg == "binary" => Some(Role::Binary),
                Some(arg) if arg == "format-map" => Some(Role::FormatMap),
                Some(_) => {
                    return Err(CkError::Usage("--role must be binary or format-map".into()))
                }
            };
            RecordRequest::File {
                target: options.required("--target")?.into(),
                new,
                module,
                role,
            }
        }
        Some("bundle") => RecordRequest::Bundle {
            target: options.required("--target")?.into(),
            new: options.required("--new")?.into(),
        },
        Some("store") => RecordRequest::Store {
            store: options.required("--store")?.into(),
            snapshot: options.required("--snapshot")?.into(),
            module: text(options.required("--module")?, "--module")?,
        },
        Some("activation") => RecordRequest::Activation {
            target: text(options.required("--target")?, "--target")?,
        },
        _ => unreachable!("checked record kind"),
    };
    Ok(Action::Step { id, owner, request })
}

struct Options<'a>(BTreeMap<&'a str, &'a OsStr>);

impl<'a> Options<'a> {
    fn parse(args: &'a [OsString], allowed: &[&str]) -> Result<Self, CkError> {
        let mut values = BTreeMap::new();
        let mut args = args.iter().map(OsString::as_os_str);
        while let Some(arg) = args.next() {
            let flag = arg
                .to_str()
                .filter(|flag| allowed.contains(flag))
                .ok_or_else(|| CkError::Usage(format!("unexpected argument {arg:?}")))?;
            let value = if flag == "--remove" {
                OsStr::new("")
            } else {
                args.next()
                    .filter(|value| !is_flag(value))
                    .ok_or_else(|| CkError::Usage(format!("{flag} requires a value")))?
            };
            if values.insert(flag, value).is_some() {
                return Err(CkError::Usage(format!("{flag} may only be given once")));
            }
        }
        Ok(Self(values))
    }

    fn get(&self, name: &str) -> Option<&'a OsStr> {
        self.0.get(name).copied()
    }

    fn required(&self, name: &str) -> Result<&'a OsStr, CkError> {
        self.get(name)
            .ok_or_else(|| CkError::Usage(format!("{name} is required")))
    }

    fn id(&self) -> Result<String, CkError> {
        text(self.required("--update")?, "--update")
    }

    fn owner(&self) -> Result<u32, CkError> {
        self.required("--owner-pid")?
            .to_str()
            .and_then(|pid| pid.parse::<u32>().ok())
            .filter(|pid| *pid > 0)
            .ok_or_else(|| CkError::Usage("--owner-pid must be a positive process id".into()))
    }
}

pub(crate) async fn run(action: Action, connection: Option<PathBuf>) -> Result<(), CkError> {
    if matches!(action, Action::Finish) {
        use subc_core::setup::upgrade_chrome::{finish, Finish};

        let result = tokio::task::spawn_blocking(finish)
            .await
            .unwrap_or_else(|error| Finish::Failed {
                error: error.to_string(),
            });
        println!("{}", serde_json::json!(result));
        return if matches!(result, Finish::Failed { .. }) {
            Err(CkError::StackWindowExit { exit_code: 1 })
        } else {
            Ok(())
        };
    }
    tokio::task::spawn_blocking(move || execute(action, connection))
        .await
        .map_err(|error| {
            CkError::Message(format!("update recording command did not finish: {error}"))
        })?
}

fn execute(action: Action, connection: Option<PathBuf>) -> Result<(), CkError> {
    if matches!(action, Action::CleanUp) {
        let journals = subc_core::setup::update_run::clean_invalid_ids();
        // Unlike a record, this doesn't need an installation.
        return Windows::clean_up(connection.as_deref())
            .and(journals)
            .map_err(CkError::Message);
    }
    let windows = Windows::discover(connection.as_deref()).map_err(window_error)?;
    match action {
        Action::Begin { title, owner } => {
            println!(
                "{}",
                windows.record_begin(&title, owner).map_err(window_error)?
            );
        }
        Action::Current => match windows.record_current().map_err(window_error)? {
            Some(id) => println!("{id}"),
            None => return Err(CkError::StackWindowExit { exit_code: 3 }),
        },
        Action::Step { id, owner, request } => {
            println!(
                "{}",
                windows
                    .record_step(&id, owner, request)
                    .map_err(window_error)?
            );
        }
        Action::Done { id, owner, index } => windows
            .record_done(&id, owner, index)
            .map_err(window_error)?,
        Action::End(id) => windows.record_end(&id).map_err(window_error)?,
        Action::CleanUp | Action::Finish => unreachable!("handled without opening windows"),
    }
    Ok(())
}

fn window_error(error: WindowError) -> CkError {
    if error.exit == 2 {
        CkError::Usage(error.message)
    } else {
        CkError::Message(error.message)
    }
}
