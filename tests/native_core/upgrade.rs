//! Registry objects captured by the 5ca5eb38 binary after graph submission.
use super::*;

fn registry(reviewed: bool) -> Fixture {
    load_registry(if reviewed {
        include_str!("fixtures/v1-reviewed.json")
    } else {
        include_str!("fixtures/v1-unreviewed.json")
    })
}

fn load_registry(contents: &str) -> Fixture {
    let mut f = Fixture::new();
    type HistoryPoint = (String, u64, u64, Option<String>, Option<String>);
    #[derive(serde::Deserialize)]
    struct Registry {
        objects: Vec<(String, String, Value)>,
        pv_point: Vec<HistoryPoint>,
        pv_node: Vec<(String, String, u64)>,
        pv_node_history: Vec<(String, String, u64, String)>,
    }
    let rows: Registry = serde_json::from_str(contents).unwrap();
    for (kind, key, body) in rows.objects {
        f.insert(&kind, &key, body);
    }
    f.db.execute_batch(include_str!("../../src/provenance/schema.sql"))
        .unwrap();
    for row in rows.pv_point {
        f.db.execute("INSERT INTO pv_point VALUES(?,?,?,?,?)", row)
            .unwrap();
    }
    for row in rows.pv_node {
        f.db.execute("INSERT INTO pv_node VALUES(?,?,?)", row)
            .unwrap();
    }
    for row in rows.pv_node_history {
        f.db.execute("INSERT INTO pv_node_history VALUES(?,?,?,?)", row)
            .unwrap();
    }
    f.insert("turn", "task", json!("active"));
    f.turn = Some("active".into());
    f
}

fn answer(f: &Fixture, row: &Value) -> Result<Value, String> {
    f.json_command(
        &[
            "decision",
            "answer",
            "--task",
            "task",
            "--node",
            row["node"].as_str().unwrap(),
            "--request",
            row["request"].as_str().unwrap(),
            "--json",
            "-",
        ],
        json!({"confirmed":true}),
    )
}

async fn legacy_peer(f: &Fixture) -> anyhow::Result<AgentPeer> {
    use rmcp::{transport::TokioChildProcess, ServiceExt};

    let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_an"));
    cmd.args(["mcp", "--task", "task"])
        .env("AN_HOME", &f.root)
        .env("AN_TURN", "active");
    Ok(().serve(TokioChildProcess::new(cmd)?).await?)
}

#[tokio::test]
async fn v1_reviewed_submission_acknowledges_through_its_explicit_instruction() -> anyhow::Result<()>
{
    let f = load_registry(include_str!("fixtures/v1-reviewed-ack.json"));
    let unread = || {
        let batch = f.graph("wake-batch", json!({"after":0})).unwrap();
        batch["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["reason"] == "instruction_received")
            .map(|item| item["event"]["cursor"].as_u64().unwrap())
            .collect::<Vec<_>>()
    };
    assert!(unread().is_empty());
    let peer = legacy_peer(&f).await?;
    let wait = json!({"after":0,"timeout_seconds":0});
    assert_ne!(
        agent_call(&peer, "an_graph_wait", wait.clone()).await?["reason"],
        "instruction_received"
    );

    let original = f.stored("graph", "task");
    let mut linked = original.clone();
    let submit = linked["events"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|e| e["kind"] == "submitted")
        .unwrap();
    submit["decision_receipt"] = json!("private-decision");
    let events = linked["events"].as_array_mut().unwrap();
    let after = events.len();
    events.push(
        json!({"actor":"user","kind":"intent_decided","cursor":after+1,
                      "node":"task","data":{"instruction_cursor":2}}),
    );
    f.insert("graph", "task", linked);
    let page = f.graph("wake-batch", json!({"after":after})).unwrap();
    assert!(page["items"].as_array().unwrap().is_empty());
    assert!(unread().is_empty());
    assert_ne!(
        agent_call(&peer, "an_graph_wait", wait.clone()).await?["reason"],
        "instruction_received"
    );
    assert!(!f
        .graph("state", json!({}))
        .unwrap()
        .to_string()
        .contains("private-decision"));
    f.insert("graph", "task", original);

    // An ordinary receipt at the same position covers only instruction 2,
    // even though this registry currently has plan review enabled.
    let key = r#"["task", "submit"]"#;
    let mut receipt = f.stored("graph_submission", key);
    receipt.as_object_mut().unwrap().remove("plan_reviewed");
    f.insert("graph_submission", key, receipt);
    assert_eq!(unread(), [1]);
    assert_eq!(
        agent_call(&peer, "an_graph_wait", wait).await?["instruction_cursor"],
        1
    );
    peer.cancel().await?;
    Ok(())
}

#[test]
fn wake_monitor_leaves_recoverable_v1_work_and_registry_untouched() {
    let f = registry(false);
    f.db.pragma_update(None, "user_version", 0).unwrap();
    let graph = f.stored("graph", "task");
    let rows = || {
        f.db.query_row(
            "SELECT group_concat(body) FROM (SELECT body FROM objects ORDER BY kind,id)",
            [],
            |r| r.get::<_, String>(0),
        )
        .unwrap()
    };
    let before = rows();
    for _ in 0..2 {
        let monitor = f.graph("wake-monitor", json!({})).unwrap();
        assert_eq!(monitor["verifiable"], true);
        assert_eq!(monitor["tip"], graph["events"].as_array().unwrap().len());
        assert_eq!(monitor["stop_cursor"], 0);
        assert_eq!(monitor["authority"].as_str().unwrap().len(), 64);
        assert!(rows() == before, "monitor modified registry objects");
        assert_eq!(
            f.db.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))
                .unwrap(),
            0
        );
    }
    f.db.pragma_update(None, "user_version", 2).unwrap();
    assert_eq!(
        f.graph("wake-monitor", json!({})).unwrap(),
        json!({"verifiable":false,"reason":"unsupported_registry"})
    );
    f.db.pragma_update(None, "user_version", 0).unwrap();
    f.graph("wake-batch", json!({})).unwrap();
    assert_ne!(f.stored("graph", "task")["revision"], graph["revision"]);
}

#[test]
fn wake_monitor_checks_future_version_before_config_or_objects() {
    let f = registry(false);
    fs::write(f.root.join("config.json"), r#"{"future_setting":true}"#).unwrap();
    f.db.execute_batch("PRAGMA user_version=99; ALTER TABLE objects RENAME TO future_objects;")
        .unwrap();
    assert_eq!(
        f.graph("wake-monitor", json!({})).unwrap(),
        json!({"verifiable":false,"reason":"unsupported_registry"})
    );
}

#[test]
fn wake_monitor_reports_ended_credential_without_graph_data() {
    let f = registry(false);
    f.insert("turn", "task", Value::Null);
    assert_eq!(
        f.graph("wake-monitor", json!({})).unwrap(),
        json!({"verifiable":false,"reason":"credential_revoked"})
    );
}

#[test]
fn rejected_wake_batch_preserves_legacy_graph() {
    let f = registry(false);
    let graph = f.stored("graph", "task");
    for args in [
        json!({"limit":0}),
        json!({"after":-1}),
        json!({"limit":"1"}),
    ] {
        assert!(f.graph("wake-batch", args).is_err());
        let stored = f.stored("graph", "task");
        assert_eq!(stored["revision"], graph["revision"]);
        assert_eq!(stored["events"], graph["events"]);
    }
    f.graph("wake-batch", json!({})).unwrap();
    assert_ne!(f.stored("graph", "task")["revision"], graph["revision"]);
}

#[test]
fn previous_reviewed_panel_keeps_cursor_review_and_receipts() {
    let f = registry(true);
    let old = f.stored("graph", "task");
    let submission = f.stored("graph_submission", r#"["task", "submit"]"#);
    let state = f.graph("state", json!({})).unwrap();
    assert_eq!(state["cursor"], old["events"].as_array().unwrap().len());
    assert_eq!(state["activity"]["later"]["status"], "queued");
    assert_eq!(state["plan_review_required"], true);
    let proposal = state["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"] == "plan_proposed")
        .unwrap();
    assert_eq!(proposal["data"]["instruction_cursor"], 1);
    assert!(proposal.get("instruction_ack").is_none());
    let review = f.stored("plan_idempotency", r#"["task", "review", "run"]"#);
    assert_eq!(
        f.json_command(
            &["plan", "review", "--task", "task"],
            review["args"].clone()
        )
        .unwrap(),
        review["receipt"]
    );
    let shown = f.call(&["plan", "show", "--task", "task"]);
    assert_eq!(shown["digest"], submission["args"]["digest"]);
    assert_eq!(
        f.graph("submit", submission["args"].clone()).unwrap(),
        submission["receipt"]
    );
    assert!(f
        .graph(
            "submit",
            json!({"base_revision":1,"idempotency_key":"unreviewed","nodes":[]})
        )
        .is_err());
    let rows = f.call(&["decision", "list", "--task", "task"]);
    assert_eq!(rows.as_array().unwrap().len(), 1);
    let row = &rows[0];
    assert_eq!(row["request"], old["activity"]["review"]["id"]);
    assert_eq!(answer(&f, row).unwrap()["status"], "done");
    assert!(answer(&f, row).is_err());
    f.graph(
        "respond",
        json!({"node":"review","request":row["request"],"value":{"confirmed":true}}),
    )
    .unwrap();
    let events = f.stored("graph", "task")["events"].clone();
    assert_eq!(
        events
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["kind"] == "responded")
            .count(),
        1
    );
}

#[test]
fn rotated_controller_can_follow_replacement_from_retired_request() {
    let mut f = registry(true);
    let list = ["decision", "list", "--task", "task"];
    let old = f.call(&list)[0].clone();
    f.rotate("replacement");
    let post = json!({"node":old["node"],"request":old["request"],"value":{"confirmed":true}});
    let error = f.graph("respond", post.clone()).unwrap_err();
    assert!(error.contains("an decision list --task task"), "{error}");
    let mut wrong = post.clone();
    wrong["request"] = json!("unrelated");
    assert!(f
        .graph("respond", wrong)
        .unwrap_err()
        .contains("Stale surface"));
    f.turn = Some("active".into());
    assert!(!f
        .graph("respond", post)
        .unwrap_err()
        .contains("Confirmation replaced"));
    f.turn = Some("replacement".into());
    let rows = f.call(&list);
    assert_eq!(rows.as_array().unwrap().len(), 1);
    assert_ne!(rows[0]["request"], old["request"]);
    assert_eq!(answer(&f, &rows[0]).unwrap()["status"], "done");
    assert_eq!(f.call(&list), json!([]));
}

#[test]
fn reconfirmation_retires_saving_document_and_queued_consumer_and_allows_finish() {
    let f = registry(false);
    let mut graph = f.stored("graph", "task");
    for (id, after) in [
        ("downstream", json!(["document"])),
        ("independent", json!([])),
    ] {
        let mut node = graph["nodes"]["later"].clone();
        node["id"] = json!(id);
        node["after"] = after;
        graph["nodes"][id] = node;
        graph["activity"][id] = json!({"id":id,"status":"queued","attempt":1});
    }
    graph["nodes"]["document"] =
        json!({"id":"document","kind":"document","save":{"node":"later","port":"result"}});
    graph["activity"]["document"] = json!({"id":"document","status":"saving","attempt":1});
    f.insert("graph", "task", graph);
    let old = f.stored("graph", "task")["activity"]["review"].clone();
    let args = json!({"node":"review","request":old["id"],"value":{"confirmed":true}});
    assert!(f.graph("viewed", args.clone()).is_err());
    let retired = f.stored("graph", "task")["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"] == "confirmation_requested")
        .unwrap()["data"]
        .clone();
    assert_eq!(
        retired["retired"],
        json!(["document", "downstream", "later"])
    );
    assert_eq!(retired["reason"], "dependency_on_superseded_panel");
    let list = || f.call(&["decision", "list", "--task", "task"]);
    let rows = list();
    assert_eq!(rows.as_array().unwrap().len(), 1);
    assert_eq!(rows, list());
    assert_ne!(rows[0]["request"], old["id"]);
    assert!(!rows.to_string().contains("Verify the release note"));
    assert_eq!(rows[0]["bindings"], json!({}));
    for op in ["panel", "decision", "draft", "respond"] {
        assert!(f.graph(op, args.clone()).is_err());
    }
    assert!(answer(&f, &args).is_err());
    let audit = f.stored(
        "panel_reconfirmation",
        &format!(r#"["task", "{}"]"#, old["id"].as_str().unwrap()),
    );
    assert_eq!(audit["old_activity"], old);
    assert_eq!(audit["new_request"], rows[0]["request"]);
    assert_eq!(f.stored("graph_ready", old["id"].as_str().unwrap()), old);
    assert_eq!(answer(&f, &rows[0]).unwrap()["status"], "done");
    assert_eq!(list(), json!([]));
    assert_eq!(
        f.stored("graph", "task")["activity"]["later"]["status"],
        "superseded"
    );
    f.decide_graph("once");
    assert_eq!(
        f.graph("state", json!({})).unwrap()["activity"]["independent"]["status"],
        "done"
    );
    assert_eq!(f.graph("finish", json!({})).unwrap()["closed"], true);
}

#[test]
fn confirmation_definition_uses_the_submission_checkpoint_after_target_retry() {
    let f = Fixture::graph_task();
    f.graph("view", json!({})).unwrap();
    let owner = fixture_authority("active");
    let mut graph = json!({"revision":1,"control":"paused",
       "events":[{"cursor":1,"kind":"submitted","actor":"agent","nodes":["delivery","review"],"data":{"authority":owner}}],
       "nodes":{"review":{"id":"review","kind":"surface","confirm_delivery":{"node":"delivery","attempt":"first"},
                          "actions":[{"node":"delivery","attempt":"first"}]},
                "delivery":{"id":"delivery","kind":"delivery"}},
       "activity":{"review":{"status":"queued"},"delivery":{"id":"first","identity_authority":owner,"status":"queued"}}});
    f.insert("graph", "task", graph.clone());
    graph["events"].as_array_mut().unwrap().push(json!({"cursor":2,"kind":"submitted","actor":"agent","nodes":[],"data":{"authority":owner}}));
    graph["activity"]["delivery"]["id"] = json!("second");
    f.insert("graph", "task", graph);
    let state = f.graph("state", json!({})).unwrap();
    assert_eq!(
        state["nodes"]["review"]["confirm_delivery"]["attempt"],
        "first"
    );
    assert_eq!(state["nodes"]["review"]["actions"][0]["attempt"], "first");
}

#[test]
fn unsupported_sqlite_registry_preserves_version_and_gives_migration_path() {
    let f = Fixture::new();
    f.db.pragma_update(None, "user_version", 2).unwrap();
    let error = f.graph("view", json!({})).unwrap_err();
    assert!(error.contains("migrate through consecutive releases"));
    let version: i64 =
        f.db.pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
    assert_eq!(version, 2);
}

#[test]
fn mismatched_consumption_proof_cannot_reauthorize_a_legacy_declaration() {
    let f = registry(true);
    let key = r#"["task", 1]"#;
    let mut state = f.stored("plan_state", key);
    state["submission_key"] = json!("different-key");
    f.insert("plan_state", key, state);
    let old = f.stored("graph", "task")["activity"]["review"]["id"].clone();
    let listed = f.call(&["decision", "list", "--task", "task"]);
    assert_eq!(listed.as_array().unwrap().len(), 1);
    assert_ne!(listed[0]["request"], old);
    assert!(!listed.to_string().contains("Verify the release note"));
    assert_eq!(
        f.graph("state", json!({})).unwrap()["plan_review_required"],
        true
    );
}

#[test]
fn first_list_reconciles_a_committed_legacy_panel_before_projecting_it() {
    let f = registry(false);
    let mut graph = f.stored("graph", "task");
    let ready = graph["activity"]["review"].clone();
    graph["activity"]["review"] = json!({"status":"queued","attempt":1,"id":ready["id"]});
    graph["events"].as_array_mut().unwrap().pop();
    f.insert("graph", "task", graph);
    let list = f.call(&["decision", "list", "--task", "task"]);
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_ne!(list[0]["request"], ready["id"]);
    assert_eq!(list[0]["bindings"], json!({}));
}

#[tokio::test]
async fn invalidated_approval_stays_suppressed_after_reproposal() -> anyhow::Result<()> {
    for approve in [false, true] {
        let f = registry(true);
        // Simulate an older panel without its immutable submission receipt.
        f.db.execute("DELETE FROM objects WHERE kind='graph_submission'", [])?;
        let peer = legacy_peer(&f).await?;
        let draft = json!({"base_revision":1,"previous_plan_revision":1,"idempotency_key":"followup",
            "steps":[],"nodes":[{"id":"next","kind":"delivery","inputs":{"note":{"input":"note"}},"outputs":[]}],
            "routes":[{"operation":"publish","destination":"task","origin":"task-input:note","source":{"input":"note"}}]});
        let proposal = agent_call(&peer, "an_plan_propose", draft.clone()).await?;
        if approve {
            f.json_command(
                &["plan", "review", "--task", "task"],
                json!({
                    "plan_id":proposal["plan_id"],"plan_revision":proposal["plan_revision"],
                    "digest":proposal["digest"],"action":"run","idempotency_key":"approve-followup"
                }),
            )
            .unwrap();
        }
        let wait = agent_call(
            &peer,
            "an_graph_wait",
            json!({"after":proposal["cursor"],"timeout_seconds":0}),
        )
        .await?;
        assert_eq!(wait["reason"], "plan_proposal_required");
        let graph = f.stored("graph", "task");
        assert_eq!(graph["plan"]["status"], "graph_changed");
        assert_eq!(graph["activity"]["later"]["status"], "superseded");
        assert_eq!(
            f.call(&["plan", "show", "--task", "task"])["status"],
            "graph_changed"
        );
        let mut revised = draft;
        revised["base_revision"] = wait["revision"].clone();
        revised["previous_plan_revision"] = proposal["plan_revision"].clone();
        revised["idempotency_key"] = json!("fresh");
        assert_eq!(
            agent_call(&peer, "an_plan_propose", revised).await?["status"],
            "pending"
        );
        let resumed = agent_call(
            &peer,
            "an_graph_wait",
            json!({"after":proposal["cursor"],"timeout_seconds":0}),
        )
        .await?;
        assert_eq!(resumed["reason"], "awaiting_plan_review");
        peer.cancel().await?;
    }
    Ok(())
}

#[test]
fn previous_expansion_checkpoint_preserves_pending_panel() {
    let f = load_registry(include_str!("fixtures/v1-expanded.json"));
    let old = f.stored("graph", "task")["activity"]["review"]["id"].clone();
    let rows = f.call(&["decision", "list", "--task", "task"]);
    assert_eq!(rows[0]["request"], old);
    assert_eq!(answer(&f, &rows[0]).unwrap()["status"], "done");
    f.decide_graph("once");
    let state = f.graph("state", json!({})).unwrap();
    assert_eq!(state["activity"]["later"]["status"], "done");
    assert_eq!(f.graph("finish", json!({})).unwrap()["closed"], true);
}

#[test]
fn graph_checkpoint_upgrade_preserves_history_and_writes_only_changed_nodes() -> anyhow::Result<()>
{
    let f = registry(true);
    // An older registry has this trigger name. Reopening must replace it
    // without backfilling or rewriting historical cursors.
    f.db.execute_batch(
        "DROP TRIGGER pv_record_graph_indexed;
        CREATE TRIGGER pv_record_graph AFTER INSERT ON objects WHEN NEW.kind='graph'
        BEGIN SELECT RAISE(ABORT,'old trigger was not replaced'); END;",
    )?;
    f.call(&["plan", "show", "--task", "task"]);
    let mut graph = f.stored("graph", "task");
    let events = graph["events"].as_array_mut().unwrap();
    let cursor = events.len() + 1;
    events.push(json!({"cursor":cursor,"kind":"expanded"}));
    let id = "step.α";
    let node = json!({"id":id,"kind":"run"});
    let activity = json!({"status":"queued"});
    graph["nodes"][id] = node.clone();
    graph["activity"][id] = activity.clone();
    graph["drivers"] = json!({id:"review"});
    f.insert("graph", "task", graph.clone());
    let rows = |cursor: usize| -> rusqlite::Result<Vec<(String, String)>> {
        f.db.prepare(
            "SELECT node,body FROM pv_node_history WHERE task='task' AND cursor=? ORDER BY node",
        )?
        .query_map([cursor], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect()
    };
    let first = rows(cursor)?;
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].0, id);
    assert_eq!(
        serde_json::from_str::<Value>(&first[0].1)?,
        json!({"node":node,"activity":activity,"driver":"review"})
    );
    graph["events"]
        .as_array_mut()
        .unwrap()
        .push(json!({"cursor":cursor+1,"kind":"running"}));
    graph["activity"][id]["status"] = json!("running");
    f.insert("graph", "task", graph.clone());
    assert_eq!(rows(cursor)?, first);
    assert_eq!(rows(cursor + 1)?.len(), 1);
    graph["events"]
        .as_array_mut()
        .unwrap()
        .push(json!({"cursor":cursor+2,"kind":"message"}));
    f.insert("graph", "task", graph);
    assert!(rows(cursor + 2)?.is_empty());
    Ok(())
}

/// Measure fresh follow-up proposals and progress messages, including each history checkpoint.
#[tokio::test]
#[ignore = "release-mode graph latency benchmark"]
async fn graph_write_scaling() -> anyhow::Result<()> {
    for (count, chained) in [(32, true), (1024, false), (1024, true), (4096, true)] {
        let f = registry(true);
        let mut graph = f.stored("graph", "task");
        let mut previous = "later".to_owned();
        let mut members = Vec::new();
        for i in 0..count {
            let id = format!("stage-{i:05}");
            let predecessor = if chained { &previous } else { "later" };
            graph["nodes"][&id] = json!({"id":id,"kind":"delivery","after":[predecessor],
                "inputs":{"note":{"input":"note"}},"outputs":[]});
            graph["activity"][&id] = json!({"attempt":1,"id":id,"status":"queued"});
            members.push(id.clone());
            previous = id;
        }
        let cursor = graph["events"].as_array().unwrap().len() + 1;
        graph["events"].as_array_mut().unwrap().push(json!({"cursor":cursor,"actor":"agent",
            "kind":"submitted","revision":2,"data":{"authority":fixture_authority("active")},"nodes":members}));
        graph["revision"] = json!(2);
        f.insert("graph", "task", graph);
        let peer = legacy_peer(&f).await?;
        let mut proposals = Vec::new();
        let mut messages = Vec::new();
        for sample in 0..4 {
            let draft = json!({"base_revision":2,"previous_plan_revision":sample + 1,
                "idempotency_key":format!("measure-{sample}"),"steps":[],
                "nodes":[{"id":"next","kind":"delivery","after":[previous],"inputs":{"note":{"input":"note"}},"outputs":[]}],
                "routes":[{"operation":"publish","destination":"task","origin":"task-input:note","source":{"input":"note"}}]});
            let start = std::time::Instant::now();
            let receipt = agent_call(&peer, "an_plan_propose", draft).await?;
            let elapsed = start.elapsed();
            assert_eq!(receipt["status"], "pending");
            assert_eq!(receipt["cursor"], cursor + 2 * sample + 1);
            assert_eq!(receipt["plan_revision"], sample + 2);
            if sample > 0 {
                proposals.push(elapsed);
            }

            let message = json!({"text":"Working","idempotency_key":format!("message-{sample}")});
            let start = std::time::Instant::now();
            let receipt = agent_call(&peer, "an_graph_say", message).await?;
            let elapsed = start.elapsed();
            assert_eq!(receipt["cursor"], cursor + 2 * sample + 2);
            if sample > 0 {
                messages.push(elapsed);
            }
        }
        for (op, mut samples) in [("propose", proposals), ("say", messages)] {
            samples.sort();
            eprintln!(
                "nodes={count} chained={chained} {op} median={:?} samples={samples:?}",
                samples[1]
            );
        }
        peer.cancel().await?;
    }
    Ok(())
}
