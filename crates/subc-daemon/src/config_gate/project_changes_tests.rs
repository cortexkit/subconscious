use super::*;

fn digest(text: &str) -> FileBytes {
    Some(subc_config::raw_digest(text.as_bytes()))
}

fn directory(name: &str) -> cortexkit_test_support::ScratchDir {
    cortexkit_test_support::ScratchDir::new(name)
}

fn fonso() -> Who {
    let mut author = ConfigPlanAuthor::new(subc_protocol::consent::ConfigAuthorBy::Command);
    author.agent_id = Some("agent_a".into());
    author.description = Some("Tidy the settings".into());
    Who {
        authors: vec![author],
        others: true,
    }
}

#[test]
fn project_changes_outlive_the_service_without_what_an_agent_wrote() {
    let directory = directory("project-changes");
    let mut changes = ProjectChanges::read(&directory);
    changes.due("P", "a", &digest("one"), &fonso());
    changes.due("P", "b", &None, &fonso());
    changes.keep("P", "a", &digest("one"));
    changes.save();
    let path = directory.join(FILE_NAME);
    let text = fs::read_to_string(&path).unwrap();
    assert!(!text.contains("Tidy"), "{text}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    let mut again = ProjectChanges::read(&directory);
    assert_eq!(again.rows(), changes.rows());
    assert_eq!(again.asked("P", "a", &digest("one")), Some(Asked::Kept));
    assert_eq!(again.asked("P", "b", &None), Some(Asked::Due));
    assert_eq!(again.asked("P", "a", &digest("two")), None);
    assert_eq!(again.asked("Q", "a", &digest("one")), None);
    // An answer isn't taken back because the note about the change is still there.
    again.due("P", "a", &digest("one"), &fonso());
    assert_eq!(again.asked("P", "a", &digest("one")), Some(Asked::Kept));

    again.forget(|_| true);
    again.save();
    assert!(!path.exists());
}

#[test]
fn project_changes_keep_the_newest_256() {
    let directory = directory("project-changes-limit");
    let mut changes = ProjectChanges::read(&directory);
    for index in 0..300 {
        changes.keep("P", "a", &digest(&index.to_string()));
    }
    changes.save();
    let changes = ProjectChanges::read(&directory);
    assert_eq!(changes.rows().len(), 256);
    assert_eq!(changes.asked("P", "a", &digest("43")), None);
    assert_eq!(changes.asked("P", "a", &digest("44")), Some(Asked::Kept));
    assert_eq!(changes.asked("P", "a", &digest("299")), Some(Asked::Kept));
}

#[test]
fn project_changes_in_a_damaged_file_are_none() {
    let directory = directory("project-changes-damaged");
    let path = directory.join(FILE_NAME);
    for text in ["", "{", "[]", r#"{"version":2,"changes":[]}"#] {
        fs::write(&path, text).unwrap();
        let mut changes = ProjectChanges::read(&directory);
        assert!(changes.rows().is_empty(), "{text}");
        changes.due("P", "a", &digest("one"), &fonso());
        changes.save();
        assert_eq!(ProjectChanges::read(&directory).rows().len(), 1);
    }
}
