#!/usr/bin/env python3
"""Stands in for `claude -p`. The user's message picks what a turn does, and
FAKE_COMPACT how the compactor answers. Each call is recorded in $FAKE_LOG."""

import json
import os
import signal
import subprocess
import sys
import time

args = sys.argv[1:]
stdin = sys.stdin.read()


def option(name):
    return args[args.index(name) + 1] if name in args else None


def record(**more):
    folder = os.environ.get("FAKE_LOG")
    if folder:
        path = os.path.join(folder, f"{time.time_ns()}-{os.getpid()}.json")
        entry = dict(args=args, stdin=stdin, cwd=os.getcwd(), pid=os.getpid(), **more)
        with open(path + ".tmp", "w") as file:
            json.dump(entry, file)
        os.rename(path + ".tmp", path)


def emit(event):
    print(json.dumps(event), flush=True)


def compact():
    record(kind="compact")
    mode = os.environ.get("FAKE_COMPACT", "good")
    if mode == "crash":
        sys.exit("fake: no network")
    source = stdin.split("<input>\n", 1)[1].split("\n</input>", 1)[0]
    text = {
        "good": "sum(" + " ".join(source.split())[:200] + ")",
        "long": "x" * 900,
        "empty": "",
        "error": "Invalid API key",
    }[mode]
    emit({"type": "result", "subtype": "success", "is_error": mode == "error", "result": text})


def stream(event, parent=None):
    emit({"type": "stream_event", "event": event, "parent_tool_use_id": parent})


def say(text, pause=0.0, parent=None):
    stream({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}, parent)
    for word in text.split(" "):
        delta = {"type": "text_delta", "text": word if word == text.split(" ")[0] else " " + word}
        stream({"type": "content_block_delta", "index": 0, "delta": delta}, parent)
        time.sleep(pause)
    block(parent, type="text", text=text)


def block(parent=None, **content):
    emit({"type": "assistant", "message": {"content": [content]}, "parent_tool_use_id": parent})


def result_of(call, text, parent=None):
    content = [{"type": "tool_result", "tool_use_id": call, "content": text}]
    emit({"type": "user", "message": {"role": "user", "content": content}, "parent_tool_use_id": parent})


def ask_memory(calls):
    server = json.loads(option("--mcp-config"))["mcpServers"]["metaphid"]
    requests = [("initialize", {"protocolVersion": "2025-06-18"}), ("tools/list", {})]
    requests += [("tools/call", {"name": name, "arguments": arguments}) for name, arguments in calls]
    lines = [{"jsonrpc": "2.0", "id": n, "method": m, "params": p} for n, (m, p) in enumerate(requests)]
    lines.insert(1, {"jsonrpc": "2.0", "method": "notifications/initialized"})
    output = subprocess.run(
        [server["command"], *server["args"]],
        env={"PATH": os.environ["PATH"], **server["env"]},
        input="".join(json.dumps(line) + "\n" for line in lines),
        capture_output=True, text=True, check=True,
    ).stdout
    return [json.loads(line) for line in output.splitlines()]


def turn():
    with open(option("--append-system-prompt-file")) as file:
        system = file.read()
        mode = os.fstat(file.fileno()).st_mode & 0o777
    message = stdin.rsplit("The user's new message:\n\n", 1)[1]
    record(kind="turn", system=system, prompt_mode=mode, message=message,
           auto_memory=os.environ.get("CLAUDE_CODE_DISABLE_AUTO_MEMORY"))
    emit({"type": "system", "subtype": "init", "tools": ["Bash"]})
    word = message.split()[0]
    error = False
    if word == "tools":
        stream({"type": "content_block_delta", "index": 0,
                "delta": {"type": "thinking_delta", "thinking": "secret thought"}})
        block(type="thinking", thinking="secret thought")
        say("Let me look.", 0.02)
        print("a line that is not JSON", flush=True)
        block(type="tool_use", id="t1", name="Bash", input={"command": "ls -la", "description": "List"})
        result_of("t1", "\n".join(f"file{n}.txt" for n in range(8)))
        block(type="tool_use", id="t2", name="mcp__metaphid__zoom", input={"id": 0, "n": 1})
        result_of("t2", "secret zoom")
        block(type="tool_use", id="t3", name="Task", input={"prompt": "help"})
        say("secret subagent", parent="t3")
        result_of("t3", "subagent report")
        say("There are 8 files.", 0.02)
    elif word == "memory":
        calls = json.loads(message.split(" ", 1)[1])
        say(json.dumps(ask_memory(calls)))
    elif word == "hang":
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
        helper = subprocess.Popen(["sleep", "300"])
        record(kind="hang", helper=helper.pid)
        say("I am starting", 0.02)
        stream({"type": "content_block_delta", "index": 0,
                "delta": {"type": "text_delta", "text": "half a reply"}})
        time.sleep(300)
    elif word == "slow":
        say(" ".join(f"word{n}" for n in range(30)), 0.05)
    elif word == "crash":
        say("before the crash")
        sys.exit("fake: it broke")
    elif word == "big":
        block(type="tool_use", id="t1", name="Read", input={"file_path": "/big"})
        result_of("t1", "z" * int(message.split()[1]))
        say("read it")
    elif word == "fail":
        error = True
    else:
        say(f"You said: {message}")
    usage = {"input_tokens": 1, "cache_read_input_tokens": 2, "cache_creation_input_tokens": 3, "output_tokens": 4}
    emit({"type": "result", "subtype": "success", "is_error": error,
          "result": "You have hit your limit" if error else "ok", "usage": usage, "total_cost_usd": 0.25})


compact() if option("--output-format") == "json" else turn()
