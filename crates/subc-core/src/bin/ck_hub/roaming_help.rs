use std::fmt::Display;

pub(super) fn steps() -> String {
    #[cfg(windows)]
    {
        use std::{env, path::PathBuf};

        let env_path = |key| {
            env::var_os(key)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        };
        let folder = |key, tier| {
            env_path(key)
                .or_else(|| env_path("USERPROFILE").map(|home| home.join("AppData").join(tier)))
                .unwrap_or_else(|| PathBuf::from(format!("%{key}%")))
                .join("cortexkit")
        };
        format_steps(
            folder("APPDATA", "Roaming").display(),
            folder("LOCALAPPDATA", "Local").display(),
        )
    }
    #[cfg(not(windows))]
    format_steps(r"%APPDATA%\cortexkit", r"%LOCALAPPDATA%\cortexkit")
}

fn format_steps(roaming: impl Display, local: impl Display) -> String {
    format!(
        "Windows: message bus data still in the Roaming folder\n\n\
         1. If your Credential Vault also needs to move, move it first. See ‘Windows: vault still in the Roaming folder’:\n\
         \x20  https://github.com/cortexkit/claustrum/blob/HEAD/docs/operator-runbook.md#windows-vault-still-in-the-roaming-folder\n\
         2. Run `ck module stop nats-hub --wait`, then `ck module stop ckbus --wait`.\n\
         3. Move the entire ckbus folder from:\n\
         \x20    {roaming}\\ckbus\n\
         \x20  to:\n\
         \x20    {local}\\ckbus\n\
         \x20  If {roaming}\\nats-hub exists, move it to {local}\\nats-hub too. If nats-hub is already in Local, leave it there. Leave nats (the local broker) alone. Replace only empty folders in Local; do not merge or overwrite two copies that contain files.\n\
         4. Run `ck setup` to repair the settings and start both modules.\n\
         5. Run `ck hub status` and check that this computer uses the same main computer as before."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_roaming_help_substitutes_both_roots() {
        let steps = format_steps(r"C:\Profile Name\Roaming\cortexkit", r"D:\Local\cortexkit");
        assert!(steps.contains(r"C:\Profile Name\Roaming\cortexkit\ckbus"));
        assert!(steps.contains(r"D:\Local\cortexkit\ckbus"));
        assert!(steps.contains(r"C:\Profile Name\Roaming\cortexkit\nats-hub"));
        assert!(steps.contains(r"D:\Local\cortexkit\nats-hub"));
    }
}
