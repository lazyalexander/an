mod cli;
pub(crate) use cli::execute;
use cli::Action;
mod flows;
use crate::store::*;
use anyhow::{anyhow, bail, ensure, Context, Result};
pub use flows::{disclosure_gate, gate, gate_flows, graph_gate, review_gate};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior};
use serde_json::{json, Value};
use std::{collections::HashSet, env, fs, path::PathBuf};
pub fn current(db: &Connection, task: &str) -> Result<String> {
    let host = env::var("AN_TURN").unwrap_or_default();
    if host_valid(db, task, &host)? {
        return Ok(get(db, "turn", task)?
            .as_str()
            .context("Active host turn required")?
            .to_owned());
    }
    if matches!(
        env::args().nth(1).as_deref(),
        Some("mcp" | "_worker" | "_model-worker")
    ) {
        let token = env::var("AN_AGENT_TOKEN").unwrap_or_default();
        if !token.is_empty() {
            if let Some(grant) =
                find(db, "agent_auth", &hash(token.as_bytes()))?.filter(|grant| grant[0] == task)
            {
                // Legacy turn-only delegations have no verifiable launch policy.
                let scope = delegation_scope(db, task)?;
                ensure!(
                    scope.is_array() && grant[1] == scope,
                    "authority changed; this wake has ended"
                );
                return Ok(scope[0].as_str().context("Missing turn")?.to_owned());
            }
        }
    }
    bail!("Active host turn required")
}

pub(crate) fn controller_active(db: &Connection, task: &str) -> Result<bool> {
    let secret = env::var("AN_TURN").unwrap_or_default();
    ensure!(!secret.is_empty(), "Active controller credential required");
    let turn = get(db, "turn", task)?;
    ensure!(turn.is_string() || turn.is_null(), "Invalid turn record");
    Ok(turn.is_string() && host_valid(db, task, &secret)?)
}

pub(crate) fn controller(db: &Connection, task: &str) -> Result<()> {
    ensure!(
        controller_active(db, task)?,
        "Active controller credential required"
    );
    Ok(())
}

pub(crate) fn controller_identity(db: &Connection, task: &str) -> Result<String> {
    match find(db, "task_controller_identity", task)? {
        Some(value) => Ok(value
            .as_str()
            .context("Invalid controller identity")?
            .to_owned()),
        None => Ok(format!("controller:{task}")),
    }
}

pub(crate) fn persistent_controller(db: &Connection, task: &str) -> Result<String> {
    let old = get(db, "host_auth", task)?;
    let secret = env::var("AN_TURN").unwrap_or_default();
    let supplied = hash(secret.as_bytes());
    ensure!(
        !secret.is_empty() && old["controller"] == supplied,
        "Persistent controller credential required"
    );
    Ok(supplied)
}

/// Transfer control in the caller's binding transaction. Keep the host policy
/// while invalidating old turn grants, controller keys and agent credentials.
pub(crate) fn transfer_controller(db: &Connection, task: &str, digest: &str) -> Result<()> {
    let owner = persistent_controller(db, task)?;
    let old = get(db, "host_auth", task)?;
    ensure!(
        digest.len() == 64 && digest.bytes().all(|c| c.is_ascii_hexdigit()),
        "Expected new controller SHA-256 digest"
    );
    let digest = digest.to_ascii_lowercase();
    ensure!(
        owner != digest && old["turn"] != digest && digest != hash(b""),
        "Expected fresh controller"
    );
    let epoch = get(db, "turn", task)?;
    let next = uid();
    if let Some(policy) = find(db, "host_policy", epoch.as_str().context("Inactive turn")?)? {
        put(db, "host_policy", &next, &policy)?;
    }
    put(db, "turn", task, &json!(next))?;
    put(db, "host_auth", task, &json!({"controller":digest}))
}

fn host_valid(db: &Connection, task: &str, secret: &str) -> Result<bool> {
    if secret.is_empty() {
        return Ok(false);
    }
    let digest = json!(hash(secret.as_bytes()));
    if let Some(keys) = find(db, "host_auth", task)? {
        return Ok(keys["controller"] == digest || keys["turn"] == digest);
    }
    Ok(find(db, "turn", task)? == Some(json!(secret)))
}

pub fn cursors(args: Value) -> Result<Value> {
    let mut db = connect()?;
    let tx = db.transaction()?;
    let mut result = json!({});
    for (task, secret) in args.as_object().context("Expected task credentials")? {
        let Some(record) = find(&tx, "task", task)? else {
            continue;
        };
        let epoch = find(&tx, "turn", task)?.unwrap_or(Value::Null);
        let valid = host_valid(&tx, task, secret.as_str().unwrap_or(""))?;
        let (cursor,paused): (i64,bool) = tx.query_row(
            "SELECT coalesce(json_array_length(body,'$.events'),0), coalesce(json_extract(body,'$.control')='paused',0) FROM objects WHERE kind='graph' AND id=?",
            [task], |r| Ok((r.get(0)?,r.get(1)?))).optional()?.unwrap_or_default();
        let authority = if valid && epoch.is_string() {
            Some(hash(canonical(&delegation_scope(&tx, task)?).as_bytes()))
        } else {
            None
        };
        result[task] = json!({"closed":record["closed"]==true,"ended":epoch.is_null(),"active":valid,
            "generation":hash(canonical(&epoch).as_bytes()),"authority":authority,"cursor":cursor,"paused":paused});
    }
    Ok(result)
}
fn context(db: &Connection, task: &str) -> Result<(String, Value, Value)> {
    policy_context(db, task, current(db, task)?)
}
fn policy_context(db: &Connection, task: &str, turn: String) -> Result<(String, Value, Value)> {
    let t = get(db, "task", task)?;
    let flows = if let Some(w) = t["workspace"].as_str() {
        get(db, "workspace", w)?.get("policy").cloned()
    } else {
        None
    }
    .unwrap_or(json!({"revision":"legacy"}));
    let host = find(db, "host_policy", &turn)?
        .unwrap_or(json!({"revision":"legacy","default":"ask","effects":[]}));
    Ok((turn, flows, host))
}
pub(crate) fn pending(db: &Connection, task: &str) -> Result<Vec<Value>> {
    let rev = stamp(db, task)?;
    let mut stmt = db.prepare(include_str!("permission/pending.sql"))?;
    let mut rows = stmt.query([task, rev[0].as_str().context("Missing turn")?])?;
    let mut items = vec![];
    while let Some(row) = rows.next()? {
        let r: Value = serde_json::from_str(&row.get::<_, String>(0)?)?;
        if r["revisions"] == rev {
            items.push(r);
        }
    }
    Ok(items)
}
/// Recover port and instance bindings written before the graph checkpoint.
pub(crate) fn recover_attempt_requests(
    db: &Connection,
    task: &str,
    activity: &mut Value,
    stamp: &Value,
) -> Result<()> {
    let mut stmt = db.prepare(include_str!("permission/attempt_requests.sql"))?;
    let mut rows = stmt.query(rusqlite::params![task, activity["id"].as_str()])?;
    while let Some(row) = rows.next()? {
        let request: Value = serde_json::from_str(&row.get::<_, String>(0)?)?;
        if &request["revisions"] == stamp {
            let port: String = row.get(1)?;
            activity["requests"][&port] = request["id"].clone();
            if matches!(
                request["operation"].as_str(),
                Some("input" | "handoff" | "block_input")
            ) {
                activity["instance"] = request["details"][0].clone();
            }
        }
    }
    Ok(())
}

/// New graph requests carry their attempt before the scheduler checkpoint.
pub(crate) fn retire_attempt_requests(
    db: &Connection,
    task: &str,
    attempt: &str,
    linked: &Value,
) -> Result<()> {
    // Older presentation requests name the attempt in details[0]. Other older
    // requests can be identified by the graph's recorded per-port links.
    db.execute(
        "UPDATE objects SET body=json_set(body,'$.state','superseded')
         WHERE kind='request' AND json_extract(body,'$.task')=?1 AND json_extract(body,'$.state')='pending'
         AND (json_extract(body,'$.graph_attempt')=?2 OR id IN (SELECT value FROM json_each(?3))
              OR (json_extract(body,'$.operation') IN ('preview','publish') AND json_extract(body,'$.details[0]')=?2))",
        rusqlite::params![task, attempt, linked.to_string()],
    )?;
    Ok(())
}

pub fn stamp(db: &Connection, task: &str) -> Result<Value> {
    let (turn, flows, host) = context(db, task)?;
    Ok(json!([turn, flows["revision"], host["revision"]]))
}
/// Compare the scope of a previously issued delegation without treating its
/// bearer as the task controller.
pub(crate) fn delegation_scope(db: &Connection, task: &str) -> Result<Value> {
    let epoch = get(db, "turn", task)?;
    let Some(epoch) = epoch.as_str() else {
        return Ok(Value::Null);
    };
    let (turn, flows, host) = policy_context(db, task, epoch.to_owned())?;
    Ok(json!([turn, flows["revision"], host["revision"]]))
}

fn decision_key(effect: &Value) -> Result<String> {
    for field in ["operation", "scope", "details"] {
        ensure!(effect.get(field).is_some(), "Missing effect field {field}");
    }
    Ok(canonical(&json!([
        effect["operation"],
        effect["scope"],
        effect["details"]
    ])))
}
fn set_host(db: &Connection, turn: &str, mut config: Value) -> Result<String> {
    ensure!(
        matches!(
            config["default"].as_str(),
            Some("ask" | "unavailable" | "deny")
        ),
        "Invalid host default"
    );
    let mut seen = HashSet::new();
    for e in config["effects"]
        .as_array()
        .ok_or_else(|| anyhow!("Expected effects list"))?
    {
        ensure!(
            matches!(
                e["decision"].as_str(),
                Some("ask" | "unavailable" | "deny" | "allow")
            ) && seen.insert(decision_key(e)?),
            "Invalid or duplicate host decision"
        );
    }
    let rev = uid();
    config["revision"] = json!(rev);
    put(db, "host_policy", turn, &config)?;
    Ok(rev)
}
fn apply(
    action: Action,
    task: String,
    file: Option<PathBuf>,
    request_id: Option<String>,
    decision: Option<String>,
) -> Result<Value> {
    let mut db = connect()?;
    // The decision can append a graph event. Serialize with scheduler writers,
    // which hold this lock even between their SQLite transactions.
    let graph_lock = matches!(action, Action::IntentDecide)
        .then(|| crate::instances::lock(&db, &task))
        .transpose()?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    get(&tx, "task", &task)?;
    let read_policy = || -> Result<Value> {
        Ok(serde_json::from_slice(&fs::read(
            file.as_ref()
                .ok_or_else(|| anyhow!("Expected policy file"))?,
        )?)?)
    };
    let wake_graph = matches!(
        action,
        Action::Decide | Action::Policy | Action::Effect | Action::IntentDecide
    );
    let result = if matches!(action, Action::Begin) {
        ensure!(get(&tx, "task", &task)?["closed"] != true, "Task is closed");
        let previous = find(&tx, "host_auth", &task)?;
        if previous.is_some() || find(&tx, "turn", &task)?.is_some_and(|v| v.is_string()) {
            ensure!(
                host_valid(&tx, &task, &env::var("AN_TURN").unwrap_or_default())?,
                "Controller credential required"
            );
        }
        let epoch = uid();
        let turn = uid();
        let controller = uid();
        let owner = previous
            .as_ref()
            .map(|k| k["controller"].clone())
            .unwrap_or_else(|| json!(hash(controller.as_bytes())));
        put(
            &tx,
            "host_auth",
            &task,
            &json!({"controller":owner,"turn":hash(turn.as_bytes())}),
        )?;
        put(&tx, "turn", &task, &json!(epoch))?;
        if file.is_some() {
            set_host(&tx, &epoch, read_policy()?)?;
        }
        let mut result = json!({"turn":turn});
        if previous.is_none() {
            result["controller"] = json!(controller);
        }
        result
    } else {
        let turn = current(&tx, &task)?;
        match action {
            Action::Begin => unreachable!(),
            Action::Delegate => {
                ensure!(
                    find(&tx, "host_auth", &task)?.is_some(),
                    "Begin a new turn before delegating a legacy credential"
                );
                let scope = stamp(&tx, &task)?;
                let authority = hash(canonical(&scope).as_bytes());
                let token =
                    hash(canonical(&json!(["agent", env::var("AN_TURN")?, authority])).as_bytes());
                put(
                    &tx,
                    "agent_auth",
                    &hash(token.as_bytes()),
                    &json!([task, scope]),
                )?;
                json!({"agent_token":token, "authority":authority})
            }
            Action::IntentShow => crate::intent::public(crate::intent::show(&tx, &task)?),
            Action::IntentPropose => {
                crate::intent::public(crate::intent::propose(&tx, &task, read_policy()?)?)
            }
            Action::IntentDecide => {
                let id = request_id.context("Expected intent ID")?;
                let decisions = if let Some(value) = decision {
                    let count = crate::intent::show(&tx, &task)?["routes"]
                        .as_array()
                        .context("Stale intent")?
                        .len();
                    if matches!(value.as_str(), "allow" | "deny") {
                        json!(vec![value; count])
                    } else {
                        serde_json::from_str(&value)?
                    }
                } else {
                    read_policy()?
                };
                crate::intent::public(crate::intent::decide(&tx, &task, &id, decisions)?)
            }
            Action::End => {
                put(&tx, "turn", &task, &Value::Null)?;
                json!({"closed":true})
            }
            Action::Policy => json!(set_host(&tx, &turn, read_policy()?)?),
            Action::Pending => json!(pending(&tx, &task)?),
            Action::Preview => {
                let id = request_id.context("Expected request id")?;
                let r = get(&tx, "request", &id)?;
                ensure!(
                    r["task"] == task
                        && r["state"] == "pending"
                        && r["revisions"] == stamp(&tx, &task)?
                        && r["operation"] == "mcp",
                    "Expected current pending bridge request"
                );
                let scope = &r["scope"];
                let server = scope[0].as_str().context("Invalid bridge")?;
                let raw = scope[1].as_str().context("Invalid tool")?;
                ensure!(
                    get(&tx, "server", server)?["revision"] == scope[2]
                        && get(&tx, "task", &task)?["tools"][format!("{server}/{raw}")] == scope[2],
                    "Bridge grant changed"
                );
                let revision = r["details"]["source_revision"]
                    .as_str()
                    .context("Request has no artifact source")?;
                let source = crate::transfer::source(&tx, &task, &scope[3])?;
                ensure!(
                    source.as_ref().is_some_and(|(rev, _)| rev == revision),
                    "Bridge candidate changed"
                );
                json!({"revision":revision, "files":get(&tx,"revision",revision)?})
            }
            Action::Decide | Action::Effect => {
                let id = request_id.ok_or_else(|| anyhow!("Expected request id"))?;
                let decision = decision.ok_or_else(|| anyhow!("Expected decision"))?;
                let mut r = get(&tx, "request", &id)?;
                ensure!(
                    r["turn"] == turn && r["task"] == task && r["state"] == "pending",
                    "Invalid or stale decision"
                );
                ensure!(r["revisions"] == stamp(&tx, &task)?, "Policy changed");
                if matches!(action, Action::Effect) {
                    let (_, _, mut host) = context(&tx, &task)?;
                    let key = decision_key(&r)?;
                    let effects = host["effects"]
                        .as_array_mut()
                        .ok_or_else(|| anyhow!("Invalid host effects"))?;
                    effects.retain(|e| decision_key(e).ok() != Some(key.clone()));
                    effects.push(json!({"operation":r["operation"],"scope":r["scope"],"details":r["details"],"decision":decision}));
                    json!({"revision":set_host(&tx,&turn,host)?})
                } else {
                    if !matches!(decision.as_str(), "deny" | "turn" | "once") {
                        bail!("Invalid user decision")
                    }
                    r["state"] = json!(decision);
                    put(&tx, "request", &id, &r)?;
                    if decision == "turn" {
                        put(
                            &tx,
                            "grant",
                            r["scope_key"]
                                .as_str()
                                .ok_or_else(|| anyhow!("Invalid scope"))?,
                            &json!(true),
                        )?;
                    }
                    json!({"request_id":id,"decision":decision})
                }
            }
        }
    };
    tx.commit()?;
    drop(graph_lock);
    if wake_graph {
        crate::graph::wake(&task)?;
    }
    Ok(result)
}
