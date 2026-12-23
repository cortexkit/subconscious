//! Whether "Verify it's you" can be asked on this computer: the facts from the
//! system, in the words of `server.describe`. `ck` reads the same without a
//! running service. Nobody is asked for it.

use std::time::Duration;

use subc_control::operator_prompt::OperatorPrompt;
use subc_presence::Readiness;
use tokio::time::Instant;

/// Read it now, for the account of this process. This starts a program and can
/// take up to three seconds, so call it on a blocking thread.
pub fn read() -> OperatorPrompt {
    #[cfg(target_os = "linux")]
    let graphical = subc_os::login_session::has_graphical_session(subc_os::effective_uid());
    #[cfg(not(target_os = "linux"))]
    let graphical = true;
    describe(subc_presence::readiness(graphical))
}

fn describe(readiness: Readiness) -> OperatorPrompt {
    match readiness {
        Readiness::Ready => OperatorPrompt::ready(),
        Readiness::RuleMissing => OperatorPrompt::rule_missing(),
        Readiness::RuleOutdated => OperatorPrompt::rule_outdated(),
        Readiness::PasswordMissing { account } => OperatorPrompt::password_missing(&account),
        Readiness::NoPolkit => OperatorPrompt::no_polkit(),
        Readiness::RootUser => OperatorPrompt::root_user(),
    }
}

/// Clients read `server.describe` often. A person who just followed the message
/// looks again at once. So an answer is kept only for a moment.
const KEEP: Duration = Duration::from_secs(2);
/// `server.describe` must not wait for a computer that doesn't answer.
const LIMIT: Duration = Duration::from_secs(1);

#[derive(Default)]
pub(crate) struct Reader {
    /// When it was last read. Held while reading, so clients that ask meanwhile
    /// wait for that answer and don't start another program.
    read_at: tokio::sync::Mutex<Option<Instant>>,
    last: std::sync::Mutex<Option<OperatorPrompt>>,
}

impl Reader {
    /// The last answer. `None` if it was never read, or not in time.
    pub(crate) fn last(&self) -> Option<OperatorPrompt> {
        self.last
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(crate) async fn refresh(&self) {
        self.refresh_with(read).await;
    }

    async fn refresh_with(&self, read: impl FnOnce() -> OperatorPrompt + Send + 'static) {
        let mut read_at = self.read_at.lock().await;
        if read_at.is_some_and(|at| at.elapsed() < KEEP) {
            return;
        }
        let read = tokio::time::timeout(LIMIT, tokio::task::spawn_blocking(read)).await;
        let prompt = read.ok().and_then(Result::ok);
        *self
            .last
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = prompt;
        *read_at = Some(Instant::now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        path::Path,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        },
    };
    use subc_control::{operator_prompt::ServerDescribeReply, ops, ClientControlResponse};

    /// One sample for every answer this service can give, and one without it.
    #[test]
    fn operator_prompt_samples_are_what_the_service_sends() {
        let directory = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../vectors/server-describe-operator-prompt-v1");
        let account = || Readiness::PasswordMissing {
            account: "ada".into(),
        };
        let mut names = Vec::new();
        for (name, readiness) in [
            ("ready.json", Some(Readiness::Ready)),
            ("setup-required.json", Some(Readiness::RuleMissing)),
            (
                "setup-required-old-rule.json",
                Some(Readiness::RuleOutdated),
            ),
            ("password-missing.json", Some(account())),
            ("not-possible-no-polkit.json", Some(Readiness::NoPolkit)),
            ("not-possible-root.json", Some(Readiness::RootUser)),
            ("legacy.json", None),
        ] {
            let response = ClientControlResponse::ServerDescribe {
                protocol_ver: subc_protocol::PROTOCOL_VERSION,
                subc_ops: vec![ops::SERVER_DESCRIBE.into(), ops::CATALOG_LIST.into()],
                capabilities: vec!["manifest_registration_v1".into()],
                connected_clients: 1,
                counters: None,
                build_git_sha: None,
                build_lock_digest: None,
                capability_requirements: Vec::new(),
                machine_id: None,
                config_path: None,
                pid: Some(4242),
                uptime_ms: Some(90_123),
                disk: None,
            };
            let response = ServerDescribeReply::new(response, readiness.map(describe));
            let bytes = serde_json::to_vec(&response).unwrap();
            let path = directory.join(name);
            if std::env::var_os("UPDATE_GOLDEN").is_some() {
                std::fs::create_dir_all(&directory).unwrap();
                std::fs::write(&path, &bytes).unwrap();
            }
            let committed = std::fs::read(path).unwrap();
            assert_eq!(
                String::from_utf8(committed.clone()).unwrap(),
                String::from_utf8(bytes).unwrap(),
                "{name}; regenerate with UPDATE_GOLDEN=1"
            );
            assert_eq!(
                serde_json::from_slice::<ServerDescribeReply>(&committed).unwrap(),
                response
            );
            names.push(name.to_owned());
        }
        names.sort();
        let mut files: Vec<_> = std::fs::read_dir(directory)
            .unwrap()
            .map(|file| file.unwrap().file_name().into_string().unwrap())
            .filter(|name| name.ends_with(".json"))
            .collect();
        files.sort();
        assert_eq!(files, names);
    }

    #[test]
    fn every_message_is_finished_plain_text() {
        for prompt in [
            OperatorPrompt::ready(),
            OperatorPrompt::rule_missing(),
            OperatorPrompt::rule_outdated(),
            OperatorPrompt::password_missing("ada"),
            OperatorPrompt::no_polkit(),
            OperatorPrompt::root_user(),
        ] {
            assert!(prompt.message.ends_with('.'), "{}", prompt.message);
            assert!(
                !prompt.message.contains(['\n', '{', '_']),
                "{}",
                prompt.message
            );
            assert!(prompt.message.chars().count() <= 500);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn describing_again_reads_again_only_after_a_moment() {
        let reader = Reader::default();
        assert_eq!(reader.last(), None);
        let reads = Arc::new(AtomicUsize::new(0));
        let read = || {
            let reads = Arc::clone(&reads);
            move || {
                reads.fetch_add(1, Ordering::Relaxed);
                OperatorPrompt::rule_missing()
            }
        };
        for _ in 0..3 {
            reader.refresh_with(read()).await;
            assert_eq!(reader.last(), Some(OperatorPrompt::rule_missing()));
        }
        assert_eq!(reads.load(Ordering::Relaxed), 1);
        tokio::time::advance(KEEP).await;
        reader.refresh_with(read()).await;
        assert_eq!(reads.load(Ordering::Relaxed), 2);
    }
}
