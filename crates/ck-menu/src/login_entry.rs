//! Write or remove only the menu's login entry, without invoking a service manager.

use std::{fs, io, path::Path};

#[cfg(not(windows))]
type Location = std::path::PathBuf;
#[cfg(windows)]
type Location = String;

#[derive(Debug)]
pub struct LoginEntry {
    location: Location,
}

impl LoginEntry {
    /// The autostart file on Unix, or the path of a key in the current user's Windows registry.
    pub fn at(location: Location) -> Self {
        Self { location }
    }

    pub fn present(&self) -> io::Result<bool> {
        #[cfg(not(windows))]
        let found = fs::symlink_metadata(&self.location).and_then(|metadata| {
            if metadata.is_file() || metadata.is_symlink() {
                Ok(())
            } else {
                Err(io::Error::other("login entry is not a file"))
            }
        });
        #[cfg(windows)]
        let found = windows::key(&self.location, winreg::enums::KEY_QUERY_VALUE)
            .and_then(|key| key.get_raw_value(windows::VALUE).map(|_| ()));
        match found {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    pub fn enable(&self, executable: &Path) -> io::Result<()> {
        if !executable.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the menu executable path must be absolute",
            ));
        }
        #[cfg(target_os = "macos")]
        {
            use plist::{Dictionary, Value};

            let agent = Value::Dictionary(Dictionary::from_iter([
                ("Label", Value::String("io.cortexkit.menu".into())),
                // Without this association, macOS attributes background activity
                // to the signing certificate holder's personal name. Naming the
                // containing CortexKit.app makes the notice and Login Items say
                // "CortexKit"; both bundles are signed by the same team.
                (
                    "AssociatedBundleIdentifiers",
                    Value::Array(vec![Value::String("io.cortexkit.menu".into())]),
                ),
                (
                    "ProgramArguments",
                    Value::Array(vec![Value::String(path_text(executable)?.into())]),
                ),
                ("RunAtLoad", Value::Boolean(true)),
            ]));
            write_atomic(&self.location, |file| {
                agent.to_writer_xml(file).map_err(io::Error::other)
            })
        }
        #[cfg(target_os = "linux")]
        {
            use std::io::Write as _;

            let exec = desktop_exec(path_text(executable)?);
            write_atomic(&self.location, |file| {
                write!(
                    file,
                    "[Desktop Entry]\nType=Application\nName=CortexKit menu\nExec={exec}\n"
                )
            })
        }
        #[cfg(windows)]
        {
            use std::ffi::OsString;

            let mut quoted = OsString::from("\"");
            quoted.push(executable);
            quoted.push("\"");
            let (key, _) = windows::current_user().create_subkey(&self.location)?;
            key.set_value(windows::VALUE, &quoted)
        }
    }

    pub fn disable(&self) -> io::Result<()> {
        #[cfg(not(windows))]
        let removed = fs::remove_file(&self.location);
        #[cfg(windows)]
        let removed = windows::key(&self.location, winreg::enums::KEY_SET_VALUE)
            .and_then(|key| key.delete_value(windows::VALUE));
        ignore_missing(removed)
    }
}

#[cfg(not(windows))]
fn path_text(path: &Path) -> io::Result<&str> {
    path.to_str()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "the menu path is not UTF-8"))
}

#[cfg(target_os = "linux")]
fn desktop_exec(path: &str) -> String {
    let mut quoted = String::from("\"");
    // Exec quotes the entire argument; the enclosing desktop-file value also
    // escapes backslashes before the Exec parser sees them.
    for ch in path.chars() {
        match ch {
            '\\' => quoted.push_str(r"\\\\"),
            '"' | '`' | '$' => {
                quoted.push_str(r"\\");
                quoted.push(ch);
            }
            '%' => quoted.push_str("%%"),
            '\n' => quoted.push_str(r"\n"),
            '\t' => quoted.push_str(r"\t"),
            '\r' => quoted.push_str(r"\r"),
            _ => quoted.push(ch),
        }
    }
    quoted.push('"');
    quoted
}

#[cfg(windows)]
mod windows {
    use super::*;
    use winreg::{enums::HKEY_CURRENT_USER, RegKey};

    pub(super) const VALUE: &str = "CortexKit menu";

    pub(super) fn current_user() -> RegKey {
        RegKey::predef(HKEY_CURRENT_USER)
    }

    pub(super) fn key(path: &str, access: u32) -> io::Result<RegKey> {
        current_user().open_subkey_with_flags(path, access)
    }
}

pub(crate) fn ignore_missing(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

pub(crate) fn write_atomic(
    path: &Path,
    write: impl FnOnce(&mut fs::File) -> io::Result<()>,
) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("path has no parent"))?;
    fs::create_dir_all(parent)?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    write(temporary.as_file_mut())?;
    temporary.as_file().sync_all()?;
    temporary.persist(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "macos")]
    use std::fs;

    #[cfg(not(target_os = "macos"))]
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn login_agent_has_one_absolute_argument_and_no_keepalive() {
        let home = tempfile::tempdir().unwrap();
        let paths = crate::paths::UserPaths::from_home(home.path()).unwrap();
        assert_eq!(
            paths.menu_dir,
            home.path()
                .join("Library/Application Support/CortexKit/menu")
        );
        let executable = home.path().join("CortexKit.app/Contents/MacOS/ck-menu");
        let login = paths.login_entry;
        login.enable(&executable).unwrap();
        let file = home
            .path()
            .join("Library/LaunchAgents/io.cortexkit.menu.plist");
        let plist = plist::Value::from_file(&file).unwrap();
        let fields = plist.as_dictionary().unwrap();
        assert_eq!(fields.len(), 4);
        assert_eq!(fields["Label"].as_string(), Some("io.cortexkit.menu"));
        assert_eq!(
            fields["AssociatedBundleIdentifiers"].as_array().unwrap(),
            &[plist::Value::String("io.cortexkit.menu".into())]
        );
        assert_eq!(
            fields["ProgramArguments"].as_array().unwrap().as_slice(),
            [plist::Value::String(executable.to_str().unwrap().into())]
        );
        assert_eq!(fields["RunAtLoad"].as_boolean(), Some(true));
        assert!(!fields.contains_key("KeepAlive"));
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            format!(
                concat!(
                    "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
                    "<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n",
                    "<plist version=\"1.0\">\n",
                    "<dict>\n",
                    "\t<key>Label</key>\n",
                    "\t<string>io.cortexkit.menu</string>\n",
                    "\t<key>AssociatedBundleIdentifiers</key>\n",
                    "\t<array>\n",
                    "\t\t<string>io.cortexkit.menu</string>\n",
                    "\t</array>\n",
                    "\t<key>ProgramArguments</key>\n",
                    "\t<array>\n",
                    "\t\t<string>{}</string>\n",
                    "\t</array>\n",
                    "\t<key>RunAtLoad</key>\n",
                    "\t<true/>\n",
                    "</dict>\n",
                    "</plist>"
                ),
                executable.to_str().unwrap()
            )
        );
        login.disable().unwrap();
        assert!(!file.exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn desktop_entry_quotes_exec_and_escapes_both_layers() {
        let home = tempfile::tempdir().unwrap();
        let paths = crate::paths::UserPaths::from_home(home.path(), None, None).unwrap();
        paths
            .login_entry
            .enable(Path::new(r#"/a b/$c`d%e"f\g/ck-menu"#))
            .unwrap();
        let file = home.path().join(".config/autostart/cortexkit-menu.desktop");
        let content = fs::read_to_string(&file).unwrap();
        assert_eq!(
            content.lines().collect::<Vec<_>>(),
            [
                "[Desktop Entry]",
                "Type=Application",
                "Name=CortexKit menu",
                r#"Exec="/a b/\\$c\\`d%%e\\"f\\\\g/ck-menu""#,
            ]
        );
        paths.login_entry.disable().unwrap();
        assert!(!file.exists());
    }

    #[cfg(windows)]
    #[test]
    fn run_value_quotes_the_absolute_path_and_removes_only_that_value() {
        use std::ffi::OsString;

        let local = tempfile::tempdir().unwrap();
        let key = format!(
            r"Software\CortexKit\Test\{}",
            local.path().file_name().unwrap().to_string_lossy()
        );
        let paths = crate::paths::UserPaths::from_local_app_data(local.path(), &key).unwrap();
        assert_eq!(paths.menu_dir, local.path().join(r"CortexKit\menu"));
        let executable = Path::new(r"C:\Program Files\CortexKit\ck-menu.exe");
        let result = (|| -> io::Result<()> {
            paths.login_entry.enable(executable)?;
            let run_key =
                windows::key(&key, winreg::enums::KEY_READ | winreg::enums::KEY_SET_VALUE)?;
            run_key.set_value("Unrelated", &"preserve")?;
            let value: OsString = run_key.get_value(windows::VALUE)?;
            assert_eq!(
                value,
                OsString::from(r#""C:\Program Files\CortexKit\ck-menu.exe""#)
            );
            paths.login_entry.disable()?;
            assert!(!paths.login_entry.present()?);
            assert_eq!(run_key.get_value::<String, _>("Unrelated")?, "preserve");
            Ok(())
        })();
        windows::current_user().delete_subkey_all(&key).unwrap();
        result.unwrap();
    }
}
