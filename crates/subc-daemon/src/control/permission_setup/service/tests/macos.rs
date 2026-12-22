use tokio::net::UnixStream;

use super::*;

pub(super) async fn watch_inventory_and_resolve() {
    let mut daemon = Daemon::new(true);
    let (mut module, ack, record) = daemon.module(true).await;
    let ack: ModuleHelloAckBody = serde_json::from_value(ack).unwrap();
    for op in ["permission.setup_show", "permission.setup_withdraw"] {
        assert!(ack.subc_ops.iter().any(|entry| entry == op));
    }
    assert!(ControlMarkPublisher((*daemon.handler).clone()).activate(&record));

    let (client, server) = UnixStream::pair().unwrap();
    let mut desktop = daemon.connect_on(client, server, true, true).await;
    desktop.request(1, json!({"op":"server.describe"})).await;
    let describe = desktop.expect(FrameType::Response, 1).await;
    let ops = describe["subc_ops"].as_array().unwrap();
    for op in OPS {
        assert!(ops.contains(&json!(op)));
    }

    desktop.watch(2).await;
    assert_eq!(desktop.expect(FrameType::Push, 2).await, empty_watch());
    module.request(2, show()).await;
    let show_reply = module.expect(FrameType::Response, 2).await;
    let snapshot = desktop.expect(FrameType::Push, 2).await;
    let requests = snapshot["requests"].as_array().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["request_id"], show_reply["request_id"]);

    desktop.request(3, inventory()).await;
    let inventory_reply = desktop.expect(FrameType::Response, 3).await;
    assert_eq!(
        inventory_reply,
        json!({"op":"permission.setup_inventory","modules":[{"module_id":"cerebellum","target":{"incarnation":"fixture","spawn":7},"rows":[{"feature":"mail","permission":"full-disk-access","program":"ck-cerebellum-fda","install_id":"i1"}]}]})
    );
    let module_row = &inventory_reply["modules"][0];
    let install_id = &module_row["rows"][0]["install_id"];
    desktop
        .request(
            4,
            json!({"op":"permission.setup_resolve","feature":"mail","permission":"full-disk-access","module_id":module_row["module_id"],"target":module_row["target"],"install_id":install_id}),
        )
        .await;
    assert_eq!(
        desktop.expect(FrameType::Response, 4).await,
        json!({"op":"permission.setup_resolve","install_id":"i1","program":"ck-cerebellum-fda","path":"/example/bin/ck-cerebellum-fda","sha256":"a".repeat(64),"device":12,"inode":34,"mtime_sec":-2,"mtime_nsec":3,"ctime_sec":-4,"ctime_nsec":5})
    );

    module
        .request(
            3,
            json!({"op":"permission.setup_withdraw","request_id":show_reply["request_id"]}),
        )
        .await;
    assert_eq!(
        module.expect(FrameType::Response, 3).await,
        json!({"op":"permission.setup_withdraw"})
    );
    assert_eq!(desktop.expect(FrameType::Push, 2).await, empty_watch());
    desktop.send(FrameType::Cancel, 2, false, Value::Null).await;
    desktop.ping(5).await;
    desktop.close().await;
    module.close().await;
}
