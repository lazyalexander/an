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
        receipt, = [row for row in worker.provenance("audit-execution", **ref)["receipts"]
                if row["grant"] == child["grant"]]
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
        audit = [row for row in worker.provenance("audit-execution", **ref)["receipts"]
                 if row["grant"] == child["grant"]]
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
        worker.provenance("audit-execution", token=child["token"], **ref, denied="Controller required")
        primary.provenance("audit-execution", **ref, denied="outside authority")
        worker.provenance("revoke", grant=child["grant"])
        for action, payload in queries:
            try:
                delegate.tool("an_provenance", {"action": action, "payload": payload})
            except RuntimeError as error:
                assert "Inactive delegation" in str(error)
            else:
                raise AssertionError(f"revoked child retained access to {action}")
        assert worker.provenance("audit-execution", **ref)["receipts"]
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
        check_collection(worker, primary, source, receipt_text)
        worker.provenance("revoke", grant=reader["grant"])
        primary.provenance("read-execution", token=reader["token"], **ref, denied="Inactive delegation")
    finally:
        client.close()


def check_collection(worker, primary, source, receipt_text):
    # A collection freezes both authorized blocks and only their internal edge.
    report = {"artifact": "inspection-report", "version": 1, "block": "quotation"}
    position = worker.graph("state")
    bundle_selection = dict(cursor=position["cursor"], node="inspect", sources=[source, report])
    bundle = worker.provenance("freeze-execution", **bundle_selection)
    assert worker.provenance("freeze-execution", **{**bundle_selection, "sources": [report, source]}) == bundle
    worker.provenance("freeze-execution", **{**bundle_selection, "sources": []}, denied="nonempty")
    worker.provenance("freeze-execution", **{**bundle_selection, "sources": [source, source]}, denied="Duplicate")
    worker.provenance("freeze-execution", **bundle_selection, source=source, denied="exactly one")
    restricted = worker.provenance("freeze-execution", **{**bundle_selection,
        "sources": [source, {**source, "block": "internal"}]})
    worker.provenance("grant", target=primary.task,
        rights=[{"right": "inspect_snapshot", **restricted}], denied="Denied by workspace flow policy")
    # The second block is allowed to the primary task, not to the producer.
    worker.provenance("grant", target=worker.task,
        rights=[{"right": "inspect_snapshot", **bundle}], denied="Denied by workspace flow policy")
    bundle_reader = worker.provenance("grant", target=primary.task,
        rights=[{"right": "inspect_snapshot", **bundle}])
    def bundle_call(action, **extra):
        return primary.provenance(action, token=bundle_reader["token"], **bundle, **extra)
    frozen = bundle_call("read-execution")
    expected = sorted([source, report], key=lambda block: block["artifact"])
    assert [material["source"] for material in frozen["materials"]] == expected
    assert all(material["text"] == receipt_text for material in frozen["materials"])
    edge = {"consumer": report, "source": source, "relation": "quotes"}
    assert bundle_call("sources-execution") == {"blocks": expected, "edges": [edge]}
    assert bundle_call("search-execution", query="Friday") == {"blocks": expected}
    assert bundle_call("search-execution", query="private-marker-8427") == {"blocks": []}
    assert frozen["edges"] == [edge]
    worker.submit("collection-later", [{"id": "collection-later", "kind": "delivery",
        "inputs": {"doc": {"node": "write", "port": "proposal.md"}}, "outputs": []}])
    assert bundle_call("read-execution") == frozen
    receipts = worker.provenance("audit-execution", **bundle)["receipts"]
    reads = [row for row in receipts if row["operation"] == "read"]
    assert len(reads) == 2
    assert all(row["returned_blocks"] == expected and row["grant"] == bundle_reader["grant"]
               and row["actor"] == "agent:" + bundle_reader["grant"] for row in reads)
    # The authored report cites one block; returning the whole collection is separate evidence.
    worker.provenance("commit", idempotency_key="collection-review", versions=[
        version("collection-review", [content("quotation", receipt_text, source=source)])])
    review = {"artifact": "collection-review", "version": 1, "block": "quotation"}
    references = worker.provenance("sources", **review)["edges"]
    assert [item["source"] for item in references if item["consumer"] == review] == [source]
    worker.provenance("revoke", grant=bundle_reader["grant"])
    primary.provenance("read-execution", token=bundle_reader["token"], **bundle, denied="Inactive delegation")
