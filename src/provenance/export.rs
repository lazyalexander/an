//! Persist an intent before writing any destination bytes. A process exit at
//! any point before confirmation leaves an explicit unknown outcome.
use crate::{
    artifacts, permission,
    store::{canonical, connect, find, get, hash, put, uid},
};
use anyhow::{ensure, Context, Result};
use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};
use serde_json::{json, Value};
use std::{collections::BTreeSet, path::Path};

struct Delivery {
    task: String,
    revision: String,
    origins: BTreeSet<String>,
    details: Value,
    review_evidence: Vec<Value>,
}

impl Delivery {
    fn resolve(tx: &Transaction, id: &str, task: Option<&str>) -> Result<Self> {
        if let Some(group) = find(tx, "graph_delivery", id)? {
            let owner = group["task"].as_str().context("Invalid delivery")?;
            let task = task.unwrap_or(owner);
            ensure!(
                owner == task
                    || (group["workspace"].is_string()
                        && get(tx, "task", task)?["workspace"] == group["workspace"]),
                "Delivery outside workspace"
            );
            let origins: BTreeSet<_> = group["bindings"]
                .as_object()
                .context("Missing delivery bindings")?
                .values()
                .map(crate::graph::binding_origin)
                .collect();
            ensure!(!origins.is_empty(), "Missing delivery origins");
            let mut review_evidence = Vec::new();
            for binding in group["bindings"].as_object().unwrap().values() {
                if let Some(id) = binding["run"].as_str() {
                    let run = get(tx, "run", id)?;
                    review_evidence
                        .extend(crate::workspace::follow_up::disclosure(tx, &run, true)?);
                }
            }
            return Ok(Self {
                review_evidence,
                task: task.into(),
                revision: group["revision"]
                    .as_str()
                    .context("Missing revision")?
                    .into(),
                origins,
                details: json!({"bindings":group["bindings"]}),
            });
        }
        let r = get(tx, "run", id)?;
        let owner = r["task"].as_str().context("Invalid run")?;
        ensure!(
            r["status"] == "delivered" && task.is_none_or(|t| t == owner),
            "Expected published task delivery"
        );
        Ok(Self {
            review_evidence: crate::workspace::follow_up::disclosure(tx, &r, true)?
                .into_iter()
                .collect(),
            task: owner.into(),
            revision: r["output"].as_str().context("Missing revision")?.into(),
            origins: BTreeSet::from([r["spool"].as_str().context("Missing spool")?.into()]),
            details: json!({}),
        })
    }
}

pub fn run(
    id: &str,
    path: &Path,
    task: Option<&str>,
    request: Option<&str>,
    retry: bool,
) -> Result<Value> {
    let mut db = connect()?;
    let dest = std::env::current_dir()?.join(path);
    let dest = if dest.exists() {
        dest.canonicalize()?
    } else {
        dest.parent()
            .context("Invalid export path")?
            .canonicalize()?
            .join(dest.file_name().context("Missing export directory")?)
    };
    // Serialize even exports of the same delivery from different resumed tasks.
    let operation = hash(canonical(&json!([id, dest])).as_bytes());
    let lock = std::fs::File::options()
        .create(true)
        .append(true)
        .open(crate::store::root()?.join(format!("export-{operation}.lock")))?;
    lock.lock()?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let group = Delivery::resolve(&tx, id, task)?;
    permission::current(&tx, &group.task)?;
    let prior: Option<String> = tx
        .query_row(
            "SELECT result FROM pv_export WHERE operation=? ORDER BY seq DESC LIMIT 1",
            [&operation],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(prior) = prior {
        let result: Value = serde_json::from_str(&prior)?;
        // Check the caller's authority for this exact destination even when
        // returning an existing receipt in another turn.
        if !retry || result["status"] == "exported" {
            if let Some(key) = request {
                let r = get(&tx, "request", key)?;
                if r["task"] == group.task
                    && (group.review_evidence.is_empty() || result["disclosure_request"] == key)
                    && r["export_attempt"] == result["attempt"]
                    && r["state"] == "used"
                    && r["revisions"] == permission::stamp(&tx, &group.task)?
                {
                    return Ok(result);
                }
            }
            if let Some(p) = group.authorize(&tx, id, &dest, request)? {
                tx.commit()?;
                return Ok(p);
            }
            tx.commit()?;
            return Ok(result);
        }
    }
    if let Some(p) = group.authorize(&tx, id, &dest, request)? {
        tx.commit()?;
        return Ok(p);
    }
    ensure!(!dest.try_exists()?, "Export destination already exists");
    let files = get(&tx, "revision", &group.revision)?;
    let attempt = uid();
    let mut result = json!({"attempt":attempt,"status":"unknown","revision":group.revision,"delivery":id,"destination":dest});
    if !group.review_evidence.is_empty() {
        result["disclosure_request"] = json!(request.context("Missing review export approval")?);
    }
    tx.execute(
        "INSERT INTO pv_export(operation,attempt,result) VALUES(?,?,?)",
        params![operation, attempt, result.to_string()],
    )?;
    if let Some(key) = request {
        let mut used = get(&tx, "request", key)?;
        used["export_attempt"] = json!(attempt);
        put(&tx, "request", key, &used)?;
    }
    export_event(&tx, &group, &result)?;
    tx.commit()?;
    artifacts::stage(&dest, &files, false)
        .context("Export outcome unknown; inspect destination before explicit retry")?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    result["status"] = json!("exported");
    tx.execute(
        "UPDATE pv_export SET result=? WHERE attempt=?",
        params![result.to_string(), attempt],
    )?;
    export_event(&tx, &group, &result)?;
    tx.commit()?;
    Ok(result)
}

impl Delivery {
    fn authorize(
        &self,
        tx: &Transaction,
        id: &str,
        dest: &Path,
        request: Option<&str>,
    ) -> Result<Option<Value>> {
        let flows = self
            .origins
            .iter()
            .map(|origin| json!(["export", origin, dest]))
            .collect::<Vec<_>>();
        let disclosure = (!self.review_evidence.is_empty()).then(|| json!(self.review_evidence));
        permission::disclosure_gate(
            tx,
            &self.task,
            "export",
            json!([id, self.revision, dest]),
            self.details.clone(),
            request,
            &flows,
            disclosure.as_ref(),
        )
    }
}

fn export_event(tx: &Transaction, group: &Delivery, result: &Value) -> Result<()> {
    tx.execute(
        "INSERT INTO pv_flow(task,revision,phase,attempt,target,delivery,time_ms)
        VALUES(?,?,?,?,?,?,unixepoch('subsec')*1000)",
        params![
            group.task,
            group.revision,
            result["status"].as_str(),
            result["attempt"].as_str(),
            result["destination"].as_str(),
            result["delivery"].as_str()
        ],
    )?;
    Ok(())
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, reason = "isolated test databases")]
mod tests {
    use super::*;

    #[test]
    fn both_delivery_forms_require_the_producing_reviews_evidence() -> Result<()> {
        let mut db = rusqlite::Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE objects(kind,id,body,PRIMARY KEY(kind,id))")?;
        let tx = db.transaction()?;
        put(&tx, "task", "t", &json!({}))?;
        put(&tx, "turn", "t", &json!("turn"))?;
        let scope = permission::delegation_scope(&tx, "t")?;
        let blocks = json!({"text":["public","private"]});
        let grant = json!({"rights":[{"right":"provide_review","review_blocks":blocks,"return_blocks":{"text":["public"]}}],
            "task":"t","target":"t","epoch":"turn","active":true,"target_scope":scope,"source_scope":scope});
        put(&tx, "provenance_grant", "g", &grant)?;
        let ordinary = json!({"task":"t","spool":"text","status":"delivered","output":"frozen"});
        put(&tx, "run", "ordinary", &ordinary)?;
        let mut controlled = ordinary.clone();
        controlled["id"] = json!("review");
        controlled["review_grant"] = json!("g");
        controlled["review_provision"] = json!({"status":"provided","grant":"g","attempt":"review","inputs":{"text":{"revision":"r","blocks":blocks["text"]}}});
        put(&tx, "run", "review", &controlled)?;
        put(
            &tx,
            "graph_delivery",
            "mixed",
            &json!({"task":"t","revision":"combined","bindings":{
            "first":{"run":"ordinary","spool":"text"},"renamed":{"run":"review","spool":"text"}}}),
        )?;
        assert!(Delivery::resolve(&tx, "ordinary", None)?
            .review_evidence
            .is_empty());
        let direct = Delivery::resolve(&tx, "review", None)?.review_evidence;
        assert_eq!(direct.len(), 1);
        let mut copy = ordinary.clone();
        copy["bound_inputs"] = json!({"a":{"run":"review"}});
        put(&tx, "run", "copy", &copy)?;
        let mut merged = ordinary.clone();
        merged["bound_inputs"] = json!({"a":{"run":"copy"},"b":{"run":"review"}});
        put(&tx, "run", "merged", &merged)?;
        assert_eq!(
            Delivery::resolve(&tx, "merged", None)?.review_evidence,
            direct
        );

        assert_eq!(
            direct,
            Delivery::resolve(&tx, "mixed", None)?.review_evidence
        );
        assert!(crate::workspace::follow_up::disclosure(&tx, &controlled, false)?.is_some());
        let mut legacy = grant.clone();
        legacy["rights"][0]
            .as_object_mut()
            .unwrap()
            .remove("return_blocks");
        put(&tx, "provenance_grant", "g", &legacy)?;
        assert!(crate::workspace::follow_up::disclosure(&tx, &controlled, false)?.is_none());
        controlled["review_provision"]["status"] = json!("unknown");
        put(&tx, "run", "review", &controlled)?;
        for id in ["mixed", "review", "merged"] {
            assert!(Delivery::resolve(&tx, id, None).is_err());
        }
        Ok(())
    }
}
