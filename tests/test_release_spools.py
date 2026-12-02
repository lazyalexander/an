"""Run the release DAG through its five packaged commands with local mounts."""
import base64
from html.parser import HTMLParser
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import Mock
from xml.etree import ElementTree

from provenance_host import ROOT

sys.path.insert(0, str(ROOT))
from examples.release import trial
from agent_trial import service_permissions, service_plan_review, summarize


class Page(HTMLParser):
    def __init__(self):
        super().__init__()
        self.sections = []
        self.text = []
        self.images = []

    def handle_starttag(self, tag, attrs):
        attrs = dict(attrs)
        if tag == "section":
            self.sections.append(attrs["id"])
        if tag == "img":
            self.images.append(attrs["src"])

    def handle_data(self, data):
        self.text.append(data)


class ReleaseSpools(unittest.TestCase):
    def test_failed_wait_cannot_acknowledge_trial_followup(self):
        reply = {"reason": "instruction_received", "instruction_cursor": 2}
        result = {"content": [{"text": json.dumps(reply)}]}
        item = {"id": "wait", "type": "mcp_tool_call", "server": "an", "tool": "an_graph_wait", "result": result}
        with tempfile.TemporaryDirectory() as tmp:
            events = Path(tmp) / "events"
            for failed in (True, False):
                result["isError"] = failed
                events.write_text(json.dumps({"type": "item.completed", "item": item}))
                report = dict(followup_cursor=2, checks={"followup_received_via_wait": False}, tool_errors=[])
                summarize(events, report)
                self.assertEqual(report["checks"]["followup_received_via_wait"], not failed)

    def test_trial_requires_wait_completion_before_matching_proposal_starts(self):
        cursor = 12

        def event(kind, tool, **fields):
            item = dict(id=tool, server="an", type="mcp_tool_call", tool=tool, **fields)
            return json.dumps(dict(type="item." + kind, item=item))

        def result(value):
            return {"content": [{"text": json.dumps(value)}]}

        wait = event("completed", "an_graph_wait", result=result({
            "reason": "instruction_received", "instruction_cursor": cursor}))
        start = event("started", "an_plan_propose", arguments={"instruction_cursor": cursor})
        done = event("completed", "an_plan_propose", result=result({
            "plan_revision": 3, "instruction_cursor": cursor, "instruction_cursor_explicit": True}))
        cases = [
            ([wait, start, done], True),
            ([start, done, wait], False),
            ([start, wait, done], False),
            ([wait, event("started", "an_plan_propose", arguments={"instruction_cursor": 9}), done], False),
            ([wait, start, event("completed", "an_plan_propose", status="failed")], False),
        ]
        with tempfile.TemporaryDirectory() as tmp:
            events = Path(tmp) / "events"
            for lines, expected in cases:
                with self.subTest(lines=lines):
                    events.write_text("\n".join(lines))
                    checks = dict(followup_received_via_wait=False, followup_plan_proposed=True,
                                  followup_proposed_after_wait=False)
                    summarize(events, dict(followup_cursor=cursor, checks=checks, tool_errors=[]))
                    self.assertIs(checks["followup_proposed_after_wait"], expected)

    def test_post_wait_proposal_rejects_replayed_key_or_revision(self):
        def proposal(phase, call, key, revision):
            item = dict(id=call, type="mcp_tool_call", server="an", tool="an_plan_propose",
                        arguments=dict(instruction_cursor=2, idempotency_key=key))
            if phase == "completed":
                receipt = dict(plan_revision=revision, instruction_cursor=2, instruction_cursor_explicit=True)
                item["result"] = {"content": [{"text": json.dumps(receipt)}]}
            return json.dumps(dict(type="item." + phase, item=item))

        wait = json.dumps(dict(type="item.completed", item=dict(
            id="wait", type="mcp_tool_call", server="an", tool="an_graph_wait",
            result={"content": [{"text": json.dumps(dict(reason="instruction_received", instruction_cursor=2))}]})))
        with tempfile.TemporaryDirectory() as tmp:
            events = Path(tmp) / "events"
            for key, revision, expected in [("first", 4, False), ("new", 3, False), ("new", 4, True)]:
                for late_completion in [False, True]:
                    with self.subTest(key=key, revision=revision, late=late_completion):
                        lines = [proposal("started", "early", "first", 3), wait,
                                 proposal("started", "later", key, revision),
                                 proposal("completed", "later", key, revision)]
                        lines.insert(len(lines) if late_completion else 1, proposal("completed", "early", "first", 3))
                        events.write_text("\n".join(lines))
                        checks = dict(followup_received_via_wait=False, followup_proposed_after_wait=False)
                        summarize(events, dict(followup_cursor=2, checks=checks, tool_errors=[]))
                        self.assertEqual(checks["followup_proposed_after_wait"], expected)

    def test_trial_requires_explicit_followup_proposal(self):
        host = Mock()
        plan = dict(plan_id="draft", plan_revision=1, digest="digest", cursor=3, instruction_cursor=2)
        report = dict(plan_revisions=[], followup_cursor=2, checks={"followup_plan_proposed": False})
        for explicit in (False, True):
            host.call.return_value = {**plan, "instruction_cursor_explicit": explicit}
            service_plan_review(host, report)
            self.assertEqual(report["checks"]["followup_plan_proposed"], explicit)

    def test_publication_requires_the_confirmed_page_revision(self):
        host = Mock()
        card = {"status": "pending", "id": "intent", "routes": [
            {"operation": "preview"}, {"operation": "publish"}]}
        requests = [{"id": name, "operation": "publish", "route": {
            "revision": revision, "source": {"port": port}}}
            for name, revision, port in [("page", "v1", "release-page.html"),
                                         ("changed", "v2", "release-page.html"),
                                         ("sidecar", "v1", "blocks.json")]]
        host.call.side_effect = [card, None, requests, None, requests]
        report = dict(case="release", panel_answers=[], auto_approved_permissions=0)
        service_permissions(host, report)
        host.approve.assert_not_called()
        self.assertEqual(json.loads(host.call.call_args_list[1].args[-1]), ["allow", "ask"])
        report["panel_answers"].append({"page_revision": "v1"})
        service_permissions(host, report)
        host.approve.assert_called_once_with("page")

    def test_release_pack(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            release = json.loads(trial.FIXTURE.read_bytes())
            markers = ["CODENAME-BRAMBLE-ONYX", "TICKET-PLUME-7941", "BENCH-SILT-5502"]
            documents = {"release": trial.FIXTURE.read_bytes()}
            declarations = {"release": trial.source_blocks(documents["release"])}
            for stage, sources, artifact in [
                ("extract", {"release": trial.FIXTURE}, "facts"),
                ("announce", {"facts": root / "extract/facts.json"}, "announce"),
                ("faq", {"facts": root / "extract/facts.json"}, "faq"),
                ("chart", {"facts": root / "extract/facts.json"}, "chart"),
                ("assemble", {s: root / s / trial.FILES[s] for s in ("announce", "faq", "chart")}, "page"),
            ]:
                mount = root / "inputs" / stage
                out = root / stage
                out.mkdir()
                for port, source in sources.items():
                    (mount / port).mkdir(parents=True)
                    shutil.copyfile(source, mount / port / source.name)
                subprocess.run([sys.executable, trial.FIXTURE.parent / stage / "process.py", "--provenance"],
                               env={**os.environ, "AN_INPUT_DIR": str(mount), "AN_OUTPUT_DIR": str(out)},
                               check=True)
                for file in out.iterdir():
                    for marker in markers:
                        self.assertNotIn(marker.encode(), file.read_bytes(), (file, marker))
                documents[artifact] = (out / trial.FILES[stage]).read_bytes()
                declarations[artifact] = json.loads((out / "blocks.json").read_bytes())[artifact]

            facts = json.loads(documents["facts"])
            self.assertEqual({f["id"] for f in facts}, {b["id"] for b in declarations["release"]})
            self.assertEqual({f["id"] for f in facts}, {b["id"] for b in declarations["facts"]})
            page = Page()
            page.feed(documents["page"].decode())
            self.assertEqual(page.sections, ["announce", "faq", "chart"])
            for kind in ("features", "fixes", "known_issues"):
                for entry in release[kind]:
                    if not entry.get("internal"):
                        self.assertIn(entry["text"], page.text)
                        if "question" in entry:
                            self.assertIn(entry["question"], page.text)
            self.assertEqual(page.images, ["data:image/svg+xml;base64," +
                                          base64.b64encode(documents["chart"]).decode()])
            svg = ElementTree.fromstring(documents["chart"])
            labels = list(svg.itertext())
            for metric in release["metrics"]:
                if not metric.get("internal"):
                    self.assertIn(metric["label"], labels)
                    for series in ("before", "after"):
                        self.assertIn(f'{metric[series]} {metric["unit"]}', labels)

            parents = {"facts": {"release"}, "announce": {"facts"}, "faq": {"facts"},
                       "chart": {"facts"}, "page": {"announce", "faq", "chart"}}
            for artifact, blocks in declarations.items():
                seen = set()
                self.assertTrue(blocks)
                for block in blocks:
                    start, end = block["bytes"]
                    self.assertEqual(documents[artifact][start:end].decode(), block["text"])
                    if artifact == "release":
                        self.assertTrue(block["original"])
                        continue
                    self.assertTrue(block["cites"])
                    for citation in block["cites"]:
                        source = citation["source"]
                        seen.add(source["artifact"])
                        self.assertEqual(source["version"], 1)
                        self.assertIn(source["block"], {b["id"] for b in declarations[source["artifact"]]})
                if artifact in parents:
                    self.assertEqual(seen, parents[artifact])


if __name__ == "__main__":
    unittest.main()
