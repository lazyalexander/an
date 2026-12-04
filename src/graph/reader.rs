//! Advance under the task lock, then project the result from one SQLite read transaction.
use super::*;

#[derive(Clone, Copy)]
pub(super) enum Read {
    State { after: u64 },
    Wait { after: u64 },
    Summary,
    WakeBatch { after: u64, limit: usize },
}

impl Read {
    pub(super) fn wake_batch(args: &Value) -> Result<Self> {
        let after = args
            .get("after")
            .map_or(Some(0), Value::as_u64)
            .context("Expected unsigned after cursor")?;
        let limit = args
            .get("limit")
            .map_or(Some(200), Value::as_u64)
            .filter(|n| (1..=200).contains(n))
            .context("Expected limit between 1 and 200")?;
        Ok(Self::WakeBatch {
            after,
            limit: limit as usize,
        })
    }

    fn authorized(self, db: &Connection, task: &str) -> Result<bool> {
        match self {
            Self::Summary => Ok(permission::current(db, task).is_ok()),
            Self::WakeBatch { .. } => permission::controller(db, task).map(|()| true),
            _ => permission::current(db, task).map(|_| true),
        }
    }
}

/// Controller supervision is safe to interrupt, even during another reader's advance.
pub(super) fn monitor(task: &str) -> Result<Value> {
    let mut db = connect_read_only()?;
    let tx = db.transaction()?;
    let version: i64 = tx.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if !SUPPORTED_REGISTRY_VERSIONS.contains(&version) {
        return Ok(json!({"verifiable":false,"reason":"unsupported_registry"}));
    }
    tx.busy_timeout(crate::config::load()?.seconds("sqlite_busy_s"))?;
    if !permission::controller_active(&tx, task)? {
        return Ok(json!({"verifiable":false,"reason":"credential_revoked"}));
    }
    let graph = find(&tx, "graph", task)?.unwrap_or_else(empty);
    let monitor = projection::Monitor::from_graph(&tx, task, &graph)?;
    Ok(serde_json::to_value(monitor)?)
}

pub(super) fn read(task: &str, action: Read) -> Result<Value> {
    let mut db = connect()?;
    let lock = instances::lock(&db, task)?;
    if action.authorized(&db, task)? {
        let mut graph = find(&db, "graph", task)?.unwrap_or_else(empty);
        advance(&mut db, task, &mut graph, &lock)?;
        let pending = surfaces::pending_reconfirmation(&graph);
        if !pending.is_empty() {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            surfaces::reconfirm(&tx, task, &mut graph, pending)?;
            tx.commit()?;
        }
    } else {
        // A public summary can outlive both the turn and a model worker.
        model::reconcile_sends(&mut db, task)?;
    }

    let tx = db.transaction()?;
    action.authorized(&tx, task)?;
    let graph = find(&tx, "graph", task)?.unwrap_or_else(empty);
    match action {
        Read::Summary => projection::task(&tx, task, &get(&tx, "task", task)?, graph, true),
        Read::WakeBatch { after, limit } => projection::wake_batch(&tx, task, &graph, after, limit),
        Read::Wait { after } => projection::wait(&tx, task, &graph, after),
        Read::State { after } => projection::state(&tx, task, &graph, after),
    }
}
