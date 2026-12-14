use super::*;
use std::{cell::Cell, time::Duration};

impl ProcessTable {
    /// Run the Unix walker over a synthetic listing and return its session
    /// and resource probe counts. Each examined live PID gets one resource read.
    #[doc(hidden)]
    pub fn from_test_listing(
        listing: &[ProcessMember],
        interest: Option<&ProcessTableInterest>,
    ) -> (Self, usize, usize) {
        let probe = ListingProbe {
            members: listing.iter().map(|member| (member.pid, member)).collect(),
            sessions: Cell::new(0),
            resources: Cell::new(0),
        };
        let table = Self::read_probed(
            || {
                Ok(listing
                    .iter()
                    .map(|member| {
                        (
                            member.pid,
                            Some(member.parent_pid),
                            None,
                            Some(member.start_time),
                        )
                    })
                    .collect())
            },
            &probe,
            interest,
        )
        .unwrap();
        (table, probe.sessions.get(), probe.resources.get())
    }
}

struct ListingProbe<'a> {
    members: BTreeMap<u32, &'a ProcessMember>,
    sessions: Cell<usize>,
    resources: Cell<usize>,
}

impl Probe for ListingProbe<'_> {
    fn parent(&self, pid: u32) -> Option<u32> {
        self.members.get(&pid).map(|member| member.parent_pid)
    }

    fn session(&self, pid: u32) -> Option<u32> {
        self.sessions.set(self.sessions.get() + 1);
        self.members.get(&pid)?.session_id
    }

    fn name(&self, pid: u32) -> String {
        self.members[&pid].name.clone()
    }

    fn identity(&self, pid: u32) -> crate::IdentityRead {
        self.members
            .get(&pid)
            .map_or(crate::IdentityRead::Gone, |member| {
                crate::IdentityRead::Alive(member.start_time)
            })
    }

    fn possibly_live(&self, pid: u32) -> bool {
        self.members.contains_key(&pid)
    }

    fn usage(&self, pid: u32) -> Option<Usage> {
        self.resources.set(self.resources.get() + 1);
        let member = self.members[&pid];
        let mut usage = member.resources?;
        usage.cpu_user = Duration::from_millis(member.own_cpu_ms?);
        usage.cpu_system = Duration::ZERO;
        Some((
            usage,
            Duration::from_millis(member.reaped_cpu_ms?),
            Duration::ZERO,
        ))
    }
}
