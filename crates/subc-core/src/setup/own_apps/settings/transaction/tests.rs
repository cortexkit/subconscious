use std::path::PathBuf;

use serde_json::json;

use super::*;

const DIGEST: &str = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

struct Service {
    settings: PathBuf,
    protected: bool,
    decline: bool,
    declared_alternate: bool,
    unrelated: bool,
    calls: Vec<&'static str>,
}

impl Control for Service {
    async fn request(&mut self, request: Request, _: Duration) -> Result<Value, Refusal> {
        self.calls.push(request.op());
        match request {
            Request::Status {} => {
                let declarations = if self.declared_alternate {
                    json!({"aft": {}})
                } else {
                    json!({})
                };
                Ok(
                    json!({"status": {"approval": {"on": self.protected}, "declaration_pending": declarations}}),
                )
            }
            Request::Plan {
                edits: None,
                base_generations: None,
            } => {
                assert!(self.declared_alternate && self.settings.exists());
                let mut files =
                    vec![json!({"layer": "user", "module_id": "aft", "path": self.settings})];
                if self.unrelated {
                    files.push(
                        json!({"layer": "user", "module_id": "another", "path": "/other.jsonc"}),
                    );
                }
                Ok(
                    json!({"view": {"digest": DIGEST, "plan":{"changeset":{"fields":[{"module_id":"aft"}]}}, "settings_file_change": {"files": files}}}),
                )
            }
            Request::Apply { digest } => {
                assert_eq!(serde_json::to_value(digest).unwrap(), DIGEST);
                if self.decline {
                    Err(Refusal::new("approval_declined", "Not approved."))
                } else {
                    self.declared_alternate = false;
                    Ok(json!({"generation": 3}))
                }
            }
            Request::PlanDiscard { .. } => Ok(json!({})),
            other => panic!("unexpected request {other:?}"),
        }
    }

    async fn restart(&mut self, module: &str) -> Result<(), Refusal> {
        assert_eq!(module, "aft");
        self.calls.push("restart");
        self.declared_alternate = self.settings.exists();
        Ok(())
    }

    async fn wait_applied(&mut self, module: &str, generation: u64) -> Result<(), Refusal> {
        assert_eq!(module, "aft");
        assert_eq!(generation, if self.protected { 3 } else { 0 });
        self.calls.push("wait applied");
        Ok(())
    }

    fn left_alone(&mut self, _: &Path) {
        panic!("test files are unedited");
    }
}

#[tokio::test(start_paused = true)]
async fn restart_declares_the_alternate_before_one_review_and_approved_files_stay() {
    for (protected, decline, unrelated) in [
        (true, false, false),
        (true, true, false),
        (true, false, true),
        (false, false, false),
    ] {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("aft.module.jsonc");
        let mut service = Service {
            settings: path.clone(),
            protected,
            decline,
            declared_alternate: false,
            unrelated,
            calls: Vec::new(),
        };
        let edit =
            FileEdit::alternate(path.clone(), &json!({"semantic": {"backend": "fastembed"}}))
                .unwrap()
                .unwrap();
        let mut staged = Staged::new(
            vec![ModuleEdit {
                module: "aft".into(),
                alternate: true,
                edit,
            }],
            Vec::new(),
        );
        let mut saved = Vec::new();
        let result = staged
            .apply(&mut service, |s| {
                saved.push(serde_json::to_vec(s).unwrap());
                Ok(())
            })
            .await;
        let restored = staged.undo_unapproved(&mut service).await.unwrap();
        if decline || unrelated {
            assert!(matches!(result, Err(Failure::Refused(_))));
            assert!(restored);
            assert!(!path.exists());
            assert!(!service.declared_alternate);
        } else {
            let Ok(receipt) = result else {
                panic!("expected a settings receipt");
            };
            assert!(!restored);
            assert!(path.exists());
            assert!(receipt.matches_files().unwrap());
            assert!(!saved.is_empty());
        }
        assert_eq!(
            service
                .calls
                .iter()
                .filter(|&&m| m == "config.apply")
                .count(),
            usize::from(protected && !unrelated)
        );
        assert_eq!(
            service
                .calls
                .iter()
                .filter(|&&m| m == "config.plan")
                .count(),
            usize::from(protected)
        );
    }
}
