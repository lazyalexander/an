"""Expose public task fields and current permission requests to clients."""


def task_view(graph, agent_status, capabilities):
    if "summary" in (capabilities or ()):
        result = graph("summary", {})
    else:
        result = graph("view", {})
        if result["authorized"] and result["revision"]:
            graph("state", {"after": 2**53})
            result = graph("view", {})
        result["permissions"] = graph("requests", {}) if result["authorized"] else []
        result["deliveries"] = graph("deliveries", {})
    # Keep execution evidence behind the explicit sources/evidence actions.
    for collection, fields in (
        ("nodes", ("id", "kind", "title")),
        ("activity", ("id", "status")),
    ):
        result[collection] = {
            node: {field: row[field] for field in fields if field in row}
            for node, row in result[collection].items()
        }
    if result["authorized"] and agent_status["state"] == "off":
        agent_status = {"state": "waiting", "reason": "connection", "detail": "waiting for agent connection"}
    result["agent"] = agent_status
    return result
