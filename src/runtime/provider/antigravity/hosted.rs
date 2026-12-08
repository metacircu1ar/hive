//! The MCP connection has independent kernel peer and session-grant checks. Only its admitted foreground request enters the normal agent dispatcher.
use super::{Codec, GrantedTool, ToolRequest, invalid};
use crate::{
    error::Result,
    process::acp::{PermissionKey, wire::Permission},
    runtime::provider::protocol::outgoing::ToolResponse,
};
use serde_json::{Value, json};

impl Codec {
    pub(super) fn service_hook(&mut self) -> Result<()> {
        let Some(msg) = self.hook.next()? else {
            return Ok(());
        };
        let id = msg.get("id").cloned().ok_or_else(invalid)?;
        if msg.get("method").and_then(Value::as_str) != Some("policy") {
            return self.hook.refuse(id, -32601);
        }
        let session = msg
            .pointer("/params/session")
            .and_then(Value::as_str)
            .ok_or_else(invalid)?;
        let name = msg
            .pointer("/params/tool")
            .and_then(Value::as_str)
            .ok_or_else(invalid)?;
        let call = msg
            .pointer("/params/call")
            .and_then(Value::as_str)
            .ok_or_else(invalid)?;
        let in_turn = !self.sealed
            && self
                .turn
                .as_ref()
                .is_some_and(|t| t.session == session && t.interrupt.is_none());
        if in_turn && self.terminal_running() {
            return self.hook.respond(id, json!("deny"));
        }
        if in_turn && self.config.native_action(name, &msg["params"]) {
            let digest = msg.pointer("/params/file_digest").and_then(Value::as_str);
            if self.hook_allow.is_some() || self.permission.is_some() || self.active_call.is_some()
            {
                return self.hook.respond(id, json!("deny"));
            }
            let Some(digest) = digest.filter(|d| d.len() == 64) else {
                return self.hook.respond(id, json!("deny"));
            };
            self.hook_allow = Some(GrantedTool {
                name: name.to_owned(),
                call: call.to_owned(),
                file_digest: Some(digest.to_owned()),
            });
            return self.hook.respond(id, json!("force_ask"));
        }
        if in_turn && self.config.workspace_read && name == "read_file" {
            return self.prepare_read(
                id,
                call,
                msg.pointer("/params/read_path").and_then(Value::as_str),
            );
        }
        let name = name.strip_prefix("mcp_hive_");
        if in_turn && self.config.canary && name == Some("hive_policy_probe") {
            self.denied_probe = true;
        }
        let permit = name.filter(|n| {
            in_turn
                && self.config.advertised(n)
                && self.hook_allow.is_none()
                && self.permission.is_none()
                && !self.terminal_running()
                && self.active_call.is_none()
        });
        let digest = msg["params"]["file_digest"].as_str();
        let decision = if let Some(name) =
            permit.filter(|name| *name != crate::process::acp::terminal::TOOL || digest.is_some())
        {
            self.hook_allow = Some(GrantedTool {
                name: name.to_owned(),
                call: call.to_owned(),
                file_digest: digest.map(str::to_owned),
            });
            "force_ask"
        } else {
            "deny"
        };
        self.hook.respond(id, json!(decision))
    }
    pub(super) fn native_permission(
        &mut self,
        key: PermissionKey,
        request: Permission,
    ) -> Result<()> {
        let name = request.tool_call.name.as_deref();
        if self.config.sandbox() != crate::config::Sandbox::ReadOnly
            && matches!(name, Some("read_file" | "write_file" | "edit_file"))
        {
            return self.native_file_permission(key, request);
        }
        if name == Some("read_file") {
            return self.hold_read(key, request);
        }
        let option = request.options.iter().filter(|o| o.kind == "allow_once");
        let mut option = option.map(|o| o.option_id.as_str());
        let once = option.next().filter(|_| option.next().is_none());
        let name = request
            .tool_call
            .name
            .as_deref()
            .and_then(|name| name.strip_prefix("mcp_hive_"));
        let mut arguments = request.tool_call.raw_input.as_object().cloned();
        if let Some(args) = arguments.as_mut()
            && args
                .remove("toolSummary")
                .is_some_and(|summary| !summary.is_string())
        {
            arguments = None;
        }
        let hook = self.hook_allow.take();
        let allowed = name.filter(|name| {
            hook.as_ref().is_some_and(|h| {
                h.name == *name
                    && h.call == request.tool_call.id
                    && (*name != crate::process::acp::terminal::TOOL
                        || (h.file_digest.is_some()
                            && h.file_digest
                                == crate::process::acp::terminal::digest(
                                    &request.tool_call.raw_input,
                                )))
            }) && request.tool_call.kind.as_deref() == Some("other")
                && self.config.advertised(name)
                && self.bridge_ready
                && !self.sealed
                && self.permission.is_none()
                && !self.terminal_running()
                && self.active_call.is_none()
                && self
                    .turn
                    .as_ref()
                    .is_some_and(|t| t.interrupt.is_none() && t.session == key.session)
        });
        if let (Some(name), Some(option), Some(arguments)) = (allowed, once, arguments) {
            self.native.answer(&key, Some(option))?;
            self.permission = Some((
                GrantedTool {
                    file_digest: None,
                    name: name.into(),
                    call: request.tool_call.id,
                },
                arguments,
            ));
        } else {
            self.native.answer(&key, None)?;
        }
        Ok(())
    }
    fn native_file_permission(&mut self, key: PermissionKey, request: Permission) -> Result<()> {
        let file = &request.tool_call;
        let hook = self.hook_allow.take();
        let permitted = file.name.as_deref().zip(hook.as_ref()).is_some_and(|(name, grant)| {
            let kind = if name == "read_file" { "read" } else { "edit" };
            grant.name == name && grant.call == file.id && grant.file_digest.is_some()
                && file.kind.as_deref() == Some(kind)
                && grant.file_digest == crate::process::acp::bridge_helper::file_digest(name, &file.raw_input)
                && !self.sealed && self.permission.is_none() && self.active_call.is_none()
                && self.turn.as_ref().is_some_and(|t| t.session == key.session && t.interrupt.is_none())
                && self.config.native_action(name, &json!({
                    "read_path":file.raw_input.get("Path"),
                    "artifact":file.raw_input.get("ArtifactMetadata").is_some_and(|v|!v.is_null())
                }))
        });
        let mut choices = request.options.iter().filter(|o| o.kind == "allow_once");
        let once = choices
            .next()
            .filter(|_| permitted && choices.next().is_none());
        self.native.answer(&key, once.map(|o| o.option_id.as_str()))
    }
    pub(super) fn service_bridge(&mut self) -> Result<()> {
        let Some(frame) = self.bridge.next()? else {
            return Ok(());
        };
        let method = frame
            .get("method")
            .and_then(Value::as_str)
            .ok_or_else(invalid)?;
        let Some(id) = frame.get("id").cloned() else {
            if method == "notifications/initialized"
                && self.bridge_initialized
                && !self.bridge_ready
            {
                self.bridge_ready = true;
            }
            return Ok(());
        };
        match method {
            "initialize" if !self.bridge_initialized => {
                let version = frame
                    .pointer("/params/protocolVersion")
                    .and_then(Value::as_str)
                    .ok_or_else(invalid)?;
                let supported = match version {
                    "2024-11-05" | "2025-03-26" | "2025-06-18" | "2025-11-25" => version,
                    _ => "2025-11-25",
                };
                self.bridge.respond(id,json!({"protocolVersion":supported,"capabilities":{"tools":{}},"serverInfo":{"name":"hive","version":env!("CARGO_PKG_VERSION")}}))?;
                self.bridge_initialized = true;
            }
            "ping" if self.bridge_initialized => self.bridge.respond(id, json!({}))?,
            "tools/list" if self.bridge_ready => self
                .bridge
                .respond(id, json!({"tools":self.config.definitions()?}))?,
            "tools/call" if self.bridge_ready && !self.sealed => {
                let name = frame
                    .pointer("/params/name")
                    .and_then(Value::as_str)
                    .ok_or_else(invalid)?;
                let args = frame.pointer("/params/arguments");
                let ready = self
                    .turn
                    .as_ref()
                    .filter(|t| t.acknowledged && t.interrupt.is_none());
                let Some((turn, (grant, _))) =
                    ready
                        .zip(self.permission.as_ref())
                        .filter(|(_, (grant, permitted_args))| {
                            grant.name == name
                                && self.config.advertised(name)
                                && !self.terminal_running()
                                && self.active_call.is_none()
                                && args.and_then(Value::as_object) == Some(permitted_args)
                        })
                else {
                    return self.bridge.refuse(id, -32602);
                };
                if name == crate::process::acp::terminal::TOOL {
                    let args = args.ok_or_else(invalid)?;
                    self.permission = None;
                    return self.start_terminal(id, args);
                }
                self.calls = self.calls.checked_add(1).ok_or_else(invalid)?;
                self.frames.push_back(json!({"id":self.calls,"method":"item/tool/call","params":{
                    "threadId":turn.session,"turnId":turn.id,"callId":grant.call,"tool":name,"arguments":args}}));
                self.active_call = Some(ToolRequest {
                    id: self.calls,
                    mcp_id: id,
                    call: grant.call.clone(),
                    name: grant.name.clone(),
                });
                self.permission = None;
            }
            _ => self.bridge.refuse(id, -32601)?,
        }
        Ok(())
    }
    pub(super) fn tool_result(&mut self, r: ToolResponse) -> Result<()> {
        if self.revoked_tool.is_some() && r.id().as_u64() == self.revoked_tool {
            self.revoked_tool = None;
            return Ok(());
        }
        if self.revoked_read.is_some() && r.id().as_u64() == self.revoked_read {
            self.revoked_read = None;
            return Ok(());
        }
        if self
            .held_read
            .as_ref()
            .is_some_and(|h| r.id().as_u64() == Some(h.route))
        {
            return self.read_answer(r);
        }
        let active = self.active_call.take().ok_or_else(invalid)?;
        if r.id().as_u64() != Some(active.id) {
            return Err(invalid());
        }
        match r {
            ToolResponse::Success { result, .. } => {
                let turn = self.turn.as_ref().ok_or_else(invalid)?;
                let item = json!({"type":"dynamicToolCall","id":active.call,"tool":active.name,
                                  "success":result.success,"contentItems":result.content_items});
                let event = json!({"method":"item/completed","params":{"threadId":turn.session,"turnId":turn.id,"item":item}});
                let content: Vec<_> = result
                    .content_items
                    .into_iter()
                    .map(|c| json!({"type":"text","text":c.text}))
                    .collect();
                self.bridge.respond(
                    active.mcp_id,
                    json!({"content":content,"isError":!result.success}),
                )?;
                self.frames.push_back(event);
                Ok(())
            }
            ToolResponse::Failure { .. } => self.bridge.refuse(active.mcp_id, -32603),
        }
    }
}
