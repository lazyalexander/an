use crate::engine::{InstanceIntent, InstanceStatus};
use crate::runtime;
use crate::store::{connect, find, get, put, root};
use anyhow::{bail, ensure, Context, Result};
use records::{instance, run, RunStatus};
use rusqlite::{Connection, TransactionBehavior};
use serde_json::{json, Value};
use std::fs::{self, File};
use std::path::PathBuf;

mod inputs;
pub(crate) use inputs::{artifact_binding, bridge_artifact};
mod lifecycle;
mod provision;
pub(crate) mod records;
mod runs;
pub(crate) use runs::retire_unadmitted;
mod submission;
mod worker;

pub(crate) use lifecycle::{finish_unloads, request_task_unload};
use lifecycle::{load, reconcile};
use submission::submit;
use worker::spawn_worker;
pub use worker::worker;

fn string<'a>(v: &'a Value, k: &str) -> Result<&'a str> {
    v[k].as_str().with_context(|| format!("Expected {k}"))
}
pub(crate) fn lock(db: &Connection, task: &str) -> Result<File> {
    get(db, "task", task)?;
    ensure!(
        !task.contains('/') && task != "." && task != "..",
        "Invalid task ID"
    );
    let dir = root()?.join("locks");
    fs::create_dir_all(&dir)?;
    let f = File::options()
        .create(true)
        .append(true)
        .open(dir.join(task))?;
    f.lock()?;
    Ok(f)
}
fn path(i: &Value) -> Result<PathBuf> {
    Ok(root()?.join("instances").join(string(i, "id")?))
}
fn save(db: &Connection, kind: &str, r: &Value) -> Result<()> {
    put(db, kind, string(r, "id")?, r)
}
fn items(db: &Connection, kind: &str, task: &str) -> Result<Vec<Value>> {
    let mut q = db.prepare(
        "SELECT body FROM objects WHERE kind=? AND json_extract(body,'$.task')=? ORDER BY rowid",
    )?;
    let mut rows = q.query([kind, task])?;
    let mut out = vec![];
    while let Some(row) = rows.next()? {
        out.push(serde_json::from_str(&row.get::<_, String>(0)?)?);
    }
    Ok(out)
}
fn owned(db: &Connection, task: &str, id: &str) -> Result<Value> {
    let r = get(db, "run", id)?;
    ensure!(r["task"] == task, "Run outside task");
    Ok(r)
}

/// A worker can clear active after it records an uncertain guest exit. Its instance
/// then keeps the stop intent through reconciliation, even after the guest is gone.
pub(crate) fn can_cancel_run(instance: &Value, run: &str) -> bool {
    records::instance::can_cancel(instance, run)
}

fn task_state(db: &mut Connection, task: &str, t: &Value, lock: &File) -> Result<Value> {
    let mut result = t.clone();
    let mut instances = items(db, "instance", task)?;
    for i in &mut instances {
        reconcile(db, i, lock)?;
    }
    let mut spools = json!({});
    for s in t["work"].as_object().context("Invalid task")?.keys() {
        spools[s] = runtime::summary(db, s)?;
    }
    let mut runs = json!({});
    let mut stmt = db.prepare("SELECT id, json_extract(body, '$.status') FROM objects WHERE kind='run' AND json_extract(body, '$.task')=?")?;
    let mut rows = stmt.query([task])?;
    while let Some(row) = rows.next()? {
        runs[row.get::<_, String>(0)?] = json!(row.get::<_, String>(1)?);
    }
    result["task"] = json!(task);
    result["spools"] = spools;
    result["runs"] = runs;
    result["instances"] = json!(instances);
    Ok(result)
}

pub fn dispatch(task: &str, op: &str, args: &Value) -> Result<Value> {
    ensure!(
        !args
            .as_object()
            .is_some_and(|a| a.keys().any(|k| k.starts_with('_'))),
        "Reserved instance argument"
    );
    let mut db = connect()?;
    let lock = lock(&db, task)?;
    dispatch_locked(&mut db, task, op, args, &lock)
}
pub(crate) struct GraphRunContext<'a> {
    pub authority: &'a str,
    pub attempt: &'a str,
    pub bindings: &'a Value,
    pub sources: &'a Value,
    pub review_grant: Option<&'a str>,
}

#[derive(Default)]
struct Invocation<'a> {
    parallel: bool,
    driver: Option<&'a str>,
    graph: Option<&'a GraphRunContext<'a>>,
}

pub(crate) fn graph_load_locked(
    db: &mut Connection,
    task: &str,
    spool: &str,
    driver: Option<&str>,
    lock: &File,
) -> Result<Value> {
    dispatch_context(
        db,
        task,
        "load",
        &json!({"spool":spool}),
        lock,
        Invocation {
            parallel: true,
            driver,
            graph: None,
        },
    )
}

pub(crate) fn graph_run_locked(
    db: &mut Connection,
    task: &str,
    args: &Value,
    context: &GraphRunContext<'_>,
    lock: &File,
) -> Result<Value> {
    dispatch_context(
        db,
        task,
        "run",
        args,
        lock,
        Invocation {
            graph: Some(context),
            ..Invocation::default()
        },
    )
}

pub(crate) fn dispatch_locked(
    db: &mut Connection,
    task: &str,
    op: &str,
    args: &Value,
    lock: &File,
) -> Result<Value> {
    dispatch_context(db, task, op, args, lock, Invocation::default())
}

fn dispatch_context(
    db: &mut Connection,
    task: &str,
    op: &str,
    args: &Value,
    lock: &File,
    context: Invocation<'_>,
) -> Result<Value> {
    let graph_attempt = context.graph.map(|g| g.attempt);
    let t = get(db, "task", task)?;
    if t["plan_review_required"] == true
        && graph_attempt.is_none()
        && matches!(op, "run" | "publish" | "handoff")
    {
        bail!("{}", crate::graph::plan::REQUIRED);
    }
    if t["closed"] == true {
        ensure!(
            matches!(op, "state" | "status" | "unload" | "skill" | "log"),
            "Task is closed"
        );
    }
    if matches!(op, "load" | "run") {
        ensure!(
            !find(db, "graph", task)?
                .as_ref()
                .is_some_and(crate::graph::paused),
            "Task paused"
        );
    }
    match op {
        "load" => {
            return load(
                db,
                task,
                &t,
                string(args, "spool")?,
                lock,
                context.parallel,
                context.driver,
            )
        }
        "skill" => {
            let s = string(args, "spool")?;
            ensure!(t["work"].get(s).is_some(), "Spool outside task");
            return runtime::require(db, s);
        }
        "state" => return task_state(db, task, &t, lock),
        "publish" | "handoff" => return runs::publish(db, task, &t, op, args),
        "cancel" => return runs::status(db, task, runs::RunAction::Cancel, lock, args),
        "status" => return runs::status(db, task, runs::RunAction::Inspect, lock, args),
        "log" => return runs::log(db, task, args),
        "run" | "unload" => {}
        _ => bail!("Unknown operation {op}"),
    }
    let mut i = if let Some(id) = args["instance"].as_str() {
        let i = get(db, "instance", id)?;
        ensure!(
            i["task"] == task && (args["spool"].is_null() || i["spool"] == args["spool"]),
            "Instance outside requested task or spool"
        );
        i
    } else {
        items(db, "instance", task)?
            .into_iter()
            .rev()
            .find(|i| {
                i["spool"] == args["spool"]
                    && instance::status(i) != Some(InstanceStatus::Unloaded)
                    && (op != "run" || i["dedicated"] != true)
            })
            .context("Load the spool first")?
    };
    if op == "run" && i["dedicated"] == true {
        if i["owner"].is_null() && graph_attempt.is_some() {
            // Upgrade previously reserved instances only from durable graph ownership.
            let graph = get(db, "graph", task)?;
            ensure!(
                graph["activity"]
                    .as_object()
                    .is_some_and(
                        |activity| activity
                            .iter()
                            .any(|(node, a)| graph["nodes"][node]["kind"] == "expand"
                                && a["id"] == json!(graph_attempt)
                                && a["instance"] == i["id"])
                    ),
                "Missing driver reservation"
            );
            i["owner"] = json!(graph_attempt);
            save(db, "instance", &i)?;
        }
        ensure!(
            i["owner"].is_string() && i["owner"] == json!(graph_attempt),
            "Instance reserved for driver"
        );
    }
    if op == "unload" && instance::status(&i) != Some(InstanceStatus::Unloaded) {
        instance::set_intent(&mut i, InstanceIntent::Unload);
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(id) = i["active"].as_str() {
            let mut r = owned(&tx, task, id)?;
            run::set_status(&mut r, RunStatus::CancelPending);
            save(&tx, "run", &r)?;
        }
        save(&tx, "instance", &i)?;
        tx.commit()?;
    }
    reconcile(db, &mut i, lock)?;
    if op == "unload" {
        return Ok(i);
    }
    ensure!(
        i["disk_mib"].is_number(),
        "Unload and reload this instance to apply its disk budget"
    );
    let admission = runtime::require(db, string(&i, "spool")?)?;
    ensure!(
        i["platform"] == admission["platform"],
        "Reload instance on admitted platform"
    );
    submit(
        db,
        task,
        &t,
        &mut i,
        submission::SubmitRequest {
            args,
            graph: context.graph,
        },
        &admission["manifest"],
        spawn_worker,
    )
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, reason = "isolated test databases")]
mod tests;
