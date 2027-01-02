//! `ck backup on`: the one step that the current state allows, and then the way until
//! backup is on or somebody said no.

use std::{pin::pin, time::Duration};

use serde_json::{json, Value};
use subc_core::stack::{UNANSWERED_AFTER, WAITS_ON_THE_SCREEN};
use tokio::time::{sleep, timeout};

use super::{
    super::CkError,
    screen::{ask, has_a_person, Interrupt, Screen},
    service::Service,
    state::{Overview, Standing},
    words::{reason, size},
    GIGABYTE,
};

/// How long the module may take to find out whether backup can be turned on.
const FINDING_OUT: Duration = Duration::from_secs(60);
const INCLUDED: &str = "your chats, memories and settings, and the projects with an .engram file";

pub(super) struct Wish {
    pub(super) limit_gb: Option<u64>,
    pub(super) yes: bool,
    pub(super) ckni: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Step {
    Enable,
    Join,
}

pub(super) async fn run(service: &Service, wish: &Wish) -> Result<(), CkError> {
    let mut interrupt = Interrupt::listen();
    let mut screen = Screen::new(wish.ckni);
    let overview = find_out(service, &mut screen, &mut interrupt).await?;
    let standing = overview.standing();
    let step = match standing {
        Standing::Off | Standing::Failed => Step::Enable,
        Standing::Join | Standing::Copied => Step::Join,
        Standing::WaitingForPerson | Standing::SettingUp => {
            // An earlier command or another device asked already.
            return follow(service, overview, &mut screen, &mut interrupt).await;
        }
        Standing::On => {
            println!("{}", overview.told().text());
            return limit_stays(wish);
        }
        Standing::Paused => {
            service.change("backup.resume", json!({})).await?;
            println!("Backup goes on.");
            println!("{}", service.overview().await?.facts().join("\n"));
            return limit_stays(wish);
        }
        _ => return Err(overview.told().into_error()),
    };

    for line in announcement(&overview, step, wish.limit_gb) {
        println!("{line}");
    }
    if !wish.yes {
        if !has_a_person(wish.ckni) {
            return Err(CkError::Usage(
                "Nobody can answer here, so nothing was changed. To say yes beforehand, run: ck backup on --yes"
                    .into(),
            ));
        }
        let question = match step {
            Step::Enable => "Turn on backup?",
            Step::Join => "Back up this computer with them?",
        };
        let question = match standing {
            Standing::Copied => "Give this computer a backup of its own?",
            _ => question,
        };
        match ask(question, &mut interrupt).await? {
            Some(true) => {}
            Some(false) => {
                println!("Nothing was changed.");
                return Ok(());
            }
            None => {
                eprintln!("Nothing was changed.");
                return Err(CkError::RenderedExit { exit_code: 130 });
            }
        }
    }
    screen.say("Turning on backup…");

    // With a join, the yes is given on another device, unless this computer looks like a
    // copy.
    let asks_here = step == Step::Enable || standing == Standing::Copied;
    if asks_here {
        screen.leave_to_the_question();
    }
    let request = async {
        match step {
            Step::Enable => {
                let quota = wish.limit_gb.unwrap_or(super::DEFAULT_LIMIT_GB) * GIGABYTE;
                service
                    .change("engram.backup_enable", json!({"quotaBytes": quota}))
                    .await
            }
            Step::Join => service.change("engram.backup_join", json!({})).await,
        }
    };
    let reply = {
        let mut request = pin!(request);
        let mut quiet = pin!(sleep(UNANSWERED_AFTER));
        let mut told = !asks_here;
        loop {
            tokio::select! {
                biased;
                () = interrupt.pressed() => return Err(stopped(None, &mut screen)),
                reply = &mut request => break reply,
                () = &mut quiet, if !told => {
                    told = true;
                    screen.say(WAITS_ON_THE_SCREEN);
                }
            }
        }
    };
    let first = match reply {
        Ok(reply) => Overview::of_setup(&reply),
        // Somebody else was faster. Then there is something to follow, too.
        Err(CkError::Rejected {
            code: Some(code), ..
        }) if code == "already_running" => service.overview().await?,
        Err(error) => {
            screen.take_back();
            return Err(error);
        }
    };
    follow(service, first, &mut screen, &mut interrupt).await
}

/// The current state, once the module knows whether backup can be turned on at all.
async fn find_out(
    service: &Service,
    screen: &mut Screen,
    interrupt: &mut Interrupt,
) -> Result<Overview, CkError> {
    let overview = service.overview().await?;
    if overview.standing() != Standing::Checking {
        return Ok(overview);
    }
    screen.say("Finding out whether backup can be turned on here…");
    let mut watch = service.watch();
    let found_out = timeout(FINDING_OUT, async {
        loop {
            let overview = watch.next().await?;
            if overview.standing() != Standing::Checking {
                return Ok::<_, CkError>(overview);
            }
        }
    });
    tokio::select! {
        () = interrupt.pressed() => {
            eprintln!("Nothing was changed.");
            Err(CkError::RenderedExit { exit_code: 130 })
        }
        found_out = found_out => match found_out {
            Ok(overview) => overview,
            Err(_) => Err(overview.told().into_error()),
        }
    }
}

/// What happens after a yes. It stands there before anything is asked of the module.
fn announcement(overview: &Overview, step: Step, limit_gb: Option<u64>) -> Vec<String> {
    let setup = overview.setup();
    let mut lines = Vec::new();
    match (step, overview.standing()) {
        (Step::Enable, _) => {
            lines.extend(overview.0["code"].as_str().and(overview.sentence()));
            let limit = limit_gb.unwrap_or(super::DEFAULT_LIMIT_GB) * GIGABYTE;
            lines.push(format!(
                "This turns on the cloud backup of this computer. The first backup starts at once. It includes {INCLUDED}."
            ));
            lines.push(format!(
                "Your backups can take up to {}. At that limit, new backups stop, and nothing is deleted.",
                size(limit)
            ));
            lines.extend(price(&setup["offer"], limit));
            return lines;
        }
        (Step::Join, Standing::Copied) => {
            lines.extend(overview.sentence());
            lines.push(
                "This gives this computer a backup of its own. The other one keeps what it has."
                    .into(),
            );
        }
        (Step::Join, _) if setup["state"] == "needs_approval" => {
            lines.push(overview.others());
        }
        (Step::Join, _) => {
            lines.extend(overview.sentence());
            lines.push("This lets it use your backups again.".into());
        }
    }
    lines.push(format!(
        "The first backup of this computer starts as soon as it is let in. It includes {INCLUDED}."
    ));
    if overview.standing() != Standing::Copied {
        lines.push("Every computer in your backup can read everything in it. Somebody has to say yes in Alfonso on one of the others or on your phone.".into());
    }
    if setup["waitingBackups"]["count"]
        .as_u64()
        .is_some_and(|count| count > 0)
    {
        lines.push(
            "A backup that still waits here to be uploaded is replaced with a new one.".into(),
        );
    }
    lines.push(match (limit_gb, overview.0["limitBytes"].as_u64()) {
        (Some(_), _) => LIMIT_STAYS.into(),
        (None, Some(limit)) => format!(
            "The limit of {} counts for all your computers together.",
            size(limit)
        ),
        (None, None) => "The limit that you chose counts for all your computers together.".into(),
    });
    lines
}

const LIMIT_STAYS: &str = "--limit counts only when backup is turned on for the first time. The limit of your account stays as it is. You can change it in Alfonso.";

fn limit_stays(wish: &Wish) -> Result<(), CkError> {
    if wish.limit_gb.is_some() {
        println!("{LIMIT_STAYS}");
    }
    Ok(())
}

/// What a full backup costs, where the module names a price in dollars.
fn price(offer: &Value, limit: u64) -> Option<String> {
    if offer["currency"] != "USD" {
        return None;
    }
    let per_gigabyte: u64 = offer["storagePerGbMonthNanos"].as_str()?.parse().ok()?;
    let nanos = per_gigabyte.checked_mul(limit / GIGABYTE)?;
    let cents = nanos.div_ceil(10_000_000);
    Some(format!(
        "Storing a full {} costs about ${}.{:02} a month. Backing up and restoring also use some credit.",
        size(limit),
        cents / 100,
        cents % 100
    ))
}

/// Says how it goes until backup is on, or until it's clear that it doesn't get on.
async fn follow(
    service: &Service,
    first: Overview,
    screen: &mut Screen,
    interrupt: &mut Interrupt,
) -> Result<(), CkError> {
    let mut watch = service.watch();
    let mut overview = first;
    let mut asked_here = false;
    loop {
        let setup = overview.setup();
        match overview.standing() {
            Standing::WaitingForPerson if setup["waitingFor"].is_object() => {
                screen.take_back();
                screen.say(&format!(
                    "{}\nThis waits for the answer. You can also press Ctrl-C; the question then stays open.",
                    overview.where_to_say_yes()
                ));
            }
            Standing::WaitingForPerson => {
                asked_here = true;
                screen.say(WAITS_ON_THE_SCREEN);
            }
            Standing::SettingUp | Standing::Checking => {
                if std::mem::take(&mut asked_here) {
                    screen.take_back();
                }
                if let Some(why) = reason(setup) {
                    screen.say(&why);
                }
            }
            Standing::On | Standing::Paused => {
                screen.take_back();
                // The answer to the request itself holds no times.
                if overview.0["state"].is_null() {
                    overview = service.overview().await?;
                }
                println!("{}", overview.told().text());
                return Ok(());
            }
            _ => {
                screen.take_back();
                if overview.0["state"].is_null() {
                    overview = service.overview().await?;
                }
                return Err(overview.told().into_error());
            }
        }
        overview = tokio::select! {
            biased;
            () = interrupt.pressed() => return Err(stopped(Some(&overview), screen)),
            next = watch.next() => match next {
                Ok(next) => next,
                Err(error) => {
                    screen.take_back();
                    return Err(error);
                }
            },
        };
    }
}

/// After Ctrl-C. The request lives in the module and goes on without `ck`.
fn stopped(overview: Option<&Overview>, screen: &mut Screen) -> CkError {
    screen.take_back();
    println!();
    let waits = overview.is_some_and(|overview| overview.standing() == Standing::WaitingForPerson);
    let what = match overview {
        Some(overview) if waits => format!(
            "ck stopped waiting, but the question stays open. {}",
            overview.where_to_say_yes()
        ),
        _ => "ck stopped waiting. CortexKit goes on with turning on backup.".into(),
    };
    eprintln!("{what}\nTo see how it goes, run: ck backup");
    CkError::RenderedExit { exit_code: 130 }
}
