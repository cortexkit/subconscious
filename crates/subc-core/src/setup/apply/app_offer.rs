//! The Alfonso app in a setup that didn't name it: whether to offer it, what the
//! person answered, and whether the last page says how to get it.

use super::*;
use crate::setup::{
    app_glibc::{self, Unmet},
    desktop::Place,
    desktop_computer::{self, Desktop},
    presentation::log,
    prompt::PromptSnapshot,
};
use serde_json::Map;

/// The install manifest's row about an app that isn't installed. It stands under
/// the path where the app would be. Setup removes it when it installs the app,
/// and with the rest of CortexKit.
const KIND: &str = "app-offer";
/// The person said no.
const DECLINED: &str = "declined";
/// The glibc version that the app needs, from the download that couldn't run here.
const NEEDS_GLIBC: &str = "needs_glibc";
const ARCHIVE: &str = "archive_sha256";

/// What a setup can say about an app that isn't installed. Empty where there is
/// nothing to say: the app is there, or can't be on this computer.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
#[doc(hidden)]
pub struct AppOffer {
    /// The size of the download, if setup may offer the app.
    pub offer: Option<u64>,
    /// Said instead of the question where this computer's system is too old.
    pub too_old: Option<String>,
    /// The last page names the command, unless this run installs the app.
    pub installable: bool,
    /// The person asked Setup not to offer this app again.
    pub declined: bool,
}

fn row<'a>(inventory: &'a Inventory, app: &Path) -> Option<&'a Value> {
    inventory.entry_for_path(KIND, app)
}

fn declined(inventory: &Inventory, app: &Path) -> bool {
    row(inventory, app).is_some_and(|row| row[DECLINED] == true)
}

/// Would an automatic setup include the app if a download were listed?
pub(in crate::setup) fn would_offer(inventory: &Inventory) -> Result<bool, String> {
    let place = Place::placement_default()?;
    Ok(!declined(inventory, &place.app) && place.occupied(Some(inventory))?.is_none())
}

/// Note in the open transaction that the app in the archive can't run here, so
/// that the next setup doesn't ask and download it again.
pub(in crate::setup) fn note_too_old(
    inventory: &mut Inventory,
    app: &Path,
    unmet: &Unmet,
    archive_sha256: &str,
) {
    let mut fields = row(inventory, app)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    fields.insert(NEEDS_GLIBC.into(), unmet.needs().to_string().into());
    fields.insert(ARCHIVE.into(), archive_sha256.into());
    forget(inventory, app);
    inventory.record(KIND, app, fields);
}

/// The app was installed, or CortexKit is being removed.
pub(in crate::setup) fn forget(inventory: &mut Inventory, app: &Path) {
    inventory.remove_owned_path(KIND, app);
}

pub(in crate::setup) fn forget_all(inventory: &mut Inventory) {
    for path in inventory.paths_for_kind(KIND) {
        forget(inventory, &path);
    }
}

/// Why the app in the listed archive can't run here, if an earlier setup found
/// that out and the system is still the same. Another archive may need less.
fn known_unmet(inventory: &Inventory, app: &Path, listed: &str) -> Option<Unmet> {
    let row = row(inventory, app)?;
    if !row[ARCHIVE].as_str()?.eq_ignore_ascii_case(listed) {
        return None;
    }
    app_glibc::unmet(app_glibc::Version::parse(row[NEEDS_GLIBC].as_str()?)?)
}

fn decide(
    desktop: Desktop,
    inventory: &Inventory,
    app: &Path,
    archive: &str,
    bytes: u64,
) -> AppOffer {
    if desktop == Desktop::Absent {
        return AppOffer::default();
    }
    if let Some(unmet) = known_unmet(inventory, app, archive) {
        return AppOffer {
            too_old: (desktop == Desktop::Present).then(|| unmet.left_out()),
            ..AppOffer::default()
        };
    }
    let declined = declined(inventory, app);
    AppOffer {
        offer: (desktop == Desktop::Present && !declined).then_some(bytes),
        too_old: None,
        installable: true,
        declined,
    }
}

impl SetupBackend {
    /// Look whether setup may offer the app. It changes nothing, and a look that
    /// fails says nothing about the app.
    #[doc(hidden)]
    pub fn app_offer(&mut self) -> AppOffer {
        self.app_offer_for(false)
    }

    #[doc(hidden)]
    pub fn app_offer_for(&mut self, consented: bool) -> AppOffer {
        self.look_for_app(consented).unwrap_or_else(|error| {
            log(format!(
                "could not look whether Alfonso can be installed: {error}"
            ));
            AppOffer::default()
        })
    }

    fn look_for_app(&mut self, consented: bool) -> Result<AppOffer, String> {
        let app = Component::AlfonsoDesktop;
        if self.artifacts.release_availability(app)? != ReleaseAvailability::Available {
            return Ok(AppOffer::default());
        }
        let place = Place::placement_default()?;
        if components::is_setup_installed(app, &self.paths.binary_home, &self.inventory)
            || place.occupied(Some(&self.inventory))?.is_some()
        {
            return Ok(AppOffer::default());
        }
        let asset = self.artifacts.lookup_app_asset()?;
        let desktop = desktop_computer::look(&mut self.runner);
        let mut offer = decide(
            desktop,
            &self.inventory,
            &place.app,
            &asset.sha256,
            asset.bytes,
        );
        if consented && offer.declined && desktop == Desktop::Present {
            offer.offer = Some(asset.bytes);
            offer.declined = false;
        }
        Ok(offer)
    }

    /// Let other installer commands work while a question is open that comes
    /// before the plan. [`end_question`](Self::end_question) ends it.
    #[doc(hidden)]
    pub fn begin_question(&mut self) -> Result<PromptSnapshot, String> {
        let snapshot = self.prompt_snapshot()?;
        self.inventory.release_lock();
        Ok(snapshot)
    }

    /// Complete an observation that was made before the person chose the app.
    #[doc(hidden)]
    pub fn observe_chosen_app(&mut self, observed: &mut SetupObserved) -> Result<(), String> {
        let app = Component::AlfonsoDesktop;
        let target = self.artifacts.target();
        let index = self.artifacts.cloned_index()?;
        observed.unowned_binaries.insert(
            app,
            components::observe_unowned_binaries(
                app,
                &self.paths.binary_home,
                &self.inventory,
                &index,
                target,
            ),
        );
        Ok(())
    }

    /// Don't offer the app again. Without the note, the next setup only asks once
    /// more, so a failure goes to the log.
    #[doc(hidden)]
    pub fn note_app_declined(&mut self) {
        let mut note = || {
            let app = Place::placement_default()?.app;
            let fields = Map::from_iter([(DECLINED.to_owned(), Value::Bool(true))]);
            self.inventory.persist_retained(KIND, &app, fields)
        };
        if let Err(error) = note() {
            log(format!("could not note that Alfonso was declined: {error}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cortexkit_test_support::ScratchDir;

    #[test]
    fn the_app_is_offered_only_where_a_desktop_is_certain() {
        let root = ScratchDir::new("app-offer-desktop");
        let inventory = Inventory::load(root.join("manifest.json"), "test").unwrap();
        let app = root.join("app");
        let decide = |desktop| decide(desktop, &inventory, &app, "aa", 7);
        assert_eq!(
            decide(Desktop::Present),
            AppOffer {
                offer: Some(7),
                too_old: None,
                installable: true,
                declined: false,
            }
        );
        assert_eq!(
            decide(Desktop::Unknown),
            AppOffer {
                offer: None,
                too_old: None,
                installable: true,
                declined: false,
            }
        );
        assert_eq!(decide(Desktop::Absent), AppOffer::default());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_system_that_is_too_old_is_remembered_for_that_archive() {
        let root = ScratchDir::new("app-offer-too-old");
        let mut inventory = Inventory::load(root.join("manifest.json"), "test").unwrap();
        let app = root.join("app");
        // No glibc is that new.
        let unmet = app_glibc::unmet(app_glibc::Version::parse("9999.1").unwrap()).unwrap();
        note_too_old(&mut inventory, &app, &unmet, "aa");

        let same = decide(Desktop::Present, &inventory, &app, "AA", 7);
        assert_eq!(same.offer, None);
        assert_eq!(same.too_old, Some(unmet.left_out()));
        assert!(!same.installable, "the command would end the same way");
        let other = decide(Desktop::Present, &inventory, &app, "bb", 7);
        assert_eq!((other.offer, other.too_old), (Some(7), None));

        // The system was updated since, so it isn't too old any more.
        let met = Map::from_iter([
            (NEEDS_GLIBC.to_owned(), "2.1".into()),
            (ARCHIVE.to_owned(), "aa".into()),
        ]);
        forget_all(&mut inventory);
        inventory.record(KIND, &app, met);
        assert_eq!(
            decide(Desktop::Present, &inventory, &app, "aa", 7).offer,
            Some(7)
        );
    }

    #[test]
    fn a_no_holds_until_the_note_is_removed() {
        let root = ScratchDir::new("app-offer-declined");
        let manifest = root.join("manifest.json");
        let app = root.join("app");
        let mut inventory =
            Inventory::load_locked(&manifest, "test", "test", std::time::Duration::ZERO).unwrap();
        let fields = Map::from_iter([(DECLINED.to_owned(), Value::Bool(true))]);
        inventory.persist_retained(KIND, &app, fields).unwrap();
        let mut inventory = Inventory::load_snapshot(&manifest, "test").unwrap();
        let answer = decide(Desktop::Present, &inventory, &app, "aa", 7);
        assert_eq!((answer.offer, answer.installable), (None, true));
        forget(&mut inventory, &app);
        let answer = decide(Desktop::Present, &inventory, &app, "aa", 7);
        assert_eq!(answer.offer, Some(7));
    }
}
