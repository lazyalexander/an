//! Bind an application MCP receipt to the waiting graph attempt.
use super::*;

pub(super) fn validate(db: &Connection, task: &Value, node: &Value) -> Result<()> {
    ensure!(
        node.as_object()
            .is_some_and(|m| m.keys().all(|key| matches!(
                key.as_str(),
                "id" | "kind" | "title" | "after" | "inputs" | "outputs" | "tool"
            ))),
        "Unexpected MCP result field"
    );
    let tool = field(node, "tool")?;
    let (server, raw) = tool.split_once('/').context("Expected server/tool")?;
    let registration = get(db, "server", server)?;
    ensure!(
        task["tools"][tool].is_string()
            && task["tools"][tool] == registration["revision"]
            && registration["config"]["artifact_tools"]
                .as_array()
                .is_some_and(|tools| tools.contains(&json!(raw))),
        "Expected a granted MCP artifact tool"
    );
    ensure!(
        node["outputs"] == json!(["result"])
            && node["inputs"]
                .as_object()
                .is_some_and(|m| m.len() == 1 && m.contains_key("candidate"))
            && matches!(
                ArtifactRef::declared(&node["inputs"]["candidate"])?,
                ArtifactRef::Output { .. }
            ),
        "Expected candidate run output and result port"
    );
    Ok(())
}

/// Check again before importing the answer in case the graph changed while the UI was open.
pub(crate) fn check_call(
    db: &Connection,
    task: &str,
    attempt: &str,
    tool: &str,
    source: &Value,
) -> Result<()> {
    let graph = get(db, "graph", task)?;
    let (id, state) = graph["activity"]
        .as_object()
        .and_then(|a| a.iter().find(|(_, s)| s["id"] == attempt))
        .context("Unknown MCP result attempt")?;
    let node = &graph["nodes"][id];
    ensure!(
        !paused(&graph)
            && node["kind"] == "mcp_result"
            && node["tool"] == tool
            && state["status"] == "waiting"
            && state["authority"] == hash(canonical(&permission::stamp(db, task)?).as_bytes())
            && source.is_string()
            && *source == state["bindings"]["candidate"]["run"],
        "MCP call does not match waiting attempt"
    );
    Ok(())
}

pub(super) fn accept(
    db: &Connection,
    task: &str,
    record: &Value,
    graph: &mut Value,
    result: &Value,
) -> Result<()> {
    let id = field(result, "node")?;
    let attempt = field(result, "attempt")?;
    let artifact = field(result, "artifact")?;
    ensure!(!paused(graph), "Task paused");
    let node = &graph["nodes"][id];
    ensure!(node["kind"] == "mcp_result", "Expected MCP result node");
    let state = &graph["activity"][id];
    ensure!(
        state["status"] == "waiting"
            && state["id"] == attempt
            && state["authority"] == hash(canonical(&permission::stamp(db, task)?).as_bytes()),
        "Stale MCP result attempt"
    );
    ensure!(
        record["inputs"].get(artifact).is_none(),
        "Ambiguous bridge artifact"
    );
    let item = instances::bridge_artifact(db, task, record, artifact)?;
    ensure!(
        item["graph_attempt"] == attempt
            && item["tool"] == node["tool"]
            && item["source"].is_string()
            && item["source"] == state["bindings"]["candidate"]["run"],
        "MCP result belongs to another attempt, tool or source run"
    );
    let state = &mut graph["activity"][id];
    state["outputs"] = json!({"result":instances::artifact_binding(artifact, &item)});
    state
        .as_object_mut()
        .context("Invalid attempt")?
        .remove("waiting_reason");
    AttemptStatus::Done.write(state);
    evidence::activity_event(
        graph,
        "host",
        "mcp_result",
        id,
        json!({"attempt":attempt,"artifact":artifact,"call":item["call"],"revision":item["revision"]}),
    );
    Ok(())
}
