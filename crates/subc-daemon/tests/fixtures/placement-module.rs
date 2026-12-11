//! A native module for the fleet placement integration test.

#[cfg(target_os = "linux")]
#[tokio::main(flavor = "current_thread")]
async fn main() {
    use subc_protocol::{
        manifest::{ManifestProvenance, ModuleManifest},
        Flags, Frame, FrameType, ModuleHelloBody, Priority, PROTOCOL_VERSION,
    };

    let manifest = ModuleManifest::builder("placement-fixture", "1.0.0")
        .registration_channel(true)
        .hosts_third_party_code(false)
        .ready(true)
        .provenance(Some(ManifestProvenance::new().with_build_git_sha(Some(
            "1234567890abcdef1234567890abcdef12345678".into(),
        ))))
        .build();
    let mut args = std::env::args_os().skip(1);
    match args.next().as_deref().and_then(|value| value.to_str()) {
        Some("--manifest") => println!("{}", serde_json::to_string(&manifest).unwrap()),
        Some("--version") => println!("placement-fixture 1.0.0"),
        Some("--subc") => {
            let info = subc_transport::connection_file::read(args.next().unwrap()).unwrap();
            let stream = subc_os::registration_channel::take_registration_channel()
                .unwrap()
                .unwrap()
                .into_unix_stream();
            stream.set_nonblocking(true).unwrap();
            let mut stream = tokio::net::UnixStream::from_std(stream).unwrap();
            subc_transport::authenticate_client(
                &mut stream,
                &info,
                std::time::Duration::from_secs(5),
            )
            .await
            .unwrap();
            let hello = ModuleHelloBody {
                protocol_ver: PROTOCOL_VERSION,
                manifest,
                launch_nonce: None,
                resume_token: None,
                module_capabilities: None,
                control_ops: None,
            };
            let hello = Frame::build(
                FrameType::Hello,
                Flags::new(false, Priority::Interactive, false),
                0,
                0,
                1,
                serde_json::to_vec(&hello).unwrap(),
            )
            .unwrap();
            subc_transport::write_frame(&mut stream, &hello)
                .await
                .unwrap();
            let ack = subc_transport::read_frame(&mut stream)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(ack.header.ty, FrameType::HelloAck, "{:?}", ack.body);
            while subc_transport::read_frame(&mut stream)
                .await
                .unwrap()
                .is_some()
            {}
        }
        _ => panic!("expected a fixture mode"),
    }
}

#[cfg(not(target_os = "linux"))]
fn main() {}
