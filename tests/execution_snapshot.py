"""Exercise a scoped snapshot on the workspace inbox case's registered material."""
import json
import sqlite3

from mcp_client import Mcp
from provenance_host import ROOT, content, version


def check_snapshot(worker, primary, role, source, receipt_text):
    # Publication is denied by this workspace. Its settled attempt can be retried.
    def delivery(name):
        return {"id": name, "kind": "delivery", "inputs": {"doc": {"node": "write", "port": "proposal.md"}},
                "outputs": []}

    worker.submit("inspect-failure", [delivery("inspect")])
    state = worker.graph("state")
    attempt = state["activity"]["inspect"]
    assert attempt["status"] == "failed", attempt
    selection = dict(cursor=state["cursor"], node="inspect", source=source)
    worker.provenance("freeze-execution", **{**selection, "source": {**source, "version": 2}},
                      denied="Block unavailable")
    ref = worker.provenance("freeze-execution", **selection)
    assert worker.provenance("freeze-execution", **selection) == ref

    def grant(snapshot, denied=None):
        return worker.provenance("grant", target=primary.task,
                                 rights=[{"right": "inspect_snapshot", **snapshot}], denied=denied)

    private = worker.provenance("freeze-execution", **{**selection, "source": {**source, "block": "internal"}})
    grant(private, denied="Denied by workspace flow policy")
    right = {"right": "inspect_snapshot", **ref}
    ordinary = worker.provenance("grant", target=worker.task, rights=[right])
    worker.provenance("delegate-snapshot", token=ordinary["token"], **ref, denied="delegation required")
    parent = worker.provenance("grant", target=worker.task, rights=[right], delegate_snapshot=True)

    def connect(credential):
        return Mcp({"command": str(ROOT / "target/debug/an"),
                    "args": ["mcp", "--harness", "acceptance", "--session", "writer"],
                    "env": {**worker.env, "AN_TURN": "", "AN_AGENT_TOKEN": "",
                            "AN_PROVENANCE_TOKEN": credential["token"]}})

    worker.provenance("delegate-snapshot", token=parent["token"], **private, denied="outside authority")
    for extra in ({"target": primary.task}, {"expires": "later"}, {"parent": ordinary["grant"]}):
        worker.provenance("delegate-snapshot", token=parent["token"], **ref, **extra, denied="unknown field")
    issuer = connect(parent)
    try:
        sibling = issuer.tool("an_provenance", {"action": "delegate-snapshot", "payload": ref})
        child = issuer.tool("an_provenance", {"action": "delegate-snapshot", "payload": ref})
    finally:
        issuer.close()
    delegate = connect(child)
    try:
        request = {"action": "read-execution", "payload": ref}
        assert delegate.tool("an_provenance", request)["text"] == receipt_text
        with sqlite3.connect(worker.env["AN_HOME"] + "/registry.sqlite3") as db:
            def record(kind, key):
                body, = db.execute("SELECT body FROM objects WHERE kind=? AND id=?", (kind, key)).fetchone()
                return json.loads(body)

            issued = record("provenance_grant", child["grant"])
            assert issued["snapshot_parent"] == parent["grant"]
            assert issued["issuer"] == "agent:" + parent["grant"]
            reads = db.execute("SELECT body FROM objects WHERE kind='snapshot_read' AND json_extract(body,'$.grant')=?",
                               (child["grant"],)).fetchall()
            receipt, = [json.loads(row[0]) for row in reads]
            assert receipt["schema_version"] == 2
            assert receipt["status"] == "response_prepared"
            assert receipt["operation"] == "read" and receipt["representation"] == "text"
            assert receipt["returned_blocks"] == [source]
            assert "provided_at" not in receipt
            assert receipt["actor"] == "agent:" + child["grant"]
            assert receipt["snapshot"] == ref["snapshot"] and receipt["task"] == worker.task
        queries = [
            ("read-execution", ref),
            ("search-execution", {**ref, "query": "Friday"}),
            ("search-execution", {**ref, "query": "private-marker-8427"}),
            ("search-execution", {**ref, "query": "absent marker"}),
            ("sources-execution", ref),
        ]

        def responses():
            return [delegate.tool("an_provenance", {"action": action, "payload": payload})
                    for action, payload in queries]

        before = responses()
        assert before[0]["text"] == receipt_text
        assert before[1:] == [{"blocks": [source]}, {"blocks": []}, {"blocks": []},
                              {"blocks": [source], "edges": []}]
        with sqlite3.connect(worker.env["AN_HOME"] + "/registry.sqlite3") as db:
            rows = db.execute("SELECT body FROM objects WHERE kind='snapshot_read' AND json_extract(body,'$.grant')=?",
                              (child["grant"],)).fetchall()
            audit = [json.loads(row[0]) for row in rows]
            searches = [row for row in audit if row["operation"] == "search"]
            assert len(searches) == 3
            assert sum(row["returned_blocks"] == [] for row in searches) == 2
            assert all(row["representation"] == "references" for row in searches)
            assert all("query" not in row and "text" not in row for row in audit)
            sources = [row for row in audit if row["operation"] == "sources"]
            assert len(sources) == 1 and sources[0]["returned_blocks"] == [source]
        worker.submit("snapshot-visibility", [delivery("new-review")], retry=["inspect"])
        assert worker.graph("state")["activity"]["inspect"]["id"] != attempt["id"]
        assert responses() == before
        worker.provenance("delegate-snapshot", token=child["token"], **ref, denied="delegation required")
        primary.provenance("revoke", grant=child["grant"], denied="Outside authority")
        worker.provenance("revoke", grant=child["grant"])
        for action, payload in queries:
            try:
                delegate.tool("an_provenance", {"action": action, "payload": payload})
            except RuntimeError as error:
                assert "Inactive delegation" in str(error)
            else:
                raise AssertionError(f"revoked child retained access to {action}")
        for credential in (sibling, parent):
            view = worker.provenance("read-execution", token=credential["token"], **ref)
            assert view["text"] == receipt_text
        worker.provenance("revoke", grant=parent["grant"])
        worker.provenance("read-execution", token=sibling["token"], **ref, denied="Inactive delegation")
    finally:
        delegate.close()
    reader = grant(ref)
    client = Mcp({"command": str(ROOT / "target/debug/an"), "args": ["mcp", *role],
                  "env": {**primary.env, "AN_TURN": "", "AN_AGENT_TOKEN": "",
                          "AN_PROVENANCE_TOKEN": reader["token"]}})
    try:
        def read():
            return client.tool("an_provenance", {"action": "read-execution", "payload": ref})

        before = read()
        assert before == {"workspace": before["workspace"], "task": worker.task, "cursor": state["cursor"],
                          "revision": state["revision"], "node": "inspect", "attempt": attempt["id"],
                          "status": "failed", "source": source, "text": receipt_text}
        worker.submit("inspect-again", [delivery("later")], retry=["inspect"])
        assert worker.graph("state")["activity"]["inspect"]["id"] != before["attempt"]
        assert read() == before
        primary.provenance("freeze-execution", token=reader["token"], **selection, denied="Controller required")
        primary.provenance("commit", token=reader["token"], idempotency_key="mutate-source",
                           versions=[version("schedule", [content("proposal", "changed")], expected=1)],
                           denied="outside authority")
        primary.provenance("read-execution", token=reader["token"], **private, denied="outside authority")
        primary.provenance("read-execution", token=reader["token"], **ref, text="altered", denied="unknown field")
        primary.provenance("history", token=reader["token"], cursor=state["cursor"], denied="outside authority")
        worker.provenance("commit", idempotency_key="inspection-report", versions=[
            version("inspection-report", [content("quotation", before["text"], source=before["source"])])
        ])
        worker.provenance("revoke", grant=reader["grant"])
        primary.provenance("read-execution", token=reader["token"], **ref, denied="Inactive delegation")
    finally:
        client.close()
