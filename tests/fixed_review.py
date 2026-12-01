"""Exercise fixed spool operations with Apple Container, the An MCP gateway and Chrome.

Use --interactive to make both review choices in the default browser. The fixture
grants its own task's individual transfer requests and uses a private registry.
"""
import argparse
import asyncio
import base64
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

from mcp import ClientSession, StdioServerParameters
from mcp.client.stdio import stdio_client

ROOT = Path(__file__).resolve().parents[1]
EXAMPLE = ROOT / "examples/markdown_review"
FIXTURES = EXAMPLE / "fixtures"


async def exercise(directory, interactive):
    env = {**os.environ, "AN_HOME": str(directory)}
    binary = str(ROOT / "target/debug/an")

    def cli(*args, body=None):
        raw = subprocess.check_output([binary, *args], input=json.dumps(body or {}),
                                      env=env, text=True).strip()
        try:
            return json.loads(raw)
        except ValueError:
            return raw

    url_file = directory / "review-url"
    cli("server", "register", "review", "--artifact-tool", "choose", "--",
        sys.executable, EXAMPLE / "review_app.py", *([] if interactive else [url_file]))
    spool = cli("register", "an-markdown-review:fixed-v3")
    task = cli("task", "new", "--spool", spool, "--allow-tool", "review/choose",
               "--input", FIXTURES / "original.md",
               "--input", FIXTURES / "conflict/reviews.json")["task"]
    env["AN_TURN"] = cli("permission", "begin", "--task", task)["turn"]
    graph = ["graph", "--task", task]

    def allow(req):
        cli("permission", "decide", "--task", task, "--request-id", req,
            "--decision", "once")

    async def wait_node(node):
        deadline = time.monotonic() + 150
        while time.monotonic() < deadline:
            activity = cli(*graph, "state")["activity"]
            for state in activity.values():
                assert state["status"] not in ("failed", "unknown"), state
            if activity[node]["status"] == "done":
                return activity[node]
            for request in cli(*graph, "requests"):
                allow(request["id"])
            await asyncio.sleep(.25)
        raise TimeoutError(node)

    revision = 0
    try:
        params = StdioServerParameters(command=binary, args=["mcp", "--task", task], env=env)
        async with stdio_client(params) as streams, ClientSession(*streams) as client:
            await client.initialize()

            async def tool(name, args):
                response = await client.call_tool(name, args)
                if response.isError:
                    raise ValueError(response.content[0].text)
                return json.loads(response.content[0].text)

            async def submit(*nodes, results=None, error=None):
                nonlocal revision
                args = {"base_revision": revision, "idempotency_key": f"step-{revision}",
                        "nodes": nodes}
                if results is not None:
                    args["mcp_results"] = results
                try:
                    receipt = await tool("an_graph_submit", args)
                except ValueError as exc:
                    assert error and error.lower() in str(exc).lower(), (error, exc)
                    assert cli(*graph, "view")["revision"] == revision
                    return
                assert error is None and receipt["status"] == "accepted", receipt
                revision = receipt["revision"]

            interface = (await tool("an_catalog", {}))["spools"][spool]
            assert set(interface["operations"]) == {"prepare", "finalize"}
            instance = (await tool("an_load", {"spool": spool}))["id"]
            choose = next(t.name for t in (await client.list_tools()).tools
                          if t.name.startswith("d_review_choose_"))
            for attempt, (selection, ending) in enumerate([("A", "lf"), ("B", "crlf")]):
                prep, final, delivery = (f"{key}-{attempt}" for key in ("prepare", "final", "delivery"))
                prepare = {"id": prep, "kind": "run", "spool": spool, "operation": "prepare",
                           "inputs": {"source": {"input": "original.md"}, "reviews": {"input": "reviews.json"}},
                           "outputs": ["candidates.json"]}
                if attempt == 0:
                    await submit({**prepare, "argv": ["/bin/true"]}, error="no argv")
                    await submit({**prepare, "outputs": ["preparation.txt"]}, error="undeclared")
                    await submit({**prepare, "after": [prep]}, error="cycle")
                    direct = await client.call_tool("an_run", {"instance": instance, "argv": ["/bin/true"]})
                    assert direct.isError
                review = f"review-{attempt}"
                review_node = {"id": review, "kind": "mcp_result", "tool": "review/choose",
                               "inputs": {"candidate": {"node": prep, "port": "candidates.json"}},
                               "outputs": ["result"]}
                await submit(prepare, review_node)
                prepared = await wait_node(prep)
                assert prepared["instance"] == instance
                print(f"{prep} completed on loaded instance", flush=True)
                waiting = cli(*graph, "state")["activity"][review]
                assert waiting["status"] == "waiting"
                review_args = {"an_source": prepared["run"], "an_graph_attempt": waiting["id"]}
                approval = await tool(choose, review_args)
                allow(approval["request_id"])
                task_call = asyncio.create_task(tool(choose, {**review_args, "_an_request_id": approval["request_id"]}))
                if not interactive:
                    deadline = time.monotonic() + 30
                    while not url_file.exists() and not task_call.done() and time.monotonic() < deadline:
                        await asyncio.sleep(.1)
                    if task_call.done():
                        await task_call
                    browser = await asyncio.create_subprocess_exec(
                        "node", ROOT / "tests/fixed_review_browser.cjs", url_file.read_text(), selection)
                    assert await browser.wait() == 0
                    url_file.unlink()
                receipt = await task_call
                finalize = {"id": final, "kind": "run", "spool": spool, "operation": "finalize",
                            "parameters": {"ending": ending}, "outputs": ["revised.md"],
                            "inputs": {"candidates": {"node": prep, "port": "candidates.json"},
                                       "decision": {"node": review, "port": "result"}}}
                await submit({**finalize, "parameters": {"ending": "other"}}, error="parameter choice")
                await submit({**finalize, "inputs": {**finalize["inputs"], "candidates":
                             {"node": prep, "port": "preparation.txt"}}}, error="unknown output")
                result = {"node": review, "attempt": waiting["id"], "artifact": receipt["artifact"]}
                await submit(results=[{**result, "attempt":"stale"}], error="Stale MCP result")
                if attempt:
                    await submit(results=[{**result,"artifact":previous_artifact}], error="another attempt")
                previous_artifact = receipt["artifact"]
                await submit(finalize, {"id": delivery, "kind": "delivery", "outputs": [],
                             "inputs": {"document": {"node": final, "port": "revised.md"}}})
                assert cli(*graph, "state")["activity"][final]["status"] == "queued"
                await submit(results=[result])
                state = await wait_node(delivery)
                assert (await wait_node(final))["instance"] == instance
                files = cli(*graph, "open", body={"delivery": state["delivery"]})["files"]
                data = files["document"]["revised.md"]
                output = base64.b64decode(data["data"] if isinstance(data, dict) else data)
                original = (FIXTURES / "original.md").read_text()
                edits = json.loads((FIXTURES / "conflict/reviews.json").read_text())
                expected = [original.replace(edit["before"], edit["after"]).replace(
                    "\n", "\r\n" if ending == "crlf" else "\n").encode() for edit in edits]
                assert output in expected if interactive else output == expected[attempt]
                evidence = {"node": final, "source": prep, "type": "audit"}
                allow(cli(*graph, "evidence", body=evidence)["request_id"])
                audit = cli(*graph, "evidence", body=evidence)
                assert set(audit) == {"preparation.txt"} and base64.b64decode(audit["preparation.txt"])
                print(f"{delivery} verified ({ending}), audit evidence readable", flush=True)
        completed = cli(*graph, "finish")
        assert completed["closed"] and not completed["cleanup_pending"]
        assert all(inst["status"] == "unloaded" for inst in cli("state", "--task", task)["instances"])
    finally:
        for inst in cli("state", "--task", task)["instances"]:
            if inst["status"] != "unloaded":
                cli("unload", "--task", task, "--instance", inst["id"])


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--interactive", action="store_true")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="an-fixed-review-") as folder:
        asyncio.run(exercise(Path(folder), args.interactive))
