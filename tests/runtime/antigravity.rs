//! The ACP process, its native hook helper and its hosted MCP server use real pipes.
//! All subscription and model observations in this module come from a deterministic peer.
use super::*;

const MODEL: &str = "gemini-4-hydrogen";
fn verify(h: &Harness, capability: &str) -> Value {
    h.call(json!({"op":"verify_antigravity","capability":capability,
        "auth":"gemini","live":true,"model":MODEL,"effort":"low"}))
}
fn spawn(h: &Harness, body: &str) -> Value {
    h.call(json!({"op":"spawn","role":"gemini","cwd":h.tmp.path(),"body":body}))
}
fn observations(h: &Harness) -> Vec<Value> {
    let path = h.tmp.path().join("mock-acp-observations.jsonl");
    fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}
fn wait_permitted(h: &Harness) {
    support::wait::wait_until(
        support::wait::TEST_TIMEOUT,
        support::wait::POLL_INTERVAL,
        "MCP permission granted",
        || {
            h.tmp
                .path()
                .join("mock-acp-permitted")
                .is_file()
                .then_some(())
        },
    );
}
fn redirect_held_tool(h: &Harness, id: &str) {
    let original = h.status(id);
    assert!(original.turn_id.is_some());
    let next =
        h.sent(json!({"op":"send","target":id,"mode":"redirect","body":"after cancellation"}));
    super::lifecycle::wait_completed_input(h, id, &next.message_id);
    assert_eq!(h.status(id).thread_id, original.thread_id);
    assert_eq!(
        fs::read_to_string(h.tmp.path().join("mock-acp-revoked")).unwrap(),
        "refused"
    );
    assert!(!h.tmp.path().join("mock-acp-failure").exists());
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "One isolated daemon follows the same conversation from proof through human approval, redirect, resume and proof expiration."
)]
fn permissions_and_tools_are_bound_to_the_verified_subscription_and_daemon() {
    let mut h = Harness::builder(Provider::Antigravity).build();
    h.start();
    let transport = h.ok(
        json!({"op":"verify_antigravity","capability":"transport","auth":"gemini","live":false}),
    );
    assert_eq!(transport["prompt_count"], 0);
    assert_eq!(transport["native_advertised"]["fork"], true);
    assert_eq!(
        spawn(&h, "before proof")["error"]["code"],
        "unsupported_provider"
    );
    let proof = verify(&h, "hosted-tools");
    assert_eq!(
        proof["verified"],
        true,
        "{proof} mock trace {}",
        fs::read_to_string(h.tmp.path().join("mock-acp-failure")).unwrap_or_default()
    );
    assert_eq!(proof["cleanup_confirmed"], true);
    let reads = verify(&h, "workspace-read");
    assert_eq!(
        reads["verified"],
        true,
        "{reads} mock trace {}",
        fs::read_to_string(h.tmp.path().join("mock-acp-failure")).unwrap_or_default()
    );
    let started = spawn(&h, "hello");
    let id = started["agent_id"]
        .as_str()
        .unwrap_or_else(|| panic!("{started}"));
    let idle = h.wait(id, |a| {
        a.state == "idle" && a.turn_id.is_none() || a.state == "failed"
    });
    assert_eq!(idle.state, "idle", "{:?}", idle.error);
    let sid = idle.thread_id.unwrap();
    fs::write(h.tmp.path().join("note.txt"), b"original").unwrap();
    let query = h.ok(json!({"op":"send","target":id,"body":"request-native-read"}));
    let approval = support::wait::wait_until(
        support::wait::TEST_TIMEOUT,
        support::wait::POLL_INTERVAL,
        "native read approval",
        || {
            let view = h.ok(json!({"op":"approvals"}));
            view["approvals"]
                .as_array()?
                .iter()
                .find(|a| a["native_delivery"] == "pending")
                .and_then(|a| a["id"].as_str())
                .map(str::to_owned)
        },
    );
    let response = h.ok(json!({"op":"respond","approval_id":approval,"action":"accept"}));
    assert!(response["message_id"].is_null());
    let message = query["message_id"].as_str().unwrap();
    h.wait(id, |a| {
        a.last_finished_turn
            .as_ref()
            .is_some_and(|f| f.message.as_deref() == Some(message))
    });
    let receipt = h.ok(json!({"op":"approval","approval_id":approval}));
    assert_eq!(receipt["approval"]["native_permission"]["delivery"], "sent");
    h.ok(json!({"op":"send","target":id,"body":"hold-hosted-permission"}));
    wait_permitted(&h);
    redirect_held_tool(&h, id);
    assert_eq!(
        h.call(json!({"op":"spawn","from_agent":id,"body":"branch"}))["error"]["code"],
        "unsupported_provider"
    );
    h.ok(json!({"op":"stop","target":id}));
    h.wait(id, |a| a.state == "stopped");
    let queued = h.sent(json!({"op":"send","target":id,"body":"after native option reset"}));
    h.resume_when_released(id);
    super::lifecycle::wait_completed_input(&h, id, &queued.message_id);
    assert_eq!(
        h.wait(id, |a| a.state == "idle").thread_id.as_deref(),
        Some(sid.as_str())
    );
    h.ok(json!({"op":"terminate","target":id}));
    h.shutdown();
    h.start();
    assert_eq!(
        spawn(&h, "expired proof")["error"]["code"],
        "unsupported_provider"
    );
    h.shutdown();
}

#[test]
fn a_failed_model_selection_or_policy_check_never_admits_a_spawn() {
    let mut h = Harness::builder(Provider::Antigravity)
        .scenario(json!({"observe":true,"ignore_selection":true}))
        .build();
    h.start();
    let refused = verify(&h, "hosted-tools");
    assert_eq!(
        refused["error"]["code"], "unsupported_provider",
        "{refused}"
    );
    let observed = observations(&h);
    assert!(observed.iter().any(|r| r["hosted"] == true));
    assert!(!observed.iter().any(|r| r["method"] == "session/prompt"));
    assert!(!h.tmp.path().join("mock-acp-failure").exists());
    assert_eq!(
        spawn(&h, "no fallback")["error"]["code"],
        "unsupported_provider"
    );
    h.shutdown();
}

#[test]
fn missing_or_refused_resume_never_opens_a_replacement_conversation() {
    for scenario in ["resume_refused", "missing_resume"] {
        let mut h = Harness::builder(Provider::Antigravity).build();
        h.start();
        assert_eq!(verify(&h, "hosted-tools")["verified"], true);
        let agent =
            h.spawned(json!({"op":"spawn","role":"gemini","cwd":h.tmp.path(),"body":"initial"}));
        let id = agent.agent_id.as_str();
        let sid = h.settled(id).thread_id.unwrap();
        h.ok(json!({"op":"stop","target":id}));
        h.wait(id, |a| a.state == "stopped");
        h.set_scenario(
            Provider::Antigravity,
            json!({"observe":true, (scenario):true}),
        );
        h.ok(json!({"op":"send","target":id,"body":"must not reach another session"}));
        h.resume_when_released(id);
        let failed = h.wait(id, |a| a.state == "failed");
        assert_eq!(failed.thread_id.as_deref(), Some(sid.as_str()));
        let observed = observations(&h);
        assert!(
            observed
                .iter()
                .any(|r| r["method"] == "session/new" && r["hosted"] == false)
        );
        assert!(!observed.iter().any(|r| r["method"] == "session/prompt"
            || (r["method"] == "session/new" && r["hosted"] == true)));
        let resumes: Vec<_> = observed
            .iter()
            .filter(|r| r["method"] == "session/resume")
            .collect();
        if scenario == "resume_refused" {
            assert_eq!(resumes.len(), 1);
            assert_eq!(resumes[0]["session"], sid);
        } else {
            assert!(resumes.is_empty());
        }
        assert!(!h.tmp.path().join("mock-acp-failure").exists());
        h.shutdown();
    }
}

#[cfg(feature = "comb")]
#[test]
fn redirect_rejects_an_outstanding_comb_request_before_native_cancel_acknowledgement() {
    use ::comb::service::auth::{Connection, ConnectionExt as _, Credential};
    use std::os::unix::net::UnixListener;
    let mut h = Harness::builder(Provider::Antigravity).build();
    let socket = h.tmp.path().join("held-comb.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let path = h.tmp.path().join("comb-client.json");
    Connection {
        format: hive_input::compatibility::Exact,
        socket,
        credential: Credential {
            comb_id: ::comb::values::CombId::generate(),
            id: ::comb::values::CredentialId::generate(),
            secret: "fixture".into(),
        },
    }
    .write(&path)
    .unwrap();
    h.edit_config(|config| config["comb"] = json!({"credential_file":path}));
    h.start();
    assert_eq!(verify(&h, "hosted-tools")["verified"], true);
    let agent =
        h.spawned(json!({"op":"spawn","role":"gemini","cwd":h.tmp.path(),"body":"hold-comb-call"}));
    wait_permitted(&h);
    // Acceptance at the Comb socket proves that Hive has already dispatched the MCP
    // request. Hold the connection open without sending a response across redirect.
    let held = support::wait::wait_until(
        support::wait::TEST_TIMEOUT,
        support::wait::POLL_INTERVAL,
        "Comb request in flight",
        || match listener.accept() {
            Ok((stream, _)) => Some(stream),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => None,
            Err(error) => panic!("{error}"),
        },
    );
    redirect_held_tool(&h, &agent.agent_id);
    drop(held);
    h.shutdown();
}

#[test]
fn wire_fork_and_private_credentials_are_insufficient_to_enable_capabilities() {
    let mut h = Harness::builder(Provider::Antigravity).build();
    h.start();
    for capability in ["steering", "fork", "credential-isolation"] {
        let refusal = h.call(
            json!({"op":"verify_antigravity","capability":capability,"auth":"gemini","live":false}),
        );
        assert_eq!(
            refusal["error"]["code"], "unsupported_provider",
            "{refusal}"
        );
    }
    for condition in ["signed_out", "wrong_tier"] {
        h.set_scenario(Provider::Antigravity, json!({(condition): true}));
        assert!(verify(&h, "hosted-tools")["error"].is_object());
        assert_eq!(
            spawn(&h, "no token fallback")["error"]["code"],
            "unsupported_provider"
        );
    }
    h.shutdown();
}

#[test]
fn native_coding_permissions_follow_the_spawn_sandbox() {
    let mut h = Harness::builder(Provider::Antigravity).build();
    let project = h.tmp.path().join("project");
    fs::create_dir(&project).unwrap();
    h.start();
    assert_eq!(verify(&h, "hosted-tools")["verified"], true);
    for mode in ["workspace-write", "full-access"] {
        let result = h.spawned(json!({"op":"spawn","role":"gemini","cwd":project,"sandbox":mode,"body":"check-native-coding"}));
        let agent = h.wait(&result.agent_id, |a| {
            a.state == "idle" || a.state == "failed"
        });
        assert_eq!(
            agent.state,
            "idle",
            "{mode}: {:?}, mock trace {}",
            agent.error,
            fs::read_to_string(h.tmp.path().join("mock-acp-failure")).unwrap_or_default()
        );
    }
    h.shutdown();
}

#[test]
fn terminal_command_reaps_after_redirect_and_after_daemon_loss() {
    check_reap("full-access", None);
}

#[test]
#[ignore = "requires real HIVE_NATIVE_CODEX; the Gemini provider is a mock"]
fn restricted_terminal_reaps_after_redirect_and_daemon_loss() {
    let runner = std::env::var_os("HIVE_NATIVE_CODEX").expect("HIVE_NATIVE_CODEX");
    check_reap("workspace-write", Some(&runner));
}

fn check_reap(mode: &str, runner: Option<&std::ffi::OsStr>) {
    use rustix::fs::{FlockOperation, flock};
    for lose_daemon in [false, true] {
        let mut h = Harness::builder(Provider::Antigravity).build();
        if let Some(runner) = runner {
            h.binary = runner.into();
        }
        let project = h.tmp.path().join("project");
        fs::create_dir(&project).unwrap();
        fs::write(project.join(".mcp.json"), b"existing fixture").unwrap();
        let lock = fs::File::create(project.join("terminal.lock")).unwrap();
        h.start();
        assert_eq!(verify(&h, "hosted-tools")["verified"], true);
        let agent = h.spawned(json!({"op":"spawn","role":"gemini","cwd":project,"sandbox":mode,"body":"hold-terminal-command"}));
        support::wait::wait_until(
            support::wait::TEST_TIMEOUT,
            support::wait::POLL_INTERVAL,
            "foreground terminal lock",
            || project.join("terminal-ready").exists().then_some(()),
        );
        assert_eq!(
            flock(&lock, FlockOperation::NonBlockingLockExclusive),
            Err(rustix::io::Errno::WOULDBLOCK)
        );
        if lose_daemon {
            let mut daemon = h.daemon.take().unwrap();
            daemon.kill().unwrap();
            daemon.wait().unwrap();
        } else {
            redirect_held_tool(&h, &agent.agent_id);
        }
        support::wait::wait_until(
            support::wait::TEST_TIMEOUT,
            support::wait::POLL_INTERVAL,
            "foreground process reaped",
            || match flock(&lock, FlockOperation::NonBlockingLockExclusive) {
                Ok(()) => Some(()),
                Err(rustix::io::Errno::WOULDBLOCK) => None,
                Err(error) => panic!("terminal lifetime observation failed: {error}"),
            },
        );
        if cfg!(target_os = "linux") && runner.is_some() {
            support::wait::wait_until(
                support::wait::TEST_TIMEOUT,
                support::wait::POLL_INTERVAL,
                "native helper removed its temporary mount targets",
                || {
                    let mut names = fs::read_dir(&project)
                        .unwrap()
                        .map(|entry| entry.unwrap().file_name())
                        .collect::<Vec<_>>();
                    names.sort();
                    (names == [".mcp.json", "terminal-ready", "terminal.lock"]).then_some(())
                },
            );
            assert_eq!(
                fs::read(project.join(".mcp.json")).unwrap(),
                b"existing fixture"
            );
        }
        if !lose_daemon {
            h.shutdown();
        }
    }
}
