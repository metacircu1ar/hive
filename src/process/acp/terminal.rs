//! A foreground terminal has an independent supervisor. EOF on the daemon-owned
//! socket cancels the command even if the daemon was killed mid-turn.
use crate::os;
use serde_json::{Value, json};
use std::{
    io::{self, BufRead, Read, Write},
    net::Shutdown,
    os::{
        fd::{AsFd, BorrowedFd, OwnedFd},
        unix::net::UnixStream,
    },
    path::Path,
    process::{Child, Command, ExitCode, Stdio},
    time::{Duration, Instant},
};

mod policy;
pub(crate) use policy::{CommandSpec, PROJECT_SETTINGS};

pub(crate) const ARG: &str = "__hive_acp_terminal";
pub(crate) const TOOL: &str = "terminal";
pub(crate) const TIMEOUT: Duration = Duration::from_secs(300);
const LIMIT: usize = 1024 * 1024;

/// The provider may add a display summary to its permission request. The
/// executable input is exactly one text field at all three handshakes.
pub(crate) fn body(args: &Value) -> Option<&str> {
    let fields = args.as_object()?;
    if fields
        .iter()
        .any(|(k, v)| k != "command" && (k != "toolSummary" || !v.is_string()))
    {
        return None;
    }
    fields
        .get("command")?
        .as_str()
        .filter(|v| !v.trim().is_empty() && v.len() <= 32768 && !v.contains('\0'))
}
pub(crate) fn digest(args: &Value) -> Option<String> {
    use sha2::{Digest, Sha256};
    Some(format!("{:x}", Sha256::digest(body(args)?.as_bytes())))
}

fn owner_gone(owner: BorrowedFd<'_>) -> bool {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    let mut fds = [PollFd::from_borrowed_fd(owner, PollFlags::IN)];
    match poll(
        &mut fds,
        Some(&Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        }),
    ) {
        Ok(n) => n > 0,
        Err(rustix::io::Errno::INTR) => false,
        Err(_) => true,
    }
}

fn scratch(
    root: &Path,
    deadline: Instant,
    cancelled: &dyn Fn() -> bool,
) -> io::Result<crate::launch::Scratch> {
    let path = root.join("cache.lock");
    loop {
        if cancelled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        if Instant::now() >= deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        match crate::state::Lock::acquire(&path) {
            Ok(lock) => {
                return crate::launch::Scratch::new_locked(root, lock).map_err(io::Error::other);
            }
            Err(e) if e.io_kind() == Some(io::ErrorKind::WouldBlock) => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => return Err(io::Error::other(e)),
        }
    }
}
fn supervise() -> io::Result<()> {
    let stdin = io::stdin();
    let mut line = Vec::new();
    stdin
        .lock()
        .take((LIMIT + 1) as u64)
        .read_until(b'\n', &mut line)?;
    if line.len() > LIMIT || line.last() != Some(&b'\n') {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let spec: CommandSpec = serde_json::from_slice(&line)?;
    os::reset_sigchld()?;
    let signals = crate::process::Cancellation::install().map_err(io::Error::other)?;
    let cancelled = || signals.count() != 0 || owner_gone(stdin.as_fd());
    let finish_by = Instant::now() + TIMEOUT;
    // The supervisor owns this lease until its workload is reaped, including
    // when a daemon restart concurrently sweeps abandoned scratch directories.
    let execute = |home: &Path| {
        spec.command(home, &|| cancelled() || Instant::now() >= finish_by)
            .and_then(|mut command| {
                hive_setup_support::runner::capture_terminal(
                    os::spawn,
                    &mut command,
                    finish_by.saturating_duration_since(Instant::now()),
                    spec.cleanup_grace(),
                    &cancelled,
                )
            })
    };
    let output = if spec.sandbox == crate::config::Sandbox::FullAccess {
        std::env::var_os("HOME")
            .map(std::path::PathBuf::from)
            .filter(|home| home.is_absolute())
            .ok_or_else(|| io::ErrorKind::NotFound.into())
            .and_then(|home| execute(&home))
    } else {
        scratch(&spec.root, finish_by, &cancelled).and_then(|home| execute(home.path()))
    };
    let reply = match output {
        Ok(output) => {
            json!({"exit_code":output.output.code,"stdout":output.output.stdout,"stderr":output.output.stderr, "stdout_truncated":output.stdout_truncated,"stderr_truncated":output.stderr_truncated})
        }
        Err(e) => {
            json!({"error":match e.kind(){io::ErrorKind::TimedOut=>"timeout",io::ErrorKind::Interrupted=>"cancelled",_=>"terminal_failed"}})
        }
    };
    serde_json::to_writer(io::stdout().lock(), &reply)?;
    io::stdout().flush()
}
pub(super) fn run() -> ExitCode {
    if supervise().is_ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

pub(crate) struct Job {
    supervisor: Option<Child>,
    socket: UnixStream,
    bytes: Vec<u8>,
    pub id: Value,
}
impl Job {
    pub fn start(binary: &Path, spec: &CommandSpec, id: Value) -> io::Result<Self> {
        let mut frame = serde_json::to_vec(spec)?;
        if frame.len() >= LIMIT {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        frame.push(b'\n');
        let (socket, peer) = UnixStream::pair()?;
        socket.set_write_timeout(Some(Duration::from_secs(2)))?;
        let input: OwnedFd = peer.try_clone()?.into();
        let output: OwnedFd = peer.into();
        let mut supervisor = Command::new(binary);
        supervisor
            .arg(ARG)
            .env_clear()
            .current_dir("/")
            .stdin(Stdio::from(input))
            .stdout(Stdio::from(output))
            .stderr(Stdio::null());
        if spec.sandbox == crate::config::Sandbox::FullAccess {
            for key in ["HOME", "PATH"] {
                if let Some(value) = std::env::var_os(key) {
                    supervisor.env(key, value);
                }
            }
        }
        os::configure_process_group(&mut supervisor);
        let child = os::spawn(&mut supervisor)?;
        let mut job = Self {
            supervisor: Some(child),
            socket,
            bytes: Vec::new(),
            id,
        };
        job.socket.write_all(&frame)?;
        job.socket.set_nonblocking(true)?;
        Ok(job)
    }
    pub fn fd(&self) -> BorrowedFd<'_> {
        self.socket.as_fd()
    }
    pub fn result(&mut self) -> io::Result<Option<Value>> {
        let mut buf = [0; 8192];
        loop {
            match self.socket.read(&mut buf) {
                Ok(0) => {
                    let reply: Value = serde_json::from_slice(&self.bytes)?;
                    if !self.reap()?.success() {
                        return Err(io::Error::other("terminal supervisor failed"));
                    }
                    return Ok(Some(reply));
                }
                Ok(n) if self.bytes.len() + n <= LIMIT => self.bytes.extend_from_slice(&buf[..n]),
                Ok(_) => return Err(io::ErrorKind::InvalidData.into()),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => (),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(None),
                Err(e) => return Err(e),
            }
        }
    }
    fn reap(&mut self) -> io::Result<std::process::ExitStatus> {
        let child = self.supervisor.as_mut().ok_or(io::ErrorKind::NotFound)?;
        let deadline = Instant::now() + Duration::from_secs(5);
        let status = hive_setup_support::child::reap_until(child, deadline)?
            .ok_or(io::ErrorKind::TimedOut)?;
        self.supervisor = None;
        Ok(status)
    }
    pub fn close(&mut self) -> io::Result<()> {
        if self.supervisor.is_none() {
            return Ok(());
        }
        if let Err(e) = self.socket.shutdown(Shutdown::Both)
            && e.kind() != io::ErrorKind::NotConnected
        {
            return Err(e);
        }
        self.reap().map(|_| ())
    }
}
impl Drop for Job {
    fn drop(&mut self) {
        if let Err(e) = self.close() {
            crate::observability::observation_failed("acp_terminal_cleanup", &e);
            // EOF reaches the separately grouped owner when this socket drops.
            // Keep the native wait handle even if the bounded foreground wait expired.
            if let Some(mut child) = self.supervisor.take()
                && let Err(e) = std::thread::Builder::new()
                    .name("acp-terminal-reap".into())
                    .spawn(move || {
                        if let Err(e) = child.wait() {
                            crate::observability::observation_failed("acp_terminal_reap", &e);
                        }
                    })
            {
                crate::observability::observation_failed("acp_terminal_reaper_start", &e);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn waiting_for_launcher_lock_observes_deadline_and_owner_loss() {
        let root = tempfile::tempdir().unwrap();
        let _hold = crate::state::Lock::acquire(&root.path().join("cache.lock")).unwrap();
        let start = Instant::now();
        let cancelled = || start.elapsed() >= Duration::from_millis(30);
        let result = scratch(root.path(), start + Duration::from_secs(5), &cancelled);
        assert_eq!(result.err().unwrap().kind(), io::ErrorKind::Interrupted);
        let result = scratch(
            root.path(),
            Instant::now() + Duration::from_millis(20),
            &|| false,
        );
        assert_eq!(result.err().unwrap().kind(), io::ErrorKind::TimedOut);
    }
}
