use super::*;

/// The release list's worker looks for the main program under its own table. A
/// program that is renamed on one side only loses its checksum in the list, and
/// then nobody can open the app.
#[test]
fn setup_and_the_release_list_name_the_same_main_program() {
    let table: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../../infra/cortexkit-io-worker/src/programs.json"
    ))
    .unwrap();
    for (target, system) in [
        (AlphaTarget::DarwinArm64, "darwin"),
        (AlphaTarget::DarwinX64, "darwin"),
        (AlphaTarget::LinuxX64, "linux"),
        (AlphaTarget::LinuxArm64, "linux"),
        (AlphaTarget::WindowsX64, "windows"),
        (AlphaTarget::WindowsArm64, "windows"),
    ] {
        let placed = match target {
            AlphaTarget::DarwinArm64 | AlphaTarget::DarwinX64 => {
                format!("Alfonso.app/{}", main_program(target))
            }
            _ => main_program(target).to_owned(),
        };
        assert_eq!(table[APP_ID][system], placed, "{target}");
    }
    let host = if cfg!(target_os = "macos") {
        AlphaTarget::DarwinArm64
    } else if cfg!(windows) {
        AlphaTarget::WindowsX64
    } else {
        AlphaTarget::LinuxX64
    };
    if host != AlphaTarget::DarwinArm64 {
        assert_eq!(PROGRAM, main_program(host));
    }
}
