//! A connection-local request table. An unreplied request never transfers to another process.
use super::{invalid, wire};
use crate::{
    approvals::NativeRequestId,
    error::{Error, Result},
};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    time::Instant,
};
use uuid::Uuid;

const MAX_CALLS: usize = 256;
const MAX_SESSIONS: usize = 256;

#[derive(Clone, Copy, Eq, PartialEq, Debug)]
pub(crate) struct Ticket {
    generation: Uuid,
    pub(super) id: i64,
}

#[derive(Clone)]
pub(crate) enum Method {
    Initialize,
    New { owner: Uuid },
    Resume { owner: Uuid, session: String },
    SetOption { session: String },
    Prompt { session: String },
    Close { session: String },
}
impl Method {
    fn name(&self) -> &'static str {
        match self {
            Self::Initialize => "initialize",
            Self::New { .. } => "session/new",
            Self::Resume { .. } => "session/resume",
            Self::SetOption { .. } => "session/set_config_option",
            Self::Prompt { .. } => "session/prompt",
            Self::Close { .. } => "session/close",
        }
    }
    fn session(&self) -> Option<&str> {
        match self {
            Self::Initialize | Self::New { .. } => None,
            Self::Resume { session, .. }
            | Self::SetOption { session }
            | Self::Prompt { session }
            | Self::Close { session } => Some(session),
        }
    }
}
pub(crate) struct PermissionKey {
    generation: Uuid,
    pub session: String,
    pub id: NativeRequestId,
    // In-process identity prevents stale replies if a peer reuses an id.
    nonce: Uuid,
}
struct PendingPermission {
    session: String,
    nonce: Uuid,
    allowed: Vec<String>,
    deadline: Instant,
}
pub(crate) enum Event {
    Reply(Ticket, std::result::Result<Value, i64>),
    Update {
        owner: Uuid,
        session: String,
        update: wire::Update,
    },
    Permission {
        owner: Uuid,
        key: PermissionKey,
        request: wire::Permission,
    },
}

struct Call {
    method: Method,
    deadline: Instant,
}
pub(super) struct Peer {
    generation: Uuid,
    sequence: i64,
    calls: HashMap<i64, Call>,
    owners: HashMap<String, Uuid>,
    closed: VecDeque<String>,
    permissions: HashMap<NativeRequestId, PendingPermission>,
    pub hello: Option<wire::Hello>,
}
impl Peer {
    pub fn new() -> Self {
        Self {
            generation: Uuid::new_v4(),
            sequence: 0,
            calls: HashMap::new(),
            owners: HashMap::new(),
            closed: VecDeque::new(),
            permissions: HashMap::new(),
            hello: None,
        }
    }
    pub fn prepare(
        &self,
        method: &Method,
        params: Value,
        deadline: Instant,
    ) -> Result<(Ticket, Value)> {
        self.check_deadline(Instant::now())?;
        if self.calls.len() >= MAX_CALLS || !params.is_object() || deadline <= Instant::now() {
            return Err(invalid());
        }
        match (&self.hello, method) {
            (None, Method::Initialize) if self.sequence == 0 => {}
            (None, _) | (Some(_), Method::Initialize) => return Err(invalid()),
            (Some(h), Method::Resume { .. })
                if h.agent_capabilities.session_capabilities.resume.is_none() =>
            {
                return Err(crate::config::Provider::acp_unverified());
            }
            (Some(h), Method::Close { .. })
                if h.agent_capabilities.session_capabilities.close.is_none() =>
            {
                return Err(crate::config::Provider::acp_unverified());
            }
            _ => {}
        }
        if matches!(method, Method::New { .. } | Method::Resume { .. })
            && self.owners.len()
                + self
                    .calls
                    .values()
                    .filter(|c| matches!(c.method, Method::New { .. } | Method::Resume { .. }))
                    .count()
                >= MAX_SESSIONS
        {
            return Err(invalid());
        }
        if let Some(session) = method.session() {
            if wire::session_id(&params)? != session {
                return Err(invalid());
            }
            let bound = self.owners.contains_key(session);
            if bound == matches!(method, Method::Resume { .. }) {
                return Err(invalid());
            }
            // One ingress until a supported native steer receipt can fence late input.
            if self
                .calls
                .values()
                .any(|pending| pending.method.session() == Some(session))
            {
                return Err(invalid());
            }
        }
        let id = self.sequence.checked_add(1).ok_or_else(invalid)?;
        let frame = json!({"jsonrpc":"2.0","id":id,"method":method.name(),"params":params});
        Ok((
            Ticket {
                generation: self.generation,
                id,
            },
            frame,
        ))
    }
    pub fn admit(&mut self, ticket: Ticket, method: Method, deadline: Instant) {
        self.sequence = ticket.id;
        self.calls.insert(ticket.id, Call { method, deadline });
    }
    pub fn answered(&mut self, key: &PermissionKey) {
        self.permissions.remove(&key.id);
    }
    pub fn permissions_reply(&self, key: &PermissionKey, selection: Option<&str>) -> Result<Value> {
        let pending = self.permissions.get(&key.id).ok_or_else(invalid)?;
        if key.generation != self.generation
            || pending.session != key.session
            || pending.nonce != key.nonce
            || Instant::now() >= pending.deadline
            || selection.is_some_and(|id| !pending.allowed.iter().any(|option| option == id))
        {
            return Err(invalid());
        }
        let outcome = match selection {
            None => json!({"outcome":"cancelled"}),
            Some(option) => json!({"outcome":"selected","optionId":option}),
        };
        Ok(json!({"jsonrpc":"2.0","id":key.id,"result":{"outcome":outcome}}))
    }
    pub fn ending_prompt(&self, frame: &wire::Frame) -> Option<&str> {
        let wire::Frame::Reply(NativeRequestId::Integer(id), _) = frame else {
            return None;
        };
        match &self.calls.get(id)?.method {
            Method::Prompt { session } => Some(session),
            _ => None,
        }
    }
    pub fn check_deadline(&self, now: Instant) -> Result<()> {
        if self.calls.values().any(|call| now >= call.deadline)
            || self.permissions.values().any(|p| now >= p.deadline)
        {
            return Err(Error::provider_timeout(
                "Provider did not acknowledge the request in time.",
            ));
        }
        Ok(())
    }
    pub fn receive(&mut self, frame: wire::Frame) -> Result<(Option<Event>, Option<Value>)> {
        match frame {
            wire::Frame::Reply(NativeRequestId::Integer(id), result) => {
                let call = self.calls.remove(&id).ok_or_else(invalid)?;
                if Instant::now() >= call.deadline {
                    return Err(Error::provider_timeout(
                        "Provider did not acknowledge the request in time.",
                    ));
                }
                if let Ok(value) = &result {
                    self.accept(&call.method, value)?;
                }
                if let Method::Prompt { session } = call.method {
                    self.permissions
                        .retain(|_, request| request.session != session);
                }
                Ok((
                    Some(Event::Reply(
                        Ticket {
                            generation: self.generation,
                            id,
                        },
                        result,
                    )),
                    None,
                ))
            }
            wire::Frame::Reply(_, _) => Err(invalid()),
            wire::Frame::Notify(method, value) if method == "session/update" => {
                let (session, update) = wire::update(&value)?;
                if matches!(update, wire::Update::Other | wire::Update::Usage)
                    && self.closed.iter().any(|old| old == session)
                {
                    return Ok((None, None));
                }
                let owner = *self.owners.get(session).ok_or_else(invalid)?;
                Ok((
                    Some(Event::Update {
                        owner,
                        session: session.into(),
                        update,
                    }),
                    None,
                ))
            }
            wire::Frame::Notify(_, _) => Ok((None, None)),
            wire::Frame::Call(id, method, value) if method == "session/request_permission" => {
                Ok((Some(self.permission(id, &value)?), None))
            }
            wire::Frame::Call(id, _, _) => {
                if self.permissions.contains_key(&id) {
                    return Err(invalid());
                }
                Ok((
                    None,
                    Some(
                        json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Method not found"}}),
                    ),
                ))
            }
        }
    }
    fn permission(&mut self, id: NativeRequestId, value: &Value) -> Result<Event> {
        let request = wire::Permission::decode(value)?;
        let owner = *self.owners.get(&request.session_id).ok_or_else(invalid)?;
        let deadline = self
            .calls
            .values()
            .find_map(|c| match &c.method {
                Method::Prompt { session } if *session == request.session_id => Some(c.deadline),
                _ => None,
            })
            .ok_or_else(invalid)?;
        if self.permissions.len() >= MAX_CALLS || self.permissions.contains_key(&id) {
            return Err(invalid());
        }
        let nonce = Uuid::new_v4();
        self.permissions.insert(
            id.clone(),
            PendingPermission {
                session: request.session_id.clone(),
                nonce,
                deadline,
                allowed: request
                    .options
                    .iter()
                    .filter(|o| matches!(o.kind.as_str(), "allow_once" | "reject_once"))
                    .map(|o| o.option_id.clone())
                    .collect(),
            },
        );
        let key = PermissionKey {
            generation: self.generation,
            session: request.session_id.clone(),
            id,
            nonce,
        };
        Ok(Event::Permission {
            owner,
            key,
            request,
        })
    }
    fn accept(&mut self, method: &Method, value: &Value) -> Result<()> {
        if !value.is_object() {
            return Err(invalid());
        }
        match method {
            Method::Initialize => self.hello = Some(wire::Hello::decode(value)?),
            Method::New { owner } | Method::Resume { owner, .. } => {
                // Resume can omit sessionId: its request names the session. An explicitly different reply is invalid.
                let session = match method {
                    Method::Resume { session, .. }
                        if !value
                            .as_object()
                            .is_some_and(|o| o.contains_key("sessionId")) =>
                    {
                        session
                    }
                    _ => wire::session_id(value)?,
                };
                if method.session().is_some_and(|expected| expected != session)
                    || self.owners.contains_key(session)
                    || self.closed.iter().any(|old| old == session)
                {
                    return Err(invalid());
                }
                self.owners.insert(session.to_owned(), *owner);
            }
            Method::SetOption { .. } => {
                value
                    .get("configOptions")
                    .and_then(Value::as_array)
                    .ok_or_else(invalid)?;
            }
            Method::Prompt { .. } => {
                if !matches!(
                    value.get("stopReason").and_then(Value::as_str),
                    Some("end_turn" | "max_tokens" | "max_turn_requests" | "refusal" | "cancelled")
                ) {
                    return Err(invalid());
                }
                if let Some(usage) = value.get("usage")
                    && !usage.is_null()
                {
                    let fields = usage.as_object().ok_or_else(invalid)?;
                    for name in [
                        "inputTokens",
                        "outputTokens",
                        "cachedReadTokens",
                        "cachedWriteTokens",
                        "thoughtTokens",
                        "totalTokens",
                    ] {
                        if fields
                            .get(name)
                            .is_some_and(|v| !v.is_null() && v.as_u64().is_none())
                        {
                            return Err(invalid());
                        }
                    }
                }
            }
            Method::Close { session } => {
                self.owners.remove(session);
                if self.closed.len() == MAX_SESSIONS {
                    self.closed.pop_front();
                }
                self.closed.push_back(session.clone());
            }
        }
        Ok(())
    }
    pub fn cancel(&self, session: &str) -> Result<Value> {
        if !self
            .calls
            .values()
            .any(|call| matches!(&call.method, Method::Prompt{session:s} if s == session))
        {
            return Err(invalid());
        }
        Ok(json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":session}}))
    }
}
