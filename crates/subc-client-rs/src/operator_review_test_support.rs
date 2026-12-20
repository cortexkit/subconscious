use super::*;
use serde_json::Value;
use tokio::io::DuplexStream;

pub(crate) const WAIT: Duration = Duration::from_secs(2);

pub(crate) fn vectors() -> Value {
    let vectors: Value = serde_json::from_str(include_str!(
        "../../../vectors/operator-review-v1/samples.json"
    ))
    .unwrap();
    assert_eq!(vectors["samples"].as_array().unwrap().len(), 15);
    vectors
}

pub(crate) fn sample_case(vectors: &Value, number: usize) -> &[Value] {
    vectors["samples"][number - 1]["cases"][0]["steps"]
        .as_array()
        .unwrap()
}

pub(crate) fn sample_open() -> Value {
    sample_case(&vectors(), 5)
        .iter()
        .find(|step| step["body"]["event"] == "open")
        .unwrap()["body"]
        .clone()
}

pub(crate) fn frame(ty: FrameType, corr: u64, body: &Value) -> Frame {
    Frame::build(
        ty,
        control_flags(),
        0,
        0,
        corr,
        serde_json::to_vec(body).unwrap(),
    )
    .unwrap()
}

pub(crate) async fn recv(daemon: &mut DuplexStream) -> Frame {
    timeout(WAIT, read_frame(daemon))
        .await
        .expect("expected a frame")
        .unwrap()
        .unwrap()
}

pub(crate) async fn send(daemon: &mut DuplexStream, frame: Frame) {
    timeout(WAIT, write_frame(daemon, &frame))
        .await
        .unwrap()
        .unwrap();
    daemon.flush().await.unwrap();
}
