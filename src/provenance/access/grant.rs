use super::{record::GrantRecord, Actor, Right};
use crate::{
    permission,
    store::{get, hash, put, uid},
};
use anyhow::{ensure, Context, Result};
use rusqlite::Connection;
use serde_json::{json, Value};
pub(in crate::provenance) fn grant(db: &Connection, actor: &Actor, args: &Value) -> Result<Value> {
    actor.controller()?;
    let target = args["target"].as_str().context("Expected target task")?;
    let request_id = args["request_id"].as_str();
    let workspace = get(db, "task", &actor.task)?["workspace"].clone();
    ensure!(
        actor.task == target
            || (workspace.is_string() && get(db, "task", target)?["workspace"] == workspace),
        "Target outside workspace"
    );
    let epoch = get(db, "turn", target)?;
    ensure!(epoch.is_string(), "Target turn inactive");
    let rights: Vec<Right> = serde_json::from_value(args["rights"].clone())?;
    ensure!(!rights.is_empty(), "Empty grant");
    if rights
        .iter()
        .any(|r| matches!(r, Right::ProvideReview { .. }))
    {
        ensure!(
            rights.len() == 1 && workspace.is_string() && target == actor.task,
            "Expected one task-local review authorization"
        );
    }
    let delegable = args
        .get("delegate_snapshot")
        .map(|value| {
            value
                .as_bool()
                .context("Expected boolean delegate_snapshot")
        })
        .transpose()?
        .unwrap_or(false);
    ensure!(
        !delegable
            || (actor.task == target
                && matches!(rights.as_slice(), [Right::InspectSnapshot { .. }])),
        "Delegation requires a same-task snapshot"
    );
    validate_rights(db, actor, target, &rights)?;
    if let Some(id) = rights.iter().find_map(|right| match right {
        Right::InspectSnapshot { snapshot } => Some(snapshot),
        _ => None,
    }) {
        ensure!(
            rights.len() == 1,
            "Snapshot reader requires an exclusive read-only grant"
        );
        if let Some(request) =
            crate::provenance::snapshot::authorize(db, actor, id, target, delegable, request_id)?
        {
            return Ok(request);
        }
    }
    let review_approval = match prepare_review(db, target, &workspace, &rights, request_id)? {
        Approval::Pending(request) => return Ok(request),
        Approval::Ready(value) => value,
    };
    let review_parent = match prepare_return(db, actor, target, &rights, request_id)? {
        Approval::Pending(request) => return Ok(request),
        Approval::Ready(value) => value,
    };
    let evidence: Vec<_> = rights
        .iter()
        .filter_map(|right| match right {
            Right::Evidence { snapshot } => Some(snapshot),
            _ => None,
        })
        .collect();
    if !evidence.is_empty() {
        if let Some(p) = permission::gate(
            db,
            &actor.task,
            "log",
            json!(["delegate", target, evidence]),
            json!([epoch]),
            request_id,
            None,
        )? {
            return Ok(p);
        }
    }
    let authority =
        match prepare_mandate(db, actor, target, &rights, request_id, args.get("mandate"))? {
            Approval::Pending(request) => return Ok(request),
            Approval::Ready(value) => value,
        };
    let id = uid();
    let secret = uid();
    let mut record = json!({
        "id":id, "issuer":actor.id, "task":actor.task, "target":target, "epoch":epoch,
        "target_scope":permission::delegation_scope(db,target)?,
        "source_scope":permission::delegation_scope(db,&actor.task)?,
        "delegate_snapshot":delegable, "rights":rights, "active":true
    });
    if let Some((reference, rule)) = authority {
        record["mandate"] = json!(reference);
        record["mandate_owner"] = rule["owner"].clone();
        record["mandate_standard"] = rule["terms"]["standard"].clone();
    }
    if matches!(rights.as_slice(), [Right::SubmitReview { .. }]) {
        if let Some(request) = request_id {
            let authorization = get(db, "request", request)?;
            if !authorization["disclosure"].is_null() {
                record["disclosure_request"] = json!(request);
            }
        }
    }
    if let Some(approval) = review_approval {
        record["review_approval"] = json!(approval);
    }
    if let Some(parent) = review_parent {
        record["review_parent"] = parent;
    }
    GrantRecord::parse(&record)?.save(db, &id)?;
    put(db, "provenance_key", &hash(secret.as_bytes()), &json!(id))?;
    Ok(json!({"grant":id,"token":secret}))
}

pub(in crate::provenance) fn revoke(db: &Connection, actor: &Actor, args: &Value) -> Result<Value> {
    actor.controller()?;
    let id = args["grant"].as_str().context("Expected grant")?;
    revoke_by_id(db, actor, id)
}

fn revoke_by_id(db: &Connection, actor: &Actor, id: &str) -> Result<Value> {
    let mut record = GrantRecord::load(db, id)?;
    let authority = match record.snapshot_parent.as_deref() {
        Some(parent) => {
            let parent = GrantRecord::load(db, parent)?;
            parent.issuer.as_deref() == Some(actor.id.as_str()) && parent.task == actor.task
        }
        None => record.issuer.as_deref() == Some(actor.id.as_str()),
    };
    ensure!(authority, "Outside authority");
    if record.active {
        record.revoked_at = Some(crate::store::unix_seconds()?);
        record.active = false;
    }
    record.save(db, id)?;
    Ok(json!({"grant":id,"active":false}))
}

fn validate_rights(db: &Connection, actor: &Actor, target: &str, rights: &[Right]) -> Result<()> {
    for right in rights {
        if matches!(right, Right::ReadInstruction { .. }) {
            ensure!(
                target == actor.task,
                "Instruction reader requires the same task"
            );
        }
        ensure!(
            !matches!(right, Right::Release { .. }) || target == actor.task,
            "Release requires the delivery task"
        );
        if let Right::Notify {
            artifact,
            version,
            recipient,
        } = right
        {
            ensure!(
                target == actor.task,
                "Notification requires the decision task"
            );
            crate::provenance::notification::recipient(db, target, recipient, artifact, *version)?;
        }
        if matches!(right, Right::ReceiveNotice { .. }) {
            ensure!(
                target == actor.task,
                "Notification requires the decision task"
            );
        }
        if matches!(right, Right::ReadMaterial { .. }) {
            ensure!(
                target == actor.task,
                "Material reader requires the same task"
            );
        }
        actor.require(db, right.clone())?;
        if let Right::ProvideReview {
            snapshot: Some(snapshot),
            review_blocks,
            ..
        } = right
        {
            super::super::snapshot::check_review(db, &actor.task, snapshot, review_blocks)?;
        }
        if let Right::Read { artifact, version }
        | Right::ReceiveNotice { artifact, version }
        | Right::Decide { artifact, version } = right
        {
            ensure!(
                db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM pv_version WHERE artifact=? AND version=?)",
                    rusqlite::params![artifact.0, version.0],
                    |r| r.get::<_, bool>(0)
                )?,
                "Unknown version"
            );
        }
    }
    if rights.iter().any(|r| {
        matches!(
            r,
            Right::ReadInbox | Right::ReviewInbox | Right::SubmitReview { .. }
        )
    }) {
        ensure!(
            target == actor.task && rights.len() == 1,
            "Inbox delegation requires a single task-local right"
        );
    }
    Ok(())
}

enum Approval<T> {
    Pending(Value),
    Ready(T),
}

fn prepare_review(
    db: &Connection,
    target: &str,
    workspace: &Value,
    rights: &[Right],
    request_id: Option<&str>,
) -> Result<Approval<Option<String>>> {
    let mut review_approval = None;
    if let [Right::ProvideReview {
        preapprove: Some(terms),
        review_blocks,
        ..
    }] = rights
    {
        ensure!(
            !terms.argv.is_empty() && !terms.port.is_empty(),
            "Expected report command and port"
        );
        let mut flows: Vec<_> = review_blocks
            .values()
            .flatten()
            .map(|block| json!(["block_input", block, terms.spool]))
            .collect();
        flows.push(json!(["preview", terms.spool, "provenance"]));
        flows.push(json!(["submit_review", terms.source, workspace]));
        let scope = json!([workspace, "primary", rights]);
        let request = request_id;
        if let Some(pending) = permission::disclosure_gate(
            db,
            target,
            "approve_review",
            scope,
            json!(flows),
            request,
            &flows,
            Some(&json!("one review")),
        )? {
            return Ok(Approval::Pending(pending));
        }
        review_approval = Some(
            request
                .context("Review requires explicit approval")?
                .to_owned(),
        );
    }
    Ok(Approval::Ready(review_approval))
}

fn prepare_return(
    db: &Connection,
    actor: &Actor,
    target: &str,
    rights: &[Right],
    request_id: Option<&str>,
) -> Result<Approval<Option<Value>>> {
    let mut review_parent = None;
    if let [Right::SubmitReview { source }] = rights {
        if let Some(attempt) =
            crate::provenance::block_registration(db, target, source)?.and_then(|r| r.attempt)
        {
            if let Some(parent) = crate::store::find(db, "run", &attempt)?
                .and_then(|r| r.get("review_grant").cloned())
            {
                crate::workspace::follow_up::active_grant(db, target, &parent)?;
                review_parent = Some(parent);
            }
        }
        if let Some(pending) = crate::workspace::inbox::authorize(db, actor, source, request_id)? {
            return Ok(Approval::Pending(pending));
        }
    }
    Ok(Approval::Ready(review_parent))
}

fn prepare_mandate(
    db: &Connection,
    actor: &Actor,
    target: &str,
    rights: &[Right],
    request_id: Option<&str>,
    mandate: Option<&Value>,
) -> Result<Approval<Option<(crate::workspace::mandate::RuleRef, Value)>>> {
    let mut authority = None;
    if let Some(reference) = mandate {
        let [Right::RejectWithReport {
            artifact, report, ..
        }] = rights
        else {
            anyhow::bail!("Mandate requires exactly one report-bound rejection");
        };
        ensure!(target == actor.task, "Mandate requires primary task");
        let reference = serde_json::from_value(reference.clone())?;
        let rule = crate::workspace::mandate::current(db, target, &reference)?;
        ensure!(
            rule["terms"]["artifact"] == artifact.0,
            "Artifact outside mandate"
        );
        let standard: crate::provenance::BlockRef =
            serde_json::from_value(rule["terms"]["standard"].clone())?;
        actor.require(
            db,
            Right::Read {
                artifact: standard.artifact.clone(),
                version: standard.version,
            },
        )?;
        let cited: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM pv_edge WHERE artifact=? AND version=? AND block=?
             AND source=? AND source_version=? AND source_block=? AND relation='based_on')",
            rusqlite::params![
                report.artifact.0,
                report.version.0,
                report.block,
                standard.artifact.0,
                standard.version.0,
                standard.block
            ],
            |row| row.get(0),
        )?;
        ensure!(cited, "Report requires the mandated standard");
        if let Some(request) = permission::gate(
            db,
            target,
            "mandate_reject",
            json!([reference, target]),
            json!(rights),
            request_id,
            Some(json!(["mandate_reject", artifact, target])),
        )? {
            return Ok(Approval::Pending(request));
        }
        authority = Some((reference, rule));
    }
    Ok(Approval::Ready(authority))
}
