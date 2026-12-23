//! Whether "Verify it's you" can be asked on this computer: the facts from the
//! system, in the words of `server.describe`. `ck` reads the same without a
//! running service. Nobody is asked for it.

use std::{sync::Arc, time::Duration};

use subc_control::operator_prompt::{OperatorPrompt, OperatorPromptState};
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
/// Neither `server.describe` nor a question must wait for a computer that doesn't
/// answer.
const LIMIT: Duration = Duration::from_secs(1);

pub(crate) struct Reader {
    /// [`read`], or what a test says instead.
    source: Arc<dyn Fn() -> OperatorPrompt + Send + Sync>,
    /// When it was last read. Held while reading, so clients that ask meanwhile
    /// wait for that answer and don't start another program.
    read_at: tokio::sync::Mutex<Option<Instant>>,
    last: std::sync::Mutex<Option<OperatorPrompt>>,
}

impl Default for Reader {
    fn default() -> Self {
        Self::reading(read)
    }
}

impl Reader {
    pub(crate) fn reading(source: impl Fn() -> OperatorPrompt + Send + Sync + 'static) -> Self {
        Self {
            source: Arc::new(source),
            read_at: Default::default(),
            last: Default::default(),
        }
    }

    /// The last answer. `None` if it was never read, or not in time.
    pub(crate) fn last(&self) -> Option<OperatorPrompt> {
        self.last
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(crate) async fn refresh(&self) {
        self.read_unless(|_| true).await;
    }

    /// Whether this account certainly has no password. `false` also when that
    /// isn't known. Usually a recent answer is there already. But a person who was
    /// refused sets a password and tries again at once, so a kept "no password" is
    /// never enough to refuse once more: it is read again.
    pub(crate) async fn password_missing(&self) -> bool {
        let missing =
            |prompt: &OperatorPrompt| prompt.state == OperatorPromptState::PasswordMissing;
        self.read_unless(|kept| !kept.is_some_and(missing)).await;
        self.last().as_ref().is_some_and(missing)
    }

    /// Read again, unless the last answer is recent and `enough`.
    async fn read_unless(&self, enough: impl Fn(Option<&OperatorPrompt>) -> bool) {
        let mut read_at = self.read_at.lock().await;
        if read_at.is_some_and(|at| at.elapsed() < KEEP) && enough(self.last().as_ref()) {
            return;
        }
        let source = Arc::clone(&self.source);
        let read = tokio::time::timeout(LIMIT, tokio::task::spawn_blocking(move || source())).await;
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
            mpsc, Mutex,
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
        let reads = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&reads);
        let reader = Reader::reading(move || {
            counted.fetch_add(1, Ordering::Relaxed);
            OperatorPrompt::rule_missing()
        });
        assert_eq!(reader.last(), None);
        for _ in 0..3 {
            reader.refresh().await;
            assert_eq!(reader.last(), Some(OperatorPrompt::rule_missing()));
        }
        assert_eq!(reads.load(Ordering::Relaxed), 1);
        tokio::time::advance(KEEP).await;
        reader.refresh().await;
        assert_eq!(reads.load(Ordering::Relaxed), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn only_a_missing_password_is_read_again_for_each_question() {
        let answers = Arc::new(Mutex::new((0, OperatorPrompt::ready())));
        let source = Arc::clone(&answers);
        let reader = Reader::reading(move || {
            let mut answers = source.lock().unwrap();
            answers.0 += 1;
            answers.1.clone()
        });
        for _ in 0..3 {
            assert!(!reader.password_missing().await);
        }
        assert_eq!(answers.lock().unwrap().0, 1);

        answers.lock().unwrap().1 = OperatorPrompt::password_missing("ada");
        tokio::time::advance(KEEP).await;
        for _ in 0..2 {
            assert!(reader.password_missing().await);
        }
        assert_eq!(answers.lock().unwrap().0, 3);

        // No time passes between the refusal and the next question.
        answers.lock().unwrap().1 = OperatorPrompt::ready();
        assert!(!reader.password_missing().await);
        assert_eq!(reader.last(), Some(OperatorPrompt::ready()));
    }

    #[tokio::test]
    async fn an_answer_that_comes_too_late_says_nothing_about_the_password() {
        let (release, wait) = mpsc::channel::<()>();
        let wait = Mutex::new(wait);
        let reader = Reader::reading(move || {
            let _ = wait.lock().unwrap().recv();
            OperatorPrompt::password_missing("ada")
        });
        assert!(!reader.password_missing().await);
        drop(release);
    }
}
