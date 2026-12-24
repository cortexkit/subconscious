//! Plain sentences about one entry of the module catalog.

use subc_control::{CatalogEntry, NotReadyReason};
use subc_protocol::hooks::{
    HookEntry, OP_APPEND, OP_PREPEND, OP_REPLACE, OP_REPLACE_STRUCTURED, PHASE_APPROVE,
    PHASE_MUTATE, PHASE_VALIDATE, POST_ASSISTANT, POST_TOOL, PRE_TOOL, PRE_USER, UNAVAILABLE_PASS,
    UNAVAILABLE_REFUSE,
};

use super::{humanize_identifier, terminal_safe_string};

/// More tools than this are counted, not named.
const NAMED_TOOLS: usize = 8;

/// The catalog's readiness cell, with the reason when a module is not
/// routable so an operator does not have to guess why `route.open` is refused.
pub(super) fn catalog_readiness_text(entry: &CatalogEntry) -> String {
    if entry.ready {
        return "ready".to_string();
    }
    match &entry.not_ready {
        Some(reason) if reason.reason == NotReadyReason::REQUIRED_CAPABILITY_UNPROVIDED => {
            match &reason.capability {
                Some(capability) => format!("not ready (requires {capability}: no provider)"),
                None => "not ready (a required capability has no provider)".to_string(),
            }
        }
        Some(reason) if reason.reason == NotReadyReason::DECLARED_NOT_READY => {
            "not ready (declared by module)".to_string()
        }
        Some(reason) => format!("not ready ({})", humanize_identifier(&reason.reason)),
        None => "not ready".to_string(),
    }
}

/// What the module declares that it does in chats, one line for each entry.
/// Nothing for a module that declared nothing.
pub(super) fn hook_lines(entry: &CatalogEntry) -> Vec<String> {
    let Some(hooks) = &entry.hooks else {
        return Vec::new();
    };
    match hooks.entries() {
        Err(error) => vec![format!(
            "What it does in chats can't be read: {}",
            terminal_safe_string(error.reason())
        )],
        Ok([]) => vec!["It declares that it takes no part in chats.".to_owned()],
        Ok(entries) => entries.iter().map(hook_line).collect(),
    }
}

fn hook_line(entry: &HookEntry) -> String {
    let known = match entry.hook() {
        PRE_USER => ops_verb(entry)
            .map(|verb| format!("It {verb} your messages before the model reads them")),
        POST_ASSISTANT => ops_verb(entry).map(|verb| format!("It {verb} the model's answers")),
        POST_TOOL => {
            ops_verb(entry).map(|verb| format!("It {verb} what {} return", tools_text(entry)))
        }
        PRE_TOOL => match entry.phase() {
            Some(PHASE_MUTATE) => Some("change"),
            Some(PHASE_VALIDATE) => Some("stop"),
            Some(PHASE_APPROVE) => Some("ask you about"),
            _ => None,
        }
        .map(|verb| {
            format!(
                "It can {verb} calls of {} before they run",
                tools_text(entry)
            )
        }),
        _ => None,
    };
    let known = known.filter(|_| entry.unknown_members().is_empty());
    let Some(what) = known.zip(unavailable_text(entry)) else {
        // Part of the entry is unknown here. Show all of it, so that nobody
        // takes the known part for the whole.
        return format!(
            "It declares something that this version of ck doesn't know: {}",
            terminal_safe_string(&serde_json::to_string(entry).unwrap_or_default())
        );
    };
    let data = match entry.reads_structured() {
        true => " It also reads the data that a tool returns for programs, which can hold more than its text.",
        false => "",
    };
    format!("{}.{data} {}", what.0, what.1)
}

/// The verbs for an entry's operations, or `None` if one of them is unknown.
fn ops_verb(entry: &HookEntry) -> Option<&'static str> {
    let ops = entry.ops()?;
    let (mut adds, mut changes) = (false, false);
    for op in ops {
        match op.as_str() {
            OP_PREPEND | OP_APPEND => adds = true,
            OP_REPLACE | OP_REPLACE_STRUCTURED => changes = true,
            _ => return None,
        }
    }
    Some(match (adds, changes) {
        (false, false) => "reads",
        (true, false) => "reads and adds to",
        (false, true) => "reads and changes",
        (true, true) => "reads, adds to and changes",
    })
}

fn tools_text(entry: &HookEntry) -> String {
    let Some(tools) = entry.tools() else {
        return "all tools".to_owned();
    };
    let named: Vec<_> = tools
        .iter()
        .take(NAMED_TOOLS)
        .map(|tool| terminal_safe_string(tool))
        .collect();
    let more = tools.len() - named.len();
    let named = named.join(", ");
    match more {
        0 => format!("these tools ({named})"),
        more => format!("these tools ({named} and {more} more)"),
    }
}

/// What happens while the module isn't running, or `None` for a policy that
/// this version doesn't know.
fn unavailable_text(entry: &HookEntry) -> Option<&'static str> {
    // `post_assistant` never holds up an answer; elsewhere `refuse` is the default.
    let default = match entry.hook() {
        POST_ASSISTANT => UNAVAILABLE_PASS,
        _ => UNAVAILABLE_REFUSE,
    };
    match entry.on_unavailable().unwrap_or(default) {
        UNAVAILABLE_PASS => Some("While it isn't running, the chat goes on without it."),
        UNAVAILABLE_REFUSE => Some(match entry.hook() {
            PRE_USER => "While it isn't running, your messages aren't sent.",
            PRE_TOOL => "While it isn't running, these calls are refused.",
            _ => "While it isn't running, the model gets an error instead.",
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn lines(hooks: Value) -> Vec<String> {
        let entry = json!({"module_id":"notes","roles":[],"control_ops":[],"hooks":hooks});
        hook_lines(&serde_json::from_value(entry).unwrap())
    }

    #[test]
    fn catalog_hook_lines_say_what_a_module_does_in_chats() {
        let undeclared = CatalogEntry::new("notes", vec![], vec![]);
        assert!(hook_lines(&undeclared).is_empty());
        assert_eq!(
            lines(json!([])),
            ["It declares that it takes no part in chats."]
        );
        assert_eq!(
            lines(json!([
                {"hook":"pre_user","ops":["replace"]},
                {"hook":"pre_user","ops":["prepend","replace"],"on_unavailable":"pass"},
                {"hook":"post_assistant","ops":[]},
                {"hook":"post_tool","ops":["append"],"tools":["bash"]},
                {"hook":"post_tool","ops":["replace","replace_structured"],"reads_structured":true},
                {"hook":"post_tool","ops":[],"reads_structured":false},
                {"hook":"pre_tool","phase":"validate","tools":["bash","write"]},
                {"hook":"pre_tool","phase":"approve"},
            ])),
            [
                "It reads and changes your messages before the model reads them. While it isn't running, your messages aren't sent.",
                "It reads, adds to and changes your messages before the model reads them. While it isn't running, the chat goes on without it.",
                "It reads the model's answers. While it isn't running, the chat goes on without it.",
                "It reads and adds to what these tools (bash) return. While it isn't running, the model gets an error instead.",
                "It reads and changes what all tools return. It also reads the data that a tool returns for programs, which can hold more than its text. While it isn't running, the model gets an error instead.",
                "It reads what all tools return. While it isn't running, the model gets an error instead.",
                "It can stop calls of these tools (bash, write) before they run. While it isn't running, these calls are refused.",
                "It can ask you about calls of all tools before they run. While it isn't running, these calls are refused.",
            ]
        );
    }

    #[test]
    fn catalog_hook_lines_never_shorten_what_they_cannot_read() {
        let malformed = lines(json!([{"hook":"pre_tool"}]));
        assert_eq!(
            malformed,
            ["What it does in chats can't be read: hooks[0].phase is required on pre_tool"]
        );
        for entry in [
            json!({"hook":"pre_compact"}),
            json!({"hook":"pre_user","ops":["replace","redact"]}),
            json!({"hook":"pre_tool","phase":"observe"}),
            json!({"hook":"pre_user","ops":[],"on_unavailable":"queue"}),
            json!({"hook":"pre_user","ops":[],"limits":1}),
        ] {
            let shown = lines(json!([entry]));
            assert_eq!(shown.len(), 1);
            assert!(shown[0]
                .starts_with("It declares something that this version of ck doesn't know: {"));
            for member in entry.as_object().unwrap().keys() {
                assert!(shown[0].contains(member.as_str()), "{}", shown[0]);
            }
        }
        let tools: Vec<_> = (0..10).map(|n| format!("t{n}")).collect();
        let many = lines(json!([{"hook":"pre_tool","phase":"mutate","tools":tools}]));
        assert!(many[0].contains("(t0, t1, t2, t3, t4, t5, t6, t7 and 2 more)"));
        let hostile = lines(json!([{"hook":"\u{1b}[2J"}]));
        assert!(hostile[0].bytes().all(|byte| matches!(byte, b' '..=b'~')));
    }
}
