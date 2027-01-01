//! Bounded, read-only diagnostics for the local stack and its daemon.

mod account_checks;
mod cause_facts;
mod fix;
mod host;
#[cfg(target_os = "linux")]
mod linux_app;
mod mcp_checks;
mod module_checks;
mod module_log;
mod placement_checks;
mod program_checks;
mod program_fixes;
mod protection_checks;
mod report;
pub mod rescue;
mod run;
mod stack_checks;
mod window_checks;

#[cfg(test)]
mod tests;

#[cfg(all(test, feature = "test-support"))]
pub(crate) use tests::run_with_blocked_describe;

pub use account_checks::{added_not_used, AddedNotUsed};
#[cfg(target_os = "linux")]
pub use linux_app::{linux_app_host_advice, linux_app_host_line};
pub use program_checks::run_program_pool;
pub use program_checks::CheckedProgram;
#[doc(hidden)]
pub use program_checks::FullCheckProgress;
pub use program_fixes::{Guard, Interrupt, Programs, Prompter, WaitStatus};
pub use report::*;
#[doc(hidden)]
pub use run::{apply_stream_fix, check_with_progress, CheckProgress, StreamFix};
#[doc(hidden)]
pub use run::{full_check_with_progress, FullCheckRefusal, FullCheckRun};
pub use run::{run, run_with_programs, run_with_programs_and_summary, ProgramRun, RunningModules};

#[doc(hidden)]
pub use host::safety_level_is_in_force;
pub(crate) use host::{DescribeOutcome, DoctorHost};
pub(crate) use stack_checks::{classify_service_and_daemon, ProcessEntry};

/// Controls which daemon to inspect and whether to attempt an offered revert.
#[derive(Debug, Default)]
pub struct DoctorOptions {
    /// An explicitly selected connection file, if any.
    pub connection_override: Option<std::path::PathBuf>,
    /// Attempt the offered revert through the normal approval flow.
    pub fix: bool,
}

/// Reads one configured module's local log tail when no daemon answers.
pub trait LogFallback: Send + Sync {
    /// Read the bounded tail of the module's active log files without printing.
    fn tail(&self, module_id: &str) -> LogFallbackRead;
}

/// The result of reading a module's local logs and resolving its log locations.
pub struct LogFallbackRead {
    /// The tail, no source (`Ok(None)`), or the read error.
    pub tail: Result<Option<LogTail>, String>,
    /// A non-fatal warning from resolving the run folder, if any.
    pub run_folder_warning: Option<String>,
}

/// Lines read from a configured module's local logs.
pub struct LogTail {
    /// The module whose logs were read.
    pub module_id: String,
    /// Complete lines with their original timestamps and text intact.
    pub entries: Vec<String>,
    /// Whether the byte window excluded file content.
    pub truncated: bool,
}
