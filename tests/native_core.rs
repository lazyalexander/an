//! Exercise the shipped binary against the historical objects table.
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
};
struct Fixture {
    root: PathBuf,
    db: Connection,
    turn: Option<String>,
}
impl Fixture {
    #[expect(
        clippy::disallowed_methods,
        reason = "isolated historical registry fixture"
    )]
    fn new() -> Self {
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&root).unwrap();
        let db = Connection::open(root.join("registry.sqlite3")).unwrap();
        db.execute_batch("CREATE TABLE objects(kind,id,body,PRIMARY KEY(kind,id))")
            .unwrap();
        Self {
            root,
            db,
            turn: None,
        }
    }
    fn insert(&self, kind: &str, id: &str, body: Value) {
        self.db
            .execute(
                "INSERT OR REPLACE INTO objects VALUES(?,?,?)",
                params![kind, id, body.to_string()],
            )
            .unwrap();
    }
    fn run(&self, args: &[&str]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_an"));
        cmd.env("AN_HOME", &self.root)
            .env("AN_PYTHON", "/missing")
            .env_remove("AN_TURN");
        if let Some(v) = &self.turn {
            cmd.env("AN_TURN", v);
        }
        cmd.args(args).output().unwrap()
    }
    fn call(&self, args: &[&str]) -> Value {
        let out = self.run(args);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}
#[test]
fn bound_tasks_and_deliveries_keep_workspace_isolation() {
    let f = Fixture::new();
    f.insert("image", "demo", json!("demo"));
    let w = f.call(&["workspace", "create", "--spool", "demo"]);
    let w = w["workspace"].as_str().unwrap();
    f.call(&[
        "workspace",
        "bind",
        w,
        "--harness",
        "test",
        "--session",
        "会话",
    ]);
    let t = f.call(&["task", "new", "--harness", "test", "--session", "会话"]);
    let t = t["task"].as_str().unwrap();
    let s = f.call(&["state", "--task", t]);
    assert_eq!(s["workspace"], w);
    assert_eq!(s["spools"]["demo"]["status"], "needs_admission");
    f.insert("run","delivered",json!({"id":"delivered","status":"delivered","task":t,"spool":"demo","outputs":["object"],"output":"rev"}));
    f.insert("run","private",json!({"id":"private","status":"awaiting_publication","task":t,"spool":"demo","outputs":["object"],"candidate":"private"}));
    let page = f.call(&["deliveries", "--task", t]);
    assert_eq!(page["items"].as_array().unwrap().len(), 1);
    assert_eq!(page["items"][0]["id"], "delivered");
    assert!(!f
        .run(&["load", "--task", t, "--spool", "demo"])
        .status
        .success());
}
#[test]
fn private_handoff_is_revoked_on_host_change() {
    let mut f = Fixture::new();
    f.insert(
        "task",
        "t",
        json!({"work":{"a":"rev","b":"rev"},"inputs":{},"editable":[],"workspace":"w"}),
    );
    f.insert("workspace", "w", json!({"images":["a","b"]}));
    f.insert("revision", "rev", json!({"result":"eA=="}));
    f.insert(
        "run",
        "r",
        json!({"id":"r","task":"t","candidate":"rev","spool":"a","status":"awaiting_publication"}),
    );
    let file = f.root.join("flows");
    fs::write(&file, r#"[["handoff","a","b"]]"#).unwrap();
    f.call(&[
        "workspace",
        "policy",
        "set",
        "w",
        "--file",
        file.to_str().unwrap(),
    ]);
    let turn = f.call(&["permission", "begin", "--task", "t"]);
    f.turn = Some(turn["turn"].as_str().unwrap().into());
    let args = ["handoff", "--task", "t", "--recipient-spool", "b", "r"];
    let req = f.call(&args);
    let req = req["request_id"].as_str().unwrap();
    f.call(&[
        "permission",
        "decide",
        "--task",
        "t",
        "--request-id",
        req,
        "--decision",
        "once",
    ]);
    let mut retry = args.to_vec();
    retry.extend(["--request-id", req]);
    let ticket = f.call(&retry);
    assert!(ticket["handoff"].as_str().unwrap().starts_with("handoff-"));
    assert!(!f.run(&retry).status.success());
    assert!(!f.run(&["publish", "--task", "t", "r"]).status.success());
    let req = f.call(&args);
    let id = req["request_id"].as_str().unwrap();
    fs::write(&file, r#"{"default":"deny","effects":[]}"#).unwrap();
    f.call(&[
        "permission",
        "policy",
        "--task",
        "t",
        "--file",
        file.to_str().unwrap(),
    ]);
    assert!(!f
        .run(&[
            "permission",
            "decide",
            "--task",
            "t",
            "--request-id",
            id,
            "--decision",
            "once"
        ])
        .status
        .success());
    assert!(!f.run(&args).status.success());
}
#[test]
fn yaml_admission_does_not_use_python() {
    let f = Fixture::new();
    let file = f.root.join("manifest");
    let run = || f.run(&["check", file.to_str().unwrap()]);
    let manifest = "schema: an.spool/v1\nname: native\nsummary: Demo\ninputs: []\noutputs: []\n";
    fs::write(&file, manifest).unwrap();
    assert_eq!(run().stdout, b"native\n");
    for suffix in ["name: again", "extra: true", "---\n{}", "bad: &alias []"] {
        fs::write(&file, format!("{manifest}{suffix}")).unwrap();
        assert!(!run().status.success());
    }
}

#[test]
fn legacy_run_without_body_id_uses_registry_key() {
    let f = Fixture::new();
    f.insert("task", "task", json!({"work":{}}));
    f.insert(
        "run",
        "legacy",
        json!({"task":"task","spool":"image","status":"running"}),
    );
    assert_eq!(
        f.call(&["state", "--task", "task"])["runs"]["legacy"],
        "running"
    );
    assert_eq!(
        f.call(&["cancel", "--task", "task", "legacy"])["status"],
        "cancel_pending"
    );
    assert_eq!(
        f.call(&["status", "--task", "task", "legacy"])["status"],
        "cancel_pending"
    );
}

impl Fixture {
    fn graph(&self, action: &str, args: Value) -> Result<Value, String> {
        self.json_command(&["graph", "--task", "task", action], args)
    }

    fn json_command(&self, command: &[&str], args: Value) -> Result<Value, String> {
        use std::{io::Write, process::Stdio};
        let mut child = Command::new(env!("CARGO_BIN_EXE_an"))
            .args(command)
            .env("AN_HOME", &self.root)
            .env("AN_TURN", self.turn.as_deref().unwrap_or(""))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(args.to_string().as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        if out.status.success() {
            Ok(serde_json::from_slice(&out.stdout).unwrap())
        } else {
            Err(String::from_utf8_lossy(&out.stderr).into_owned())
        }
    }

    fn graph_task() -> Self {
        use base64::{engine::general_purpose::STANDARD, Engine};
        let mut f = Fixture::new();
        f.insert(
            "revision",
            "panel",
            json!({"spool/code/panels/test.html":STANDARD.encode("<p>Compare</p>")}),
        );
        f.insert("admission","demo",json!({"code_revision":"panel","manifest_digest":"example","manifest":{"schema":"an.spool/v2","panels":{"choice":{"kind":"surface","title":"Choose","bindings":["ui"],"html":"spool/code/panels/test.html","decision":{"type":"adjust","value_type":"string","field":"choice","options":["A","B"]}}}}}));
        f.insert(
            "task",
            "task",
            json!({"work":{"test@demo":"work"},"inputs":{"package":"panel"}}),
        );
        f.insert("turn", "task", json!("active"));
        f.turn = Some("active".into());
        f
    }
    fn surface(id: &str) -> Value {
        json!({"id":id,"kind":"surface","panel":"choice","spool":"test@demo","inputs":{"ui":{"input":"package"}},"outputs":["response"]})
    }
    fn propose_output(&self, routes: Value) -> Output {
        let path = self.root.join("routes.json");
        fs::write(&path, routes.to_string()).unwrap();
        self.run(&[
            "permission",
            "intent-propose",
            "--task",
            "task",
            "--file",
            path.to_str().unwrap(),
        ])
    }
    fn propose(&self, routes: Value) -> String {
        let output = self.propose_output(routes);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<Value>(&output.stdout).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned()
    }
    fn decide_intent(&self, id: &str, decisions: Value) {
        self.call(&[
            "permission",
            "intent-decide",
            "--task",
            "task",
            "--request-id",
            id,
            "--decision",
            &decisions.to_string(),
        ]);
    }
    fn decide_graph(&self, decision: &str) {
        for request in self
            .graph("requests", json!({}))
            .unwrap()
            .as_array()
            .unwrap()
        {
            self.call(&[
                "permission",
                "decide",
                "--task",
                "task",
                "--request-id",
                request["id"].as_str().unwrap(),
                "--decision",
                decision,
            ]);
        }
    }
}

#[test]
fn graph_validates_a_whole_revision_and_never_replays_an_unknown_attempt() {
    let f = Fixture::graph_task();
    let mut a = Fixture::surface("A");
    let mut b = Fixture::surface("B");
    a["after"] = json!(["B"]);
    b["after"] = json!(["A"]);
    let mut request = json!({"idempotency_key":"test","base_revision":0,"nodes":[a,b]});
    assert!(f
        .graph("submit", request.clone())
        .unwrap_err()
        .contains("cycle"));
    assert_eq!(f.graph("view", json!({})).unwrap()["revision"], 0);
    request["nodes"][1]["after"] = json!([]);
    request["nodes"][1]["inputs"]["ui"] = json!({"node":"A","port":"undeclared"});
    assert!(f
        .graph("submit", request)
        .unwrap_err()
        .contains("Unknown output"));

    // Simulate restart after run reservation, with an external outcome already
    // known to be indeterminate. Reconciliation may observe, never relaunch.
    f.insert(
        "run",
        "reserved",
        json!({"id":"reserved","task":"task","status":"unknown","spool":"demo"}),
    );
    f.insert(
        "graph",
        "task",
        json!({"revision":1,"nodes":{"job":{"id":"job","kind":"run","spool":"demo","outputs":[]}},
        "activity":{"job":{"attempt":1,"id":"reserved","status":"queued"}},"events":[]}),
    );
    let state = f.graph("state", json!({})).unwrap();
    assert_eq!(state["activity"]["job"]["status"], "unknown");
    assert_eq!(state["activity"]["job"]["evidence"]["run"], "reserved");
    assert!(f
        .graph(
            "submit",
            json!({"base_revision":1,"idempotency_key":"retry","nodes":[],"retry":["job"]})
        )
        .is_err());
    assert_eq!(
        f.graph("state", json!({"after":1})).unwrap()["events"],
        json!([])
    );
}

#[test]
fn graph_surfaces_recover_drafts_require_current_authority_and_settle_once() {
    let mut f = Fixture::graph_task();
    let submit =
        json!({"idempotency_key":"one","base_revision":0,"nodes":[Fixture::surface("choice")]});
    let receipt = f.graph("submit", submit.clone()).unwrap();
    assert_eq!(receipt, f.graph("submit", submit).unwrap());
    f.decide_graph("deny");
    assert_eq!(
        f.graph("state", json!({})).unwrap()["activity"]["choice"]["status"],
        "failed"
    );
    f.graph(
        "submit",
        json!({"idempotency_key":"two","base_revision":1,"nodes":[],"retry":["choice"]}),
    )
    .unwrap();
    f.decide_graph("once");
    let state = f.graph("view", json!({})).unwrap()["activity"]["choice"].clone();
    assert_eq!(state["attempt"], 2);
    let mut req = json!({"node":"choice","request":state["id"]});
    f.graph("panel", req.clone()).unwrap();
    f.graph("viewed", req.clone()).unwrap();
    req["value"] = json!({"choice":"B"});
    f.graph("draft", req.clone()).unwrap();
    let original: String =
        f.db.query_row(
            "SELECT body FROM objects WHERE kind='revision' AND id='panel'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    f.insert("revision", "panel", json!({"panel.json":"e30="}));
    assert!(f.graph("panel", req.clone()).is_err());
    f.insert(
        "revision",
        "panel",
        serde_json::from_str(&original).unwrap(),
    );
    assert_eq!(
        f.graph("panel", req.clone()).unwrap()["draft"],
        req["value"]
    );

    f.insert("turn", "task", json!("new-turn"));
    assert!(f.graph("respond", req.clone()).is_err());
    f.turn = Some("new-turn".into());
    f.graph("state", json!({})).unwrap();
    f.decide_graph("once");
    assert!(f.graph("respond", req.clone()).is_err());
    let state = f.graph("view", json!({})).unwrap();
    req["request"] = state["activity"]["choice"]["id"].clone();
    f.graph("panel", req.clone()).unwrap();
    f.graph("viewed", req.clone()).unwrap();
    req["value"]["choice"] = json!("C");
    assert!(f.graph("respond", req.clone()).is_err());
    req["value"]["choice"] = json!("B");
    for _ in 0..2 {
        assert_eq!(f.graph("respond", req.clone()).unwrap()["status"], "done");
    }
    let state = f.graph("state", json!({})).unwrap();
    assert_eq!(
        state["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["kind"] == "responded")
            .count(),
        1
    );
}

#[test]
fn inactive_turn_only_sees_public_status() {
    let mut f = Fixture::graph_task();
    f.insert(
        "graph",
        "task",
        json!({"revision":1,"events":[{"node":"n","data":"private"}],
        "nodes":{"n":{"id":"n","kind":"surface","title":"private"}},
        "activity":{"n":{"status":"done","response":"private","bindings":{"secret":"private"}}}}),
    );
    for turn in [None, Some("expired".to_owned())] {
        f.turn = turn;
        let view = f.graph("view", json!({})).unwrap();
        assert_eq!(view["authorized"], false);
        assert_eq!(view["activity"]["n"], json!({"status":"done"}));
        assert!(!view.to_string().contains("private"));
        let trace = f.graph("sources", json!({"node":"n"})).unwrap();
        assert_eq!(trace["n"]["execution"], json!({"status":"done"}));
        assert!(!trace.to_string().contains("private"));
    }
}

#[test]
fn superseded_save_settles_waiting_document() {
    let f = Fixture::graph_task();
    f.insert(
        "graph",
        "task",
        json!({"revision":1,"events":[],"nodes":{
        "s":{"id":"s","kind":"surface","save":{"node":"writer","port":"file"}},
        "writer":{"id":"writer","kind":"run"}},
        "activity":{"s":{"status":"saving"},"writer":{"status":"superseded"}}}),
    );
    assert_eq!(
        f.graph("state", json!({})).unwrap()["activity"]["s"]["status"],
        "superseded"
    );
    assert_eq!(f.graph("finish", json!({})).unwrap()["closed"], true);
}

#[test]
fn delivery_rejects_ambiguous_flattened_paths_before_publication() {
    for (left, right) in [("b/c", "c"), ("b", "c")] {
        let f = Fixture::graph_task();
        f.insert("task", "task", json!({"inputs":{"one":"v1","two":"v2"}}));
        f.insert("revision", "v1", json!({left:"YQ=="}));
        f.insert("revision", "v2", json!({right:"Yg=="}));
        f.graph("submit",json!({"base_revision":0,"idempotency_key":"publish","nodes":[
            {"kind":"delivery","id":"delivery","outputs":[],"inputs":{"a":{"input":"one"},"a/b":{"input":"two"}}}
        ]})).unwrap();
        for _ in 0..2 {
            f.decide_graph("once");
        }
        let state = f.graph("state", json!({})).unwrap();
        assert_eq!(state["activity"]["delivery"]["status"], "failed");
        assert_eq!(f.graph("deliveries", json!({})).unwrap(), json!([]));
    }
}

#[test]
fn graph_export_requires_all_origins_and_exact_revision_approval() {
    let f = Fixture::graph_task();
    f.insert("task", "task", json!({"workspace":"w"}));
    f.insert("workspace", "w", json!({"images":["spool"]}));
    f.insert(
        "graph_delivery",
        "group",
        json!({"task":"closed","workspace":"w","revision":"version","bindings":{
        "one":{"spool":"spool","revision":"a"},"two":{"revision":"b"}}}),
    );
    f.insert(
        "revision",
        "version",
        json!({"one/a":"YQ==","two/b":"Yg=="}),
    );
    let path = f.root.canonicalize().unwrap().join("export");
    let dst = path.to_str().unwrap();
    let policy = f.root.join("policy");
    let policyfile = policy.to_str().unwrap();
    let set_policy = |flows: Value| {
        fs::write(&policy, flows.to_string()).unwrap();
        f.call(&["workspace", "policy", "set", "w", "--file", policyfile]);
    };
    set_policy(json!([["export", "spool", dst]]));
    let args = ["export", "group", dst, "--task", "task"];
    assert!(!f.run(&args).status.success());
    assert!(!path.exists());
    set_policy(json!([
        ["export", "spool", dst],
        ["export", "response", dst]
    ]));
    let pending = f.call(&args);
    assert!(!path.exists());
    let id = pending["request_id"].as_str().unwrap();
    f.call(&[
        "permission",
        "decide",
        "--task",
        "task",
        "--request-id",
        id,
        "--decision",
        "once",
    ]);
    let mut approved = args.to_vec();
    approved.extend(["--request-id", id]);
    assert!(f.run(&approved).status.success());
    assert_eq!(fs::read(path.join("one/a")).unwrap(), b"a");
    assert_eq!(fs::read(path.join("two/b")).unwrap(), b"b");
}

#[test]
fn captured_driver_proposal_is_reconciled_atomically_under_its_authority() {
    use base64::{engine::general_purpose::STANDARD, Engine};
    use sha2::{Digest, Sha256};
    let stamp = format!("{:x}", Sha256::digest(br#"["active", "legacy", "legacy"]"#));
    for case in [
        "valid",
        "invalid",
        "legacy-panel",
        "expired",
        "denied",
        "budget",
    ] {
        let f = Fixture::graph_task();
        let mut children = vec![Fixture::surface("child")];
        if case == "invalid" {
            children.push(Fixture::surface("driver"));
        }
        if case == "legacy-panel" {
            children[0]["package"] = json!("ui");
        }
        if case == "budget" {
            children = (0..2)
                .map(|i| Fixture::surface(&format!("child{i}")))
                .collect();
        }
        f.insert(
            "revision",
            "captured",
            json!({"subgraph.json":STANDARD.encode(json!({"nodes":children}).to_string())}),
        );
        f.insert(
            "instance",
            "instance",
            json!({"id":"instance","task":"task","status":"unloaded"}),
        );
        f.insert("run","attempt",json!({"id":"attempt","task":"task","status":"completed","candidate":"captured","outputs":["subgraph.json"]}));
        let drivers: serde_json::Map<_, _> = if case == "budget" {
            (0..255)
                .map(|i| (format!("accepted{i}"), json!("previous")))
                .collect()
        } else {
            Default::default()
        };
        f.insert("graph","task",json!({"revision":1,"drivers":drivers,"nodes":{"driver":{"id":"driver","kind":"expand","outputs":["subgraph.json"]}},
            "events":[],"activity":{"driver":{"id":"attempt","status":"running","instance":"instance","authority":if case == "expired" {"old"} else {&stamp}}}}));
        let pending = f.graph("state", json!({})).unwrap();
        assert!(!pending.to_string().contains("child"));
        if case != "expired" {
            assert_eq!(
                pending["activity"]["driver"]["status"],
                "permission_required"
            );
            f.decide_graph(if case == "denied" { "deny" } else { "once" });
        }
        for _ in 0..2 {
            let graph = f.graph("state", json!({})).unwrap();
            assert_eq!(graph["revision"], if case == "valid" { 2 } else { 1 });
            assert_eq!(graph["nodes"].get("child").is_some(), case == "valid");
            assert_eq!(
                graph["activity"]["driver"]["status"],
                if case == "valid" { "done" } else { "failed" }
            );
        }
    }
}

#[test]
fn public_run_selection_excludes_driver_reservations() {
    let f = Fixture::graph_task();
    f.insert("instance", "driver-x", json!({"id":"driver-x","task":"task","spool":"sample","owner":"x","dedicated":true,"status":"running"}));
    f.insert(
        "instance",
        "foreign",
        json!({"id":"foreign","task":"other","spool":"sample","status":"running"}),
    );
    for (selector, value, error) in [
        ("--spool", "sample", "Load the spool first"),
        ("--instance", "driver-x", "Instance reserved for driver"),
        (
            "--instance",
            "foreign",
            "Instance outside requested task or spool",
        ),
    ] {
        let out = f.run(&["run", "--task", "task", selector, value, "true"]);
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains(error));
    }
}

#[test]
fn saver_reservation_rejects_same_batch_and_later_submissions() {
    let f = Fixture::graph_task();
    let mut surface = Fixture::surface("review");
    surface["save"] = json!({"node":"save","port":"file"});
    surface["continuation"] = json!("driver");
    let proposal = |nodes: Value| json!({"nodes":nodes,"idempotency_key":"test","base_revision":0});
    let claimed = Fixture::surface("save");
    assert!(f
        .graph("submit", proposal(json!([surface, claimed])))
        .unwrap_err()
        .contains("unclaimed saver"));
    f.insert(
        "graph",
        "task",
        json!({"nodes":{"review":surface},"revision":0,"activity":{},"events":[]}),
    );
    assert!(f
        .graph("submit", proposal(json!([claimed])))
        .unwrap_err()
        .contains("reserved for continuation"));
}

#[test]
fn driver_cleanup_is_reconciled_before_metadata_authorization() {
    use sha2::{Digest, Sha256};
    let f = Fixture::graph_task();
    let instance = uuid::Uuid::new_v4().simple().to_string();
    let record = json!({"id":instance,"name":format!("an-{instance}"),"task":"task","status":"cleanup_pending","intent":"unload","dedicated":true,"owner":"attempt"});
    f.insert("instance", &instance, record.clone());
    // Even if the VM is absent, an unremovable staging path keeps unload pending.
    fs::create_dir(f.root.join("instances")).unwrap();
    fs::write(f.root.join("instances").join(&instance), b"pending").unwrap();
    let stamp = format!("{:x}", Sha256::digest(br#"["active", "legacy", "legacy"]"#));
    f.insert("graph","task",json!({"revision":1,"nodes":{"driver":{"id":"driver","kind":"expand","spool":"demo"}},
        "events":[],"activity":{"driver":{"id":"attempt","status":"cleanup_pending","after_cleanup":"done","instance":instance,
        "authority":stamp,"outputs":{"subgraph.json":{"revision":"candidate"}}}}}));
    let state = f.graph("state", json!({})).unwrap();
    assert_eq!(state["activity"]["driver"]["status"], "cleanup_pending");
    assert_eq!(f.graph("requests", json!({})).unwrap(), json!([]));
    let mut confirmed = record;
    confirmed["status"] = json!("unloaded");
    f.insert("instance", &instance, confirmed);
    let state = f.graph("state", json!({})).unwrap();
    assert_eq!(state["activity"]["driver"]["status"], "permission_required");
    assert_eq!(state["revision"], 1);
}

#[test]
fn driver_reserves_instance_even_when_startup_fails() {
    let f = Fixture::graph_task();
    f.insert("graph","task",json!({"revision":1,"nodes":{"driver":{"id":"driver","kind":"expand","spool":"unavailable"}},
        "events":[],"activity":{"driver":{"id":"attempt","status":"queued"}}}));
    for _ in 0..2 {
        let state = f.graph("state", json!({})).unwrap();
        assert_eq!(state["activity"]["driver"]["status"], "failed");
        assert_eq!(state["activity"]["driver"]["instance"], "driver-attempt");
    }
}

#[test]
fn person_controls_pause_resume_and_stop_without_the_agent() {
    let mut f = Fixture::graph_task();
    let control = |f: &Fixture, action: &str| f.graph("control", json!({ "action": action }));
    assert_eq!(control(&f, "pause").unwrap()["control"], "paused");
    f.graph(
        "submit",
        json!({"idempotency_key":"held","base_revision":0,"nodes":[Fixture::surface("held")]}),
    )
    .unwrap();
    // Paused: the agent may plan, but nothing starts, not even a preview request.
    assert_eq!(
        f.graph("state", json!({})).unwrap()["activity"]["held"]["status"],
        "queued"
    );
    assert_eq!(f.graph("requests", json!({})).unwrap(), json!([]));
    assert_eq!(f.graph("view", json!({})).unwrap()["control"], "paused");

    assert_eq!(control(&f, "resume").unwrap()["control"], "running");
    assert_eq!(
        f.graph("state", json!({})).unwrap()["activity"]["held"]["status"],
        "permission_required"
    );

    // Stop cancels unsettled work and holds the task paused.
    let stopped = control(&f, "stop").unwrap();
    assert_eq!(stopped["control"], "paused");
    assert_eq!(stopped["cancelled"], json!(["held"]));
    let state = f.graph("state", json!({})).unwrap();
    assert_eq!(state["activity"]["held"]["status"], "cancelled");
    let kinds: Vec<_> = state["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["actor"] == "user")
        .map(|e| e["kind"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(kinds, ["paused", "resumed", "stopped"]);

    // After resume the agent can retry what the person stopped.
    control(&f, "resume").unwrap();
    f.graph(
        "submit",
        json!({"idempotency_key":"again","base_revision":1,"nodes":[],"retry":["held"]}),
    )
    .unwrap();
    assert_eq!(
        f.graph("state", json!({})).unwrap()["activity"]["held"]["status"],
        "permission_required"
    );

    assert!(control(&f, "explode")
        .unwrap_err()
        .contains("Unknown control"));
    f.turn = None;
    assert!(
        control(&f, "stop").is_err(),
        "controls need the person's turn"
    );
}

#[test]
fn stop_requests_cancellation_of_running_work() {
    let f = Fixture::graph_task();
    f.insert(
        "run",
        "live",
        json!({"id":"live","task":"task","status":"running","spool":"demo"}),
    );
    f.insert(
        "graph",
        "task",
        json!({"revision":1,"events":[],"nodes":{"job":{"id":"job","kind":"run","spool":"demo","outputs":[]}},
        "activity":{"job":{"attempt":1,"id":"live","status":"running","run":"live"}}}),
    );
    let stopped = f.graph("control", json!({"action":"stop"})).unwrap();
    f.graph("control", json!({"action":"resume"})).unwrap();
    assert_eq!(
        f.graph("state", json!({})).unwrap()["activity"]["job"]["status"],
        "cancel_pending"
    );
    assert!(f
        .graph(
            "submit",
            json!({"base_revision":1,"idempotency_key":"retry","nodes":[],"retry":["job"]})
        )
        .is_err());
    assert_eq!(stopped["cancelling"], json!(["live"]));
    assert_eq!(
        f.call(&["status", "--task", "task", "live"])["status"],
        "cancel_pending"
    );
}

#[test]
fn instructions_are_relayed_unchanged_with_the_revision_the_person_saw() {
    let mut f = Fixture::graph_task();
    let sent = f
        .graph(
            "instruct",
            json!({"text":"  用 B，转慢一点  ","revision":0}),
        )
        .unwrap();
    assert_eq!(sent["stale"], false);
    f.graph(
        "submit",
        json!({"idempotency_key":"one","base_revision":0,"nodes":[Fixture::surface("s")]}),
    )
    .unwrap();
    // The person typed while looking at revision 0; the graph has moved on.
    let late = f
        .graph("instruct", json!({"text":"换个角度","revision":0}))
        .unwrap();
    assert_eq!(late["stale"], true);
    let events = f.graph("state", json!({})).unwrap()["events"].clone();
    let relayed: Vec<_> = events
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "instruction")
        .collect();
    assert_eq!(relayed.len(), 2);
    assert_eq!(relayed[0]["actor"], "user");
    assert_eq!(relayed[0]["data"]["text"], "  用 B，转慢一点  ");
    assert_eq!(relayed[1]["data"]["seen_revision"], 0);
    assert_eq!(relayed[1]["data"]["revision"], 1);
    // An instruction is not a surface response.
    assert_ne!(
        f.graph("state", json!({})).unwrap()["activity"]["s"]["status"],
        "done"
    );

    assert!(f
        .graph("instruct", json!({"text":"   ","revision":1}))
        .is_err());
    assert!(f
        .graph("instruct", json!({"text":"x","revision":9}))
        .unwrap_err()
        .contains("Unknown graph revision"));
    f.turn = None;
    assert!(f
        .graph("instruct", json!({"text":"x","revision":1}))
        .is_err());
}

#[test]
fn host_config_overrides_limits_and_rejects_unknown_settings() {
    let f = Fixture::graph_task();
    std::fs::write(
        f.root.join("config.json"),
        json!({"instruction_max_bytes":4}).to_string(),
    )
    .unwrap();
    assert!(f
        .graph("instruct", json!({"text":"abcd","revision":0}))
        .is_ok());
    assert!(f
        .graph("instruct", json!({"text":"abcde","revision":0}))
        .unwrap_err()
        .contains("exceeds 4 bytes"));
    std::fs::write(
        f.root.join("config.json"),
        json!({"instruction_max_byte":4}).to_string(),
    )
    .unwrap();
    assert!(f
        .graph("view", json!({}))
        .unwrap_err()
        .contains("Unknown setting"));
    std::fs::write(
        f.root.join("config.json"),
        json!({"mcp_deadline_s":0}).to_string(),
    )
    .unwrap();
    assert!(f
        .graph("view", json!({}))
        .unwrap_err()
        .contains("positive integer"));
}

#[test]
fn published_visual_files_can_be_opened_resumed_and_exported_without_a_provider() {
    use base64::{engine::general_purpose::STANDARD, Engine};
    let f = Fixture::graph_task();
    fs::write(f.root.join("config.json"), json!({
        "image_port":11435,"image_timeout_s":600,"image_output_bytes":33554432,
        "model_aliases":{"local":"review-text","painting":{"kind":"image","backend":"local","model":"image-model"}}
    }).to_string()).unwrap();
    f.call(&["task", "new", "--model", "local"]);
    let denied = f.run(&["task", "new", "--model", "painting"]);
    assert!(!denied.status.success());
    assert!(String::from_utf8_lossy(&denied.stderr).contains("Unknown model alias"));

    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+j0b0AAAAASUVORK5CYII=";
    f.insert(
        "task",
        "task",
        json!({"workspace":"studio","work":{},"inputs":{}}),
    );
    f.insert("workspace", "studio", json!({"images":[]}));
    f.insert("revision", "painting", json!({"result.png":png}));
    f.insert("revision", "published", json!({"painting/result.png":png}));
    f.insert(
        "graph_delivery",
        "visual",
        json!({
            "id":"visual","task":"closed","workspace":"studio","revision":"published",
            "bindings":{"painting":{"spool":"model:painting","revision":"painting"}}
        }),
    );
    let opened = f.graph("open", json!({"delivery":"visual"})).unwrap();
    assert_eq!(opened["files"]["painting"]["result.png"], png);
    let resumed = f.graph("resume", json!({"delivery":"visual"})).unwrap();
    let original: String =
        f.db.query_row(
            "SELECT json_extract(body,'$.inputs.original') FROM objects WHERE kind='task' AND id=?",
            [resumed["task"].as_str().unwrap()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(original, "published");
    let path = f.root.canonicalize().unwrap().join("export");
    let dest = path.to_str().unwrap();
    let policy = f.root.join("flows.json");
    fs::write(
        &policy,
        json!([["export", "model:painting", dest]]).to_string(),
    )
    .unwrap();
    f.call(&[
        "workspace",
        "policy",
        "set",
        "studio",
        "--file",
        policy.to_str().unwrap(),
    ]);
    let args = ["export", "visual", dest, "--task", "task"];
    let request = f.call(&args);
    let id = request["request_id"].as_str().unwrap();
    f.call(&[
        "permission",
        "decide",
        "--task",
        "task",
        "--request-id",
        id,
        "--decision",
        "once",
    ]);
    let mut approved = args.to_vec();
    approved.extend(["--request-id", id]);
    let result = f.run(&approved);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(
        fs::read(path.join("painting/result.png")).unwrap(),
        STANDARD.decode(png).unwrap()
    );
}

#[test]
fn new_submissions_require_admitted_panels_but_legacy_receipts_and_deliveries_reopen() {
    use base64::{engine::general_purpose::STANDARD, Engine};
    let f = Fixture::graph_task();
    let legacy = json!({"id":"old","kind":"surface","package":"ui","inputs":{"ui":{"input":"package"}},"response":{"type":"object","properties":{}},"outputs":["response"]});
    let submission =
        |node: Value| json!({"base_revision":0,"idempotency_key":"one","nodes":[node]});
    for node in [
        legacy.clone(),
        json!({"id":"pub","kind":"delivery","package":"ui","inputs":{"ui":{"input":"package"}},"outputs":[]}),
        {
            let mut n = Fixture::surface("bad");
            n["spool"] = json!("other@demo");
            n
        },
        {
            let mut n = Fixture::surface("bad");
            n["panel"] = json!("absent");
            n
        },
        {
            let mut n = Fixture::surface("bad");
            n["response"] = json!({});
            n
        },
    ] {
        assert!(f.graph("submit", submission(node)).is_err());
    }
    let args = submission(legacy.clone());
    let receipt = json!({"revision":1});
    f.insert(
        "graph_submission",
        r#"["task", "one"]"#,
        json!({"args":args,"receipt":receipt}),
    );
    f.insert("graph","task",json!({"revision":1,"nodes":{"old":legacy},"activity":{"old":{"status":"done"}},"events":[]}));
    assert_eq!(f.graph("submit", args).unwrap(), receipt);
    let html = "<p>Historical delivery</p>";
    let pkg = json!({"version":1,"entry":"index.html","files":{"index.html":html},"bindings":[],"response":null});
    f.insert(
        "revision",
        "old-ui",
        json!({"panel.json":STANDARD.encode(pkg.to_string())}),
    );
    f.insert("graph_delivery","published",json!({"id":"published","task":"task","package":"ui","bindings":{"ui":{"revision":"old-ui"}}}));
    assert_eq!(
        f.graph("open", json!({"delivery":"published"})).unwrap()["html"],
        html
    );

    // An already waiting v1 surface retains its original attempt and authority.
    use sha2::{Digest, Sha256};
    let stamp = format!("{:x}", Sha256::digest(br#"["active", "legacy", "legacy"]"#));
    let mut interactive = pkg;
    interactive["response"] = legacy["response"].clone();
    f.insert(
        "revision",
        "old-decision",
        json!({"panel.json":STANDARD.encode(interactive.to_string())}),
    );
    f.insert("graph","task",json!({"revision":1,"nodes":{"old":legacy},"activity":{"old":{
        "id":"existing","status":"waiting","authority":stamp,"bindings":{"ui":{"revision":"old-decision"}}
    }},"events":[]}));
    let request = json!({"node":"old","request":"existing"});
    assert_eq!(f.graph("panel", request.clone()).unwrap()["html"], html);
    f.graph("viewed", request.clone()).unwrap();
    assert_eq!(
        f.graph(
            "respond",
            json!({"node":"old","request":"existing","value":{}})
        )
        .unwrap()["status"],
        "done"
    );
}

#[test]
fn interactive_and_json_answers_compete_for_one_attempt() {
    use std::{io::Write, process::Stdio};
    let f = Fixture::graph_task();
    f.graph(
        "submit",
        json!({"base_revision":0,"idempotency_key":"ask","nodes":[Fixture::surface("question")]}),
    )
    .unwrap();
    f.decide_graph("once");
    let list = f.call(&["decision", "list", "--task", "task"]);
    let request = list[0]["request"].as_str().unwrap();
    let answer = |json: bool, data: &[u8]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_an"));
        cmd.args([
            "decision",
            "answer",
            "--task",
            "task",
            "--node",
            "question",
            "--request",
            request,
        ]);
        if json {
            cmd.args(["--json", "-"]);
        }
        let mut child = cmd
            .env("AN_HOME", &f.root)
            .env("AN_TURN", "active")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(data).unwrap();
        child
    };
    assert!(!answer(true, br#"{"choice":"invalid"}"#)
        .wait()
        .unwrap()
        .success());
    let mut a = answer(false, b"invalid\nA\n");
    let mut b = answer(true, br#"{"choice":"B"}"#);
    assert_ne!(a.wait().unwrap().success(), b.wait().unwrap().success());
    let state = f.graph("state", json!({})).unwrap();
    assert_eq!(
        state["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["kind"] == "responded")
            .count(),
        1
    );
    assert!(!answer(true, br#"{"choice":"A"}"#).wait().unwrap().success());
}

#[test]
fn intent_denial_resolves_an_existing_preview_request() {
    let f = Fixture::graph_task();
    f.graph("submit", json!({"base_revision":0,"nodes":[Fixture::surface("preview")],"idempotency_key":"preview"})).unwrap();
    let pending = ["permission", "pending", "--task", "task"];
    assert_eq!(f.call(&pending).as_array().unwrap().len(), 1);
    let path = f.root.join("intent.json");
    let routes = json!([{"operation":"preview","origin":"task-input:package","source":{"input":"package"},"destination":"studio"}]);
    fs::write(&path, routes.to_string()).unwrap();
    let card = f.call(&[
        "permission",
        "intent-propose",
        "--task",
        "task",
        "--file",
        path.to_str().unwrap(),
    ]);
    f.call(&[
        "permission",
        "intent-decide",
        "--task",
        "task",
        "--request-id",
        card["id"].as_str().unwrap(),
        "--decision",
        "deny",
    ]);
    assert_eq!(f.call(&pending), json!([]));
    assert_eq!(
        f.graph("state", json!({})).unwrap()["activity"]["preview"]["status"],
        "failed"
    );
}

#[test]
fn later_instructions_can_add_routes_without_reopening_earlier_decisions() {
    let mut f = Fixture::graph_task();
    // Resume a graph whose surface already produced a response before this turn.
    f.insert(
        "graph",
        "task",
        json!({"revision":1, "events":[],
        "nodes":{"source":Fixture::surface("source")},
        "activity":{"source":{"id":"source-v1","attempt":1,"status":"done",
                              "outputs":{"response":{"revision":"panel"}}}}}),
    );
    f.insert(
        "task",
        "task",
        json!({"work":{"test@demo":"work"},
        "inputs":{"package":"panel","addition":"panel"}}),
    );
    let preview = |origin: &str, source: Value| json!({"operation":"preview","origin":origin,"source":source,"destination":"studio"});
    let response = json!({"node":"source","port":"response"});
    let first_route = preview("response", response.clone());
    let denied_route = preview("task-input:package", json!({"input":"package"}));
    let new_route = preview("task-input:addition", json!({"input":"addition"}));

    let instruct = |text: &str| {
        f.graph("instruct", json!({"revision":1,"text":text}))
            .unwrap()["cursor"]
            .clone()
    };
    let initial_cursor = instruct("Review the first response");
    let initial = f.propose(json!({"turn_scope":[first_route, denied_route]}));
    f.decide_intent(&initial, json!(["allow", "deny"]));
    let preview_from = |id: &str, source: &Value| {
        let mut node = Fixture::surface(id);
        node["inputs"]["ui"] = source.clone();
        let revision = f.graph("view", json!({})).unwrap()["revision"].clone();
        f.graph(
            "submit",
            json!({"base_revision":revision,"nodes":[node],"idempotency_key":id}),
        )
        .unwrap();
        f.graph("state", json!({})).unwrap()["activity"][id].clone()
    };
    assert_eq!(preview_from("first", &response)["status"], "waiting");

    let state = f.graph("state", json!({})).unwrap();
    let agent_or_host_event = state["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|event| event["kind"] != "instruction")
        .unwrap()["cursor"]
        .clone();
    let proposal =
        |cursor: &Value, route: &Value| json!({"turn_scope":[route],"instruction_cursor":cursor});
    assert!(!f
        .propose_output(json!({"turn_scope":[new_route]}))
        .status
        .success());
    for cursor in [
        initial_cursor,
        agent_or_host_event,
        json!(0),
        json!(9999),
        json!("2"),
    ] {
        assert!(!f
            .propose_output(proposal(&cursor, &new_route))
            .status
            .success());
    }
    let superseded = instruct("Review the additional input");
    let next = instruct("Preview the additional input in Studio");
    assert!(!f
        .propose_output(proposal(&superseded, &new_route))
        .status
        .success());
    // A later instruction cannot turn an existing denial into a fresh allow vote.
    assert!(!f
        .propose_output(proposal(&next, &denied_route))
        .status
        .success());
    let card = f.propose(proposal(&next, &new_route));
    assert_ne!(card, initial);
    let pending = f.call(&["permission", "intent-show", "--task", "task"]);
    assert_eq!(pending["id"], card.as_str());
    assert_eq!(pending["routes"].as_array().unwrap().len(), 1);
    assert_eq!(pending["status"], "pending");
    let scopes = f.graph("state", json!({})).unwrap()["turn_scopes"].clone();
    assert_eq!(scopes[0]["id"], initial.as_str());
    assert_eq!(scopes[0]["decisions"], json!(["allow", "deny"]));
    assert_eq!(scopes[1]["id"], card.as_str());
    assert!(scopes
        .as_array()
        .unwrap()
        .iter()
        .all(|c| c.get("stamp").is_none()));
    assert_eq!(preview_from("retained", &response)["status"], "waiting");
    let denied = preview_from("denied", &json!({"input":"package"}));
    assert_eq!(denied["status"], "failed");
    assert!(denied["error"].as_str().unwrap().contains("Denied"));
    assert_eq!(
        preview_from("addition", &json!({"input":"addition"}))["status"],
        "permission_required"
    );

    f.decide_intent(&card, json!(["allow"]));
    assert_eq!(
        f.graph("state", json!({})).unwrap()["activity"]["addition"]["status"],
        "waiting"
    );
    // A recovered source now has a different immutable output. Approval for
    // its original bytes must still be pinned to the first card's identity.
    f.insert("revision", "v2", json!({"changed":"Yg=="}));
    f.db.execute("UPDATE objects SET body=json_set(body,'$.activity.source.outputs.response.revision','v2') WHERE kind='graph' AND id='task'", []).unwrap();
    assert_eq!(
        preview_from("changed", &response)["status"],
        "permission_required"
    );
    assert_eq!(
        preview_from("still-denied", &json!({"input":"package"}))["status"],
        "failed"
    );

    let replacement = f.call(&["permission", "begin", "--task", "task"]);
    f.turn = Some(replacement["turn"].as_str().unwrap().to_owned());
    assert!(f
        .call(&["permission", "intent-show", "--task", "task"])
        .is_null());
    assert!(!f
        .run(&[
            "permission",
            "intent-decide",
            "--task",
            "task",
            "--request-id",
            &card,
            "--decision",
            "allow"
        ])
        .status
        .success());
    let fresh = f.propose(json!({"turn_scope":[first_route]}));
    f.decide_intent(&fresh, json!(["allow"]));
    assert!(!f
        .propose_output(proposal(&next, &new_route))
        .status
        .success());
}

#[test]
fn delegated_mcp_can_propose_an_amendment_only_for_a_current_instruction() -> anyhow::Result<()> {
    use rmcp::{model::CallToolRequestParams, transport::TokioChildProcess, ServiceExt};

    let mut f = Fixture::graph_task();
    let owner = f.call(&["permission", "begin", "--task", "task"]);
    f.turn = Some(owner["turn"].as_str().unwrap().to_owned());
    let initial = f.propose(json!({"turn_scope":[{
        "operation":"preview","origin":"task-input:package",
        "source":{"input":"package"},"destination":"studio"
    }]}));
    f.decide_intent(&initial, json!(["allow"]));
    let added = json!({"operation":"publish","origin":"task-input:package",
                       "source":{"input":"package"},"destination":"task"});
    let cursor = f
        .graph(
            "instruct",
            json!({"revision":0,"text":"Deliver the source as well"}),
        )
        .unwrap()["cursor"]
        .clone();
    let token = f.call(&["permission", "delegate", "--task", "task"])["agent_token"].clone();

    tokio::runtime::Runtime::new()?.block_on(async {
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_an"));
        command
            .args(["mcp", "--task", "task"])
            .env("AN_HOME", &f.root)
            .env_remove("AN_TURN")
            .env("AN_AGENT_TOKEN", token.as_str().unwrap());
        let peer = ().serve(TokioChildProcess::new(command)?).await?;
        let request = |cursor: Value| {
            let args = json!({"routes":[added],"instruction_cursor":cursor});
            CallToolRequestParams::new("an_scope_propose")
                .with_arguments(args.as_object().unwrap().clone())
        };
        let bad = peer.call_tool(request(json!(9999))).await?;
        assert_eq!(bad.is_error, Some(true));
        let response = peer.call_tool(request(cursor.clone())).await?;
        let text = &response.content[0].as_text().unwrap().text;
        assert_ne!(response.is_error, Some(true), "{text}");
        let card: Value = serde_json::from_str(text)?;
        assert!(card.get("stamp").is_none());
        assert_eq!(card["status"], "pending");
        assert_eq!(
            f.call(&["permission", "intent-show", "--task", "task"])["id"],
            card["id"]
        );
        let tools = peer.list_all_tools().await?;
        assert!(!tools.iter().any(|tool| tool.name.contains("decide")));
        f.decide_intent(card["id"].as_str().unwrap(), json!(["allow"]));
        f.call(&["permission", "begin", "--task", "task"]);
        let stale = peer.call_tool(request(cursor)).await?;
        assert_eq!(stale.is_error, Some(true));
        peer.cancel().await?;
        Ok(())
    })
}

#[test]
fn intent_decisions_survive_process_restart_and_expire_with_authority() {
    for change in ["turn", "policy"] {
        let f = Fixture::graph_task();
        let file = f.root.join("intent.json");
        fs::write(&file,json!([{"operation":"preview","origin":"task-input:package","source":{"input":"package"},"destination":"studio"}]).to_string()).unwrap();
        let card = f.call(&[
            "permission",
            "intent-propose",
            "--task",
            "task",
            "--file",
            file.to_str().unwrap(),
        ]);
        assert_eq!(card["routes"][0]["revision"], "panel");
        assert!(card.get("stamp").is_none());
        let decide = [
            "permission",
            "intent-decide",
            "--task",
            "task",
            "--request-id",
            card["id"].as_str().unwrap(),
            "--decision",
            "allow",
        ];
        let first = f.call(&decide);
        assert_eq!(first, f.call(&decide));
        assert_eq!(
            first,
            f.call(&["permission", "intent-show", "--task", "task"])
        );
        f.graph("submit",json!({"base_revision":0,"nodes":[Fixture::surface("before")],"idempotency_key":"first"})).unwrap();
        assert_eq!(
            f.graph("state", json!({})).unwrap()["activity"]["before"]["status"],
            "waiting"
        );
        if change == "turn" {
            f.call(&["permission", "begin", "--task", "task"]);
        } else {
            fs::write(&file, r#"{"default":"ask","effects":[]}"#).unwrap();
            f.call(&[
                "permission",
                "policy",
                "--task",
                "task",
                "--file",
                file.to_str().unwrap(),
            ]);
            assert_eq!(
                f.call(&["permission", "intent-show", "--task", "task"]),
                Value::Null
            );
            f.graph("submit",json!({"base_revision":1,"nodes":[Fixture::surface("after")],"idempotency_key":"second"})).unwrap();
            assert_eq!(
                f.graph("state", json!({})).unwrap()["activity"]["after"]["status"],
                "permission_required"
            );
        }
        assert!(!f.run(&decide).status.success());
    }
}

#[test]
fn mixed_intent_settles_pending_inputs_before_the_node_can_proceed() {
    for decision in ["ask", "deny"] {
        let f = Fixture::graph_task();
        f.insert(
            "task",
            "task",
            json!({"work":{"test@demo":"work"},"inputs":{"a":"panel","b":"panel","other":"panel"}}),
        );
        let delivery = |id: &str, inputs: Value| json!({"id":id,"kind":"delivery","inputs":inputs,"outputs":[]});
        let nodes = [
            delivery("both", json!({"a":{"input":"a"},"b":{"input":"b"}})),
            delivery("independent", json!({"c":{"input":"other"}})),
        ];
        f.graph(
            "submit",
            json!({"base_revision":0,"nodes":nodes,"idempotency_key":"deliver"}),
        )
        .unwrap();
        let route = |name: &str| json!({"operation":"publish","origin":format!("task-input:{name}"),"source":{"input":name},"destination":"task"});
        let card = f.propose(json!([route("a"), route("b")]));
        let pending = f.graph("requests", json!({})).unwrap();
        let pending = pending.as_array().unwrap();
        assert_eq!(pending.len(), 2);
        let covered = pending.iter().find(|r| r["scope"][1] == "a").unwrap();
        assert_eq!(covered["intent"], card);
        let independent = pending.iter().find(|r| r["scope"][1] == "c").unwrap();
        assert!(independent.get("intent").is_none());
        f.call(&[
            "permission",
            "decide",
            "--task",
            "task",
            "--request-id",
            independent["id"].as_str().unwrap(),
            "--decision",
            "once",
        ]);
        f.decide_intent(&card, json!(["allow", decision]));
        let pending = f.call(&["permission", "pending", "--task", "task"]);
        let state = f.graph("state", json!({})).unwrap();
        assert_eq!(state["activity"]["independent"]["status"], "done");
        if decision == "deny" {
            assert_eq!(pending, json!([]));
            assert_eq!(state["activity"]["both"]["error"], "Denied by turn intent");
        } else {
            assert_eq!(pending.as_array().unwrap().len(), 1);
            assert_eq!(pending[0]["scope"][1], "b");
            f.decide_graph("once");
            assert_eq!(
                f.graph("state", json!({})).unwrap()["activity"]["both"]["status"],
                "done"
            );
        }
    }
}

#[test]
fn explicit_ask_requires_a_new_confirmation_despite_a_turn_grant() {
    let f = Fixture::graph_task();
    let submit = |id: &str, rev: u64| {
        f.graph(
            "submit",
            json!({"base_revision":rev,"nodes":[Fixture::surface(id)],"idempotency_key":id}),
        )
        .unwrap()
    };
    submit("first", 0);
    f.decide_graph("turn");
    let id = f.propose(json!([{"operation":"preview","origin":"task-input:package","source":{"input":"package"},"destination":"studio"}]));
    f.decide_intent(&id, json!(["ask"]));
    submit("second", 1);
    assert_eq!(
        f.graph("state", json!({})).unwrap()["activity"]["second"]["status"],
        "permission_required"
    );
    f.decide_graph("once");
    assert_eq!(
        f.graph("state", json!({})).unwrap()["activity"]["second"]["status"],
        "waiting"
    );
}

#[test]
fn explicit_ask_requires_a_new_confirmation_despite_a_host_allowance() {
    let f = Fixture::graph_task();
    f.graph(
        "submit",
        json!({"base_revision":0,"nodes":[Fixture::surface("review")],"idempotency_key":"review"}),
    )
    .unwrap();
    let requests = f.graph("requests", json!({})).unwrap();
    f.graph("control", json!({"action":"pause"})).unwrap();
    f.call(&[
        "permission",
        "effect",
        "--task",
        "task",
        "--request-id",
        requests[0]["id"].as_str().unwrap(),
        "--decision",
        "allow",
    ]);
    let card = f.propose(json!([{"operation":"preview","origin":"task-input:package","source":{"input":"package"},"destination":"studio"}]));
    f.decide_intent(&card, json!(["ask"]));
    f.graph("control", json!({"action":"resume"})).unwrap();
    assert_eq!(
        f.graph("state", json!({})).unwrap()["activity"]["review"]["status"],
        "permission_required"
    );
    f.decide_graph("once");
    assert_eq!(
        f.graph("state", json!({})).unwrap()["activity"]["review"]["status"],
        "waiting"
    );
}

#[test]
fn pause_gates_direct_load_and_both_run_selectors_before_reservation() {
    let f = Fixture::graph_task();
    f.insert("task", "other", json!({"work":{}}));
    f.graph("control", json!({"action":"pause"})).unwrap();
    for args in [
        vec!["load", "--task", "task", "--spool", "unavailable"],
        vec![
            "run",
            "--task",
            "task",
            "--spool",
            "unavailable",
            "--",
            "true",
        ],
        vec![
            "run",
            "--task",
            "task",
            "--instance",
            "unavailable",
            "--",
            "true",
        ],
    ] {
        let out = f.run(&args);
        assert!(String::from_utf8_lossy(&out.stderr).contains("Task paused"));
    }
    assert_eq!(
        f.call(&["permission", "pending", "--task", "task"]),
        json!([])
    );
    let count: usize =
        f.db.query_row(
            "SELECT count(*) FROM objects WHERE kind IN ('instance','run','model_call')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 0);
    let different = f.run(&["run", "--task", "other", "--spool", "missing", "--", "true"]);
    assert!(String::from_utf8_lossy(&different.stderr).contains("Load the spool first"));
    f.graph("control", json!({"action":"resume"})).unwrap();
    let out = f.run(&["run", "--task", "task", "--spool", "missing", "--", "true"]);
    assert!(String::from_utf8_lossy(&out.stderr).contains("Load the spool first"));
}

#[test]
fn repeated_stop_includes_direct_runs_and_leaves_other_tasks_alone() {
    let f = Fixture::graph_task();
    for (task, id) in [("task", "direct"), ("other", "independent")] {
        f.insert("run", id, json!({"id":id,"task":task,"status":"running"}));
    }
    for _ in 0..2 {
        let stopped = f.graph("control", json!({"action":"stop"})).unwrap();
        assert_eq!(stopped["cancelling"], json!(["direct"]));
        assert_eq!(
            f.call(&["status", "--task", "task", "direct"])["status"],
            "cancel_pending"
        );
    }
    let status:String=f.db.query_row("SELECT json_extract(body,'$.status') FROM objects WHERE kind='run' AND id='independent'",[],|r|r.get(0)).unwrap();
    assert_eq!(status, "running");
}

#[test]
fn submission_records_only_an_authorized_instruction_and_replays_once() {
    let f = Fixture::graph_task();
    f.graph("control", json!({"action":"pause"})).unwrap();
    let sent = f
        .graph("instruct", json!({"revision":0,"text":"Keep the original"}))
        .unwrap();
    let args = json!({"base_revision":0,"idempotency_key":"redirect","instruction_cursor":sent["cursor"],"nodes":[Fixture::surface("replacement")]});
    for cursor in [json!(1), json!(0), json!(999), json!("2")] {
        let mut bad = args.clone();
        bad["instruction_cursor"] = cursor;
        assert!(f
            .graph("submit", bad)
            .unwrap_err()
            .contains("current task and authority"));
    }
    let accepted = f.graph("submit", args.clone()).unwrap();
    assert_eq!(f.graph("submit", args.clone()).unwrap(), accepted);
    let state = f.graph("state", json!({})).unwrap();
    let linked: Vec<_> = state["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["instruction_cursor"] == sent["cursor"])
        .collect();
    assert_eq!(linked.len(), 1);
    assert_eq!(linked[0]["nodes"], json!(["replacement"]));
    let policy = f.root.join("policy");
    fs::write(&policy, r#"{"default":"ask","effects":[]}"#).unwrap();
    f.call(&[
        "permission",
        "policy",
        "--task",
        "task",
        "--file",
        policy.to_str().unwrap(),
    ]);
    let mut stale = args;
    stale["idempotency_key"] = json!("another");
    stale["base_revision"] = json!(1);
    assert!(f
        .graph("submit", stale)
        .unwrap_err()
        .contains("current task and authority"));
}

#[test]
fn direct_start_queued_on_the_task_lock_observes_the_committed_pause() {
    use std::process::Stdio;
    let f = Fixture::graph_task();
    f.graph("control", json!({"action":"resume"})).unwrap();
    let lock = fs::File::open(f.root.join("locks/task")).unwrap();
    lock.lock().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_an"))
        .env("AN_HOME", &f.root)
        .args(["run", "--task", "task", "--spool", "missing", "--", "true"])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    assert!(child.try_wait().unwrap().is_none());
    f.db.execute("UPDATE objects SET body=json_set(body,'$.control','paused') WHERE kind='graph' AND id='task'",[]).unwrap();
    drop(lock);
    let result = child.wait_with_output().unwrap();
    assert!(String::from_utf8_lossy(&result.stderr).contains("Task paused"));
}

#[test]
fn redirect_closes_an_already_viewed_decision() {
    let f = Fixture::graph_task();
    f.graph(
        "submit",
        json!({"base_revision":0,"idempotency_key":"start","nodes":[Fixture::surface("choice")]}),
    )
    .unwrap();
    f.decide_graph("once");
    let state = f.graph("state", json!({})).unwrap();
    let request = json!({"node":"choice","request":state["activity"]["choice"]["id"]});
    f.graph("viewed", request.clone()).unwrap();
    let sent = f
        .graph("instruct", json!({"revision":1,"text":"Keep the original"}))
        .unwrap();
    f.graph("submit",json!({"base_revision":1,"instruction_cursor":sent["cursor"],"idempotency_key":"redirect","supersede":["choice"],"nodes":[]})).unwrap();
    let mut old = request;
    old["value"] = json!({"choice":"A"});
    assert!(f.graph("respond", old).is_err());
    assert_eq!(
        f.graph("state", json!({})).unwrap()["activity"]["choice"]["status"],
        "superseded"
    );
}

#[test]
fn cancel_settles_an_unknown_run_after_its_instance_was_removed() {
    let f = Fixture::graph_task();
    f.insert(
        "instance",
        "gone",
        json!({
            "id":"gone", "task":"task", "status":"unloaded", "intent":"unload", "active":null
        }),
    );
    f.insert(
        "run",
        "attempt",
        json!({
            "id":"attempt", "task":"task", "instance":"gone", "status":"unknown"
        }),
    );
    let status = |op| f.call(&[op, "--task", "task", "attempt"])["status"].clone();
    assert_eq!(status("status"), "unknown");
    assert_eq!(status("cancel"), "cancelled");
    assert_eq!(status("cancel"), "cancelled");
}

#[test]
fn stop_reconciles_idle_instance_for_an_indeterminate_attempt() {
    let f = Fixture::graph_task();
    f.insert("instance","idle", json!({"id":"idle","name":"an-idle","task":"task","intent":"stop","status":"cleanup_pending","active":null}));
    f.insert(
        "run",
        "attempt",
        json!({"id":"attempt","instance":"idle","task":"task","status":"unknown"}),
    );
    f.insert(
        "graph",
        "task",
        json!({"revision":1,"events":[],"nodes":{"job":{"id":"job","kind":"run"}},
        "activity":{"job":{"id":"attempt","run":"attempt","status":"unknown"}}}),
    );
    let stopped = f.graph("control", json!({"action":"stop"})).unwrap();
    assert_eq!(stopped["cancelling"], json!(["attempt"]));
    // Simulate runtime confirmation on a later connection.
    f.insert(
        "instance",
        "idle",
        json!({"id":"idle","task":"task","active":null,"intent":"stop","status":"unloaded"}),
    );
    assert_eq!(
        f.graph("state", json!({})).unwrap()["activity"]["job"]["status"],
        "cancelled"
    );
}

#[test]
fn agent_messages_reach_the_person_once_and_never_answer_surfaces() {
    let mut f = Fixture::graph_task();
    let asked = f
        .graph("instruct", json!({"text":"做一张海报","revision":0}))
        .unwrap();
    let cursor = asked["cursor"].clone();
    let say = json!({"text":"收到，先出两张草图","purpose":"progress","reply_to":cursor,"idempotency_key":"m1"});
    let first = f.graph("say", say.clone()).unwrap();
    assert_eq!(first, f.graph("say", say.clone()).unwrap(), "idempotent");
    let mut changed = say.clone();
    changed["text"] = json!("different");
    assert!(f.graph("say", changed).unwrap_err().contains("Idempotency"));

    let view = f.graph("view", json!({})).unwrap();
    let messages: Vec<_> = view["timeline"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["kind"] == "message")
        .collect();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["text"], "收到，先出两张草图");
    assert_eq!(messages[0]["reply_to"], cursor);

    for bad in [
        json!({"text":"  ","idempotency_key":"e"}),
        json!({"text":"x","purpose":"decide","idempotency_key":"p"}),
        json!({"text":"x","reply_to":999,"idempotency_key":"r"}),
    ] {
        assert!(f.graph("say", bad).is_err());
    }
    // Without the turn the agent cannot speak, and the timeline hides messages.
    f.turn = None;
    assert!(f
        .graph("say", json!({"text":"x","idempotency_key":"n"}))
        .is_err());
    assert!(!f
        .graph("view", json!({}))
        .unwrap()
        .to_string()
        .contains("先出两张草图"));
}

#[test]
fn closing_collects_private_revisions_and_preserves_delivery_lineage() {
    let f = Fixture::graph_task();
    let live = [
        "shared",
        "published",
        "bound",
        "driver-input",
        "model-output",
        "save-input",
        "old-code",
        "direct-input",
        "direct-output",
        "direct-work",
        "active-port",
        "pending-work",
    ];
    let dead = ["scratch", "discarded-output"];
    for id in live.iter().chain(&dead) {
        f.insert("revision", id, json!({"data":"cGF5bG9hZA=="}));
    }
    f.insert(
        "task",
        "task",
        json!({"inputs":{"draft":"scratch","source":"shared"},"work":{}}),
    );
    f.insert("task", "other", json!({"inputs":{"same":"shared"}}));
    f.insert(
        "graph",
        "other",
        json!({"activity":{"worker":{"outputs":{"port":{"revision":"active-port"}}}}}),
    );
    f.insert(
        "task",
        "pending",
        json!({"closed":true,"work":{"spool":"pending-work"}}),
    );
    f.insert(
        "instance",
        "pending-i",
        json!({"task":"pending","status":"cleanup_pending"}),
    );
    let graph = json!({
        "nodes":{"driver":{},"save":{},"model":{},"choice":{"save":{"node":"save"}},
                 "delivery":{"inputs":{"a":{"node":"choice","port":"document"}},"after":["model"]},
                 "discarded":{}},
        "drivers":{"choice":"driver"},
        "activity":{"driver":{"status":"done","evidence":{"input":"driver-input","code":"old-code"}},
                    "save":{"status":"done","evidence":{"input":"save-input"}},
                    "model":{"status":"done","evidence":{"output":"model-output"}},
                    "choice":{"status":"done"},"delivery":{"status":"done"},
                    "discarded":{"status":"failed","evidence":{"output":"discarded-output"}}},
        "events":[]
    });
    f.insert("graph", "task", graph);
    f.insert(
        "graph_delivery",
        "group",
        json!({"task":"task","node":"delivery","revision":"published",
        "bindings":{"a":{"revision":"bound"}}}),
    );
    f.insert(
        "run",
        "direct",
        json!({"task":"task","status":"delivered","input":"direct-input",
        "output":"direct-output","result_work":"direct-work"}),
    );
    f.graph("finish", json!({})).unwrap();
    let report = || -> Value {
        let value: String =
            f.db.query_row(
                "SELECT body FROM objects WHERE kind='revision_gc' AND id='task'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        serde_json::from_str(&value).unwrap()
    };
    let first = report();
    assert_eq!(first["revisions_removed"], 2);
    for id in live.iter().chain(&dead) {
        let exists: bool =
            f.db.query_row(
                "SELECT EXISTS(SELECT 1 FROM objects WHERE kind='revision' AND id=?)",
                [id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(exists, live.contains(id), "{id}");
    }
    f.graph("finish", json!({})).unwrap();
    assert_eq!(report(), first);
}

#[test]
fn workspace_sessions_keys_and_delivery_pages_remain_distinct() {
    let f = Fixture::new();
    f.insert("image", "demo", json!("demo"));
    let workspace = || {
        f.call(&["workspace", "create", "--spool", "demo"])["workspace"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let first = workspace();
    let other = workspace();
    let bind = |ws: &str, harness: &str, selector: &str| {
        f.run(&[
            "workspace",
            "bind",
            ws,
            "--harness",
            harness,
            selector,
            "same",
        ])
    };
    let new = |harness: &str, selector: &str| {
        f.call(&["task", "new", "--harness", harness, selector, "same"])["task"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    assert!(bind(&first, "one", "--key").status.success());
    assert!(bind(&first, "one", "--session").status.success());
    assert!(bind(&other, "two", "--session").status.success());
    assert!(!bind(&other, "one", "--session").status.success());
    let producer = new("one", "--key");
    let reader = new("one", "--session");
    let outsider = new("two", "--session");
    assert_ne!(producer, reader);
    f.insert(
        "instance",
        "busy",
        json!({"task":producer,"status":"running"}),
    );
    assert!(!f
        .run(&["task", "new", "--harness", "one", "--key", "same"])
        .status
        .success());
    f.insert(
        "instance",
        "busy",
        json!({"task":producer,"status":"unloaded"}),
    );
    assert_ne!(new("one", "--key"), producer);
    for n in 0..53 {
        let files = if n == 51 { json!([]) } else { json!(["file"]) };
        let status = if n == 52 { "failed" } else { "delivered" };
        f.insert(
            "run",
            &n.to_string(),
            json!({"task":producer,"status":status,"outputs":files,"output":"rev"}),
        );
    }
    let page = f.call(&["deliveries", "--task", &reader]);
    assert_eq!(page["items"].as_array().unwrap().len(), 50);
    let next = page["next"].as_i64().unwrap().to_string();
    let last = f.call(&["deliveries", "--task", &reader, "--after", &next]);
    assert_eq!(last["items"].as_array().unwrap().len(), 1);
    assert_eq!(last["items"][0]["id"], "50");
    assert_eq!(
        f.call(&["deliveries", "--task", &outsider])["items"],
        json!([])
    );
}

#[test]
fn editing_one_host_effect_preserves_other_rules_and_invalidates_pending_requests() {
    let mut f = Fixture::new();
    f.insert("task", "t", json!({"work":{},"inputs":{}}));
    for id in ["one", "two", "private"] {
        f.insert("run", id, json!({"id":id,"task":"t","error":"sample"}));
    }
    let file = f.root.join("policy.json");
    let effect = |id: &str, decision: &str| json!({"operation":"log","scope":[id,"agent"],"details":{},"decision":decision});
    fs::write(&file,json!({"default":"unavailable","effects":[effect("one","ask"),effect("two","ask"),effect("private","deny")]}).to_string()).unwrap();
    let issued = f.call(&[
        "permission",
        "begin",
        "--task",
        "t",
        "--file",
        file.to_str().unwrap(),
    ]);
    f.turn = Some(issued["turn"].as_str().unwrap().into());
    let ask = |id| {
        f.call(&["log", "--task", "t", id])["request_id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let one = ask("one");
    let two = ask("two");
    let change = |req| {
        f.run(&[
            "permission",
            "effect",
            "--task",
            "t",
            "--request-id",
            req,
            "--decision",
            "allow",
        ])
    };
    assert!(change(&one).status.success());
    assert!(!change(&two).status.success());
    assert_eq!(f.call(&["permission", "pending", "--task", "t"]), json!([]));
    assert!(f.run(&["log", "--task", "t", "one"]).status.success());
    assert!(!f.run(&["log", "--task", "t", "private"]).status.success());
    assert_ne!(ask("two"), two);
}

#[test]
fn instructions_distinguish_seen_events_from_reception_without_changing_revision() {
    let f = Fixture::graph_task();
    let first = f
        .graph(
            "instruct",
            json!({"text":"first","revision":0,"seen_cursor":0}),
        )
        .unwrap();
    assert_eq!(first["context"]["seen_cursor"], 0);
    assert_eq!(first["context"]["received_cursor"], 0);
    let late = f
        .graph(
            "instruct",
            json!({"text":"agree","revision":0,"seen_cursor":0}),
        )
        .unwrap();
    assert_eq!(late["stale"], false);
    assert_eq!(late["context"]["events_advanced"], true);
    assert_eq!(late["context"]["received_cursor"], first["cursor"]);
    let legacy = f
        .graph("instruct", json!({"text":"legacy","revision":0}))
        .unwrap();
    assert!(legacy["context"]["seen_cursor"].is_null());
    assert!(legacy["context"]["events_advanced"].is_null());
    for invalid in [json!(-1), json!(999), json!("1"), Value::Null] {
        assert!(f
            .graph(
                "instruct",
                json!({"text":"invalid","revision":0,"seen_cursor":invalid})
            )
            .is_err());
    }
    let graph = f.graph("state", json!({})).unwrap();
    assert_eq!(graph["events"].as_array().unwrap().len(), 3);
    assert_eq!(graph["events"][1]["data"]["context"], late["context"]);
}

#[test]
fn instruction_position_must_exist_as_a_pair() {
    let f = Fixture::graph_task();
    let old = f
        .graph(
            "instruct",
            json!({"text":"old","revision":0,"seen_cursor":0}),
        )
        .unwrap();
    f.graph(
        "submit",
        json!({"idempotency_key":"advance","base_revision":0,
        "nodes":[Fixture::surface("confirm")]}),
    )
    .unwrap();
    let before = f.graph("state", json!({})).unwrap();
    for cursor in [json!(0), old["cursor"].clone()] {
        let error = f
            .graph(
                "instruct",
                json!({"text":"invalid","revision":1,"seen_cursor":cursor}),
            )
            .unwrap_err();
        assert!(
            error.contains("revision and event cursor differ"),
            "{error}"
        );
    }
    assert_eq!(
        f.graph("state", json!({})).unwrap()["cursor"],
        before["cursor"]
    );
    let late = f
        .graph(
            "instruct",
            json!({"text":"old view","revision":0,"seen_cursor":old["cursor"]}),
        )
        .unwrap();
    assert_eq!(late["stale"], true);
}

#[test]
fn invalid_cleanup_target_preserves_durable_attempt_and_events() {
    let f = Fixture::graph_task();
    for target in [
        json!(null),
        json!({"done":null}),
        json!("future"),
        json!("running"),
    ] {
        let graph = json!({"revision":1,"nodes":{"job":{"id":"job","kind":"expand","spool":"demo"}},
            "events":[],"activity":{"job":{"id":"attempt","status":"cleanup_pending","after_cleanup":target,"extension":{"keep":true}}}});
        f.insert("graph", "task", graph.clone());
        for _ in 0..2 {
            let error = f.graph("state", json!({})).unwrap_err();
            assert!(
                error.contains("job") && error.contains("attempt"),
                "{error}"
            );
            let saved: String =
                f.db.query_row(
                    "SELECT body FROM objects WHERE kind='graph' AND id='task'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(serde_json::from_str::<Value>(&saved).unwrap(), graph);
        }
    }
}

#[test]
fn graph_wait_reports_live_task_transitions_and_delivery_files() -> anyhow::Result<()> {
    use rmcp::{model::CallToolRequestParams, transport::TokioChildProcess, ServiceExt};
    use std::time::{Duration, Instant};

    let f = Fixture::graph_task();
    tokio::runtime::Runtime::new()?.block_on(async {
        let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_an"));
        cmd.args(["mcp", "--task", "task"])
            .env("AN_HOME", &f.root)
            .env("AN_TURN", f.turn.as_ref().unwrap());
        let peer = ().serve(TokioChildProcess::new(cmd)?).await?;
        let wait = async |args: Value| {
            let request = CallToolRequestParams::new("an_graph_wait")
                .with_arguments(args.as_object().unwrap().clone());
            let response = peer.call_tool(request).await?;
            let text = &response.content[0].as_text().unwrap().text;
            anyhow::ensure!(response.is_error != Some(true), "{text}");
            Ok::<Value, anyhow::Error>(serde_json::from_str(text)?)
        };
        let start = Instant::now();
        assert_eq!(wait(json!({"timeout_seconds":1})).await?,
                   json!({"reason":"timeout","cursor":0,"revision":0}));
        assert!(start.elapsed() >= Duration::from_secs(1));

        let submission = json!({"base_revision":0,"idempotency_key":"review","nodes":[Fixture::surface("review")]});
        let mut invalid = submission.clone();
        let scope = f.propose(json!({"turn_scope":[{
            "operation":"preview","origin":"task-input:package","source":{"input":"package"},"destination":"studio"
        }]}));
        assert_eq!(wait(json!({"timeout_seconds":0})).await?["reason"], "awaiting_permission");
        invalid["decision_receipt"] = json!(scope);
        f.decide_intent(&scope, json!(["allow"]));
        let error = f.graph("submit", invalid).unwrap_err();
        assert!(error.contains("Expected an accepted decision in this task"));
        assert!(error.contains("Omit decision_receipt"));

        let (waiting, ()) = tokio::join!(
            wait(json!({"timeout_seconds":5})),
            async {
                tokio::time::sleep(Duration::from_millis(300)).await;
                f.graph("submit", submission).unwrap();
            }
        );
        let waiting = waiting?;
        assert_eq!(waiting["reason"], "awaiting_person");
        assert_eq!(waiting["node"], "review");
        assert_eq!(waiting["revision"], 1);

        f.graph("submit", json!({"base_revision":1,"idempotency_key":"publish","nodes":[
            {"kind":"delivery","id":"publish","inputs":{"result":{"input":"package"}},"outputs":[]}
        ]})).unwrap();
        f.decide_graph("once");
        let published = wait(json!({"after":waiting["cursor"],"timeout_seconds":0})).await?;
        assert_eq!(published["reason"], "completed");
        assert_eq!(published["deliveries"][0]["files"], json!(["result/spool/code/panels/test.html"]));
        assert!(published["deliveries"][0]["id"].is_string());
        let again = wait(json!({"after":published["cursor"],"timeout_seconds":0})).await?;
        assert_eq!(again["reason"], "awaiting_person");

        let request = f.graph("view", json!({})).unwrap()["activity"]["review"]["id"].clone();
        let panel = json!({"node":"review","request":request});
        f.graph("viewed", panel.clone()).unwrap();
        let mut answer = panel;
        answer["value"] = json!({"choice":"A"});
        f.graph("respond", answer).unwrap();
        let done = wait(json!({"after":published["cursor"],"timeout_seconds":0})).await?;
        assert_eq!(done["reason"], "completed");
        assert_eq!(done["deliveries"], published["deliveries"]);
        peer.cancel().await?;
        Ok(())
    })
}

#[test]
fn invalid_surface_outputs_explain_exact_repair_and_roll_back_batch() {
    let f = Fixture::graph_task();
    for (save, outputs) in [
        (false, json!(["response", "document"])),
        (true, json!(["response"])),
        (true, json!(["document", "response"])),
    ] {
        let mut node = Fixture::surface("confirm");
        if save {
            node["save"] = json!({"node":"writer","port":"page"});
        }
        node["outputs"] = outputs.clone();
        let error = f
            .graph(
                "submit",
                json!({"base_revision":0,"idempotency_key":"bad-panel",
            "nodes":[Fixture::surface("first"),node]}),
            )
            .unwrap_err();
        let expected = if save {
            json!(["response", "document"])
        } else {
            json!(["response"])
        };
        for part in [
            "Node 'confirm'",
            if save {
                "has a save binding"
            } else {
                "has no save binding"
            },
            &format!("Expected outputs {expected}, got {outputs}"),
            &format!("write \"outputs\":{expected}"),
            "choice",
            "inputs.ui",
        ] {
            assert!(error.contains(part), "{error}");
        }
        let state = f.graph("state", json!({})).unwrap();
        assert_eq!(state["nodes"], json!({}));
        assert_eq!(state["revision"], 0);
    }
}

#[test]
fn delegated_plan_loop_is_static_transactional_and_cursor_ordered() -> anyhow::Result<()> {
    let mut f = Fixture::graph_task();
    f.turn = Some(
        f.call(&["permission", "begin", "--task", "task"])["turn"]
            .as_str()
            .unwrap()
            .to_owned(),
    );
    f.insert(
        "admission",
        "worker",
        json!({"manifest":{"schema":"an.spool/v1","inputs":[],"outputs":[]}}),
    );
    f.insert(
        "task",
        "task",
        json!({"work":{"test@demo":"work","test@worker":"work"},"inputs":{"package":"panel","private":"panel"}}),
    );
    let token = f.call(&["permission", "delegate", "--task", "task"])["agent_token"].clone();
    for action in ["enable", "review"] {
        let mut denied = Command::new(env!("CARGO_BIN_EXE_an"))
            .env("AN_HOME", &f.root)
            .env_remove("AN_TURN")
            .env("AN_AGENT_TOKEN", token.as_str().unwrap())
            .args(["plan", action, "--task", "task"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()?;
        use std::io::Write;
        denied.stdin.take().unwrap().write_all(b"{}")?;
        assert!(String::from_utf8_lossy(&denied.wait_with_output()?.stderr).contains("controller"));
    }
    let denied = json!({"operation":"preview","origin":"task-input:private","source":{"input":"private"},"destination":"studio"});
    let prior = f.propose(json!([denied]));
    f.decide_intent(&prior, json!(["deny"]));
    f.call(&["plan", "enable", "--task", "task"]);
    tokio::runtime::Runtime::new()?.block_on(exercise_plan_loop(&f, token.as_str().unwrap()))
}

async fn exercise_plan_loop(f: &Fixture, token: &str) -> anyhow::Result<()> {
    use rmcp::{model::CallToolRequestParams, transport::TokioChildProcess, ServiceExt};
    let cmd = ["plan", "review", "--task", "task"];
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_an"));
    command
        .args(["mcp", "--task", "task"])
        .env("AN_HOME", &f.root)
        .env_remove("AN_TURN")
        .env("AN_AGENT_TOKEN", token);
    let peer = ().serve(TokioChildProcess::new(command)?).await?;
    let call = async |name: &'static str, args: Value| {
        let response = peer
            .call_tool(
                CallToolRequestParams::new(name).with_arguments(args.as_object().unwrap().clone()),
            )
            .await?;
        let text = &response.content[0].as_text().unwrap().text;
        anyhow::ensure!(response.is_error != Some(true), "{text}");
        Ok::<Value, anyhow::Error>(serde_json::from_str(text)?)
    };
    for (name, args) in [
        ("an_run", json!({"argv":["demo"]})),
        ("an_publish", json!({"run":"r"})),
        (
            "an_handoff",
            json!({"run":"r","recipient_spool":"test@worker"}),
        ),
    ] {
        assert!(call(name, args)
            .await
            .unwrap_err()
            .to_string()
            .contains("an_plan_propose"));
    }
    let run = json!({"id":"job","kind":"run","spool":"test@worker","after":["confirm"],"argv":["demo"],"outputs":[]});
    let mut denied_panel = Fixture::surface("restricted");
    denied_panel["inputs"]["ui"] = json!({"input":"private"});
    let nodes = json!([Fixture::surface("confirm"),run,denied_panel,{"id":"publish","kind":"delivery","inputs":{"file":{"input":"package"}},"outputs":[]}]);
    let routes = json!([{"operation":"preview","origin":"task-input:package","source":{"input":"package"},"destination":"studio"},
            {"operation":"publish","origin":"task-input:package","source":{"input":"package"},"destination":"task"},
            {"operation":"preview","origin":"task-input:private","source":{"input":"private"},"destination":"studio"}]);
    let mut draft = json!({"previous_plan_revision":0,"base_revision":0,"idempotency_key":"first","nodes":nodes,
            "steps":[{"node":"job","description":"Process the confirmed input"}],"routes":routes});
    let mut dynamic = draft.clone();
    dynamic["nodes"][1]["kind"] = json!("expand");
    assert!(call("an_plan_propose", dynamic)
        .await
        .unwrap_err()
        .to_string()
        .contains("an_plan_propose"));
    let propose = async |d: Value| call("an_plan_propose", d).await;
    let wait = async |after: Value| {
        call("an_graph_wait", json!({"after":after,"timeout_seconds":0})).await
    };
    let review = |plan: &Value, action: &str, key: &str, feedback: Option<&str>| {
        let mut args = json!({"plan_id":plan["plan_id"],"plan_revision":plan["plan_revision"],"digest":plan["digest"],"action":action,"idempotency_key":key});
        if let Some(text) = feedback {
            args["feedback"] = json!(text);
        }
        f.json_command(&cmd, args)
    };
    let mut out_of_order = draft.clone();
    out_of_order["nodes"].as_array_mut().unwrap().push(json!({"id":"next","kind":"run","spool":"test@worker","after":["job"],"argv":["demo"],"outputs":[]}));
    out_of_order["steps"]
        .as_array_mut()
        .unwrap()
        .insert(0, json!({"node":"next","description":"Use prior result"}));
    assert!(propose(out_of_order)
        .await
        .unwrap_err()
        .to_string()
        .contains("dependency order"));
    let first = propose(draft.clone()).await?;
    assert_eq!(first, propose(draft.clone()).await?);
    let state = call("an_graph_state", json!({})).await?;
    assert_eq!(state["activity"], json!({}));
    assert_eq!(state["nodes"], json!({}));
    assert_eq!(wait(json!(0)).await?["reason"], "awaiting_plan_review");
    assert!(review(&first, "changes_requested", "review", None).is_err());
    assert!(review(&first, "changes_requested", "review", Some("  ")).is_err());
    let text = "Keep the FAQ to at most two questions.";
    let feedback = review(&first, "changes_requested", "review", Some(text)).unwrap();
    draft["idempotency_key"] = json!("second");
    draft["previous_plan_revision"] = json!(1);
    let second = propose(draft.clone()).await?;
    let rejected = review(&second, "rejected", "reject", None).unwrap();
    assert_eq!(
        review(&second, "rejected", "reject", None).unwrap(),
        rejected
    );
    draft["idempotency_key"] = json!("third");
    draft["previous_plan_revision"] = json!(2);
    let third = propose(draft).await?;
    assert!(review(&second, "run", "stale", None).is_err());
    let approved = review(&third, "run", "approve", None).unwrap();
    assert!(review(&third, "rejected", "race", None).is_err());
    let event = wait(first["cursor"].clone()).await?;
    for (key, expected) in [
        ("reason", json!("review_feedback")),
        ("stage", json!("plan")),
        ("action", json!("changes_requested")),
        ("feedback", json!(text)),
        ("plan_id", first["plan_id"].clone()),
        ("plan_revision", json!(1)),
        ("review_id", feedback["review_id"].clone()),
        ("cursor", feedback["cursor"].clone()),
    ] {
        assert_eq!(event[key], expected);
    }
    assert_eq!(wait(event["cursor"].clone()).await?["action"], "rejected");
    assert_eq!(
        wait(rejected["cursor"].clone()).await?["reason"],
        "plan_approved"
    );
    assert_eq!(
        call("an_graph_state", json!({})).await?["activity"],
        json!({})
    );
    let current = call("an_plan_get", json!({})).await?;
    assert_eq!(current["review"]["review_id"], approved["review_id"]);
    assert_eq!(
        f.call(&["plan", "show", "--task", "task", "--revision", "1"])["review"]["feedback"],
        text
    );
    let submit = json!({"plan_id":third["plan_id"],"plan_revision":3,"digest":third["digest"],"nodes":nodes,"base_revision":0,"idempotency_key":"submit"});
    for key in [
        "argv",
        "digest",
        "plan_revision",
        "retry",
        "base_revision",
        "decision_receipt",
    ] {
        let mut bad = submit.clone();
        match key {
            "argv" => bad["nodes"][1]["argv"] = json!(["changed"]),
            "digest" => bad[key] = json!("bad"),
            "retry" => bad[key] = json!(["other"]),
            "decision_receipt" => bad[key] = json!("missing"),
            _ => bad[key] = json!(2),
        }
        assert!(call("an_graph_submit", bad).await.is_err());
    }
    // Changing the task input invalidates the signed context even with identical node JSON.
    f.db.execute("UPDATE objects SET body=json_set(body,'$.inputs.package','replacement') WHERE kind='task' AND id='task'",[])?;
    assert!(call("an_graph_submit", submit.clone()).await.is_err());
    f.db.execute("UPDATE objects SET body=json_set(body,'$.inputs.package','panel') WHERE kind='task' AND id='task'",[])?;
    let receipt = call("an_graph_submit", submit.clone()).await?;
    assert_eq!(receipt["status"], "accepted");
    assert_eq!(receipt, call("an_graph_submit", submit.clone()).await?);
    let mut different = submit;
    different["idempotency_key"] = json!("again");
    assert!(call("an_graph_submit", different).await.is_err());
    let state = call("an_graph_state", json!({})).await?;
    assert_eq!(state["revision"], 1);
    assert_eq!(state["activity"]["restricted"]["status"], "failed");
    assert!(state["activity"]["restricted"]["error"]
        .as_str()
        .unwrap()
        .contains("Denied by turn intent"));
    assert_eq!(state["activity"]["confirm"]["status"], "waiting");
    assert_eq!(
        state["activity"]["publish"]["status"],
        "permission_required"
    );
    assert_eq!(call("an_plan_get", json!({})).await?["status"], "consumed");
    // Publications and reviews share one cursor; a later review cannot hide the delivery.
    f.decide_graph("once");
    let mut followup = json!({"base_revision":1,"previous_plan_revision":3,"idempotency_key":"followup","nodes":[Fixture::surface("later")],"steps":[],"routes":[routes[0]]});
    let fourth = propose(followup.clone()).await?;
    review(&fourth, "rejected", "last-reject", None).unwrap();
    let delivery = wait(state["cursor"].clone()).await?;
    assert_eq!(delivery["reason"], "completed");
    assert!(delivery["cursor"].as_u64().unwrap() < fourth["cursor"].as_u64().unwrap());
    assert_eq!(
        wait(delivery["cursor"].clone()).await?["action"],
        "rejected"
    );

    followup["previous_plan_revision"] = json!(4);
    followup["idempotency_key"] = json!("fresh");
    let fifth = propose(followup.clone()).await?;
    review(&fifth, "run", "approve-fifth", None).unwrap();
    f.graph(
        "instruct",
        json!({"text":"Use a revised input","revision":1}),
    )
    .unwrap();
    let obsolete = json!({"plan_id":fifth["plan_id"],"plan_revision":5,"digest":fifth["digest"],"base_revision":1,"nodes":followup["nodes"],"idempotency_key":"obsolete"});
    assert!(call("an_graph_submit", obsolete)
        .await
        .unwrap_err()
        .to_string()
        .contains("instruction"));
    peer.cancel().await?;
    Ok(())
}

#[test]
fn minutes_graph_admission_without_plan_mode_uses_existing_submit_contract() {
    let f = Fixture::graph_task();
    let image = "minutes-organize@demo";
    f.insert(
        "task",
        "task",
        json!({"work":{image:"work"},"inputs":{"minutes.json":"minutes"}}),
    );
    f.insert(
        "admission",
        "demo",
        json!({"manifest":{"schema":"an.spool/v1","inputs":[{"name":"minutes","required":true}]}}),
    );
    f.graph("control", json!({"action":"pause"})).unwrap();
    let route = json!({"operation":"input","origin":"task-input:minutes.json","destination":image,"source":{"input":"minutes.json"}});
    let card = f.propose(json!({"turn_scope":[route]}));
    f.decide_intent(&card, json!(["allow"]));
    let submission = json!({"idempotency_key":"organize","base_revision":0,"nodes":[{
        "id":"organize","kind":"run","spool":image,"argv":["python3","/spool/code/process.py","--provenance"],
        "inputs":{"minutes":{"input":"minutes.json"}},"outputs":["summary.json","blocks.json"]}]});
    let receipt = f.graph("submit", submission.clone()).unwrap();
    assert_eq!(receipt["status"], "accepted");
    assert_eq!(receipt, f.graph("submit", submission).unwrap());
    assert_eq!(
        f.graph("state", json!({})).unwrap()["activity"]["organize"]["status"],
        "queued"
    );
}
