"""Exercise the owner's continuing rejection mandate in the headless workspace case."""
import hashlib
import json
import secrets
import time

from mcp_client import Mcp
from provenance_host import ROOT, content, endpoint, version


def exercise(host, workspace, subject, controller, owner, items):
    task = host.task
    standard = endpoint("editorial-standard", "sources")
    terms = dict(subject=subject, artifact="editorial-choice", standard=standard,
                 expires_at=int(time.time()) + 3600)

    def manage(action, **args):
        return host.call("workspace", "mandate", workspace, action, body={"owner_key": owner, **args})

    def drafts(v):
        decision = version(terms["artifact"], [content("proposal", "Accept these minutes")],
                           kind="decision", expected=v-1)
        finding = {"id": "finding", "text": "Source missing", "cites": [
            {"relation": "verifies", "source": endpoint(terms["artifact"], "proposal", v)},
            {"relation": "based_on", "source": standard},
        ]}
        return [decision, version("editor-review", [finding], kind="report", expected=v-1)]

    host.provenance("commit", idempotency_key="review-one", versions=[
        version(standard["artifact"], [content("sources", "Cite the source")]), *drafts(1)])
    host.call("workspace", "mandate", workspace, "issue", body={"owner_key": "invalid", "terms": terms},
              denied="Workspace owner required")
    head = manage("issue", terms=terms)
    ref = dict(id=head["id"], version=1)

    def redeem(v, denied=None):
        return host.provenance("grant", target=task, mandate=ref, rights=[{
            "right": "reject_with_report", "artifact": terms["artifact"], "version": v,
            "report": endpoint("editor-review", "finding", v)}], denied=denied)

    redeem(1, denied="Denied by workspace flow policy")
    policy = host.home / "routes.json"
    routes = json.loads(policy.read_text())
    routes.append(["mandate_reject", terms["artifact"], task])
    policy.write_text(json.dumps(routes))
    host.call("workspace", "policy", "set", workspace, "--file", policy)
    unchecked = {"id": "finding", "text": "Unchecked standard", "cites": [
        {"relation": "verifies", "source": endpoint(terms["artifact"], "proposal")}]}
    host.provenance("commit", idempotency_key="wrong-standard", versions=[
        version("other-review", [unchecked], kind="report")])
    host.provenance("grant", target=task, mandate=ref, rights=[{
        "right": "reject_with_report", "artifact": terms["artifact"], "version": 1,
        "report": endpoint("other-review", "finding")}], denied="Report requires the mandated standard")
    unrelated = "unrelated-choice"
    other = {"id": "finding", "text": "Different decision", "cites": [
        {"relation": "verifies", "source": endpoint(unrelated, "proposal")},
        {"relation": "based_on", "source": standard}]}
    host.provenance("commit", idempotency_key="wrong-target", versions=[
        version(unrelated, [content("proposal", "Another decision")], kind="decision"),
        version("unrelated-review", [other], kind="report")])
    host.provenance("grant", target=task, mandate=ref, rights=[{
        "right": "reject_with_report", "artifact": unrelated, "version": 1,
        "report": endpoint("unrelated-review", "finding")}], denied="Artifact outside mandate")
    deny_policy = host.home / "deny-mandate.json"
    deny_policy.write_text(json.dumps({"default": "deny", "effects": []}))
    host.call("permission", "policy", "--task", task, "--file", deny_policy)
    redeem(1, denied="Host policy: deny")
    host.call("permission", "policy", "--task", task, "--file", host.home / "host.json")
    first = redeem(1)
    host.begin(task)
    host.provenance("history", token=first["token"], cursor=1, denied="Inactive delegation")
    new_session = ["--harness", "acceptance", "--session", "mandate-reviewer"]
    host.call("workspace", "continue", workspace, "--task", task, *new_session)
    second = redeem(1)
    args = dict(artifact=terms["artifact"], version=1, review=endpoint("editor-review", "finding"),
                choice="reject", seen_cursor=host.graph("state")["cursor"], idempotency_key="return-minutes")
    client = Mcp({"command": str(ROOT/"target/debug/an"), "args": ["mcp", *new_session],
                  "env": {**host.env, "AN_TURN": "", "AN_PROVENANCE_TOKEN": second["token"]}})
    try:
        def decide():
            return client.tool("an_provenance", {"action": "decide", "payload": args})
        host.provenance("decide", token=second["token"], **{**args, "choice": "accept"},
                        denied="Report-bound decision must reject")
        receipt = decide()
        assert receipt == decide() and receipt["mandate"] == ref and receipt["standard"] == standard
        assert receipt["grant"] == second["grant"] and receipt["actor"] == f"agent:{second['grant']}"
        assert receipt["mandate_owner"] == hashlib.sha256(owner.encode()).hexdigest()
    finally:
        client.close()
    host.provenance("commit", idempotency_key="review-two", versions=drafts(2))
    args.update(version=2, review=endpoint("editor-review","finding",2),
                seen_cursor=host.graph("state")["cursor"], idempotency_key="return-second")
    waiting = redeem(2)
    manage("revise", **ref, terms=terms)
    host.provenance("decide", token=waiting["token"], denied="Mandate changed or revoked", **args)
    ref["version"] = 2
    waiting = redeem(2)
    manage("revoke", **ref)
    host.provenance("decide", token=waiting["token"], denied="Mandate changed or revoked", **args)
    assert "decision" not in host.provenance("sources", **endpoint(terms["artifact"], "proposal", 2))["blocks"][0]
    saved = host.provenance("sources", **endpoint(terms["artifact"], "proposal"))["blocks"][0]["decision"]
    assert saved == receipt
    assert manage("show", **saved["mandate"])["rule"]["terms"] == terms
    assert host.provenance("inbox")["items"] == items

    fresh = manage("issue", terms=terms)
    ref = dict(id=fresh["id"], version=1)
    next_key = secrets.token_hex(32)
    host.env["AN_TURN"] = controller
    host.call("workspace","takeover",workspace,"--task",task,"--harness","acceptance",
              "--session","other-reviewer",body=hashlib.sha256(next_key.encode()).hexdigest())
    host.env["AN_TURN"] = next_key
    redeem(2, denied="Mandate outside primary subject")
