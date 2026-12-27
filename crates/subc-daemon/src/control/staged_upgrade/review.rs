use super::{
    busy, control_error_body_frame, release, unsupported, ControlHandler, Ownership, PrepareTask,
};
use crate::{
    control::upgrade_in_place::prepare_image::PrepareBoot,
    operator_confirm::{staged_upgrade::Clock, DeclineKey, Outcome, Reason, StagedApprovalRefusal},
    privileged_prompt::{gate_question, PrivilegedOperation},
    router::{RouteCtx, RouterError},
    supervise::handover::HexBytes,
    Frame,
};
use std::time::Duration;
use subc_control::DaemonPrepareUpgradeRequest;
use subc_protocol::{
    operator_review::{OperatorReviewEntry, OperatorReviewSection},
    ErrorBody,
};

struct ImageCheck(Ownership);

impl Drop for ImageCheck {
    fn drop(&mut self) {
        self.0.lock().image_check = false;
    }
}

impl PrepareTask {
    fn begin_image_check(&self) -> Result<ImageCheck, ErrorBody> {
        let mut state = self.0.owner.lock();
        if !self.0.owns(&state) || state.image_check {
            return Err(busy("prepare_image_check"));
        }
        state.image_check = true;
        Ok(ImageCheck(self.0.owner.clone()))
    }
}

/// Only the writer and commit path can turn this result into a live grant.
#[derive(Debug)]
pub(crate) struct ReviewedPrepare {
    pub(crate) request: DaemonPrepareUpgradeRequest,
    pub(crate) boot: PrepareBoot,
    pub(crate) expires_at_monotonic_ns: u64,
    /// A release that nobody was asked about.
    pub(crate) unasked: bool,
}

#[derive(Debug)]
pub(crate) enum PrepareReview {
    Reviewed(ReviewedPrepare),
    Refused(Frame),
}

#[derive(Default)]
pub(crate) struct ReviewOptions {
    pub(crate) clock: Clock,
    #[cfg(test)]
    pub(crate) before_hash: Option<crate::control::upgrade_in_place::prepare_image::ImageCheckHook>,
}

impl ControlHandler {
    /// Run under the prepare task's revocation race. This only reviews the
    /// request; it neither installs a grant nor sends a frame to the writer.
    pub(crate) async fn review_staged_prepare(
        &self,
        ctx: &RouteCtx,
        frame: &Frame,
        task: &PrepareTask,
        options: &ReviewOptions,
    ) -> Result<PrepareReview, RouterError> {
        let refuse = |body| control_error_body_frame(frame, body).map(PrepareReview::Refused);
        let request = match self.check_staged_prepare(ctx, frame)? {
            Ok(request) => request,
            Err(refusal) => return refuse(refusal),
        };
        let Some(runtime) = &self.upgrade else {
            return refuse(unsupported());
        };
        if runtime.is_ending(self) {
            return refuse(busy("shutdown"));
        }
        let Some(boot) = runtime.prepare_boot().await else {
            return refuse(ErrorBody::new(
                subc_control::upgrade_in_place::UPGRADE_IN_PLACE_UNSUPPORTED,
                "running executable identity is unavailable",
            ));
        };
        let placed = request
            .is_release()
            .then(|| HexBytes::from_hex(request.executable_sha256().as_bytes()))
            .flatten();
        let check_path = || async {
            boot.check_path(
                placed,
                task.begin_image_check()?,
                #[cfg(test)]
                options.before_hash.clone(),
            )
            .await
        };
        // The commit happens after the parent has replaced the installed file.
        // Refuse here for everything the commit would refuse for, so nobody
        // approves an update that can't start.
        let blocker = || -> Result<Option<ErrorBody>, RouterError> {
            Ok(self
                .staged_refusal(ctx, frame, DaemonPrepareUpgradeRequest::OP)?
                .or_else(|| runtime.blocker(self)))
        };
        if let Some(refusal) = blocker()? {
            return refuse(refusal);
        }
        if let Err(refusal) = check_path().await {
            return refuse(refusal);
        }
        let caller = self.resolve_caller(ctx.connection_id).await;
        if request.is_release() {
            let release = match self.admit_release(runtime, &request).await {
                Ok(release) => release,
                Err(reason) => return refuse(release::refused(reason)),
            };
            if !self.confirms_every_restart() {
                let Some(expires_at_monotonic_ns) = options.clock.approval_expiry() else {
                    return Ok(PrepareReview::Refused(
                        Outcome::unavailable(Reason::StagedUpgrade(StagedApprovalRefusal::Clock))
                            .frame(frame),
                    ));
                };
                // Reading the release lists takes a moment.
                if let Some(refusal) = blocker()? {
                    return refuse(refusal);
                }
                tracing::info!(
                    %release,
                    executable_sha256 = request.executable_sha256(),
                    caller = %caller.description(),
                    "service upgrade to a CortexKit release approved without a question"
                );
                return Ok(PrepareReview::Reviewed(ReviewedPrepare {
                    request,
                    boot,
                    expires_at_monotonic_ns,
                    unasked: true,
                }));
            }
        }
        let digest = request.executable_sha256();
        let description = format!(
            "Prepare CortexKit service update. Requester-supplied SHA-256, not yet verified: {digest}"
        );
        let details = self.question_details();
        let Some(question) = gate_question(
            &description,
            Some("Prepare an update of the CortexKit service"),
            &[digest],
            &caller,
            details,
        ) else {
            return Ok(PrepareReview::Refused(
                Outcome::unavailable(Reason::StagedUpgrade(StagedApprovalRefusal::PromptText))
                    .frame(frame),
            ));
        };
        let question = question.with_gate_words(
            crate::prompt_words::service_phrase("ask_prepare_update"),
            &caller,
            details,
        );
        let mut review = self
            .service_review(
                ctx.connection_id,
                Some(PrivilegedOperation::UpgradeInPlace {
                    executable_sha256: None,
                }),
                &caller,
                details,
            )
            .await;
        review.document.title = "Prepare CortexKit service update".into();
        review.document.sections[0].entries[0].label =
            "Approve placement before upgrading the service".into();
        if details {
            review.document.sections.insert(
                1,
                OperatorReviewSection {
                    heading: "Candidate (not the running image)".into(),
                    entries: vec![OperatorReviewEntry {
                        label: "Requester-supplied, not yet verified SHA-256".into(),
                        detail: Some(digest.into()),
                    }],
                },
            );
        }
        let outcome = self
            .forwarding
            .operator_confirms()
            .approve_staged_upgrade(
                ctx,
                frame,
                question,
                caller.description(),
                DeclineKey::for_caller(&caller, ctx.connection_id),
                review,
                options.clock.clone(),
            )
            .await;
        if outcome.code != "confirmed" {
            return Ok(PrepareReview::Refused(outcome.frame(frame)));
        }
        let unavailable = |reason| {
            Ok(PrepareReview::Refused(
                Outcome::unavailable(Reason::StagedUpgrade(reason)).frame(frame),
            ))
        };
        let Some(expires_at_monotonic_ns) = outcome.staged_expires_at else {
            return unavailable(StagedApprovalRefusal::Clock);
        };
        let remaining = || {
            let now = options.clock.now()?;
            expires_at_monotonic_ns
                .checked_sub(now)
                .filter(|ns| *ns != 0)
        };
        let Some(ns) = remaining() else {
            return unavailable(StagedApprovalRefusal::Expired);
        };
        match tokio::time::timeout(Duration::from_nanos(ns), check_path()).await {
            Ok(Ok(())) => (),
            Ok(Err(refusal)) => return refuse(refusal),
            Err(_) => return unavailable(StagedApprovalRefusal::Expired),
        }
        // Work may have started while the person was deciding. This is the last
        // check before the approval is issued.
        if let Some(refusal) = blocker()? {
            return refuse(refusal);
        }
        if remaining().is_none() {
            return unavailable(StagedApprovalRefusal::Expired);
        }
        Ok(PrepareReview::Reviewed(ReviewedPrepare {
            request,
            boot,
            expires_at_monotonic_ns,
            unasked: false,
        }))
    }
}
