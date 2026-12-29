//! The service's own part of an update without a restart: the approval comes
//! before the new program is placed, and the hand-over after it.

use super::*;
use crate::setup::{
    in_place::{self, Asked, Candidate, Ended, InPlaceService, RunningService},
    owner_control::PromptEvent,
    runtime::{self, CommandRunner, RuntimePlatform},
};

#[derive(Default)]
pub(super) struct InPlace {
    service: Option<Box<dyn InPlaceService>>,
    approved: Option<in_place::Approved>,
    stopped: Option<Stopped>,
    /// The new service took the running modules over.
    replaced: bool,
    process_type: Option<ProcessType>,
}

struct ProcessType {
    path: PathBuf,
    old: String,
    new: String,
}

impl ProcessType {
    fn pending(
        platform: RuntimePlatform,
        paths: &runtime::RuntimePaths,
        inventory: &Inventory,
    ) -> Option<Self> {
        if platform != RuntimePlatform::Macos {
            return None;
        }
        let current = fs::read_to_string(&paths.definition).ok()?;
        let owned = inventory.entry_for_path("runtime-definition", &paths.definition)?;
        let (old, new) = runtime::macos_process_type_templates(paths, &current).ok()?;
        (current == old && runtime::definition_trusted(platform, paths, owned, &current)).then(
            || Self {
                path: paths.definition.clone(),
                old,
                new,
            },
        )
    }

    fn publish(self, inventory: &mut Inventory) -> Result<(), String> {
        let platform = RuntimePlatform::Macos;
        let semantics = crate::setup::definition::canonical(platform, &self.new)?;
        let transaction = inventory
            .transaction()
            .ok_or("upgrade has no install transaction")?;
        if crate::setup::install_journal::files::replace_optional(
            transaction.journal(),
            &self.path,
            &self.old,
            &self.new,
        )? {
            inventory.update_owned_string(
                "runtime-definition",
                &self.path,
                "definition_semantics",
                semantics,
            )?;
        }
        Ok(())
    }
}

#[derive(PartialEq, Eq)]
enum Stopped {
    NotConfirmed,
    Unknown,
}

impl InPlace {
    pub(super) fn not_confirmed(&self) -> bool {
        self.stopped == Some(Stopped::NotConfirmed)
    }

    pub(super) fn unknown(&self) -> bool {
        self.stopped == Some(Stopped::Unknown)
    }
}

const NOT_CONFIRMED: &str =
    "The running service wasn't replaced, because nobody confirmed that it's you.";
const UNKNOWN: &str = "The service didn't say whether its new version took over, and nothing was started beside it. Run ck upgrade again; it finds out and finishes the update.";

impl SystemUpgradeBackend {
    /// Without a connection, the service is restarted as before.
    #[doc(hidden)]
    pub fn set_in_place(&mut self, service: Option<Box<dyn InPlaceService>>) {
        self.in_place.service = service;
    }

    /// Get the approval for the new service program, if it can take over while
    /// the service runs. An error means that the person didn't confirm it.
    pub(super) fn prepare_in_place(
        &mut self,
        destination: &Path,
        candidate: &Path,
    ) -> Result<(), String> {
        let Some(mut service) = self.in_place.service.take() else {
            return Ok(());
        };
        let sha256 = sha256_file(candidate)?;
        let paths = self.runtime_paths();
        let blocker = paths
            .as_ref()
            .map_err(Clone::clone)
            .and_then(|paths| {
                self.in_place_blocker(service.running().as_ref(), destination, &sha256, paths)
            })
            .unwrap_or_else(Some);
        if let Some(blocker) = blocker {
            crate::setup::presentation::log(format!("the service will be restarted: {blocker}"));
            return Ok(());
        }
        let process_type = paths.ok().and_then(|paths| {
            ProcessType::pending(RuntimePlatform::current(), &paths, &self.inventory)
        });
        let mut ask = || in_place::prepare(&mut *service, &sha256);
        let asked = match &self.module_control {
            Some(control) => control.asking(ask, |asked| match asked {
                Asked::NotConfirmed => PromptEvent::NotApproved,
                // The person's yes to the update itself still stands.
                Asked::NotPossible | Asked::Approved(_) => PromptEvent::Approved,
            }),
            None => ask(),
        };
        match asked {
            Asked::Approved(approved) => {
                self.in_place.approved = Some(approved);
                self.in_place.service = Some(service);
                self.in_place.process_type = process_type;
                Ok(())
            }
            Asked::NotPossible => Ok(()),
            Asked::NotConfirmed => {
                self.in_place.stopped = Some(Stopped::NotConfirmed);
                Err(NOT_CONFIRMED.into())
            }
        }
    }

    fn in_place_blocker(
        &mut self,
        running: Option<&RunningService>,
        destination: &Path,
        sha256: &str,
        paths: &runtime::RuntimePaths,
    ) -> Result<Option<String>, String> {
        let daemon = self
            .targets
            .values()
            .find(|item| item.target.is_daemon())
            .ok_or("the service isn't installed")?;
        let version = self.expected_version(daemon.target)?.to_owned();
        let moves_messages = self
            .core_cut
            .nats
            .as_ref()
            .is_some_and(crate::setup::nats_migration::Migration::needs_rewrite);
        let place = Place {
            platform: RuntimePlatform::current(),
            lifecycle: self.lifecycle(),
            paths: paths.clone(),
            inventory: &self.inventory,
            destination,
            moves_messages,
        };
        place.blocker(running, &version, sha256, &mut self.runner)
    }

    /// Whether the running service has become the new version. `false` means
    /// that it has to be restarted now.
    pub(super) fn replace_in_place(&mut self) -> Result<bool, String> {
        let (Some(mut service), Some(approved)) =
            (self.in_place.service.take(), self.in_place.approved.take())
        else {
            return Ok(false);
        };
        #[cfg(feature = "test-support")]
        crate::setup::install_journal::crash_hook("service-placed");
        self.daemon_restarted_after = Some(SystemTime::now());
        let runner = &mut self.runner;
        let ended = in_place::hand_over(&mut *service, approved, || {
            in_place::service_is_down(runner)
        });
        match ended {
            Ended::Done => {
                self.in_place.replaced = true;
                if let Some(policy) = self.in_place.process_type.take() {
                    policy.publish(&mut self.inventory)?;
                }
                Ok(true)
            }
            Ended::Restart => Ok(false),
            Ended::NotConfirmed => {
                self.in_place.stopped = Some(Stopped::NotConfirmed);
                Err(NOT_CONFIRMED.into())
            }
            Ended::Unknown => {
                self.in_place.stopped = Some(Stopped::Unknown);
                Err(UNKNOWN.into())
            }
        }
    }

    /// A start of the service brings the message servers of its own release
    /// with it. A hand-over keeps the old ones.
    pub(super) fn restart_message_servers(&mut self) {
        let Some(control) = self
            .module_control
            .as_ref()
            .filter(|_| std::mem::take(&mut self.in_place.replaced))
        else {
            return;
        };
        let placed = ["ck-nats-server", "ck-nats-engine"]
            .into_iter()
            .filter(|program| self.activated_inodes.contains_key(*program));
        in_place::restart_carried(control, placed);
    }
}

/// What the installation says about a hand-over.
struct Place<'a> {
    platform: RuntimePlatform,
    lifecycle: crate::setup::protected::Lifecycle,
    paths: crate::setup::runtime::RuntimePaths,
    inventory: &'a Inventory,
    /// Where the service program lies now.
    destination: &'a Path,
    /// The message server's settings change with this version, and a service
    /// reads those only at a real start.
    moves_messages: bool,
}

impl Place<'_> {
    fn blocker(
        &self,
        running: Option<&RunningService>,
        version: &str,
        sha256: &str,
        runner: &mut impl CommandRunner,
    ) -> Result<Option<String>, String> {
        // On macOS an old installation has the program outside an app bundle,
        // and its update moves it.
        let destination = if self.platform == RuntimePlatform::Macos {
            self.paths.daemon.as_path()
        } else {
            self.destination
        };
        let candidate = Candidate {
            sha256,
            newer: Some(version),
            destination,
        };
        if let Some(why) = in_place::why_not(running, &candidate) {
            return Ok(Some(why));
        }
        if self.moves_messages {
            return Ok(Some("the message server's settings change".into()));
        }
        let stays = in_place::definition_stays(
            self.platform,
            self.lifecycle,
            &self.paths,
            self.inventory,
            runner,
        )?;
        Ok((!stays).then(|| "the service manager needs another definition of the service".into()))
    }
}

/// Whether `ck upgrade` would replace the service without stopping it, for the
/// review. It asks the same questions as the update itself.
#[doc(hidden)]
pub fn replaces_service_in_place(
    plan: &crate::setup::UpgradePlan,
    discovered: &[ManagedUpgradeTarget],
    index: &ReleaseIndex,
    connection: Option<&Path>,
    service: Option<Box<dyn InPlaceService>>,
) -> bool {
    let restarts = plan.operations.iter().any(|operation| {
        matches!(
            operation,
            crate::setup::UpgradeOperation::RestartDaemonViaServiceManager { .. }
        )
    });
    let Some(mut service) = service.filter(|_| restarts) else {
        return false;
    };
    let mut blocker = || -> Result<Option<String>, String> {
        let daemon = discovered
            .iter()
            .find(|item| item.target.is_daemon())
            .ok_or("the service isn't installed")?;
        let core = index
            .components
            .get(Component::Core.label())
            .ok_or("the release list has no service")?;
        let version = core
            .version
            .as_deref()
            .ok_or("the service has no version")?;
        let sha256 = core
            .assets
            .get(components::host_alpha_target().label())
            .and_then(|assets| assets.get(daemon.target.binary))
            .and_then(|asset| asset.executable_sha256.as_deref())
            .ok_or("the release list doesn't name the service program")?;
        let inventory = load_current_inventory()?;
        let root = load_current_inventory_root()?;
        let platform = RuntimePlatform::current();
        let paths = crate::setup::runtime::session_runtime_paths(
            platform,
            &root.join("bin"),
            &crate::setup::apply::user_home()?,
        )?;
        let home = crate::setup::daemon_bundle::binary_home(&daemon.destination)?;
        let connection = connection.map_or_else(
            subc_daemon::bootstrap::connection_file_path,
            Path::to_path_buf,
        );
        let moves_messages = crate::setup::nats_migration::Migration::capture(
            &upgrade_config_path(&inventory),
            &home,
            &connection,
            &inventory,
        )?
        .is_some_and(|migration| migration.needs_rewrite());
        let runner = &mut crate::setup::runtime::SystemCommandRunner;
        let lifecycle = crate::setup::protected::Decision::read(&root, platform, &paths, runner)?;
        Place {
            platform,
            lifecycle: lifecycle.lifecycle(),
            paths,
            inventory: &inventory,
            destination: &daemon.destination,
            moves_messages,
        }
        .blocker(service.running().as_ref(), version, sha256, runner)
    };
    match blocker() {
        Ok(None) => true,
        Ok(Some(why)) | Err(why) => {
            tracing::debug!(%why, "the update restarts the service");
            false
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::setup::in_place::{HandOver, Refused};
    use crate::setup::{model::RuntimeState, protected::Lifecycle, runtime::CommandResult};

    struct Launchd;

    impl CommandRunner for Launchd {
        fn run(&mut self, command: &str, args: &[String]) -> Result<CommandResult, String> {
            assert_eq!(command, "launchctl");
            assert_eq!(args[0], "print", "the running job must not be reloaded");
            Ok(CommandResult {
                success: true,
                stdout: "state = running".into(),
                ..Default::default()
            })
        }
    }

    struct Exchange {
        path: PathBuf,
        old: String,
    }

    impl InPlaceService for Exchange {
        fn running(&mut self) -> Option<RunningService> {
            unreachable!("eligibility was checked before approval")
        }

        fn prepare(&mut self, _: &str) -> Result<(), Refused> {
            Ok(())
        }

        fn commit(&mut self) -> HandOver {
            assert_eq!(fs::read_to_string(&self.path).unwrap(), self.old);
            HandOver::Replaced
        }

        fn look_again(&mut self) -> HandOver {
            unreachable!("the exchange completed")
        }
    }

    #[test]
    fn macos_process_type_upgrade_keeps_the_live_job_and_journals_the_plist() {
        let root = super::super::tests::fixture_dir("launch-policy-upgrade");
        let platform = RuntimePlatform::Macos;
        let paths = runtime::runtime_paths(platform, &root.join("bin"), root.path());
        let target = super::super::tests::upgrade_target("ck-subc");
        let mut backend = super::super::tests::managed_backend(root.path(), target, &paths.daemon);
        backend.runner = Box::new(Launchd);
        let (old, new) = runtime::macos_process_type_templates(&paths, "").unwrap();
        assert!(new.contains("<key>ProcessType</key><string>Interactive</string>"));
        fs::create_dir_all(paths.definition.parent().unwrap()).unwrap();
        fs::write(&paths.definition, &old).unwrap();
        backend
            .inventory
            .record("runtime-definition", &paths.definition, Default::default());
        backend.inventory.save().unwrap();
        let mut runner = Launchd;
        assert_eq!(
            runtime::definition_state(
                platform,
                &paths,
                runtime::RuntimeStatus {
                    registered: true,
                    live: true,
                },
                &mut runner,
                &backend.inventory
            )
            .unwrap(),
            RuntimeState::Correct
        );
        let place = Place {
            platform,
            lifecycle: Lifecycle::Normal,
            paths: paths.clone(),
            inventory: &backend.inventory,
            destination: &paths.daemon,
            moves_messages: false,
        };
        let running = RunningService {
            executable: paths.daemon.clone(),
            core_version: "0.1.0".into(),
            executable_sha256: "old".into(),
            takes_releases: true,
            replaced_sha256: None,
        };
        assert!(place
            .blocker(Some(&running), "0.2.0", "new", &mut runner)
            .unwrap()
            .is_none());
        fs::write(&paths.definition, old.replace("<true/>", "<false/>")).unwrap();
        assert!(place
            .blocker(Some(&running), "0.2.0", "new", &mut runner)
            .unwrap()
            .is_some());
        fs::write(&paths.definition, &old).unwrap();

        backend.inventory.start_transaction().unwrap();
        let mut service = Box::new(Exchange {
            path: paths.definition.clone(),
            old: old.clone(),
        });
        let Asked::Approved(approval) = in_place::prepare(&mut *service, "new") else {
            panic!("the service did not approve the exchange");
        };
        backend.in_place.approved = Some(approval);
        backend.in_place.service = Some(service);
        backend.in_place.process_type = ProcessType::pending(platform, &paths, &backend.inventory);
        assert!(backend
            .restart_daemon_via_service_manager(Duration::from_secs(30))
            .unwrap()
            .contains("without stopping"));
        assert_eq!(fs::read_to_string(&paths.definition).unwrap(), new);
        let row = backend
            .inventory
            .entry_for_path("runtime-definition", &paths.definition)
            .unwrap();
        assert!(row["definition_semantics"]
            .as_str()
            .unwrap()
            .contains("Interactive"));

        // An interrupted install rolls the file back and leaves the ownership
        // row at the pre-update value.
        backend
            .inventory
            .undo_transaction(&mut crate::setup::install_journal::bootstrap::FileRecovery)
            .unwrap();
        assert_eq!(fs::read_to_string(&paths.definition).unwrap(), old);
        let row = backend
            .inventory
            .entry_for_path("runtime-definition", &paths.definition)
            .unwrap();
        assert!(row.get("definition_semantics").is_none());
    }
}
