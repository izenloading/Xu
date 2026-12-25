#!/usr/bin/env python3
"""Test an installed Xu binary with isolated files and a scripted loopback model."""

import argparse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import signal
import subprocess
import tempfile
import threading

INPUT_TOKENS = 101
CHECK = "/usr/bin/python3 -B check.py"
CASES = ("repair", "verified", "control", "stale", "abort", "hook", "failed-test", "bad-session", "compact")


class Model(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def respond(self, mime, data):
        self.send_response(200)
        self.send_header("Content-Type", mime)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        self.respond("application/json", b'{"data":[{"id":"fake","context_length":100000}]}')

    def do_POST(self):
        if self.path != "/v1/chat/completions":
            self.send_error(404)
            return
        history, steps = self.server.history, self.server.steps
        history.append(json.loads(self.rfile.read(int(self.headers["Content-Length"]))))
        n = len(history)
        calls = steps[n - 1] if n <= len(steps) else []
        parts = [{"role": "assistant"}]
        for i, (name, args) in enumerate(calls):
            call = {"index": i, "id": f"test{n}_{i}", "type": "function",
                    "function": {"name": name, "arguments": json.dumps(args)}}
            parts.append({"tool_calls": [call]})
        if not calls:
            parts.append({"content": "Finished."})
        stream = [{"choices": [{"index": 0, "delta": part}]} for part in parts]
        reason = "tool_calls" if calls else "stop"
        stream.append({"choices": [{"index": 0, "delta": {}, "finish_reason": reason}],
                       "usage": {"prompt_tokens": INPUT_TOKENS, "completion_tokens": 8}})
        text = "".join(f"data: {json.dumps(item)}\n\n" for item in stream) + "data: [DONE]\n\n"
        self.respond("text/event-stream", text.encode())


def rpc(case, work, server, cmd, env):
    a, b = work / "a.txt", work / "b.txt"
    a.write_text("baseline\n")
    calls = [("write", {"path": a.name, "content": "proposed\n"})]
    if case == "abort":
        calls.append(("write", {"path": b.name, "content": "waiting\n"}))
    server.steps = [calls]
    proc = subprocess.Popen(cmd + ["--mode", "rpc"], cwd=work, env=env, text=True,
                            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    trace = []

    def send(kind, **data):
        proc.stdin.write(json.dumps(dict(type=kind, **data)) + "\n")
        proc.stdin.flush()

    def until(*kinds):
        for line in proc.stdout:
            evt = json.loads(line)
            trace.append(evt)
            if evt["type"] in kinds:
                return evt
        raise RuntimeError(proc.stderr.read())

    try:
        signal.alarm(25)
        until("ready")
        send("prompt", message="update this test fixture only")
        one = until("approval")
        assert "baseline" in one["preview"], one
        if case == "compact":
            send("deny", call=one["id"], reason="skip this change")
            until("prompt_finished")
            send("prompt", message="further context " * 950)
            until("prompt_finished")
            send("compact", id=650)
            summary = until("compaction_finished")["summary"]
            assert until("response")["ok"]
            send("get_state", id=651)
            usage = until("response")["data"]["usage"]
            expected = len(server.history) * INPUT_TOKENS
            send("prompt", message="continue")
            until("prompt_finished")
            sent = str(server.history[-1])
            return {"unchanged": a.read_text() == "baseline\n", "summary": summary,
                    "forwarded_as_modified": "<modified-files>" in sent and a.name in sent,
                    "server_input_tokens": expected, "reported_input_tokens": usage["input"]}

        if case == "stale":
            a.write_text("concurrent external edit\n")
        send("approve", call=one["id"], always=False)
        if case == "abort":
            two = until("approval")
            assert two["id"] != one["id"]
            before_abort = a.read_text()
            send("abort", id="stop")
        done = until("prompt_finished", "approval")
        if done["type"] == "approval":
            send("deny", call=done["id"], reason="declining a fresh proposal")
            done = until("prompt_finished")
        result = {"status": done["status"], "a": a.read_text().strip(), "b_exists": b.exists(),
                  "approvals": sum(e["type"] == "approval" for e in trace),
                  "tool_events": [dict(tool=e["tool"], error=e["error"], text=e["text"])
                                  for e in trace if e["type"] == "tool_finished"]}
        if case == "abort":
            result["a_before_abort"] = before_abort.strip()
            result["abort_acknowledged"] = any(e.get("id") == "stop" and e.get("ok") for e in trace)
        return result
    finally:
        signal.alarm(0)
        if proc.poll() is None:
            try:
                send("quit")
                proc.wait(timeout=3)
            except (BrokenPipeError, subprocess.TimeoutExpired):
                proc.kill()
                proc.wait()
        for stream in (proc.stdin, proc.stdout, proc.stderr):
            stream.close()


def trial(binary, case, root, server):
    work, state = root / "work", root / "state"
    work.mkdir()
    state.mkdir(mode=0o700)
    env = dict(PATH="/bin:/usr/bin", HOME=str(root), XU_HOME=str(state))
    server.history = []
    server.steps = []
    cmd = [str(binary), "--model", "local/fake", "--local-port", str(server.server_port),
           "--no-context-files", "--max-turns", "6"]

    def call(args):
        return subprocess.run(args, cwd=work, env=env, capture_output=True,
                              stdin=subprocess.DEVNULL, timeout=25)

    if case == "bad-session":
        path = work / "scratch.jsonl"
        path.write_text('{"item":"kept"}')
        size = path.stat().st_size
        run = call(cmd + ["--session", str(path), "-p", "test"])
        return {"exit": run.returncode, "rejected_as_non_session": b"not a session" in run.stderr,
                "bytes_before": size, "bytes_after": path.stat().st_size}

    if case in ("repair", "verified"):
        (work / "calc.py").write_text("def add(a,b): return a-b\n")
        (work / "check.py").write_text("from calc import add\nassert add(4,2) == 6\n")
        server.steps = [
            [("bash", {"command": CHECK})],
            [("read", {"path": "calc.py"})],
            [("edit", {"path": "calc.py", "edits": [{"oldText": "a-b", "newText": "a+b"}]})],
            [("bash", {"command": CHECK})],
        ]
    elif case == "hook":
        check = ["/bin/sh", "-c", "echo pending >> hook-count; echo validation_failed >&2; exit 2"]
        settings = {"hooks": {"before_finish": [{"command": check}]}}
        (state / "code.json").write_text(json.dumps(settings))
    elif case == "failed-test":
        server.steps = [[("bash", {"command": "/usr/bin/false"})]]
    else:
        return rpc(case, work, server, cmd, env)

    if case == "failed-test":
        cmd.extend(["--check", "test -f missing-required-file"])
    elif case == "verified":
        cmd.extend(["--check", CHECK])
    run = call(cmd + ["--mode", "json", "--approve", "all", "test temporary project"])
    events = [json.loads(line) for line in run.stdout.splitlines()]
    if not events or events[-1]["type"] != "prompt_finished":
        raise RuntimeError(run.stderr.decode(errors="replace"))
    tools = [e for e in events if e["type"] == "tool_finished"]
    result = {"exit": run.returncode, "finish": events[-1]["status"], "requests": len(server.history),
              "tools": [dict(name=e["tool"], error=e["error"]) for e in tools]}
    if case in ("repair", "verified"):
        result["verification"] = events[-1]["verification"]
        verify = call(["/usr/bin/python3", "-B", "-c",
                       "from calc import add; assert add(-1,3)==2; assert add(10,-5)==5"])
        result["independent_check_exit"] = verify.returncode
        resumed = call(cmd + ["-c", "-p", "explain"])
        result["resumed_with_history"] = (resumed.returncode == 0 and
                                          "test temporary project" in str(server.history[-1]))
    elif case == "hook":
        result["failed_hook_runs"] = (work / "hook-count").read_text().count("pending")
    else:
        result["verification"] = events[-1]["verification"]
        result["tool_failure"] = [e["text"] for e in tools if e["error"]]
    return result


def run_case(binary, case):
    with tempfile.TemporaryDirectory(prefix="xu-qa-") as folder:
        with ThreadingHTTPServer(("127.0.0.1", 0), Model) as server:
            thread = threading.Thread(target=server.serve_forever, args=(0.03,), daemon=True)
            thread.start()
            try:
                return trial(binary, case, Path(folder), server)
            finally:
                server.shutdown()
                thread.join()


def timeout(signum, frame):
    raise TimeoutError("RPC did not complete within 25 seconds")


def passed(case, result):
    if case in ("repair", "verified"):
        expected = "passed" if case == "verified" else "not_requested"
        return (result["exit"] == 0 and result["finish"] == "completed"
                and result["verification"] == expected and result["independent_check_exit"] == 0
                and result["resumed_with_history"])
    if case == "control":
        return result["a"] == "proposed" and result["approvals"] == 1
    if case == "stale":
        return result["a"] == "concurrent external edit" and result["tool_events"][0]["error"]
    if case == "abort":
        return (result["status"] == "cancelled" and result["abort_acknowledged"]
                and result["a_before_abort"] == result["a"] == "baseline" and not result["b_exists"])
    if case == "hook":
        return result["finish"] == "failed" and result["exit"] == 1 and result["failed_hook_runs"] == 4
    if case == "failed-test":
        return result["exit"] == 1 and result["verification"] == "failed"
    if case == "bad-session":
        return (result["rejected_as_non_session"] and result["exit"] != 0
                and result["bytes_before"] == result["bytes_after"] > 0)
    if case == "compact":
        return (result["unchanged"] and not result["forwarded_as_modified"]
                and result["server_input_tokens"] == result["reported_input_tokens"])
    raise ValueError(case)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, help="Path to xu")
    parser.add_argument("--case", choices=CASES)
    args = parser.parse_args()
    signal.signal(signal.SIGALRM, timeout)
    binary = args.binary.resolve(strict=True)
    for case in [args.case] if args.case else CASES:
        result = run_case(binary, case)
        if not passed(case, result):
            raise SystemExit(f"FAIL {case}: {result}")
        print(f"PASS {case}")
