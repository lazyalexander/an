"""Count actual permission decisions from review request through primary hand-in."""

from concurrent.futures import ThreadPoolExecutor
import json
from unittest.mock import patch

from parallel_reviews import read_record, register_report
from provenance_host import content, endpoint, version


def compare_approvals(host, workspace, template, ref, text, policy, routes):
    names = ["individual-approval", "combined-approval"]
    policy.write_text(
        json.dumps(
            routes
            + [["submit_review", endpoint(n, "finding"), workspace] for n in names]
        )
    )
    host.call("workspace", "policy", "set", workspace, "--file", policy)
    decision = endpoint("release-decision", "proposal")
    host.provenance(
        "commit",
        idempotency_key="pending-release",
        versions=[
            version(
                decision["artifact"],
                [content("proposal", "Approve release")],
                kind="decision",
            )
        ],
    )
    counts = []
    for name in names:
        node = {**template, "id": name}
        source = endpoint(name, "finding")
        right = dict(
            right="provide_review",
            node=name,
            follow_up=node["follow_up"],
            review_blocks=node["review_blocks"],
        )
        combined = name == names[1]
        if combined:
            right["preapprove"] = dict(
                spool=node["spool"], argv=node["argv"], port="report.txt", source=source
            )
        snapshot = None
        if combined:
            selected = [block for blocks in node["review_blocks"].values() for block in blocks]
            snapshot = host.provenance("freeze-execution", cursor=host.graph("state")["cursor"],
                                       node=template["id"], sources=selected)
            right["snapshot"] = snapshot["snapshot"]
            host.provenance("grant", target=host.task, rights=[{**right,
                "review_blocks": {"minutes": [ref]}}], denied="differ from snapshot")
        with patch.object(host, "approve", wraps=host.approve) as approvals:
            node["review_grant"] = host.provenance(
                "grant", target=host.task, rights=[right]
            )["grant"]
            if combined:
                for changed in [
                    dict(argv=["false"]),
                    dict(review_blocks={"minutes": [ref]}),
                ]:
                    host.call(
                        "graph",
                        "--task",
                        host.task,
                        "submit",
                        body={
                            "nodes": [{**node, **changed}],
                            "base_revision": host.graph("state")["revision"],
                            "idempotency_key": "changed-review",
                        },
                        denied="Outside",
                    )
            host.submit(name, [node])
            state = host.wait(name)
            register_report(host, name, state, ref, text)
            if snapshot:
                provision, = host.provenance("audit-execution", **snapshot)["provisions"]
                assert provision["status"] == "provided"
                assert provision["grant"] == node["review_grant"]
                assert provision["subject"] == {"instance": state["instance"],
                    "attempt": state["id"], "spool": node["spool"]}
                assert provision["inputs"]["minutes"]["blocks"] == selected
                assert isinstance(provision["provided_at"], (int, float))
                edges = host.provenance("sources", **source)["edges"]
                assert [edge["source"] for edge in edges if edge["consumer"] == source] == [ref]

            token = host.provenance(
                "grant",
                target=host.task,
                rights=[dict(right="submit_review", source=source)],
            )["token"]

            def hand_in(key):
                return host.provenance(
                    "submit-review", token=token, source=source, idempotency_key=key
                )

            if combined:
                with ThreadPoolExecutor(max_workers=2) as pool:
                    calls = {k: pool.submit(hand_in, k) for k in ["first", "second"]}
                winners = [k for k, f in calls.items() if f.exception() is None]
                assert len(winners) == 1
                loser = next(f for f in calls.values() if f.exception())
                assert "already handed in" in str(loser.exception())
                key = winners[0]
                receipt = calls[key].result()
                assert hand_in(key) == receipt
                assert receipt["review_approval"] == approvals.call_args_list[0].args[0]
                assert (
                    read_record(host, "run", state["id"])["review_provision"][
                        "approval"
                    ]
                    == receipt["review_approval"]
                )
                host.provenance(
                    "decide",
                    token=token,
                    artifact=decision["artifact"],
                    version=1,
                    choice="accept",
                    seen_cursor=host.graph("state")["cursor"],
                    idempotency_key="self-approve",
                    denied="outside authority",
                )
                assert (
                    "decision"
                    not in host.provenance("sources", **decision)["blocks"][0]
                )
            else:
                hand_in(name)
            operations = [
                read_record(host, "request", call.args[0])["operation"]
                for call in approvals.call_args_list
            ]
            expected = (
                ["approve_review"]
                if combined
                else ["block_input", "preview", "submit_review"]
            )
            assert operations == expected, operations
            counts.append(approvals.call_count)
    assert counts == [3, 1], counts
    print(
        f"Review confirmations: individual={counts[0]}, combined={counts[1]}",
        flush=True,
    )
