use std::io::{BufRead, Write};

use serde::Deserialize;

use super::{
    host::{Child, Host, Io},
    Context,
};

#[derive(Clone, Copy, Debug)]
pub(super) enum Login {
    Claude,
    AnthropicKey,
    ChatGpt,
    OpenAiKey,
    Copilot,
}

impl Login {
    fn menu() -> &'static str {
        "  1. Claude subscription\n  2. Anthropic API key\n  3. ChatGPT sign-in\n  4. OpenAI API key\n  5. Copilot"
    }

    pub fn choose(number: usize) -> Option<Self> {
        Some(match number {
            1 => Self::Claude,
            2 => Self::AnthropicKey,
            3 => Self::ChatGpt,
            4 => Self::OpenAiKey,
            5 => Self::Copilot,
            _ => return None,
        })
    }

    pub fn provider(self) -> &'static str {
        match self {
            Self::Claude | Self::AnthropicKey => "anthropic",
            Self::ChatGpt => "openai-codex",
            Self::OpenAiKey => "openai",
            Self::Copilot => "github-copilot",
        }
    }

    /// Asks which sign-in to use; `None` cancels. With `warn`, a Claude plan is only used after the person has read
    /// what it can cost them: Anthropic forbids its plans in other companies' apps and blocks accounts for it.
    pub fn ask(
        input: &mut impl BufRead,
        output: &mut impl Write,
        warn: bool,
    ) -> Result<Option<Self>, String> {
        let Some(login) = question(
            input,
            output,
            &format!(
                "Sign in to Pi for this rescue profile:\n{}\nChoose 1–5, or press Enter to cancel: ",
                Self::menu()
            ),
        )?
        .parse()
        .ok()
        .and_then(Self::choose) else {
            return Ok(None);
        };
        if !warn || !matches!(login, Self::Claude) {
            return Ok(Some(login));
        }
        let answer = question(input, output, CLAUDE_PLAN_WARNING)?;
        Ok(Some(if answer.eq_ignore_ascii_case("yes") {
            login
        } else {
            Self::AnthropicKey
        }))
    }

    fn argv(self) -> Vec<&'static str> {
        let mut args = vec!["auth", "login", self.provider()];
        if matches!(self, Self::AnthropicKey | Self::OpenAiKey) {
            args.push("--api-key");
        }
        args
    }
}

/// Off for the alpha release, where the sign-in stays as it is. The vault, the apps and the Claude plugin have the same
/// warning behind switches of their own; they all go on together.
pub(super) const WARN_BEFORE_CLAUDE_PLAN: bool = false;

/// The first paragraph is the text that the vault and Alfonso show before the same sign-in.
const CLAUDE_PLAN_WARNING: &str = "
Anthropic doesn't allow using a Claude plan in other companies' apps, and it can block your Claude account without notice. This also counts for reading your usage limits. With an API key you're on the safe side.
Anthropic's rules: https://code.claude.com/docs/en/legal-and-compliance

Press Enter to use an API key instead, or type yes to sign in anyway: ";

fn question(
    input: &mut impl BufRead,
    output: &mut impl Write,
    text: &str,
) -> Result<String, String> {
    write!(output, "{text}")
        .and_then(|()| output.flush())
        .map_err(|error| format!("could not show Pi login choices: {error}"))?;
    let mut answer = String::new();
    input
        .read_line(&mut answer)
        .map_err(|error| format!("could not read Pi login choice: {error}"))?;
    Ok(answer.trim().to_owned())
}

pub const TALK_PROVIDERS: &[&str] = &["anthropic", "openai-codex", "openai", "github-copilot"];
pub const TALK_API_KEY_PROVIDERS: &[&str] = &["anthropic", "openai"];

#[derive(Deserialize)]
struct CheckOutput<'a> {
    status: &'a str,
    provider: &'a str,
}

pub(super) fn check_status(
    host: &impl Host,
    child: impl FnOnce(&[&str]) -> Result<Child, String>,
    provider: &str,
) -> Result<&'static str, String> {
    let output = host
        .run(child(&["auth", "check", "--provider", provider, "--json"])?)
        .map_err(|error| format!("Pi auth check for {provider}: {error}"))?;
    let status = match output.code {
        Some(0) => "ready",
        Some(1) => "not_ready",
        Some(2) => "invalid",
        _ => {
            return Err(format!(
                "Pi auth check for {provider}: {}",
                output.description()
            ))
        }
    };
    if !serde_json::from_slice::<CheckOutput<'_>>(&output.stdout)
        .is_ok_and(|result| result.status == status && result.provider == provider)
    {
        return Err(format!(
            "Pi auth check for {provider} returned an invalid or mismatched result"
        ));
    }
    Ok(status)
}

fn check(
    host: &impl Host,
    child: impl FnOnce(&[&str]) -> Result<Child, String>,
    provider: &str,
) -> Result<bool, String> {
    match check_status(host, child, provider)? {
        "ready" => Ok(true),
        "not_ready" => Ok(false),
        _ => Err(format!(
            "Pi credentials for {provider} are invalid (exit code 2)"
        )),
    }
}

pub(super) fn sign_in(
    context: &Context<'_, impl Host>,
    child: impl Fn(&[&str]) -> Result<Child, String>,
) -> Result<&'static str, String> {
    context.check_auth()?;
    for &provider in TALK_PROVIDERS {
        if check(context.host, &child, provider)? {
            context.check_auth()?;
            return Ok(provider);
        }
    }

    let login = context.host.login()?.ok_or("Pi sign-in cancelled")?;
    let provider = login.provider();
    let mut command = child(&login.argv())?;
    command.io = Io::Terminal;
    let output = context
        .host
        .run(command)
        .map_err(|error| format!("Pi login for {provider}: {error}"))?;
    context.check_auth()?;
    if output.code != Some(0) {
        return Err(format!("Pi login for {provider}: {}", output.description()));
    }
    if !check(context.host, &child, provider)? {
        return Err(format!(
            "Pi credentials for {provider} are not ready after sign-in"
        ));
    }
    context.check_auth()?;
    Ok(provider)
}
