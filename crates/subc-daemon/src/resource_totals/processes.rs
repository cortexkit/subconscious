use std::{collections::BTreeSet, path::Path};

use subc_control::{ChildMemoryKind, SupervisorProcess, SupervisorProcessRole};
use subc_os::{MemoryKind, ProcessMember};

const MAX_PROCESSES: usize = 256;

#[derive(Debug)]
pub(crate) struct ProcessCensus {
    pub measured_at_ms: u64,
    pub memory_kind: ChildMemoryKind,
    pub processes: Vec<SupervisorProcess>,
    pub truncated: bool,
}

impl ProcessCensus {
    pub(super) fn from_members(
        measured_at_ms: u64,
        root: Option<(u32, u64)>,
        own: &[ProcessMember],
        agents: &[ProcessMember],
    ) -> Option<Self> {
        use SupervisorProcessRole::{AgentCommand, Child, Root};
        let mut seen = BTreeSet::new();
        let mut members = agents
            .iter()
            .map(|member| (member, AgentCommand))
            .chain(own.iter().map(|member| (member, Child)))
            .filter(|(member, _)| seen.insert((member.pid, member.start_time)))
            .map(|(member, role)| {
                let identity = (member.pid, member.start_time);
                Some((
                    member,
                    if Some(identity) == root { Root } else { role },
                    member.resources?,
                    member.own_cpu_ms?,
                ))
            })
            .collect::<Option<Vec<_>>>()?;
        let memory_kind = match members.first()?.2.memory_kind {
            MemoryKind::ResidentSet => ChildMemoryKind::ResidentSet,
            MemoryKind::PhysFootprint => ChildMemoryKind::PhysFootprint,
            MemoryKind::WindowsWorkingSet => ChildMemoryKind::WindowsWorkingSet,
        };
        members.sort_unstable_by_key(|(member, role, usage, _)| {
            (
                *role != Root,
                std::cmp::Reverse(usage.memory_bytes),
                member.pid,
            )
        });
        let truncated = members.len() > MAX_PROCESSES;
        let processes = members
            .into_iter()
            .take(MAX_PROCESSES)
            .map(|(member, role, usage, cpu_ms)| SupervisorProcess {
                pid: member.pid,
                parent_pid: member.parent_pid,
                name: Path::new(&member.name)
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or_default()
                    .to_owned(),
                role,
                start_time_ms: member.start_time_ms,
                cpu_ms,
                memory_bytes: usage.memory_bytes,
            })
            .collect();
        Some(Self {
            measured_at_ms,
            memory_kind,
            processes,
            truncated,
        })
    }
}

#[cfg(all(test, unix))]
mod supervisor_reads_tests {
    use super::*;

    #[test]
    fn supervisor_reads_process_census_deduplicates_before_ordering_and_capping() {
        use std::time::Duration;
        let members: Vec<_> = (1..=260)
            .map(|pid| ProcessMember {
                pid,
                parent_pid: if pid == 1 { 0 } else { 1 },
                session_id: None,
                name: format!("/example/bin/process-{pid}"),
                start_time: u64::from(pid),
                start_time_ms: 10_000 + u64::from(pid),
                resources: Some(subc_os::ResourceUsage {
                    memory_bytes: u64::from(pid),
                    memory_kind: MemoryKind::ResidentSet,
                    swap_bytes: None,
                    cpu_user: Duration::from_secs(999),
                    cpu_system: Duration::ZERO,
                }),
                own_cpu_ms: Some(u64::from(pid) * 2),
                reaped_cpu_ms: Some(999_000),
            })
            .collect();
        let census =
            ProcessCensus::from_members(42, Some((1, 1)), &members, &members[259..]).unwrap();
        assert_eq!(census.measured_at_ms, 42);
        assert_eq!(census.memory_kind, ChildMemoryKind::ResidentSet);
        assert!(census.truncated);
        assert_eq!(census.processes.len(), 256);
        assert_eq!(census.processes[0].pid, 1);
        assert_eq!(census.processes[0].role, SupervisorProcessRole::Root);
        assert_eq!(census.processes[1].pid, 260);
        assert_eq!(
            census.processes[1].role,
            SupervisorProcessRole::AgentCommand
        );
        assert_eq!(census.processes[1].name, "process-260");
        assert_eq!(census.processes[1].cpu_ms, 520);
        assert_eq!(census.processes[2].pid, 259);
        assert_eq!(census.processes[2].role, SupervisorProcessRole::Child);
        assert_eq!(census.processes.last().unwrap().pid, 6);
    }
}
