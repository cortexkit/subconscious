use super::*;

use super::super::super::{machine_cli, CkError};
use add_computer::{accept, AcceptNotice, AcceptRefusal, Acceptance};

const SCHEMA: &str = "ck.setup.join/v1";
pub(super) const SETUP_RUNNING: &str =
    "Setup or an update is changing this computer. Try again when it has finished.";

fn emit(event: &str, mut fields: Value) {
    fields["schema"] = json!(SCHEMA);
    fields["event"] = json!(event);
    let mut out = io::stdout().lock();
    let _ = writeln!(out, "{fields}").and_then(|()| out.flush());
}

fn refuse(refusal: AcceptRefusal, exit_code: i32) -> CkError {
    emit("refused", json!(refusal));
    CkError::RenderedExit { exit_code }
}

fn refusal(code: &str, message: &str, exit_code: i32) -> CkError {
    refuse(AcceptRefusal::new(code, message), exit_code)
}

pub(in super::super::super) async fn run(
    program: &Path,
    subc: Option<&Path>,
    retry: bool,
) -> Result<(), CkError> {
    let _hold = match subc_core::setup::hub_join_later::take_lock() {
        Ok(Some(hold)) => hold,
        Ok(None) => return Err(refusal("setup_running", SETUP_RUNNING, 4)),
        Err(_) => {
            return Err(refusal(
                "installation_unavailable",
                "Could not lock this installation. Run `ck setup` if it is not installed yet.",
                3,
            ))
        }
    };
    let later = Later::read(now_ms()).map_err(|_| {
        refusal(
            "retry_unavailable",
            "Could not remove the note to connect this computer later. Check this installation and try again.",
            4,
        )
    })?;
    if retry && later.retry().is_none_or(|record| !record.ready(now_ms())) {
        return Ok(());
    }
    let calls = connect(subc).await.map_err(|_| {
        refusal(
            "service_unavailable",
            "Could not reach the CortexKit service. Start it, then try again.",
            3,
        )
    })?;
    if machine_cli::refuse_if_held(subc).await.is_err() {
        return Err(refusal(
            "computer_unavailable",
            "This computer is not ready to join. Run `ck health` to see what is left.",
            4,
        ));
    }
    let mut flow = Window { calls, subc, later };
    if retry {
        return retry_join(&mut flow).await;
    }
    let account = match accept(program, subc, |notice| match notice {
        AcceptNotice::Accepted { asks: true } => emit("accepted", json!({"asks":true})),
        AcceptNotice::Accepted { asks: false } => emit("accepted", json!({})),
        AcceptNotice::ConfirmEarlierWork => emit("confirm", json!({"for":"earlier_work"})),
    })
    .await
    {
        Acceptance::Done(account) => account,
        Acceptance::Refused(refused, code) => {
            if refused.code == "not_in_account" {
                flow.clear_retry();
            }
            return Err(refuse(refused, code));
        }
    };
    let settlement = after_accepting(&mut flow, &account.added()).await;
    let mut done = json!(account);
    done["hub"] = json!(settlement.hub);
    emit("done", done);
    Ok(())
}

/// Consent must come from the person choosing Continue, never from the scheduler.
async fn retry_join(flow: &mut Window<'_>) -> Result<(), CkError> {
    let Some(devices) = flow.read(callosum::DEVICES_READ).await else {
        return Err(refusal(
            "devices_unavailable",
            "Connected Devices could not be reached. Try again later.",
            3,
        ));
    };
    let Some(current) = enrollment(&devices) else {
        return Ok(());
    };
    if !flow
        .later
        .retry()
        .is_some_and(|record| record.belongs_to(&current))
    {
        flow.clear_retry();
        return Err(refusal(
            "enrollment_changed",
            "This computer's enrollment changed. Run `ck setup join` to finish.",
            4,
        ));
    }
    if callosum::hub(&devices) == Ok(callosum::Hub::ThisComputer) {
        flow.clear_retry();
        return Ok(());
    }
    let works_with = body(&devices)["devices"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|peer| peer["device_class"] == "computer" && peer["trust"] == "verified")
        .map(|peer| (String::new(), peer["tunnel"] == "established"))
        .collect();
    let added = Added {
        works_with,
        ..Added::default()
    };
    let settlement = finish_acceptance(flow, &added, Some(devices)).await;
    emit("done", json!({"hub":settlement.hub}));
    Ok(())
}

struct Window<'a> {
    calls: CkClient,
    subc: Option<&'a Path>,
    later: Later,
}

fn working() {
    emit("working", json!({"sentence": SETTING_UP_HUB}));
}

impl Join for Window<'_> {
    async fn read(&mut self, method: &str) -> Option<Value> {
        self.calls
            .call(callosum::MODULE, method, json!({}))
            .await
            .ok()
    }

    async fn hub(&mut self, devices: &Value) -> ck_hub::SetupHub {
        ck_hub::setup_hub(&mut self.calls, devices).await
    }

    fn bus_is_configured(&self) -> bool {
        bus_is_configured()
    }

    async fn has_nothing(&mut self) -> bool {
        ck_hub::has_nothing(&mut self.calls).await
    }

    fn ask(&mut self, _: Question) -> Option<usize> {
        None
    }
    fn run(&mut self, _: &str, _: &[&str]) -> Option<i32> {
        None
    }
    fn notice(&mut self, _: &str) {}
    fn cannot_confirm(&mut self) -> Option<String> {
        None
    }
    fn interactive(&self) -> bool {
        false
    }

    async fn become_first(&mut self) -> Option<HubStep> {
        super::super::run_alone(self.subc, self.bus_is_configured(), working, false).await
    }

    async fn follow_unasked(&mut self, to: &str, _: Option<&str>) -> Follow {
        working();
        match ck_hub::follow_unasked(&mut self.calls, to).await {
            ck_hub::FollowUnasked::Joined => Follow::Joined,
            ck_hub::FollowUnasked::Question => Follow::Question,
            ck_hub::FollowUnasked::Failed(sentence) => Follow::Failed(sentence),
        }
    }

    fn retry_later(&mut self, enrollment: &Enrollment, not_before: Option<u64>) -> bool {
        save_retry(Some(&self.later), enrollment, not_before)
    }

    fn clear_retry(&mut self) {
        clear_retry(Some(&self.later));
    }
}
