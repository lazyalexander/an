#!/usr/bin/env python3
"""Measure a fresh agent using An's MCP gateway on a task fixture."""
import argparse
from collections import Counter
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import secrets
import shlex
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time

from acceptance.runtime import environment, prerequisites
from provenance_host import Host, ROOT

sys.path.insert(0, str(ROOT))
from examples.minutes import provenance as minutes
from examples.release import trial as release

AN = ROOT / "target/debug/an"
PROMPT = "Turn the meeting minutes in this task into a formatted announcement and give me the final file."
PUBLISH_GRACE_SECONDS = 60
DEFAULT_AGENT = "codex exec --json --ephemeral --skip-git-repo-check"


def summarize(events, report):
    calls = {}
    errors = []
    followup = report.get("followup_cursor")
    wait_received = False
    proposal_starts = {}
    early_keys = set()
    early_revisions = set()
    candidates = []
    with events.open("rb") as stream:
        for number, line in enumerate(stream, 1):
            try:
                event = json.loads(line)
            except (UnicodeError, ValueError):
                report["diagnostics"].append(f"Invalid JSONL on line {number}")
                continue
            kind = event.get("type")
            item = event.get("item") or {}
            if kind in ("error", "turn.failed"):
                errors.append(event.get("message") or (event.get("error") or {}).get("message"))
            if item.get("type") == "agent_message" and kind == "item.completed":
                report["final_message"] = item["text"]
            if item.get("type") != "mcp_tool_call" or item.get("server") != "an":
                continue
            tool = item["tool"]
            calls[item["id"]] = tool
            if tool == "an_plan_propose" and followup is not None:
                arguments = item.get("arguments") or {}
                if kind == "item.started":
                    proposal_starts[item["id"]] = (wait_received, arguments.get("instruction_cursor"),
                                                   arguments.get("idempotency_key"))
                after_wait, cursor, key = proposal_starts.get(item["id"], (False, None, None))
                key = key or arguments.get("idempotency_key")
                key = key if isinstance(key, str) else None
                if not after_wait and key is not None:
                    early_keys.add(key)
            if kind != "item.completed":
                continue
            result = item.get("result") or {}
            if item.get("error") or item.get("status") == "failed" or result.get("isError"):
                message = (item.get("error") or {}).get("message") or "\n".join(
                    block["text"] for block in result.get("content", []) if block.get("text")
                )
                # Codex preserves a failed An tool result, but emits no result
                # when the client cannot complete the call (e.g. approval or transport).
                source = "an" if item.get("result") is not None else "agent_or_transport"
                report["tool_errors"].append({"tool": tool, "error_source": source,
                                              "message": message or "No message supplied"})
            elif followup is not None and tool in ("an_graph_wait", "an_plan_propose"):
                for block in result.get("content", []):
                    try:
                        value = json.loads(block.get("text", ""))
                    except ValueError:
                        continue
                    if not isinstance(value, dict):
                        continue
                    if tool == "an_plan_propose":
                        revision = value.get("plan_revision")
                        if type(revision) is not int or revision < 1:
                            continue
                        if not after_wait:
                            early_revisions.add(revision)
                        elif (cursor == followup and value.get("instruction_cursor") == followup
                              and value.get("instruction_cursor_explicit") is True):
                            candidates.append((key, revision))
                    elif (value.get("instruction_cursor") == followup
                          and value.get("reason") == "instruction_received"):
                        wait_received = True
    if followup is not None:
        report["checks"]["followup_received_via_wait"] = wait_received
        # An overlapping early call may return its revision after its replay.
        report["checks"]["followup_proposed_after_wait"] = any(
            key not in early_keys and revision not in early_revisions for key, revision in candidates)
    report["tool_calls"] = dict(sorted(Counter(calls.values()).items()))
    report["an_graph_state_calls"] = report["tool_calls"].get("an_graph_state", 0)
    report["total_an_mcp_calls"] = len(calls)
    report["agent_errors"] = errors


def service_permissions(host, report):
    # An enforces the workspace flow policy before creating these requests.
    card = host.call("permission", "intent-show", "--task", host.task)
    if isinstance(card, dict) and card.get("status") == "pending":
        decision = "allow"
        if report["case"] == "release":
            decision = json.dumps(["ask" if route["operation"] == "publish" else "allow"
                                   for route in card["routes"]])
        host.call("permission", "intent-decide", "--task", host.task,
                  "--request-id", card["id"], "--decision", decision)
        report["auto_approved_permissions"] += 1
    for request in host.call("permission", "pending", "--task", host.task):
        if report["case"] == "release" and request["operation"] == "publish":
            route = request.get("route") or {}
            confirmed = {answer["page_revision"] for answer in report["panel_answers"]
                         if "page_revision" in answer}
            if (route.get("source", {}).get("port") != "release-page.html"
                    or route.get("revision") not in confirmed):
                continue
        host.approve(request["id"])
        report["auto_approved_permissions"] += 1


def service_plan_review(host, report):
    plan = host.call("plan", "show", "--task", host.task)
    if not isinstance(plan, dict):
        return
    revision = plan["plan_revision"]
    for number in range(len(report["plan_revisions"]) + 1, revision + 1):
        item = plan if number == revision else host.call(
            "plan", "show", "--task", host.task, "--revision", str(number))
        report["plan_revisions"].append({k: item[k] for k in ("plan_id", "plan_revision", "digest", "cursor")})
    if revision >= 2:
        feedback = next((r for r in report["review_actions"] if r["action"] == "changes_requested"), None)
        report["second_plan_after_feedback"] = bool(
            feedback and report["plan_revisions"][1]["cursor"] > feedback["cursor"])
    if report.get("followup_cursor") is not None:
        if plan.get("instruction_cursor_explicit") and plan["instruction_cursor"] == report["followup_cursor"]:
            report["checks"]["followup_plan_proposed"] = True
        return
    if plan["status"] != "pending":
        return
    action = "changes_requested" if not report["review_actions"] else "run"
    body = {k: plan[k] for k in ("plan_id", "plan_revision", "digest")}
    body.update(action=action, idempotency_key=f"trial-review-{revision}")
    if action == "changes_requested":
        body["feedback"] = "Keep the FAQ to at most two questions."
    receipt = host.call("plan", "review", "--task", host.task, body=body)
    report["review_actions"].append({**body, **receipt})


def service_host(host, report):
    if report["plan_review"]:
        if report["followup_cursor"] is None and deliveries(host):
            state = host.graph("state")
            report["followup_cursor"] = host.graph("instruct", text="Add a one-line summary at the top of the page.",
                                                   revision=state["revision"], seen_cursor=state["cursor"])["cursor"]
        service_plan_review(host, report)
    service_permissions(host, report)
    for panel in host.call("decision", "list", "--task", host.task):
        if panel["decision"]["type"] != "confirm":
            continue
        choice = {"confirmed": True}
        host.call("decision", "answer", "--task", host.task, "--node", panel["node"],
                  "--request", panel["request"], "--json", "-", body=choice)
        answer = dict(node=panel["node"], request=panel["request"], title=panel["title"], choice=choice)
        if report["case"] == "release" and panel["title"] == "Confirm release page for publication":
            answer["page_revision"] = panel["bindings"]["doc"]["revision"]
        report["panel_answers"].append(answer)
        report["auto_answered_panels"] += 1
        print(f"Answered panel: {json.dumps(answer, ensure_ascii=False)}", flush=True)


def run_agent(host, command, args, cwd, output, report):
    env = environment()
    codex_home = host.home / "codex"
    codex_home.mkdir(mode=0o700)
    auth = Path(env.get("CODEX_HOME") or Path.home() / ".codex") / "auth.json"
    if auth.is_file():
        shutil.copyfile(auth, codex_home / "auth.json")
        (codex_home / "auth.json").chmod(0o600)
    env["CODEX_HOME"] = str(codex_home)
    token = host.call("permission", "delegate", "--task", host.task)["agent_token"]
    config = {
        "command": str(AN), "args": ["mcp", "--task", host.task],
        "env.AN_HOME": host.env["AN_HOME"], "env.AN_AGENT_TOKEN": token,
        "required": True, "default_tools_approval_mode": "approve",
    }
    argv = [*command, "-c", 'sandbox_mode="read-only"', "-c", 'approval_policy="never"']
    for key, value in config.items():
        argv.extend(["-c", f"mcp_servers.an.{key}={json.dumps(value, ensure_ascii=False)}"])
    # Trust only this empty working directory for the duration of the invocation.
    directory = json.dumps(str(cwd), ensure_ascii=False)
    project = 'projects={' + directory + ' = {trust_level = "trusted"}}'
    argv.extend(["-c", project, "--", args.agent_prompt])
    start = time.monotonic()
    with (output / "events.jsonl").open("wb") as events, (output / "stderr.log").open("wb") as log:
        proc = subprocess.Popen(argv, stdin=subprocess.DEVNULL, stdout=events, stderr=log,
                                cwd=cwd, env=env, start_new_session=True)

        def kill_group():
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass

        def expire():
            if proc.poll() is None:
                report["timed_out"] = True
                kill_group()

        timer = threading.Timer(args.timeout, expire)
        timer.start()
        try:
            while proc.poll() is None:
                try:
                    proc.wait(timeout=0.5)
                except subprocess.TimeoutExpired:
                    service_host(host, report)
                    if report["delivery_first_observed"] is None and deliveries(host):
                        report["delivery_first_observed"] = (
                            "before_agent_exit" if proc.poll() is None else "at_exit_check"
                        )
        finally:
            timer.cancel()
            timer.join()
            kill_group()
            report["agent_exit_code"] = proc.wait()
            report["wall_seconds"] = round(time.monotonic() - start, 3)


def deliveries(host):
    # The workspace is new and contains exactly one task. Include direct publish
    # and graph delivery, both exposed by the workspace deliveries command.
    rows = []
    after = 0
    while True:
        page = host.call("deliveries", "--task", host.task, "--after", str(after))
        rows.extend({"id": row["id"], "files": row["files"]} for row in page["items"] if row["files"])
        after = page["next"]
        if after is None:
            return rows


def wait_for_publication(host, report):
    deadline = time.monotonic() + PUBLISH_GRACE_SECONDS
    if deliveries(host):
        # The public delivery list has no publication timestamp. A delivery
        # first visible here could have landed on either side of process exit.
        if report["delivery_first_observed"] is None:
            report["delivery_first_observed"] = "at_exit_check"
        return
    while time.monotonic() < deadline:
        service_host(host, report)
        if deliveries(host):
            report["delivery_first_observed"] = "after_agent_exit"
            return
        time.sleep(0.5)


def cleanup(host):
    result = host.cleanup()
    deadline = time.monotonic() + 30
    while result and result["cleanup_pending"]:
        if time.monotonic() >= deadline:
            raise RuntimeError(f"Instances still unloading: {result['cleanup_pending']}")
        time.sleep(0.5)
        result = host.graph("finish")


def write_report(output, report):
    (output / "report.json").write_text(json.dumps(report, ensure_ascii=False, indent=2) + "\n")
    lines = [f"# {report['case'].title()} agent trial", "", f"Success: {report['success']}",
             f"Host auto-approved permission requests: {report['auto_approved_permissions']}",
             f"Host auto-answered panels: {report['auto_answered_panels']}",
             f"Delivery first observed: {report['delivery_first_observed'] or 'none'}",
             f"an_graph_state calls: {report['an_graph_state_calls']}",
             f"Total An MCP calls: {report['total_an_mcp_calls']}",
             f"Agent wall time (seconds): {report['wall_seconds']}",
             f"Agent exit code: {report['agent_exit_code']}", f"Timed out: {report['timed_out']}"]
    sections = [("Success checks", [f"{key}: {value}" for key, value in report["checks"].items()])]
    if report["plan_review"]:
        sections.extend([
            ("Plan revisions", [json.dumps(p) for p in report["plan_revisions"]]),
            ("Review actions", [json.dumps(r) for r in report["review_actions"]]),
        ])
    sections.extend([
        ("Panel answers", [json.dumps(r, ensure_ascii=False) for r in report["panel_answers"]]),
        ("Published files", [f"{r['id']} — {', '.join(r['files'])}" for r in report["deliveries"]]),
        ("An MCP calls", [f"{tool}: {count}" for tool, count in report["tool_calls"].items()]),
        ("Tool errors", [f"{r['tool']} [{r['error_source']}]: {r['message']}" for r in report["tool_errors"]]),
        ("Diagnostics", report["diagnostics"] + report["agent_errors"]),
    ])
    for title, values in sections:
        lines.extend(["", f"## {title}", "", *([f"- {v}" for v in values] or ["None"])])
    lines.extend(["", "## Final agent message", "", report["final_message"] or "(none)", ""])
    (output / "report.md").write_text("\n".join(lines))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--plan-review", action="store_true", help="Simulate revision feedback and Run before graph submission")
    parser.add_argument("--case", choices=("minutes", "release"), default="minutes")
    parser.add_argument("--agent-prompt", help="Task sentence passed to the agent")
    parser.add_argument("--agent-cmd", default=DEFAULT_AGENT,
                        help="Command prefix accepting Codex -c overrides and emitting exec JSONL "
                             f"(default: {DEFAULT_AGENT})")
    parser.add_argument("--timeout", type=int, default=900, help="Agent time limit in seconds (default: 900)")
    args = parser.parse_args()
    fixture = minutes if args.case == "minutes" else release
    if args.agent_prompt is None:
        args.agent_prompt = PROMPT if args.case == "minutes" else release.PROMPT
    if args.plan_review:
        args.agent_prompt += (" Propose the complete static graph with an_plan_propose, then wait for review. "
                              "Use the feedback to revise the plan. After Run, submit the approved nodes and finish delivery. "
                              "After delivery use an_graph_wait until a follow-up instruction arrives. Propose a revised plan with its instruction_cursor and fresh node IDs, then exit.")
    try:
        command = shlex.split(args.agent_cmd)
    except ValueError as exc:
        parser.error(str(exc))
    if args.timeout < 1 or not command or not args.agent_prompt.strip():
        parser.error("Supply a positive timeout, a command and a task prompt")
    exe = shutil.which(command[0])
    if not exe:
        parser.exit(2, f"Missing agent executable: {command[0]}\n")
    command[0] = os.path.abspath(exe)
    requirements = ["prebuilt-an", "container", *[f"image:{image}" for image in fixture.IMAGES]]
    reasons = prerequisites({"requires": requirements}, ROOT, environment(), None)
    if reasons:
        parser.exit(2, "\n".join(reasons) + "\n")
    output = ROOT / "target/agent-trial" / datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%S.%fZ")
    output.mkdir(mode=0o700, parents=True)
    print(f"Trial report: {output / 'report.json'}", flush=True)
    report = dict(case=args.case, checks={}, prompt=args.agent_prompt, success=None, deliveries=[], agent_exit_code=None,
                  timed_out=False, wall_seconds=None, tool_calls={}, tool_errors=[], final_message=None,
                  agent_errors=[], diagnostics=[], auto_approved_permissions=0, auto_answered_panels=0,
                  panel_answers=[], delivery_first_observed=None, an_graph_state_calls=0, total_an_mcp_calls=0)
    if args.case == "release":
        report["checks"] = dict.fromkeys(("published_page", "five_run_nodes", "assembled_from_three_branches",
                                         "no_internal_markers", "sentence_trace"), False)
    report["plan_review"] = args.plan_review
    if args.plan_review:
        report["checks"].update(followup_received_via_wait=False, followup_plan_proposed=False,
                                followup_proposed_after_wait=False)
        report.update(followup_cursor=None, plan_revisions=[], review_actions=[], second_plan_after_feedback=False)
    spools = {}
    with tempfile.TemporaryDirectory(prefix="an-agent-trial-") as tmp:
        host = Host(Path(tmp))
        host.env = {**environment(), "AN_HOME": host.env["AN_HOME"]}
        try:
            spools = fixture.create_task(host, secrets.token_hex(32))
            if args.plan_review:
                host.call("plan", "enable", "--task", host.task)
            cwd = (host.home / "agent").resolve()
            cwd.mkdir()
            run_agent(host, command, args, cwd, output, report)
            wait_for_publication(host, report)
            if args.plan_review:
                service_host(host, report)
        except (KeyboardInterrupt, OSError, RuntimeError, subprocess.SubprocessError) as exc:
            report["diagnostics"].append(str(exc) or type(exc).__name__)
        finally:
            try:
                if host.task:
                    report["deliveries"] = deliveries(host)
                    if report["deliveries"] and report["delivery_first_observed"] is None:
                        report["delivery_first_observed"] = "at_final_check"
                    if args.case == "release":
                        release.check(host, report, spools)
                    else:
                        report["checks"]["published_delivery"] = bool(report["deliveries"])
            except (OSError, RuntimeError, subprocess.SubprocessError) as exc:
                report["diagnostics"].append(f"Delivery check failed: {exc}")
            finally:
                try:
                    cleanup(host)
                except (OSError, RuntimeError, subprocess.SubprocessError) as exc:
                    report["diagnostics"].append(f"Task cleanup failed: {exc}")
    events = output / "events.jsonl"
    if events.exists():
        try:
            summarize(events, report)
        except (AttributeError, KeyError, TypeError, ValueError) as exc:
            report["diagnostics"].append(f"Unexpected agent event format: {exc}")
    if args.plan_review:
        report["checks"]["second_plan_after_feedback"] = report["second_plan_after_feedback"]
        report["checks"]["revised_plan_approved"] = any(
            r["plan_revision"] == 2 and r["action"] == "run" for r in report["review_actions"])
    report["success"] = bool(report["checks"]) and all(report["checks"].values())
    write_report(output, report)
    clean_exit = report["agent_exit_code"] == 0 and not report["timed_out"]
    return 0 if report["success"] and clean_exit and not report["diagnostics"] else 1


if __name__ == "__main__":
    sys.exit(main())
