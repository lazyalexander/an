use super::*;
use std::{fs, process::Command};

fn seed(tx: &rusqlite::Transaction, kind: &str) -> Result<()> {
    let rev = revision(tx, &json!({"note":"YQ=="}))?;
    put(
        tx,
        "task",
        "t",
        &json!({"inputs":{"note":rev},
        "model_grant":{"alias":"local","model":"fixture","budget":1}}),
    )?;
    put(tx, "turn", "t", &json!("test-turn"))?;
    if kind == "delivery" {
        put(
            tx,
            "host_policy",
            "test-turn",
            &json!({"revision":"p","default":"allow","effects":[]}),
        )?;
    }
    put(
        tx,
        "graph",
        "t",
        &json!({"revision":1,"events":[],"nodes":{
        "n":{"id":"n","kind":kind,"model":"local","inputs":{"request":{"input":"note"}}}},
        "activity":{"n":{"id":"a","attempt":1,"status":"queued"}}}),
    )
}

#[test]
fn scheduler_commit_boundaries_survive_restart() -> Result<()> {
    if let Ok(kind) = std::env::var("AN_TEST_EFFECT") {
        let mut db = connect()?;
        let cut = std::env::var("AN_TEST_CUT")?;
        if std::env::var_os("AN_TEST_REOPEN").is_none() {
            let tx = db.transaction()?;
            seed(&tx, &kind)?;
            tx.commit()?;
            let lock = instances::lock(&db, "t")?;
            let mut graph = get(&db, "graph", "t")?;
            crate::store::crash_at_commit(&db, &cut);
            advance(&mut db, "t", &mut graph, &lock)?;
            anyhow::bail!("scheduler missed injected commit boundary");
        }

        let graph = get(&db, "graph", "t")?;
        let published = kind == "delivery";
        let side_committed = cut != "before1";
        let checkpoint = side_committed;
        let count = permission::pending(&db, "t")?.len();
        assert_eq!(count, usize::from(side_committed && !published));
        assert_eq!(
            find(&db, "graph_delivery", "a")?.is_some(),
            published && side_committed
        );
        assert_eq!(
            find(&db, "graph_ready", "a")?.is_some(),
            published && side_committed
        );
        assert_eq!(
            graph["events"].as_array().unwrap().len(),
            usize::from(checkpoint)
        );
        let history: usize = db.query_row(
            "SELECT count(*) FROM pv_point WHERE task='t' AND cursor=1",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(history, usize::from(checkpoint));
        assert_eq!(
            graph["activity"]["n"]["status"],
            if checkpoint {
                if published {
                    "done"
                } else {
                    "permission_required"
                }
            } else {
                "queued"
            }
        );
        if published && side_committed {
            super::super::host("t", "instruct", &json!({"text":"next","revision":1}))?;
        }
        wake("t")?;
        wake("t")?;
        let graph = get(&db, "graph", "t")?;
        if published {
            let kinds: Vec<_> = graph["events"]
                .as_array()
                .unwrap()
                .iter()
                .map(|e| e["kind"].as_str().unwrap())
                .collect();
            if side_committed {
                assert_eq!(kinds, ["done", "instruction"]);
            } else {
                assert_eq!(kinds, ["done"]);
            }
        } else {
            let pending = permission::pending(&db, "t")?;
            assert_eq!(pending.len(), 1);
            let port = if kind == "model" { "model" } else { "request" };
            assert!(pending
                .iter()
                .any(|r| r["id"] == graph["activity"]["n"]["requests"][port]));
        }
        return Ok(());
    }
    for kind in ["model", "surface", "delivery"] {
        for cut in ["before1", "after1"] {
            let dir = std::env::temp_dir().join(uid());
            let mut child = Command::new(std::env::current_exe()?);
            child
                .args([
                    "--exact",
                    "graph::scheduler::crash_tests::scheduler_commit_boundaries_survive_restart",
                ])
                .env_clear()
                .env("AN_HOME", &dir)
                .env("AN_TURN", "test-turn")
                .env("AN_TEST_EFFECT", kind)
                .env("AN_TEST_CUT", cut);
            let killed = child.status()?;
            assert_eq!(killed.code(), Some(86), "{kind} {cut}");
            let checked = child.env("AN_TEST_REOPEN", "1").status()?;
            fs::remove_dir_all(dir)?;
            assert!(checked.success(), "{kind} {cut}");
        }
    }
    Ok(())
}

#[test]
fn policy_rotation_cannot_split_a_presentation_transition() -> Result<()> {
    if std::env::var_os("AN_TEST_ROTATE").is_none() {
        let dir = std::env::temp_dir().join(uid());
        let status = Command::new(std::env::current_exe()?).args(["--exact",
            "graph::scheduler::crash_tests::policy_rotation_cannot_split_a_presentation_transition"])
            .env_clear().env("AN_TEST_ROTATE","1").env("AN_HOME",&dir)
            .env("AN_TURN","test-turn").status()?;
        fs::remove_dir_all(dir)?;
        ensure!(status.success(), "rotation fixture failed");
        return Ok(());
    }
    let mut db = connect()?;
    let tx = db.transaction()?;
    seed(&tx, "surface")?;
    tx.commit()?;
    let _lock = instances::lock(&db, "t")?;
    let mut graph = get(&db, "graph", "t")?;
    let node = graph["nodes"]["n"].clone();
    let mut state = graph["activity"]["n"].clone();
    evidence::begin(&mut state, &evidence::digest(&permission::stamp(&db, "t")?));
    let bound = bindings(&db, "t", &graph, &node)?.unwrap();
    let policy = json!({"revision":"rotated","default":"deny","effects":[]});
    let other = connect()?;
    other.busy_timeout(std::time::Duration::ZERO)?;
    let (go, start) = std::sync::mpsc::channel();
    let (blocked, observed) = std::sync::mpsc::channel();
    let (commit, wait) = std::sync::mpsc::channel();
    let writer = std::thread::spawn(move || -> Result<()> {
        start.recv()?;
        let error = put(&other, "host_policy", "test-turn", &policy).unwrap_err();
        assert!(
            matches!(error.downcast_ref::<rusqlite::Error>(), Some(rusqlite::Error::SqliteFailure(err,_))
            if err.code == rusqlite::ErrorCode::DatabaseBusy)
        );
        assert!(permission::pending(&other, "t")?.is_empty());
        assert_eq!(
            get(&other, "graph", "t")?["activity"]["n"]["status"],
            "queued"
        );
        blocked.send(())?;
        wait.recv()?;
        let pending = permission::pending(&other, "t")?;
        assert_eq!(pending.len(), 1);
        assert_eq!(
            get(&other, "graph", "t")?["activity"]["n"]["requests"]["request"],
            pending[0]["id"]
        );
        put(&other, "host_policy", "test-turn", &policy)
    });
    transition(
        &mut db,
        "t",
        &mut graph,
        &node,
        &mut state,
        |tx: &rusqlite::Transaction, next| {
            presentation::schedule(tx, "t", &node, &bound, next)?;
            go.send(())?;
            observed.recv()?;
            Ok(())
        },
    )?;
    commit.send(())?;
    writer.join().unwrap()?;
    let before = graph.clone();
    // The reverse ordering must recheck the stamp in the write transaction.
    let result = transition(
        &mut db,
        "t",
        &mut graph,
        &node,
        &mut state,
        |tx: &rusqlite::Transaction, next| presentation::schedule(tx, "t", &node, &bound, next),
    );
    assert!(result
        .unwrap_err()
        .to_string()
        .contains("authority changed"));
    assert_eq!(graph, before);
    assert!(permission::pending(&db, "t")?.is_empty());
    Ok(())
}

#[test]
fn run_reservation_and_checkpoint_commit_before_worker_launch() -> Result<()> {
    if let Ok(cut) = std::env::var("AN_TEST_RUN_CUT") {
        let mut db = connect()?;
        if std::env::var_os("AN_TEST_REOPEN").is_some() {
            let committed = cut != "before1";
            let graph = get(&db, "graph", "t")?;
            assert_eq!(find(&db, "run", "a")?.is_some(), committed);
            assert_eq!(get(&db, "instance", "i")?["active"] == "a", committed);
            assert_eq!(graph["activity"]["n"]["status"] == "running", committed);
            assert_eq!(
                graph["events"].as_array().unwrap().len(),
                usize::from(committed)
            );
            if committed {
                let run = get(&db, "run", "a")?;
                assert!(run["worker_pid"].is_null());
                assert_eq!(crate::engine::capacity::position(&db, "a")?, Some(1));
                assert_eq!(
                    graph["activity"]["n"]["bindings"]["input"]["revision"],
                    run["bound_inputs"]["input"]["revision"]
                );
            }
            let effects: usize = db.query_row(
                "SELECT count(*) FROM objects WHERE kind='effect'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(effects, usize::from(committed));
            return Ok(());
        }
        let tx = db.transaction()?;
        let rev = revision(&tx, &json!({"f":"YQ=="}))?;
        put(
            &tx,
            "task",
            "t",
            &json!({"work":{"spool@digest":"w"},"inputs":{"file":rev}}),
        )?;
        put(&tx, "turn", "t", &json!("test-turn"))?;
        put(
            &tx,
            "host_policy",
            "test-turn",
            &json!({"revision":"p","default":"allow","effects":[]}),
        )?;
        put(&tx, "admission", "digest", &json!({}))?;
        let instance =
            json!({"id":"i","task":"t","spool":"spool@digest","status":"running","intent":"load"});
        put(&tx, "instance", "i", &instance)?;
        let node = json!({"id":"n","kind":"run","spool":"spool@digest","argv":["test"],"inputs":{"input":{"input":"file"}},"outputs":[]});
        let mut state = json!({"status":"queued","id":"a","attempt":1,"instance":"i","authority":evidence::digest(&permission::stamp(&tx,"t")?)});
        let mut graph = json!({"revision":1,"events":[],"activity":{"n":state},"nodes":{"n":node}});
        put(&tx, "graph", "t", &graph)?;
        tx.commit()?;
        let _lock = instances::lock(&db, "t")?;
        let bound = bindings(&db, "t", &graph, &node)?.unwrap();
        let manifest = json!({"inputs":[{"name":"input","required":true}]});
        crate::store::crash_at_commit(&db, &cut);
        let _intent = transition(
            &mut db,
            "t",
            &mut graph,
            &node,
            &mut state,
            |tx: &rusqlite::Transaction, next| {
                run::reserve(tx, "t", &node, &bound, next, &instance, &manifest)
            },
        )?;
        anyhow::bail!("missed reservation commit boundary");
    }
    for cut in ["before1", "after1"] {
        let dir = std::env::temp_dir().join(uid());
        let mut child = Command::new(std::env::current_exe()?);
        child.args(["--exact","graph::scheduler::crash_tests::run_reservation_and_checkpoint_commit_before_worker_launch"])
            .env_clear().env("AN_HOME",&dir).env("AN_TURN","test-turn").env("AN_TEST_RUN_CUT",cut);
        assert_eq!(child.status()?.code(), Some(86));
        let checked = child.env("AN_TEST_REOPEN", "1").status()?;
        fs::remove_dir_all(dir)?;
        ensure!(checked.success(), "reservation reopen failed");
    }
    Ok(())
}
