"""Verify destination-bound approval with extra source bytes in a renamed report."""

import json

from parallel_reviews import read_record
from provenance_host import Host, content, endpoint, output, version

GUEST = """from pathlib import Path
files = sorted(Path('/input/minutes').iterdir())
assert [p.name for p in files] == ['1.txt','2.txt']
Path('/output/public-summary.txt').write_bytes(b'\\n'.join(p.read_bytes() for p in files))
"""


def exercise_disclosure(host, workspace, previous, public, private_text, policy):
    name = "extended-review"
    copy = "copied-review"
    report = endpoint(copy, "finding")
    private = endpoint("minutes", "p3")
    selection = {"minutes": [public, private]}
    dest = host.home.resolve() / "customer"
    alternate = dest.with_name("other-customer")
    spool = previous["spool"]
    routes = json.loads(policy.read_text())
    routes.extend(
        [
            ["block_input", private, spool],
            ["submit_review", report, workspace],
            ["handoff", spool, spool],
            ["publish", spool, workspace],
            ["export", spool, str(alternate)],
            ["export", spool, str(dest)],
        ]
    )
    policy.write_text(json.dumps(routes))
    host.call("workspace", "policy", "set", workspace, "--file", policy)
    allow = host.home / "allow-policy.json"
    allow.write_text(
        json.dumps(
            {
                "default": "ask",
                "effects": [
                    {
                        "operation": "submit_review",
                        "scope": [report, workspace],
                        "details": ["review"],
                        "decision": "allow",
                    }
                ],
            }
        )
    )
    host.call("permission", "policy", "--task", host.task, "--file", allow)
    right = {
        "right": "provide_review",
        "node": name,
        "follow_up": previous["follow_up"],
        "review_blocks": selection,
        "return_blocks": {"minutes": [public]},
        "preapprove": {
            "argv": ["python3", "-c", GUEST],
            "spool": spool,
            "port": "public-summary.txt",
            "source": report,
        },
    }
    parent = host.provenance("grant", target=host.task, rights=[right])["grant"]
    filename = "public-summary.txt"
    host.submit(
        name,
        [
            {
                **previous,
                "id": name,
                "argv": ["python3", "-c", GUEST],
                "outputs": [filename],
                "review_grant": parent,
                "review_blocks": selection,
            }
        ],
    )
    host.wait(name)
    host.submit(
        copy,
        [
            {
                "id": copy,
                "kind": "run",
                "spool": spool,
                "inputs": {"minutes": {"node": name, "port": filename}},
                "argv": ["cp", "/input/minutes/" + filename, "/output/" + filename],
                "outputs": [filename],
            }
        ],
    )
    state = host.wait(copy)
    material = output(copy, state, filename)
    host.provenance("admit-material", material=material)
    text = "Opening confirmed\n" + private_text
    host.provenance(
        "commit",
        idempotency_key=name,
        versions=[
            version(
                copy,
                [content("finding", text, text.encode())],
                kind="report",
                file=filename,
                material=material,
            )
        ],
    )
    before = host.provenance("inbox")["items"]
    grant_args = {
        "target": host.task,
        "rights": [{"right": "submit_review", "source": report}],
    }

    def issue(**extra):
        return host.call(
            "provenance", "--task", host.task, "grant", body={**grant_args, **extra}
        )

    pending = issue()["request_id"]
    assert host.provenance("inbox")["items"] == before
    host.call(
        "permission",
        "decide",
        "--task",
        host.task,
        "--request-id",
        pending,
        "--decision",
        "deny",
    )
    host.call(
        "provenance",
        "--task",
        host.task,
        "grant",
        body={**grant_args, "request_id": pending},
        denied="Request denied",
    )
    assert host.provenance("inbox")["items"] == before
    pending = issue()["request_id"]
    host.approve(pending)
    token = issue(request_id=pending)["token"]
    receipt = host.provenance(
        "submit-review", token=token, source=report, idempotency_key=name
    )
    assert receipt["disclosure_request"] == pending
    host.submit(
        "delivery-with-review",
        [
            {
                "id": "delivery-with-review",
                "kind": "delivery",
                "outputs": [],
                "inputs": {
                    "public": {"node": copy, "port": filename},
                    "other": {"node": "review-0", "port": "report.txt"},
                },
            }
        ],
    )
    delivery = host.wait("delivery-with-review")["delivery"]
    group = read_record(host, "graph_delivery", delivery)
    # A resumed task can set exact delivery-specific policy without rotating the producer grant.
    exporter = Host(host.home)
    exporter.begin(host.call("task", "resume", delivery)["task"])
    try:
        effects = [
            {
                "operation": "export",
                "scope": [delivery, group["revision"], str(path)],
                "details": {"bindings": group["bindings"]},
                "decision": "allow",
            }
            for path in (dest, alternate)
        ]
        allow.write_text(json.dumps({"default": "ask", "effects": effects}))
        exporter.call("permission", "policy", "--task", exporter.task, "--file", allow)
        args = ["export", delivery, str(dest), "--task", exporter.task]
        request = exporter.call(*args, approve_export=False)["request_id"]
        assert request != pending and not dest.exists()
        exporter.approve(request)
        exporter.call(
            "export",
            delivery,
            str(alternate),
            "--task",
            exporter.task,
            "--request-id",
            request,
            denied="Request changed",
        )
        assert not alternate.exists()
        result = exporter.call(*args, "--request-id", request)
        assert result["disclosure_request"] == request
        assert (dest / "public" / filename).read_bytes() == text.encode()
        assert exporter.call(*args, "--request-id", request) == result
        host.provenance("revoke", grant=parent)
        exporter.call(*args, "--request-id", request, denied="Inactive delegation")
        host.provenance(
            "submit-review",
            token=token,
            source=report,
            idempotency_key=name,
            denied="Inactive delegation",
        )
    finally:
        exporter.cleanup()
