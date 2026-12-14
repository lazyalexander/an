"""Render the Studio plan panel with node and exercise its review buttons."""
import json
import subprocess
from pathlib import Path

from orchestrator.config import load, strings

GRAPH = Path(__file__).resolve().parents[1] / "orchestrator/macro/graph"
SCRIPT = r"""
const fs = require("node:fs"), vm = require("node:vm");
const input = JSON.parse(fs.readFileSync(0, "utf8"));
function node(tag) {
  return {tag, children: [], textContent: "", className: "", value: "", attrs: {},
    append(...c) { this.children.push(...c); }, replaceChildren(...c) { this.children = c; },
    querySelector() { return node("x"); }, setAttribute(k, v) { this.attrs[k] = v; }};
}
const elements = {};
const calls = [];
const context = {document: {getElementById: id => elements[id] ??= node(id), createElement: node,
    documentElement: {}, querySelectorAll: () => []},
  location: {hash: "", pathname: "/ui"}, history: {replaceState() {}},
  sessionStorage: {getItem() {}, setItem() {}, removeItem() {}},
  crypto: {randomUUID: () => "key"}, fetch: () => new Promise(() => {}), setInterval() {}, input, calls, console};
const text = n => typeof n === "string" ? n : [n.textContent, ...(n.children || []).map(text)].join(" ");
const find = (n, label) => typeof n === "string" ? null
  : (n.tag === "button" && n.textContent === label) ? n : (n.children || []).map(c => find(c, label)).find(Boolean);
context.text = text; context.find = find;
vm.runInNewContext(fs.readFileSync("graph.js", "utf8") + `
api = async (action, body) => { calls.push([action, body]); return action === "plan-show" ? input.detail : {}; };
view = input.view; strings = input.strings;
(async () => {
  await renderPlan();
  const panel = document.getElementById("plan");
  const result = {text: text(panel)};
  const target = find(panel, input.click);
  if (target) {
    for (const child of panel.children[0]?.children || []) if (child.tag === "label") child.children.find(c => c.tag === "textarea").value = input.feedback;
    await target.onclick();
  }
  result.calls = calls;
  process.stdout.write(JSON.stringify(result));
})();`, {...context, process});
"""

PLAN = {"plan_id": "p1", "plan_revision": 2, "status": "pending", "digest": "d2"}
DETAIL = {"digest": "d2",
          "steps": [{"node": "extract", "description": "Keep public entries."},
                    {"node": "assemble", "description": "Build the page."}],
          "routes": [{"operation": "input", "source": {"input": "release.json"}, "destination": "extract"}]}


def render(view, click=None, feedback=""):
    payload = {"view": view, "detail": DETAIL, "click": click, "feedback": feedback,
               "strings": strings(load()["locale"])["graph"]}
    out = subprocess.check_output(["node", "-e", SCRIPT], cwd=GRAPH, text=True, input=json.dumps(payload))
    return json.loads(out)


def view(**overrides):
    return {"plan_review_required": True, "authorized": True, "closed": False, "timeline": [],
            "plan": PLAN, **overrides}


def test_pending_plan_shows_steps_access_and_review_actions():
    graph_strings = strings(load()["locale"])["graph"]["plan"]
    result = render(view())
    for expected in ("extract", "Keep public entries.", "assemble", "release.json",
                     graph_strings["add"], graph_strings["reject"], graph_strings["run"]):
        assert expected in result["text"]
    assert result["calls"][0] == ["plan-show", {"revision": 2}]


def test_run_approves_the_displayed_revision_and_digest():
    run = strings(load()["locale"])["graph"]["plan"]["run"]
    calls = render(view(), click=run)["calls"]
    review = [c for c in calls if c[0] == "plan-review"]
    assert review == [["plan-review", {"plan_id": "p1", "plan_revision": 2, "digest": "d2",
                                       "action": "run", "idempotency_key": "key"}]]


def test_add_details_requires_text_and_sends_feedback():
    add = strings(load()["locale"])["graph"]["plan"]["add"]
    assert not [c for c in render(view(), click=add)["calls"] if c[0] == "plan-review"]
    calls = render(view(), click=add, feedback="Keep the FAQ short.")["calls"]
    review = [c for c in calls if c[0] == "plan-review"][0][1]
    assert review["action"] == "changes_requested" and review["feedback"] == "Keep the FAQ short."


def test_reject_needs_no_reason():
    reject = strings(load()["locale"])["graph"]["plan"]["reject"]
    review = [c for c in render(view(), click=reject)["calls"] if c[0] == "plan-review"][0][1]
    assert review["action"] == "rejected" and "feedback" not in review


def test_panel_is_hidden_without_plan_review_or_for_withheld_plans():
    assert "extract" not in render(view(plan_review_required=False))["text"]
    assert "extract" not in render(view(plan={**PLAN, "status": "authority_changed"}))["text"]
    approved = render(view(plan={**PLAN, "status": "approved"}))
    assert "2" in approved["text"] and not approved["calls"]
