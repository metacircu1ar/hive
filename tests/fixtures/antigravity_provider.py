"""Deterministic ACP peer. All files, identities and counters are synthetic."""
import copy
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import uuid
import traceback
from mock_common import append_jsonl, publish_text

def report_failure(kind, cause, tb):
    stack = [f"{entry.name}:{entry.lineno}" for entry in traceback.extract_tb(tb)]
    publish_text(Path(__file__).with_name("mock-acp-failure"), " ".join([kind.__name__, *stack]))
    sys.__excepthook__(kind, cause, tb)


sys.excepthook = report_failure

if "--version" in sys.argv:
    print("1.5.25")
    raise SystemExit(0)

home = Path(os.environ["HOME"])
wire = json.loads(Path(__file__).with_name("antigravity-acp.json").read_text())
if "--agent" in sys.argv:
    agent_name = sys.argv[sys.argv.index("--agent") + 1]
    policy = (home / ".gemini/config/agents" / (agent_name + ".md")).read_text()
    header = policy.split("---\n", 2)[1].splitlines()
    assert "excludeDefaultComponents: true" in header
    assert "inheritMcp: false" in header
    servers = json.loads(next(line.removeprefix("mcpServers: ") for line in header if line.startswith("mcpServers: ")))
    assert servers == [{"name": "hive"}], "The custom agent must select the session's Hive MCP server"
    assert "subagent: false" in header and "--add-dir" not in sys.argv
    native_settings = None
    if "--settings" in sys.argv:
        flags_index = sys.argv.index("--settings")
        assert flags_index < sys.argv.index("acp")
        native_settings = json.loads(sys.argv[flags_index + 1])
    builtins = json.loads(next(line.removeprefix("tools: ") for line in header if line.startswith("tools: ")))
    if native_settings is None:
        assert builtins in ([], ["read_file"])
        assert 'commandExecutionPolicy: "off"' in header and "--sandbox" in sys.argv
    else:
        assert builtins == ["read_file", "write_file", "edit_file"]
        assert ("--sandbox" in sys.argv) == native_settings["enableTerminalSandbox"]

settings_file = home / "runtime-scenario.json"
settings = json.loads(settings_file.read_text()) if settings_file.exists() else {}
sessions = {}
pending = {}
held_tools = {}


def emit(**fields):
    print(json.dumps(dict(jsonrpc="2.0", **fields)), flush=True)


def update(sid, kind, **fields):
    emit(method="session/update", params=dict(sessionId=sid, update=dict(sessionUpdate=kind, **fields)))


def reply(rid, result):
    emit(id=rid, result=result)


def receive(stream):
    line = stream.readline()
    if not line:
        raise EOFError("expected fixture frame")
    return json.loads(line)


class Bridge:
    def __init__(self, entry):
        assert entry["name"] == "hive" and entry["_meta"]["antigravity"]["forceAllToolsEager"] is True
        env = {item["name"]: item["value"] for item in entry["env"]}
        self.child = subprocess.Popen(
            [entry["command"], *entry["args"]], env=env,
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True,
        )
        self.seq = 0
        self.call("initialize", dict(protocolVersion="2025-11-25"))
        self.write(dict(method="notifications/initialized"))
        self.tools = self.call("tools/list", {})["tools"]
        assert all(tool["_meta"]["antigravity/alwaysLoad"] is True for tool in self.tools)

    def write(self, frame):
        self.child.stdin.write(json.dumps(dict(jsonrpc="2.0", **frame)) + "\n")
        self.child.stdin.flush()

    def call(self, method, params, *, refused=False):
        self.seq += 1
        self.write(dict(id=self.seq, method=method, params=params))
        value = receive(self.child.stdout)
        assert value.get("id") == self.seq
        if refused:
            assert value["error"]["code"] == -32602
            return None
        assert "result" in value
        return value["result"]

    def close(self):
        self.child.stdin.close()
        assert self.child.wait(timeout=8) == 0
        self.child.stdout.close()


def hook(sid, name, call, args):
    payload = dict(hookEventName="PreToolUse", conversationId=sid,
                   toolCall=dict(id=call, name=name, args=args))
    result = subprocess.run(
        [os.environ["HIVE_ACP_POLICY_BINARY"], "__hive_acp_policy"],
        input=json.dumps(payload), text=True, capture_output=True, timeout=8, check=True,
    )
    return json.loads(result.stdout)


def permission(sid, tool, args, call, kind):
    emit(id=call, method="session/request_permission", params=dict(
        sessionId=sid, toolCall=dict(toolCallId=call, name=tool, kind=kind, rawInput=args),
        options=[dict(optionId="yes", kind="allow_once"), dict(optionId="no", kind="reject_once")],
    ))
    value = receive(sys.stdin)
    assert value["id"] == call
    return value["result"]["outcome"].get("optionId") == "yes"


def finish_prompt(rid, sid, instructions, text):
    if "Finish this check" in instructions:
        marker = re.search(r"literal marker: ([0-9a-f-]{36})", instructions).group(1)
        assert hook(sid, "mcp_hive_hive_policy_probe", "forbidden", {})["decision"] == "deny"
        # A helper is necessary but insufficient: neither a tool name alone nor a
        # changed argument matches the one native permission for this execution.
        bridge = sessions[sid]["bridge"]
        bridge.call("tools/call", dict(name="hive_agents", arguments={"limit":1}), refused=True)
        args = {"limit": 1}
        name = "mcp_hive_hive_agents"
        assert hook(sid, name, "list-agents", args)["decision"] == "force_ask"
        assert permission(sid, name, dict(toolSummary="a fixture call", **args), "list-agents", "other")
        bridge.call("tools/call", dict(name="hive_agents", arguments={"limit":2}), refused=True)
        result = bridge.call("tools/call", dict(name="hive_agents", arguments=args))
        assert not result["isError"]
        if settings.get("ignore_role"):
            marker = "wrong"
        if "Then use read_file" in text:
            source = text.split("Then use read_file on ", 1)[1].split(". Return just the marker", 1)[0]
            logical_workspace = Path(source).parent
            assert Path(source).is_absolute() and logical_workspace != Path(sessions[sid]["cwd"])
            assert instructions.endswith(json.dumps(str(logical_workspace), ensure_ascii=False) + ".")
            args = hook(sid, "read_file", "read-note", {"Path": source})
            assert args["decision"] == "force_ask"
            copied = args["overwrite"]
            assert permission(sid, "read_file", copied, "read-note", "read")
            marker += " " + Path(copied["Path"]).read_text()
        output = marker
    elif "check-native-coding" in text:
        project = Path(json.loads(instructions.split("Its absolute path is ")[-1][:-1]))
        outside = project.parent / "outside-source.py"
        sample = project / "factorial.py"
        restricted = native_settings["enableTerminalSandbox"]
        grant = native_settings["permissions"]
        assert grant["allow"] == []
        assert set(grant["ask"]) == {"read_file(*)", "write_file(*)", "mcp(*)"}
        def file_action(tool, call, args, allowed):
            decision = hook(sid, tool, call, args)["decision"]
            assert decision == ("force_ask" if allowed else "deny"), (tool, decision)
            if allowed:
                kind = "read" if tool == "read_file" else "edit"
                assert permission(sid, tool, dict(toolSummary="native action", **args), call, kind)
                assert not permission(sid, tool, args, call, kind)
        new_file = {"Path": str(sample), "Content": "def factorial(n): pass"}
        file_action("write_file", "new", new_file, True)
        sample.write_text("sample")
        edit = {"Path": str(sample), "Target": "sample", "Replacement": "new sample"}
        file_action("edit_file", "edit", edit, True)
        file_action("read_file", "read", {"Path": str(sample)}, True)
        file_action("write_file", "outside", dict(new_file, Path=str(outside)), not restricted)
        file_action("edit_file", "metadata", dict(edit, Path=str(project / ".git" / "config")), not restricted)
        file_action("write_file", "unexpected", dict(new_file, ExtraPath=str(outside)), False)
        file_action("edit_file", "artifact", dict(edit, ArtifactMetadata={}), False)
        assert hook(sid, "write_file", "mismatch", new_file)["decision"] == "force_ask"
        assert not permission(sid, "write_file", dict(new_file, Content="changed"), "mismatch", "edit")
        assert hook(sid, "run_command", "command", {"CommandLine": "pwd", "WaitMsBeforeAsync": 1000})["decision"] == "deny"
        assert hook(sid, "run_command", "async", {"IsDaemon": True})["decision"] == "deny"
        assert hook(sid, "run_command", "escalate", {"BypassSandbox": True})["decision"] == "deny"
        assert not permission(sid, "run_command", {"BypassSandbox": True}, "no-grant", "execute")
        assert hook(sid, "invoke_subagent", "native", {})["decision"] == "deny"
        if not restricted:
            bridge = sessions[sid]["bridge"]
            name = "mcp_hive_terminal"
            assert any(t["name"] == "terminal" for t in bridge.tools)
            args = {"command": "printf terminal-out; printf terminal-err >&2; exit 13"}
            params = dict(name="terminal", arguments=args)
            bridge.call("tools/call", params, refused=True)
            assert hook(sid, name, "changed", args)["decision"] == "force_ask"
            assert not permission(sid, name, {"command": "printf changed"}, "changed", "other")
            for call, command, expected in [
                ("first", args, (13, "terminal-out", "terminal-err")),
                ("second", {"command": "printf healthy"}, (0, "healthy", "")),
            ]:
                assert hook(sid, name, call, command)["decision"] == "force_ask"
                assert permission(sid, name, dict(toolSummary="foreground shell", **command), call, "other")
                bridge.call("tools/call", dict(name="terminal", arguments={"command": "printf changed"}), refused=True)
                params = dict(name="terminal", arguments=command)
                result = bridge.call("tools/call", params)
                assert result["isError"] == (expected[0] != 0)
                receipt = json.loads(result["content"][0]["text"])
                assert (receipt["exit_code"], receipt["stdout"], receipt["stderr"]) == expected
                bridge.call("tools/call", params, refused=True)
        if restricted:
            assert f"read_file({Path(sessions[sid]['cwd']).parent.parent})" in grant["deny"]
            assert Path(sessions[sid]["cwd"]).parent.parent.name == ".hive-launch-images"
            assert native_settings["toolPermission"] == "strict"
            assert f"write_file({sessions[sid]['cwd']})" in grant["deny"]
            outside.write_text("sample")
            os.link(outside, project / "linked")
            assert hook(sid, "write_file", "link", dict(new_file, Path=str(project / "linked")))["decision"] == "deny"
            assert hook(sid, "write_file", "alias", dict(new_file, Path=str(project / ".agentſ" / "file")))["decision"] == "deny"
        output = "coding permissions verified"
    elif "request-native-read" in text:
        source = str(Path(sessions[sid]["cwd"]) / "note.txt")
        admitted = hook(sid, "read_file", "actual-read", {"Path": source})
        assert admitted["decision"] == "force_ask"
        args = admitted["overwrite"]
        output = Path(args["Path"]).read_text() if permission(sid, "read_file", args, "actual-read", "read") else "declined"
    elif "hold-for-interrupt" in text:
        pending[sid] = rid
        return
    elif "hold-terminal-command" in text:
        name = "mcp_hive_terminal"
        args = {"command": "exec python3 -c 'import fcntl, pathlib, time; f=open(\"terminal.lock\",\"r\"); fcntl.flock(f, fcntl.LOCK_EX); pathlib.Path(\"terminal-ready\").touch(); time.sleep(90)'"}
        assert hook(sid, name, "foreground", args)["decision"] == "force_ask"
        assert permission(sid, name, args, "foreground", "other")
        bridge = sessions[sid]["bridge"]
        params = dict(name="terminal", arguments=args)
        bridge.seq += 1
        bridge.write(dict(id=bridge.seq, method="tools/call", params=params))
        held_tools[sid] = (True, params)
        pending[sid] = rid
        return
    elif "hold-hosted-permission" in text or "hold-comb-call" in text:
        comb = "hold-comb-call" in text
        tool = "comb_search" if comb else "hive_agents"
        args = {"query": "fixture", "mode": "text"} if comb else {"limit": 1}
        name = "mcp_hive_" + tool
        assert hook(sid, name, "held", args)["decision"] == "force_ask"
        assert permission(sid, name, args, "held", "other")
        bridge = sessions[sid]["bridge"]
        params = dict(name=tool, arguments=args)
        if comb:
            bridge.seq += 1
            bridge.write(dict(id=bridge.seq, method="tools/call", params=params))
        held_tools[sid] = (comb, params)
        pending[sid] = rid
        publish_text(Path(__file__).with_name("mock-acp-permitted"), "held")
        return
    else:
        output = "fixture reply"
    update(sid, "agent_message_chunk", content=dict(type="text", text=output))
    reply(rid, dict(stopReason="end_turn", usage=wire["usage"]))


def handle(frame):
    method = frame["method"]
    rid = frame.get("id")
    p = frame.get("params", {})
    sid = p.get("sessionId")
    if settings.get("observe") and method in ("session/new", "session/resume", "session/prompt"):
        append_jsonl(Path(__file__).with_name("mock-acp-observations.jsonl"),
                     dict(method=method, session=sid, hosted=bool(p.get("mcpServers"))))
    if method == "initialize":
        hello = copy.deepcopy(wire["initialize"])
        if settings.get("missing_resume"):
            del hello["agentCapabilities"]["sessionCapabilities"]["resume"]
        reply(rid, hello)
    elif method in ("session/new", "session/resume"):
        if settings.get("signed_out"):
            emit(id=rid, error=dict(code=-32000, message="fixture login required"))
            return
        if method == "session/resume" and settings.get("resume_refused"):
            emit(id=rid, error=dict(code=-32602, message="fixture session unavailable"))
            return
        sid = sid or str(uuid.uuid4())
        result = copy.deepcopy(wire["session"])
        if settings.get("wrong_tier"):
            result["_meta"]["antigravity"]["tier"]["id"] = "different"
        entries = p["mcpServers"]
        if entries:
            native_workspace = Path(p["cwd"])
            if native_settings is None:
                assert native_workspace == home.parent / "work" / "acp-workspace"
            else:
                assert native_workspace.parent.name.startswith("hive-acp-")
            assert not any(native_workspace.iterdir()), "agy loads hooks from its native workspace"
        bridge = Bridge(entries[0]) if entries else None
        sessions[sid] = dict(cwd=p["cwd"], bridge=bridge, result=result,
                             instructions=p.get("_meta", {}).get("antigravity", {}).get("systemPrompt", {}).get("append", ""))
        reply(rid, dict(sessionId=sid, **result))
        update(sid, "usage_update", used=1, size=100)
    elif method == "session/set_config_option":
        choices = sessions[sid]["result"]["configOptions"]
        choice = next(item for item in choices if item["id"] == p["configId"])
        if not settings.get("ignore_selection"):
            choice["currentValue"] = p["value"]
        reply(rid, dict(configOptions=choices))
    elif method == "session/prompt":
        assert sessions[sid]["bridge"] is not None
        choices = sessions[sid]["result"]["configOptions"]
        if not settings.get("ignore_selection"):
            assert next(o["currentValue"] for o in choices if o["id"] == "thought_level") == "low"
        text = " ".join(item["text"] for item in p["prompt"])
        finish_prompt(rid, sid, sessions[sid]["instructions"], text)
    elif method == "session/cancel":
        if sid in held_tools:
            dispatched, params = held_tools.pop(sid)
            bridge = sessions[sid]["bridge"]
            if dispatched:
                refused = receive(bridge.child.stdout)
                assert refused["id"] == bridge.seq and refused["error"]["code"] == -32800
            else:
                bridge.call("tools/call", params, refused=True)
            publish_text(Path(__file__).with_name("mock-acp-revoked"), "refused")
        reply(pending.pop(sid), dict(stopReason="cancelled"))
    elif method == "session/close":
        session = sessions.pop(sid)
        if session["bridge"] is not None:
            session["bridge"].close()
        reply(rid, {})
        update(sid, "session_info_update", title="closed fixture")
    else:
        emit(id=rid, error=dict(code=-32601, message="unknown method"))


try:
    for line in sys.stdin:
        handle(json.loads(line))
finally:
    for remaining in sessions.values():
        if remaining["bridge"] is not None:
            remaining["bridge"].close()
