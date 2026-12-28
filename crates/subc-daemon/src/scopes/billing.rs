//! Billing follows only verified parent links and never becomes record authority.

use super::*;

#[cfg(test)]
#[path = "billing_tests.rs"]
mod tests;

const MAX_ENDED_BILLING_REFS: usize = 10_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct BillingIdentity {
    agent: Option<String>,
    project: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum BillingLink {
    Pending,
    Linked(BillingIdentity, Option<u64>),
    Ended,
}

impl BillingLink {
    pub(super) fn state(&self) -> ParentState {
        match self {
            Self::Pending => ParentState::Pending,
            Self::Linked(..) => ParentState::Linked,
            Self::Ended => ParentState::Ended,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub(super) struct EndedBilling {
    by_ref: HashMap<String, (u64, Option<BillingIdentity>)>,
    by_end: BTreeMap<u64, String>,
    next_end: u64,
}

impl EndedBilling {
    pub(super) fn remember(&mut self, scope_ref: &str, scope: &LiveScope) {
        if !scope.record.billed_to_parent {
            return;
        }
        let next = self.next_end;
        self.next_end += 1;
        let replaced = self
            .by_ref
            .insert(scope_ref.into(), (next, scope.billing_identity.clone()));
        debug_assert!(replaced.is_none(), "live refs are not in the ended cache");
        self.by_end.insert(next, scope_ref.into());
        if self.by_end.len() > MAX_ENDED_BILLING_REFS {
            let (_, evicted) = self.by_end.pop_first().expect("over capacity");
            self.by_ref.remove(&evicted);
        }
    }
}

fn identity_refusal() -> RecordRefusal {
    (
        error_codes::SCOPE_BILLING_IDENTITY_CHANGED,
        "billing mode and identity are fixed for this scope ref; use a new ref".into(),
    )
}

impl OwnerScopes {
    pub(super) fn billing_record_refusal(&self, record: &ScopeRecord) -> Option<RecordRefusal> {
        if self
            .live
            .get(&record.scope_ref)
            .is_some_and(|held| held.record.billed_to_parent != record.billed_to_parent)
            || (!record.billed_to_parent
                && self.ended_billing.by_ref.contains_key(&record.scope_ref))
        {
            return Some(identity_refusal());
        }
        if !record.billed_to_parent {
            return None;
        }
        let a = &record.attributes;
        let incompatible = [
            (a.agent_id.is_some(), "agent_id"),
            (a.on_behalf_of_agent.is_some(), "on_behalf_of_agent"),
            (a.delegates, "delegates"),
            (a.flow_id.is_some(), "flow_id"),
            (a.flow_version.is_some(), "flow_version"),
            (a.flow_code_hash.is_some(), "flow_code_hash"),
            (a.flow_install_id.is_some(), "flow_install_id"),
            (a.run_id.is_some(), "run_id"),
            (record.project_id.is_some(), "project_id"),
            (record.kind == ScopeKind::Federated, "kind federated"),
        ];
        if let Some((_, name)) = incompatible.into_iter().find(|(present, _)| *present) {
            return Some((
                error_codes::SCOPE_ATTRIBUTE_NOT_PERMITTED,
                format!("billed_to_parent cannot accompany {name}"),
            ));
        }
        record.parent.is_none().then(|| {
            (
                error_codes::SCOPE_PARENT_NOT_PERMITTED,
                "billed_to_parent requires a parent".into(),
            )
        })
    }

    fn pinned_identity(&self, scope_ref: &str) -> Option<&BillingIdentity> {
        self.live
            .get(scope_ref)
            .and_then(|scope| scope.billing_identity.as_ref())
            .or_else(|| {
                self.ended_billing
                    .by_ref
                    .get(scope_ref)
                    .and_then(|(_, identity)| identity.as_ref())
            })
    }

    pub(super) fn take_billing_identity(
        &mut self,
        scope_ref: &str,
        old: &BTreeMap<String, LiveScope>,
    ) -> Option<BillingIdentity> {
        if let Some((end, identity)) = self.ended_billing.by_ref.remove(scope_ref) {
            self.ended_billing.by_end.remove(&end);
            return identity;
        }
        old.get(scope_ref)
            .and_then(|scope| scope.billing_identity.clone())
    }
}

impl LiveScope {
    pub(super) fn billing_parent_deadline(&self) -> Option<u64> {
        match self.billing_link {
            BillingLink::Linked(_, deadline) => deadline,
            _ => None,
        }
    }

    pub(super) fn effective_parent_state(&self, now: u64) -> Option<ParentState> {
        if !self.record.billed_to_parent {
            return self.parent_state;
        }
        Some(
            if self
                .billing_parent_deadline()
                .is_some_and(|deadline| deadline <= now)
            {
                ParentState::Ended
            } else {
                self.billing_link.state()
            },
        )
    }

    pub(super) fn stamp_billing(&self, mut stamp: ScopeStamp, now: u64) -> ScopeStamp {
        stamp.parent_state = self.effective_parent_state(now);
        if self.record.billed_to_parent {
            stamp.billed_to_parent = true;
            if stamp.parent_state == Some(ParentState::Linked) {
                if let BillingLink::Linked(identity, _) = &self.billing_link {
                    stamp
                        .attributes
                        .on_behalf_of_agent
                        .clone_from(&identity.agent);
                    stamp.project_id.clone_from(&identity.project);
                }
            }
        }
        stamp
    }

    pub(super) fn check_billing_link(&self, now: u64) -> Result<(), ScopeAdmissionRefusal> {
        if !self.record.billed_to_parent {
            return Ok(());
        }
        match self.effective_parent_state(now) {
            Some(ParentState::Linked) => Ok(()),
            Some(ParentState::Pending) => Err(ScopeAdmissionRefusal {
                code: error_codes::SCOPE_PARENT_PENDING,
                message: "the parent link for this scope's billing is pending".into(),
            }),
            Some(ParentState::Ended) => Err(ScopeAdmissionRefusal {
                code: error_codes::SCOPE_PARENT_ENDED,
                message: "the parent link for this scope's billing has ended".into(),
            }),
            None => unreachable!("a billed scope always has a parent"),
        }
    }
}

type BillingKey<'a> = (&'a str, &'a str);

struct Staged<'a> {
    owner: &'a str,
    held: &'a OwnerScopes,
    next: &'a BTreeMap<String, ScopeRecord>,
    new_links: &'a HashMap<String, ParentState>,
}

struct BillingView<'a> {
    table: &'a ScopeTable,
    staged: Option<Staged<'a>>,
    now: u64,
    settled: HashMap<BillingKey<'a>, BillingLink>,
    refused: Option<&'a str>,
}

impl<'a> BillingView<'a> {
    fn new(table: &'a ScopeTable, now: u64, staged: Option<Staged<'a>>) -> Self {
        Self {
            table,
            staged,
            now,
            settled: HashMap::new(),
            refused: None,
        }
    }

    fn record(&self, (owner, scope_ref): BillingKey<'a>) -> Option<&'a ScopeRecord> {
        if let Some(stage) = &self.staged {
            if stage.owner == owner {
                return stage.next.get(scope_ref);
            }
        }
        self.table
            .owners
            .get(owner)?
            .live
            .get(scope_ref)
            .map(|scope| &scope.record)
    }

    fn owner_state(&self, owner: &str) -> Option<&'a OwnerScopes> {
        if let Some(stage) = &self.staged {
            if stage.owner == owner {
                return Some(stage.held);
            }
        }
        self.table.owners.get(owner)
    }

    fn proposed_link(&self, (owner, scope_ref): BillingKey<'a>) -> Option<ParentState> {
        self.staged
            .as_ref()
            .filter(|stage| stage.owner == owner)?
            .new_links
            .get(scope_ref)
            .copied()
    }

    fn parent_key(
        &self,
        key: BillingKey<'a>,
        record: &'a ScopeRecord,
    ) -> Result<BillingKey<'a>, BillingLink> {
        let parent = record
            .parent
            .as_ref()
            .expect("billing records require a parent");
        let parent_owner = reserved_module_id(&parent.owner).ok_or(BillingLink::Ended)?;
        let parent_key = (parent_owner, parent.scope_ref.as_str());
        let held = self
            .owner_state(key.0)
            .and_then(|owner| owner.live.get(key.1));
        let proposed = self.proposed_link(key);
        if proposed.is_none() && held.is_some_and(|scope| scope.billing_link == BillingLink::Ended)
        {
            return Err(BillingLink::Ended);
        }
        let state = proposed.or_else(|| held.and_then(|scope| scope.parent_state));
        if state == Some(ParentState::Ended) {
            return Err(BillingLink::Ended);
        }
        if state == Some(ParentState::Pending) {
            let Some(stage) = self
                .staged
                .as_ref()
                .filter(|stage| stage.owner == parent_owner)
            else {
                return Err(BillingLink::Pending);
            };
            let permitted = stage.next.get(&parent.scope_ref).is_some_and(|target| {
                key.0 == parent_owner || target.child_owners.contains(&reserved(key.0))
            });
            if !permitted {
                return Err(BillingLink::Ended);
            }
        }
        self.record(parent_key)
            .filter(|target| target.scope_epoch == parent.scope_epoch)
            .map(|_| parent_key)
            .ok_or(BillingLink::Ended)
    }

    // Walk iteratively: an entire owner's scope set may be one chain. Memoize
    // its tail so many children of the same parent cost only one walk.
    fn resolve(&mut self, root: BillingKey<'a>) -> BillingLink {
        let mut path = Vec::new();
        let mut key = root;
        let mut link = loop {
            if let Some(known) = self.settled.get(&key) {
                break match known {
                    BillingLink::Linked(identity, deadline) => BillingLink::Linked(
                        identity.clone(),
                        deadline
                            .iter()
                            .copied()
                            .chain(self.record(key).and_then(|record| record.expires_at_ms))
                            .min(),
                    ),
                    link => link.clone(),
                };
            }
            let Some(record) = self.record(key) else {
                break BillingLink::Ended;
            };
            if record
                .expires_at_ms
                .is_some_and(|deadline| deadline <= self.now)
            {
                break BillingLink::Ended;
            }
            if !record.billed_to_parent {
                break BillingLink::Linked(
                    BillingIdentity {
                        agent: record
                            .attributes
                            .agent_id
                            .clone()
                            .or_else(|| record.attributes.on_behalf_of_agent.clone()),
                        project: record.project_id.clone(),
                    },
                    record.expires_at_ms,
                );
            }
            match self.parent_key(key, record) {
                Ok(parent) => {
                    // Processing a key twice would be a cycle, never a source
                    // of billing identity. Replace the sentinel on the way back.
                    self.settled.insert(key, BillingLink::Ended);
                    path.push((key, record.expires_at_ms));
                    key = parent;
                }
                Err(unlinked) => break unlinked,
            }
        };
        self.settled.entry(key).or_insert_with(|| link.clone());
        while let Some((key, deadline)) = path.pop() {
            if let BillingLink::Linked(identity, inherited_deadline) = &link {
                let pinned = self
                    .owner_state(key.0)
                    .and_then(|owner| owner.pinned_identity(key.1));
                if pinned.is_some_and(|pinned| pinned != identity) {
                    // A proposed link is refused, rather than committing a
                    // repoint that would end it. An already accepted link,
                    // including a pending one, instead settles to ended.
                    if self.proposed_link(key).is_some() {
                        self.refused.get_or_insert(key.1);
                    }
                    link = BillingLink::Ended;
                } else {
                    self.settled.insert(key, link.clone());
                    // The scope's own deadline is already handled by normal
                    // scope expiry. Its children also depend on that deadline.
                    link = BillingLink::Linked(
                        identity.clone(),
                        inherited_deadline.iter().copied().chain(deadline).min(),
                    );
                    continue;
                }
            }
            self.settled.insert(key, link.clone());
        }
        self.settled
            .get(&root)
            .expect("resolution stored the root")
            .clone()
    }
}

impl ScopeTable {
    pub(crate) fn check_billing_relay(
        &self,
        selector: &ScopeSelector,
        tag: ScopeTag,
    ) -> Result<(), ScopeAdmissionRefusal> {
        let (_, scope) = self.resolve(selector, true)?;
        if scope.tag() != tag {
            return Err(ScopeAdmissionRefusal {
                code: error_codes::SCOPE_CHANGED,
                message: "the scope changed before its billed bind was relayed; re-open it".into(),
            });
        }
        scope.check_billing_link((self.wall_clock)())
    }

    pub(super) fn staged_billing_refusal(
        &self,
        owner: &str,
        held: &OwnerScopes,
        next: &BTreeMap<String, ScopeRecord>,
        new_links: &HashMap<String, ParentState>,
        records: &[ScopeRecord],
        now: u64,
    ) -> Option<(usize, RecordRefusal)> {
        let mut view = BillingView::new(
            self,
            now,
            Some(Staged {
                owner,
                held,
                next,
                new_links,
            }),
        );
        for record in records
            .iter()
            .filter(|record| record.billed_to_parent && new_links.contains_key(&record.scope_ref))
        {
            view.resolve((owner, &record.scope_ref));
            if let Some(scope_ref) = view.refused {
                let index = records
                    .iter()
                    .position(|record| record.scope_ref == scope_ref)?;
                return Some((index, identity_refusal()));
            }
        }
        None
    }

    pub(super) fn refresh_billing_links(&mut self, changes: &mut Vec<ScopeTagChange>, now: u64) {
        let mut updates = Vec::new();
        let mut view = BillingView::new(self, now, None);
        for (owner, state) in &self.owners {
            for (scope_ref, scope) in &state.live {
                if scope.record.billed_to_parent {
                    let link = view.resolve((owner, scope_ref));
                    if scope.billing_link != link {
                        updates.push((owner.clone(), scope_ref.clone(), link));
                    }
                }
            }
        }
        let mut positions: HashMap<_, _> = changes
            .iter()
            .enumerate()
            .map(|(index, change)| ((change.owner.clone(), change.scope_ref.clone()), index))
            .collect();
        for (owner, scope_ref, link) in updates {
            let version = self.next_version();
            let scope = self
                .owners
                .get_mut(&owner)
                .unwrap()
                .live
                .get_mut(&scope_ref)
                .unwrap();
            let before = scope.tag();
            let drain = if link == BillingLink::Ended
                || scope.billing_link.state() == ParentState::Linked && link == BillingLink::Pending
            {
                ScopeDrain::All(RouteCloseReason::ScopeParentEnded)
            } else {
                ScopeDrain::Nothing
            };
            if let BillingLink::Linked(identity, _) = &link {
                scope
                    .billing_identity
                    .get_or_insert_with(|| identity.clone());
            }
            scope.billing_link = link;
            scope.version = version;
            let after = Some(scope.tag());
            if let Some(index) = positions.remove(&(owner.clone(), scope_ref.clone())) {
                let change = &mut changes[index];
                change.after = after;
                let previous = std::mem::replace(&mut change.drain, ScopeDrain::Nothing);
                change.drain = previous.widen(drain);
            } else {
                changes.push(ScopeTagChange {
                    owner,
                    scope_ref,
                    before: Some(before),
                    after,
                    drain,
                });
            }
        }
    }
}
