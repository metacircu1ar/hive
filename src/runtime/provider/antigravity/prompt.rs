//! Correlate one native prompt and its matching terminal reply to the owning Hive turn.
use super::{Codec, Event, Method, Turn, invalid, outgoing};
use crate::{
    config::Provider,
    error::{Error, Result},
    process::acp::wire::Update,
};
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use uuid::Uuid;

impl Codec {
    pub(super) fn start_prompt(&mut self, id: u64, p: outgoing::TurnStart) -> Result<()> {
        if self.sealed
            || self.session.as_deref() != Some(&p.thread_id)
            || self.turn.is_some()
            || self.active_call.is_some()
            || self.permission.is_some()
            || p.model.as_ref().is_some_and(|m| *m != self.config.model)
            || p.effort.as_ref().is_some_and(|e| *e != self.config.effort)
        {
            return Err(invalid().before_submission());
        }
        if p.input
            .iter()
            .any(|i| !matches!(i, outgoing::TurnInput::Text { .. }))
        {
            return Err(Provider::acp_unverified().before_submission());
        }
        let native = self.native.begin(
            Method::Prompt {
                session: p.thread_id.clone(),
            },
            json!({"sessionId":p.thread_id,"prompt":p.input}),
            Instant::now() + Duration::from_secs(3600),
        )?;
        self.turn = Some(Turn {
            session: p.thread_id,
            id: Uuid::new_v4().to_string(),
            request: id,
            native,
            acknowledged: false,
            interrupt: None,
            text: String::new(),
        });
        Ok(())
    }
    pub(super) fn interrupt(&mut self, id: u64, session: &str, turn: &str) -> Result<()> {
        let Some(_) = self
            .turn
            .as_mut()
            .filter(|t| t.session == session && t.id == turn && t.interrupt.is_none())
        else {
            self.frames.push_back(
                json!({"id":id,"error":{"code":-32000,"message":"No matching active turn."}}),
            );
            return Ok(());
        };
        self.cancel_terminal()?;
        self.invalidate_read()?;
        if let Some(call) = self.active_call.take() {
            // agy may wait for the MCP response before acknowledging session/cancel.
            self.bridge.refuse(call.mcp_id, -32800)?;
            self.revoked_tool = Some(call.id);
        }
        let active = self.turn.as_mut().ok_or_else(invalid)?;
        self.native.cancel(session)?;
        self.hook_allow = None;
        self.permission = None;
        active.interrupt = Some(id);
        Ok(())
    }
    pub(super) fn acknowledge(&mut self) -> Result<()> {
        let t = self.turn.as_mut().ok_or_else(invalid)?;
        if !t.acknowledged {
            t.acknowledged = true;
            self.frames
                .push_back(json!({"id":t.request,"result":{"turn":{"id":t.id}}}));
        }
        Ok(())
    }
    fn finish_turn(&mut self, outcome: std::result::Result<Value, i64>) -> Result<()> {
        self.in_flight_answer = None;
        if let Some(held) = self.held_read.take() {
            self.revoked_read = Some(held.route);
        }
        self.prepared_read = None;
        self.acknowledge()?;
        let t = self.turn.take().ok_or_else(invalid)?;
        let status = match outcome
            .as_ref()
            .ok()
            .and_then(|v| v.get("stopReason"))
            .and_then(Value::as_str)
        {
            Some("end_turn") => "completed",
            Some("cancelled") => "interrupted",
            _ => "failed",
        };
        if let Some(id) = t.interrupt {
            if status == "interrupted" {
                self.reply(id, json!({}));
            } else {
                self.frames.push_back(json!({"id":id,"error":{"code":-32000,"message":"Turn ended before cancellation."}}));
            }
        }
        if let Some(usage) = outcome
            .as_ref()
            .ok()
            .and_then(|v| v.get("usage"))
            .filter(|v| !v.is_null())
        {
            self.frames.push_back(json!({"method":"hive/antigravity/usage","params":{"threadId":t.session,"turnId":t.id,"outcome":status,"model":self.config.model,"usage":usage}}));
        }
        if !t.text.is_empty() {
            self.frames.push_back(
                json!({"method":"item/completed","params":{"threadId":t.session,"turnId":t.id,
                "item":{"type":"agentMessage","id":t.id,"text":t.text,"verifiedModel":true}}}),
            );
        }
        self.frames.push_back(json!({"method":"turn/completed","params":{"threadId":t.session,"turn":{"id":t.id,"status":status}}}));
        Ok(())
    }
    pub(super) fn handle_event(&mut self, event: Event) -> Result<()> {
        match event {
            Event::Reply(ticket, outcome) => {
                if !self.turn.as_ref().is_some_and(|t| t.native == ticket) {
                    return Err(invalid());
                }
                if self.terminal_running()
                    || self.active_call.is_some()
                    || self.permission.is_some()
                    || self.hook_allow.is_some()
                {
                    return Err(invalid());
                }
                if outcome.is_err() && self.turn.as_ref().is_some_and(|t| !t.acknowledged) {
                    let t = self.turn.take().ok_or_else(invalid)?;
                    self.frames.push_back(json!({"id":t.request,"error":{"code":-32000,"message":"Native ACP prompt rejected."}}));
                    return Ok(());
                }
                self.finish_turn(outcome)?;
            }
            Event::Permission {
                owner,
                key,
                request,
            } => {
                if owner != self.config.execution || self.session.as_deref() != Some(&key.session) {
                    return Err(invalid());
                }
                self.acknowledge()?;
                self.native_permission(key, request)?;
            }
            Event::Update {
                owner,
                session,
                update,
            } => {
                if owner != self.config.execution || self.session.as_deref() != Some(&session) {
                    return Err(invalid());
                }
                if matches!(update, Update::Other | Update::Usage) {
                    return Ok(());
                }
                self.acknowledge()?;
                if let Update::AgentText(text) = update {
                    let t = self.turn.as_mut().ok_or_else(invalid)?;
                    if t.text.len().saturating_add(text.len()) > crate::limits::JOIN_TRANSPORT_BYTES
                    {
                        return Err(Error::output_limit(
                            "Provider frame exceeded the capture limit.",
                        ));
                    }
                    t.text.push_str(&text);
                }
            }
        }
        Ok(())
    }
}
