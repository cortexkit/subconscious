use std::{fs, io, path::Path};

pub(super) fn current() -> io::Result<Option<String>> {
    read(
        Path::new("/"),
        Path::new("/proc/1/environ"),
        std::env::var_os("container").is_some(),
        &fs::read_to_string("/proc/self/mountinfo").unwrap_or_default(),
    )
}

/// systemd puts an id that lasts until the next start over `/etc/machine-id` when it
/// can't write there, for example on a computer whose system disk is read-only. Such a
/// computer would look like a copy of itself after each start.
fn lasts_until_the_next_start(mounts: &str) -> bool {
    mounts.lines().any(|line| {
        let mut fields = line.split(' ');
        fields.nth(4) == Some("/etc/machine-id")
            && fields.skip_while(|field| *field != "-").nth(1) == Some("tmpfs")
    })
}

fn read(
    root: &Path,
    init_environment: &Path,
    own_container_env: bool,
    mounts: &str,
) -> io::Result<Option<String>> {
    // Container images can regenerate the OS ID each time they are made,
    // even when the data volume is the very same one.
    if own_container_env
        || root.join(".dockerenv").exists()
        || root.join("run/.containerenv").exists()
        || fs::read(init_environment).is_ok_and(|environment| {
            environment
                .split(|&byte| byte == 0)
                .any(|entry| entry.starts_with(b"container="))
        })
        || lasts_until_the_next_start(mounts)
    {
        return Ok(None);
    }

    let primary = root.join("etc/machine-id");
    let value = match fs::read_to_string(&primary) {
        // A dangling symlink is still an installed primary. The D-Bus file
        // may identify a different computer and is only for older layouts.
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            match fs::symlink_metadata(&primary) {
                Err(missing) if missing.kind() == io::ErrorKind::NotFound => {
                    fs::read_to_string(root.join("var/lib/dbus/machine-id"))
                }
                Ok(_) => return Ok(None),
                Err(error) => return Err(error),
            }
        }
        result => result,
    };
    let value = match value {
        Ok(value) => value,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let id = value.trim();
    if id.len() == 32
        && id.bytes().all(|byte| byte.is_ascii_hexdigit())
        && id.bytes().any(|byte| byte != b'0')
    {
        Ok(Some(id.to_owned()))
    } else {
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "B9A1761C7EC74193803D8397D3BB60C4";

    #[test]
    fn a_container_has_no_system_id_even_when_the_file_is_valid() {
        let root = cortexkit_test_support::ScratchDir::new("system-id-container");
        fs::create_dir(root.join("etc")).unwrap();
        fs::create_dir(root.join("run")).unwrap();
        fs::write(root.join("etc/machine-id"), ID).unwrap();
        let init = root.join("environ");
        fs::write(&init, b"other_container=unrelated\0").unwrap();
        assert_eq!(read(&root, &init, false, "").unwrap().as_deref(), Some(ID));
        assert_eq!(read(&root, &init, true, "").unwrap(), None);
        for marker in [".dockerenv", "run/.containerenv"] {
            fs::write(root.join(marker), "").unwrap();
            assert_eq!(read(&root, &init, false, "").unwrap(), None, "{marker}");
            fs::remove_file(root.join(marker)).unwrap();
        }
        fs::write(&init, b"shell=sh\0container=podman\0").unwrap();
        assert_eq!(read(&root, &init, false, "").unwrap(), None);
    }

    #[test]
    fn system_id_falls_back_to_dbus_only_when_the_primary_is_missing() {
        let root = cortexkit_test_support::ScratchDir::new("system-id-files");
        let init = root.join("environ");
        fs::create_dir(root.join("etc")).unwrap();
        fs::create_dir_all(root.join("var/lib/dbus")).unwrap();
        let primary = root.join("etc/machine-id");
        let fallback = root.join("var/lib/dbus/machine-id");
        assert_eq!(read(&root, &init, false, "").unwrap(), None);
        fs::write(&fallback, format!("{ID}\n")).unwrap();
        assert_eq!(read(&root, &init, false, "").unwrap().as_deref(), Some(ID));
        for invalid in [
            "uninitialized",
            "00000000000000000000000000000000",
            "not hex",
        ] {
            fs::write(&primary, invalid).unwrap();
            assert_eq!(read(&root, &init, false, "").unwrap(), None, "{invalid}");
        }
        fs::remove_file(&primary).unwrap();
        std::os::unix::fs::symlink("missing", &primary).unwrap();
        assert_eq!(read(&root, &init, false, "").unwrap(), None);
        fs::remove_file(&primary).unwrap();
        fs::create_dir(&primary).unwrap();
        assert!(read(&root, &init, false, "").is_err());
        fs::remove_dir(&primary).unwrap();
        let first = "12345678123456781234567812345678";
        fs::write(primary, first).unwrap();
        assert_eq!(
            read(&root, &init, false, "").unwrap().as_deref(),
            Some(first)
        );
    }

    #[test]
    fn an_id_that_ends_with_this_start_is_none() {
        let root = cortexkit_test_support::ScratchDir::new("system-id-transient");
        fs::create_dir(root.join("etc")).unwrap();
        fs::write(root.join("etc/machine-id"), ID).unwrap();
        let init = root.join("environ");
        let id = |mounts| read(&root, &init, false, mounts).unwrap();
        let disk = "24 1 8:2 / / ro,relatime shared:1 - ext4 /dev/sda2 ro\n";
        let transient = format!(
            "{disk}88 24 0:25 /machine-id /etc/machine-id ro,nosuid shared:13 - tmpfs tmpfs rw\n"
        );
        assert_eq!(id(&transient), None);
        // A person's own mount of a file that stays, as on a computer without a kept disk.
        let kept = format!(
            "{disk}88 24 8:3 /machine-id /etc/machine-id rw shared:13 - ext4 /dev/sda3 rw\n"
        );
        assert_eq!(id(&kept).as_deref(), Some(ID));
        assert_eq!(id(disk).as_deref(), Some(ID));
    }
}
