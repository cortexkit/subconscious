use super::*;

const REWIND: &str = "ckbus.module_reader_rewind";
const READER: &str = "m_prefrontal";

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rewind_delivers_only_the_lost_matching_events_and_the_next_pull_works() {
    let _gate = harness::acceptance_gate().await;
    let Some(live) = start(&[PREFRONTAL]).await else {
        return;
    };
    let js = live.observer().await;
    let stream = &live.names.streams().event;
    let mut seqs = [0; 3];
    for (index, event) in ["kept", "lost_one", "lost_two"].into_iter().enumerate() {
        seqs[index] = publish_seq(&js, live.names.event_subject("broca", event, 1).unwrap()).await;
    }
    let [kept, lost_one, lost_two] = seqs;
    let old: jetstream::consumer::Consumer<pull::Config> =
        js.get_consumer_from_stream(READER, stream).await.unwrap();
    assert_eq!(read_sequences(&old, 3).await, seqs);
    // A foreign event lies after the checkpoint, but isn't part of this reader's filter.
    stored_publish(
        &js,
        live.names.event_subject("unrelated", "sample", 1).unwrap(),
        b"4",
    )
    .await;
    let before = old.get_info().await.unwrap();
    let mut waiting = old
        .fetch()
        .max_messages(1)
        .expires(Duration::from_secs(30))
        .messages()
        .await
        .unwrap();
    wait_for(
        "an open pull on the original reader",
        Duration::from_secs(3),
        || async { json!(old.get_info().await.unwrap().num_waiting) },
        |count| count == 1,
    )
    .await;

    let mut request: Value = serde_json::from_str(include_str!(
        "../fixtures/module-reader-rewind-v1/request.json"
    ))
    .unwrap();
    let mut reply: Value = serde_json::from_str(include_str!(
        "../fixtures/module-reader-rewind-v1/rewound.json"
    ))
    .unwrap();
    // The daemon may already have published unrelated events. Use the broker's
    // sequence numbers without changing the recorded request and reply shape.
    request["params"]["after_seq"] = json!(kept);
    reply["result"]["previous_ack_floor"] = json!(lost_two);
    reply["result"]["from_seq"] = json!(kept + 1);
    assert_eq!(
        live.prefrontal(
            request["method"].as_str().unwrap(),
            request["params"].clone()
        )
        .await,
        reply["result"]
    );
    let error = tokio::time::timeout(Duration::from_secs(3), waiting.next())
        .await
        .unwrap()
        .expect("the server reports the deletion")
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("409") && error.contains("Consumer Deleted"),
        "{error}"
    );

    let after = old.get_info().await.unwrap();
    assert_ne!(after.created, before.created);
    assert_eq!(
        after.config,
        jetstream::consumer::Config {
            deliver_policy: jetstream::consumer::DeliverPolicy::ByStartSequence {
                start_sequence: kept + 1
            },
            ..before.config
        }
    );
    assert_eq!(read_sequences(&old, 2).await, [lost_one, lost_two]);
    assert_eq!(old.get_info().await.unwrap().num_pending, 0);
    live.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rewind_refuses_foreign_readers_and_requires_a_choice_between_owned_readers() {
    let _gate = harness::acceptance_gate().await;
    let Some(live) = start(&[PREFRONTAL, "magic-context"]).await else {
        return;
    };
    let js = live.observer().await;
    let stream = &live.names.streams().event;
    let before = consumer_info(&js, stream, READER).await;
    let foreign =
        json!({"stream": "EVENT", "after_seq": 0, "durable": READER, "module_id": PREFRONTAL});
    for (caller, attested) in [("magic-context", true), (PREFRONTAL, false)] {
        let (code, _) = relay_as(
            live.connection_file(),
            caller,
            attested,
            REWIND,
            foreign.clone(),
        )
        .await
        .expect_err("a foreign reader or unattested caller is refused");
        assert_eq!(code, membership::code::CALLER_NOT_PERMITTED);
    }
    let (_, message) = relay_as(
        live.connection_file(),
        "magic-context",
        true,
        REWIND,
        json!({"stream": "EVENT", "after_seq": 0}),
    )
    .await
    .expect_err("the caller must choose a reader");
    assert!(
        message.contains("m_magic-context, m_magic-context_runs"),
        "{message}"
    );
    let after = consumer_info(&js, stream, READER).await;
    assert_eq!(
        (after.created, after.config, after.ack_floor),
        (before.created, before.config, before.ack_floor)
    );
    live.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rewind_selects_local_peer_and_wake_readers_but_not_agent_durables() {
    let _gate = harness::acceptance_gate().await;
    let Some(live) = start(&[PREFRONTAL]).await else {
        return;
    };
    let js = live.observer().await;
    live.prefrontal(membership::BIND_OP, json!({"agent_id": "agent_invariant"}))
        .await;
    for (kind, stream) in [
        ("PEER", &live.names.streams().peer),
        ("WAKE", &live.names.streams().wake),
    ] {
        let reader: jetstream::consumer::Consumer<pull::Config> =
            js.get_consumer_from_stream(READER, stream).await.unwrap();
        let config = reader.get_info().await.unwrap().config;
        let filter = config
            .filter_subjects
            .first()
            .unwrap_or(&config.filter_subject);
        let subject = filter.replace(['*', '>'], "probe");
        let kept = publish_seq(&js, subject.clone()).await;
        let lost = publish_seq(&js, subject).await;
        assert_eq!(read_sequences(&reader, 2).await, [kept, lost]);

        let agent = "c_agent_invariant";
        let before = consumer_info(&js, stream, agent).await;
        let refusal = relay_as(
            live.connection_file(),
            PREFRONTAL,
            true,
            REWIND,
            json!({"stream": kind, "durable": agent, "after_seq": 0}),
        )
        .await
        .unwrap_err();
        assert_eq!(refusal.0, membership::code::CALLER_NOT_PERMITTED);

        let answer = live
            .prefrontal(REWIND, json!({"stream": kind, "after_seq": kept}))
            .await;
        assert_eq!(
            answer,
            json!({"outcome": "rewound", "stream": kind, "durable": READER,
            "previous_ack_floor": lost, "from_seq": kept + 1})
        );
        assert_eq!(read_sequences(&reader, 1).await, [lost]);
        assert_eq!(consumer_info(&js, stream, agent).await, before);
    }
    live.stop().await;
}

async fn publish_seq(js: &jetstream::Context, subject: String) -> u64 {
    js.publish(subject, "event".into())
        .await
        .unwrap()
        .await
        .unwrap()
        .sequence
}

async fn read_sequences(
    consumer: &jetstream::consumer::Consumer<pull::Config>,
    count: usize,
) -> Vec<u64> {
    let mut batch = consumer
        .fetch()
        .max_messages(count)
        .expires(Duration::from_secs(3))
        .messages()
        .await
        .unwrap();
    let mut seen = Vec::new();
    while let Some(message) = batch.next().await {
        let message = message.unwrap();
        seen.push(message.info().unwrap().stream_sequence);
        message.double_ack().await.unwrap();
    }
    seen
}
