//! A single hosted ACP conversation. The outer shard retains the process and its lease.
mod bridge;
mod hosted;
mod human;
mod launch;
mod policy;
mod prompt;
mod terminal;
mod workspace;

use crate::{
    config::{Method as AuthMethod, Provider},
    error::{Error, Result},
    process::acp::{
        Event, Method, Ticket, Transport,
        session::{Account, Options},
    },
    runtime::provider::protocol::outgoing,
};
use bridge::Bridge;
pub(super) use launch::PreparedLaunch;
pub(crate) use policy::Config;
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    os::fd::BorrowedFd,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

const CONTROL_TIMEOUT: Duration = Duration::from_secs(30);
fn invalid() -> Error {
    super::error::protocol()
}
struct Turn {
    session: String,
    id: String,
    request: u64,
    native: Ticket,
    acknowledged: bool,
    interrupt: Option<u64>,
    text: String,
}
struct GrantedTool {
    file_digest: Option<String>,
    name: String,
    call: String,
}
struct ToolRequest {
    id: u64,
    mcp_id: Value,
    call: String,
    name: String,
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "The two independent helper handshakes, native evidence and teardown each track distinct protocol facts."
)]
pub(crate) struct Codec {
    native_workspace: PathBuf,
    terminal: Option<terminal::Terminal>,
    config: Arc<Config>,
    native: Transport,
    bridge: Bridge,
    hook: Bridge,
    hook_allow: Option<GrantedTool>,
    denied_probe: bool,
    prepared_read: Option<human::Prepared>,
    held_read: Option<human::Held>,
    read_count: u32,
    revoked_read: Option<u64>,
    in_flight_answer: Option<(u64, String, String)>,
    catalog: Option<Value>,
    session: Option<String>,
    turn: Option<Turn>,
    active_call: Option<ToolRequest>,
    revoked_tool: Option<u64>,
    permission: Option<(GrantedTool, serde_json::Map<String, Value>)>,
    bridge_initialized: bool,
    bridge_ready: bool,
    calls: u64,
    frames: VecDeque<Value>,
    unresolved_open: bool,
    sealed: bool,
}
impl Codec {
    pub(in crate::runtime::provider) fn new(
        prepared: PreparedLaunch,
        native: Transport,
        provider: u32,
    ) -> Self {
        let PreparedLaunch {
            config,
            mut bridge,
            mut hook,
            native_workspace,
            terminal,
        } = prepared;
        hook.bind(provider);
        bridge.bind(provider);
        Self {
            native_workspace,
            terminal,
            hook,
            hook_allow: None,
            denied_probe: false,
            prepared_read: None,
            held_read: None,
            read_count: 0,
            revoked_read: None,
            in_flight_answer: None,
            config,
            native,
            bridge,
            catalog: None,
            session: None,
            turn: None,
            active_call: None,
            revoked_tool: None,
            permission: None,
            bridge_initialized: false,
            bridge_ready: false,
            calls: 0,
            frames: VecDeque::new(),
            unresolved_open: false,
            sealed: false,
        }
    }
    pub(crate) fn authenticate(&mut self, method: AuthMethod, _home: &Path) -> Result<()> {
        if method != AuthMethod::Subscription || self.authenticated() {
            return Err(Provider::acp_unverified());
        }
        let deadline = Instant::now() + CONTROL_TIMEOUT;
        self.native.initialize(deadline)?;
        if !self.native.hello().is_some_and(|h| {
            h.session_instructions() && h.agent_capabilities.session_capabilities.close.is_some()
        }) {
            return Err(Provider::acp_unverified());
        }
        let catalog = match self
            .native
            .account_after_initialize(self.bridge.private_workspace(), deadline)?
        {
            Account::Subscription { catalog } => catalog,
            Account::Missing => {
                return Err(Error::authentication_required(
                    "Provider account does not match the selected authentication method.",
                ));
            }
        };
        self.catalog = Some(catalog);
        Ok(())
    }
    pub(crate) fn denied_probe(&self) -> bool {
        self.config.canary && self.denied_probe
    }
    pub(crate) fn authenticated(&self) -> bool {
        self.catalog.is_some()
    }
    pub(crate) fn buffered(&self) -> bool {
        !self.frames.is_empty()
            || self.native.buffered()
            || self.bridge.buffered()
            || self.hook.buffered()
    }
    pub(crate) fn wait(&self, wake: Option<BorrowedFd<'_>>, duration: Duration) -> Result<()> {
        if self.buffered() {
            return Ok(());
        }
        let mut fds = self.native.read_fds();
        fds.extend(self.bridge.fds());
        fds.extend(self.hook.fds());
        if let Some(job) = self.terminal.as_ref().and_then(|t| t.job.as_ref()) {
            fds.push(job.fd());
        }
        fds.extend(wake);
        let duration =
            if self.native.has_pending_write() || self.bridge.writing() || self.hook.writing() {
                duration.min(Duration::from_millis(10))
            } else {
                duration
            };
        crate::os::poll_many(&fds, self.hook.wait_limit(self.bridge.wait_limit(duration)))
            .map_err(Error::state_io_from)
    }
    pub(crate) fn close_input(&mut self) {
        self.sealed = true;
        self.native.close_input();
    }
    pub(crate) fn quiescent(&self) -> bool {
        self.turn.is_none()
            && self.session.is_none()
            && !self.unresolved_open
            && self.active_call.is_none()
            && !self.terminal_running()
            && self.held_read.is_none()
            && self.permission.is_none()
            && !self.native.has_pending_write()
    }
    fn call(&mut self, method: Method, params: Value, deadline: Instant) -> Result<Value> {
        let ticket = self.native.begin(method, params, deadline)?;
        while Instant::now() < deadline {
            // Session creation may wait for MCP initialization before producing its own reply.
            self.service_hook()?;
            self.service_bridge()?;
            match self.native.step()? {
                Some(Event::Reply(t, outcome)) if t == ticket => {
                    return outcome
                        .map_err(|_| Error::provider_failed("Provider status command failed."));
                }
                Some(Event::Update {
                    update:
                        crate::process::acp::wire::Update::Other
                        | crate::process::acp::wire::Update::Usage,
                    ..
                }) => {}
                None => self.wait(None, deadline.saturating_duration_since(Instant::now()))?,
                _ => return Err(invalid()),
            }
        }
        Err(Error::provider_timeout(
            "Provider did not acknowledge the request in time.",
        ))
    }
    fn terminal_instructions(&self) -> &'static str {
        if self.terminal.is_some() {
            "\nUse mcp_hive_terminal to run foreground commands in the project and inspect the exit code, stdout and stderr."
        } else {
            ""
        }
    }
    fn open(
        &mut self,
        id: u64,
        resume: Option<String>,
        base: Option<outgoing::ThreadBase>,
        deadline: Instant,
    ) -> Result<()> {
        let base = base.ok_or_else(invalid)?;
        if self.session.is_some()
            || self.turn.is_some()
            || !self.authenticated()
            || self.sealed
            || !base.config.mcp_servers.is_empty()
            || base.model != self.config.model
            || base.config.model_reasoning_effort != self.config.effort
            || base.cwd != self.config.cwd
            || base.developer_instructions != self.config.instructions
        {
            return Err(invalid());
        }
        // agy discovers and runs project hooks from its ACP cwd even with default
        // customizations disabled. Give it the logical path as data for Hive requests.
        let logical_workspace = base.cwd.to_str().ok_or_else(invalid)?;
        let project_tools = if self.config.sandbox() == crate::config::Sandbox::ReadOnly {
            ""
        } else {
            "\nUse read_file, write_file and edit_file with absolute project paths."
        };
        let shell = self.terminal_instructions();
        let instructions = format!(
            "{}{project_tools}{shell}\n\nUse this Hive workspace for project paths, attachments and child agents. Its absolute path is {}.",
            base.developer_instructions,
            Value::from(logical_workspace)
        );
        let mut params = json!({"cwd":self.native_workspace,"mcpServers":[self.bridge.entry()],
            "_meta":{"antigravity":{"systemPrompt":{"append":instructions}}}});
        let owner = self.config.execution;
        let method = if let Some(session) = &resume {
            params["sessionId"] = json!(session);
            Method::Resume {
                owner,
                session: session.clone(),
            }
        } else {
            Method::New { owner }
        };
        self.unresolved_open = true;
        let opened = self.call(method, params, deadline)?;
        let session = match resume {
            Some(id) => id,
            None => opened
                .get("sessionId")
                .and_then(Value::as_str)
                .ok_or_else(invalid)?
                .to_owned(),
        };
        self.session = Some(session.clone());
        self.unresolved_open = false;
        if !crate::process::acp::session::admitted_subscription(&opened) {
            return Err(Provider::acp_unverified());
        }
        let mut options = Options::decode(&opened)?;
        let chosen = [
            ("model", self.config.model.clone()),
            ("thought_level", self.config.effort.clone()),
            ("mode", "default".to_owned()),
        ];
        for (key, value) in &chosen {
            if !options.permits(key, value) {
                return Err(Provider::acp_unverified());
            }
            if !options.selected(key, value) {
                let result = self.call(
                    Method::SetOption {
                        session: session.clone(),
                    },
                    json!({"sessionId":session,"configId":key,"value":value}),
                    deadline,
                )?;
                options = Options::decode(&result)?;
            }
        }
        if !chosen.iter().all(|(k, v)| options.selected(k, v)) {
            return Err(Provider::acp_unverified());
        }
        self.reply(id,json!({"thread":{"id":session},"model":self.config.model,"reasoningEffort":self.config.effort}));
        Ok(())
    }
    fn close_by(&mut self, thread: &str, deadline: Instant) -> Result<bool> {
        if self.session.as_deref() != Some(thread)
            || self.turn.is_some()
            || self.active_call.is_some()
            || self.terminal_running()
            || self.permission.is_some()
        {
            return Ok(false);
        }
        self.sealed = true;
        self.bridge.close();
        self.call(
            Method::Close {
                session: thread.into(),
            },
            json!({"sessionId":thread}),
            deadline,
        )?;
        self.session = None;
        Ok(true)
    }
    pub(crate) fn close_session(&mut self, thread: &str) -> Result<bool> {
        if self.sealed && self.session.is_none() {
            return Ok(true);
        }
        self.close_by(thread, Instant::now() + Duration::from_secs(10))
    }
    fn reply(&mut self, id: u64, value: Value) {
        self.frames.push_back(json!({"id":id,"result":value}));
    }
    pub(crate) fn send(
        &mut self,
        frame: outgoing::OutgoingFrame,
        outer: Option<Instant>,
    ) -> Result<()> {
        use outgoing::{OutgoingFrame, OutgoingRequest as R};
        let deadline = Instant::now() + CONTROL_TIMEOUT;
        let deadline = outer.map_or(deadline, |d| d.min(deadline));
        let (id, request) = match frame {
            OutgoingFrame::Response(r) => return self.tool_result(r),
            OutgoingFrame::Initialized { .. } => return Ok(()),
            OutgoingFrame::Request { id, request } => (id, request),
        };
        match request {
            R::ModelList(p) if p.cursor.as_ref().is_none_or(Value::is_null) => {
                self.reply(id, self.catalog.clone().ok_or_else(invalid)?);
            }
            R::ThreadStart(p) => return self.open(id, None, p.base, deadline),
            R::ThreadResume(p) => return self.open(id, Some(p.thread_id), p.base, deadline),
            R::TurnStart(p) => return self.start_prompt(id, p),
            R::TurnInterrupt(p) => return self.interrupt(id, &p.thread_id, &p.turn_id),
            R::ThreadUnsubscribe(p) => {
                if !self.close_by(&p.thread_id, deadline)? {
                    return Err(invalid());
                }
                self.reply(id, json!({"status":"unsubscribed"}));
            }
            _ => self.frames.push_back(
                json!({"id":id,"error":{"code":-32601,"message":"Unsupported ACP operation."}}),
            ),
        }
        Ok(())
    }
    pub(crate) fn next(&mut self) -> Result<Option<Value>> {
        if let Some(f) = self.frames.pop_front() {
            return Ok(Some(f));
        }
        self.service_terminal()?;
        self.service_hook()?;
        self.service_bridge()?;
        let event = self.native.step()?;
        if self
            .turn
            .as_ref()
            .is_some_and(|t| !t.acknowledged && self.native.request_written(t.native))
        {
            self.acknowledge()?;
        }
        if self.native.take_answer_written() {
            let (route, session, turn) = self.in_flight_answer.take().ok_or_else(invalid)?;
            self.frames.push_back(json!({"method":"hive/antigravity/permissionSent","params":{"threadId":session,"turnId":turn,"route":route}}));
        }
        if let Some(event) = event {
            self.handle_event(event)?;
        }
        Ok(self.frames.pop_front())
    }
}
