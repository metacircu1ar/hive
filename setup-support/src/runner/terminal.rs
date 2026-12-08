//! Foreground terminal output is display text. Retain its first and last 32 KiB.
use super::{Output, Result};
use std::{
    collections::VecDeque,
    io::{ErrorKind, Read},
    process::ExitStatus,
};

const HALF: usize = 32 * 1024;
#[derive(Default)]
pub(super) struct Capture {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    truncated: bool,
}
impl Capture {
    /// True if the scheduling slice expired before the reader became empty.
    pub(super) fn drain(&mut self, input: &mut impl Read, terminal: bool) -> Result<bool> {
        if !terminal {
            return super::drain(input, &mut self.head).map(|()| false);
        }
        // Return to the owner/deadline check even if a producer never stops writing.
        for _ in 0..64 {
            let mut buf = [0; 4096];
            match input.read(&mut buf) {
                Ok(0) => return Ok(false),
                Ok(n) => self.append(&buf[..n]),
                Err(e) if e.kind() == ErrorKind::WouldBlock => return Ok(false),
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(true)
    }
    fn append(&mut self, bytes: &[u8]) {
        let head = (HALF - self.head.len()).min(bytes.len());
        self.head.extend_from_slice(&bytes[..head]);
        let rest = &bytes[head..];
        let excess = (self.tail.len() + rest.len()).saturating_sub(HALF);
        self.truncated |= excess > 0;
        self.tail.drain(..excess.min(self.tail.len()));
        self.tail.extend(&rest[rest.len().saturating_sub(HALF)..]);
    }
    fn display(mut self) -> String {
        if self.truncated {
            self.head
                .extend_from_slice(b"\n[... output truncated ...]\n");
        }
        self.head.extend(self.tail);
        String::from_utf8_lossy(&self.head).into_owned()
    }
    pub(super) fn finish(
        status: ExitStatus,
        out: Self,
        err: Self,
        terminal: bool,
    ) -> Result<TerminalOutput> {
        Ok(TerminalOutput {
            stdout_truncated: out.truncated,
            stderr_truncated: err.truncated,
            output: if terminal {
                Output {
                    code: status.code().unwrap_or(-1),
                    stdout: out.display(),
                    stderr: err.display(),
                }
            } else {
                Output::decode(status, out.head, err.head)?
            },
        })
    }
}
pub struct TerminalOutput {
    pub output: Output,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
}

#[cfg(test)]
mod tests {
    #[test]
    fn verbose_and_binary_streams_keep_their_bounds_and_real_exit_status() {
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.args([
            "-c",
            "printf 'START'; head -c 1048576 /dev/zero; printf 'END'; printf '\\377' >&2; exit 7",
        ]);
        let got = super::super::capture_terminal(
            std::process::Command::spawn,
            &mut cmd,
            std::time::Duration::from_secs(5),
            std::time::Duration::ZERO,
            &|| false,
        )
        .unwrap();
        assert_eq!(got.output.code, 7);
        assert!(got.stdout_truncated && !got.stderr_truncated);
        assert!(got.output.stdout.starts_with("START") && got.output.stdout.ends_with("END"));
        assert_eq!(got.output.stderr, "\u{fffd}");
    }
}
