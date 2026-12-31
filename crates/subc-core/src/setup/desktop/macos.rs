use super::{bundle, owns_binary, Place};
use crate::setup::{
    desktop_computer::{self, Desktop},
    inventory::Inventory,
    runtime::{CommandRunner, SystemCommandRunner},
};
use rustix::{fs::Access, process::getegid};
use std::{
    fs, io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

const DECLINED: &str = "alfonso-applications-declined";
const HOME_INSTEAD: &str = "Alfonso is in the Applications folder of your home folder, because the Mac's own one needs an administrator's password. To move it there later, run `ck setup alfonso-desktop`.";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SystemPlace {
    Vacant,
    Empty,
    Ours,
    SameAccount,
    OtherAccount,
    Foreign,
}

fn inspect(
    place: &Place,
    inventory: Option<&Inventory>,
    runner: &mut impl CommandRunner,
) -> Result<SystemPlace, String> {
    inspect_for(place, inventory, runner, subc_os::effective_uid())
}

fn inspect_for(
    place: &Place,
    inventory: Option<&Inventory>,
    runner: &mut impl CommandRunner,
    uid: u32,
) -> Result<SystemPlace, String> {
    let folder = place.folder();
    let metadata = match fs::symlink_metadata(folder) {
        Ok(info) if info.is_dir() => info,
        Ok(_) => return Ok(SystemPlace::Foreign),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(SystemPlace::Vacant),
        Err(error) => return Err(format!("could not inspect {}: {error}", folder.display())),
    };
    if metadata.uid() == uid {
        if inventory.is_some_and(|inventory| owns_binary(inventory, &place.app)) {
            return Ok(SystemPlace::Ours);
        }
        if fs::read_dir(folder).is_ok_and(|mut entries| entries.next().is_none()) {
            return Ok(SystemPlace::Empty);
        }
    }
    if bundle::verify_bundle(folder, runner).is_err() {
        return Ok(SystemPlace::Foreign);
    }
    Ok(if metadata.uid() == uid {
        SystemPlace::SameAccount
    } else {
        SystemPlace::OtherAccount
    })
}

pub(super) fn occupied(
    place: &Place,
    inventory: Option<&Inventory>,
) -> Result<Option<PathBuf>, String> {
    let system = Place::placement_default()?;
    if place.app == system.app {
        return match inspect(place, inventory, &mut SystemCommandRunner)? {
            SystemPlace::Foreign => Ok(Some(place.folder().to_owned())),
            SystemPlace::OtherAccount => occupied_home(&Place::home_placement()?, inventory),
            _ => Ok(None),
        };
    }
    occupied_home(place, inventory)
}

fn occupied_home(place: &Place, inventory: Option<&Inventory>) -> Result<Option<PathBuf>, String> {
    if !inventory.is_some_and(|inventory| owns_binary(inventory, &place.app))
        && super::in_the_way(place.folder())?
    {
        Ok(Some(place.folder().to_owned()))
    } else {
        Ok(None)
    }
}

/// A person may have moved their genuine copy, or an older receipt may have
/// come back in an undo after a later command finished placing the app.
pub(super) fn current_for_install(
    inventory: &Inventory,
    runner: &mut impl CommandRunner,
) -> Result<(Place, bool), String> {
    let recorded = Place::installed(inventory)?;
    let system = Place::placement_default()?;
    current_between(inventory, runner, recorded, system)
}

fn current_between(
    inventory: &Inventory,
    runner: &mut impl CommandRunner,
    recorded: Place,
    system: Place,
) -> Result<(Place, bool), String> {
    if owns_binary(inventory, &recorded.app) && recorded.app.is_file() {
        return Ok((recorded, false));
    }
    if inspect(&system, Some(inventory), runner)? == SystemPlace::SameAccount {
        return Ok((system, true));
    }
    Ok((recorded, false))
}

pub(super) struct Placement {
    pub place: Place,
    /// A rename into a vacant system location preserves the old bundle folder.
    pub move_folder: bool,
    /// A folder made by the administrator can't be replaced by a rename.
    pub retire_home: bool,
}

pub(super) fn destination(
    current: &Place,
    inventory: &mut Inventory,
    runner: &mut impl CommandRunner,
    may_ask: bool,
    retry: bool,
) -> Result<Placement, String> {
    let system = Place::placement_default()?;
    let state = inspect(&system, Some(inventory), runner)?;
    let legacy =
        current.app != system.app && current.app.is_file() && owns_binary(inventory, &current.app);
    match state {
        // An installed copy goes on in the home folder beside somebody else's app.
        SystemPlace::Foreign if !legacy => {
            return Err(crate::setup::text::unowned_binary_refusal(system.folder()))
        }
        SystemPlace::Foreign | SystemPlace::OtherAccount => return in_home(inventory),
        // A home folder on another disk: a new version is staged in the data
        // folder and can't be renamed from there into Applications.
        _ if !on_one_volume(&system, inventory)? => return in_home(inventory),
        SystemPlace::Empty | SystemPlace::SameAccount | SystemPlace::Ours => {
            return Ok(Placement {
                place: system,
                move_folder: false,
                retire_home: legacy,
            });
        }
        SystemPlace::Vacant => {}
    }

    let parent = system.folder().parent().expect("Applications folder");
    if rustix::fs::access(parent, Access::WRITE_OK | Access::EXEC_OK).is_ok() {
        return Ok(Placement {
            place: system,
            move_folder: legacy,
            retire_home: false,
        });
    }

    let declined = inventory.owns_path(DECLINED, &system.app);
    if (!declined || retry) && administrator_folder(runner, may_ask) {
        if inspect(&system, None, runner)? != SystemPlace::Empty {
            return Err(format!(
                "The administrator did not create an empty app folder at {}.",
                system.folder().display()
            ));
        }
        return Ok(Placement {
            place: system,
            move_folder: false,
            retire_home: legacy,
        });
    }

    // Alfonso without a password is worth more than Alfonso in the usual folder.
    if !declined {
        inventory.persist_retained(DECLINED, &system.app, Default::default())?;
    }
    if !declined || retry {
        crate::setup::messages::notice(HOME_INSTEAD.into());
    }
    in_home(inventory)
}

fn in_home(inventory: &Inventory) -> Result<Placement, String> {
    let place = Place::home_placement()?;
    if let Some(path) = occupied_home(&place, Some(inventory))? {
        return Err(crate::setup::text::unowned_binary_refusal(&path));
    }
    Ok(Placement {
        place,
        move_folder: false,
        retire_home: false,
    })
}

/// Whether the data folder and the place in Applications are on one volume.
fn on_one_volume(place: &Place, inventory: &Inventory) -> Result<bool, String> {
    let volume = |path: &Path| {
        fs::metadata(path)
            .map(|info| info.dev())
            .map_err(|error| format!("could not inspect {}: {error}", path.display()))
    };
    let applications = place.folder().parent().expect("Applications folder");
    let data = inventory
        .manifest()
        .parent()
        .expect("the manifest's folder");
    Ok(volume(applications)? == volume(data)?)
}

pub(in crate::setup) fn forget_decline(inventory: &mut Inventory) {
    for path in inventory.paths_for_kind(DECLINED) {
        inventory.remove_owned_path(DECLINED, &path);
    }
}

fn administrator_folder(runner: &mut impl CommandRunner, may_ask: bool) -> bool {
    if !may_ask || desktop_computer::look(runner) != Desktop::Present {
        return false;
    }
    let uid = subc_os::effective_uid();
    let gid = getegid().as_raw();
    let args = administrator_args(uid, gid);
    let program = "/usr/bin/osascript";
    #[cfg(feature = "test-support")]
    let test_program = std::env::var("CK_TEST_MACOS_OSASCRIPT").ok();
    #[cfg(feature = "test-support")]
    let program = if std::env::var_os("CK_TEST_MACOS_APPLICATIONS").is_some() {
        let Some(program) = test_program.as_deref() else {
            return false;
        };
        program
    } else {
        program
    };
    runner
        .run(program, &args)
        .is_ok_and(|result| result.success)
}

fn administrator_args(uid: u32, gid: u32) -> [String; 2] {
    [
        "-e".into(),
        format!("do shell script \"/bin/mkdir -m 0755 /Applications/Alfonso.app && /usr/sbin/chown -h {uid}:{gid} /Applications/Alfonso.app\" with administrator privileges with prompt \"Alfonso goes into the Applications folder of this Mac.\""),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::setup::runtime::CommandResult;
    use cortexkit_test_support::ScratchDir;

    struct Tools {
        signed: bool,
        gui: bool,
        accepts: bool,
        scripts: Vec<Vec<String>>,
    }

    impl CommandRunner for Tools {
        fn run(&mut self, program: &str, args: &[String]) -> Result<CommandResult, String> {
            let success = match program {
                "/usr/bin/codesign" => {
                    assert_eq!(&args[..4], ["--verify", "--deep", "--strict", "-R"]);
                    self.signed
                }
                "launchctl" => {
                    assert_eq!(args[0], "print");
                    assert!(args[1].starts_with("gui/"));
                    self.gui
                }
                "/usr/bin/osascript" => {
                    self.scripts.push(args.to_vec());
                    self.accepts
                }
                _ => panic!("unexpected command {program}"),
            };
            Ok(CommandResult {
                success,
                ..CommandResult::default()
            })
        }
    }

    #[test]
    fn macos_admin_asks_once_with_the_exact_script_only_for_a_gui_session() {
        let expected = [
            "-e".into(),
            format!("do shell script \"/bin/mkdir -m 0755 /Applications/Alfonso.app && /usr/sbin/chown -h {}:{} /Applications/Alfonso.app\" with administrator privileges with prompt \"Alfonso goes into the Applications folder of this Mac.\"", subc_os::effective_uid(), getegid().as_raw()),
        ];
        for (person, gui, answer) in [
            (true, true, true),
            (true, true, false),
            (true, false, true),
            (false, true, true),
        ] {
            let mut runner = Tools {
                signed: false,
                gui,
                accepts: answer,
                scripts: Vec::new(),
            };
            assert_eq!(
                administrator_folder(&mut runner, person),
                person && gui && answer
            );
            if person && gui {
                assert_eq!(runner.scripts, [expected.to_vec()]);
            } else {
                assert!(runner.scripts.is_empty());
            }
        }
    }

    #[test]
    fn macos_receipt_location_and_default_destination_are_separate() {
        let root = ScratchDir::new("alfonso-locations");
        let system = Place::at_applications(&root.join("Applications"));
        let home = Place::at_applications(&root.join("home/Applications"));
        let mut inventory = Inventory::load(root.join("manifest"), "macos").unwrap();
        let read = |inventory: &Inventory| {
            Place::installed_between(inventory, system.clone(), || Ok(home.clone())).app
        };
        assert_eq!(read(&inventory), system.app);
        inventory.record("managed-binary", &home.app, Default::default());
        assert_eq!(read(&inventory), home.app);
        let expected = PathBuf::from("/Applications/Alfonso.app");
        #[cfg(feature = "test-support")]
        let expected = std::env::var_os("CK_TEST_MACOS_APPLICATIONS")
            .map(|path| PathBuf::from(path).join("Alfonso.app"))
            .unwrap_or(expected);
        assert_eq!(Place::placement_default().unwrap().folder(), expected);
        inventory.remove_owned_path("managed-binary", &home.app);
        inventory.record("managed-binary", &system.app, Default::default());
        assert_eq!(read(&inventory), system.app);
    }

    #[test]
    fn macos_distinguishes_foreign_app_from_genuine_other_or_same_account() {
        let root = ScratchDir::new("alfonso-ownership");
        let system = Place::at_applications(&root.join("Applications"));
        let home = Place::at_applications(&root.join("home/Applications"));
        fs::create_dir_all(system.app.parent().unwrap()).unwrap();
        fs::write(&system.app, "candidate").unwrap();
        let mut runner = Tools {
            signed: false,
            gui: false,
            accepts: false,
            scripts: Vec::new(),
        };
        let owner = subc_os::effective_uid();
        assert_eq!(
            inspect_for(&system, None, &mut runner, owner),
            Ok(SystemPlace::Foreign)
        );
        runner.signed = true;
        assert_eq!(
            inspect_for(&system, None, &mut runner, owner.wrapping_add(1)),
            Ok(SystemPlace::OtherAccount)
        );
        assert_eq!(
            inspect_for(&system, None, &mut runner, owner),
            Ok(SystemPlace::SameAccount)
        );

        let mut inventory = Inventory::load(root.join("manifest"), "macos").unwrap();
        inventory.record("managed-binary", &home.app, Default::default());
        let selected =
            current_between(&inventory, &mut runner, home.clone(), system.clone()).unwrap();
        assert_eq!((selected.0.app, selected.1), (system.app.clone(), true));
        runner.signed = false;
        let selected = current_between(&inventory, &mut runner, home.clone(), system).unwrap();
        assert_eq!((selected.0.app, selected.1), (home.app, false));
    }
}
