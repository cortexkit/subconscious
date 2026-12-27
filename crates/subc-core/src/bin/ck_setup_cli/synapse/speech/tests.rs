use super::*;

fn schema() -> Value {
    json!({"properties":{"local_speech_model":{
        "type":"string", "enum":["large", "small", "third"], "default":"large"
    }}})
}

fn row(id: &str) -> Value {
    json!({
        "id": id, "task":"transcribe", "name":id, "note":"Runs here.",
        "publisher":"Model Publisher", "languages":["en", "es"],
        "download_bytes": 1_234_000_000, "install_state":"not_installed",
        "backends":[{"runnable":false}, {"runnable":true}], "default_for_task":id == "small"
    })
}

fn offers(rows: Vec<Value>) -> Result<Offers, CkError> {
    Offers::from_catalog(
        &json!({"models": rows}),
        Setting::from_schema(&schema()).unwrap(),
    )
}

#[test]
fn speech_models_require_notes_and_a_string_enum_setting() {
    let mut old = row("small");
    old.as_object_mut().unwrap().remove("note");
    assert!(offers(vec![old]).is_err());
    assert!(Setting::from_schema(&json!({"properties":{}})).is_err());
    let mut old_schema = schema();
    old_schema["properties"]["local_speech_model"]["enum"] = Value::Null;
    assert!(Setting::from_schema(&old_schema).is_err());
}

/// The form that Voice and Media uses.
#[test]
fn speech_models_are_read_from_choices_with_titles() {
    let schema = json!({"properties":{"local_speech_model":{
        "type":"string", "default":"small", "oneOf":[
            {"const":"large", "title":"Large"}, {"const":"small", "title":"Small"}
        ]
    }}});
    let catalog = json!({"models": [row("large"), row("small"), row("third")]});
    let offers = Offers::from_catalog(&catalog, Setting::from_schema(&schema).unwrap()).unwrap();
    let ids: Vec<_> = offers.models.iter().map(|model| &model.id[..]).collect();
    assert_eq!(ids, ["small", "large"]);
}

#[test]
fn speech_models_require_a_matching_task_and_enum_and_put_the_schema_default_first() {
    let mut embed = row("small");
    embed["task"] = json!("embed");
    let mut unavailable = row("small");
    unavailable["backends"] = json!([{"runnable":false}]);
    let offers = offers(vec![
        embed,
        row("foreign"),
        unavailable,
        row("third"),
        row("small"),
        row("large"),
    ])
    .unwrap();
    assert_eq!(
        offers
            .models
            .iter()
            .map(|model| model.id.as_str())
            .collect::<Vec<_>>(),
        ["large", "third", "small"]
    );
}

#[test]
fn speech_models_are_not_offered_if_an_eligible_model_is_installed() {
    let mut installed = row("small");
    installed["install_state"] = json!("installed");
    assert!(offers(vec![row("large"), installed.clone()]).is_err());
    installed["id"] = json!("foreign");
    assert!(offers(vec![row("large"), installed]).is_ok());
}

#[test]
fn speech_models_cap_name_and_note_length_and_escape_terminal_text() {
    let mut long_name = row("small");
    long_name["name"] = json!("ü".repeat(301));
    let mut long_note = row("third");
    long_note["note"] = json!("x".repeat(301));
    let mut escaped = row("large");
    escaped["name"] = json!("Large\x1b");
    escaped["note"] = json!("Runs\nhere.");
    escaped["publisher"] = json!("Publisher\r");
    let offers = offers(vec![long_name, long_note, escaped]).unwrap();
    let question = question(&offers.models);
    assert_eq!(question.choices, [r"Large\x1b — about 1.2 GB", "Not now"]);
    assert_eq!(question.body[1], r"Large\x1b: Runs\x0ahere.");
    assert_eq!(
        question.body[2],
        r"From huggingface.co, published by Publisher\x0d. 2 languages."
    );
}

#[test]
fn speech_models_plain_terminal_picks_not_now_on_enter() {
    let offers = offers(vec![row("small"), row("large")]).unwrap();
    let question = question(&offers.models);
    let mut output = Vec::new();
    let chosen =
        presentation::ask_model_download(&question, &mut "\n".as_bytes(), &mut output).unwrap();
    assert_eq!(question.choices.last().unwrap(), "Not now");
    assert_eq!(chosen, Some(2));
    assert!(String::from_utf8(output)
        .unwrap()
        .ends_with("Choose an answer [3]: "));
}
