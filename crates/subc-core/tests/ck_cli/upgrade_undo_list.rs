//! Which release list `ck upgrade --undo` leaves. An undo doesn't change an
//! installed desktop app. On Windows and Linux the service opens that app only
//! when the current list admits its version.

use super::{
    upgrade_backup::kept_index_files,
    upgrade_run::{add_new_auth, Install},
    upgrade_undo::{release, NOW},
    *,
};
use cortexkit_release_index::{kept, ReleaseIndex};

const APP: &str = "alfonso-desktop";
/// A part that the test installation doesn't have.
const OTHER: &str = "broca";

struct Release {
    new_auth: bool,
    app: &'static str,
    /// The version of [`OTHER`], which is also the oldest that this release allows.
    other: &'static str,
}

fn list(wanted: Release) -> SignedIndex {
    serve_signed_index(|base| {
        let (mut document, mut assets) = release(base, true, true);
        if wanted.new_auth {
            add_new_auth(&mut document, &mut assets, base);
        }
        let archive = setup_desktop_app::app_archive_of(wanted.app, None);
        setup_desktop_app::add_app_version(&mut document, &mut assets, base, &archive, wanted.app);
        document["components"][OTHER] = json!({
            "release": format!("{OTHER}-v{}", wanted.other), "version": wanted.other,
            "min_version": wanted.other, "assets": {},
        });
        (document, assets)
    })
}

fn run(install: &Install, index: &SignedIndex, now: u64, args: &[&str]) {
    let output = install
        .command(index, args)
        .env("CK_TEST_MACOS_APP_FLOOR", "1.0.0")
        .env(
            "CK_TEST_MACOS_APP_REQUIREMENT",
            "identifier \"io.cortexkit.alfonso.desktop\"",
        )
        .env("CK_TEST_UPGRADE_NOW_MS", now.to_string())
        .output()
        .unwrap();
    assert_exit(&output, 0);
}

fn auth(install: &Install) -> Vec<u8> {
    fs::read(install.root.join("bin").join(platform_binary("ck-auth"))).unwrap()
}

fn app_version(install: &Install) -> String {
    let manifest = fs::read(install.root.join("installer-manifest.json")).unwrap();
    let manifest: Value = serde_json::from_slice(&manifest).unwrap();
    let main = setup_desktop_app::programs()[0];
    let rows = manifest["mutations"].as_array().unwrap();
    let row = rows
        .iter()
        .find(|row| Path::new(row["path"].as_str().unwrap()).ends_with(main))
        .unwrap();
    row["version"].as_str().unwrap().to_owned()
}

/// The folders in which `ck` keeps this list.
fn kept_in(install: &Install, index: &SignedIndex) -> Vec<PathBuf> {
    let folder = install.root.join("release-index");
    kept::generation_names(&folder)
        .unwrap()
        .iter()
        .map(|name| folder.join(name))
        .filter(|list| fs::read(list.join("index.json")).unwrap() == index.body)
        .collect()
}

/// `ck` deletes a list that no installed file needs any more. The undo then has
/// only its own copy.
fn delete(install: &Install, index: &SignedIndex) {
    for list in kept_in(install, index) {
        fs::remove_dir_all(list).unwrap();
    }
}

/// Update twice, undo the second update and tell both lists. `later` is one more
/// update that brings only a version of the app.
fn undone(
    app: &'static str,
    other: &'static str,
    later: Option<&'static str>,
) -> (Install, SignedIndex, SignedIndex) {
    let install = Install::new();
    let first = list(Release {
        new_auth: false,
        app: "1.3.0",
        other: "1.0.0",
    });
    run(&install, &first, NOW, &["upgrade", "--backup"]);
    let before = auth(&install);
    let mut newest = list(Release {
        new_auth: true,
        app,
        other,
    });
    run(&install, &newest, NOW + 1000, &["upgrade", "--backup"]);
    assert!(auth(&install) != before);
    if let Some(app) = later {
        newest = list(Release {
            new_auth: true,
            app,
            other,
        });
        run(&install, &newest, NOW + 2000, &["upgrade", "--backup"]);
    }
    assert_eq!(app_version(&install), later.unwrap_or(app));
    kept_index_files(&install.root, &newest);
    delete(&install, &first);
    run(&install, &newest, NOW + 5000, &["upgrade", "--undo"]);
    assert!(auth(&install) == before);
    assert_eq!(app_version(&install), later.unwrap_or(app));
    (install, first, newest)
}

#[test]
fn upgrade_undo_keeps_the_release_list_that_the_installed_app_needs() {
    for later in [None, Some("1.5.0")] {
        let (install, first, newest) = undone("1.4.0", "1.0.0", later);
        kept_index_files(&install.root, &newest);
        // Older files are recognised by the list that names them.
        assert_eq!(kept_in(&install, &first).len(), 1, "{later:?}");
        let current: ReleaseIndex = serde_json::from_slice(&newest.body).unwrap();
        assert!(current.admits(APP, later.unwrap_or("1.4.0")));
        assert!(current.admits("claustrum", VAULT_VERSION));
    }
}

#[test]
fn upgrade_undo_restores_the_older_release_list_unless_only_the_app_is_in_the_way() {
    // The app has the same version in both lists.
    let (install, first, _) = undone("1.3.0", "1.0.0", None);
    kept_index_files(&install.root, &first);
    // The newer list no longer allows a version that the older one names.
    let (install, first, _) = undone("1.4.0", "2.0.0", None);
    kept_index_files(&install.root, &first);
}
