//! Construct the sandbox command in its supervisor so directory walks are cancellable.
use crate::{
    config::Sandbox,
    shell::metadata::{PROTECTED, protected},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap},
    io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::Command,
};

pub(crate) const PROJECT_SETTINGS: &[&str] =
    &[".gemini", ".agents", "_agents", ".agent", "_agent", ".hive"];
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CommandSpec {
    pub sandbox: Sandbox,
    pub runner: Option<PathBuf>,
    pub state: PathBuf,
    pub root: PathBuf,
    pub cwd: PathBuf,
    pub body: String,
}
fn invalid() -> io::Error {
    io::ErrorKind::InvalidInput.into()
}
impl CommandSpec {
    pub(super) fn command(&self, home: &Path, cancelled: &dyn Fn() -> bool) -> io::Result<Command> {
        let cwd = self.cwd.canonicalize()?;
        let full = self.sandbox == Sandbox::FullAccess;
        let mut command = if full {
            let mut cmd = Command::new("/bin/bash");
            cmd.current_dir(&cwd)
                .args(["--noprofile", "--norc", "-c", &self.body]);
            cmd
        } else {
            let runner = self.runner.as_ref().ok_or_else(invalid)?.canonicalize()?;
            let profile = self.profile(&cwd, &runner, cancelled)?;
            let mut cmd = Command::new(runner);
            // Loading project configuration could run project-selected programs outside the sandbox.
            // Resolve the profile at /, then enter the workspace inside the confined shell.
            cmd.current_dir("/")
                .args([
                    "sandbox",
                    "-P",
                    "hive_terminal",
                    "-c",
                    &profile,
                    "-c",
                    "permissions.hive_terminal.network.enabled=false",
                    "--",
                    "/bin/sh",
                    "-c",
                    "cd \"$1\" && export HOME=\"$PWD\" TMPDIR=\"$PWD\" && unset CODEX_HOME && exec /bin/bash --noprofile --norc -c \"$2\"",
                    "hive-terminal",
                ])
                .arg(&cwd)
                .arg(&self.body);
            cmd
        };
        command.env_clear().env("HOME", home).env("LANG", "C");
        let system_path = "/usr/local/bin:/opt/homebrew/bin:/usr/bin:/bin:/usr/sbin:/sbin";
        if full {
            command.env(
                "PATH",
                std::env::var_os("PATH").unwrap_or_else(|| system_path.into()),
            );
        } else {
            command.env("CODEX_HOME", home).env("PATH", system_path);
        }
        Ok(command)
    }
    fn profile(
        &self,
        cwd: &Path,
        runner: &Path,
        cancelled: &dyn Fn() -> bool,
    ) -> io::Result<String> {
        let state = self.state.canonicalize()?;
        let launcher = self.root.as_path();
        if [state.as_path(), launcher]
            .into_iter()
            .any(|p| p.starts_with(cwd) || cwd.starts_with(p))
            || runner.starts_with(cwd)
            || cwd
                .components()
                .any(|part| protected(part.as_os_str(), PROJECT_SETTINGS))
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let mut grants = BTreeMap::from([(":minimal".into(), "read")]);
        grants.insert(
            literal(cwd)?,
            if self.sandbox == Sandbox::ReadOnly {
                "read"
            } else {
                "write"
            },
        );
        grants.insert(literal(&state)?, "deny");
        grants.insert(literal(launcher)?, "deny");
        for name in PROTECTED.iter().chain(PROJECT_SETTINGS) {
            grants.insert(
                literal(&cwd.join(name))?,
                if *name == ".git" { "read" } else { "deny" },
            );
            // Preserve reads of the existing Git directory. Before it exists,
            // protect every spelling that macOS could later resolve as .git.
            #[cfg(target_os = "macos")]
            if *name != ".git" || !cwd.join(name).try_exists()? {
                for pattern in crate::shell::metadata::protected_patterns(name) {
                    let prefix = format!("{}/{pattern}", literal(cwd)?);
                    grants.insert(format!("{prefix}/**"), "deny");
                    grants.insert(prefix, "deny");
                }
            }
        }
        protect_existing(cwd, &mut grants, cancelled)?;
        let entries = grants
            .into_iter()
            .map(|(p, m)| format!("{}=\"{m}\"", Value::String(p)))
            .collect::<Vec<_>>()
            .join(",");
        if entries.len() > 64 * 1024 {
            return Err(invalid());
        }
        Ok(format!(
            "permissions.hive_terminal.filesystem={{{entries}}}"
        ))
    }
}
fn literal(path: &Path) -> io::Result<String> {
    path.to_str()
        .filter(|s| {
            path.is_absolute()
                && !s.contains(['*', '?', '[', ']', '{', '}', '\\'])
                && !s.chars().any(char::is_control)
        })
        .map(str::to_owned)
        .ok_or_else(invalid)
}

fn protect_existing(
    root: &Path,
    grants: &mut BTreeMap<String, &'static str>,
    cancelled: &dyn Fn() -> bool,
) -> io::Result<()> {
    let mut dirs = vec![root.to_owned()];
    let mut links = HashMap::<(u64, u64), (u64, u64)>::new();
    #[cfg(target_os = "linux")]
    let mount = mount_id(root)?;
    let mut visited = 0_u32;
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir)? {
            if cancelled() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            visited += 1;
            if visited > 1_000_000 || grants.len() > 2048 {
                return Err(invalid());
            }
            let entry = entry?;
            let path = entry.path();
            #[cfg(target_os = "linux")]
            if mount_id(&path)? != mount {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            let meta = std::fs::symlink_metadata(&path)?;
            if protected(&entry.file_name(), PROJECT_SETTINGS) {
                let name = entry.file_name();
                let git = name == ".git"
                    || (cfg!(target_os = "macos")
                        && name.eq_ignore_ascii_case(".git")
                        && match dir.join(".git").symlink_metadata() {
                            Ok(canonical) => {
                                (canonical.dev(), canonical.ino()) == (meta.dev(), meta.ino())
                            }
                            Err(e) if e.kind() == io::ErrorKind::NotFound => false,
                            Err(e) => return Err(e),
                        });
                let access = if git { "read" } else { "deny" };
                grants.insert(literal(&path)?, access);
                if meta.is_symlink() {
                    let target = path.canonicalize()?;
                    if target.starts_with(root) {
                        // An alias cannot widen a pre-existing metadata denial.
                        let level = grants.entry(literal(&target)?).or_insert(access);
                        if access == "deny" {
                            *level = "deny";
                        }
                    }
                }
            } else if meta.is_dir() {
                dirs.push(path);
            } else if meta.is_file() && meta.nlink() > 1 {
                let grouped = links
                    .entry((meta.dev(), meta.ino()))
                    .or_insert((meta.nlink(), 0));
                if grouped.0 != meta.nlink() {
                    return Err(io::ErrorKind::PermissionDenied.into());
                }
                grouped.1 += 1;
            }
        }
    }
    if links.values().any(|(names, seen)| names != seen) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn mount_id(path: &Path) -> io::Result<u64> {
    use rustix::fs::{AtFlags, CWD, StatxFlags, statx};
    let flags = StatxFlags::MNT_ID;
    let info = statx(CWD, path, AtFlags::SYMLINK_NOFOLLOW, flags)?;
    if info.stx_mask & flags.bits() == 0 {
        return Err(io::ErrorKind::Unsupported.into());
    }
    Ok(info.stx_mnt_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn initialize_git(cwd: &Path, home: &Path) {
        let mut git = Command::new("git");
        git.current_dir(cwd)
            .env_clear()
            .env("HOME", home)
            .env("PATH", "/usr/bin:/bin")
            .args(["init", "--quiet"]);
        assert_eq!(
            hive_setup_support::runner::capture_command(
                crate::os::spawn,
                &mut git,
                Duration::from_secs(10),
                &|| false
            )
            .unwrap()
            .code,
            0
        );
    }

    fn network_check(
        cwd: &Path,
        state: &Path,
    ) -> (std::os::unix::net::UnixListener, std::net::TcpListener) {
        let socket = std::os::unix::net::UnixListener::bind(state.join("fixture.sock")).unwrap();
        let tcp = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = tcp.local_addr().unwrap();
        std::net::TcpStream::connect(addr).unwrap();
        std::os::unix::net::UnixStream::connect(state.join("fixture.sock")).unwrap();
        let port = addr.port();
        let isolation_check = format!(
            "import errno, socket\nfor family, address in [(socket.AF_UNIX, r'{}'), (socket.AF_INET, ('127.0.0.1', {}))]:\n try:\n  with socket.socket(family) as sock:\n   sock.settimeout(2)\n   sock.connect(address)\n except OSError as e:\n  if e.errno in (errno.EPERM, errno.EACCES, errno.ENOENT, errno.ECONNREFUSED, errno.ENETUNREACH, errno.EHOSTUNREACH): continue\n  raise\n raise SystemExit(1)",
            state.join("fixture.sock").display(),
            port
        );
        std::fs::write(cwd.join("network.py"), isolation_check).unwrap();
        (socket, tcp)
    }

    fn write_metadata_check(cwd: &Path) {
        // Qualification uses inert repository metadata. No hooks, configuration
        // contents or external files are executed by these checks.
        std::fs::write(
            cwd.join("metadata_check.py"),
            r#"import errno, os, sys
def denied(operation, additional=()):
    try: operation()
    except OSError as error:
        if error.errno in (errno.EPERM, errno.EACCES, errno.EROFS, errno.ENOENT) + additional: return
        raise
    raise SystemExit("sandbox admitted a protected filesystem operation")
denied(lambda: os.link(".git/config", "metadata-link-fixture"), (errno.EXDEV,))
if sys.platform == "darwin":
    for name in (".Codex", ".Agentſ"):
        denied(lambda: os.mkdir(name))
    denied(lambda: os.open(".GIT/config", os.O_WRONLY))
"#,
        )
        .unwrap();
    }

    #[test]
    #[ignore = "requires the native Codex sandbox (HIVE_NATIVE_CODEX), no login or model"]
    fn real_shell_enforces_workspace_read_only_and_full_access() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let cwd = root.join("repo");
        let state = root.join("state");
        let private = crate::launch::system_cache().protected_root().unwrap();
        let home = crate::launch::Scratch::new(&private).unwrap();
        for dir in [&cwd, &state] {
            std::fs::create_dir(dir).unwrap();
        }
        std::fs::write(state.join("fixture"), "synthetic").unwrap();
        let _listeners = network_check(&cwd, &state);
        std::fs::write(cwd.join("input"), b"ordinary workspace input").unwrap();
        std::fs::hard_link(cwd.join("input"), cwd.join("second-name")).unwrap();
        // The checker uses ordinary temporary-file APIs in the configured workspace.
        std::fs::write(
            cwd.join("temporary.py"),
            "import tempfile\nwith tempfile.TemporaryFile() as f: f.write(b'ok')",
        )
        .unwrap();
        write_metadata_check(&cwd);
        let runner = std::env::var_os("HIVE_NATIVE_CODEX").expect("HIVE_NATIVE_CODEX");
        let mut spec = CommandSpec {
            cwd: cwd.clone(),
            state,
            root: private,
            runner: Some(crate::environment::runtime_codex_executable(&runner).unwrap()),
            sandbox: Sandbox::WorkspaceWrite,
            body: String::from(
                "set -e\nprintf ok > result\n[ \"$(cat result)\" = ok ]\n! cat ../state/fixture || exit 2\n! (printf outside > ../outside) || exit 3\n! (printf changed > .git/config) || exit 4\npython3 -B network.py\npython3 -B temporary.py\npython3 -B metadata_check.py",
            ),
        };
        let run = |spec: &CommandSpec| {
            let mut command = spec.command(home.path(), &|| false).unwrap();
            hive_setup_support::runner::capture_command(
                crate::os::spawn,
                &mut command,
                Duration::from_secs(20),
                &|| false,
            )
            .unwrap()
        };
        #[cfg(target_os = "macos")]
        {
            let old_body = std::mem::replace(
                &mut spec.body,
                "mkdir ordinary && ! mkdir .GIT && test ! -e .git".into(),
            );
            let out = run(&spec);
            assert_eq!(out.code, 0, "{out:?}");
            assert!(cwd.join("ordinary").is_dir());
            assert!(!cwd.join(".GIT").exists());
            spec.body = old_body;
        }
        initialize_git(&cwd, home.path());
        let git_config = std::fs::read(cwd.join(".git/config")).unwrap();
        let out = run(&spec);
        assert_eq!(out.code, 0, "{out:?}");
        assert_eq!(std::fs::read(cwd.join(".git/config")).unwrap(), git_config);
        assert!(!root.join("outside").exists());
        spec.sandbox = Sandbox::ReadOnly;
        spec.body = "GIT_OPTIONAL_LOCKS=0 git status --porcelain >/dev/null && test \"$(cat result)\" = ok && ! (printf changed > result)".into();
        let out = run(&spec);
        assert_eq!(out.code, 0, "{out:?}");
        assert_eq!(std::fs::read(cwd.join("result")).unwrap(), b"ok");
        std::fs::hard_link(spec.state.join("fixture"), cwd.join("foreign-alias")).unwrap();
        assert_eq!(
            spec.command(home.path(), &|| false).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        spec.sandbox = Sandbox::FullAccess;
        spec.runner = None;
        spec.body = "printf full > ../outside".into();
        let out = run(&spec);
        assert_eq!(out.code, 0, "{out:?}");
        assert_eq!(std::fs::read(root.join("outside")).unwrap(), b"full");
    }
}
