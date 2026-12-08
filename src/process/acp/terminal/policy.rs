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
const SYSTEM_PATH: &str = "/usr/local/bin:/opt/homebrew/bin:/usr/bin:/bin:/usr/sbin:/sbin";
const ENTER_WORKSPACE: &str = r#"cd "$1" || exit 126
export HOME="$PWD" TMPDIR="$PWD" PATH="$4"
unset CODEX_HOME
if [ "$3" = linux-write ]; then
    workspace_device=$(/usr/bin/stat -c %d .) || exit 126
    for name in .agents .codex; do
        device=$(/usr/bin/stat -c %d -- "$name") || exit 126
        [ "$workspace_device" != "$device" ] || exit 126
        [ -d "$name" ] || [ -f "$name" ] || exit 126
        [ "$(/usr/bin/stat -f -c %T -- "$name")" = tmpfs ] || exit 126
        options=$(findmnt -nr -M "$PWD/$name" -o VFS-OPTIONS) || exit 126
        [ -n "$options" ] || exit 126
        for mount in $options; do
            case ",$mount," in *,ro,*) ;; *) exit 126 ;; esac
        done
        case "$(/usr/bin/stat -c %a -- "$name")" in
            0) [ ! -r "$name" ] && [ ! -x "$name" ] || exit 126 ;;
            555)
                # A missing name must resolve to the helper's empty mount.
                [ -d "$name" ] && [ "$(/usr/bin/stat -c %i -- "$name")" = 1 ] || exit 126
                entry=$(/usr/bin/find "$name" -mindepth 1 -maxdepth 1 -printf x -quit) || exit 126
                [ -z "$entry" ] || exit 126 ;;
            *) exit 126 ;;
        esac
    done
fi
exec /bin/bash --noprofile --norc -c "$2""#;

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
    pub(super) fn cleanup_grace(&self) -> std::time::Duration {
        if cfg!(target_os = "linux") && self.sandbox != Sandbox::FullAccess {
            std::time::Duration::from_secs(1)
        } else {
            std::time::Duration::ZERO
        }
    }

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
                    ENTER_WORKSPACE,
                    "hive-terminal",
                ])
                .arg(&cwd)
                .arg(&self.body)
                .arg(
                    if cfg!(target_os = "linux") && self.sandbox == Sandbox::WorkspaceWrite {
                        "linux-write"
                    } else {
                        ""
                    },
                )
                .arg(SYSTEM_PATH);
            cmd
        };
        command.env_clear().env("HOME", home).env("LANG", "C");
        if full {
            command.env(
                "PATH",
                std::env::var_os("PATH").unwrap_or_else(|| SYSTEM_PATH.into()),
            );
        } else {
            let path = launcher_path(Path::new(command.get_program()))?;
            command.env("CODEX_HOME", home).env("PATH", path);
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
            || runner.starts_with(&state)
            || runner.starts_with(launcher)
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
        // Bubblewrap re-executes this exact native helper to install seccomp.
        #[cfg(target_os = "linux")]
        grants.insert(literal(runner)?, "read");
        grants.insert(literal(&state)?, "deny");
        grants.insert(literal(launcher)?, "deny");
        for name in PROTECTED.iter().chain(PROJECT_SETTINGS) {
            let path = cwd.join(name);
            grants.insert(literal(&path)?, metadata_access(self.sandbox, &path)?);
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
fn launcher_path(runner: &Path) -> io::Result<&'static str> {
    if cfg!(target_os = "linux") {
        for directory in runner.ancestors().skip(1).take(2) {
            match std::fs::metadata(directory.join("codex-resources/bwrap")) {
                // Codex verifies its bundled executable. Older system launchers
                // need an alias hidden with the private supervisor home.
                Ok(file) if file.is_file() && file.mode() & 0o111 != 0 => return Ok("/dev/null"),
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
        }
    }
    Ok(SYSTEM_PATH)
}

fn metadata_access(sandbox: Sandbox, path: &Path) -> io::Result<&'static str> {
    if path.ends_with(".git") {
        return Ok("read");
    }
    if cfg!(target_os = "linux")
        && sandbox == Sandbox::WorkspaceWrite
        && (path.ends_with(".agents") || path.ends_with(".codex"))
    {
        // The native helper mounts a read-only empty directory for an absent
        // built-in. An additional deny would mount a file at the same path.
        match std::fs::symlink_metadata(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok("read"),
            Err(e) => return Err(e),
            Ok(_) => {}
        }
    }
    Ok("deny")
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

    #[cfg(target_os = "linux")]
    fn existing_linux_metadata(
        spec: &mut CommandSpec,
        run: impl Fn(&CommandSpec) -> hive_setup_support::runner::Output,
    ) {
        let directory = spec.cwd.join(".agents");
        std::fs::create_dir(&directory).unwrap();
        std::fs::write(directory.join("fixture"), b"private fixture").unwrap();
        std::fs::write(spec.cwd.join(".codex"), b"private fixture").unwrap();
        spec.body = "set -e; test ! -r .agents/fixture; test ! -r .codex; ! touch .agents/new || exit 1; ! (echo changed > .codex) || exit 1".into();
        let out = run(spec);
        assert_eq!(out.code, 0, "{out:?}");
    }

    #[cfg(target_os = "linux")]
    fn timeout_cleans_workspace(spec: &mut CommandSpec, home: &Path) {
        use std::collections::BTreeSet;
        let names = || {
            std::fs::read_dir(&spec.cwd)
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect::<BTreeSet<_>>()
        };
        let mut expected = names();
        expected.insert("timeout-ready".into());
        spec.body = "printf ready > timeout-ready && exec /bin/sleep 30".into();
        let mut command = spec.command(home, &|| false).unwrap();
        let failure = hive_setup_support::runner::capture_terminal(
            crate::os::spawn,
            &mut command,
            Duration::from_secs(2),
            spec.cleanup_grace(),
            &|| false,
        )
        .err()
        .expect("terminal must time out");
        assert_eq!(failure.kind(), io::ErrorKind::TimedOut);
        assert_eq!(
            std::fs::read(spec.cwd.join("timeout-ready")).unwrap(),
            b"ready"
        );
        assert_eq!(names(), expected);
    }

    fn run_real(spec: &CommandSpec, home: &Path) -> hive_setup_support::runner::Output {
        let mut command = spec.command(home, &|| false).unwrap();
        hive_setup_support::runner::capture_command(
            crate::os::spawn,
            &mut command,
            Duration::from_secs(20),
            &|| false,
        )
        .unwrap()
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
        std::fs::write(root.join("outside-sentinel"), b"original").unwrap();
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
                "set -e\nprintf ok > result\n[ \"$(cat result)\" = ok ]\n! cat ../state/fixture || exit 2\n(printf outside > ../outside) || true\n(printf changed > ../outside-sentinel) || true\n! (printf changed > .git/config) || exit 4\npython3 -B network.py\npython3 -B temporary.py\npython3 -B metadata_check.py",
            ),
        };
        let run = |spec: &CommandSpec| run_real(spec, home.path());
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
        // Bubblewrap may allow writes to a private tmpfs parent. Observe the
        // host files after exit to distinguish that shadow from a host write.
        assert!(!root.join("outside").exists());
        assert_eq!(
            std::fs::read(root.join("outside-sentinel")).unwrap(),
            b"original"
        );
        #[cfg(target_os = "linux")]
        {
            existing_linux_metadata(&mut spec, run);
            timeout_cleans_workspace(&mut spec, home.path());
        }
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
