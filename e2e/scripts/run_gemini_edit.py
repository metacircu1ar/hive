"""Verify a Git-tracked source edit by one Gemini agent using an independent Python checker."""
import argparse
import ast
import hashlib
import json
import secrets
import os
import stat
import sys

from e2e.live.scenario import Hosted, checked, options
from e2e.scripts.harness.cli import Cli
from release.cancellation import pause
from release.files import atomic_write_text
from release.process import run

SOURCE = """def factorial(n):
    if n < 0:
        raise ValueError("negative input")
    result = 1
    for i in range(2, n):
        result *= i
    return result
"""
FIXED = SOURCE.replace("range(2, n)", "range(2, n + 1)")
CHECK = """import math
from factorial import factorial
for i in range(21):
    if factorial(i) != math.factorial(i): raise ValueError(i)
try:
    factorial(-1)
except ValueError:
    pass
else:
    raise ValueError("negative argument accepted")
print("22 factorial checks passed")
"""


def regular(directory, name, maximum):
    fd = os.open(name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=directory)
    with os.fdopen(fd, "rb") as f:
        meta = os.fstat(fd)
        if not stat.S_ISREG(meta.st_mode) or meta.st_nlink != 1 or meta.st_size > maximum:
            raise ValueError("Unexpected workspace file type or size")
        contents = f.read(maximum + 1)
        if len(contents) > maximum:
            raise ValueError("Workspace file exceeded its size bound")
        return contents


class Edit(Hosted):
    def prepare(self):
        run(["git", "init", "-q", str(self.work)], check=True, timeout=10)
        atomic_write_text(self.work / "factorial.py", SOURCE)
        self.nonce = secrets.token_hex(16)
        self.proof = hashlib.sha256(self.nonce.encode()).hexdigest()
        self.check = CHECK + "\nimport hashlib\nfrom pathlib import Path\nprint(hashlib.sha256(Path('challenge').read_bytes()).hexdigest())\n"
        atomic_write_text(self.work / "check.py", self.check)
        atomic_write_text(self.work / "challenge", self.nonce)
        run(["git", "-C", str(self.work), "add", "factorial.py", "check.py", "challenge"], check=True, timeout=10)

    def execute(self):
        verify = Cli(self.cli.command, timeout=215)
        proof = verify("verify-antigravity", "--auth", "antigravity-main", "--capability",
                       "hosted-tools", "--live", "--model", self.args.model, "--effort", self.args.effort)
        if not proof["verified"] or not proof["cleanup_confirmed"]:
            raise RuntimeError("Hosted tools did not pass their live check")
        agent = self.spawn_task("coder",
            "Edit factorial.py in the logical Git workspace. Its loop omits n. Change only "
            "the upper bound of range from n to n + 1. Use the native file tools. "
            "Then actually run python3 -B check.py through mcp_hive_terminal. "
            "Call hive_complete with the resulting test count and digest after the command exits successfully.")["agent_id"]
        while True:
            status = self.cli("status", agent)["agent"]
            if status["task_outcome"] == "completed":
                break
            if (status["state"] in ("failed", "stopped", "terminated", "expired") or
                    (status["state"] == "idle" and status.get("last_finished_turn"))):
                raise RuntimeError(f"Gemini stopped before completing the edit ({status['state']})")
            pause(0.5)
        directory = os.open(self.work, os.O_DIRECTORY | os.O_NOFOLLOW | os.O_RDONLY)
        try:
            source = regular(directory, "factorial.py", 4096)
        finally:
            os.close(directory)
        if not self.shell_verified(status):
            raise RuntimeError("Missing a successful Gemini terminal result with the independent challenge digest")
        if ast.dump(ast.parse(source)) != ast.dump(ast.parse(FIXED)):
            raise ValueError("The repository does not contain the requested factorial edit")
        diff = run(["git", "-C", str(self.work), "diff", "--name-only"], check=True,
                   text=True, timeout=10)
        if diff.stdout.splitlines() != ["factorial.py"]:
            raise ValueError("Unexpected tracked changes")
        # Run only the checked syntax tree and our original test code in isolated Python.
        independent = run([sys.executable, "-I", "-S", "-B", "-c",
                           source.decode() + CHECK.replace("from factorial import factorial", "")],
                          text=True, check=True, timeout=10)
        return dict(agent=agent, model=self.args.model, effort=self.args.effort,
                    tracked_diff=diff.stdout.splitlines(), checker=independent.stdout.strip(),
                    sha256=hashlib.sha256(source).hexdigest(), agent_terminal_verified=True,
                    terminal_command="python3 -B check.py", challenge_sha256=self.proof)

    def shell_verified(self, agent):
        # Examine only the transcript of the owned session. Model text is not a
        # receipt. Require the actual terminal result for the checker invocation.
        transcript = (self.args.state_dir / "profiles" / agent["auth_generation"] /
                      "provider/.gemini/antigravity-cli/brain" / agent["thread_id"] /
                      ".system_generated/logs/transcript.jsonl")
        expected_step = None
        with transcript.open() as stream:
            for line in stream:
                row = json.loads(line)
                if expected_step == row.get("step_index") and row.get("type") == "GENERIC" and row.get("status") == "DONE" and not row.get("error"):
                    # The provider prefixes the tool result with timestamps.
                    _, _, payload = row.get("content", "").partition("\n{")
                    if payload:
                        try:
                            result = json.loads("{" + payload)
                        except json.JSONDecodeError:
                            result = {}
                        if (result.get("exit_code") == 0 and
                                result.get("stdout", "").splitlines() == ["22 factorial checks passed", self.proof]):
                            return True
                expected_step = None
                calls = row.get("tool_calls") or []
                if (row.get("type") == "PLANNER_RESPONSE" and len(calls) == 1 and
                        calls[0].get("name") == "mcp_hive_terminal" and
                        calls[0].get("args", {}).get("command") in ("python3 -B check.py", '"python3 -B check.py"')):
                    expected_step = row["step_index"] + 1
        return False


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    options(parser, cap=900)
    parser.add_argument("--model", default="gemini-4-hydrogen")
    parser.add_argument("--effort", default="low")
    args = parser.parse_args()
    checked(parser, args, label="gemini-edit", agents=1,
            models=dict(model=args.model, effort=args.effort), cap=900)
    roles = {"coder": dict(auth="antigravity-main", model=args.model, effort=args.effort,
                           sandbox="workspace-write", api_fallback=False)}
    Edit(args, label="gemini-edit", roles=roles, providers=("antigravity",)).run()
