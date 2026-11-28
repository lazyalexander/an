//! Workspace-owner mandates bind a report-backed rejection to a named controller.
use crate::{
    permission,
    provenance::BlockRef,
    store::{canonical, find, get, hash, put, uid},
};
use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Clone, clap::ValueEnum)]
pub(super) enum Action {
    Issue,
    Revise,
    Show,
    Revoke,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Terms {
    subject: String,
    artifact: String,
    standard: BlockRef,
    expires_at: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Request {
    owner_key: String,
    id: Option<String>,
    version: Option<u64>,
    terms: Option<Terms>,
}

pub(crate) fn now(db: &Connection) -> Result<i64> {
    Ok(db.query_row("SELECT unixepoch()", [], |r| r.get(0))?)
}

pub(super) fn manage(db: &Connection, ws: &str, action: Action, req: Request) -> Result<Value> {
    let owner = hash(req.owner_key.as_bytes());
    ensure!(
        find(db, "review_owner", ws)? == Some(json!(owner)),
        "Workspace owner required"
    );
    let id = match action {
        Action::Issue => {
            ensure!(
                req.id.is_none() && req.version.is_none(),
                "New mandate requires no ID or version"
            );
            uid()
        }
        _ => req.id.context("Expected mandate ID")?,
    };
    let head = find(db, "mandate_head", &id)?;
    if !matches!(action, Action::Issue) {
        let head = head.as_ref().context("Unknown mandate")?;
        ensure!(head["workspace"] == ws, "Mandate outside workspace");
        if matches!(action, Action::Show) {
            let version = req
                .version
                .or(head["version"].as_u64())
                .context("Expected version")?;
            return Ok(
                json!({"head":head,"rule":get(db,"mandate_version",&canonical(&json!([id,version])))?}),
            );
        }
        ensure!(
            head["active"] == true && head["version"].as_u64() == req.version,
            "Mandate changed or revoked"
        );
    }
    let mut version = req.version.unwrap_or(0);
    let active = !matches!(action, Action::Revoke);
    if active {
        let terms = req.terms.context("Expected mandate terms")?;
        let binding = get(db, "workspace_primary", ws)?;
        let binding = get(
            db,
            "binding",
            binding.as_str().context("Invalid primary binding")?,
        )?;
        let task = binding["task"]
            .as_str()
            .context("Expected bound primary task")?;
        ensure!(
            terms.subject == permission::controller_identity(db, task)?,
            "Expected current primary subject"
        );
        ensure!(terms.expires_at > now(db)?, "Mandate expired");
        let valid:bool=db.query_row("SELECT EXISTS(SELECT 1 FROM pv_artifact WHERE id=?1 AND kind='decision' AND owner=?2)
            AND EXISTS(SELECT 1 FROM pv_block JOIN pv_version USING(artifact,version)
            JOIN objects t ON t.kind='task' AND t.id=pv_version.task
            WHERE artifact=?3 AND version=?4 AND block=?5 AND json_extract(t.body,'$.workspace')=?6)",
            params![terms.artifact,task,terms.standard.artifact.0,terms.standard.version.0,terms.standard.block,ws],|r|r.get(0))?;
        ensure!(valid, "Expected owned decision and workspace standard");
        version += 1;
        let rule = json!({"id":id,"version":version,"workspace":ws,"owner":owner,"action":"reject_with_report","terms":terms});
        put(
            db,
            "mandate_version",
            &canonical(&json!([id, version])),
            &rule,
        )?;
    }
    let head = json!({"id":id,"version":version,"active":active,"workspace":ws});
    put(db, "mandate_head", &id, &head)?;
    Ok(head)
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RuleRef {
    id: String,
    version: u64,
}

pub(crate) fn current(db: &Connection, task: &str, reference: &RuleRef) -> Result<Value> {
    let head = get(db, "mandate_head", &reference.id)?;
    let workspace = get(db, "task", task)?["workspace"].clone();
    ensure!(
        head["workspace"] == workspace
            && head["active"] == true
            && head["version"] == reference.version,
        "Mandate changed or revoked"
    );
    let rule = get(
        db,
        "mandate_version",
        &canonical(&json!([reference.id, reference.version])),
    )?;
    ensure!(
        super::inbox::is_primary(db, task)?
            && rule["terms"]["subject"] == permission::controller_identity(db, task)?,
        "Mandate outside primary subject"
    );
    check_expiry(
        rule["terms"]["expires_at"]
            .as_i64()
            .context("Invalid expiry")?,
        now(db)?,
    )?;
    Ok(rule)
}

fn check_expiry(end: i64, at: i64) -> Result<()> {
    ensure!(at < end, "Mandate expired");
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn expiry_is_exclusive() {
        assert!(super::check_expiry(100, 99).is_ok());
        assert!(super::check_expiry(100, 100).is_err());
        assert!(super::check_expiry(100, 101).is_err());
    }
}
