//! Observe live user files without holding a module gate or the runtime owner.

use super::*;
use crate::config_gate::{
    capture::{SettingsCapture, UserFileMetadata},
    review::expected_fields,
    settings_fingerprint::ReadVersion,
    Transition,
};
use std::path::Path;
use std::sync::{Arc, Weak};
use subc_config::Digest;

pub(crate) const USER_FILE_POLL_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Default)]
pub(crate) struct UserFileWatch {
    // The outer None means no successful observation yet; the inner None is absence.
    metadata: Option<Option<UserFileMetadata>>,
    version: Option<ReadVersion>,
    served: Option<Arc<ConfigView>>,
    refused: Option<Arc<()>>,
    restart: Option<UnstampedRestart>,
    // Only the active connection is watched. Its replacement starts a new watch.
    restarting: Weak<()>,
}

impl UserFileWatch {
    pub(crate) fn take_restart(&mut self) -> Option<UnstampedRestart> {
        self.restart.take()
    }

    fn stop(&mut self) -> UserFilePoll {
        // A temporary loss of authority must not release a queued command.
        self.metadata = None;
        self.version = None;
        self.served = None;
        self.refused = None;
        self.restart = None;
        UserFilePoll::Stopped
    }
}

/// A refused `config.get` on a connection that has no served view. Without a
/// view there is nothing to compare the file with, so this record is what tells
/// the poll that the module still waits for its settings.
#[derive(Default)]
pub(in crate::config_gate) struct RefusedGet {
    // Each refusal gets its own identity, so the poll looks at the file again
    // even when it already saw the same file before the refusal.
    id: Arc<()>,
    // The module was told that its settings can be read. Cleared when a later
    // poll finds that they can't.
    hinted: bool,
}

fn same_arc<T>(before: Option<&Arc<T>>, after: Option<&Arc<T>>) -> bool {
    match (before, after) {
        (Some(before), Some(after)) => Arc::ptr_eq(before, after),
        (None, None) => true,
        _ => false,
    }
}

#[derive(Debug)]
pub(crate) struct UnstampedRestart {
    pub(crate) connection: ConnectionId,
    pub(crate) fields: Vec<String>,
    incarnation: Arc<()>,
    // The watch uses this token to suppress further settings delivery while the
    // command is queued or draining. The replacement will read the latest file.
    _reservation: Arc<()>,
}

/// What one poll of a connection's declared user file found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UserFilePoll {
    /// The file is not watched: the store is not unstamped, an authority exit
    /// is pending, or the connection has no matching declaration.
    Stopped,
    /// The file's metadata, the served view and the refused `config.get` match
    /// the last observation.
    Unchanged,
    /// Something differed from the last observation, or it could not be
    /// compared. The file stays watched.
    Observed,
}

impl RuntimeOwner {
    pub(crate) fn unstamped_restart_current(
        &self,
        module: &str,
        request: &UnstampedRestart,
    ) -> Result<bool> {
        let state = self.lock()?;
        Ok(
            state.store.loaded_admission_state().0 == StoreState::Unstamped
                && state.authority_exit.is_none()
                && Arc::ptr_eq(&state.authority_incarnation, &request.incarnation)
                && state
                    .declarations
                    .get(&request.connection)
                    .is_some_and(|(id, _)| id == module),
        )
    }

    pub(super) fn log_user_file_observations(&self, captured: &SettingsCapture) {
        for (module, accepted) in &captured.configuration.modules {
            self.log_user_file_observation(module, &accepted.file.path, None);
        }
        for (module, digest) in &captured.refused_file_digests {
            let error = &captured.file_errors[module];
            if let Some(path) = &error.path {
                self.log_user_file_observation(
                    module,
                    Path::new(path),
                    Some((digest, &error.code, &error.message)),
                );
            }
        }
    }

    fn log_user_file_observation(
        &self,
        module: &str,
        path: &Path,
        refusal: Option<(&Digest, &str, &str)>,
    ) {
        // Each module has one canonical user settings path. Sharing
        // the digest across observers also avoids repeat logs on reconnect.
        let Ok(mut refused) = self.user_file_refusals.lock() else {
            return;
        };
        match refusal {
            Some((digest, code, reason)) if refused.get(module) != Some(digest) => {
                refused.insert(module.to_owned(), digest.clone());
                tracing::warn!(module_id = %module, path = %path.display(), %code, %reason,
                    "user settings file refused");
            }
            None if refused.remove(module).is_some() => {
                tracing::info!(module_id = %module, path = %path.display(),
                    "user settings file accepted after refusal");
            }
            _ => {}
        }
    }

    /// Remember that `connection` asked for its settings and was refused. A
    /// connection with a served view needs no record: the poll compares the file
    /// with that view.
    pub(super) fn record_refused_get(
        &self,
        state: &mut OwnerState,
        connection: ConnectionId,
        module: &str,
    ) {
        if state.store.loaded_admission_state().0 == StoreState::Unstamped
            && state
                .declarations
                .get(&connection)
                .is_some_and(|(id, _)| id == module)
            && !state.delivery.unstamped_views.contains_key(&connection)
        {
            state
                .delivery
                .refused_gets
                .insert(connection, RefusedGet::default());
        }
    }

    /// The settings can't be read any more after the module was told they can.
    /// Forget the last observation too: a file can become readable again with
    /// exactly the metadata it had before.
    fn rearm_refused_get(&self, connection: ConnectionId, watch: &mut UserFileWatch) -> Result<()> {
        watch.metadata = None;
        watch.version = None;
        if let Some(refused) = self.lock()?.delivery.refused_gets.get_mut(&connection) {
            refused.hinted = false;
        }
        Ok(())
    }

    /// Called on a blocking worker, before acquiring the module's delivery gate.
    /// Anything but `Stopped` means the connection still needs an unstamped
    /// polling timer. An unchanged file costs one plain read of the owner's state and a
    /// metadata check. It takes no `OwnerGuard` (whose drop rebuilds the admission
    /// snapshot and wakes the delivery worker) and publishes nothing.
    pub(crate) fn poll_user_file(
        &self,
        connection: ConnectionId,
        module: &str,
        watch: &mut UserFileWatch,
    ) -> Result<UserFilePoll> {
        let (declaration, served, refused, hinted, incarnation) = {
            // Only read here. Queued disconnects are not applied, so a closed
            // connection's declaration may still be seen; the guarded recheck
            // below runs before any hint is queued.
            crate::forwarding::assert_forwarding_unlocked("the configuration owner's state");
            let turn = self.turn();
            let state = self.inner.lock().map_err(|_| {
                GateError::new("config_unavailable", "configuration owner lock is poisoned")
            })?;
            drop(turn);
            if state.store.loaded_admission_state().0 != StoreState::Unstamped
                || state.authority_exit.is_some()
            {
                return Ok(watch.stop());
            }
            let Some((_, declaration)) = state
                .declarations
                .get(&connection)
                .filter(|(id, _)| id == module)
            else {
                return Ok(watch.stop());
            };
            let refused = state.delivery.refused_gets.get(&connection);
            (
                declaration.clone(),
                state.delivery.unstamped_views.get(&connection).cloned(),
                refused.map(|refused| refused.id.clone()),
                refused.is_some_and(|refused| refused.hinted),
                state.authority_incarnation.clone(),
            )
        };
        let path = Path::new(&declaration.user_file);
        let same_request = same_arc(watch.served.as_ref(), served.as_ref())
            && same_arc(watch.refused.as_ref(), refused.as_ref());
        if same_request
            && watch
                .version
                .as_ref()
                .is_some_and(|version| version.matches(path))
        {
            return Ok(UserFilePoll::Unchanged);
        }
        let (metadata, version) = ReadVersion::observe(path, || UserFileMetadata::read(path));
        let unreadable = match &metadata {
            Ok(metadata) => metadata
                .as_ref()
                .is_some_and(|metadata| !metadata.has_content_digest()),
            Err(_) => true,
        };
        if unreadable && hinted {
            self.rearm_refused_get(connection, watch)?;
        }
        let metadata = metadata?;
        if unreadable {
            return Ok(UserFilePoll::Observed);
        }
        if watch.metadata.as_ref() == Some(&metadata) && same_request {
            watch.version = version;
            return Ok(UserFilePoll::Unchanged);
        }
        let declarations =
            BTreeMap::from([(module.to_owned(), ConfigDeclareRequest::clone(&declaration))]);
        let captured = self
            .capturer
            .capture_module_settings(&declarations, &BTreeSet::from([module.to_owned()]))
            .and_then(|mut captured| {
                captured.modules.remove(module).ok_or_else(|| {
                    GateError::new("config_gated", "module declaration is unavailable")
                })
            })
            .map(|mut captured| {
                let schema = crate::config_gate::project_layers::ProjectLayerSchema::new(
                    captured.schema.clone(),
                );
                captured.view = schema.for_module(module, captured.view);
                captured
            });
        if hinted
            && captured
                .as_ref()
                .is_err_and(|error| !error.is_capture_race())
        {
            self.rearm_refused_get(connection, watch)?;
        }
        let refusal = match &captured {
            Ok(_) => None,
            Err(error) => {
                let Some(digest) = error
                    .settings_file
                    .as_ref()
                    .and_then(|file| file.content_digest.as_ref())
                else {
                    return Err(error.clone());
                };
                if metadata.as_ref().and_then(UserFileMetadata::content_digest) != Some(digest) {
                    return Ok(UserFilePoll::Observed);
                }
                Some((digest, error.code.as_str(), error.detail.as_str()))
            }
        };
        // Do not cache a fingerprint for bytes read across an atomic replacement.
        if UserFileMetadata::read(path)? != metadata {
            return Ok(UserFilePoll::Observed);
        }
        let change = captured
            .as_ref()
            .ok()
            .zip(served.as_deref())
            .filter(|(captured, served)| &captured.view != *served);
        let mut restart_fields = Vec::new();
        let mut strongest = Transition::Live;
        if let Some((captured, served)) = change {
            // A connection declares once, so both views use the same schema.
            // A field this daemon cannot classify (an apply policy newer than
            // it) keeps the plain change notice: the module still gets its new
            // values the way it did before restarts existed, instead of the
            // edit never being delivered.
            let classified = expected_fields(
                module,
                &captured.schema,
                Some(served),
                Some(&captured.schema),
                &captured.view,
            )
            .and_then(|fields| {
                fields
                    .into_iter()
                    .map(|(path, field)| Ok((path, Transition::from_apply(field.apply)?)))
                    .collect::<Result<Vec<_>>>()
            });
            match classified {
                Ok(fields) => {
                    for (path, transition) in fields {
                        strongest = strongest.max(transition);
                        if transition == Transition::ModuleRestart {
                            restart_fields.push(path);
                        }
                    }
                }
                Err(error) => {
                    tracing::warn!(module_id=%module, code=%error.code, "settings change could not be classified; sending it as a plain change");
                }
            }
        }
        let mut state = self.lock()?;
        if state.store.loaded_admission_state().0 != StoreState::Unstamped
            || state.authority_exit.is_some()
            || !std::sync::Arc::ptr_eq(&incarnation, &state.authority_incarnation)
            || !state
                .declarations
                .get(&connection)
                .is_some_and(|(id, declared)| {
                    id == module && same_declaration(declared, &declaration)
                })
        {
            return Ok(watch.stop());
        }
        let current = state.delivery.refused_gets.get(&connection);
        if !same_arc(
            served.as_ref(),
            state.delivery.unstamped_views.get(&connection),
        ) || !same_arc(refused.as_ref(), current.map(|refused| &refused.id))
        {
            // A config.get completed during the capture. Retry against the view
            // it recorded as delivered, or against its refusal.
            return Ok(UserFilePoll::Observed);
        }
        watch.metadata = Some(metadata);
        watch.version = version;
        // Nothing was delivered yet, so there is no value a restart could be
        // needed for: this is always a plain change notice.
        let readable_again = captured.is_ok() && current.is_some_and(|refused| !refused.hinted);
        watch.served = served.clone();
        watch.refused = refused;
        self.log_user_file_observation(module, path, refusal);
        if (change.is_some() || readable_again) && watch.restarting.strong_count() == 0 {
            if strongest == Transition::ModuleRestart {
                let reservation = Arc::new(());
                watch.restarting = Arc::downgrade(&reservation);
                watch.restart = Some(UnstampedRestart {
                    connection,
                    fields: restart_fields,
                    incarnation,
                    _reservation: reservation,
                });
                state.unstamp_hints.remove(&connection);
            } else {
                state.unstamp_hints.insert(connection);
                if let Some(refused) = state.delivery.refused_gets.get_mut(&connection) {
                    refused.hinted = true;
                }
                self.notify_delivery_changed();
            }
        }
        Ok(UserFilePoll::Observed)
    }
}
