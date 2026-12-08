//! One ACP peer per owned process. The same event pump services replies, updates and reverse requests.
//! Completion and rejection require the original ticket. Losing a pipe retires every ticket on it.
pub(crate) mod bridge_helper;
mod connection;
pub(crate) mod session;
pub(crate) mod terminal;
pub(crate) mod wire;

use super::{Cancellation, CleanupReceipt, Operation, OwnedGroup};
use crate::{
    error::{Error, Result},
    launch::LauncherCache,
    os,
};
use connection::Peer;
pub(crate) use connection::{Event, Method, PermissionKey, Ticket};
use serde_json::Value;
use std::{
    collections::VecDeque,
    io::{ErrorKind, Read, Write},
    os::fd::AsFd,
    process::{ChildStderr, ChildStdin, ChildStdout, Command, Stdio},
    time::{Duration, Instant},
};

const INBOUND_BYTES: usize = 4 * 1024 * 1024;
const OUTBOUND_BYTES: usize = crate::limits::JOIN_TRANSPORT_BYTES;
const WRITE_QUEUE_BYTES: usize = 2 * OUTBOUND_BYTES;
const WRITE_QUEUE_ITEMS: usize = 256;
const IO_CHUNK: usize = 8192;
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_millis(10);

fn invalid() -> Error {
    Error::provider_protocol_error("Cannot exchange a valid provider protocol message.")
}
fn retired() -> Error {
    Error::provider_unavailable(
        "Provider connection is unavailable; uncertain input is not retried.",
    )
}
fn limit() -> Error {
    Error::output_limit("Too many pending provider events.")
}

enum WriteKind {
    Request(i64),
    Response {
        id: crate::approvals::NativeRequestId,
        session: Option<String>,
    },
    Notification,
}

/// Refuse during encoding, before an oversized escaped value can allocate past the wire budget.
fn encode(value: &Value, maximum: usize) -> Result<Vec<u8>> {
    struct Line {
        bytes: Vec<u8>,
        remaining: usize,
    }
    impl Write for Line {
        fn write(&mut self, input: &[u8]) -> std::io::Result<usize> {
            if input.len() > self.remaining {
                return Err(ErrorKind::InvalidData.into());
            }
            self.remaining -= input.len();
            self.bytes.extend_from_slice(input);
            Ok(input.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut line = Line {
        bytes: Vec::new(),
        remaining: maximum.saturating_sub(1),
    };
    serde_json::to_writer(&mut line, value).map_err(|_| {
        Error::output_limit("The encoded ACP request exceeds the provider frame limit.")
    })?;
    line.bytes.push(b'\n');
    Ok(line.bytes)
}

struct WriteFrame {
    bytes: Vec<u8>,
    offset: usize,
    deadline: Instant,
    kind: WriteKind,
}

pub(crate) struct Transport {
    group: Option<OwnedGroup>,
    input: Option<ChildStdin>,
    output: ChildStdout,
    diagnostics: ChildStderr,
    buffer: Vec<u8>,
    scan: usize,
    writes: VecDeque<WriteFrame>,
    queued_bytes: usize,
    tracked_answer: Option<crate::approvals::NativeRequestId>,
    answer_written: bool,
    peer: Peer,
    retired: bool,
    cancellation: Cancellation,
    stderr_eof: bool,
}

#[expect(
    clippy::too_many_arguments,
    reason = "Each input identifies a distinct process, ownership or cancellation boundary for this native account probe."
)]
pub(crate) fn observe_account(
    launcher: &LauncherCache,
    mut command: Command,
    operation: &mut Operation,
    cancellation: Cancellation,
    timeout: Duration,
    owner: Option<std::os::fd::BorrowedFd<'_>>,
) -> Result<session::Account> {
    let cwd = command.get_current_dir().ok_or_else(invalid)?.to_owned();
    let mut transport = Transport::start(launcher, &mut command, operation, cancellation, owner)?;
    let account = transport.account(&cwd, Instant::now() + timeout);
    crate::observability::settle(
        account,
        transport.finish_probe(operation),
        "acp_account_probe",
    )
}

impl Transport {
    pub(crate) fn start_probe(
        launcher: &LauncherCache,
        command: &mut Command,
        operation: &mut Operation,
    ) -> Result<Self> {
        Self::start(launcher, command, operation, Cancellation::default(), None)
    }
    pub(crate) fn start(
        launcher: &LauncherCache,
        command: &mut Command,
        operation: &mut Operation,
        cancellation: Cancellation,
        owner: Option<std::os::fd::BorrowedFd<'_>>,
    ) -> Result<Self> {
        command
            .args([
                "acp",
                "--disable-telemetry",
                "--include-default-customizations=false",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let child = super::spawn(launcher, command, operation, true, owner)?;
        Self::from_group(
            OwnedGroup::new(child.child, child.receipt, CleanupReceipt::GroupAbsence),
            cancellation,
        )
    }
    fn from_group(mut group: OwnedGroup, cancellation: Cancellation) -> Result<Self> {
        let input = group.child.stdin.take().ok_or_else(invalid)?;
        let output = group.child.stdout.take().ok_or_else(invalid)?;
        let diagnostics = group.child.stderr.take().ok_or_else(invalid)?;
        Self::pipes(Some(group), input, output, diagnostics, cancellation)
    }
    // The outer Rpc owns the runtime process group and the durable execution receipt.
    // Its descriptors remain valid throughout the shard; only this codec consumes ACP bytes.
    pub(crate) fn hosted(
        input: &ChildStdin,
        output: &ChildStdout,
        diagnostics: &ChildStderr,
    ) -> Result<Self> {
        let duplicate =
            |fd: std::os::fd::BorrowedFd<'_>| fd.try_clone_to_owned().map_err(Error::state_io_from);
        Self::pipes(
            None,
            duplicate(input.as_fd())?.into(),
            duplicate(output.as_fd())?.into(),
            duplicate(diagnostics.as_fd())?.into(),
            Cancellation::default(),
        )
    }
    fn pipes(
        group: Option<OwnedGroup>,
        input: ChildStdin,
        output: ChildStdout,
        diagnostics: ChildStderr,
        cancellation: Cancellation,
    ) -> Result<Self> {
        for pipe in [input.as_fd(), output.as_fd(), diagnostics.as_fd()] {
            os::nonblocking(pipe).map_err(|error| {
                Error::pipe_setup_failed("Cannot configure provider pipes.").with_source(error)
            })?;
        }
        Ok(Self {
            group,
            input: Some(input),
            output,
            diagnostics,
            buffer: Vec::new(),
            scan: 0,
            writes: VecDeque::new(),
            queued_bytes: 0,
            tracked_answer: None,
            answer_written: false,
            peer: Peer::new(),
            retired: false,
            cancellation,
            stderr_eof: false,
        })
    }
    fn ready(&self) -> Result<()> {
        if self.retired {
            return Err(retired());
        }
        if self.cancellation.count() != 0 {
            return Err(Error::cancelled("Auth operation was cancelled."));
        }
        self.peer.check_deadline(Instant::now())
    }
    fn enqueue(&mut self, frame: Value, deadline: Instant, kind: WriteKind) -> Result<()> {
        if self.writes.len() >= WRITE_QUEUE_ITEMS {
            return Err(limit());
        }
        let bytes = encode(&frame, OUTBOUND_BYTES)?;
        if self.queued_bytes.saturating_add(bytes.len()) > WRITE_QUEUE_BYTES {
            return Err(limit());
        }
        self.queued_bytes += bytes.len();
        self.writes.push_back(WriteFrame {
            bytes,
            offset: 0,
            deadline: deadline.min(Instant::now() + WRITE_TIMEOUT),
            kind,
        });
        Ok(())
    }
    pub(crate) fn begin(
        &mut self,
        method: Method,
        params: Value,
        deadline: Instant,
    ) -> Result<Ticket> {
        self.ready()?;
        let (ticket, value) = self
            .peer
            .prepare(&method, params, deadline)
            .map_err(Error::before_submission)?;
        self.enqueue(value, deadline, WriteKind::Request(ticket.id))
            .map_err(Error::before_submission)?;
        self.peer.admit(ticket, method, deadline);
        Ok(ticket)
    }
    pub(crate) fn cancel(&mut self, session: &str) -> Result<()> {
        self.ready()?;
        let frame = self.peer.cancel(session)?;
        self.enqueue(
            frame,
            Instant::now() + WRITE_TIMEOUT,
            WriteKind::Notification,
        )
        .map_err(Error::before_submission)
    }
    pub(crate) fn answer(&mut self, key: &PermissionKey, option: Option<&str>) -> Result<()> {
        self.ready()?;
        let id = key.id.clone();
        let session = Some(key.session.clone());
        let frame = self.peer.permissions_reply(key, option)?;
        self.enqueue(
            frame,
            Instant::now() + WRITE_TIMEOUT,
            WriteKind::Response { id, session },
        )
        .map_err(Error::before_submission)?;
        self.peer.answered(key);
        Ok(())
    }
    pub(crate) fn track_answer(&mut self, key: &PermissionKey, option: Option<&str>) -> Result<()> {
        if self.tracked_answer.is_some() || self.answer_written {
            return Err(invalid());
        }
        self.answer(key, option)?;
        self.tracked_answer = Some(key.id.clone());
        Ok(())
    }
    /// The complete request left the bounded writer. The native terminal response still owns its outcome.
    pub(crate) fn request_written(&self, ticket: Ticket) -> bool {
        !self
            .writes
            .iter()
            .any(|w| matches!(w.kind, WriteKind::Request(id) if id == ticket.id))
    }
    pub(crate) fn take_answer_written(&mut self) -> bool {
        std::mem::take(&mut self.answer_written)
    }
    pub(crate) fn initialize(&mut self, deadline: Instant) -> Result<()> {
        let ticket = self.begin(Method::Initialize, wire::Hello::params(), deadline)?;
        loop {
            match self.poll(deadline)? {
                Some(Event::Reply(id, result)) if id == ticket => {
                    return result
                        .map(|_| ())
                        .map_err(|_| crate::config::Provider::acp_unverified());
                }
                Some(_) => {
                    self.retired = true;
                    return Err(invalid());
                }
                None => {}
            }
        }
    }
    // Each poll makes bounded progress on all three pipes. There is one reader, and one writer
    // retaining the offset until the whole line is written. No request runs a nested read loop.
    pub(crate) fn poll(&mut self, deadline: Instant) -> Result<Option<Event>> {
        let result = self.poll_inner(deadline);
        if result.is_err() {
            self.retired = true;
        }
        result
    }
    fn poll_inner(&mut self, deadline: Instant) -> Result<Option<Event>> {
        self.ready()?;
        if Instant::now() >= deadline {
            return Err(Error::provider_timeout(
                "Provider did not acknowledge the request in time.",
            ));
        }
        let (event, progress) = self.step_inner(deadline)?;
        if progress {
            return Ok(event);
        }
        let wait = POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now()));
        if !self.writes.is_empty() {
            os::poll_writable(self.input.as_ref().ok_or_else(retired)?.as_fd(), wait)
                .map_err(|cause| invalid().with_source(cause))?;
            return Ok(None);
        }
        os::poll_readable(
            [
                Some(self.output.as_fd()),
                (!self.stderr_eof).then(|| self.diagnostics.as_fd()),
                None,
            ],
            wait,
        )
        .map_err(|cause| invalid().with_source(cause))?;
        Ok(None)
    }
    pub(crate) fn step(&mut self) -> Result<Option<Event>> {
        self.step_inner(Instant::now() + WRITE_TIMEOUT)
            .map(|(event, _)| event)
            .inspect_err(|_| self.retired = true)
    }
    pub(crate) fn read_fds(&self) -> Vec<std::os::fd::BorrowedFd<'_>> {
        let mut fds = vec![self.output.as_fd()];
        if !self.stderr_eof {
            fds.push(self.diagnostics.as_fd());
        }
        fds
    }
    pub(crate) fn close_input(&mut self) {
        self.input.take();
    }
    pub(crate) fn has_pending_write(&self) -> bool {
        !self.writes.is_empty()
    }
    pub(crate) fn buffered(&self) -> bool {
        self.buffer[self.scan..].contains(&b'\n')
    }
    pub(crate) fn hello(&self) -> Option<&wire::Hello> {
        self.peer.hello.as_ref()
    }
    fn step_inner(&mut self, deadline: Instant) -> Result<(Option<Event>, bool)> {
        self.ready()?;
        self.flush()?;
        self.discard_diagnostics()?;
        if let Some(line) = self.read_line()? {
            let frame = wire::parse(&line)?;
            if let wire::Frame::Reply(crate::approvals::NativeRequestId::Integer(id), _) = &frame
                && self
                    .writes
                    .iter()
                    .any(|w| matches!(w.kind, WriteKind::Request(pending) if pending == *id))
            {
                return Err(invalid());
            }
            if let Some(session) = self.peer.ending_prompt(&frame) {
                // A terminal prompt invalidates any unwritten answer. A partial write cannot
                // be withdrawn without corrupting the stream, so retire the connection.
                for write in &self.writes {
                    if matches!(&write.kind, WriteKind::Response{ session:Some(s),.. } if s == session)
                        && write.offset != 0
                    {
                        return Err(retired());
                    }
                }
                self.writes.retain(|w| {
                    if matches!(&w.kind,WriteKind::Response{session:Some(s),..} if s == session) {
                        if let WriteKind::Response { id, .. } = &w.kind
                            && self.tracked_answer.as_ref() == Some(id)
                        {
                            self.tracked_answer = None;
                        }
                        self.queued_bytes -= w.bytes.len();
                        return false;
                    }
                    true
                });
            }
            let responding =
                if let wire::Frame::Call(id, ..) = &frame {
                    if self.writes.iter().any(
                        |w| matches!(&w.kind,WriteKind::Response{id:pending,..} if pending == id),
                    ) {
                        return Err(invalid());
                    }
                    Some(id.clone())
                } else {
                    None
                };
            let (event, reply) = self.peer.receive(frame)?;
            if let Some(reply) = reply {
                self.enqueue(
                    reply,
                    deadline,
                    WriteKind::Response {
                        id: responding.ok_or_else(invalid)?,
                        session: None,
                    },
                )?;
            }
            return Ok((event, true));
        }
        Ok((None, false))
    }
    fn flush(&mut self) -> Result<()> {
        for _ in 0..16 {
            let Some(first) = self.writes.front_mut() else {
                break;
            };
            if Instant::now() >= first.deadline {
                return Err(Error::provider_timeout(
                    "Provider stopped reading its input.",
                ));
            }
            match self
                .input
                .as_mut()
                .ok_or_else(retired)?
                .write(&first.bytes[first.offset..])
            {
                Ok(0) => return Err(retired()),
                Ok(n) => first.offset += n,
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) => return Err(retired().with_source(e)),
            }
            if first.offset == first.bytes.len() {
                if let WriteKind::Response { id, .. } = &first.kind
                    && self.tracked_answer.as_ref() == Some(id)
                {
                    self.tracked_answer = None;
                    self.answer_written = true;
                }
                self.queued_bytes -= first.bytes.len();
                self.writes.pop_front();
            }
        }
        Ok(())
    }
    fn discard_diagnostics(&mut self) -> Result<()> {
        if self.stderr_eof {
            return Ok(());
        }
        let mut bytes = [0; IO_CHUNK];
        for _ in 0..8 {
            match self.diagnostics.read(&mut bytes) {
                Ok(0) => {
                    self.stderr_eof = true;
                    break;
                }
                Ok(_) => {}
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => return Err(retired().with_source(e)),
            }
        }
        Ok(())
    }
    fn read_line(&mut self) -> Result<Option<Vec<u8>>> {
        let mut bytes = [0; IO_CHUNK];
        for _ in 0..16 {
            if let Some(pos) = self.buffer[self.scan..].iter().position(|b| *b == b'\n') {
                let end = self.scan + pos;
                if end >= INBOUND_BYTES {
                    return Err(limit());
                }
                self.scan = 0;
                return Ok(Some(self.buffer.drain(..=end).collect()));
            }
            self.scan = self.buffer.len();
            if self.scan >= INBOUND_BYTES {
                return Err(limit());
            }
            match self.output.read(&mut bytes) {
                Ok(0) if self.buffer.is_empty() => {
                    return Err(Error::provider_exited(
                        "Provider exited before the session was closed.",
                    ));
                }
                Ok(0) => return Err(invalid()),
                Ok(n) => self.buffer.extend_from_slice(&bytes[..n]),
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => return Err(retired().with_source(e)),
            }
        }
        Ok(None)
    }
    /// Only for a metadata-only process. Group cleanup must be proven before admitting the image.
    pub(crate) fn finish_probe(self, operation: &Operation) -> Result<()> {
        // The owned group reaps all descendants before releasing its receipt, including when the
        // native server ignores EOF. A handshake establishes wire support only.
        let Self { group, input, .. } = self;
        let mut group = group.ok_or_else(invalid)?;
        drop(input);
        // Give a metadata-only server a chance to exit on EOF before forced group cleanup.
        super::wait_until(
            Instant::now() + super::CAPTURE_SHUTDOWN_GRACE,
            POLL_INTERVAL,
            || group.exited(),
        )?;
        drop(group);
        operation.verify_probe_ownership()?;
        if !operation.children_confirmed() {
            return Err(Error::recovery_required(
                "Provider cleanup could not be confirmed.",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
