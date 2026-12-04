"""Frozen comparison oracle from dev 10dc630, before switching to Rust."""

TRIGGERS = {("user", "instruction"), ("user", "responded"), ("user", "resumed")}


def wake_events(events, head, plan_review_required):
    # The first wake may have submitted between the person's approval and
    # its own exit. Wait for the lease, then check the full unread batch.
    submitted = {e.get("instruction_ack") for e in events
                 if e.get("actor") == "agent" and e.get("kind") == "submitted"}
    latest = max((e["cursor"] for e in events if (e.get("actor"), e.get("kind"))
                  == ("user", "instruction")), default=0)
    proposed = {e.get("instruction_ack") for e in events
                if e.get("kind") == "plan_proposed"}
    acknowledged = {cursor for cursor in submitted | proposed if cursor is not None}
    through = max(acknowledged, default=0) if plan_review_required else 0
    reported = {e["data"].get("delivery_cursor") for e in events if e.get("kind") == "message"
                and e["data"].get("purpose") == "result"}
    seen = set()
    triggers = []
    for event in events:
        key = event.get("actor"), event.get("kind")
        data = event.get("data", {})
        identity = data.get("review_id") or event["cursor"]
        if identity in seen:
            continue
        seen.add(identity)
        if key in (("user", "review_feedback"), ("user", "plan_approved")):
            status = "approved" if key[1] == "plan_approved" else data["action"]
            if (event["cursor"] > latest and head.get("status") == status
                    and all(head.get(k) == data[k] for k in ("plan_id", "plan_revision", "digest"))):
                triggers.append(event)
        elif key == ("host", "done") and data.get("delivery") and event["cursor"] not in reported:
            triggers.append(event)
        elif key == ("user", "instruction") and (event["cursor"] <= through or event["cursor"] in acknowledged):
            continue
        elif key == ("user", "intent_decided"):
            cursor = event["data"]["instruction_cursor"]
            if cursor >= latest and cursor not in submitted:
                triggers.append(event)
        elif key in TRIGGERS:
            triggers.append(event)
    return triggers
