//! An execution-scoped Unix socket bound to one direct native child and one daemon-issued grant.
use super::invalid;
use crate::{
    decode::StrictJson,
    error::{Error, Result},
    process::acp::bridge_helper as helper,
};
use serde_json::{Value, json};
use std::os::{
    fd::{AsFd, BorrowedFd},
    unix::fs::PermissionsExt,
};
use std::{
    io::{ErrorKind, Read, Write},
    os::unix::net::{UnixListener, UnixStream},
    path::PathBuf,
    time::{Duration, Instant},
};
use uuid::Uuid;

pub(in crate::runtime::provider) struct Bridge {
    workspace: PathBuf,
    directory: crate::launch::Scratch,
    short_socket: Option<tempfile::TempDir>,
    socket: PathBuf,
    listener: UnixListener,
    binary: PathBuf,
    provider: u32,
    grant: Uuid,
    channel: Option<Channel>,
    admitted: bool,
    one_shot: bool,
    closing: bool,
}
struct Channel {
    socket: UnixStream,
    input: Vec<u8>,
    scan: usize,
    output: Vec<u8>,
    offset: usize,
    deadline: Option<Instant>,
}
impl Channel {
    fn flush_output(&mut self) -> Result<bool> {
        if self.offset < self.output.len() {
            match self.socket.write(&self.output[self.offset..]) {
                Ok(0) => return Err(invalid()),
                Ok(n) => self.offset += n,
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {
                    return Ok(false);
                }
                Err(e) => return Err(Error::state_io_from(e)),
            }
            if self.offset < self.output.len() {
                return Ok(false);
            }
            self.output.clear();
            self.offset = 0;
            self.deadline = None;
        }
        Ok(true)
    }
}
impl Bridge {
    pub fn new(binary: PathBuf, root: &std::path::Path) -> Result<Self> {
        // Project discovery and approval snapshots always stay below the private
        // launcher root, which is outside shared temporary directories.
        let mut builder = tempfile::Builder::new();
        builder
            .permissions(std::fs::Permissions::from_mode(0o700))
            .prefix("hive-acp-");
        let directory = crate::launch::Scratch::new(root)?;
        let workspace = directory.path().join("work");
        crate::state::directory(&workspace)?;
        let preferred = directory.path().join("mcp");
        // 103 pathname bytes fit sockaddr_un on both supported systems.
        // Long home paths need a short socket only. Its peer must prove its PID.
        let short_socket = if preferred.as_os_str().as_encoded_bytes().len() > 103 {
            #[cfg(target_os = "macos")]
            let temp = "/private/tmp";
            #[cfg(not(target_os = "macos"))]
            let temp = "/tmp";
            Some(builder.tempdir_in(temp).map_err(Error::state_io_from)?)
        } else {
            None
        };
        let socket = short_socket
            .as_ref()
            .map_or(preferred, |d| d.path().join("mcp"));
        let listener = UnixListener::bind(&socket).map_err(Error::state_io_from)?;
        listener
            .set_nonblocking(true)
            .map_err(Error::state_io_from)?;
        Ok(Self {
            workspace,
            directory,
            short_socket,
            socket,
            listener,
            binary,
            provider: 0,
            grant: Uuid::new_v4(),
            channel: None,
            admitted: false,
            one_shot: false,
            closing: false,
        })
    }
    pub fn bind(&mut self, pid: u32) {
        self.provider = pid;
    }
    pub fn configure_hook(&mut self, cmd: &mut std::process::Command) {
        self.one_shot = true;
        cmd.env(helper::DAEMON_PID, std::process::id().to_string())
            .env(helper::HOOK_SOCKET, &self.socket)
            .env(helper::HOOK_GRANT, self.grant.to_string())
            .env(helper::HOOK_BINARY, &self.binary);
    }
    pub fn close(&mut self) {
        self.closing = true;
    }
    pub fn socket_directory(&self) -> &std::path::Path {
        self.short_socket
            .as_ref()
            .map_or(self.directory.path(), |s| s.path())
    }
    pub fn private_workspace(&self) -> &std::path::Path {
        &self.workspace
    }
    pub fn buffered(&self) -> bool {
        self.channel
            .as_ref()
            .is_some_and(|c| c.input[c.scan..].contains(&b'\n'))
    }
    pub fn writing(&self) -> bool {
        self.channel.as_ref().is_some_and(|c| !c.output.is_empty())
    }
    pub fn wait_limit(&self, budget: Duration) -> Duration {
        self.channel
            .as_ref()
            .and_then(|c| c.deadline)
            .map_or(budget, |d| {
                budget.min(d.saturating_duration_since(Instant::now()))
            })
    }
    pub fn fds(&self) -> Vec<BorrowedFd<'_>> {
        match &self.channel {
            Some(c) => vec![c.socket.as_fd()],
            None => vec![self.listener.as_fd()],
        }
    }
    pub fn entry(&self) -> Value {
        json!({"name":"hive","command":self.binary,"args":[helper::ARG],"_meta":{"antigravity":{"forceAllToolsEager":true}},
        "env":[{"name":helper::DAEMON_PID,"value":std::process::id().to_string()},{"name":helper::SOCKET,"value":self.socket},{"name":helper::GRANT,"value":self.grant.to_string()}]})
    }
    fn accept_peer(&mut self) -> Result<()> {
        let (socket, _) = match self.listener.accept() {
            Ok(peer) => peer,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {
                return Ok(());
            }
            Err(e) => return Err(Error::state_io_from(e)),
        };
        if crate::os::acp_peer(&socket, &self.binary, self.provider).is_err() {
            return Ok(());
        }
        socket.set_nonblocking(true).map_err(Error::state_io_from)?;
        self.channel = Some(Channel {
            socket,
            input: Vec::new(),
            scan: 0,
            output: Vec::new(),
            offset: 0,
            deadline: Some(Instant::now() + Duration::from_secs(10)),
        });
        Ok(())
    }
    pub fn next(&mut self) -> Result<Option<Value>> {
        if self.channel.is_none() {
            self.accept_peer()?;
        }
        let Some(channel) = self.channel.as_mut() else {
            return Ok(None);
        };
        if channel.deadline.is_some_and(|d| Instant::now() >= d) {
            return Err(invalid());
        }
        if !channel.flush_output()? {
            return Ok(None);
        }
        if !channel.input[channel.scan..].contains(&b'\n') {
            channel.scan = channel.input.len();
            let mut chunk = [0; 8192];
            match channel.socket.read(&mut chunk) {
                Ok(0) => {
                    if !channel.input.is_empty() {
                        return Err(invalid());
                    }
                    if self.admitted && !self.one_shot && !self.closing {
                        return Err(invalid());
                    }
                    self.admitted = false;
                    self.channel = None;
                    return Ok(None);
                }
                Ok(n) => {
                    channel
                        .deadline
                        .get_or_insert_with(|| Instant::now() + Duration::from_secs(10));
                    channel.input.extend_from_slice(&chunk[..n]);
                }
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {
                    return Ok(None);
                }
                Err(e) => return Err(Error::state_io_from(e)),
            }
        }
        let max = if self.admitted { helper::MAX_LINE } else { 100 };
        let Some(end) = channel.input[channel.scan..]
            .iter()
            .position(|b| *b == b'\n')
            .map(|n| channel.scan + n)
        else {
            return if channel.input.len() >= max {
                Err(invalid())
            } else {
                Ok(None)
            };
        };
        if end >= max {
            return Err(invalid());
        }
        channel.scan = 0;
        let bytes: Vec<_> = channel.input.drain(..=end).collect();
        channel.deadline =
            (!channel.input.is_empty()).then(|| Instant::now() + Duration::from_secs(10));
        if !self.admitted {
            let text = std::str::from_utf8(&bytes[..end]).map_err(|_| invalid())?;
            if text != self.grant.to_string() {
                self.channel = None;
                return Ok(None);
            }
            self.admitted = true;
            channel.deadline = None;
            return Ok(None);
        }
        Self::decode(&bytes).map(Some)
    }
    fn decode(bytes: &[u8]) -> Result<Value> {
        let StrictJson(value) = serde_json::from_slice(bytes).map_err(|_| invalid())?;
        if value.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
            || !value.get("method").is_some_and(Value::is_string)
            || value.get("result").is_some()
            || value.get("error").is_some()
        {
            return Err(invalid());
        }
        if value.get("id").is_some_and(|v| {
            !(v.is_i64() || v.as_str().is_some_and(|s| !s.is_empty() && s.len() <= 1024))
        }) {
            return Err(invalid());
        }
        Ok(value)
    }
    pub fn respond(&mut self, id: Value, result: Value) -> Result<()> {
        self.enqueue(json!({"jsonrpc":"2.0","id":id,"result":result}))
    }
    pub fn refuse(&mut self, id: Value, code: i64) -> Result<()> {
        self.enqueue(json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":"Unsupported or inactive Hive tool request."}}))
    }
    fn enqueue(&mut self, value: Value) -> Result<()> {
        let channel = self
            .channel
            .as_mut()
            .filter(|_| self.admitted)
            .ok_or_else(invalid)?;
        if !channel.output.is_empty() {
            return Err(invalid());
        }
        let mut out = serde_json::to_vec(&value).map_err(|_| invalid())?;
        out.push(b'\n');
        if out.len() > helper::MAX_LINE {
            return Err(invalid());
        }
        channel.output = out;
        channel.offset = 0;
        channel.deadline = Some(Instant::now() + Duration::from_secs(10));
        Ok(())
    }
}
