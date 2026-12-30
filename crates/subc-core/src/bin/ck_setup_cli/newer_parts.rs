use subc_core::setup::presentation::{self, SetupEvent};

pub(super) fn note_service_update(observed: &subc_core::setup::SetupObserved) {
    if observed.core_update_available() {
        presentation::emit_with_stream(
            SetupEvent::SummaryNote {
                line: "A newer version of CortexKit is available. Run `ck upgrade`.".into(),
            },
            SetupEvent::SummaryNote {
                line: "A newer version of CortexKit is available. Update CortexKit in Alfonso."
                    .into(),
            },
        );
    }
}

pub(super) async fn say_if_newer(check: Option<impl FnOnce() -> usize + Send + 'static>) {
    let Some(check) = check else { return };
    let count = tokio::task::spawn_blocking(check).await.unwrap_or_default();
    let (beginning, pronoun) = match count {
        0 => return,
        1 => ("One part got a newer version meanwhile.".into(), "it"),
        count => (
            format!("{count} parts got a newer version meanwhile."),
            "them",
        ),
    };
    presentation::emit_with_stream(
        SetupEvent::SummaryNote {
            line: format!("{beginning} Update {pronoun} with ck upgrade or in Alfonso."),
        },
        SetupEvent::StreamNote {
            kind: "newer_parts_available",
            line: format!("{beginning} Update {pronoun} in Alfonso."),
            lines: Vec::new(),
        },
    );
}
