use super::*;

fn schema(module: &str, properties: Value) -> Value {
    json!({
        "op":"config.schema", "module_id":module, "schema_digest":digest(),
        "schema":{"$schema":"https://json-schema.org/draft/2020-12/schema", "type":"object",
            "unevaluatedProperties":false, "x-ck-apply":"live", "x-ck-layers":["user"],
            "properties":properties}
    })
}

fn digest() -> String {
    format!("sha256:{}", "a".repeat(64))
}

fn show(module: &str, effective: Value, sources: Value) -> Value {
    json!({"op":"config.show", "module_id":module, "stamped":true, "base_generation":3,
        "effective":effective, "sources":sources, "layers":[]})
}

fn marked(default: i64) -> Value {
    json!({"type":"integer", "description":"A limit", "default":default, "x-ck-fleet":true})
}

async fn scripted(
    module: Option<&str>,
    exchanges: Vec<(Value, FrameType, Value)>,
) -> Result<Report, CkError> {
    let (stream, mut server) = tokio::io::duplex(8192);
    let mut client = CkClient {
        path: PathBuf::from("scripted-connection.json"),
        info: ConnectionInfo {
            schema: connection_file::SCHEMA_VERSION,
            wire_version: Some(subc_protocol::PROTOCOL_VERSION),
            endpoints: vec![],
            key: connection_file::generate_key().unwrap(),
            daemon_id: connection_file::generate_daemon_id().unwrap(),
            pid: std::process::id(),
            daemon_ver: "scripted-test-daemon".into(),
        },
        stream: Box::new(stream),
        next_corr: 1,
    };
    let daemon = async move {
        for (want, kind, body) in exchanges {
            let frame = read_frame(&mut server).await.unwrap().unwrap();
            assert_eq!(serde_json::from_slice::<Value>(&frame.body).unwrap(), want);
            let reply = Frame::build(
                kind,
                frame.header.flags,
                0,
                0,
                frame.header.corr,
                serde_json::to_vec(&body).unwrap(),
            )
            .unwrap();
            write_frame(&mut server, &reply).await.unwrap();
        }
    };
    let read = async move { read(&mut client, module.map(str::to_owned)).await };
    let (result, ()) = tokio::join!(read, daemon);
    result
}

#[test]
fn config_fleet_parses_optional_module_and_has_help() {
    assert!(matches!(
        super::super::parse(&["fleet".into()]).unwrap(),
        Command::Config(super::super::Action::Ask(Request::FleetStatus {
            module_id: None
        }))
    ));
    assert!(
        matches!(super::super::parse(&["fleet".into(), "a".into()]).unwrap(), Command::Config(super::super::Action::Ask(Request::FleetStatus { module_id: Some(id) })) if id == "a")
    );
    assert!(super::super::parse(&["fleet".into(), "a".into(), "b".into()]).is_err());
    assert!(super::super::HELP.contains("ck config fleet [<module>]"));
}

#[tokio::test]
async fn config_fleet_lists_modules_and_only_the_marked_effective_values_and_states() {
    let report = scripted(None, vec![
        (json!({"op":"config.modules"}), FrameType::Response, json!({"op":"config.modules","stamped":true,"modules":[
            {"module_id":"empty","gated":false,"status":"active","schema_digest":digest()},
            {"module_id":"no-schema","gated":false,"status":"ungated"},
            {"module_id":"demo","gated":false,"status":"active","schema_digest":digest()}
        ]})),
        (json!({"op":"config.fleet_status"}), FrameType::Response, json!({"op":"config.fleet_status","subjects":[
            {"module_id":"demo","pointer":"/group~1part","state":"applied_overridden","reason":"not for display","record_id":"not for display","pending":{"state":"refused","reason":"not for display"}},
            {"module_id":"demo","pointer":"/limit","state":"applied"}
        ]})),
        (json!({"op":"config.schema","module_id":"demo"}), FrameType::Response, schema("demo", json!({
            "group/part":{"type":"object", "description":"A group", "x-ck-fleet":true,"unevaluatedProperties":false,"properties":{
                "local":{"type":"integer","description":"Local value","default":1},
                "unset":{"type":"integer","description":"Default value","default":2}
            }},
            "limit":marked(1), "unused":marked(3),
            "credential":{"type":"object","description":"A credential reference","x-ck-kind":"credential_ref"}
        }))),
        (json!({"op":"config.show","module_id":"demo"}), FrameType::Response, show("demo",
            json!({"group/part":{"local":4,"unset":2},"limit":9,"unused":3,"credential":{"vault_ref":"not for display"}}),
            json!({"/group~1part/local":"user","/group~1part/unset":"default","/limit":"fleet","/unused":"default"}))),
        (json!({"op":"config.schema","module_id":"empty"}), FrameType::Response, schema("empty", json!({}))),
    ]).await.unwrap();

    let text = report.render(false.into()).unwrap();
    assert!(text.contains("/group~1part = {\"local\":4,\"unset\":2} (this computer); stored record: overridden on this computer; newer record: refused"), "{text}");
    assert!(
        text.contains("/limit = 9 (all computers); stored record: applied"),
        "{text}"
    );
    assert!(
        text.contains("/unused = 3 (default); stored record: none"),
        "{text}"
    );
    assert!(
        text.contains("empty:\n  No settings for all computers."),
        "{text}"
    );
    assert!(!text.contains("not for display"), "{text}");

    let json: Value = serde_json::from_str(&report.render(true.into()).unwrap()).unwrap();
    assert_eq!(
        json,
        json!({"op":"config.fleet","record_status_available":true,"modules":[
            {"module_id":"demo","settings":[
                {"pointer":"/group~1part","value":{"local":4,"unset":2},"source":"this_computer","stored_record":"applied_overridden","pending_record":"refused"},
                {"pointer":"/limit","value":9,"source":"all_computers","stored_record":"applied"},
                {"pointer":"/unused","value":3,"source":"default"}
            ]},
            {"module_id":"empty","settings":[]}
        ]})
    );
}

#[tokio::test]
async fn config_fleet_older_daemon_reports_values_with_record_status_unavailable() {
    let report = scripted(
        Some("demo"),
        vec![
            (
                json!({"op":"config.fleet_status","module_id":"demo"}),
                FrameType::Error,
                json!({"code":"unknown_control_op","message":"not supported"}),
            ),
            (
                json!({"op":"config.schema","module_id":"demo"}),
                FrameType::Response,
                schema("demo", json!({"limit":marked(1)})),
            ),
            (
                json!({"op":"config.show","module_id":"demo"}),
                FrameType::Response,
                show("demo", json!({"limit":4}), json!({"/limit":"user"})),
            ),
        ],
    )
    .await
    .unwrap();
    assert_eq!(report.render(false.into()).unwrap(),
        "Record status unavailable: this CortexKit service is too old to report it.\ndemo:\n  /limit = 4 (this computer)");
    assert_eq!(
        serde_json::to_value(report).unwrap(),
        json!({"op":"config.fleet",
        "record_status_available":false,"modules":[{"module_id":"demo","settings":[
            {"pointer":"/limit","value":4,"source":"this_computer"}
        ]}]})
    );
}

#[tokio::test]
async fn config_fleet_does_not_hide_other_daemon_errors() {
    let result = scripted(
        Some("demo"),
        vec![(
            json!({"op":"config.fleet_status","module_id":"demo"}),
            FrameType::Error,
            json!({"code":"forbidden","message":"owner-local only"}),
        )],
    )
    .await;
    assert!(
        matches!(result, Err(CkError::Rejected { code: Some(ref code), .. }) if code == "forbidden")
    );
}
