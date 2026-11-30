//! Only explicitly handed-in blocks enter the primary agent's review inbox.
use crate::{
    permission,
    provenance::{Actor, BlockRef, Right},
    store::{find, get, uid},
};
use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};

fn workspace(db: &Connection, task: &str) -> Result<String> {
    Ok(get(db, "task", task)?["workspace"]
        .as_str()
        .context("Task requires a workspace")?
        .to_owned())
}

pub(crate) fn is_primary(db: &Connection, task: &str) -> Result<bool> {
    let ws = workspace(db, task)?;
    let Some(identity) = find(db, "workspace_primary", &ws)? else {
        return Ok(false);
    };
    let binding = get(
        db,
        "binding",
        identity.as_str().context("Invalid primary identity")?,
    )?;
    Ok(binding["workspace"] == ws && binding["task"] == task)
}

pub(crate) fn authorize(
    db: &Connection,
    actor: &Actor,
    source: &BlockRef,
    request: Option<&str>,
) -> Result<Option<Value>> {
    let ws = workspace(db, &actor.task)?;
    get(db, "workspace_primary", &ws).context("Workspace has no primary inbox")?;
    let registered = crate::provenance::block_registration(db, &actor.task, source)?
        .context("Review block unavailable in source task")?;
    let evidence = if let Some(ref id) = registered.attempt {
        let run = find(db, "run", id)?.unwrap_or(Value::Null);
        super::follow_up::disclosure(db, &run, false)?
    } else {
        None
    };
    if registered.attempt.is_some() && evidence.is_none() {
        let material = crate::provenance::registered_material(db, &actor.task, source)?;
        if let Some(approval) =
            super::follow_up::return_approval(db, &actor.task, &material, Some(source))?
        {
            return permission::review_gate(
                db,
                &actor.task,
                "submit_review",
                json!([source, ws]),
                json!(["review"]),
                request,
                &[json!(["submit_review", source, ws])],
                Some(&approval),
            );
        }
    }
    permission::disclosure_gate(
        db,
        &actor.task,
        "submit_review",
        json!([source, ws]),
        json!(["review"]),
        request,
        &[json!(["submit_review", source, ws])],
        evidence.as_ref(),
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Submission {
    pub idempotency_key: String,
    pub source: BlockRef,
}

#[derive(serde::Serialize)]
struct Receipt<'a> {
    id: &'a str,
    workspace: &'a str,
    source: &'a BlockRef,
    task: &'a str,
    registration_cursor: u64,
    attempt: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    follow_up: Option<String>,
    sender: &'a str,
    grant: &'a str,
    recipient: &'static str,
    purpose: &'static str,
    status: &'static str,
}

pub(crate) fn submit(db: &Connection, actor: &Actor, source: &BlockRef) -> Result<Value> {
    let grant = actor
        .grant
        .as_ref()
        .context("Review hand-in requires an approved delegation")?;
    actor.require(
        db,
        Right::SubmitReview {
            source: source.clone(),
        },
    )?;
    let ws = workspace(db, &actor.task)?;
    let registration = crate::provenance::block_registration(db, &actor.task, source)?
        .context("Review block unavailable in source task")?;
    let id = uid();
    let receipt = Receipt {
        id: &id,
        workspace: &ws,
        source,
        task: &actor.task,
        registration_cursor: registration.cursor,
        attempt: registration.attempt,
        follow_up: registration.follow_up,
        sender: &actor.id,
        grant,
        recipient: "primary",
        purpose: "review",
        status: "pending",
    };
    let mut receipt = serde_json::to_value(receipt)?;
    if let Some(attempt) = receipt["attempt"].as_str() {
        let run = find(db, "run", attempt)?.unwrap_or(Value::Null);
        let required = super::follow_up::disclosure(db, &run, false)?;
        if required.is_some() || run.get("review_grant").is_some() {
            let delegated = crate::provenance::review_hand_in(db, grant)?;
            ensure!(
                delegated.parent == run["review_grant"],
                "Review hand-in requires the provision grant"
            );
            if let Some(evidence) = required {
                let request = delegated
                    .disclosure
                    .as_ref()
                    .and_then(Value::as_str)
                    .context("Review hand-in requires frozen report approval")?;
                let approved = get(db, "request", request)?;
                ensure!(
                    approved["state"] == "used"
                        && approved["operation"] == "submit_review"
                        && approved["scope"] == json!([source, ws])
                        && approved["disclosure"] == evidence,
                    "Review disclosure approval changed"
                );
            }
            if let Some(id) = delegated.disclosure.as_ref() {
                receipt["disclosure_request"] = id.clone();
            }
            let material = crate::provenance::registered_material(db, &actor.task, source)?;
            if let Some(approval) =
                super::follow_up::return_approval(db, &actor.task, &material, Some(source))?
            {
                consume_review_approval(db, &approval, &id)?;
                receipt["review_approval"] = json!(approval);
            }
            if let Some(parent) = run.get("review_grant") {
                receipt["review_grant"] = parent.clone();
            }
        }
    }
    db.execute(
        "INSERT INTO pv_inbox(workspace,receipt,artifact,version,block,metadata)
         VALUES(?,?,?,?,?,?)",
        params![
            ws,
            id,
            source.artifact.0,
            source.version.0,
            source.block,
            receipt.to_string()
        ],
    )?;
    Ok(receipt)
}

fn consume_review_approval(db: &Connection, approval: &str, receipt: &str) -> Result<()> {
    let inserted = db.execute(
        "INSERT INTO objects(kind,id,body) VALUES('review_return',?,json_quote(?)) ON CONFLICT(kind,id) DO NOTHING",
        params![approval,receipt],
    )?;
    ensure!(inserted == 1, "Approved review already handed in");
    Ok(())
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, reason = "isolated test databases")]
mod approval_tests {
    use super::*;

    #[test]
    fn rollback_leaves_the_review_available_and_commit_spends_it_once() -> Result<()> {
        let mut db = Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE objects(kind,id,body,PRIMARY KEY(kind,id))")?;
        let tx = db.transaction()?;
        consume_review_approval(&tx, "approval", "interrupted")?;
        tx.rollback()?;
        consume_review_approval(&db, "approval", "accepted")?;
        assert!(consume_review_approval(&db, "approval", "other").is_err());
        assert_eq!(get(&db, "review_return", "approval")?, "accepted");
        Ok(())
    }
}

pub(crate) fn list(db: &Connection, actor: &Actor) -> Result<Value> {
    actor.require(db, Right::ReadInbox)?;
    ensure!(is_primary(db, &actor.task)?, "Primary inbox outside task");
    let mut stmt = db.prepare(include_str!("inbox.sql"))?;
    let mut rows = stmt.query([workspace(db, &actor.task)?])?;
    let mut items = vec![];
    while let Some(row) = rows.next()? {
        let receipt: Value = serde_json::from_str(&row.get::<_, String>(0)?)?;
        let mut item = json!({"receipt":receipt,"text":row.get::<_,String>(1)?});
        if let Some(metadata) = row.get::<_, Option<String>>(2)? {
            item["disposition"] = serde_json::from_str(&metadata)?;
        }
        items.push(item);
    }
    Ok(json!({"items":items}))
}

#[derive(Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    Adopt,
    Return,
    RequestEvidence,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Review {
    pub idempotency_key: String,
    receipt: String,
    outcome: Outcome,
}

pub(crate) fn review(db: &Connection, actor: &Actor, review: &Review) -> Result<Value> {
    let ws = workspace(db, &actor.task)?;
    let submission: String = db
        .query_row(
            "SELECT metadata FROM pv_inbox WHERE workspace=? AND receipt=?",
            params![ws, review.receipt],
            |row| row.get(0),
        )
        .optional()?
        .context("Unknown workspace inbox receipt")?;
    let submission: Value = serde_json::from_str(&submission)?;
    let disposition = json!({
        "id": uid(), "receipt": review.receipt, "source": submission["source"],
        "workspace": ws, "task": actor.task, "actor": actor.id, "grant": actor.grant,
        "outcome": review.outcome
    });
    let inserted = db.execute(
        "INSERT INTO pv_inbox_disposition(receipt,metadata) VALUES(?,?)
         ON CONFLICT(receipt) DO NOTHING",
        params![review.receipt, disposition.to_string()],
    )?;
    ensure!(inserted == 1, "Inbox receipt already reviewed");
    Ok(disposition)
}
