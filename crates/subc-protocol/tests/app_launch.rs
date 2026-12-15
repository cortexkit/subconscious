use serde_json::json;
use subc_protocol::session::{
    AppLaunchOutcome, AppLaunchSettled, AppLaunchSuspended, AppLaunchSuspendedReply,
    ModuleControlRequestFromModule,
};

#[test]
fn app_launch_requests_use_flat_channel_zero_bodies() {
    let launch = ModuleControlRequestFromModule::AppLaunchSuspended(AppLaunchSuspended {
        image: r"C:\Tools\editor.exe".into(),
        arguments: vec!["draft notes.txt".into()],
        working_directory: r"C:\Documents".into(),
    });
    let wire = json!({
        "op": "app.launch_suspended", "image": r"C:\Tools\editor.exe",
        "arguments": ["draft notes.txt"], "working_directory": r"C:\Documents",
    });
    assert_eq!(serde_json::to_value(&launch).unwrap(), wire);
    assert_eq!(
        serde_json::from_value::<ModuleControlRequestFromModule>(wire).unwrap(),
        launch
    );
    for (outcome, name) in [
        (AppLaunchOutcome::Resumed, "resumed"),
        (AppLaunchOutcome::Terminated, "terminated"),
    ] {
        let settle = ModuleControlRequestFromModule::AppLaunchSettled(AppLaunchSettled {
            launch_id: "launch-id".into(),
            outcome,
        });
        let wire = json!({"op":"app.launch_settled", "launch_id":"launch-id", "outcome":name});
        assert_eq!(serde_json::to_value(&settle).unwrap(), wire);
        assert_eq!(
            serde_json::from_value::<ModuleControlRequestFromModule>(wire).unwrap(),
            settle
        );
    }
}

#[test]
fn app_launch_reply_handles_and_creation_time_are_integer_values() {
    let reply = AppLaunchSuspendedReply {
        launch_id: "launch-id".into(),
        pid: 19,
        creation_time: 134_089_812_947_121_104,
        process_handle: 512,
        thread_handle: 516,
    };
    let wire = json!({"launch_id":"launch-id", "pid":19, "creation_time":134_089_812_947_121_104u64,
        "process_handle":512, "thread_handle":516});
    assert_eq!(serde_json::to_value(&reply).unwrap(), wire);
    assert_eq!(
        serde_json::from_value::<AppLaunchSuspendedReply>(wire).unwrap(),
        reply
    );
}
