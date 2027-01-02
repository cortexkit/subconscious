//! `ck backup now`: one backup, followed to its end.

use std::pin::pin;

use super::{
    super::CkError,
    screen::{Interrupt, Screen},
    service::{Failure, Service},
    state::{Overview, Standing},
    words::{as_sentence, now_ms},
};

/// How the backup ended.
enum End {
    Uploaded,
    /// It was made, or it wasn't, but it isn't in the cloud.
    Not(String),
}

pub(super) async fn run(service: &Service, ckni: bool) -> Result<(), CkError> {
    let mut interrupt = Interrupt::listen();
    let mut screen = Screen::new(ckni);
    let before = service.overview().await?;
    if !matches!(before.standing(), Standing::On | Standing::Paused) {
        return Err(before.told().into_error());
    }
    let started = now_ms();
    screen.say("Starting a backup…");
    let end = tokio::select! {
        biased;
        () = interrupt.pressed() => {
            screen.clear_progress();
            println!();
            eprintln!("ck stopped waiting. The backup goes on by itself.\nTo see how it goes, run: ck backup");
            return Err(CkError::RenderedExit { exit_code: 130 });
        }
        end = follow(service, &mut screen, started) => {
            screen.clear_progress();
            end?
        }
    };
    let after = service.overview().await?;
    match end {
        End::Uploaded => {
            println!("The backup is done.");
            if after.0["state"] == "failing" {
                if let Some(problem) = after.sentence() {
                    println!("{problem}");
                }
            }
            println!("{}", after.facts().join("\n"));
            Ok(())
        }
        End::Not(why) => {
            let next = if after.standing() == Standing::Paused {
                "\nTo go on, run: ck backup on"
            } else {
                ""
            };
            Err(CkError::Message(format!("{why}{next}")))
        }
    }
}

async fn follow(service: &Service, screen: &mut Screen, started: u64) -> Result<End, CkError> {
    let mut watch = service.watch();
    // The module answers only when the whole backup has ended.
    let mut run = pin!(service.run_backup());
    let mut answered = false;
    // Set when the watch alone has to say when it's over.
    let mut since = None;
    loop {
        tokio::select! {
            biased;
            reply = &mut run, if !answered => {
                answered = true;
                match reply {
                    Ok(reply) if reply["published"] == true => return Ok(End::Uploaded),
                    Ok(reply) => {
                        let why = match how_it_ended(service, started).await {
                            Some(End::Not(why)) => why,
                            _ if reply["uploadSteppedAside"] == true => {
                                as_sentence(reply["detail"].as_str().unwrap_or_default())
                            }
                            _ => NOT_UPLOADED.into(),
                        };
                        return Ok(End::Not(why));
                    }
                    Err(Failure::Refused(body)) if body.code == "busy" => {
                        if service.overview().await?.progress().is_none() {
                            return Err(service.explain(Failure::Refused(body)).await);
                        }
                        screen.say("A backup is being made already. This follows it.");
                        since = Some(0);
                    }
                    Err(Failure::Lost) => since = Some(started),
                    Err(failure) => return Err(service.explain(failure).await),
                }
                // Its first item is the state after the answer, not one from before it.
                watch = service.watch();
            }
            overview = watch.next() => {
                let overview = overview?;
                if let Some(since) = since.filter(|_| overview.progress().is_none()) {
                    return how_it_ended(service, since).await.ok_or_else(|| {
                        CkError::Message(
                            "The backup ended, but it isn't clear how. To see when the last one was made, run: ck backup".into(),
                        )
                    });
                }
                show(&overview, screen);
            }
        }
    }
}

fn show(overview: &Overview, screen: &mut Screen) {
    if let (Some(text), Some(step)) = (overview.progress(), overview.progress_step()) {
        screen.progress(&text, step);
    }
}

const NOT_UPLOADED: &str = "The backup was made on this computer, but it isn't in the cloud yet.";

/// The newest entry of the module's history, if it began at `since` or later.
async fn how_it_ended(service: &Service, since: u64) -> Option<End> {
    let history = service.read("backup.history").await.ok()?;
    let newest = history["items"].as_array()?.first()?;
    if newest["startedAt"].as_u64()? < since {
        return None;
    }
    let why = |otherwise: &str| {
        End::Not(
            newest["reason"]
                .as_str()
                .filter(|reason| !reason.trim().is_empty())
                .map_or_else(|| otherwise.to_owned(), as_sentence),
        )
    };
    Some(match newest["outcome"].as_str() {
        Some("published") => End::Uploaded,
        Some("staged") => why(NOT_UPLOADED),
        Some("skipped") => why("No backup was made."),
        _ => why("The backup failed."),
    })
}
