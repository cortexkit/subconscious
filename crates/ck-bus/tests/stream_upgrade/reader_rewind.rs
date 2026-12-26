use super::*;

use bootstrap::{
    module_durables::{self, rewind::Rewinds},
    plane::StreamPosition,
};

const READER: &str = "m_prefrontal";

struct Rig {
    plane: UpgradePlane,
    ready: Ready,
    reader: DurableConsumer,
    rewinds: Rewinds,
    seqs: [u64; 3],
    _gate: tokio::sync::MutexGuard<'static, ()>,
}

impl Rig {
    async fn start() -> Option<Self> {
        let gate = harness::acceptance_gate().await;
        let plane = UpgradePlane::start().await?;
        let ready = plane.bootstrap().await;
        let reader = module_durables::planned(&plane.names)
            .unwrap()
            .into_iter()
            .find(|row| row.stream == plane.names.streams().event && row.durable == READER)
            .unwrap();
        let mut seqs = [0; 3];
        for (index, event) in ["saved", "lost_one", "lost_two"].into_iter().enumerate() {
            seqs[index] = plane.store_event("broca", event).await;
            assert_eq!(plane.ack_one(READER).await, seqs[index]);
        }
        let rewinds = Rewinds::new(plane.deps.store.root());
        Some(Self {
            plane,
            ready,
            reader,
            rewinds,
            seqs,
            _gate: gate,
        })
    }

    async fn read_cursor(&self) -> Value {
        self.plane.cursor(READER).await
    }

    async fn delete_message(&self, sequence: u64) {
        self.plane
            .js
            .get_stream(&self.reader.stream)
            .await
            .unwrap()
            .delete_message(sequence)
            .await
            .unwrap();
    }

    fn pending_intents(&self) -> usize {
        std::fs::read_dir(self.plane.deps.store.root())
            .unwrap()
            .filter(|entry| {
                entry
                    .as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with("reader-rewind-")
            })
            .count()
    }
}

#[tokio::test]
async fn rewind_not_behind_leaves_the_consumer_intact() {
    let Some(rig) = Rig::start().await else {
        return;
    };
    let before = rig.read_cursor().await;
    let [_, _, floor] = rig.seqs;
    let answer = rig
        .rewinds
        .rewind(&*rig.ready.box_plane, &rig.reader, floor)
        .await
        .unwrap();
    assert_eq!(answer.outcome, "not_behind");
    assert_eq!(answer.previous_ack_floor, floor);
    assert_eq!(answer.from_seq, None);
    assert!(!answer.lost);
    assert_eq!(rig.read_cursor().await, before);
}

#[tokio::test]
async fn rewind_past_the_end_has_unknown_position_and_leaves_the_consumer_intact() {
    let Some(rig) = Rig::start().await else {
        return;
    };
    let before = rig.read_cursor().await;
    let [_, _, floor] = rig.seqs;
    let answer = rig
        .rewinds
        .rewind(&*rig.ready.box_plane, &rig.reader, floor + 1)
        .await
        .unwrap();
    assert_eq!(answer.outcome, "unknown_position");
    assert_eq!(answer.previous_ack_floor, floor);
    assert_eq!(answer.from_seq, None);
    assert!(!answer.lost);
    assert_eq!(rig.read_cursor().await, before);
}

#[tokio::test]
async fn rewind_starts_at_oldest_when_the_prefix_is_gone_but_does_not_move_forward() {
    let Some(rig) = Rig::start().await else {
        return;
    };
    let [first, oldest, floor] = rig.seqs;
    rig.delete_message(first).await;
    let answer = rig
        .rewinds
        .rewind(&*rig.ready.box_plane, &rig.reader, 0)
        .await
        .unwrap();
    assert_eq!(answer.outcome, "rewound_to_oldest");
    assert_eq!(answer.previous_ack_floor, floor);
    assert_eq!(answer.from_seq, Some(oldest));
    assert!(answer.lost);
    assert_eq!(rig.plane.ack_one(READER).await, oldest);
    assert_eq!(rig.plane.ack_one(READER).await, floor);

    rig.delete_message(oldest).await;
    rig.delete_message(floor).await;
    let before = rig.read_cursor().await;
    assert_eq!(before["ack_floor"][1], floor);
    let answer = rig
        .rewinds
        .rewind(&*rig.ready.box_plane, &rig.reader, 0)
        .await
        .unwrap();
    assert_eq!(answer.outcome, "not_behind");
    assert!(answer.lost);
    assert_eq!(answer.from_seq, None);
    assert_eq!(rig.read_cursor().await, before);
}

#[tokio::test]
async fn rewind_leaves_an_internal_gap_to_jetstream() {
    let Some(rig) = Rig::start().await else {
        return;
    };
    let [first, gap, last] = rig.seqs;
    rig.delete_message(gap).await;
    let answer = rig
        .rewinds
        .rewind(&*rig.ready.box_plane, &rig.reader, first)
        .await
        .unwrap();
    assert_eq!(answer.outcome, "rewound");
    assert!(!answer.lost);
    assert_eq!(answer.from_seq, Some(gap));
    assert_eq!(rig.plane.ack_one(READER).await, last);
}

#[tokio::test]
async fn bootstrap_keeps_a_rewound_reader_and_updates_its_filter_in_place() {
    let Some(rig) = Rig::start().await else {
        return;
    };
    let [first, lost_one, lost_two] = rig.seqs;
    rig.rewinds
        .rewind(&*rig.ready.box_plane, &rig.reader, first)
        .await
        .unwrap();
    assert_eq!(rig.plane.ack_one(READER).await, lost_one);
    let before = rig.read_cursor().await;
    rig.plane.bootstrap().await;
    assert_eq!(rig.read_cursor().await, before);

    let mut stale = rig
        .plane
        .consumer(READER)
        .await
        .get_info()
        .await
        .unwrap()
        .config;
    stale.filter_subject = String::new();
    stale.filter_subjects = vec![rig.plane.names.event_binding()];
    rig.plane
        .js
        .update_consumer_on_stream(stale, &rig.reader.stream)
        .await
        .unwrap();
    rig.plane.bootstrap().await;
    assert_eq!(rig.read_cursor().await, before);
    assert_eq!(rig.plane.ack_one(READER).await, lost_two);
}

#[tokio::test]
async fn two_rewinds_of_the_same_reader_use_the_latest_floor() {
    let Some(rig) = Rig::start().await else {
        return;
    };
    let [first, lost_one, floor] = rig.seqs;
    let plane = &*rig.ready.box_plane;
    let (a, b) = tokio::join!(
        rig.rewinds.rewind(plane, &rig.reader, first),
        rig.rewinds.rewind(plane, &rig.reader, first),
    );
    let a = a.unwrap();
    let b = b.unwrap();
    assert_eq!(a.outcome, "rewound");
    assert_eq!(a.previous_ack_floor, floor);
    assert_eq!(b.outcome, "not_behind");
    assert_eq!(b.previous_ack_floor, first);
    assert_eq!(rig.plane.ack_one(READER).await, lost_one);
}

#[tokio::test]
async fn bootstrap_finishes_a_rewind_interrupted_after_delete() {
    let Some(rig) = Rig::start().await else {
        return;
    };
    let [first, lost_one, lost_two] = rig.seqs;
    let plane = Interrupted {
        real: &*rig.ready.box_plane,
        after_create: false,
    };
    assert_eq!(
        rig.rewinds
            .rewind(&plane, &rig.reader, first)
            .await
            .err()
            .unwrap()
            .message,
        "no create reply"
    );
    assert!(rig
        .ready
        .box_plane
        .consumer_state(&rig.reader.stream, READER)
        .await
        .unwrap()
        .is_none());
    assert_eq!(rig.pending_intents(), 1);

    rig.plane.bootstrap().await;
    assert_eq!(rig.pending_intents(), 0);
    let config = rig
        .plane
        .consumer(READER)
        .await
        .get_info()
        .await
        .unwrap()
        .config;
    assert_eq!(
        config.deliver_policy,
        jetstream::consumer::DeliverPolicy::ByStartSequence {
            start_sequence: lost_one
        }
    );
    assert_eq!(rig.plane.ack_one(READER).await, lost_one);
    assert_eq!(rig.plane.ack_one(READER).await, lost_two);
}

#[tokio::test]
async fn bootstrap_does_not_repeat_a_rewind_whose_create_reply_was_lost() {
    let Some(rig) = Rig::start().await else {
        return;
    };
    let [first, lost_one, lost_two] = rig.seqs;
    let plane = Interrupted {
        real: &*rig.ready.box_plane,
        after_create: true,
    };
    assert_eq!(
        rig.rewinds
            .rewind(&plane, &rig.reader, first)
            .await
            .err()
            .unwrap()
            .message,
        "no create reply"
    );
    assert_eq!(rig.plane.ack_one(READER).await, lost_one);
    let before = rig.read_cursor().await;
    rig.plane.bootstrap().await;
    assert_eq!(rig.read_cursor().await, before);
    assert_eq!(rig.plane.ack_one(READER).await, lost_two);
}

#[tokio::test]
async fn bootstrap_clears_the_intent_without_resetting_a_different_replacement_reader() {
    for replacement in ["all", "earlier", "later"] {
        let Some(rig) = Rig::start().await else {
            return;
        };
        let [first, requested, later] = rig.seqs;
        let real = &*rig.ready.box_plane;
        let plane = Interrupted {
            real,
            after_create: false,
        };
        let error = rig
            .rewinds
            .rewind(&plane, &rig.reader, first)
            .await
            .err()
            .unwrap();
        assert_eq!(error.message, "no create reply");
        assert_eq!(rig.pending_intents(), 1);

        let first_delivery = match replacement {
            "all" => {
                real.ensure_module_durable(&rig.plane.names, &rig.reader)
                    .await
                    .unwrap();
                first
            }
            "earlier" => {
                real.create_durable_at(&rig.reader, first).await.unwrap();
                first
            }
            "later" => {
                real.create_durable_at(&rig.reader, later).await.unwrap();
                later
            }
            _ => unreachable!(),
        };
        assert_eq!(rig.plane.ack_one(READER).await, first_delivery);
        let next = if replacement == "later" {
            rig.plane.store_event("broca", "after_recovery").await
        } else {
            requested
        };
        let before = rig.read_cursor().await;
        rig.plane.bootstrap().await;
        assert_eq!(rig.pending_intents(), 0, "{replacement}");
        assert_eq!(rig.read_cursor().await, before, "{replacement}");
        assert_eq!(rig.plane.ack_one(READER).await, next, "{replacement}");
    }
}

/// A lost create reply leaves the real deletion (and optionally the real creation)
/// on the server. Bootstrap then reads the same store using a new box connection.
struct Interrupted<'a> {
    real: &'a dyn BoxPlane,
    after_create: bool,
}

#[async_trait]
impl BoxPlane for Interrupted<'_> {
    async fn stream_position(&self, stream: &str) -> Result<StreamPosition, PlaneError> {
        self.real.stream_position(stream).await
    }
    async fn consumer_state(
        &self,
        stream: &str,
        durable: &str,
    ) -> Result<Option<ConsumerState>, PlaneError> {
        self.real.consumer_state(stream, durable).await
    }
    async fn delete_durable(&self, stream: &str, durable: &str) -> Result<bool, PlaneError> {
        self.real.delete_durable(stream, durable).await
    }
    async fn create_durable_at(
        &self,
        durable: &DurableConsumer,
        seq: u64,
    ) -> Result<(), PlaneError> {
        if self.after_create {
            self.real.create_durable_at(durable, seq).await?;
        }
        Err(PlaneError::new("no create reply"))
    }
    async fn ensure_census(&self, _: &AccountNames) -> Result<(), PlaneError> {
        unreachable!()
    }
    async fn ensure_stream(&self, _: &StreamSpec) -> Result<(), PlaneError> {
        unreachable!()
    }
    async fn publish(&self, _: &str, _: Vec<u8>) -> Result<(), PlaneError> {
        unreachable!()
    }
    async fn census_put(&self, _: &str, _: Vec<u8>) -> Result<(), PlaneError> {
        unreachable!()
    }
    async fn census_get(
        &self,
        _: &AccountNames,
        _: &str,
    ) -> Result<Option<CensusRecord>, PlaneError> {
        unreachable!()
    }
    async fn census_delete(&self, _: &AccountNames, _: &str, _: u64) -> Result<(), PlaneError> {
        unreachable!()
    }
    async fn create_durable(&self, _: &DurableConsumer) -> Result<(), PlaneError> {
        unreachable!()
    }
    async fn purge_subject(&self, _: &str, _: &str) -> Result<u64, PlaneError> {
        unreachable!()
    }
    async fn consumer_names(&self, _: &str) -> Result<Vec<String>, PlaneError> {
        unreachable!()
    }
}
