//! Which process a question on Linux is about.

use super::*;
use crate::operator_confirm::program::ProgramEvidence;
use std::process::{Child, Command, Stdio};

/// Remembers which program each question named, and approves it.
#[derive(Default)]
struct Asked(Mutex<Vec<Option<u32>>>);

impl OperatorProvider for Asked {
    fn prompt(
        &self,
        _: &str,
        _: Box<dyn FnOnce(Arc<dyn OperatorWithdraw>) + Send>,
    ) -> ProviderResult {
        panic!("every question goes through prompt_for")
    }

    fn prompt_for(
        &self,
        _: &str,
        program: Option<&LocalProgram>,
        _: bool,
        _: Box<dyn FnOnce(Arc<dyn OperatorWithdraw>) + Send>,
    ) -> ProviderResult {
        self.0.lock().unwrap().push(program.map(LocalProgram::pid));
        ProviderResult::Approved
    }
}

impl Asked {
    fn take(&self) -> Vec<Option<u32>> {
        std::mem::take(&mut self.0.lock().unwrap())
    }
}

/// A program that holds a connection to this process until it is killed.
struct Connected {
    child: Child,
    accepted: std::net::TcpStream,
}

impl Connected {
    fn new() -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "privileged_prompt::tests::prompt_caller_child_holds_socket",
                "--ignored",
            ])
            .env(
                "SUBC_TEST_PROMPT_CALLER_ADDRESS",
                listener.local_addr().unwrap().to_string(),
            )
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let (mut accepted, _) = listener.accept().unwrap();
        std::io::Read::read_exact(&mut accepted, &mut [0]).unwrap();
        Self { child, accepted }
    }

    fn evidence(&self) -> ProgramEvidence {
        ProgramEvidence::Loopback(
            self.accepted.local_addr().unwrap(),
            self.accepted.peer_addr().unwrap(),
        )
    }
}

impl Drop for Connected {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

async fn approve_for_client(f: &Fixture, connection: u64) {
    let (ctx, _rx) = ctx(connection, 8);
    let outcome = f
        .forwarding
        .operator_confirms()
        .approve_config_gate(
            &ctx,
            &frame(FrameType::Request, 1, serde_json::json!({})),
            ("config.apply", "apply settings".into()),
            "test".into(),
            DeclineKey::Connection(ctx.connection_id),
            None,
        )
        .await;
    assert_eq!(outcome.code, "confirmed");
}

#[tokio::test]
async fn a_programs_own_request_is_asked_about_that_program() {
    let asked = Arc::new(Asked::default());
    let f = Fixture::new(asked.clone(), OperatorLimits::default());
    let confirms = f.forwarding.operator_confirms();
    let program = Connected::new();
    let pid = program.child.id();

    f.handler.record_caller_endpoints(
        ConnectionId::new(7),
        Some((
            program.accepted.local_addr().unwrap(),
            program.accepted.peer_addr().unwrap(),
        )),
    );
    approve_for_client(&f, 7).await;
    assert_eq!(asked.take(), [Some(pid)]);

    // Another client that asks meanwhile isn't that program.
    approve_for_client(&f, 8).await;
    assert_eq!(asked.take(), [None]);

    // A program that ended has no question any more; the service asks.
    drop(program);
    approve_for_client(&f, 7).await;
    assert_eq!(asked.take(), [None]);

    confirms.connection_closed(ConnectionId::new(7));
    assert!(confirms.lock().programs.is_empty());
}

/// A question about the approval list appears in the terminal of the command that asked for
/// it. The one that the service asks by itself has no terminal.
#[tokio::test]
async fn approver_list_question_is_asked_about_the_program_that_asked_for_it() {
    use crate::operator_confirm::approver_questions::Caller;
    let asked = Arc::new(Asked::default());
    let f = Fixture::new(asked.clone(), OperatorLimits::default());
    let confirms = f.forwarding.operator_confirms();
    let program = Connected::new();
    let (ctx, _rx) = ctx(7, 8);
    confirms.record_program(ctx.connection_id, program.evidence());
    let request = frame(FrameType::Request, 1, serde_json::json!({}));
    let caller = Caller {
        ctx,
        frame: request,
        identity: CallerIdentity::default(),
    };
    confirms.ask_to_reset_approvers(Some(caller)).await;
    confirms.ask_to_reset_approvers(None).await;
    assert_eq!(asked.take(), [Some(program.child.id()), None]);
}

#[tokio::test]
async fn asked_over_passes_the_named_program_to_the_prompt_provider() {
    use super::asked_over_tests::{ask_on, opened_by, send_asked_over};

    let asked = Arc::new(Asked::default());
    let f = Fixture::new(asked.clone(), OperatorLimits::default());
    let opener = f.module("opener", 10, "opener-nonce").await;
    let mut asking = f.module("asker", 11, "asker-nonce").await;
    opened_by(&f, &asking, "opener");
    let program = Connected::new();
    f.forwarding
        .operator_confirms()
        .record_program(opener.client.connection_id, program.evidence());
    assert!(send_asked_over(&f, &asking, ask_on(&asking, &opener))
        .await
        .is_empty());
    assert_eq!(body(&receive(&mut asking.rx).await)["outcome"], "confirmed");
    assert_eq!(asked.take(), [Some(program.child.id())]);
}

#[tokio::test]
async fn a_modules_question_is_asked_about_the_program_that_opened_its_route() {
    let asked = Arc::new(Asked::default());
    let f = Fixture::new(asked.clone(), OperatorLimits::default());
    let confirms = f.forwarding.operator_confirms();
    let program = Connected::new();
    let module = Connected::new();
    // The module's own process must not be asked about: HELLO forgets it.
    confirms.record_program(ConnectionId::new(20), module.evidence());
    let mut one = f.module("one", 20, "n1").await;
    confirms.record_program(one.client.connection_id, program.evidence());

    assert!(f.request(&one, 5, "pair a phone").await.is_empty());
    receive(&mut one.rx).await;
    assert_eq!(asked.take(), [Some(program.child.id())]);
    approve_for_client(&f, 20).await;
    assert_eq!(asked.take(), [None]);
}
