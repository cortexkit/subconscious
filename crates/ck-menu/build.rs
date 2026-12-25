use cortexkit_windows_program_info::{embed, Program};

/// The menu's version is the CortexKit release's, as `ck-menu --version` says.
const RELEASE: &str = include_str!("../subc-core/Cargo.toml");

fn main() {
    let version = RELEASE
        .lines()
        .find_map(|line| line.strip_prefix("version = \"")?.strip_suffix('"'))
        .expect("subc-core's Cargo.toml has a version");
    embed(&Program {
        file: "ck-menu",
        description: "CortexKit menu",
        version,
    });
}
