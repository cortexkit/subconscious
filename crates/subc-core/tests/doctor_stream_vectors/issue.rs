use std::time::Duration;

use subc_presence::Outcome;

use super::super::super::super::vector_support::{confirmation, Suite};
use super::*;

#[test]
fn doctor_stream_vectors_issue() {
    let scratch = ScratchDir::new("doctor-issue-samples");
    let data = fs::canonicalize(scratch.path()).unwrap();
    let alpha = program(&data, "alpha");
    let beta = program(&data, "beta");
    let logs = Logs {
        changed: AtomicBool::new(false),
        reads: AtomicU32::new(0),
    };
    SAMPLE_REPORT.set(Some((Duration::from_millis(1_788_602_402_000), [7; 32])));
    let build = |input| {
        prepare_preview(
            &data,
            [
                (&alpha, manifest_for("alpha", ALPHA_TAIL)),
                (&beta, manifest_for("beta", BETA_TAIL)),
            ],
            &logs,
            &read_words(input).unwrap(),
            |_| true,
        )
        .unwrap()
    };
    let snapshot = build(b"".as_slice());
    let with_words = build(b"The module stopped after I resumed my laptop.\n".as_slice());
    SAMPLE_REPORT.set(None);

    let mut suite = Suite::new("issue");
    let bin = fake_gh_on_path(&data);
    let no_gh = data.join("empty-path");
    fs::create_dir(&no_gh).unwrap();
    fs::write(data.join("gh.json"), "[0,0,0]").unwrap();
    let signed_in = r#"{"hosts":{"github.com":[{"active":false,"state":"error","login":"other-user"},{"active":true,"state":"success","login":"example-user"}]}}"#;
    let mut preview = |name, snapshot: &Snapshot, path: &Path, stdout, expected| {
        fs::write(data.join("gh.preview"), stdout).unwrap();
        let (gh, _) = observe_fake_gh(&data, path, GH_LIMIT);
        let mut bytes = Vec::new();
        write_preview(&data, snapshot, gh, &mut bytes).unwrap();
        assert_eq!(bytes.last(), Some(&b'\n'));
        assert!(!bytes.contains(&b'\r'));
        let document: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(document["gh"], expected, "{name}");
        assert_eq!(document["digest"], snapshot.digest, "{name}");
        suite.sample(name, bytes, 0);
        document
    };
    let document = preview("preview", &snapshot, &bin, "unreadable", json!({"state":"unknown"}));
    assert_eq!(document["schema"], PREVIEW_SCHEMA);
    assert_eq!(document["targets"][0]["owner"], "alpha");
    assert_eq!(document["targets"][1]["owner"], "beta");
    assert_eq!(document["kept_local"], json!([]));
    preview("preview-gh-missing", &snapshot, &no_gh, "", json!({"state":"missing"}));
    preview("preview-gh-signed-out", &snapshot, &bin, r#"{"hosts":{}}"#, json!({"state":"signed_out"}));
    preview("preview-gh-signed-in", &snapshot, &bin, signed_in, json!({"state":"signed_in","login":"example-user"}));
    preview("preview-with-words", &with_words, &bin, signed_in, json!({"state":"signed_in","login":"example-user"}));
    logs.changed.store(true, Relaxed);
    for (name, expected) in [("approved", 0), ("cancelled", 2), ("changed-snapshot", 2)] {
        let mut output = Vec::new();
        let mut filed = 0;
        let code = submit_snapshot(
            &mut stream::Events::new(&mut output),
            || Some(load_snapshot(&data, &snapshot.digest).unwrap()),
            |targets| {
                destinations_match(targets, repo, |repo| {
                    name != "changed-snapshot" || repo != "example/beta"
                })
            },
            |_| {
                assert_ne!(name, "changed-snapshot");
                confirmation((name == "approved").then_some(Outcome::Approved))
            },
            |target| {
                assert_eq!(name, "approved");
                file_target(target, |operation, command, body| {
                    if operation == "gh auth status" {
                        assert!(body.is_none());
                        return success("");
                    }
                    assert_eq!(operation, "gh issue create");
                    assert_eq!(command.as_std().get_args().nth(7).unwrap(), "-");
                    assert_eq!(
                        body.unwrap(),
                        document["targets"][filed]["text"]
                            .as_str()
                            .unwrap()
                            .as_bytes()
                    );
                    filed += 1;
                    success(&format!(
                        "https://github.com/example/{}/issues/{filed}\n",
                        target.owner
                    ))
                })
            },
        )
        .unwrap();
        assert_eq!(
            (code, filed),
            (expected, 2 * usize::from(expected == 0)),
            "{name}"
        );
        suite.stream(name, output, vec![], code);
    }
    suite.finish(&[]);
}
