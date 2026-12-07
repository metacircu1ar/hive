//! Only a descriptor-bound copy of a workspace file can reach a native human permission.
use super::{Codec, invalid};
use crate::approvals::ApprovalAction as A;
use crate::{
    error::Result,
    process::acp::{PermissionKey, wire::Permission},
    runtime::provider::protocol::outgoing::ToolResponse,
};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
pub(super) struct Prepared {
    original: String,
    copy: PathBuf,
    call: String,
}
pub(super) struct Held {
    pub route: u64,
    key: PermissionKey,
    allow: String,
    deny: String,
}
impl Codec {
    pub(super) fn prepare_read(&mut self, id: Value, call: &str, path: Option<&str>) -> Result<()> {
        let relative = path.map(Path::new).and_then(|p| {
            p.strip_prefix(&self.native_workspace)
                .or_else(|_| p.strip_prefix(&self.config.cwd))
                .ok()
        });
        let Some(relative) = relative.filter(|_| self.config.workspace_read) else {
            return self.hook.respond(id, json!("deny"));
        };
        if self.read_count >= 32
            || self.held_read.is_some()
            || self.prepared_read.is_some()
            || self.in_flight_answer.is_some()
            || self.active_call.is_some()
            || self.permission.is_some()
            || self.hook_allow.is_some()
        {
            return self.hook.respond(id, json!("deny"));
        }
        let Some(name) = relative.to_str().filter(|s| {
            !s.is_empty()
                && s.len() <= 1024
                && !s.chars().any(char::is_control)
                && relative
                    .components()
                    .all(|part| matches!(part, std::path::Component::Normal(_)))
        }) else {
            return self.hook.respond(id, json!("deny"));
        };
        let copy = match crate::runtime::attachments::approval_copy(
            &self.config.state_root,
            &self.config.cwd,
            &self.config.cwd.join(relative),
            self.hook.private_workspace(),
        ) {
            Ok(p) => p,
            Err(error) => {
                crate::observability::observation_failed("acp_workspace_read", &error);
                return self.hook.respond(id, json!("deny"));
            }
        };
        self.read_count += 1;
        self.hook.respond(id, json!({"read_copy":copy}))?;
        self.prepared_read = Some(Prepared {
            copy,
            original: name.into(),
            call: call.into(),
        });
        Ok(())
    }
    pub(super) fn hold_read(&mut self, key: PermissionKey, request: Permission) -> Result<()> {
        let Some(read) = self.prepared_read.take() else {
            return self.native.answer(&key, None);
        };
        let unique = |kind: &str| {
            let mut options = request.options.iter().filter(|x| x.kind == kind);
            let first = options.next()?;
            options.next().is_none().then(|| first.option_id.clone())
        };
        let options = unique("allow_once").zip(unique("reject_once"));
        let Some(((allow, deny), t)) = options.zip(self.turn.as_ref()).filter(|(_, t)| {
            !self.sealed
                && t.interrupt.is_none()
                && t.session == key.session
                && self.held_read.is_none()
                && read.call == request.tool_call.id
                && request.tool_call.kind.as_deref() == Some("read")
                && request
                    .tool_call
                    .raw_input
                    .get("Path")
                    .and_then(Value::as_str)
                    == read.copy.to_str()
        }) else {
            return self.native.answer(&key, None);
        };
        self.calls = self.calls.checked_add(1).ok_or_else(invalid)?;
        self.frames.push_back(json!({"id":self.calls,"method":"hive/antigravity/permission","params":{"threadId":t.session,
            "turnId":t.id,"request":key.id,"file":read.original}}));
        self.held_read = Some(Held {
            route: self.calls,
            key,
            allow,
            deny,
        });
        Ok(())
    }
    pub(super) fn read_answer(&mut self, response: ToolResponse) -> Result<()> {
        let held = self.held_read.take().ok_or_else(invalid)?;
        let decision = match &response {
            ToolResponse::Success { result, .. }
                if result.success && result.content_items.len() == 1 =>
            {
                serde_json::from_str::<crate::approvals::ApprovalAction>(
                    &result.content_items[0].text,
                )
                .ok()
            }
            _ => None,
        };
        if decision.is_none() {
            // A worker refusal has no durable approval to acknowledge.
            return self.native.answer(&held.key, None);
        }
        let turn = self.turn.as_ref().ok_or_else(invalid)?;
        self.in_flight_answer = Some((held.route, held.key.session.clone(), turn.id.clone()));
        self.native.track_answer(
            &held.key,
            match decision {
                Some(A::Accept) => Some(&held.allow),
                Some(A::Decline) => Some(&held.deny),
                _ => None,
            },
        )
    }
    pub(super) fn invalidate_read(&mut self) -> Result<()> {
        self.prepared_read = None;
        if let Some(held) = self.held_read.take() {
            self.revoked_read = Some(held.route);
            self.native.answer(&held.key, None)?;
        }
        Ok(())
    }
}
