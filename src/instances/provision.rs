//! Durable provision intent and confirmation share the worker's input transactions.
use super::save;
use crate::{
    store::{put, unix_seconds},
    workspace::follow_up,
};
use anyhow::{ensure, Result};
use rusqlite::Connection;
use serde_json::{json, Value};

pub(super) fn prepare(db: &Connection, run: &Value, grant: &Value) -> Result<Value> {
    follow_up::check_provision(grant, &run["bound_inputs"])?;
    let mut pending = run.clone();
    let receipt = &mut pending["review_provision"];
    *receipt = json!({"status":"unknown","grant":run["review_grant"],
        "attempt":run["id"],"inputs":run["bound_inputs"]});
    if let Some(snapshot) = grant["rights"][0].get("snapshot") {
        receipt["snapshot"] = snapshot.clone();
    }
    if let Some(requests) = run.get("retry_approvals") {
        receipt["retry_approvals"] = requests.clone();
    } else if let Some(id) = grant["review_approval"].as_str() {
        ensure!(
            follow_up::approval_available(db, id, super::string(run, "id")?)?,
            "Review approval belongs to another invocation"
        );
        put(db, "review_invocation", id, &run["id"])?;
        receipt["approval"] = json!(id);
    }
    save(db, "run", &pending)?;
    Ok(pending)
}

/// Called only after staging succeeds. The caller commits this with the handoff
/// event; on failure it keeps the previously committed unknown record.
pub(super) fn confirm(db: &Connection, run: &Value) -> Result<Value> {
    ensure!(
        run["review_provision"]["status"] == "unknown",
        "Missing provision intent"
    );
    let mut provided = run.clone();
    provided["review_provision"]["status"] = json!("provided");
    provided["review_provision"]["provided_at"] = json!(unix_seconds()?);
    save(db, "run", &provided)?;
    Ok(provided)
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, reason = "isolated test databases")]
mod tests {
    use super::*;
    use crate::store::{get, uid};
    use rusqlite::Connection;

    #[test]
    fn failed_confirmation_keeps_durable_unknown_after_reopen() -> Result<()> {
        let path = std::env::temp_dir().join(uid());
        let result = (|| -> Result<()> {
            let mut db = Connection::open(&path)?;
            db.execute_batch("CREATE TABLE objects(kind,id,body,PRIMARY KEY(kind,id))")?;
            let block = json!({"artifact":"a","version":1,"block":"p7"});
            let run = json!({"id":"r","review_grant":"g", "bound_inputs":{
                "doc":{"revision":"frozen","blocks":[block]}}});
            let grant = json!({"review_approval":"approval","rights":[{
                "snapshot":"s","review_blocks":{"doc":[block]}}]});
            let tx = db.transaction()?;
            let pending = prepare(&tx, &run, &grant)?;
            tx.commit()?;
            db.execute_batch("CREATE TRIGGER fail_confirmation BEFORE INSERT ON objects
                WHEN NEW.kind='run' AND json_extract(NEW.body,'$.review_provision.status')='provided'
                BEGIN SELECT RAISE(ABORT,'injected confirmation failure'); END")?;
            let tx = db.transaction()?;
            put(&tx, "handoff-event", "r", &json!("prepared"))?;
            assert!(confirm(&tx, &pending).is_err());
            tx.rollback()?;
            drop(db);
            let mut reopened = Connection::open(&path)?;
            assert_eq!(get(&reopened, "run", "r")?, pending);
            assert!(pending["review_provision"]["provided_at"].is_null());
            assert!(crate::store::find(&reopened, "handoff-event", "r")?.is_none());
            assert_eq!(get(&reopened, "review_invocation", "approval")?, "r");
            assert!(!follow_up::approval_available(
                &reopened,
                "approval",
                "replacement"
            )?);
            reopened.execute_batch("DROP TRIGGER fail_confirmation")?;
            let tx = reopened.transaction()?;
            let confirmed = confirm(&tx, &pending)?;
            tx.commit()?;
            drop(reopened);
            let reopened = Connection::open(&path)?;
            assert_eq!(get(&reopened, "run", "r")?, confirmed);
            assert_eq!(confirmed["review_provision"]["snapshot"], "s");
            Ok(())
        })();
        std::fs::remove_file(path)?;
        result
    }
}
