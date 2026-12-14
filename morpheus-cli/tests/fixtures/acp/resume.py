#!/usr/bin/env python3
"""A strict stateful ACP peer. Non-ACP discovery probes exit without logging."""
import json
import os
import sys
import time

if sys.argv[1:2] != ["acp"]:
    sys.exit(1)

mode = os.environ["ACP_FIXTURE_MODE"]
active = None
created = 0


def send(**fields):
    print(json.dumps({"jsonrpc": "2.0", **fields}), flush=True)


def chunk(text):
    send(method="session/update", params={
        "sessionId": active,
        "update": {"sessionUpdate": "agent_message_chunk",
                   "content": {"type": "text", "text": text}},
    })


for line in sys.stdin:
    request = json.loads(line)
    with open(os.path.expanduser("~/acp.jsonl"), "a") as log:
        log.write(line)
    method = request["method"]
    params = request["params"]
    mid = request["id"]
    if method == "initialize":
        caps = {} if mode == "unsupported" else {"loadSession": True}
        send(id=mid, result={"protocolVersion": 1, "agentCapabilities": caps})
    elif method == "session/new":
        created += 1
        active = f"fresh-{created}"
        send(id=mid, result={"sessionId": active})
    elif method == "session/load":
        assert mode != "unsupported"
        if mode == "paused":
            deadline = time.monotonic() + 15
            while not os.path.exists("release-load"):
                assert time.monotonic() < deadline
                time.sleep(0.01)
        if mode == "failure":
            send(id=mid, error={"code": -32001, "message": "expired conversation"})
        elif mode == "disconnect":
            sys.exit(1)
        else:
            active = params["sessionId"]
            chunk("SERVER-HISTORY-ONLY")
            send(id=mid, result={})
    elif method == "session/prompt":
        assert active and params["sessionId"] == active
        text = params["prompt"][0]["text"]
        chunk("FIXTURE-ACK-" + text.split()[-1])
        send(id=mid, result={"stopReason": "end_turn"})
    elif method == "session/set_model":
        assert params["sessionId"] == active
        send(id=mid, result={})
    else:
        send(id=mid, error={"code": -32601, "message": method})
