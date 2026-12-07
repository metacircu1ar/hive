//! Native decisions have one process-local destination. An uncertain send is never claimed twice.
use super::{
    Agent, Approval, ApprovalAction, ApprovalState, Error, EventKind, Result, Store, api, events,
    params, sql_timestamp, state,
};
use crate::approvals::{NativeDelivery, NativePermission, NativeRequestId};
impl Store {
    pub(crate) fn begin_native_approval(
        &self,
        agent: &Agent,
        request: NativeRequestId,
        file: &str,
    ) -> Result<String> {
        let (Some(process), Some(session), Some(turn), Some(execution)) = (
            agent.provider_id(),
            agent.thread_id.as_ref(),
            agent.turn_id.as_ref(),
            agent.execution_id.as_ref(),
        ) else {
            return Err(closed());
        };
        if agent.profile.provider != crate::config::Provider::Antigravity
            || agent.state != crate::runtime::domain::AgentState::Running
            || agent.control.is_some()
            || agent.terminal()
            || self.pending_approval(&agent.id)?.is_some()
        {
            return Err(closed());
        }
        let id = uuid::Uuid::new_v4().to_string();
        let title = "Antigravity file read";
        self.execute_cached("INSERT INTO approvals(id,agent,execution,turn,title,message,destructive,state,created_at,origin,native_process,native_session,native_request,native_delivery)
            VALUES (?1,?2,?3,?4,?5,?6,0,'pending',?7,'acp',?8,?9,?10,'pending')",params![id,agent.id,execution,turn,title,format!("Allow Antigravity to read a copy of {file}?"),sql_timestamp(state::now())?,process,session,api::value(request).to_string()])?;
        self.event_typed(
            agent,
            EventKind::ApprovalRequested,
            events::ApprovalRequested {
                approval_id: &id,
                title: Some(title),
                destructive: false,
                state: ApprovalState::Pending,
            },
        )?;
        Ok(id)
    }
    pub(crate) fn answer_native_approval(
        &self,
        agent: &Agent,
        approval: &Approval,
        action: ApprovalAction,
        reason: Option<&str>,
    ) -> Result<()> {
        if !active(agent, approval) {
            return Err(closed());
        }
        let n=self.execute_cached("UPDATE approvals SET state='answered',action=?2,reason=?3,closed_at=?4 WHERE id=?1 AND state='pending' AND origin='acp' AND native_delivery='pending'",
            params![approval.id,action,reason,sql_timestamp(state::now())?])?;
        if n != 1 {
            return Err(closed());
        }
        self.event_typed(
            agent,
            EventKind::ApprovalClosed,
            events::ApprovalClosed {
                origin: Some(events::ApprovalOrigin {
                    execution: &approval.execution,
                    turn: &approval.turn,
                }),
                approval_id: &approval.id,
                state: ApprovalState::Answered,
                action: Some(action),
                response_message: None,
            },
        )?;
        self.changed(&agent.id);
        Ok(())
    }
    pub(crate) fn claim_native_answer(
        &self,
        agent: &Agent,
        id: &str,
    ) -> Result<Option<ApprovalAction>> {
        let saved = self.approval(id)?;
        if !active(agent, &saved) {
            return Ok(Some(ApprovalAction::Cancel));
        }
        match saved.state {
            ApprovalState::Pending => Ok(None),
            ApprovalState::Answered => {
                let n=self.execute_cached("UPDATE approvals SET native_delivery='uncertain' WHERE id=?1 AND origin='acp' AND state='answered' AND native_delivery='pending'",[id])?;
                if n == 1 {
                    Ok(saved.action)
                } else {
                    Err(closed())
                }
            }
            _ => Ok(Some(ApprovalAction::Cancel)),
        }
    }
    pub(crate) fn native_sent(&self, agent: &Agent, id: &str) -> Result<()> {
        let saved = self.approval(id)?;
        if active(agent, &saved) {
            self.execute_cached("UPDATE approvals SET native_delivery='sent' WHERE id=?1 AND origin='acp' AND state='answered' AND native_delivery='uncertain'",[id])?;
        }
        Ok(())
    }
    pub(crate) fn invalidate_native(&self, agent: &Agent) -> Result<()> {
        if agent.profile.provider != crate::config::Provider::Antigravity {
            return Ok(());
        }
        self.execute_cached("UPDATE approvals SET state=CASE state WHEN 'pending' THEN 'withdrawn' ELSE state END,
            closed_at=COALESCE(closed_at,?2),native_delivery='invalidated' WHERE agent=?1 AND origin='acp' AND native_delivery='pending'",params![agent.id,sql_timestamp(state::now())?])?;
        Ok(())
    }
    pub(crate) fn recover_native_approvals(&self) -> Result<()> {
        self.execute_cached("UPDATE approvals SET state=CASE state WHEN 'pending' THEN 'withdrawn' ELSE state END,
            closed_at=COALESCE(closed_at,?1),native_delivery='invalidated' WHERE origin='acp' AND native_delivery='pending'",[sql_timestamp(state::now())?])?;
        Ok(())
    }
}
fn active(agent: &Agent, a: &Approval) -> bool {
    a.native_permission.as_ref().is_some_and(
        |NativePermission {
             process,
             session,
             delivery,
             ..
         }| {
            *delivery != NativeDelivery::Invalidated
                && agent.profile.provider == crate::config::Provider::Antigravity
                && agent.id == a.agent_id
                && agent.execution_id.as_deref() == Some(&a.execution)
                && agent.turn_id.as_deref() == Some(&a.turn)
                && agent.provider_id() == Some(process)
                && agent.thread_id.as_deref() == Some(session)
                && !agent.terminal()
                && agent.control.is_none()
                && agent.state == crate::runtime::domain::AgentState::Running
        },
    )
}
fn closed() -> Error {
    Error::approval_closed("This native permission has no active provider request.")
}
