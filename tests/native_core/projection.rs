use super::*;

fn history(f: &Fixture, cursor: u64) -> Value {
    f.json_command(
        &["provenance", "--task", "task", "history"],
        json!({"cursor":cursor}),
    )
    .unwrap()
}

fn message(private: &str) -> Value {
    json!({"text":format!("message-{private}"),"idempotency_key":"same-message"})
}

/// Insert successive checkpoints through the registry's real history trigger.
/// Times and public positions are fixed so that comparisons need no redaction.
fn registry(private: &str) -> Fixture {
    let f = Fixture::graph_task();
    f.insert("workspace", "w", json!({}));
    f.insert(
        "task",
        "task",
        json!({"workspace":"w","inputs":{"prompt":"prompt-rev"},"work":{}}),
    );
    f.graph("view", json!({})).unwrap();
    let authority = fixture_authority("active");
    let run = format!("run-{private}");
    let filename = format!("{private}.txt");
    let reference = format!("version-{private}");
    let output = format!("model-output-{private}");
    let call = json!({"task":"task","node":"m","attempt":"model-attempt","state":"completed","alias":"local",
        "authority":authority,"bindings":{"request":{"source":"prompt","revision":"prompt-rev"}},"input":"prompt-rev","output":output,"usage":{"output_tokens":12}});
    f.insert("model_call", "model-attempt", call.clone());
    f.insert(
        "run",
        &run,
        json!({"id":run,"task":"task","status":"completed",
        "input_stamp":["active","legacy","legacy"]}),
    );
    f.insert(
        "graph_delivery",
        "published",
        json!({"id":"published","task":"task","workspace":"w","node":"d",
        "authority":authority,"outputs":[filename]}),
    );
    f.insert("request","approval",json!({"id":"approval","task":"task","operation":"preview","state":"pending",
        "revisions":["active","legacy","legacy"],"scope":["source","port","studio"],"details":[run,reference]}));
    let run_state = json!({"authority":authority,"status":"done","id":run,"evidence":{
        "authority":authority,"run":run,"log":run,"input":reference,"outputs":[filename]},
        "requests":{"port":"approval"}});
    let model_state =
        json!({"status":"done","authority":authority,"id":"model-attempt","evidence":call});
    let delivery =
        json!({"authority":authority,"status":"done","id":"published","delivery":"published"});
    let mut g = json!({"revision":1,"nodes":{"r":{"id":"r","kind":"run","title":filename},
        "m":{"id":"m","kind":"model"},"d":{"id":"d","kind":"delivery","after":["r","m"],
        "versions":{"file":{"artifact":reference,"version":2}}}},
        "activity":{"r":run_state,"m":model_state,"d":delivery},"events":[]});
    let rows = [
        json!({"kind":"submitted","actor":"agent","nodes":["r","m","d"],"data":{"authority":authority},"revision":1}),
        json!({"kind":"instruction","actor":"user","node":"task","data":{"authority":authority,"text":format!("instruction-{private}")}}),
        json!({"kind":"done","actor":"host","node":"m","data":model_state}),
        json!({"kind":"done","actor":"host","node":"d","data":delivery}),
        json!({"kind":"stopped","actor":"user","node":"task","data":{"authority":authority,"cancelled":[],"cancelling":[run]}}),
        json!({"kind":"versions_registered","actor":"host","node":"task","data":{"authority":authority,"receipt":"registered"}}),
    ];
    for (index, mut row) in rows.into_iter().enumerate() {
        row["time_ms"] = json!(1000 + index);
        row["cursor"] = json!(index + 1);
        g["events"].as_array_mut().unwrap().push(row);
        f.insert("graph", "task", g.clone());
    }
    f.db.execute(
        "INSERT INTO pv_artifact VALUES(?,'task','decision',1)",
        [&reference],
    )
    .unwrap();
    f.db.execute(
        "INSERT INTO pv_version VALUES(?,1,'task',6,'agent',NULL,NULL,'[]')",
        [&reference],
    )
    .unwrap();
    f.graph("say", message(private)).unwrap();
    f.db.execute("UPDATE objects SET body=json_set(body,'$.events[6].time_ms',1006) WHERE kind='graph' AND id='task'",[]).unwrap();
    f.db.execute(
        "UPDATE pv_point SET event=json_set(event,'$.time_ms',1006) WHERE task='task' AND cursor=7",
        [],
    )
    .unwrap();
    f
}

#[test]
fn message_replay_without_reply_to_requires_visible_original() {
    let mut f = registry("owner");
    let args = message("owner");
    assert_eq!(
        f.graph("say", args.clone()).unwrap(),
        json!({"cursor":7,"revision":1})
    );
    f.rotate("replacement");
    assert!(f
        .graph("say", args)
        .unwrap_err()
        .contains("Message outside current authority"));
    assert_eq!(f.graph("state", json!({})).unwrap()["cursor"], 7);
}

#[test]
fn stopped_run_ids_follow_each_producer_in_receipt_state_and_history() {
    let f = Fixture::graph_task();
    for (id, stamp) in [
        ("visible", json!(["active", "legacy", "legacy"])),
        ("private", json!(["old", "legacy", "legacy"])),
        ("unowned", Value::Null),
    ] {
        f.insert(
            "run",
            id,
            json!({"task":"task","id":id,"status":"running","input_stamp":stamp}),
        );
    }
    let receipt = f.graph("control", json!({"action":"stop"})).unwrap();
    let state = f.graph("state", json!({})).unwrap();
    for payload in [
        receipt,
        state["events"][0]["data"].clone(),
        history(&f, 1)["event"]["data"].clone(),
    ] {
        assert_eq!(payload["cancelling"], json!(["visible"]));
    }
    for id in ["visible", "private", "unowned"] {
        assert_eq!(f.stored("run", id)["status"], "cancel_pending");
    }
}

#[test]
fn same_task_published_source_types_survive_rotation() {
    let mut f = registry("first");
    f.rotate("replacement");
    let catalogue = f.graph("sources", json!({"delivery":"published"})).unwrap();
    assert_eq!(
        catalogue["r"]["execution"]["evidence"],
        json!({"available":["input","log"]})
    );
    assert_eq!(
        catalogue["m"]["execution"]["evidence"],
        json!({"available":["input","output"]})
    );
    assert!(!catalogue.to_string().contains("first"));
    assert_eq!(f.graph("sources", json!({"node":"d"})).unwrap(), catalogue);
    let request = f
        .graph(
            "evidence",
            json!({"delivery":"published","source":"m","type":"output"}),
        )
        .unwrap();
    assert_eq!(request["status"], "permission_required");
    assert!(!request.to_string().contains("model-output"));
    let log = f
        .graph(
            "evidence",
            json!({"delivery":"published","source":"r","type":"log"}),
        )
        .unwrap();
    let mut pending = f
        .graph("requests", json!({}))
        .unwrap()
        .as_array()
        .unwrap()
        .clone();
    pending.sort_by_key(|r| r["evidence_type"].as_str().unwrap_or_default().to_owned());
    assert_eq!(
        pending,
        [
            json!({"id":log["request_id"],"operation":"log","evidence_type":"log","source":"r","delivery":"published"}),
            json!({"id":request["request_id"],"operation":"preview","evidence_type":"output","source":"m","delivery":"published"}),
        ]
    );
    f.insert(
        "revision",
        "model-output-first",
        json!({"result.json":"YXBwcm92ZWQ="}),
    );
    f.decide_graph("once");
    assert_eq!(
        f.graph(
            "evidence",
            json!({"delivery":"published","source":"m","type":"output"})
        )
        .unwrap(),
        json!({"result.json":"YXBwcm92ZWQ="})
    );
}

#[test]
fn closed_state_matches_previous_wire_for_owned_records() {
    let f = registry("compat");
    let mut expected = f.stored("graph", "task");
    let authority = fixture_authority("active");
    expected["authority"] = json!(authority);
    expected["cursor"] = json!(7);
    expected["stop_cursor"] = json!(5);
    expected["turn_scopes"] = json!([]);
    expected["plan_review_required"] = json!(false);
    expected["model_calls"] = json!([f.stored("model_call", "model-attempt")]);
    assert_eq!(f.graph("state", json!({})).unwrap(), expected);

    // Add private storage fields at every copied boundary, including a model
    // call frozen inside an event. Even the owner sees the same wire record.
    let mut stored = f.stored("graph", "task");
    for pointer in [
        "/nodes/d",
        "/nodes/d/versions/file",
        "/activity/r",
        "/activity/r/evidence",
        "/activity/m/evidence/usage",
        "/events/2",
        "/events/2/data",
        "/events/2/data/evidence",
    ] {
        stored.pointer_mut(pointer).unwrap()["future_private"] = json!("canary");
    }
    stored["future_private"] = json!("canary");
    f.insert("graph", "task", stored);
    let mut call = f.stored("model_call", "model-attempt");
    call["future_private"] = json!("canary");
    f.insert("model_call", "model-attempt", call);
    assert_eq!(f.graph("state", json!({})).unwrap(), expected);
}

#[tokio::test]
async fn dual_registry_projection_is_identical_after_each_authority_rotation() -> anyhow::Result<()>
{
    for rotation in ["turn", "flow", "host"] {
        let mut projections = Vec::new();
        for private in ["saffron", "indigo"] {
            let mut f = registry(private);
            let (owned, wait) = f.agent_state_and_wait(0).await?;
            for marker in [
                format!("run-{private}"),
                format!("{private}.txt"),
                format!("model-output-{private}"),
                format!("version-{private}"),
                format!("message-{private}"),
            ] {
                assert!(owned.to_string().contains(&marker));
            }
            assert_eq!(wait["text"], format!("instruction-{private}"));
            assert_eq!(
                history(&f, 6)["decisions"][0]["artifact"],
                format!("version-{private}")
            );
            assert_eq!(
                f.graph("requests", json!({}))
                    .unwrap()
                    .as_array()
                    .unwrap()
                    .len(),
                1
            );
            assert_eq!(f.graph("say", message(private)).unwrap()["cursor"], 7);

            match rotation {
                "turn" => f.rotate("next"),
                "flow" => f.insert(
                    "workspace",
                    "w",
                    json!({"policy":{"revision":"changed","flows":[]}}),
                ),
                _ => f.insert(
                    "host_policy",
                    "active",
                    json!({"revision":"changed","default":"ask","effects":[]}),
                ),
            }
            // A new, visible instruction makes equality on pages and waits non-vacuous.
            let authority = f.graph("state", json!({})).unwrap()["authority"].clone();
            let mut g = f.stored("graph", "task");
            let current_stamp = match rotation {
                "turn" => json!(["next", "legacy", "legacy"]),
                "flow" => json!(["active", "changed", "legacy"]),
                _ => json!(["active", "legacy", "changed"]),
            };
            f.insert(
                "run",
                "current",
                json!({"task":"task","status":"completed","input_stamp":current_stamp}),
            );
            for row in [
                json!({"cursor":8,"time_ms":1200,"kind":"extension","actor":"host","data":{"text":private,"authority":authority}}),
                json!({"cursor":9,"time_ms":1201,"kind":"instruction","actor":"user","node":"task","data":{"text":"continue","authority":authority}}),
                json!({"cursor":10,"time_ms":1202,"kind":"stopped","actor":"user","node":"task",
                    "data":{"authority":authority,"cancelled":[],"cancelling":[format!("run-{private}"),"current"]}}),
            ] {
                g["events"].as_array_mut().unwrap().push(row);
                f.insert("graph", "task", g.clone());
            }
            let (state, wait) = f.agent_state_and_wait(0).await?;
            assert_eq!(state["activity"]["m"], json!({"status":"done"}));
            assert_eq!(
                state["model_calls"],
                json!([{"node":"m","state":"completed"}])
            );
            assert_eq!(state["events"].as_array().unwrap().len(), 2);
            assert_eq!(state["events"][1]["data"]["cancelling"], json!(["current"]));
            assert_eq!(state["stop_cursor"], 10);
            assert_eq!(wait["text"], "continue");
            let mut reads = vec![state, wait];
            for cursor in 1..=10 {
                reads.push(history(&f, cursor));
                reads.push(
                    f.json_command(
                        &["plan", "history", "--task", "task"],
                        json!({"limit":1,"after":cursor}),
                    )
                    .unwrap(),
                );
                reads.push(f.graph("state", json!({"after":cursor})).unwrap());
                reads.push(
                    f.graph("conversation", json!({"limit":1,"after":cursor}))
                        .unwrap(),
                );
            }
            for (action, args) in [
                ("view", json!({})),
                ("requests", json!({})),
                ("sources", json!({"node":"r"})),
                ("sources", json!({"delivery":"published"})),
            ] {
                reads.push(f.graph(action, args).unwrap());
            }
            let old_instruction = f
                .json_command(
                    &["provenance", "--task", "task", "read-instruction"],
                    json!({"cursor":2}),
                )
                .unwrap_err();
            reads.push(json!(old_instruction));
            reads.push(
                f.json_command(
                    &["provenance", "--task", "task", "read-instruction"],
                    json!({"cursor":9}),
                )
                .unwrap(),
            );
            let denied = f.graph("say", message(private)).unwrap_err();
            assert!(denied.contains("outside current authority"));
            reads.push(json!(denied));
            assert!(!json!(reads).to_string().contains(private));
            projections.push(reads);
        }
        assert_eq!(projections[0], projections[1], "{rotation}");
    }
    Ok(())
}

#[test]
fn current_consumer_projects_only_bindings_from_visible_bridge_calls() {
    let mut f = Fixture::graph_task();
    f.graph("view", json!({})).unwrap();
    let old = fixture_authority("active");
    let current = fixture_authority("replacement");
    let binding = |name: &str| {
        json!({"source":format!("artifact-{name}"),"call":format!("call-{name}"),
        "revision":format!("revision-{name}"),"tool":"app/choose"})
    };
    let accepted = |cursor, name: &str, authority: &str| {
        json!({"cursor":cursor,"kind":"mcp_result","actor":"host","node":"bridge",
        "data":{"authority":authority,"artifact":binding(name)["source"],"call":binding(name)["call"]}})
    };
    let mut graph = json!({"revision":1,"control":"paused","nodes":{"consumer":{"id":"consumer","kind":"run"}},"activity":{},
        "events":[accepted(1,"old",&old)]});
    f.insert("graph", "task", graph.clone());
    f.rotate("replacement");
    graph["events"]
        .as_array_mut()
        .unwrap()
        .push(accepted(2, "current", &current));
    let mut task = f.stored("task", "task");
    task["inputs"]["artifact-task-input"] = json!("input-revision");
    f.insert("task", "task", task);
    let legacy =
        |name: &str| json!({"source":binding(name)["source"],"revision":binding(name)["revision"]});
    let input = json!({"source":"artifact-task-input","revision":"input-revision"});
    let bindings = json!({"prior":binding("old"),"current":binding("current"),"unknown":binding("missing"),
        "legacy-old":legacy("old"),"legacy-current":legacy("current"),"input":input});
    let consumer = json!({"authority":current,"status":"done","bindings":bindings});
    graph["activity"]["consumer"] = consumer.clone();
    graph["events"]
        .as_array_mut()
        .unwrap()
        .push(json!({"cursor":3,"kind":"done","node":"consumer","data":consumer}));
    f.insert("graph", "task", graph);
    let expected =
        json!({"current":binding("current"),"legacy-current":legacy("current"),"input":input});
    let state = f.graph("state", json!({})).unwrap();
    let historical = history(&f, 3);
    for projected in [
        &state["activity"]["consumer"],
        &state["events"][1]["data"],
        &historical["nodes"]["consumer"]["activity"],
        &historical["event"]["data"],
    ] {
        assert_eq!(projected["bindings"], expected);
    }
}

#[test]
fn model_input_follows_request_producer_in_ledger_and_frozen_evidence() {
    let f = Fixture::graph_task();
    f.graph("view", json!({})).unwrap();
    let current = fixture_authority("active");
    for (producer, turn) in [("visible", "active"), ("private", "old")] {
        f.insert(
            "run",
            producer,
            json!({"task":"task","input_stamp":[turn,"legacy","legacy"]}),
        );
    }
    let call = |producer: &str| {
        json!({"task":"task","node":"model","state":"completed","authority":current,
        "attempt":"model-call","input":format!("{producer}-revision"),"input_origin":format!("{producer}-spool"),
        "bindings":{"request":{"revision":format!("{producer}-revision"),"run":producer,"spool":format!("{producer}-spool")}}})
    };
    // The frozen event and ledger can differ. Each must check its own binding.
    for (frozen, live) in [("visible", "private"), ("private", "visible")] {
        let activity = json!({"status":"done","authority":current,"evidence":call(frozen)});
        f.insert("model_call", "model-call", call(live));
        f.insert("graph","task",json!({"revision":1,"control":"paused","activity":{"model":activity},
            "nodes":{"model":{"id":"model","kind":"model"}},"events":[{"kind":"done","cursor":1,"node":"model","data":activity}]}));
        let state = f.graph("state", json!({})).unwrap();
        for (projected, producer) in [
            (&state["model_calls"][0], live),
            (&state["activity"]["model"]["evidence"], frozen),
            (&state["events"][0]["data"]["evidence"], frozen),
        ] {
            if producer == "visible" {
                assert_eq!(projected, &call(producer));
            } else {
                assert_eq!(projected["bindings"], json!({}));
                assert!(projected.get("input").is_none());
                assert!(projected.get("input_origin").is_none());
            }
        }
    }
}

#[test]
fn rotated_save_and_confirmation_targets_expose_only_public_endpoints() {
    let mut f = registry("targets");
    let mut graph = f.stored("graph", "task");
    let reference = json!({"node":"d","port":"document","input":"private-input","attempt":"private-attempt","revision":"private-revision"});
    graph["nodes"]["r"]["save"] = reference.clone();
    graph["nodes"]["m"]["confirm_delivery"] = reference;
    graph["control"] = json!("paused");
    f.insert("graph", "task", graph);
    f.rotate("replacement");
    let nodes = &f.graph("state", json!({})).unwrap()["nodes"];
    assert_eq!(nodes["r"]["save"], json!({"node":"d","port":"document"}));
    assert_eq!(nodes["m"]["confirm_delivery"], json!({"node":"d"}));
}

#[test]
fn malformed_node_metadata_is_rejected_on_submit_and_omitted_from_legacy_reads() {
    let f = Fixture::graph_task();
    let mut node = Fixture::surface("choice");
    let args =
        |node: &Value| json!({"base_revision":0,"idempotency_key":"metadata","nodes":[node]});
    node["title"] = json!({"bad":true});
    assert!(f
        .graph("submit", args(&node))
        .unwrap_err()
        .contains("Expected string title"));
    let state = f.graph("state", json!({})).unwrap();
    assert_eq!(state["revision"], 0);
    assert_eq!(state["nodes"], json!({}));
    node["title"] = json!("Choose");
    f.graph("submit", args(&node)).unwrap();
    let mut stored = f.stored("graph", "task");
    stored["nodes"]["choice"]["title"] = json!({"old":"invalid"});
    f.insert("graph", "task", stored);
    for action in ["view", "state"] {
        let public = &f.graph(action, json!({})).unwrap()["nodes"]["choice"];
        assert!(public.get("title").is_none());
        assert_eq!(public["panel"], "choice");
        assert_eq!(public["package"]["declaration"]["title"], "Choose");
    }
}

#[test]
fn legacy_response_schema_preserves_nested_rules_and_literal_choices() {
    use base64::{engine::general_purpose::STANDARD, Engine};
    let f = Fixture::graph_task();
    let authority = fixture_authority("active");
    let schema = json!({"type":"object","title":"Mark points","description":"Choose a drawing","additionalProperties":false,
        "required":["points"],"enum":[{"points":[1,2]}],
        "properties":{"points":{"type":"array","items":{"type":"integer","enum":[1,2]},"enum":[[1,2]]}}});
    let manifest = json!({"version":1,"entry":"panel.html","files":{"panel.html":"Choose points"},
        "bindings":[],"response":schema});
    f.insert(
        "revision",
        "legacy-ui",
        json!({"package.json":STANDARD.encode(manifest.to_string())}),
    );
    f.insert("graph","task",json!({"revision":1,"control":"paused",
        "nodes":{"s":{"kind":"surface","id":"s","package":"ui","response":schema,"outputs":["response"]}},
        "activity":{"s":{"status":"waiting","id":"panel","authority":authority,"bindings":{"ui":{"revision":"legacy-ui"}}}},
        "events":[{"cursor":1,"kind":"submitted","nodes":["s"],"data":{"authority":authority}}]}));
    let panel = json!({"node":"s","request":"panel"});
    assert_eq!(
        f.graph("panel", panel.clone()).unwrap()["html"],
        "Choose points"
    );
    assert_eq!(
        f.graph("state", json!({})).unwrap()["nodes"]["s"]["response"],
        schema
    );
    f.graph("viewed", panel).unwrap();
    assert!(f
        .graph(
            "respond",
            json!({"node":"s","request":"panel","value":{"points":[2,1]}})
        )
        .unwrap_err()
        .contains("Invalid response choice"));
    f.graph(
        "respond",
        json!({"node":"s","request":"panel","value":{"points":[1,2]}}),
    )
    .unwrap();
}

#[tokio::test]
async fn mixed_producers_withhold_old_revision_from_every_serialized_read() -> anyhow::Result<()> {
    let f = Fixture::graph_task();
    f.graph("view", json!({})).unwrap();
    let current = fixture_authority("active");
    let old = fixture_authority("retired");
    let secret = "revision-private-producer-3762";
    let run = json!({"run":"old-run","spool":secret,"revision":secret});
    let response = json!({"revision":secret});
    let artifact = json!({"source":"artifact-private","call":"bridge-call","revision":secret});
    let output = json!({"node":"producer","port":"out"});
    let edge = json!({"node":"producer","port":"out","revision":secret});
    let call = json!({"task":"task","node":"model","attempt":"call","state":"completed",
        "authority":current,"input":secret,"input_origin":secret});
    let route = json!({"operation":"preview","origin":secret,"destination":"studio","source":output,"revision":secret});
    let consumer = json!({"id":"reader","status":"done","authority":current,
        "bindings":{"file":run,"answer":response,"bridge":artifact},"requests":{"file":"preview"}});
    let model = json!({"id":"call","status":"done","authority":current,"bindings":{"request":run},"evidence":call});
    let mut graph = json!({"control":"paused","revision":1,"events":[],
      "nodes":{"producer":{"id":"producer","kind":"run"},"surface":{"id":"surface","kind":"surface"},
        "model":{"id":"model","kind":"model","inputs":{"request":output}},
        "bridge":{"id":"bridge","kind":"mcp_result"},
        "reader":{"id":"reader","kind":"surface","save":edge,"confirm_delivery":{"node":"producer","attempt":secret,"revision":secret},
        "inputs":{"file":edge,"answer":{"node":"surface","port":"response"},"bridge":{"node":"bridge","port":"result"}}}},
      "activity":{"reader":consumer,"model":model,
        "surface":{"status":"done","authority":old,"response":true,"outputs":{"response":response}},
        "producer":{"status":"done","authority":old,"outputs":{"out":run}},
        "bridge":{"status":"done","authority":old,"outputs":{"result":artifact}}}});
    f.insert(
        "run",
        "old-run",
        json!({"task":"task","input_stamp":["retired","legacy","legacy"]}),
    );
    f.insert("model_call", "call", call);
    f.insert(
        "request",
        "preview",
        json!({"id":"preview","task":"task","state":"pending","operation":"preview",
        "scope":[secret,"file","studio"],"details":["reader",secret],"route":route,
        "revisions":["active","legacy","legacy"]}),
    );
    f.insert(
        "intent",
        "task",
        json!({"id":"intent","task":"task","status":"decided","turn_scope":true,
        "routes":[route],"stamp":["active","legacy","legacy"]}),
    );
    let rows = [
        json!({"kind":"submitted","actor":"agent","nodes":["reader","model"],"data":{"authority":current}}),
        json!({"kind":"responded","actor":"user","node":"surface","data":{"authority":old,"revision":secret,"response":true}}),
        json!({"kind":"mcp_result","actor":"host","node":"bridge","data":{"authority":old,"call":"bridge-call","artifact":"artifact-private"}}),
        json!({"kind":"done","actor":"host","node":"reader","data":consumer}),
        json!({"kind":"done","actor":"host","node":"model","data":model}),
        json!({"kind":"saved","actor":"host","node":"reader","data":{"authority":current,"run":"old-run","revision":secret}}),
        json!({"kind":"instruction","actor":"user","node":"task","data":{"authority":current,"text":"continue"}}),
    ];
    for (index, mut row) in rows.into_iter().enumerate() {
        row["cursor"] = json!(index + 1);
        graph["events"].as_array_mut().unwrap().push(row);
        f.insert("graph", "task", graph.clone());
    }
    let (state, wait) = f.agent_state_and_wait(0).await?;
    assert_eq!(wait["text"], "continue");
    assert_eq!(state["model_calls"][0]["attempt"], "call");
    assert_eq!(state["activity"]["reader"]["bindings"], json!({}));
    let requests = f.graph("requests", json!({})).unwrap();
    assert_eq!(requests[0]["node"], "reader");
    assert_eq!(requests[0]["port"], "file");
    assert_eq!(requests[0]["source"], "producer");
    assert_eq!(requests[0]["source_port"], "out");
    assert!(requests[0].get("details").is_none());
    assert!(requests[0].get("revision").is_none());
    let conversation = f.graph("conversation", json!({})).unwrap();
    assert_eq!(conversation["items"][0]["text"], "continue");
    for (name, value) in [
        ("ledger", &state["model_calls"]),
        ("graph state", &state),
        ("wait", &wait),
        ("requests", &requests),
        ("conversation", &conversation),
        ("view", &f.graph("view", json!({})).unwrap()),
    ] {
        assert!(
            !value.to_string().contains(secret),
            "{name} exposed a producer revision"
        );
    }
    for cursor in 1..=7 {
        assert!(
            !history(&f, cursor).to_string().contains(secret),
            "history at {cursor}"
        );
    }
    Ok(())
}

#[test]
fn bare_response_binding_requires_the_declared_surface_and_frozen_revision() {
    let f = Fixture::graph_task();
    let owner = fixture_authority("active");
    let binding = json!({"revision":"answer-v1"});
    let consumer = json!({"status":"done","authority":owner,"bindings":{"valid":binding,"wrong_node":binding,
        "wrong_port":binding,"wrong_revision":{"revision":"unknown"}}});
    let reference = json!({"node":"first","port":"response"});
    let graph = json!({"revision":1,"control":"paused","nodes":{
        "first":{"kind":"surface"},"other":{"kind":"surface"},"reader":{"kind":"run","inputs":{
        "valid":reference,"wrong_revision":reference,"wrong_node":{"node":"other","port":"response"},
        "wrong_port":{"node":"first","port":"document"}}}},
        "activity":{"first":{"status":"done"},"other":{"status":"done"},"reader":consumer},"events":[
        {"cursor":1,"kind":"responded","actor":"user","node":"first","data":{"revision":"answer-v1","authority":owner}},
        {"cursor":2,"kind":"done","actor":"host","node":"reader","data":consumer}]});
    f.graph("view", json!({})).unwrap();
    f.insert("graph", "task", graph);
    let state = f.graph("state", json!({})).unwrap();
    assert_eq!(
        state["activity"]["reader"]["bindings"],
        json!({"valid":binding})
    );
    assert_eq!(
        history(&f, 2)["event"]["data"]["bindings"],
        json!({"valid":binding})
    );
}

#[test]
fn legacy_model_input_requires_matching_attempt_revision_origin_and_producer() {
    let f = Fixture::graph_task();
    f.graph("view", json!({})).unwrap();
    let owner = fixture_authority("active");
    let call = json!({"node":"model","task":"task","state":"completed","attempt":"first","authority":owner,
        "input":"revision","input_origin":"origin"});
    for (id, turn) in [("current", "active"), ("old", "expired")] {
        f.insert(
            "run",
            id,
            json!({"task":"task","input_stamp":[turn,"legacy","legacy"]}),
        );
    }
    f.insert("model_call", "first", call.clone());
    for (id, revision, origin, producer, visible) in [
        ("first", "revision", "origin", "current", true),
        ("different", "revision", "origin", "current", false),
        ("first", "unrelated", "origin", "current", false),
        ("first", "revision", "different", "current", false),
        ("first", "revision", "origin", "old", false),
    ] {
        let frozen = json!({"id":id,"status":"done","authority":owner,
            "bindings":{"request":{"run":producer,"revision":revision,"spool":origin}}});
        let event = json!({"cursor":1,"kind":"done","actor":"host","node":"model","data":frozen});
        let state = json!({"id":"replacement","status":"done","authority":owner,"evidence":call});
        f.insert(
            "graph",
            "task",
            json!({"revision":1,"control":"paused","events":[event],
            "nodes":{"model":{"kind":"model"}},"activity":{"model":state}}),
        );
        let state = f.graph("state", json!({})).unwrap();
        for result in [
            &state["model_calls"][0],
            &state["activity"]["model"]["evidence"],
        ] {
            assert_eq!(result.get("input").is_some(), visible);
            assert_eq!(result.get("input_origin").is_some(), visible);
        }
    }
}

#[test]
fn stored_edge_decorations_are_optional_and_submission_is_strict() {
    let f = Fixture::graph_task();
    let mut node = Fixture::surface("review");
    node["inputs"]["ui"]["revision"] = json!({"malformed":true});
    let args = |node: &Value| json!({"nodes":[node],"idempotency_key":"edge","base_revision":0});
    assert!(f.graph("submit", args(&node)).is_err());
    node["inputs"]["ui"]
        .as_object_mut()
        .unwrap()
        .remove("revision");
    f.graph("submit", args(&node)).unwrap();
    let mut graph = f.stored("graph", "task");
    let edge = json!({"node":"up","port":"document","attempt":false,"revision":["bad"]});
    graph["nodes"]["review"]["inputs"]["file"] = edge.clone();
    graph["nodes"]["review"]["save"] = edge.clone();
    graph["nodes"]["review"]["confirm_delivery"] = edge;
    f.insert("graph", "task", graph);
    for op in ["view", "state"] {
        let node = &f.graph(op, json!({})).unwrap()["nodes"]["review"];
        let endpoint = json!({"node":"up","port":"document"});
        assert_eq!(node["inputs"]["file"], endpoint);
        assert_eq!(node["save"], endpoint);
        assert_eq!(node["confirm_delivery"], json!({"node":"up"}));
    }
}

#[test]
fn pending_publication_projects_endpoints_across_producer_authority_change() {
    for rotated in [false, true] {
        let mut f = Fixture::graph_task();
        let binding = json!({"run":"first","spool":"test@demo","revision":"original-file"});
        f.insert(
            "run",
            "first",
            json!({"task":"task","input_stamp":["active","legacy","legacy"],
            "port_revisions":{"out":binding}}),
        );
        f.insert("graph","task",json!({"revision":1,"events":[],
            "nodes":{"write":{"kind":"run","id":"write","outputs":["out"]}},
            "activity":{"write":{"id":"first","status":"done","authority":fixture_authority("active"),"outputs":{"out":binding}}}}));
        if rotated {
            f.rotate("replacement");
        }
        f.graph("submit",json!({"base_revision":1,"idempotency_key":"publish","nodes":[{
            "kind":"delivery","id":"publish","inputs":{"report":{"node":"write","port":"out"}},"outputs":[]}]})).unwrap();
        let requests = f.graph("requests", json!({})).unwrap();
        let shown = &requests[0];
        let stored = f.stored("request", shown["id"].as_str().unwrap());
        assert_eq!(stored["route"]["revision"], "original-file");
        assert_eq!(stored["details"][1], "original-file");
        assert_eq!(shown["node"], "publish");
        assert_eq!(shown["port"], "report");
        assert_eq!(shown["source"], "write");
        assert_eq!(shown["source_port"], "out");
        assert_eq!(requests.to_string().contains("original-file"), !rotated);
    }
}

#[test]
fn named_request_details_check_sibling_artifact_ownership() {
    let f = Fixture::graph_task();
    let owner = fixture_authority("active");
    let old = fixture_authority("earlier");
    let graph = json!({"revision":1,"control":"paused","nodes":{"consumer":{"kind":"run",
        "inputs":{"public":{"input":"package"},"private":{"node":"bridge","port":"result"}}}},
        "activity":{"consumer":{"id":"consumer-attempt","authority":owner,"status":"permission_required",
        "requests":{"public":"approval"}},"bridge":{"status":"done","authority":old,
        "outputs":{"result":{"source":"artifact-private","call":"old-call","revision":"private-rev"}}}},
        "events":[{"cursor":1,"actor":"host","kind":"mcp_result","node":"bridge",
            "data":{"authority":old,"artifact":"artifact-private","call":"old-call"}}]});
    f.insert("graph", "task", graph);
    f.insert("request","approval",json!({"task":"task","state":"pending","operation":"input",
        "scope":["package","panel","worker","public"],"route":{"revision":"panel","source":{"input":"package"}},
        "details":["instance",["consume"],[],"public",{"public":"package","private":"artifact-private"}],
        "revisions":["active","legacy","legacy"]}));
    let requests = f.graph("requests", json!({})).unwrap();
    assert_eq!(requests[0]["revision"], "panel");
    assert_eq!(requests[0]["details"][4], json!({"public":"package"}));
    assert!(!requests.to_string().contains("artifact-private"));
}

#[test]
fn review_blocks_and_approval_require_the_attempts_frozen_port() {
    let f = Fixture::graph_task();
    let selected = json!([{"artifact":"minutes","version":1,"block":"p0"}]);
    let binding = json!({"revision":"selected-text","blocks":selected});
    let activity = json!({"id":"narrow","authority":fixture_authority("active"),"status":"permission_required",
        "bindings":{"minutes":binding},"requests":{"minutes":"approval"}});
    f.insert(
        "graph",
        "task",
        json!({"revision":1,"control":"paused","events":[],
        "nodes":{"review":{"kind":"run","inputs":{"minutes":{"input":"package"}}}},
        "activity":{"review":activity}}),
    );
    let scope = json!([selected, "spool", "selected-text"]);
    let details = json!(["instance",["review"],[],"minutes",{"minutes":"graph-narrow-minutes"}]);
    f.insert(
        "request",
        "approval",
        json!({"task":"task","state":"pending","operation":"block_input",
        "revisions":["active","legacy","legacy"],"graph_attempt":"narrow","graph_port":"minutes",
        "scope":scope,"details":details}),
    );
    let frozen = json!({"task":"task","bindings":{"minutes":binding}});
    f.insert("review_input", "another-attempt", frozen.clone());
    for (record, visible) in [
        (json!({"task":"task","bindings":{"other":binding}}), false),
        (
            json!({"task":"other","bindings":{"minutes":binding}}),
            false,
        ),
        (
            json!({"task":"task","bindings":{"minutes":{"revision":"other","blocks":selected}}}),
            false,
        ),
        (
            json!({"task":"task","bindings":{"minutes":{"revision":"selected-text","blocks":[]}}}),
            false,
        ),
        (frozen, true),
    ] {
        f.insert("review_input", "narrow", record);
        let state = f.graph("state", json!({})).unwrap();
        let pending = f.graph("requests", json!({})).unwrap();
        assert_eq!(
            state["activity"]["review"]["bindings"].get("minutes"),
            visible.then_some(&binding)
        );
        assert_eq!(pending[0].get("scope"), visible.then_some(&scope));
        assert_eq!(pending[0].get("details"), visible.then_some(&details));
    }
    // Earlier requests were linked only by the activity's per-port request ID.
    let mut request = f.stored("request", "approval");
    request.as_object_mut().unwrap().remove("graph_attempt");
    request.as_object_mut().unwrap().remove("graph_port");
    f.insert("request", "approval", request.clone());
    assert_eq!(f.graph("requests", json!({})).unwrap()[0]["scope"], scope);
    request["graph_attempt"] = json!("another-attempt");
    f.insert("request", "approval", request);
    assert!(f.graph("requests", json!({})).unwrap()[0]
        .get("scope")
        .is_none());
}

#[test]
fn confirmation_attempt_is_owned_at_response_cursor() {
    let f = Fixture::graph_task();
    f.graph("view", json!({})).unwrap();
    let owner = fixture_authority("active");
    let actions =
        json!([{"node":"delivery","attempt":"original"},{"node":"delivery","attempt":"later"}]);
    let response = json!({"cursor":1,"kind":"responded","actor":"user","node":"review",
        "data":{"authority":owner,"request":"review-id","confirmations":actions}});
    let mut graph = json!({"revision":1,"control":"paused","events":[response],
        "nodes":{"delivery":{"kind":"delivery"},"review":{"kind":"surface"}},
        "activity":{"delivery":{"id":"original","status":"queued","identity_authority":owner},
                    "review":{"id":"review-id","status":"done","authority":owner,"confirmations":actions}}});
    let expected = json!([{"node":"delivery","attempt":"original"},{"node":"delivery"}]);
    for cursor in 1..=3 {
        if cursor > 1 {
            graph["events"].as_array_mut().unwrap().push(
                json!({"cursor":cursor,"kind":"paused","actor":"user","data":{"authority":owner}}),
            );
        }
        if cursor == 3 {
            graph["activity"]["delivery"]["id"] = json!("later");
        }
        f.insert("graph", "task", graph.clone());
        let state = f.graph("state", json!({})).unwrap();
        assert_eq!(state["events"][0]["data"]["confirmations"], expected);
        assert_eq!(state["activity"]["review"]["confirmations"], expected);
        assert_eq!(history(&f, 1)["event"]["data"]["confirmations"], expected);
    }
}

#[test]
fn evidence_delivery_rejects_bad_selectors_and_omits_bad_stored_labels() {
    let f = registry("evidence");
    for selector in [json!({"bad":"label"}), json!(false), Value::Null] {
        let err = f
            .graph(
                "evidence",
                json!({"delivery":selector,"node":"d","source":"m","type":"output"}),
            )
            .unwrap_err();
        assert!(err.contains("Expected string delivery"));
    }
    assert_eq!(
        f.db.query_row(
            "SELECT count(*) FROM objects WHERE kind='graph_evidence_request'",
            [],
            |r| r.get::<_, u64>(0)
        )
        .unwrap(),
        0
    );
    let receipt = f
        .graph(
            "evidence",
            json!({"delivery":"published","source":"m","type":"output"}),
        )
        .unwrap();
    let id = receipt["request_id"].as_str().unwrap();
    let mut request = f.stored("request", id);
    request["evidence_delivery"] = json!({"invalid":"stored"});
    f.insert("request", id, request);
    let list = f.graph("requests", json!({})).unwrap();
    assert!(list
        .as_array()
        .unwrap()
        .contains(&json!({"id":id,"operation":"preview","evidence_type":"output","source":"m"})));
}

#[test]
fn published_model_input_remains_requestable_across_producer_authority() {
    let f = registry("published");
    let mut graph = f.stored("graph", "task");
    f.insert(
        "run",
        "earlier",
        json!({"task":"task","input_stamp":["old","legacy","legacy"]}),
    );
    let call = &mut graph["activity"]["m"]["evidence"];
    call["input"] = json!("older-input-revision");
    call["bindings"]["request"] = json!({"revision":"older-input-revision","run":"earlier"});
    graph["control"] = json!("paused");
    f.insert("graph", "task", graph);
    for args in [json!({"delivery":"published"}), json!({"node":"d"})] {
        let sources = f.graph("sources", args).unwrap();
        let evidence = &sources["m"]["execution"]["evidence"];
        assert_eq!(evidence["available"], json!(["input", "output"]));
        assert!(evidence.get("input").is_none());
        assert!(evidence["output"].is_string());
        assert!(!sources.to_string().contains("older-input-revision"));
    }
    let request = f
        .graph(
            "evidence",
            json!({"delivery":"published","source":"m","type":"input"}),
        )
        .unwrap();
    assert_eq!(request["status"], "permission_required");
    let stored = f.stored("request", request["request_id"].as_str().unwrap());
    assert_eq!(stored["details"], json!(["older-input-revision"]));
}

#[tokio::test]
async fn caught_up_wait_skips_historical_surface_proofs() -> anyhow::Result<()> {
    use rmcp::model::CallToolRequestParams;
    let mut f = Fixture::graph_task();
    begin_agent_turn(&mut f);
    let peer = delegated_peer(&f).await?;
    f.insert("graph", "task", json!({"revision":1,"control":"paused","nodes":{},
        "activity":{},"events":[
            {"cursor":1,"kind":"waiting","actor":"host","node":"panel","data":{"id":"old"}},
            {"cursor":2,"kind":"responded","actor":"user","node":"panel","data":{"request":"old"}}]}));
    // An idle poll must not even decode the historical ready marker.
    f.db.execute(
        "INSERT INTO objects VALUES('graph_ready','old','invalid json')",
        [],
    )?;
    let reply = peer
        .call_tool(
            CallToolRequestParams::new("an_graph_wait").with_arguments(
                json!({"after":2,"timeout_seconds":0})
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        )
        .await?;
    assert_ne!(reply.is_error, Some(true));
    let wait: Value = serde_json::from_str(&reply.content[0].as_text().unwrap().text)?;
    assert_eq!(wait["cursor"], 2);
    assert_eq!(wait["reason"], "timeout");
    peer.cancel().await?;
    Ok(())
}

#[test]
fn malformed_model_usage_is_omitted_without_hiding_the_graph() {
    let f = registry("usage");
    let mut call = f.stored("model_call", "model-attempt");
    call["usage"] = json!({"input_tokens":1.0,"output_tokens":12});
    f.insert("model_call", "model-attempt", call.clone());
    let mut graph = f.stored("graph", "task");
    graph["activity"]["m"]["evidence"] = call;
    f.insert("graph", "task", graph);
    let state = f.graph("state", json!({})).unwrap();
    let usage = &state["activity"]["m"]["evidence"]["usage"];
    assert_eq!(usage, &json!({"output_tokens":12}), "{state}");
    for bad in [json!("lots"), json!({"input_tokens":"x"})] {
        let mut call = f.stored("model_call", "model-attempt");
        call["usage"] = bad;
        f.insert("model_call", "model-attempt", call);
        f.graph("state", json!({})).unwrap();
        f.graph("view", json!({})).unwrap();
    }
}

#[test]
fn studio_view_shows_the_plan_head_only_to_its_authority() {
    let mut f = registry("plan");
    let mut task = f.stored("task", "task");
    task["plan_review_required"] = json!(true);
    f.insert("task", "task", task);
    let mut graph = f.stored("graph", "task");
    graph["plan"] = json!({"plan_id":"p","plan_revision":2,"digest":"d","status":"pending","cursor":3,
        "authority":fixture_authority("active")});
    f.insert("graph", "task", graph);
    let view = f.graph("view", json!({})).unwrap();
    assert_eq!(view["plan_review_required"], true);
    assert_eq!(view["plan"]["digest"], "d");
    assert_eq!(view["plan"]["status"], "pending");
    f.rotate("next");
    let view = f.graph("view", json!({})).unwrap();
    assert_eq!(
        view["plan"],
        json!({"plan_id":"p","plan_revision":2,"status":"authority_changed"})
    );
}
