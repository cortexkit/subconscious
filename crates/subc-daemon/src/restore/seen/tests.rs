use super::*;

fn backup(machine: Option<&str>, fingerprint: Option<char>) -> RestoreSeenBackup {
    RestoreSeenBackup {
        account_id: "account".into(),
        device: "backup-device".into(),
        manifest_id: "backup-one".into(),
        commit_hash: "0".repeat(64),
        made_at_ms: 1_798_286_400_000,
        fingerprint: fingerprint.map(|c| c.to_string().repeat(32)),
        machine_id: machine.map(str::to_owned),
    }
}

fn computer(key: char, fingerprint: char, name: Option<&str>, own: bool) -> RestoreSeenComputer {
    RestoreSeenComputer {
        account_device: key.to_string().repeat(64),
        fingerprint: fingerprint.to_string().repeat(32),
        name: name.map(str::to_owned),
        this_computer: own,
    }
}

fn body(facts: Facts) -> serde_json::Value {
    serde_json::to_value(facts.source).unwrap()
}

#[test]
fn restore_accepts_only_a_clean_label_for_the_same_confirmed_machine_without_an_account_device() {
    let mut seen = Seen::default();
    seen.backup(backup(Some("old"), Some('b'))).unwrap();
    seen.computers(
        Some("account".into()),
        vec![computer('1', 'a', Some("Here"), true)],
    )
    .unwrap();
    let key = seen.backups[0].0.clone();
    let mut plan = Plan::default();
    plan.backup = key;
    let facts = seen.facts(&plan.backup, Some("now"), true).unwrap();
    let mut lost = facts.source.lost.unwrap();
    lost.name = "Remembered Study".into();
    plan.lost = Some(lost.clone());
    let confirmed = seen.confirm(&plan, Some("now"), true).unwrap();
    assert_eq!(confirmed.source.lost.unwrap().name, "");
    assert!(!plan.removes_lost_computer());
    for (id, name, device) in [
        ("other", "Remembered Study", None),
        ("old", "Unclean\nStudy", None),
        ("old", "Remembered Study", Some("2".repeat(64))),
    ] {
        let mut wrong = lost.clone();
        wrong.machine_id = id.into();
        wrong.name = name.into();
        wrong.account_device = device;
        plan.lost = Some(wrong);
        assert!(seen.confirm(&plan, Some("now"), true).is_err());
    }
    seen.computers(
        Some("account".into()),
        vec![computer('2', 'b', Some("Signed Study"), false)],
    )
    .unwrap();
    lost.account_device = Some("2".repeat(64));
    plan.lost = Some(lost);
    assert!(seen.confirm(&plan, Some("now"), true).is_err());
}

#[test]
fn restore_source_facts_use_only_the_seen_backup_and_current_account_list() {
    let here = computer('1', 'a', Some("Here"), true);
    let study = computer('2', 'b', Some("Study"), false);
    let duplicate = computer('3', 'b', Some("Second Study"), false);
    let survivor = computer('4', 'c', Some("Office"), false);
    let unnamed = computer('5', 'b', Some("Unsafe\nname"), false);
    let lost = |machine: &str, entry: Option<&RestoreSeenComputer>, name: &str| {
        let mut row = json!({"machine_id":machine, "name": name});
        if let Some(entry) = entry {
            row["account_device"] = json!(entry.account_device);
        }
        Some(row)
    };
    let old = lost("old", Some(&study), "Study");
    let unknown = lost("old", None, "");
    enum Expected {
        Facts(bool, Option<serde_json::Value>, bool),
        WrongAccount,
        NotHeard,
    }
    use Expected::*;
    let account = Some("account".to_owned());
    let rows = [
        (
            "same account and unique fingerprint",
            backup(Some("old"), Some('b')),
            Some((account.clone(), vec![here.clone(), study.clone()])),
            true,
            Facts(false, old.clone(), false),
        ),
        (
            "signed out",
            backup(Some("old"), Some('b')),
            Some((None, vec![])),
            true,
            Facts(false, unknown.clone(), false),
        ),
        (
            "different account",
            backup(Some("old"), Some('b')),
            Some((Some("other".into()), vec![study.clone()])),
            true,
            WrongAccount,
        ),
        (
            "known old entry on this machine",
            backup(Some("here"), Some('b')),
            Some((account.clone(), vec![here.clone(), study.clone()])),
            true,
            Facts(true, lost("here", Some(&study), "Study"), false),
        ),
        (
            "the current key can never leave",
            backup(Some("here"), Some('a')),
            Some((account.clone(), vec![here.clone()])),
            true,
            Facts(true, None, false),
        ),
        (
            "matching own key is not enough to prove the source machine",
            backup(Some("old"), Some('a')),
            Some((account.clone(), vec![here.clone()])),
            true,
            Facts(false, unknown.clone(), false),
        ),
        (
            "no matching fingerprint",
            backup(Some("old"), Some('c')),
            Some((account.clone(), vec![here.clone(), study.clone()])),
            true,
            Facts(false, unknown.clone(), true),
        ),
        (
            "duplicate fingerprint is not a match",
            backup(Some("old"), Some('b')),
            Some((
                account.clone(),
                vec![here.clone(), study.clone(), duplicate],
            )),
            true,
            Facts(false, unknown.clone(), true),
        ),
        (
            "no fingerprint, even with a machine id",
            backup(Some("old"), None),
            Some((account.clone(), vec![study.clone()])),
            true,
            Facts(false, unknown.clone(), true),
        ),
        (
            "no machine id, even with a known fingerprint",
            backup(None, Some('b')),
            Some((account.clone(), vec![here.clone(), study.clone()])),
            true,
            Facts(false, None, true),
        ),
        (
            "owns the backup but has no entry to remove",
            backup(Some("here"), None),
            Some((account.clone(), vec![here.clone()])),
            true,
            Facts(true, None, false),
        ),
        (
            "another computer remains after removal",
            backup(Some("old"), Some('b')),
            Some((account.clone(), vec![here.clone(), study.clone(), survivor])),
            true,
            Facts(false, old, true),
        ),
        (
            "an unsafe name is missing, not rewritten",
            backup(Some("old"), Some('b')),
            Some((account.clone(), vec![here, unnamed.clone()])),
            true,
            Facts(false, lost("old", Some(&unnamed), ""), false),
        ),
        (
            "not heard from enabled module",
            backup(Some("old"), Some('b')),
            None,
            true,
            NotHeard,
        ),
        (
            "module is absent",
            backup(Some("old"), Some('b')),
            None,
            false,
            Facts(false, unknown.clone(), false),
        ),
        (
            "module was switched off after reporting",
            backup(Some("old"), Some('b')),
            Some((account, vec![study])),
            false,
            Facts(false, unknown, false),
        ),
    ];
    for (case, backup, computers, enabled, expected) in rows {
        let mut seen = Seen::default();
        seen.backup(backup).unwrap();
        if let Some((account_id, entries)) = computers {
            seen.computers(account_id, entries).unwrap();
        }
        let key = seen.backups.front().unwrap().0.clone();
        let result = seen.facts(&key, Some("here"), enabled);
        match expected {
            Facts(own, lost, joined) => {
                let source = body(result.unwrap_or_else(|error| panic!("{case}: {error:?}")));
                assert_eq!(source["this_computer"], own, "{case}");
                assert_eq!(source.get("lost"), lost.as_ref(), "{case}");
                assert_eq!(source["joined"], joined, "{case}");
            }
            WrongAccount | NotHeard => {
                let error = result.err().expect(case).body();
                assert_eq!(error.code, "plan_not_confirmed", "{case}");
                if matches!(expected, NotHeard) {
                    assert_eq!(error.detail.unwrap()["module"], CONNECTED_DEVICES);
                }
            }
        }
    }
}

#[test]
fn restore_reports_replace_whole_lists_and_keep_only_the_last_64_unique_backups() {
    let mut seen = Seen::default();
    let mut report = backup(Some("old"), Some('b'));
    for date in 1..=64 {
        report.made_at_ms = date;
        seen.backup(report.clone()).unwrap();
    }
    let first = seen.backups[0].0.clone();
    let second = seen.backups[1].0.clone();
    report.machine_id = Some("here".into());
    report.made_at_ms = 1;
    seen.backup(report.clone()).unwrap();
    report.made_at_ms = 65;
    seen.backup(report).unwrap();
    assert_eq!(seen.backups.len(), 64);
    assert!(seen.facts(&second, Some("here"), false).is_err());
    assert_eq!(
        body(seen.facts(&first, Some("here"), false).unwrap())["this_computer"],
        true
    );

    let study = computer('2', 'b', Some("Study"), false);
    seen.computers(Some("account".into()), vec![study]).unwrap();
    assert!(body(seen.facts(&first, Some("here"), true).unwrap())
        .get("lost")
        .is_some());
    seen.computers(None, vec![]).unwrap();
    assert!(body(seen.facts(&first, Some("here"), true).unwrap())
        .get("lost")
        .is_none());
}
