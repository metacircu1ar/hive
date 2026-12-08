//! Provider-local command execution. The model supplies one shell body; Hive
//! chooses the working directory, executable, filesystem grants and environment.
use super::{Codec, Config, Error, Result, invalid};
use crate::{
    config::Sandbox,
    process::acp::terminal::{CommandSpec, Job, TOOL},
};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

pub(super) struct Terminal {
    pub job: Option<Job>,
    root: PathBuf,
    helper: PathBuf,
}
impl Terminal {
    pub fn new(root: &Path, helper: PathBuf) -> Self {
        Self {
            root: root.into(),
            helper,
            job: None,
        }
    }
    fn command(&self, config: &Config, input: &Value) -> Result<CommandSpec> {
        if input.as_object().is_none_or(|o| o.len() != 1) {
            return Err(invalid());
        }
        let body = crate::process::acp::terminal::body(input).ok_or_else(invalid)?;
        let mode = config.sandbox();
        let shell = if mode == Sandbox::ReadOnly {
            super::super::claude::read_only_git::parse(body)
                .ok_or_else(invalid)?
                .render()
        } else {
            body.to_owned()
        };
        Ok(CommandSpec {
            sandbox: mode,
            runner: config.shell_sandbox.clone(),
            state: config.state_root.clone(),
            root: self.root.clone(),
            cwd: config.cwd.clone(),
            body: shell,
        })
    }
}

pub(super) fn definition() -> Value {
    json!({"name":TOOL,"description":"Execute a foreground Bash command in this agent's Hive workspace and return its exit code, stdout and stderr. The command times out after five minutes. In read-only mode use a single read-only Git command.",
        "inputSchema":{"type":"object","properties":{"command":{"type":"string"}},"required":["command"],"additionalProperties":false}})
}
impl Codec {
    pub(super) fn start_terminal(&mut self, id: Value, args: &Value) -> Result<()> {
        let terminal = self.terminal.as_mut().ok_or_else(invalid)?;
        let spec = terminal.command(&self.config, args);
        match spec.and_then(|s| {
            Job::start(&terminal.helper, &s, id.clone()).map_err(Error::state_io_from)
        }) {
            Ok(job) => terminal.job = Some(job),
            Err(e) => {
                crate::observability::observation_failed("acp_terminal_admission", &e);
                self.bridge.respond(id, json!({"isError":true,"content":[{"type":"text","text":"Terminal command refused or its sandbox is unavailable."}]}))?;
            }
        }
        Ok(())
    }
    pub(super) fn service_terminal(&mut self) -> Result<()> {
        let Some(terminal) = &mut self.terminal else {
            return Ok(());
        };
        let Some(job) = &mut terminal.job else {
            return Ok(());
        };
        let result = match job.result() {
            Ok(None) => return Ok(()),
            Ok(Some(result)) => result,
            Err(e) => {
                crate::observability::observation_failed("acp_terminal_result", &e);
                json!({"error":"terminal_failed"})
            }
        };
        let job = terminal.job.take().ok_or_else(invalid)?;
        self.bridge.respond(job.id.clone(),json!({"isError":result["exit_code"]!=0,"content":[{"type":"text","text":result.to_string()}]}))
    }
    pub(super) fn terminal_running(&self) -> bool {
        self.terminal.as_ref().is_some_and(|t| t.job.is_some())
    }
    pub(super) fn cancel_terminal(&mut self) -> Result<()> {
        if let Some(mut job) = self.terminal.as_mut().and_then(|t| t.job.take()) {
            job.close().map_err(Error::state_io_from)?;
            self.bridge.refuse(job.id.clone(), -32800)?;
        }
        Ok(())
    }
}
