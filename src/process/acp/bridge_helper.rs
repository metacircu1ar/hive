//! Stdio-only MCP relay launched by the selected ACP server. All caller authority stays in the daemon.
use serde_json::Value;
use std::{
    env,
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::net::UnixStream,
    process::ExitCode,
    time::Duration,
};

pub(crate) const HOOK_SOCKET: &str = "HIVE_ACP_POLICY_SOCKET";
pub(crate) const HOOK_GRANT: &str = "HIVE_ACP_POLICY_GRANT";
pub(crate) const HOOK_BINARY: &str = "HIVE_ACP_POLICY_BINARY";
pub(crate) const DAEMON_PID: &str = "HIVE_ACP_DAEMON_PID";
const HOOK: &str = "__hive_acp_policy";
pub(crate) const ARG: &str = "__hive_acp_mcp";
pub(crate) const SOCKET: &str = "HIVE_ACP_BRIDGE_SOCKET";
pub(crate) const GRANT: &str = "HIVE_ACP_BRIDGE_GRANT";
pub(crate) const MAX_LINE: usize = crate::limits::JOIN_TRANSPORT_BYTES;
pub(crate) fn dispatch() -> Option<ExitCode> {
    let mut args = env::args_os().skip(1);
    let first = args.next();
    if first.as_deref() == Some(std::ffi::OsStr::new(super::terminal::ARG)) {
        return Some(if args.next().is_none() {
            super::terminal::run()
        } else {
            ExitCode::FAILURE
        });
    }
    if first.as_deref() == Some(std::ffi::OsStr::new(HOOK)) {
        // Native clients can interpret an empty or invalid hook response as permission.
        // A missing callback must produce its documented hard denial on stdout.
        let decision = if args.next().is_none() {
            policy().unwrap_or_else(|_| serde_json::json!({"decision":"deny"}))
        } else {
            serde_json::json!({"decision":"deny"})
        };
        return Some(if writeln!(io::stdout().lock(), "{decision}").is_ok() {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        });
    }
    if first.as_deref() != Some(std::ffi::OsStr::new(ARG)) {
        return None;
    }
    Some(if args.next().is_none() && relay().is_ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}
fn read_line(reader: &mut impl BufRead) -> io::Result<Option<Vec<u8>>> {
    let mut bytes = Vec::new();
    let count = reader
        .take((MAX_LINE + 1) as u64)
        .read_until(b'\n', &mut bytes)?;
    if count == 0 {
        return Ok(None);
    }
    if count > MAX_LINE || bytes.last() != Some(&b'\n') {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(Some(bytes))
}
fn daemon_socket(path: std::ffi::OsString) -> io::Result<UnixStream> {
    let expected: u32 = env::var(DAEMON_PID)
        .ok()
        .and_then(|p| p.parse().ok())
        .ok_or(io::ErrorKind::InvalidInput)?;
    let socket = UnixStream::connect(path)?;
    if crate::os::peer_pid(&socket)? != expected {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(socket)
}
fn relay() -> io::Result<()> {
    let env_error = |_| io::Error::from(io::ErrorKind::InvalidInput);
    let path = env::var_os(SOCKET).ok_or(io::ErrorKind::InvalidInput)?;
    let grant = env::var(GRANT).map_err(env_error)?;
    let grant = uuid::Uuid::parse_str(&grant).map_err(|_| io::ErrorKind::InvalidInput)?;
    let mut socket = daemon_socket(path)?;
    socket.set_write_timeout(Some(Duration::from_secs(10)))?;
    socket.set_read_timeout(Some(Duration::from_secs(120)))?;
    let mut replies = BufReader::new(socket.try_clone()?);
    writeln!(socket, "{grant}")?;
    let mut stdin = io::stdin().lock();
    let mut stdout = io::stdout().lock();
    while let Some(line) = read_line(&mut stdin)? {
        let crate::decode::StrictJson(v) = serde_json::from_slice(&line)?;
        socket.write_all(&line)?;
        if v.get("id").is_some() {
            let terminal =
                v["method"] == "tools/call" && v["params"]["name"] == super::terminal::TOOL;
            replies.get_ref().set_read_timeout(Some(if terminal {
                super::terminal::TIMEOUT + Duration::from_secs(30)
            } else {
                Duration::from_secs(120)
            }))?;
            let response = read_line(&mut replies)?.ok_or(io::ErrorKind::UnexpectedEof)?;
            let crate::decode::StrictJson(result) = serde_json::from_slice(&response)?;
            if !matches!(v.get("id"), Some(Value::String(_) | Value::Number(_)))
                || result.get("id") != v.get("id")
            {
                return Err(io::ErrorKind::InvalidData.into());
            }
            stdout.write_all(&response)?;
            stdout.flush()?;
        }
    }
    Ok(())
}

// The provider adds its display-only summary to some ACP requests. Every
// operational argument, including the full edit, remains part of the receipt.
pub(crate) fn file_digest(tool: &str, args: &Value) -> Option<String> {
    use sha2::{Digest, Sha256};
    let mut object = args.as_object()?.clone();
    if object.remove("toolSummary").is_some_and(|v| !v.is_string()) {
        return None;
    }
    let required: &[&str] = match tool {
        "read_file" => &["Path"],
        "write_file" => &["Path", "Content"],
        "edit_file" => &["Path", "Target", "Replacement"],
        _ => return None,
    };
    if !required
        .iter()
        .all(|key| object.get(*key).is_some_and(Value::is_string))
        || !object.iter().all(|(key, v)| match (tool, key.as_str()) {
            (_, k) if required.contains(&k) => true,
            ("read_file", "StartLine" | "EndLine" | "ByteOffset") => v.is_u64(),
            ("write_file", "Append" | "Overwrite") => v.is_boolean(),
            ("write_file" | "edit_file", "ArtifactMetadata") => v.is_null(),
            _ => false,
        })
    {
        return None;
    }
    let encoded = serde_json::to_vec(&object).ok()?;
    Some(format!("{:x}", Sha256::digest(encoded)))
}

fn policy() -> io::Result<Value> {
    use serde::Deserialize;
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct PolicyInput {
        hook_event_name: String,
        conversation_id: String,
        tool_call: Call,
    }
    #[derive(Deserialize)]
    struct Call {
        id: String,
        name: String,
        #[serde(default)]
        args: Value,
    }
    let mut bytes = Vec::new();
    io::stdin()
        .take(4 * 1024 * 1024 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > 4 * 1024 * 1024 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let hook: PolicyInput = serde_json::from_slice(&bytes)?;
    if hook.hook_event_name != "PreToolUse"
        || [
            &hook.conversation_id,
            &hook.tool_call.id,
            &hook.tool_call.name,
        ]
        .iter()
        .any(|s| !super::wire::id_text(s))
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut socket = daemon_socket(env::var_os(HOOK_SOCKET).ok_or(io::ErrorKind::InvalidInput)?)?;
    socket.set_read_timeout(Some(Duration::from_secs(8)))?;
    socket.set_write_timeout(Some(Duration::from_secs(4)))?;
    let grant = env::var(HOOK_GRANT)
        .ok()
        .and_then(|s| uuid::Uuid::parse_str(&s).ok())
        .ok_or(io::ErrorKind::InvalidInput)?;
    writeln!(socket, "{grant}")?;
    let args = &hook.tool_call.args;
    let file_tool = matches!(
        hook.tool_call.name.as_str(),
        "read_file" | "write_file" | "edit_file"
    );
    let call = serde_json::json!({"jsonrpc":"2.0","id":1,"method":"policy","params":{
        "session":hook.conversation_id,"tool":hook.tool_call.name,"call":hook.tool_call.id,
        "read_path":file_tool.then(||args.get("Path").and_then(Value::as_str)).flatten(),
        "file_digest": if hook.tool_call.name == "mcp_hive_terminal" { super::terminal::digest(args) } else {file_digest(&hook.tool_call.name, args)},
        "artifact": args.get("ArtifactMetadata").is_some_and(|a| !a.is_null())
    }});
    writeln!(socket, "{call}")?;
    let reply = read_line(&mut BufReader::new(socket))?.ok_or(io::ErrorKind::UnexpectedEof)?;
    let crate::decode::StrictJson(v) = serde_json::from_slice(&reply)?;
    if v.get("id") != Some(&Value::from(1)) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let result = v.get("result").ok_or(io::ErrorKind::InvalidData)?;
    if result.as_str() == Some("force_ask") {
        return Ok(serde_json::json!({"decision":"force_ask"}));
    }
    if hook.tool_call.name == "read_file"
        && let Some(path) = result.get("read_copy").and_then(Value::as_str)
    {
        return Ok(serde_json::json!({"decision":"force_ask","overwrite":{"Path":path}}));
    }
    Ok(serde_json::json!({"decision":"deny"}))
}
