use super::*;
use subc_protocol::session::ConfigEditBy;

fn bytes(name: &str) -> FileBytes {
    Some(subc_config::raw_digest(name.as_bytes()))
}

fn author(name: &str) -> ConfigPlanAuthor {
    let mut author = ConfigPlanAuthor::new(ConfigEditBy::Tool);
    author.agent_id = Some(name.into());
    author
}

/// `("A", "B", "one")`: agent `one` made `B` out of `A`.
fn notes(steps: &[(&str, &str, &str)]) -> Vec<Note> {
    steps
        .iter()
        .map(|(before, after, name)| Note {
            before: bytes(before),
            after: bytes(after),
            author: author(name),
        })
        .collect()
}

fn who(approved: &str, now: &str, notes: &[Note]) -> (Vec<String>, bool) {
    let who = who_changed(
        &bytes(approved),
        &bytes(now),
        &notes.iter().collect::<Vec<_>>(),
    );
    let names = who
        .authors
        .into_iter()
        .map(|author| author.agent_id.unwrap())
        .collect();
    (names, who.others)
}

fn named(names: &[&str], others: bool) -> (Vec<String>, bool) {
    (names.iter().map(|name| (*name).into()).collect(), others)
}

fn note(path: &str, before: &str, after: &str, description: &str) -> ConfigEditNote {
    let mut note = ConfigEditNote::new(path, bytes(before), bytes(after), ConfigEditBy::Command);
    note.description = Some(description.into());
    note
}

#[test]
fn edit_notes_a_whole_chain_names_exactly_its_authors_in_any_order_of_arrival() {
    let chain = notes(&[
        ("A", "B", "one"),
        ("B", "C", "two"),
        ("C", "D", "three"),
        // Neither of these leads from the approved bytes to those of now.
        ("0", "A", "before the approval"),
        ("C", "X", "aside"),
    ]);
    for first in 0..chain.len() {
        let mut arrived = chain.clone();
        arrived.rotate_left(first);
        for _ in 0..2 {
            assert_eq!(
                who("A", "D", &arrived),
                named(&["one", "two", "three"], false)
            );
            arrived.reverse();
        }
    }
}

#[test]
fn edit_notes_a_missing_note_in_the_middle_still_names_the_later_authors() {
    let gap = notes(&[
        ("A", "B", "early"),
        ("C", "D", "late"),
        ("D", "E", "latest"),
    ]);
    assert_eq!(who("A", "E", &gap), named(&["late", "latest"], true));
}

#[test]
fn edit_notes_a_persons_edit_after_the_agents_is_somebody_elses() {
    let one = notes(&[("A", "B", "one")]);
    assert_eq!(who("A", "B", &one), named(&["one"], false));
    assert_eq!(who("A", "by hand", &one), named(&[], true));
    // The same with an edit by hand in between.
    let later = notes(&[("A", "B", "one"), ("by hand", "C", "two")]);
    assert_eq!(who("A", "C", &later), named(&["two"], true));
}

#[test]
fn edit_notes_two_commands_with_the_same_bytes_around_them_are_both_named() {
    let both = notes(&[("A", "B", "one"), ("A", "B", "two")]);
    assert_eq!(who("A", "B", &both), named(&["one", "two"], false));
}

#[test]
fn edit_notes_a_circle_ends() {
    let circle = notes(&[("A", "B", "there"), ("B", "A", "back")]);
    assert_eq!(who("A", "B", &circle), named(&["there", "back"], false));
    assert_eq!(who("A", "C", &circle), named(&[], true));
    assert_eq!(who("C", "B", &circle), named(&["back", "there"], true));

    // As many notes as are kept, all in one ring.
    let names: Vec<_> = (0..NOTES_FOR_A_FILE)
        .map(|index| index.to_string())
        .collect();
    let ring: Vec<_> = (0..NOTES_FOR_A_FILE)
        .map(|index| {
            let next = &names[(index + 1) % NOTES_FOR_A_FILE];
            (names[index].as_str(), next.as_str(), names[index].as_str())
        })
        .collect();
    let mut ring = notes(&ring);
    ring.reverse();
    let (authors, others) = who("0", "50", &ring);
    assert_eq!((authors, others), (names, false));
}

#[test]
fn edit_notes_a_new_and_a_removed_file_are_steps_like_others() {
    let mut steps = notes(&[("A", "", "removes"), ("", "B", "writes anew")]);
    steps[0].after = None;
    steps[1].before = None;
    assert_eq!(
        who("A", "B", &steps),
        named(&["removes", "writes anew"], false)
    );
}

#[test]
fn edit_notes_keep_the_last_64_for_each_file() {
    let mut store = EditNotes::default();
    let step = |index: usize| {
        note(
            "/a",
            &index.to_string(),
            &(index + 1).to_string(),
            &format!("step {index}"),
        )
    };
    store.record(note("/b", "0", "1", "in another file"));
    for index in 0..64 {
        store.record(step(index));
    }
    let who = |store: &EditNotes, path: &str, from: usize, to: usize| {
        store.who_changed(
            Path::new(path),
            &bytes(&from.to_string()),
            &bytes(&to.to_string()),
        )
    };
    assert_eq!(who(&store, "/a", 0, 64).authors.len(), 64);
    assert!(!who(&store, "/a", 0, 64).others);
    // The same note again pushes nothing out.
    store.record(step(5));
    assert!(!who(&store, "/a", 0, 64).others);
    store.record(step(64));
    let cut = who(&store, "/a", 0, 65);
    assert_eq!((cut.authors.len(), cut.others), (64, true));
    assert!(!who(&store, "/b", 0, 1).others);
    assert!(who(&store, "/c", 0, 1).others);
}

#[test]
fn edit_notes_clean_and_cut_a_description() {
    let text = format!(
        "  Raise\u{7}\u{1b}[31m the\nlimit\r\n\tnow \u{202e}{}",
        "é".repeat(400)
    );
    let mut store = EditNotes::default();
    store.record(note("/a", "A", "B", &text));
    let who = store.who_changed(Path::new("/a"), &bytes("A"), &bytes("B"));
    let kept = who.authors[0].description.as_deref().unwrap();
    assert_eq!(kept.chars().count(), 300);
    assert!(kept.starts_with("Raise[31m the limit now éé"), "{kept}");
    assert!(kept.chars().all(|char| !char.is_control()));

    store.record(note("/b", "A", "B", " \n\u{0}"));
    let who = store.who_changed(Path::new("/b"), &bytes("A"), &bytes("B"));
    assert_eq!(who.authors[0].description, None);
}
