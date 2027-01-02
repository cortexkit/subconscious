//! When the log gets a line about a module's health. A module answers every 30
//! seconds, and one that can't get better by itself, for example because nobody
//! is signed in, would fill the log with the same line.

use super::SupervisorHealthStatus;

/// An unchanged report is written again after this long, so that the newest log
/// file always shows it.
const REPEAT_MS: u64 = 60 * 60 * 1000;

#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct HealthLine {
    written: Option<(SupervisorHealthStatus, String, u64)>,
}

impl HealthLine {
    /// Whether a module that isn't well gets a line now.
    pub(super) fn is_due(
        &mut self,
        status: SupervisorHealthStatus,
        detail: Option<&str>,
        now_ms: u64,
    ) -> bool {
        let words = without_numbers(detail.unwrap_or_default());
        let repeats = self.written.as_ref().is_some_and(|(was, said, at)| {
            *was == status && *said == words && now_ms.saturating_sub(*at) < REPEAT_MS
        });
        if !repeats {
            self.written = Some((status, words, now_ms));
        }
        !repeats
    }

    /// Whether the module was reported as not well and is well again.
    pub(super) fn recovered(&mut self) -> bool {
        self.written.take().is_some()
    }
}

/// Details count seconds and tries ("down for 311s"), which is no news.
fn without_numbers(detail: &str) -> String {
    detail.chars().filter(|c| !c.is_ascii_digit()).collect()
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use super::*;
    use SupervisorHealthStatus::{Degraded, Failing};

    #[test]
    fn an_unchanged_report_is_written_once_an_hour() {
        let mut line = HealthLine::default();
        assert!(line.is_due(Degraded, Some("down for 311s"), 0));
        assert!(!line.is_due(Degraded, Some("down for 343s"), 32_000));
        assert!(line.is_due(Failing, Some("down for 375s"), 64_000));
        assert!(line.is_due(Failing, Some("no answer"), 96_000));
        assert!(!line.is_due(Failing, Some("no answer"), 96_000 + REPEAT_MS - 1));
        assert!(line.is_due(Failing, Some("no answer"), 96_000 + REPEAT_MS));
    }

    #[test]
    fn a_recovery_counts_once_and_the_next_fault_is_news() {
        let mut line = HealthLine::default();
        assert!(!line.recovered());
        assert!(line.is_due(Degraded, None, 0));
        assert!(line.recovered());
        assert!(!line.recovered());
        assert!(line.is_due(Degraded, None, 1_000));
    }

    #[derive(Clone, Default)]
    struct Lines(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Lines {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn repeated_probes_of_a_degraded_module_write_one_line() {
        let lines = Lines::default();
        let sink = lines.clone();
        let _log = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_ansi(false)
                .with_writer(move || sink.clone())
                .finish(),
        );
        let supervisor = Supervisor::new_for_test(
            Arc::new(Registry::default()),
            RestartPolicy::new(0, Duration::ZERO),
        );
        let mut runtime = supervisor.runtime_config();
        runtime.health.on_degraded = HealthAction::Report;
        let snapshot = Arc::new(Mutex::new(SupervisorSnapshot::starting()));
        let spec = ModuleSpec {
            script: None,
            carry_containment: false,
            module_id: "insula".into(),
            program: "/nowhere".into(),
            args: vec![],
            env: vec![],
            reserved: false,
            reserved_prefixes: vec![],
            protocol: ModuleProtocol::None,
            overlap: Default::default(),
        };
        for (at, status) in [
            (0, HealthStatus::Degraded),
            (30_000, HealthStatus::Degraded),
            (60_000, HealthStatus::Degraded),
            (90_000, HealthStatus::Ok),
            (120_000, HealthStatus::Ok),
        ] {
            health_probe::handle_health_report(
                &spec,
                &runtime,
                &supervisor.registry,
                &supervisor.process_liveness,
                &snapshot,
                &mut None,
                HealthReport {
                    status,
                    detail: Some(format!("no sign-in for {at} ms")),
                    metrics: None,
                    summary: None,
                },
                at,
                None,
                health_probe::HealthReportSource::Normal(None),
            )
            .await;
        }
        let text = String::from_utf8(lines.0.lock().unwrap().clone()).unwrap();
        assert_eq!(
            text.matches("module reported non-ok health").count(),
            1,
            "{text}"
        );
        assert_eq!(
            text.matches("module reports ok health again").count(),
            1,
            "{text}"
        );
    }
}
