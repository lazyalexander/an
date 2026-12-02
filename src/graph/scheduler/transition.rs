use super::*;
use rusqlite::{
    hooks::{AuthAction, AuthContext, Authorization},
    Transaction,
};

/// The caller holds the task lock. Stage the node on a private copy so a
/// rejected gate or failed checkpoint cannot leak tentative port links.
pub(super) fn transition<T>(
    db: &mut Connection,
    task: &str,
    graph: &mut Value,
    node: &Value,
    state: &mut Value,
    update: impl FnOnce(&Transaction, &mut Value) -> Result<T>,
) -> Result<T> {
    transition_event(db, task, graph, node, state, None, update)
}

pub(super) fn transition_event<T>(
    db: &mut Connection,
    task: &str,
    graph: &mut Value,
    node: &Value,
    state: &mut Value,
    event: Option<(&str, Value)>,
    update: impl FnOnce(&Transaction, &mut Value) -> Result<T>,
) -> Result<T> {
    let id = field(node, "id")?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut next = state.clone();
    let result = {
        let _guard = Borrowed::new(&tx);
        update(&tx, &mut next)?
    };
    let checkpoint = if graph["activity"][id] != next {
        let mut checkpoint = graph.clone();
        checkpoint["activity"][id] = next.clone();
        let status = field(&next, "status")?;
        let (kind, data) = event.unwrap_or_else(|| (status, next.clone()));
        evidence::activity_event(&mut checkpoint, "host", kind, id, data);
        put(&tx, "graph", task, &checkpoint)?;
        if next["status"] == "authorization_expired" {
            next = attempt::next(&next, &evidence::digest(&permission::stamp(&tx, task)?))?;
            checkpoint["activity"][id] = next.clone();
            evidence::activity_event(&mut checkpoint, "host", "queued", id, next.clone());
            put(&tx, "graph", task, &checkpoint)?;
        }
        Some(checkpoint)
    } else {
        None
    };
    tx.commit()?;
    if let Some(checkpoint) = checkpoint {
        *graph = checkpoint;
    }
    *state = next;
    Ok(result)
}

/// Transaction::commit consumes the owner. SQLite's authorizer also covers
/// raw SQL (including prepared statements) through Transaction's Deref.
struct Borrowed<'a>(&'a Connection);

impl<'a> Borrowed<'a> {
    fn new(tx: &'a Transaction) -> Self {
        tx.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
            AuthAction::Transaction { .. } => Authorization::Deny,
            _ => Authorization::Allow,
        }));
        Self(tx)
    }
}

impl Drop for Borrowed<'_> {
    fn drop(&mut self) {
        self.0
            .authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "isolated transition rollback fixture"
    )]
    fn borrowed_sql_cannot_end_transition_or_leak_prepared_writes() -> Result<()> {
        let mut db = Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE objects(kind,id,body,PRIMARY KEY(kind,id))")?;
        let node = json!({"id":"n"});
        let mut state = json!({"id":"a","status":"queued"});
        let mut graph = json!({"activity":{"n":state},"events":[]});
        let original = graph.clone();
        for sql in ["COMMIT", "END TRANSACTION", "ROLLBACK"] {
            let result = transition(&mut db, "t", &mut graph, &node, &mut state, |tx, next| {
                tx.prepare("INSERT INTO objects VALUES('request','r','{}')")?
                    .execute([])?;
                next["requests"]["model"] = json!("r");
                tx.execute(sql, [])?;
                Ok(())
            });
            assert!(
                matches!(result.unwrap_err().downcast_ref::<rusqlite::Error>(),
                Some(rusqlite::Error::SqliteFailure(err, _)) if err.code == rusqlite::ErrorCode::AuthorizationForStatementDenied)
            );
            assert!(find(&db, "request", "r")?.is_none());
            assert_eq!(graph, original);
            assert_eq!(state, graph["activity"]["n"]);
            assert!(db.is_autocommit());
        }
        Ok(())
    }
}
