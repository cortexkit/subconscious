use std::{
    collections::BTreeMap,
    io::{self, Write},
};

use serde_json::{json, Value};

use super::super::stream::Events;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Refusal {
    SignIn,
    Other { retry: bool },
}

pub(super) fn refusal(message: &str) -> Refusal {
    // Pi normalizes upstream failures to an error string, not a structured
    // status. Do not send that string to the app; it can contain credentials.
    let lower = message.to_ascii_lowercase();
    let status = |n| {
        lower
            .split(|c: char| !c.is_ascii_digit())
            .any(|word| word == n)
    };
    let includes = |phrases: &[&str]| phrases.iter().any(|phrase| lower.contains(phrase));
    if status("401")
        || status("403")
        || includes(&[
            "unauthorized",
            "authentication",
            "invalid api key",
            "incorrect api key",
            "invalid_api_key",
            "expired token",
            "token expired",
            "no api key",
            "sign in",
        ])
    {
        Refusal::SignIn
    } else {
        let retry = ["408", "429", "500", "502", "503", "504"]
            .iter()
            .any(|&n| status(n))
            || includes(&[
                "timeout",
                "timed out",
                "overloaded",
                "rate limit",
                "rate_limit",
                "network",
                "fetch failed",
                "connection",
            ]);
        Refusal::Other { retry }
    }
}

#[derive(Default)]
pub(super) struct Secrets(Vec<String>);

impl Secrets {
    pub(super) fn add(&mut self, key: String) {
        if !key.is_empty() && !self.0.contains(&key) {
            self.0.push(key);
        }
    }

    pub(super) fn redact(&self, value: &str) -> String {
        self.drain(&mut value.to_owned(), true)
    }

    pub(super) fn contains_secret(&self, value: &str) -> bool {
        self.0.iter().any(|key| value.contains(key))
    }

    fn drain(&self, remaining: &mut String, finish: bool) -> String {
        if self.0.is_empty() {
            return std::mem::take(remaining);
        }
        let mut out = String::new();
        let mut bytes = remaining.as_str();
        while !bytes.is_empty() {
            if let Some(key) = self
                .0
                .iter()
                .filter(|key| bytes.starts_with(key.as_str()))
                .max_by_key(|key| key.len())
            {
                out.push_str("[redacted]");
                bytes = &bytes[key.len()..];
            } else if !finish && self.0.iter().any(|key| key.starts_with(bytes)) {
                // Hold only a possible key prefix. Pi can split a credential
                // anywhere across successive text_delta records.
                break;
            } else if let Some(c) = bytes.chars().next() {
                out.push(c);
                bytes = &bytes[c.len_utf8()..];
            }
        }
        remaining.drain(..remaining.len() - bytes.len());
        out
    }
}

pub(super) struct Answer {
    id: u64,
    text_segment: bool,
    pending: String,
    pub(super) stopping: bool,
    failure: Option<Refusal>,
    commands: BTreeMap<String, String>,
}

impl Answer {
    pub(super) fn new(id: u64) -> Self {
        Self {
            id,
            text_segment: false,
            pending: String::new(),
            stopping: false,
            failure: None,
            commands: BTreeMap::new(),
        }
    }

    pub(super) fn command_id(&self, argv: &str) -> Option<&str> {
        let mut matching = self.commands.iter().filter(|(_, command)| *command == argv);
        let (id, _) = matching.next()?;
        matching.next().is_none().then_some(id.as_str())
    }

    pub(super) fn event<W: Write>(
        &mut self,
        event: &Value,
        secrets: &Secrets,
        out: &mut Events<W>,
    ) -> io::Result<bool> {
        match event["type"].as_str() {
            Some("message_update") => {
                let update = &event["assistantMessageEvent"];
                match update["type"].as_str() {
                    Some("text_delta") => {
                        if let Some(delta) = update["delta"].as_str() {
                            self.text_segment = true;
                            self.pending.push_str(delta);
                            self.emit_text(secrets, out, false)?;
                        }
                    }
                    Some("text_end") => self.end_text(secrets, out)?,
                    _ => (),
                }
            }
            Some("message_end") if event["message"]["role"] == "assistant" => {
                self.end_text(secrets, out)?;
                self.failure = assistant_failure(&event["message"]);
            }
            Some("agent_end") if event["willRetry"] != true => {
                if let Some(message) = event["messages"].as_array().and_then(|messages| {
                    messages.iter().rev().find(|msg| msg["role"] == "assistant")
                }) {
                    self.failure = assistant_failure(message);
                }
            }
            Some("agent_settled") => {
                self.stopping |= event["aborted"] == true;
                return Ok(true);
            }
            Some("response")
                if event["command"] == "prompt"
                    && event["id"].as_str().and_then(|id| id.parse().ok()) == Some(self.id) =>
            {
                if event["success"] == false {
                    self.failure = Some(refusal(event["error"].as_str().unwrap_or_default()));
                    return Ok(true);
                }
                if event["data"]["disposition"] == "handled" {
                    return Ok(true);
                }
            }
            Some("tool_execution_start") if event["toolName"] == "bash" => {
                if let (Some(id), Some(command)) = (
                    event["toolCallId"].as_str(),
                    event["args"]["command"].as_str(),
                ) {
                    self.end_text(secrets, out)?;
                    self.commands.insert(id.to_owned(), command.to_owned());
                    out.emit("command_start", json!({"answer_id":self.id,"id":secrets.redact(id),"command":secrets.redact(command),"is_fix":is_fix(command)}))?;
                }
            }
            Some("tool_execution_end") => {
                if let Some(id) = event["toolCallId"]
                    .as_str()
                    .filter(|id| self.commands.remove(*id).is_some())
                {
                    let code = event["result"]["structuredContent"]["exit_code"].as_i64();
                    out.emit(
                        "command_end",
                        json!({"id":secrets.redact(id),"exit_code":code}),
                    )?;
                }
            }
            _ => (),
        }
        Ok(false)
    }

    fn emit_text<W: Write>(
        &mut self,
        secrets: &Secrets,
        out: &mut Events<W>,
        finish: bool,
    ) -> io::Result<()> {
        let text = secrets.drain(&mut self.pending, finish);
        if !text.is_empty() {
            out.emit("reply_delta", json!({"answer_id":self.id,"text":text}))?;
        }
        Ok(())
    }

    fn end_text<W: Write>(&mut self, secrets: &Secrets, out: &mut Events<W>) -> io::Result<()> {
        if self.text_segment {
            self.text_segment = false;
            self.emit_text(secrets, out, true)?;
            out.emit("reply_end", json!({"answer_id":self.id}))?;
        }
        Ok(())
    }

    pub(super) fn idle<W: Write>(
        mut self,
        secrets: &Secrets,
        out: &mut Events<W>,
    ) -> io::Result<Option<Refusal>> {
        self.end_text(secrets, out)?;
        out.emit("idle", json!({"answer_id":self.id}))?;
        Ok(if self.stopping { None } else { self.failure })
    }
}

fn assistant_failure(message: &Value) -> Option<Refusal> {
    (message["stopReason"] == "error")
        .then(|| refusal(message["errorMessage"].as_str().unwrap_or_default()))
}

fn is_fix(command: &str) -> bool {
    let Some((executable, args)) = command.trim_start().split_once(" doctor ") else {
        return false;
    };
    let executable = executable.trim_matches(['\'', '"']);
    matches!(executable.rsplit(['/', '\\']).next(), Some("ck" | "ck.exe"))
        && args.split_ascii_whitespace().next() == Some("--fix")
}
