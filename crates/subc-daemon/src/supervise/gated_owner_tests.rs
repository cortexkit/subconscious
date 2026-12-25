//! A settings owner for tests that start modules under an approval.

use super::*;
use std::path::Path;

/// `spec` is the only module of its configuration, approved when `stamped`.
pub(super) fn gated_owner(
    root: &Path,
    spec: &ModuleSpec,
    stamped: bool,
) -> Arc<crate::config_gate::runtime::RuntimeOwner> {
    use crate::config_gate::{
        capture::ConfigCapturer, runtime::RuntimeOwner, ApprovalFacts, ApprovalReply, PlanKind,
        PresenceDecision,
    };
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let root = root.join(format!(
        "gate-{}",
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    std::fs::create_dir_all(root.join("store")).unwrap();
    let daemon_path = root.join("subc.jsonc");
    std::fs::write(&daemon_path, serde_json::to_vec(&serde_json::json!({
        "version":1, "modules":{spec.module_id.clone():{
            "program":spec.program, "args":spec.args, "env":spec.env.iter().cloned().collect::<std::collections::BTreeMap<_,_>>(),
            "protocol":spec.protocol, "registration_channel":spec.protocol == ModuleProtocol::Subc,
            "carry_containment":spec.carry_containment
        }}
    })).unwrap()).unwrap();
    let owner = Arc::new(RuntimeOwner::new(
        "suspended-test".into(),
        crate::config_store::ConfigStore::open_digest_only_for_tests(
            crate::config_store::StoreRoot::from_service_definition(root.join("store")).unwrap(),
        ),
        ConfigCapturer {
            fleet: Default::default(),
            daemon_path,
            config_home: root,
            projects: Arc::new(crate::config_gate::capture::OfflineProjectRegistry),
        },
    ));
    if stamped {
        let prepared = owner.prepare(PlanKind::Stamp).unwrap();
        let plan = owner
            .finish_plan(prepared, crate::config_gate::runtime::daemon_review)
            .unwrap();
        let facts = ApprovalFacts {
            connection: 7,
            owner_uid: true,
            desktop_app: true,
            attested_operator_app: true,
            os_prompt_available: true,
            phone: None,
            caller: crate::caller_identity::CallerIdentity::default(),
        };
        owner
            .desktop_view_delivered(crate::ConnectionId::new(7), &plan)
            .unwrap();
        let challenge = owner.begin_approval(&plan.digest, &facts).unwrap();
        owner
            .finish_approval(
                challenge.attempt(),
                &facts,
                ApprovalReply::Presence(PresenceDecision::InteractiveApproval),
                1,
            )
            .unwrap();
    }
    // Suspended verification applies only to gated launches. These tests need
    // real approved program authority, not just a configured trampoline.
    owner
}
