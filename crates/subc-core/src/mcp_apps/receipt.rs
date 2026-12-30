use super::{edits, groups::Group, ToolGroupApp};
use crate::setup::own_apps::entries::{file::Target, Refusal};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, future::Future, io, path::Path};

type Fingerprint = Option<[u8; 32]>;

#[derive(Debug)]
pub enum ChangeError<E> {
    App(io::Error),
    Settings(E),
    AppAfterSettings(io::Error),
    SettingsAfterApp(E),
    Receipt(io::Error),
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum Receipt {
    Done {
        entries: edits::Entries,
    },
    AboutTo {
        before: Fingerprint,
        after: Fingerprint,
        old: edits::Entries,
        new: edits::Entries,
    },
}

impl Receipt {
    fn entries(self, current: Fingerprint, app: &ToolGroupApp) -> io::Result<edits::Entries> {
        match self {
            Self::Done { entries } => Ok(entries),
            Self::AboutTo { after, new, .. } if current == after => Ok(new),
            Self::AboutTo { before, old, .. } if current == before => Ok(old),
            Self::AboutTo { old, new, .. } => {
                let keys = old.keys().chain(new.keys()).collect::<BTreeSet<_>>();
                let keys = keys
                    .into_iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .join(", ");
                Err(io::Error::other(format!(
                    "The app's settings changed. CortexKit did not change them. Check {keys} in {}.",
                    match app.replacement {
                        super::Replacement::Deny { .. } => "permissions.deny",
                        _ => "[features]",
                    }
                )))
            }
        }
    }
}

pub async fn change<E, F>(
    app: &ToolGroupApp,
    path: &Path,
    receipt_dir: &Path,
    groups: &BTreeSet<Group>,
    replace: bool,
    settings: impl FnOnce() -> F,
) -> Result<(), ChangeError<E>>
where
    F: Future<Output = Result<(), E>>,
{
    if !replace {
        if let Some(parent) = path.parent() {
            match std::fs::metadata(parent) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    return settings().await.map_err(ChangeError::Settings);
                }
                Err(error) => return Err(ChangeError::App(error)),
                Ok(_) => (),
            }
        }
    }
    let target = Target::open(path, replace).map_err(|why| ChangeError::App(file_error(why)))?;
    let parent = path
        .parent()
        .expect("target has a parent")
        .canonicalize()
        .map_err(ChangeError::App)?;
    let path = parent.join(path.file_name().expect("target has a name"));
    let key = format!(
        "{}-{:x}",
        app.name,
        Sha256::digest(path.as_os_str().as_encoded_bytes())
    );
    private_receipt_dir(receipt_dir).map_err(ChangeError::App)?;
    let lock_path = receipt_dir.join(format!("{key}.lock"));
    let lock_target =
        Target::open(&lock_path, true).map_err(|why| ChangeError::App(file_error(why)))?;
    if matches!(lock_target.current(), Ok(None)) {
        match lock_target
            .stage_private(None, "")
            .and_then(|stage| stage.publish())
        {
            Ok(()) | Err(Refusal::Changed) => (),
            Err(error) => return Err(ChangeError::App(file_error(error))),
        }
    }
    let lock = lock_target
        .current()
        .map_err(|why| ChangeError::App(file_error(why)))?
        .ok_or_else(|| ChangeError::App(file_error(Refusal::Changed)))?;
    lock.try_lock().map_err(|_| {
        ChangeError::App(io::Error::other(
            "Another command is changing these settings. Try again when it is done.",
        ))
    })?;

    let before = target
        .bytes()
        .map_err(|why| ChangeError::App(file_error(why)))?;
    let source = before
        .as_deref()
        .map(std::str::from_utf8)
        .transpose()
        .map_err(|_| ChangeError::App(file_error(Refusal::NotUtf8)))?;
    let receipt_path = receipt_dir.join(format!("{key}.json"));
    let receipt =
        Target::open(&receipt_path, false).map_err(|why| ChangeError::App(file_error(why)))?;
    let saved = receipt
        .bytes()
        .map_err(|why| ChangeError::App(file_error(why)))?;
    let old = match &saved {
        Some(bytes) => serde_json::from_slice::<Receipt>(bytes)
            .map_err(|_| {
                ChangeError::App(io::Error::other(
                    "CortexKit could not read its record of the app's settings.",
                ))
            })?
            .entries(fingerprint(before.as_deref()), app)
            .map_err(ChangeError::App)?,
        None => edits::Entries::new(),
    };
    let mut new = old.clone();
    let next = edits::switched(app, source, groups, replace, &mut new).map_err(ChangeError::App)?;
    let after = next.as_deref().map(str::as_bytes);
    let stage = next
        .as_ref()
        .map(|text| target.stage_private(before.as_deref(), text))
        .transpose()
        .map_err(|why| ChangeError::App(file_error(why)))?;

    let pending = if before.as_deref() != after || old != new {
        let pending = Receipt::AboutTo {
            before: fingerprint(before.as_deref()),
            after: fingerprint(after),
            old: old.clone(),
            new: new.clone(),
        };
        Some(save(&receipt, saved.as_deref(), pending).map_err(ChangeError::App)?)
    } else {
        None
    };

    let publish_app = || stage.map_or(Ok(()), |stage| stage.publish());
    let finish = |entries| {
        pending.as_ref().map_or(Ok(()), |pending| {
            save(
                &receipt,
                Some(pending.as_bytes()),
                Receipt::Done { entries },
            )
            .map(|_| ())
        })
    };
    if replace {
        if let Err(why) = settings().await {
            finish(old).map_err(ChangeError::Receipt)?;
            return Err(ChangeError::Settings(why));
        }
        if let Err(why) = publish_app() {
            if why == Refusal::PublishedNotSynced {
                return Err(ChangeError::Receipt(file_error(why)));
            }
            finish(old).map_err(ChangeError::Receipt)?;
            return Err(ChangeError::AppAfterSettings(file_error(why)));
        }
    } else {
        if let Err(why) = publish_app() {
            if why == Refusal::PublishedNotSynced {
                return Err(ChangeError::Receipt(file_error(why)));
            }
            finish(old).map_err(ChangeError::Receipt)?;
            return Err(ChangeError::App(file_error(why)));
        }
        finish(new).map_err(ChangeError::Receipt)?;
        settings().await.map_err(ChangeError::SettingsAfterApp)?;
        return Ok(());
    }
    finish(new).map_err(ChangeError::Receipt)
}

fn fingerprint(bytes: Option<&[u8]>) -> Fingerprint {
    bytes.map(|bytes| Sha256::digest(bytes).into())
}

fn save(target: &Target<'_>, previous: Option<&[u8]>, receipt: Receipt) -> io::Result<String> {
    let text = serde_json::to_string(&receipt)?;
    target
        .stage_private(previous, &text)
        .and_then(|stage| stage.publish())
        .map_err(file_error)?;
    Ok(text)
}

fn private_receipt_dir(path: &Path) -> io::Result<()> {
    if !path.is_absolute() {
        return Err(io::Error::other(
            "Use a full path for the CortexKit data folder.",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt};
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)?;
        let metadata = std::fs::symlink_metadata(path)?;
        if !metadata.is_dir()
            || metadata.uid() != rustix::process::geteuid().as_raw()
            || metadata.mode() & 0o077 != 0
        {
            return Err(io::Error::other(
                "CortexKit's record folder must be private to your account.",
            ));
        }
        Ok(())
    }
    #[cfg(windows)]
    {
        subc_os::windows_acl::create_missing_private_dirs(path)?;
        subc_os::windows_acl::verify_private_dir(path)
    }
}

fn file_error(error: Refusal) -> io::Error {
    io::Error::other(match error {
        Refusal::Changed => {
            "The app's settings changed after CortexKit read them. Try the command again."
        }
        Refusal::NotRegular | Refusal::Symlink | Refusal::DifferentOwner => {
            "The app's settings must be in a regular file that you own."
        }
        Refusal::NotUtf8 => "The app's settings file must use UTF-8.",
        Refusal::TooLarge => "The app's settings file is too large.",
        Refusal::PublishedNotSynced => {
            "CortexKit saved the app's settings but could not confirm that they reached the disk."
        }
        _ => "CortexKit could not read or write the app's settings file.",
    })
}
