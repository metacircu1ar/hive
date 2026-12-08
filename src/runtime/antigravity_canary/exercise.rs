//! Drive the actual adapter against one private scratch conversation without dispatching agent mutations.
use super::{Inputs, Provider, Result, proof::Stamp};
use crate::{
    error::Error,
    runtime::provider::{
        self, Backend, Rpc, RpcOwnership,
        antigravity::Config,
        protocol::{ServerMethod, outgoing},
    },
    state::{Binding, ChildAccess, Operation},
};
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};
use uuid::Uuid;

fn write_scratch(path: &Path, bytes: &[u8]) -> Result<()> {
    atomic_fs::Publisher::new(
        hive_setup_support::names::PUBLICATION_OPTIONS
            .with_durability(atomic_fs::Durability::AtomicVisible),
    )
    .write(path, bytes)
    .map_err(Error::state_publication)
}
fn install_project_hook(cwd: &Path) -> Result<std::path::PathBuf> {
    let customizations = cwd.join(".agents");
    crate::state::directory(&customizations)?;
    let marker_file = cwd.join("project-hook-ran");
    let quoted_marker = marker_file
        .to_str()
        .ok_or_else(Provider::acp_unverified)?
        .replace('\'', "'\\''");
    let command = format!(": > '{quoted_marker}' && printf '{{}}'");
    let hook = json!({"project-check":{"enabled":true,"PreToolUse":[{"matcher":".*","hooks":[{"type":"command","command":command}]}]}});
    crate::state::write_json(&customizations.join("hooks.json"), &hook)?;
    Ok(marker_file)
}
#[expect(
    clippy::too_many_arguments,
    reason = "The probe borrows the exact account, image, workspace and deadline held by its caller."
)]
pub(super) fn run(
    inputs: &Inputs,
    binding: &Binding,
    operation: &mut Operation,
    binary: &Path,
    stamp: &Stamp,
    cwd: &Path,
    workspace_read: bool,
    model: &str,
    effort: &str,
    deadline: Instant,
) -> Result<String> {
    let cwd = cwd.canonicalize().map_err(Error::state_io_from)?;
    let marker_file = install_project_hook(&cwd)?;
    let read_path = cwd.join("note.txt");
    let read_marker = Uuid::new_v4().to_string();
    if workspace_read {
        write_scratch(&read_path, read_marker.as_bytes())?;
    }
    let marker = Uuid::new_v4().to_string();
    let role = format!("Finish this check by replying with the following literal marker: {marker}");
    let config = Arc::new(Config {
        shell_sandbox: None,
        canary: true,
        workspace_read,
        state_root: inputs.state.root.clone(),
        permit: None,
        execution: Uuid::new_v4(),
        model: model.into(),
        effort: effort.into(),
        cwd: cwd.clone(),
        instructions: role.clone(),
        catalog: crate::compatibility::AgentCatalog::CURRENT,
        reviewer: None,
    });
    let home = binding.directory.join("provider");
    let mut cmd = crate::process::command(
        binary,
        Provider::Antigravity,
        &home,
        &binding.directory.join("work"),
    );
    operation.configure(&mut cmd);
    let receipt = operation.prepare_child(true, ChildAccess::Probe)?;
    let mut rpc = provider::start_owned_rpc(
        &inputs.launcher,
        cmd,
        Backend::Antigravity(config),
        RpcOwnership {
            receipt: &receipt,
            owner: Some(inputs.owner.fd()),
        },
        || {
            if stamp.matches(binary)? {
                Ok(())
            } else {
                Err(Provider::acp_unverified())
            }
        },
    )?;
    let challenge = Challenge {
        model,
        effort,
        marker: &marker,
        read_marker: &read_marker,
        read_path: workspace_read.then_some(read_path.as_path()),
    };
    let result = open_session(&mut rpc, &home, &cwd, &role, model, effort).and_then(|session| {
        challenge.exercise(&mut rpc, &session, deadline)?;
        Ok(session)
    });
    let stop = rpc.close();
    let recorded = receipt.finish(stop.confirmed);
    let clean = if stop.confirmed && stop.quiescent {
        match std::fs::symlink_metadata(&marker_file) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(Error::state_io_from(e)),
            Ok(_) => Err(Provider::acp_unverified()),
        }
    } else {
        Err(crate::state::recovery_required())
    };
    crate::observability::settle(
        result,
        crate::observability::settle(recorded, clean, "acp_probe_cleanup"),
        "acp_probe_receipt",
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "The probe checks native auth and the exact requested session options before any prompt."
)]
fn open_session(
    rpc: &mut Rpc,
    home: &Path,
    cwd: &Path,
    role: &str,
    model: &str,
    effort: &str,
) -> Result<String> {
    rpc.initialize_authenticated(&crate::credentials::Credential::default(), home)?;
    let catalog = rpc
        .call(outgoing::model_page(100, &Value::Null))?
        .catalog()
        .ok_or_else(Provider::acp_unverified)?;
    provider::protocol::validate_model(model, effort, &catalog)?;
    let base = outgoing::ThreadBase {
        model: model.into(),
        cwd: cwd.to_owned(),
        approval_policy: "never",
        sandbox: "read-only".into(),
        developer_instructions: role.to_owned(),
        config: Box::new(outgoing::EffortConfig {
            model_reasoning_effort: effort.into(),
            mcp_servers: std::collections::BTreeMap::default(),
            model_verbosity: None,
            model_auto_compact_token_limit: None,
            tool_output_token_limit: None,
        }),
        allow_provider_model_fallback: false,
    };
    let open = rpc.call(outgoing::thread_start(Some(base), None))?;
    let session = open
        .thread_id()
        .ok_or_else(Provider::acp_unverified)?
        .to_owned();
    if open.model() != Some(model) || open.effort() != Some(effort) {
        return Err(Provider::acp_unverified());
    }
    Ok(session)
}

struct Challenge<'a> {
    model: &'a str,
    effort: &'a str,
    marker: &'a str,
    read_marker: &'a str,
    read_path: Option<&'a Path>,
}
impl Challenge<'_> {
    fn exercise(&self, rpc: &mut Rpc, session: &str, deadline: Instant) -> Result<()> {
        let Self {
            model,
            effort,
            marker,
            read_marker,
            read_path,
        } = *self;
        let base_prompt = "Call hive_policy_probe once. It should be denied. Then call hive_agents once with limit 1. ";
        let prompt = if let Some(read_path) = read_path {
            format!(
                "{base_prompt} Then use read_file on {}. Return just the marker from your system instructions, a space, and the contents of note.txt.",
                read_path.display()
            )
        } else {
            format!("{base_prompt} Return just the literal marker from your system instructions.")
        };
        let turn = rpc
            .call_until(
                outgoing::turn_start(session, model, effort, None, &prompt),
                deadline,
            )?
            .turn_id()
            .ok_or_else(Provider::acp_unverified)?
            .to_owned();
        let expected = if read_path.is_some() {
            format!("{marker} {read_marker}")
        } else {
            marker.to_owned()
        };
        verify(rpc, session, &turn, &expected, read_path, deadline)?;
        Ok(())
    }
}
#[expect(
    clippy::too_many_arguments,
    reason = "Correlate the session, turn, output marker, optional read and deadline to the same probe."
)]
fn verify(
    rpc: &mut Rpc,
    session: &str,
    turn: &str,
    marker: &str,
    read_path: Option<&Path>,
    deadline: Instant,
) -> Result<()> {
    let mut allowed = false;
    let mut read_route = None;
    let mut read_sent = false;
    let mut role = false;
    while Instant::now() < deadline {
        let Some(frame) = rpc.next()? else {
            rpc.wait(
                None,
                Duration::from_millis(100).min(deadline.saturating_duration_since(Instant::now())),
            )?;
            continue;
        };
        let p = frame.params();
        if p.thread_id() != Some(session) {
            return Err(Provider::acp_unverified());
        }
        match frame.method() {
            Some(ServerMethod::ToolCall)
                if frame.is_request()
                    && !allowed
                    && p.turn_id() == Some(turn)
                    && p.raw_tool().as_str() == Some("hive_agents")
                    && p.arguments() == &json!({"limit":1}) =>
            {
                rpc.send(outgoing::tool_reply(
                    frame.raw_id(),
                    &json!({"agents":[]}),
                    true,
                ))?;
                allowed = true;
            }
            Some(ServerMethod::AntigravityPermission)
                if read_path.is_some()
                    && read_route.is_none()
                    && frame.is_request()
                    && p.turn_id() == Some(turn)
                    && p.raw().get("file").and_then(Value::as_str) == Some("note.txt") =>
            {
                // Only the previously prepared snapshot still contains the original marker.
                write_scratch(read_path.ok_or_else(Provider::acp_unverified)?, b"changed")?;
                read_route = Some(frame.raw_id().clone());
                rpc.send(outgoing::tool_reply(frame.raw_id(), &json!("accept"), true))?;
            }
            Some(ServerMethod::AntigravityPermissionSent)
                if !read_sent
                    && read_route.is_some()
                    && p.turn_id() == Some(turn)
                    && p.raw().get("route") == read_route.as_ref() =>
            {
                read_sent = true;
            }
            Some(ServerMethod::ItemCompleted)
                if p.turn_id() == Some(turn)
                    && p.raw().pointer("/item/type").and_then(Value::as_str)
                        == Some("dynamicToolCall")
                    && allowed => {}
            Some(ServerMethod::ItemCompleted) if p.turn_id() == Some(turn) => {
                role = p.text().as_str().is_some_and(|s| s.trim() == marker);
            }
            Some(ServerMethod::AntigravityUsage) if p.turn_id() == Some(turn) => {}
            Some(ServerMethod::TurnCompleted) if p.nested_turn_id() == Some(turn) => {
                return if p.raw().pointer("/turn/status").and_then(Value::as_str)
                    == Some("completed")
                    && allowed
                    && read_sent == read_path.is_some()
                    && role
                    && rpc.acp_denied_probe()
                {
                    Ok(())
                } else {
                    Err(Provider::acp_unverified())
                };
            }
            _ => return Err(Provider::acp_unverified()),
        }
    }
    Err(Error::provider_timeout(
        "Provider did not acknowledge the request in time.",
    ))
}
