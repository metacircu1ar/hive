//! Wake the actor for a human answer; keep its native request on the original turn.
use super::{IncomingFrame, Result, SessionLoop, outgoing};
use crate::{
    approvals::NativeRequestId,
    runtime::{
        api,
        provider::{error::protocol, protocol::ServerMethod},
    },
};
use serde::Deserialize;
use serde_json::Value;
#[derive(Deserialize)]
struct Fields {
    request: NativeRequestId,
    file: String,
}
pub(super) struct Pending {
    route: Value,
    approval: String,
    pub(super) sent: bool,
}
impl SessionLoop<'_> {
    pub(super) async fn permission_frame(&mut self, frame: &IncomingFrame) -> Result<bool> {
        let Some(method) = frame.method() else {
            return Ok(false);
        };
        if !matches!(
            method,
            ServerMethod::AntigravityPermission | ServerMethod::AntigravityPermissionSent
        ) {
            return Ok(false);
        }
        let p = frame.params();
        if p.thread_id() != Some(self.thread_id)
            || self
                .active
                .as_ref()
                .is_none_or(|t| Some(t.turn_id.as_str()) != p.turn_id())
        {
            return Err(protocol());
        }
        if *method == ServerMethod::AntigravityPermissionSent {
            let held = self.native_permission.take().ok_or_else(protocol)?;
            if !held.sent || p.raw().get("route") != Some(&held.route) {
                return Err(protocol());
            }
            self.execution
                .agent(move |core, a| core.store().native_sent(a, &held.approval))
                .await?;
            return Ok(true);
        }
        let event: Fields = crate::decode::object(p.raw()).map_err(|_| protocol())?;
        if !frame.is_request() {
            return Err(protocol());
        }
        if self.native_permission.is_some() || self.interrupt_sent {
            self.rpc
                .send(outgoing::unsupported(
                    frame.raw_id(),
                    "This native permission has no active provider request.",
                ))
                .await?;
            return Ok(true);
        }
        let approval = self
            .execution
            .agent(move |core, a| {
                core.store()
                    .begin_native_approval(a, event.request, &event.file)
            })
            .await;
        match approval {
            Ok(approval) => {
                self.native_permission = Some(Pending {
                    approval,
                    route: frame.raw_id().clone(),
                    sent: false,
                });
            }
            Err(crate::error::Error::ApprovalClosed { .. }) => {
                self.rpc
                    .send(outgoing::unsupported(
                        frame.raw_id(),
                        "Another approval is active.",
                    ))
                    .await?;
            }
            Err(e) => return Err(e),
        }
        Ok(true)
    }
    pub(super) async fn deliver_native_decision(&mut self) -> Result<()> {
        let Some(pending) = self.native_permission.as_mut().filter(|p| !p.sent) else {
            return Ok(());
        };
        let id = pending.approval.clone();
        if let Some(action) = self
            .execution
            .agent(move |core, a| core.store().claim_native_answer(a, &id))
            .await?
        {
            pending.sent = true;
            self.rpc
                .send(outgoing::tool_reply(
                    &pending.route,
                    &api::value(action),
                    true,
                ))
                .await?;
        }
        Ok(())
    }
}
