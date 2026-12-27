use std::{
    io::{self, Write},
    path::Path,
    sync::mpsc::{Receiver, RecvTimeoutError},
    thread,
    time::{Duration, Instant},
};

use serde_json::{json, Value};
use subc_core::doctor::rescue::{
    TalkFiles, TalkSetup, TalkTools, TALK_API_KEY_PROVIDERS, TALK_PROVIDERS,
};

use super::{from::FromFailure, nested, stream::Events};
use answer::{Answer, Refusal, Secrets};
use input::{Command, Input};
use pi::Pi;

mod answer;
mod input;
mod pi;
mod prompt;

#[cfg(test)]
mod tests;

const POLL: Duration = Duration::from_millis(50);
const START_TIMEOUT: Duration = Duration::from_secs(15);
const ABORT_TIMEOUT: Duration = Duration::from_secs(5);
const PI_EXITED: &str = "The rescue agent exited unexpectedly.";

use super::stream::with_cause;
use subc_core::causes::{doctor::*, new};

enum Failure {
    Output(io::Error),
    Operational(&'static str),
    Known(&'static str, cortexkit_causes::StaticCauseDefinition),
}

impl From<io::Error> for Failure {
    fn from(error: io::Error) -> Self {
        Self::Output(error)
    }
}

type TalkResult<T> = Result<T, Failure>;

pub(super) fn run<W: Write>(
    events: &mut Events<W>,
    from: Option<&FromFailure>,
    parent_window: Option<u64>,
) -> io::Result<i32> {
    events.emit(
        "start",
        json!({"mode":"agent", "from":from.map(|failure| json!({"module":failure.module}))}),
    )?;
    finish(events, |events| live(events, from, parent_window))
}

fn finish<W: Write>(
    events: &mut Events<W>,
    run: impl FnOnce(&mut Events<W>) -> TalkResult<()>,
) -> io::Result<i32> {
    let code = match run(events) {
        Ok(()) => 0,
        Err(Failure::Operational(sentence)) => {
            events.emit(
                "error",
                with_cause(json!({"sentence":sentence}), new(AGENT_FAILED)),
            )?;
            1
        }
        Err(Failure::Known(sentence, definition)) => {
            events.emit(
                "error",
                with_cause(json!({"sentence":sentence}), new(definition)),
            )?;
            1
        }
        Err(Failure::Output(error)) => return Err(error),
    };
    events.emit("end", json!({"exit_code":code}))?;
    Ok(code)
}

fn live<W: Write>(
    events: &mut Events<W>,
    from: Option<&FromFailure>,
    parent_window: Option<u64>,
) -> TalkResult<()> {
    let (tx, rx) = input::start()
        .map_err(|_| Failure::Operational("The doctor talk could not read commands."))?;
    let setup = TalkSetup::open()
        .map_err(|_| Failure::Operational("The rescue profile could not be opened."))?;
    let Some(tools) = tools(&setup, events, &rx)? else {
        return Ok(());
    };
    let mut provider = tools
        .provider(&setup)
        .map_err(|_| Failure::Known("Pi sign-in is unavailable.", AGENT_SIGN_IN_NEEDED))?;
    let mut talk = Talk::default();
    let saved_keys = setup.saved_api_keys().map_err(|_| {
        Failure::Operational("The rescue profile's saved credentials could not be read.")
    })?;
    for key in saved_keys {
        talk.secrets.add(key);
    }
    let mut storage = None;
    let mut consented = None;
    let mut sentence = None;
    for generation in 1.. {
        let provider_for_run = match provider.take() {
            Some(provider) => provider,
            None => match sign_in(events, &rx, &mut talk.secrets, sentence, |provider, key| {
                tools.api_key(&setup, provider, key)
            })? {
                Some(provider) => provider,
                None => return Ok(()),
            },
        };
        if storage.is_none() {
            let session = setup.session().map_err(|_| {
                Failure::Operational("The doctor talk directory could not be created.")
            })?;
            let prompt = prompt::build(&setup, from)
                .filter(|text| prompt::within_limit(text))
                .ok_or(Failure::Operational(
                    "The rescue consent text could not be prepared.",
                ))?;
            let path = session
                .write("consent.txt", prompt.as_bytes())
                .map_err(|_| {
                    Failure::Operational("The rescue consent file could not be written.")
                })?;
            let broker = nested::Broker::new(TalkFiles::open(session.path())?, parent_window)
                .map_err(|_| {
                    Failure::Operational("The nested doctor fix files could not be prepared.")
                })?;
            // The broker drops first so any running worker can finish before
            // the session removes its files.
            storage = Some((broker, session, prompt, path));
        }
        let (broker, session, text, path) = storage.as_mut().expect("talk directory exists");
        let command = tools
            .rpc_command(
                &setup,
                session,
                provider_for_run,
                parent_window,
                broker.token(),
            )
            .map_err(|_| Failure::Operational("Pi could not be started in the rescue profile."))?;
        let mut pi = Pi::spawn(command, generation, &tx)
            .map_err(|_| Failure::Operational("Pi could not be started."))?;
        let Some(model) = read_model(events, &rx, &mut pi, provider_for_run)? else {
            pi.shutdown();
            return Ok(());
        };
        if talk.secrets.contains_secret(&model.id) || talk.secrets.contains_secret(&model.provider)
        {
            return Err(Failure::Operational("Pi returned an invalid rescue model."));
        }
        if consented.as_ref() != Some(&model) {
            if !consent(events, &rx, &mut pi, &model, text.len(), path)? {
                pi.shutdown();
                return Ok(());
            }
            consented = Some(model);
        }
        events.emit("ready", json!({}))?;
        let ending = talk.dialogue(events, &rx, &mut pi, text, Some(broker))?;
        pi.shutdown();
        match ending {
            Ending::Closed => return Ok(()),
            Ending::SignIn => sentence = Some("The provider refused the rescue sign-in."),
        }
    }
    unreachable!("talk ends on stdin close or an operational failure")
}

fn tools<W: Write>(
    setup: &TalkSetup,
    events: &mut Events<W>,
    rx: &Receiver<Input>,
) -> TalkResult<Option<TalkTools>> {
    let installed = setup
        .installed()
        .map_err(|_| Failure::Operational("The rescue tools could not be checked."))?;
    if installed.is_some() {
        return Ok(installed);
    }
    install(events, rx, || setup.install())
}

fn install<W: Write, T, E>(
    events: &mut Events<W>,
    rx: &Receiver<Input>,
    install: impl FnOnce() -> Result<T, E>,
) -> TalkResult<Option<T>> {
    // npm and the pinned Node installer do not expose measured transfer sizes.
    // In both setup events an unknown byte count is null, not zero or absent.
    events.emit("setup_needed", json!({"download_bytes":null}))?;
    if wait_command(events, rx, |command| {
        matches!(command, Command::Setup).then_some(())
    })?
    .is_none()
    {
        return Ok(None);
    }
    events.emit(
        "setup_progress",
        json!({"done_bytes":null,"total_bytes":null}),
    )?;
    let tools = install().map_err(|_| {
        Failure::Known(
            "The pinned rescue tools could not be installed.",
            AGENT_SETUP_FAILED,
        )
    })?;
    events.emit("setup_done", json!({}))?;
    Ok(Some(tools))
}

fn wait_command<W: Write, T>(
    events: &mut Events<W>,
    rx: &Receiver<Input>,
    accept: impl Fn(Command) -> Option<T>,
) -> TalkResult<Option<T>> {
    loop {
        match rx.recv() {
            Ok(Input::App(command)) => match command.and_then(&accept) {
                Some(command) => return Ok(Some(command)),
                None => bad_command(events)?,
            },
            Ok(Input::Eof) | Err(_) => return Ok(None),
            _ => (),
        }
    }
}

fn sign_in<W: Write, E>(
    events: &mut Events<W>,
    rx: &Receiver<Input>,
    secrets: &mut Secrets,
    mut sentence: Option<&str>,
    mut check_key: impl FnMut(&str, &str) -> Result<bool, E>,
) -> TalkResult<Option<&'static str>> {
    loop {
        let mut fields = json!({"providers":TALK_PROVIDERS,"api_key_providers":TALK_API_KEY_PROVIDERS,
            "terminal_command":"ck doctor --agent"});
        if let Some(sentence) = sentence.take() {
            fields["sentence"] = json!(sentence);
            fields = with_cause(fields, new(AGENT_SIGN_IN_NEEDED));
        }
        events.emit("signin_needed", fields)?;
        let accepted = wait_command(events, rx, |command| match command {
            Command::ApiKey { provider, key } => TALK_API_KEY_PROVIDERS
                .iter()
                .find(|&&item| item == provider)
                .map(|&provider| (provider, key)),
            _ => None,
        })?;
        let Some((provider, key)) = accepted else {
            return Ok(None);
        };
        match check_key(provider, &key) {
            Ok(true) => {
                secrets.add(key);
                events.emit("signin_done", json!({"provider":provider}))?;
                return Ok(Some(provider));
            }
            Ok(false) => events.emit(
                "signin_failed",
                with_cause(
                    json!({"sentence":"Pi did not accept that API key."}),
                    new(AGENT_SIGN_IN_FAILED),
                ),
            )?,
            Err(_) => {
                return Err(Failure::Operational(
                    "The rescue login file could not be updated safely.",
                ))
            }
        }
    }
}

#[derive(PartialEq, Eq)]
struct Model {
    provider: String,
    id: String,
}

fn read_model<W: Write>(
    events: &mut Events<W>,
    rx: &Receiver<Input>,
    pi: &mut Pi,
    expected: &str,
) -> TalkResult<Option<Model>> {
    const NO_MODEL: Failure =
        Failure::Operational("Pi could not select a model from the signed-in provider.");
    let Some(state) = rpc_response(events, rx, pi, "get_state", json!({}))? else {
        return Ok(None);
    };
    if let Some(model) = Model::for_provider(&state["model"], expected) {
        return Ok(Some(model));
    }
    // --provider only constrains Pi's CLI model selection when --model is also
    // set. A saved default from another login must not decide who gets the prompt.
    let Some(catalog) = rpc_response(events, rx, pi, "get_available_models", json!({}))? else {
        return Ok(None);
    };
    let selected = catalog["models"]
        .as_array()
        .and_then(|models| {
            models
                .iter()
                .find_map(|model| Model::for_provider(model, expected))
        })
        .ok_or(NO_MODEL)?;
    let Some(actual) = rpc_response(
        events,
        rx,
        pi,
        "set_model",
        json!({"provider":expected,"modelId":selected.id}),
    )?
    else {
        return Ok(None);
    };
    if Model::for_provider(&actual, expected).as_ref() == Some(&selected) {
        Ok(Some(selected))
    } else {
        Err(NO_MODEL)
    }
}

impl Model {
    fn for_provider(model: &Value, expected: &str) -> Option<Self> {
        let id = model["id"].as_str().filter(|id| !id.is_empty())?;
        (model["provider"] == expected).then(|| Self {
            provider: expected.to_owned(),
            id: id.to_owned(),
        })
    }
}

fn rpc_response<W: Write>(
    events: &mut Events<W>,
    rx: &Receiver<Input>,
    pi: &mut Pi,
    command: &str,
    mut fields: Value,
) -> TalkResult<Option<Value>> {
    fields["type"] = json!(command);
    fields["id"] = json!(command);
    if !pi.send(fields) {
        return Err(Failure::Operational(PI_EXITED));
    }
    let deadline = Instant::now() + START_TIMEOUT;
    while Instant::now() < deadline {
        match receive(rx, pi)? {
            Some(Input::Eof) => return Ok(None),
            Some(Input::App(_)) => bad_command(events)?,
            Some(Input::Pi(_, mut record))
                if record["type"] == "response"
                    && record["command"] == command
                    && record["id"] == command =>
            {
                if record["success"] == true {
                    return Ok(Some(record["data"].take()));
                }
                break;
            }
            _ => (),
        }
    }
    Err(Failure::Operational(
        "Pi could not verify its rescue model.",
    ))
}

fn consent<W: Write>(
    events: &mut Events<W>,
    rx: &Receiver<Input>,
    pi: &mut Pi,
    model: &Model,
    bytes: usize,
    path: &Path,
) -> TalkResult<bool> {
    events.emit(
        "consent_needed",
        json!({"provider":model.provider,"model":model.id,"bytes":bytes,"text_path":path}),
    )?;
    loop {
        match receive(rx, pi)? {
            Some(Input::App(Some(Command::Consent { accept }))) => return Ok(accept),
            Some(Input::App(_)) => bad_command(events)?,
            Some(Input::Eof) => return Ok(false),
            _ => (),
        }
    }
}

fn receive(rx: &Receiver<Input>, pi: &mut Pi) -> TalkResult<Option<Input>> {
    match rx.recv_timeout(POLL) {
        Ok(Input::PiClosed(generation)) if generation == pi.generation() => {
            Err(Failure::Operational(PI_EXITED))
        }
        Ok(Input::Pi(generation, _)) if generation != pi.generation() => Ok(None),
        Ok(input) => Ok(Some(input)),
        Err(RecvTimeoutError::Timeout) if pi.exited() => Err(Failure::Operational(PI_EXITED)),
        Err(RecvTimeoutError::Timeout) => Ok(None),
        Err(RecvTimeoutError::Disconnected) => Ok(Some(Input::Eof)),
    }
}

#[derive(Default)]
struct Talk {
    next_answer: u64,
    secrets: Secrets,
}

#[derive(Debug, PartialEq, Eq)]
enum Ending {
    Closed,
    SignIn,
}

impl Talk {
    fn dialogue<W: Write>(
        &mut self,
        events: &mut Events<W>,
        rx: &Receiver<Input>,
        pi: &mut Pi,
        consent_text: &str,
        mut broker: Option<&mut nested::Broker>,
    ) -> TalkResult<Ending> {
        let ending = self.converse(events, rx, pi, consent_text, &mut broker);
        if let Some(broker) = broker {
            if matches!(ending, Ok(Ending::SignIn)) {
                broker.pause()?;
            } else {
                broker.close()?;
            }
            if !matches!(ending, Err(Failure::Output(_))) {
                // Pi no longer owns a running command once the answer has
                // ended. A detached fix can still report its remaining events.
                loop {
                    self.poll_fixes(events, broker, None)?;
                    if !broker.running() {
                        break;
                    }
                    thread::sleep(nested::POLL);
                }
            }
        }
        ending
    }

    fn poll_fixes<W: Write>(
        &self,
        events: &mut Events<W>,
        broker: &mut nested::Broker,
        answer: Option<&Answer>,
    ) -> TalkResult<()> {
        broker.poll(
            events,
            |argv| {
                answer
                    .and_then(|answer| answer.command_id(argv))
                    .map(|id| self.secrets.redact(id))
            },
            |value| self.secrets.redact(value),
        )?;
        Ok(())
    }

    fn converse<W: Write>(
        &mut self,
        events: &mut Events<W>,
        rx: &Receiver<Input>,
        pi: &mut Pi,
        consent_text: &str,
        broker: &mut Option<&mut nested::Broker>,
    ) -> TalkResult<Ending> {
        let mut answer: Option<Answer> = None;
        let mut first = true;
        let mut closing = None;
        loop {
            let input = receive(rx, pi);
            if let Some(deadline) = closing {
                if input.is_err() || Instant::now() >= deadline {
                    // The app closed stdin: the answer is over even if Pi did
                    // not acknowledge abort before shutdown.
                    if let Some(answer) = answer.take() {
                        answer.idle(&self.secrets, events)?;
                    }
                    return Ok(Ending::Closed);
                }
            }
            match input? {
                Some(Input::App(Some(Command::Ask { .. }))) if answer.is_some() => {
                    events.emit(
                        "error",
                        with_cause(json!({"code":"busy","sentence":"The rescue agent is still answering."}), new(AGENT_BUSY)),
                    )?;
                }
                Some(Input::App(Some(Command::Ask { text }))) => {
                    if let Some(broker) = broker.as_mut() {
                        broker.resume();
                    }
                    self.next_answer += 1;
                    let message = if std::mem::take(&mut first) {
                        format!("{consent_text}{}{text}", prompt::QUESTION_SEPARATOR)
                    } else {
                        text
                    };
                    if !pi.send(json!({"type":"prompt","id":self.next_answer.to_string(),"message":message})) {
                        return Err(Failure::Operational(PI_EXITED));
                    }
                    answer = Some(Answer::new(self.next_answer));
                }
                Some(Input::App(Some(Command::Stop)))
                    if answer.is_some()
                        || broker.as_ref().is_some_and(|broker| broker.running()) =>
                {
                    if let Some(broker) = broker.as_mut() {
                        broker.pause()?;
                    }
                    if let Some(running) = answer.as_mut() {
                        if !std::mem::replace(&mut running.stopping, true)
                            && !pi.send(json!({"type":"abort"}))
                        {
                            return Err(Failure::Operational(PI_EXITED));
                        }
                    }
                }
                Some(Input::App(_)) => bad_command(events)?,
                Some(Input::Eof) => {
                    if let Some(broker) = broker.as_mut() {
                        broker.close()?;
                    }
                    let Some(running) = answer.as_mut() else {
                        return Ok(Ending::Closed);
                    };
                    if !std::mem::replace(&mut running.stopping, true)
                        && !pi.send(json!({"type":"abort"}))
                    {
                        answer
                            .take()
                            .expect("answer is running")
                            .idle(&self.secrets, events)?;
                        return Ok(Ending::Closed);
                    }
                    closing = Some(Instant::now() + ABORT_TIMEOUT);
                }
                Some(Input::Pi(_, record)) => {
                    if let Some(running) = answer.as_mut() {
                        if running.event(&record, &self.secrets, events)? {
                            if let Some(broker) = broker.as_mut() {
                                broker.suspend();
                            }
                            let failure = answer
                                .take()
                                .expect("answer is running")
                                .idle(&self.secrets, events)?;
                            if closing.is_some() {
                                return Ok(Ending::Closed);
                            }
                            match failure {
                                Some(Refusal::SignIn) => return Ok(Ending::SignIn),
                                Some(Refusal::Other { retry }) => {
                                    events.emit("error", with_cause(json!({"sentence":"The provider could not answer this question.","retry":retry}), new(AGENT_PROVIDER_FAILED)))?;
                                    events.emit("ready", json!({}))?;
                                }
                                None => (),
                            }
                        }
                    }
                }
                _ => (),
            }
            if closing.is_none() {
                if let Some(broker) = broker.as_mut() {
                    self.poll_fixes(events, broker, answer.as_ref())?;
                }
            }
        }
    }
}

fn bad_command<W: Write>(events: &mut Events<W>) -> io::Result<()> {
    events.emit(
        "error",
        with_cause(
            json!({"code":"bad_command","sentence":"The command is invalid or not available now."}),
            new(AGENT_BAD_COMMAND),
        ),
    )
}
