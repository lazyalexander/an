use super::*;
use std::collections::HashMap;

#[derive(Default)]
struct Milestone {
    predecessors: usize,
    dependents: Vec<usize>,
}

fn connect(milestones: &mut [Milestone], from: usize, to: usize) {
    // Repeated references contribute one count and one release per edge.
    milestones[from].dependents.push(to);
    milestones[to].predecessors += 1;
}

fn check_acyclic(mut milestones: Vec<Milestone>) -> Result<()> {
    let mut ready: Vec<_> = (0..milestones.len())
        .filter(|&i| milestones[i].predecessors == 0)
        .collect();
    let mut visited = 0;
    while let Some(i) = ready.pop() {
        visited += 1;
        for dependent in std::mem::take(&mut milestones[i].dependents) {
            milestones[dependent].predecessors -= 1;
            if milestones[dependent].predecessors == 0 {
                ready.push(dependent);
            }
        }
    }
    ensure!(visited == milestones.len(), "Dependency cycle");
    Ok(())
}

#[derive(Clone, Copy)]
struct NodeMilestones {
    ready: usize,
    done: usize,
}

pub(super) fn validate(nodes: &serde_json::Map<String, Value>) -> Result<()> {
    // Legacy document surfaces split response and save into two milestones.
    // Fixed-operation graphs require the submitted nodes themselves to form a DAG.
    let strict = nodes
        .values()
        .any(|n| n["operation"].is_string() || n["kind"] == "mcp_result");
    let mut milestones = Vec::with_capacity(nodes.len());
    let index: HashMap<_, _> = nodes
        .iter()
        .map(|(id, node)| {
            let ready = milestones.len();
            milestones.push(Milestone::default());
            let done = if node.get("save").is_some() {
                milestones.push(Milestone::default());
                ready + 1
            } else {
                ready
            };
            (id.as_str(), NodeMilestones { ready, done })
        })
        .collect();
    for (id, node) in nodes {
        let current = index[id.as_str()];
        if let Some(after) = node.get("after") {
            for predecessor in after.as_array().context("Expected predecessor list")? {
                let key = predecessor.as_str().context("Invalid predecessor")?;
                let upstream = index
                    .get(key)
                    .with_context(|| format!("Unknown dependency {key}"))?;
                connect(&mut milestones, upstream.done, current.ready);
            }
        }
        for reference in node["inputs"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(_, r)| r)
        {
            let ArtifactRef::Output {
                node: upstream,
                port,
            } = ArtifactRef::declared(reference)?
            else {
                continue;
            };
            let producer = nodes.get(upstream).context("Unknown source node")?;
            ensure!(
                producer["outputs"]
                    .as_array()
                    .is_some_and(|a| a.contains(&json!(port))),
                "Unknown output {upstream}/{port}"
            );
            if node["kind"] == "mcp_result" {
                ensure!(
                    producer["kind"] == "run" && producer["outputs"] == json!([port]),
                    "MCP candidate must be a single-output run"
                );
            }
            if producer["kind"] == "mcp_result" {
                ensure!(node["kind"] == "run", "MCP result requires a run input");
            }
            let provisional = !strict
                && port == "response"
                && (producer["save"]["node"] == id.as_str()
                    || producer["continuation"] == id.as_str());
            let source = index[upstream];
            connect(
                &mut milestones,
                if provisional {
                    source.ready
                } else {
                    source.done
                },
                current.ready,
            );
        }
        if let Some(target) = node.get("continuation") {
            let driver = nodes
                .get(target.as_str().context("Invalid continuation")?)
                .context("Missing continuation")?;
            ensure!(
                node["kind"] == "surface"
                    && node.get("save").is_some()
                    && driver["kind"] == "expand"
                    && driver["inputs"].as_object().is_some_and(|inputs| inputs
                        .values()
                        .any(|r| r["node"] == id.as_str() && r["port"] == "response")),
                "Invalid continuation"
            );
        }
        if let Some(save) = node.get("save") {
            let saver = field(save, "node")?;
            let port = field(save, "port")?;
            ensure!(
                node["kind"] == "surface" && saver != id,
                "Invalid save binding"
            );
            connect(&mut milestones, current.ready, current.done);
            if let Some(driver) = node["continuation"].as_str() {
                connect(&mut milestones, index[driver].done, current.done);
            }
            if let Some(run) = nodes.get(saver) {
                ensure!(
                    run["kind"] == "run"
                        && run["outputs"]
                            .as_array()
                            .is_some_and(|a| a.contains(&json!(port)))
                        && run["inputs"]
                            .as_object()
                            .into_iter()
                            .flatten()
                            .any(|(_, r)| r["node"] == id.as_str() && r["port"] == "response"),
                    "Invalid save run"
                );
                connect(&mut milestones, index[saver].done, current.done);
            }
        }
    }
    check_acyclic(milestones)
}

pub(super) fn validate_schema(schema: &Value) -> Result<()> {
    ensure!(
        schema["type"] == "object",
        "Expected response object schema"
    );
    validate_rule(schema)
}

fn validate_rule(rule: &Value) -> Result<()> {
    let kind = field(rule, "type")?;
    let keywords: &[&str] = match kind {
        "object" => &["properties", "required", "additionalProperties"],
        "array" => &["items"],
        "string" | "integer" | "number" | "boolean" => &[],
        _ => anyhow::bail!("Unsupported response type {kind}"),
    };
    for key in rule.as_object().context("Expected schema object")?.keys() {
        ensure!(
            matches!(key.as_str(), "type" | "description" | "title" | "enum")
                || keywords.contains(&key.as_str()),
            "Unsupported response constraint {key}"
        );
    }
    if let Some(values) = rule.get("enum") {
        ensure!(
            values.as_array().is_some_and(|values| !values.is_empty()),
            "Invalid response enum"
        )
    }
    if kind == "array" {
        validate_rule(&rule["items"])?;
    }
    if kind == "object" {
        let props = rule["properties"]
            .as_object()
            .context("Expected response properties")?;
        if let Some(extra) = rule.get("additionalProperties") {
            ensure!(extra == false, "Response objects use declared fields")
        }
        if let Some(required) = rule.get("required") {
            for key in required
                .as_array()
                .context("Expected required field names")?
            {
                ensure!(
                    props.contains_key(key.as_str().context("Expected field name")?),
                    "Unknown required field"
                );
            }
        }
        for property in props.values() {
            validate_rule(property)?;
        }
    }
    Ok(())
}

pub(crate) fn response_valid(rule: &Value, value: &Value) -> Result<()> {
    if let Some(options) = rule["enum"].as_array() {
        ensure!(
            options
                .iter()
                .any(|option| crate::panels::option_equal(option, value)),
            "Invalid response choice"
        );
    }
    if let Some(n) = value.as_f64() {
        ensure!(
            rule["minimum"].as_f64().is_none_or(|min| n >= min)
                && rule["maximum"].as_f64().is_none_or(|max| n <= max),
            "Number outside allowed range"
        );
    }
    match field(rule, "type")? {
        "object" => {
            let fields = value.as_object().context("Expected response object")?;
            for key in rule["required"].as_array().into_iter().flatten() {
                ensure!(fields.contains_key(key.as_str().unwrap()), "Missing {key}");
            }
            for (key, v) in fields {
                let property = rule["properties"]
                    .get(key)
                    .with_context(|| format!("Unknown response field {key}"))?;
                response_valid(property, v)
                    .with_context(|| format!("Invalid response field {key}"))?;
            }
        }
        "array" => {
            for item in value.as_array().context("Expected response array")? {
                response_valid(&rule["items"], item)?;
            }
        }
        kind => ensure!(
            match kind {
                "string" => value.is_string(),
                "integer" => value.as_f64().is_some_and(|n| n.fract() == 0.0),
                "number" => value.is_number(),
                "boolean" => value.is_boolean(),
                _ => false,
            },
            "Expected {kind}"
        ),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn nested_drawing_response_is_checked_before_acceptance() {
        let mut schema = json!({"type":"object","required":["strokes"],"properties":{"strokes":{"type":"array","items":{"type":"array","items":{"type":"number"}}}}});
        validate_schema(&schema).unwrap();
        response_valid(&schema, &json!({"strokes":[[1,2],[3,4]]})).unwrap();
        assert!(response_valid(&schema, &json!({"strokes":[[1,"2"]]})).is_err());
        schema["properties"]["strokes"]["maxItems"] = json!(2);
        assert!(validate_schema(&schema).is_err());
    }

    #[test]
    fn repeated_edges_release_a_join_and_a_disconnected_cycle_still_fails() {
        let mut nodes = json!({
            "first":{"kind":"run","outputs":["x"]},
            "branch":{"kind":"run","after":["first"]},
            "join":{"kind":"run","after":["branch","first","first"],
                    "inputs":{"x":{"node":"first","port":"x"}}},
            "independent":{"kind":"run"}
        });
        assert!(validate(nodes.as_object().unwrap()).is_ok());
        nodes["first"]["after"] = json!(["join"]);
        assert_eq!(
            validate(nodes.as_object().unwrap())
                .unwrap_err()
                .to_string(),
            "Dependency cycle"
        );
    }

    #[test]
    fn fixed_graphs_reject_a_cycle_hidden_by_legacy_save_milestones() {
        let mut graph = json!({
            "review":{"kind":"surface","outputs":["response","document"],"save":{"node":"save","port":"out"}},
            "save":{"kind":"run","inputs":{"answer":{"node":"review","port":"response"}},"outputs":["out"]}
        });
        assert!(validate(graph.as_object().unwrap()).is_ok());
        graph["save"]["operation"] = json!("finalize");
        assert_eq!(
            validate(graph.as_object().unwrap())
                .unwrap_err()
                .to_string(),
            "Dependency cycle"
        );
    }

    // The step 6 rewrite must keep every accept/reject decision and message.
    fn legacy_validate(nodes: &serde_json::Map<String, Value>) -> Result<()> {
        // Legacy document surfaces split response and save into two milestones.
        // Fixed-operation graphs require the submitted nodes themselves to form a DAG.
        let strict = nodes
            .values()
            .any(|n| n["operation"].is_string() || n["kind"] == "mcp_result");
        let mut dependencies = BTreeMap::new();
        for (id, node) in nodes {
            let mut deps = BTreeSet::new();
            if let Some(after) = node.get("after") {
                for predecessor in after.as_array().context("Expected predecessor list")? {
                    let key = predecessor.as_str().context("Invalid predecessor")?;
                    ensure!(nodes.contains_key(key), "Unknown dependency {key}");
                    deps.insert((key, false));
                }
            }
            for reference in node["inputs"]
                .as_object()
                .into_iter()
                .flatten()
                .map(|(_, r)| r)
            {
                let ArtifactRef::Output {
                    node: upstream,
                    port,
                } = ArtifactRef::declared(reference)?
                else {
                    continue;
                };
                let producer = nodes.get(upstream).context("Unknown source node")?;
                ensure!(
                    producer["outputs"]
                        .as_array()
                        .is_some_and(|a| a.contains(&json!(port))),
                    "Unknown output {upstream}/{port}"
                );
                if node["kind"] == "mcp_result" {
                    ensure!(
                        producer["kind"] == "run" && producer["outputs"] == json!([port]),
                        "MCP candidate must be a single-output run"
                    );
                }
                if producer["kind"] == "mcp_result" {
                    ensure!(node["kind"] == "run", "MCP result requires a run input");
                }
                deps.insert((
                    upstream,
                    !strict
                        && (producer["save"]["node"] == id.as_str()
                            || producer["continuation"] == id.as_str())
                        && port == "response",
                ));
            }
            if let Some(target) = node.get("continuation") {
                let driver = nodes
                    .get(target.as_str().context("Invalid continuation")?)
                    .context("Missing continuation")?;
                ensure!(
                    node["kind"] == "surface"
                        && node.get("save").is_some()
                        && driver["kind"] == "expand"
                        && driver["inputs"].as_object().is_some_and(|inputs| inputs
                            .values()
                            .any(|r| r["node"] == id.as_str() && r["port"] == "response")),
                    "Invalid continuation"
                );
            }
            if let Some(save) = node.get("save") {
                let saver = field(save, "node")?;
                let port = field(save, "port")?;
                ensure!(
                    node["kind"] == "surface" && saver != id,
                    "Invalid save binding"
                );
                dependencies.insert((id.as_str(), true), deps);
                let mut completion = BTreeSet::from([(id.as_str(), true)]);
                if let Some(driver) = node["continuation"].as_str() {
                    completion.insert((driver, false));
                }
                if let Some(run) = nodes.get(saver) {
                    ensure!(
                        run["kind"] == "run"
                            && run["outputs"]
                                .as_array()
                                .is_some_and(|a| a.contains(&json!(port)))
                            && run["inputs"]
                                .as_object()
                                .into_iter()
                                .flatten()
                                .any(|(_, r)| r["node"] == id.as_str() && r["port"] == "response"),
                        "Invalid save run"
                    );
                    completion.insert((saver, false));
                }
                dependencies.insert((id.as_str(), false), completion);
            } else {
                dependencies.insert((id.as_str(), false), deps);
            }
        }
        while !dependencies.is_empty() {
            let ready: BTreeSet<_> = dependencies
                .iter()
                .filter(|(_, d)| d.is_empty())
                .map(|(k, _)| *k)
                .collect();
            ensure!(!ready.is_empty(), "Dependency cycle");
            dependencies.retain(|id, deps| {
                deps.retain(|d| !ready.contains(d));
                !ready.contains(id)
            });
        }
        Ok(())
    }

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
        fn chance(&mut self, percent: u64) -> bool {
            self.next() % 100 < percent
        }
    }

    fn random_graph(rng: &mut Rng) -> Value {
        let count = 1 + rng.below(7);
        let ids: Vec<String> = (0..count).map(|i| format!("n{i}")).collect();
        let kinds = ["run", "run", "surface", "expand", "mcp_result"];
        let ports = ["response", "document", "out", "x"];
        let mut nodes = serde_json::Map::new();
        for id in &ids {
            let kind = kinds[rng.below(kinds.len())];
            let mut node = json!({"kind": kind});
            let outputs: Vec<_> = ports.iter().filter(|_| rng.chance(50)).copied().collect();
            node["outputs"] = json!(outputs);
            if rng.chance(40) {
                let after: Vec<_> = (0..1 + rng.below(3))
                    .map(|_| {
                        if rng.chance(90) {
                            ids[rng.below(count)].clone()
                        } else {
                            "missing".into()
                        }
                    })
                    .collect();
                node["after"] = json!(after);
            }
            if rng.chance(70) {
                let mut inputs = serde_json::Map::new();
                for i in 0..1 + rng.below(3) {
                    let source = if rng.chance(90) {
                        ids[rng.below(count)].clone()
                    } else {
                        "missing".into()
                    };
                    let reference = if rng.chance(15) {
                        json!({"input": "package"})
                    } else {
                        json!({"node": source, "port": ports[rng.below(ports.len())]})
                    };
                    inputs.insert(format!("p{i}"), reference);
                }
                node["inputs"] = Value::Object(inputs);
            }
            if rng.chance(30) {
                node["save"] =
                    json!({"node": ids[rng.below(count)], "port": ports[rng.below(ports.len())]});
            }
            if rng.chance(15) {
                node["continuation"] = json!(ids[rng.below(count)]);
            }
            if rng.chance(10) {
                node["operation"] = json!("finalize");
            }
            nodes.insert(id.clone(), node);
        }
        // Plant well-formed document surfaces so the provisional response
        // edge, the saver edge and the continuation edge are all exercised.
        if count >= 2 && rng.chance(60) {
            let surface = ids[rng.below(count)].clone();
            let saver =
                ids[(ids.iter().position(|i| *i == surface).unwrap() + 1 + rng.below(count - 1))
                    % count]
                    .clone();
            nodes.insert(
                surface.clone(),
                json!({
                    "kind": "surface", "outputs": ["response", "document"],
                    "save": {"node": saver, "port": "out"}
                }),
            );
            let saver_node = nodes.get_mut(&saver).unwrap();
            saver_node["kind"] = json!("run");
            saver_node["outputs"] = json!(["out"]);
            saver_node["inputs"] = json!({"answer": {"node": surface, "port": "response"}});
            if rng.chance(40) {
                saver_node["after"] = json!([surface]);
            }
            if count >= 3 && rng.chance(40) {
                let driver = ids
                    .iter()
                    .find(|i| **i != surface && **i != saver)
                    .unwrap()
                    .clone();
                nodes.insert(
                    driver.clone(),
                    json!({
                        "kind": "expand", "outputs": ["x"],
                        "inputs": {"answer": {"node": surface, "port": "response"}}
                    }),
                );
                nodes.get_mut(&surface).unwrap()["continuation"] = json!(driver);
            }
        }
        Value::Object(nodes)
    }

    #[test]
    fn linear_validation_matches_the_previous_fixed_point_on_random_graphs() {
        let mut outcomes = BTreeMap::new();
        let mut planted_ok = 0u32;
        for seed in 1..=20_000u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
            let graph = random_graph(&mut rng);
            let nodes = graph.as_object().unwrap();
            let old = legacy_validate(nodes).map_err(|e| e.to_string());
            let new = validate(nodes).map_err(|e| e.to_string());
            assert_eq!(old, new, "seed {seed}: {graph}");
            if old.is_ok() && nodes.values().any(|n| n.get("save").is_some()) {
                planted_ok += 1;
            }
            *outcomes
                .entry(old.err().unwrap_or_else(|| "ok".into()))
                .or_insert(0u32) += 1;
        }
        // Both branches must be exercised for the comparison to mean anything.
        assert!(
            outcomes.get("ok").copied().unwrap_or(0) > 100,
            "{outcomes:?}"
        );
        assert!(
            outcomes.get("Dependency cycle").copied().unwrap_or(0) > 100,
            "{outcomes:?}"
        );
        assert!(
            planted_ok > 100,
            "planted document surfaces accepted: {planted_ok}"
        );
    }
}
