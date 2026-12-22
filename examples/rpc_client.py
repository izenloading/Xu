#!/usr/bin/env python3
"""Inspect the host protocol or ask a question with read tools. Uses only the standard library."""

import argparse
import json
import subprocess
import sys


def run(opts):
    command = [opts.binary, "--mode", "rpc", "--no-session", "--no-context-files",
               "--tools", "read,grep,find,ls", "--max-turns", "8"]
    if opts.model:
        command.extend(["--model", opts.model])
    else:
        # A known catalog provider can enter the ready state even before login.
        command.extend(["--provider", "openai"])
    process = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                               text=True, encoding="utf-8")
    sequence = 0

    def send(kind, **fields):
        nonlocal sequence
        sequence += 1
        payload = dict(id=sequence, type=kind, protocol_version=1, **fields)
        process.stdin.write(json.dumps(payload) + "\n")
        process.stdin.flush()
        return sequence

    def receive():
        line = process.stdout.readline()
        if not line:
            raise RuntimeError("Agent closed the RPC stream")
        item = json.loads(line)
        if item["type"] == "response" and not item["ok"]:
            raise RuntimeError(item["error"])
        return item

    try:
        ready = receive()
        if ready["type"] != "ready" or ready.get("protocol_version") != 1:
            raise RuntimeError("Expected Xu RPC v1")
        if "approvals" not in ready["capabilities"]:
            raise RuntimeError("Approval events are required")
        if opts.prompt:
            send("prompt", message=opts.prompt)
        else:
            state_id = send("get_state")
        success = True
        while True:
            event = receive()
            kind = event["type"]
            if kind == "approval":
                send("deny", call=event["id"], reason="This example never approves changes.")
            elif kind == "text":
                # JSON escaping prevents terminal controls in untrusted text.
                print(json.dumps({"delta": event["delta"]}), flush=True)
            elif kind == "prompt_finished":
                print(json.dumps(event))
                success = event["status"] == "completed"
                break
            elif not opts.prompt and kind == "response" and event["id"] == state_id:
                state = event["data"]
                print(json.dumps({"protocol_version": ready["protocol_version"],
                                  "agent_version": ready["agent_version"],
                                  "model": state["model"], "approve": state["approve"]}))
                break
        quit_id = send("quit")
        while True:
            event = receive()
            if event["type"] == "response" and event["id"] == quit_id:
                break
        return 0 if process.wait(timeout=5) == 0 and success else 1
    finally:
        # EOF cancels an in-progress turn and lets the agent reap its subprocesses.
        process.stdin.close()
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()
        process.stdout.close()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", default="xu")
    parser.add_argument("--model")
    parser.add_argument("--prompt")
    options = parser.parse_args()
    if options.prompt and not options.model:
        parser.error("Pass --model provider/id when submitting a task")
    try:
        sys.exit(run(options))
    except (RuntimeError, OSError, ValueError) as error:
        sys.exit(ascii(str(error)))
