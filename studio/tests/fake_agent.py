"""Minimal agent for runner tests: answers each instruction through An MCP.

It speaks MCP over stdio with only the standard library, so the test needs no
model and no client package. It keeps a session ID in its state directory to
show that the runner gives the same agent the same place to resume.
"""

import json
import os
import sys
import time
import uuid
from pathlib import Path


sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tests"))
from mcp_client import Mcp


def review_agent(mcp, wake, waiting):
    event = wake["events"][0]
    cursor = event["cursor"]
    kind = event["kind"]
    instruction = cursor if kind == "instruction" else None
    if "--draft-gate" in sys.argv:
        # Hold the first draft until the test posts the concurrent instruction.
        Path("drafting").touch()
        while not Path("release-draft").exists():
            time.sleep(.01)
        if "--receive" in sys.argv:
            received = mcp.tool("an_graph_wait", {"after": cursor, "timeout_seconds": 0})
            instruction = received["instruction_cursor"]
        else:
            instruction = None
    while True:
        plan = mcp.tool("an_plan_get", {})
        if kind == "done":
            mcp.tool("an_graph_say", {"text": "Delivered my note.", "purpose": "result", "delivery_cursor": cursor,
                                      "idempotency_key": f"delivery-{cursor}"})
            return
        if kind == "plan_approved":
            mcp.tool("an_graph_submit", {**{k: plan[k] for k in ("plan_id", "plan_revision", "digest", "base_revision", "nodes")},
                                         "idempotency_key": f"submit-{cursor}"})
            return
        if kind not in ("instruction", "instruction_received", "review_feedback"):
            return
        previous = plan.get("plan_revision", 0)
        if kind == "review_feedback" and plan.get("instruction_cursor_explicit"):
            instruction = plan["instruction_cursor"]
        receipt = mcp.tool("an_plan_propose", {"previous_plan_revision": previous, "base_revision": 0,
            **({"instruction_cursor": instruction} if instruction is not None else {}), "idempotency_key": f"draft-{cursor}",
            "steps": [], "nodes": [{"kind": "delivery", "id": "note", "inputs": {"note": {"input": "note.txt"}}, "outputs": []}],
            "routes": [{"operation": "publish", "source": {"input": "note.txt"}, "origin": "task-input:note.txt", "destination": "t"}]})
        if not waiting:
            return
        cursor = receipt["cursor"]
        while True:
            response = mcp.tool("an_graph_wait", {"after": cursor, "timeout_seconds": 1})
            kind = response["reason"]
            cursor = response["cursor"]
            if kind == "instruction_received":
                instruction = response["instruction_cursor"]
            if kind in ("plan_approved", "review_feedback", "instruction_received"):
                break
            time.sleep(.05)


def main():
    wake = json.load(sys.stdin)
    session_file = Path("session")
    if not session_file.exists():
        session_file.write_text(uuid.uuid4().hex[:8])
    session = session_file.read_text()
    if ("AN_TURN" in os.environ or "AN_SECRET_SHOULD_NOT_LEAK" in os.environ
            or not os.environ.get("AN_AGENT_TOKEN")):
        raise RuntimeError("Agent credential isolation failed")
    with open("wakes", "a") as log:
        log.write(json.dumps({"cursor": wake["cursor"],
                              "kinds": [e["kind"] for e in wake["events"]]}) + "\n")
    if os.environ.get("FAKE_AGENT_SLEEP"):
        time.sleep(float(os.environ["FAKE_AGENT_SLEEP"]))
    mcp = Mcp(wake["mcp_servers"]["an"])
    try:
        assert not any("control" in name for name in mcp.tools()), "controls leaked to agent"
        if "--review" in sys.argv:
            return review_agent(mcp, wake, "--wait" in sys.argv)
        for event in wake["events"]:
            if event["kind"] != "instruction":
                continue
            mcp.tool("an_graph_say", {
                "text": f"[{session}] 收到：{event['data']['text']}",
                "purpose": "progress",
                "reply_to": event["cursor"],
                "idempotency_key": f"reply-{event['cursor']}",
            })
    finally:
        mcp.close()


if __name__ == "__main__":
    main()
