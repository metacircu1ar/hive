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
    assert 'commandExecutionPolicy: "off"' in header and "subagent: false" in header
    builtins = json.loads(next(line.removeprefix("tools: ") for line in header if line.startswith("tools: ")))
    assert builtins in ([], ["read_file"]), "Only native builtins belong in agy's static tool registry"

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
    elif "request-native-read" in text:
        source = str(Path(sessions[sid]["cwd"]) / "note.txt")
        admitted = hook(sid, "read_file", "actual-read", {"Path": source})
        assert admitted["decision"] == "force_ask"
        args = admitted["overwrite"]
        output = Path(args["Path"]).read_text() if permission(sid, "read_file", args, "actual-read", "read") else "declined"
    elif "hold-for-interrupt" in text:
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
            assert native_workspace == home.parent / "work" / "acp-workspace"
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
