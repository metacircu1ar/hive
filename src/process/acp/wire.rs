//! ACP v1 JSON-RPC envelopes and bounded projections. Unknown data never grants a capability.
use crate::{approvals::NativeRequestId, decode::StrictJson, error::Result};
use serde::Deserialize;
use serde_json::{Value, json};

use super::invalid;

pub(super) const IDENTIFIER_BYTES: usize = 1024;
const MAX_PERMISSION_OPTIONS: usize = 32;

pub(super) fn id_text(text: &str) -> bool {
    !text.is_empty() && text.len() <= IDENTIFIER_BYTES && !text.chars().any(char::is_control)
}

pub(super) enum Frame {
    Reply(NativeRequestId, std::result::Result<Value, i64>),
    Call(NativeRequestId, String, Value),
    Notify(String, Value),
}

pub(super) fn parse(line: &[u8]) -> Result<Frame> {
    let StrictJson(value) = serde_json::from_slice(line).map_err(|_| invalid())?;
    let Value::Object(mut object) = value else {
        return Err(invalid());
    };
    if object.remove("jsonrpc").as_ref().and_then(Value::as_str) != Some("2.0") {
        return Err(invalid());
    }
    let id = object
        .remove("id")
        .map(|id| match id {
            Value::String(text) if id_text(&text) => Ok(NativeRequestId::String(text)),
            Value::Number(number) => number
                .as_i64()
                .map(NativeRequestId::Integer)
                .ok_or_else(invalid),
            _ => Err(invalid()),
        })
        .transpose()?;
    let method = object.remove("method");
    let params = object.remove("params");
    let result = object.remove("result");
    let error = object.remove("error");
    if !object.is_empty() {
        return Err(invalid());
    }
    match (id, method, params, result, error) {
        (Some(id), None, None, Some(value), None) => Ok(Frame::Reply(id, Ok(value))),
        (Some(id), None, None, None, Some(error)) => {
            #[derive(Deserialize)]
            struct RpcError {
                code: i64,
                message: String,
            }
            let error: RpcError = crate::decode::object(&error).map_err(|_| invalid())?;
            drop(error.message);
            Ok(Frame::Reply(id, Err(error.code)))
        }
        (id, Some(Value::String(method)), params, None, None) if id_text(&method) => {
            let params = params.unwrap_or_else(|| json!({}));
            if !params.is_object() && !params.is_array() {
                return Err(invalid());
            }
            Ok(match id {
                Some(id) => Frame::Call(id, method, params),
                None => Frame::Notify(method, params),
            })
        }
        _ => Err(invalid()),
    }
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AgentFeatures {
    #[serde(rename = "_meta", default)]
    extensions: Extensions,
    #[serde(default)]
    pub session_capabilities: SessionCapabilities,
    #[serde(default)]
    pub load_session: bool,
}

#[derive(Default, Deserialize)]
struct Extensions {
    #[serde(default)]
    antigravity: AgExtensions,
}
#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AgExtensions {
    #[serde(default)]
    system_prompt: SystemPrompt,
    #[serde(default)]
    tier: bool,
}
#[derive(Default, Deserialize)]
struct SystemPrompt {
    #[serde(default)]
    append: bool,
}

#[derive(Default, Deserialize)]
pub(crate) struct SessionCapabilities {
    // Capability markers are objects, including the empty object.
    pub resume: Option<serde_json::Map<String, Value>>,
    pub fork: Option<serde_json::Map<String, Value>>,
    pub close: Option<serde_json::Map<String, Value>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Hello {
    protocol_version: u64,
    pub agent_capabilities: AgentFeatures,
}
impl Hello {
    pub fn decode(value: &Value) -> Result<Self> {
        let hello: Self = crate::decode::object(value).map_err(|_| invalid())?;
        if hello.protocol_version != 1 {
            return Err(crate::config::Provider::acp_unverified());
        }
        Ok(hello)
    }
    pub fn session_instructions(&self) -> bool {
        let extensions = &self.agent_capabilities.extensions.antigravity;
        extensions.system_prompt.append && extensions.tier
    }
    pub fn params() -> Value {
        json!({"protocolVersion":1,"clientInfo":{"name":"hive","version":env!("CARGO_PKG_VERSION")},
            "clientCapabilities":{"fs":{"readTextFile":false,"writeTextFile":false},"terminal":false}})
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Permission {
    pub session_id: String,
    pub tool_call: ToolCall,
    pub options: Vec<PermissionOption>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ToolCall {
    #[serde(rename = "toolCallId")]
    pub id: String,
    #[serde(default)]
    pub raw_input: Value,
    pub name: Option<String>,
    pub kind: Option<String>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PermissionOption {
    pub option_id: String,
    pub kind: String,
}
impl Permission {
    pub fn decode(value: &Value) -> Result<Self> {
        let permission: Self = crate::decode::object(value).map_err(|_| invalid())?;
        if !id_text(&permission.session_id)
            || !id_text(&permission.tool_call.id)
            || permission.options.is_empty()
            || permission.options.len() > MAX_PERMISSION_OPTIONS
        {
            return Err(invalid());
        }
        let mut ids = std::collections::HashSet::new();
        for option in &permission.options {
            if !id_text(&option.option_id)
                || !id_text(&option.kind)
                || !ids.insert(&option.option_id)
            {
                return Err(invalid());
            }
        }
        Ok(permission)
    }
}

pub(crate) enum Update {
    AgentText(String),
    Thought,
    Tool,
    Usage,
    Other,
}
pub(super) fn update(value: &Value) -> Result<(&str, Update)> {
    let session = session_id(value)?;
    let data = value
        .get("update")
        .and_then(Value::as_object)
        .ok_or_else(invalid)?;
    let kind = data
        .get("sessionUpdate")
        .and_then(Value::as_str)
        .filter(|s| id_text(s))
        .ok_or_else(invalid)?;
    let update = match kind {
        "agent_message_chunk" | "agent_thought_chunk" => {
            let content = data
                .get("content")
                .and_then(Value::as_object)
                .ok_or_else(invalid)?;
            let ty = content
                .get("type")
                .and_then(Value::as_str)
                .filter(|s| id_text(s))
                .ok_or_else(invalid)?;
            if ty == "text" {
                let text = content
                    .get("text")
                    .and_then(Value::as_str)
                    .ok_or_else(invalid)?;
                if kind == "agent_message_chunk" {
                    Update::AgentText(text.to_owned())
                } else {
                    Update::Thought
                }
            } else {
                Update::Other
            }
        }
        "tool_call" | "tool_call_update" => {
            data.get("toolCallId")
                .and_then(Value::as_str)
                .filter(|s| id_text(s))
                .ok_or_else(invalid)?;
            Update::Tool
        }
        "usage_update" => {
            data.get("used")
                .and_then(Value::as_u64)
                .ok_or_else(invalid)?;
            data.get("size")
                .and_then(Value::as_u64)
                .ok_or_else(invalid)?;
            Update::Usage
        }
        _ => Update::Other,
    };
    Ok((session, update))
}
pub(super) fn session_id(value: &Value) -> Result<&str> {
    value
        .get("sessionId")
        .and_then(Value::as_str)
        .filter(|s| id_text(s))
        .ok_or_else(invalid)
}
