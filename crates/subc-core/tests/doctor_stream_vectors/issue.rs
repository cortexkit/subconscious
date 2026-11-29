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
    let snapshot = prepare_preview(
        &data,
        [
            (&alpha, manifest_for("alpha", ALPHA_TAIL)),
            (&beta, manifest_for("beta", BETA_TAIL)),
        ],
        &logs,
        |_| true,
    )
    .unwrap();
    SAMPLE_REPORT.set(None);
    let mut preview = Vec::new();
    write_preview(&data, &snapshot, &mut preview).unwrap();
    assert_eq!(preview.last(), Some(&b'\n'));
    assert!(!preview.contains(&b'\r'));
    let document: Value = serde_json::from_slice(&preview).unwrap();
    assert_eq!(document["schema"], PREVIEW_SCHEMA);
    assert_eq!(document["targets"][0]["owner"], "alpha");
    assert_eq!(document["targets"][1]["owner"], "beta");
    assert_eq!(document["kept_local"], json!([]));

    let mut suite = Suite::new("issue");
    suite.sample("preview", preview, 0);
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
