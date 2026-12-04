//! Decide against the entire authority-visible history. A subscriber cursor
//! and page limit select from those decisions, never from the evidence for them.
use super::*;
use std::collections::HashSet;

#[derive(Clone, Copy, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Trigger {
    InstructionReceived,
    Completed,
    PlanApproved,
    ReviewFeedback,
    Responded,
    Resumed,
    IntentDecided,
}

impl Trigger {
    fn returned_by_wait(self) -> bool {
        matches!(
            self,
            Self::InstructionReceived | Self::Completed | Self::PlanApproved | Self::ReviewFeedback
        )
    }
}

#[derive(serde::Serialize)]
pub(super) struct Item {
    pub reason: Trigger,
    pub event: Event,
}

#[derive(Default)]
struct Decisions {
    acknowledged: HashSet<u64>,
    submitted: HashSet<u64>,
    reported: HashSet<u64>,
    through: u64,
    latest: Option<u64>,
}

impl Decisions {
    fn collect(snapshot: &ProducerSnapshot<'_>, after: u64, include_intents: bool) -> Result<Self> {
        let mut decisions = Self {
            latest: plan::latest_instruction(snapshot.graph, snapshot.authority)?
                .and_then(|e| e["cursor"].as_u64()),
            ..Self::default()
        };
        // Only an unread decision about the latest instruction can still need
        // an old submission identity. A private receipt then needs its own proof.
        let intent_target = decisions.latest.filter(|&latest| {
            include_intents
                && latest <= after
                && snapshot.events[after as usize..].iter().any(|row| {
                    row["actor"] == "user"
                        && row["kind"] == "intent_decided"
                        && row["data"]["instruction_cursor"].as_u64() == Some(latest)
                })
        });
        for row in snapshot.events {
            let data = &row["data"];
            match (row["actor"].as_str(), row["kind"].as_str()) {
                (Some("agent"), Some(kind @ ("submitted" | "plan_proposed"))) => {
                    let Some(ack) = crate::graph::InstructionAck::recorded(
                        snapshot.task,
                        snapshot.authority,
                        snapshot.events,
                        row,
                    ) else {
                        continue;
                    };
                    let cursor = ack.cursor();
                    let submitted = kind == "submitted";
                    if !submitted && cursor <= after {
                        continue;
                    }
                    // A consumed v1 review proves the Ack even when a private
                    // decision receipt prevents projecting the submitted event.
                    let visible = snapshot.event_visible(row)?;
                    let reviewed = submitted
                        && data.is_null()
                        && (cursor > after || (!visible && Some(cursor) == intent_target))
                        && visibility::reviewed_commit_owned(
                            snapshot.db,
                            snapshot.task,
                            row,
                            snapshot.authority,
                        )?;
                    if !reviewed && !visible {
                        continue;
                    }
                    if submitted {
                        decisions.submitted.insert(cursor);
                    }
                    if cursor > after {
                        decisions.acknowledged.insert(cursor);
                        if !submitted || row["plan_revision"].is_u64() || reviewed {
                            decisions.through = decisions.through.max(cursor);
                        }
                    }
                }
                (Some("agent"), Some("message")) if data["purpose"] == "result" => {
                    let Some(cursor) = data["delivery_cursor"].as_u64() else {
                        continue;
                    };
                    if cursor > after && snapshot.event_visible(row)? {
                        decisions.reported.insert(cursor);
                    }
                }
                _ => {}
            }
        }
        Ok(decisions)
    }

    fn trigger(&self, row: &Value, cursor: u64, head: &Value) -> Option<Trigger> {
        let data = &row["data"];
        let latest = self.latest.unwrap_or(0);
        match (row["actor"].as_str()?, row["kind"].as_str()?) {
            ("user", "instruction")
                if cursor > self.through && !self.acknowledged.contains(&cursor) =>
            {
                Some(Trigger::InstructionReceived)
            }
            ("host", "done")
                if data["delivery"].is_string() && !self.reported.contains(&cursor) =>
            {
                Some(Trigger::Completed)
            }
            ("user", kind @ ("review_feedback" | "plan_approved")) if cursor > latest => {
                let approved = kind == "plan_approved";
                let status = if approved {
                    "approved"
                } else {
                    data["action"].as_str()?
                };
                (head["status"] == status
                    && ["plan_id", "plan_revision", "digest"]
                        .iter()
                        .all(|&k| !data[k].is_null() && head[k] == data[k]))
                .then_some(if approved {
                    Trigger::PlanApproved
                } else {
                    Trigger::ReviewFeedback
                })
            }
            ("user", "intent_decided")
                if data["instruction_cursor"]
                    .as_u64()
                    .is_some_and(|c| c >= latest && !self.submitted.contains(&c)) =>
            {
                Some(Trigger::IntentDecided)
            }
            ("user", "responded") => Some(Trigger::Responded),
            ("user", "resumed") => Some(Trigger::Resumed),
            _ => None,
        }
    }
}

#[derive(serde::Serialize)]
pub(super) struct Batch {
    pub items: Vec<Item>,
    pub safe_cursor: u64,
    tip: u64,
    stop_cursor: u64,
    authority: String,
    plan_review_required: bool,
    #[serde(skip)]
    pub latest: Option<u64>,
}

pub(in crate::graph) fn stop_cursor(events: &[Value]) -> u64 {
    events
        .iter()
        .rev()
        .find(|e| e["actor"] == "user" && e["kind"] == "stopped")
        .and_then(|e| e["cursor"].as_u64())
        .unwrap_or(0)
}

#[derive(serde::Serialize)]
pub(in crate::graph) struct Monitor {
    verifiable: bool,
    authority: String,
    stop_cursor: u64,
    tip: usize,
}

impl Monitor {
    pub(in crate::graph) fn from_graph(db: &Connection, task: &str, graph: &Value) -> Result<Self> {
        let events = graph["events"].as_array().context("Missing graph events")?;
        Ok(Self {
            verifiable: true,
            authority: hash(canonical(&permission::stamp(db, task)?).as_bytes()),
            stop_cursor: stop_cursor(events),
            tip: events.len(),
        })
    }
}

#[derive(Clone, Copy)]
pub(super) enum Subscription {
    Wait,
    Runner { limit: usize },
}

pub(super) fn page(
    db: &Connection,
    task: &str,
    graph: &Value,
    authority: String,
    after: u64,
    subscription: Subscription,
) -> Result<Batch> {
    let events = graph["events"].as_array().context("Missing graph events")?;
    let wait = matches!(subscription, Subscription::Wait);
    let limit = match subscription {
        Subscription::Wait => 1,
        Subscription::Runner { limit } => limit,
    };
    let record = get(db, "task", task)?;
    let mut batch = Batch {
        items: Vec::new(),
        safe_cursor: events.len() as u64,
        tip: events.len() as u64,
        stop_cursor: stop_cursor(events),
        authority,
        plan_review_required: record["plan_review_required"] == true,
        latest: None,
    };
    if after >= batch.safe_cursor || record["closed"] == true {
        if wait {
            batch.latest = plan::latest_instruction(graph, &batch.authority)?
                .and_then(|e| e["cursor"].as_u64());
        }
        return Ok(batch);
    }
    let authority = &batch.authority;
    let snapshot = ProducerSnapshot::new(db, task, graph, events, authority)?;
    let decisions = Decisions::collect(&snapshot, after, !wait)?;
    let head = &graph["plan"];
    let head = if head.is_object() && plan::visible_revision(db, task, head, authority)? {
        head
    } else {
        &Value::Null
    };
    let mut reviews = HashSet::new();
    let hold = !wait && crate::graph::paused(graph);
    for row in events {
        let cursor = read(&row["cursor"])?;
        let Some(reason) = decisions.trigger(row, cursor, head) else {
            continue;
        };
        if wait && !reason.returned_by_wait() {
            continue;
        }
        let review_id = match reason {
            Trigger::PlanApproved | Trigger::ReviewFeedback => row["data"]["review_id"].as_str(),
            _ => None,
        };
        if cursor <= after && review_id.is_none() {
            continue;
        }
        if matches!(reason, Trigger::Completed) && !delivery_visible(db, task, row, authority)? {
            continue;
        }
        let Some(event) = event(&snapshot, row)? else {
            continue;
        };
        if let Some(id) = review_id {
            if !reviews.insert(id) {
                continue;
            }
        }
        if cursor <= after {
            continue;
        }
        if matches!(reason, Trigger::PlanApproved | Trigger::ReviewFeedback) {
            let state = find(
                db,
                "plan_state",
                &plan::revision_key(task, &head["plan_revision"]),
            )?;
            let status_matches = state.map(|s| s["status"] == head["status"]);
            ensure!(
                !matches!(reason, Trigger::PlanApproved) || status_matches == Some(true),
                "Inconsistent registry: approved plan has missing or mismatched plan_state"
            );
            if status_matches == Some(false) {
                continue;
            }
        }
        if hold || batch.items.len() == limit {
            batch.safe_cursor = cursor - 1;
            break;
        }
        batch.items.push(Item { reason, event });
        if wait {
            break;
        }
    }
    batch.latest = decisions.latest;
    Ok(batch)
}

pub(in crate::graph) fn wake_batch(
    db: &Connection,
    task: &str,
    graph: &Value,
    after: u64,
    limit: usize,
) -> Result<Value> {
    let authority = hash(canonical(&permission::stamp(db, task)?).as_bytes());
    let batch = page(
        db,
        task,
        graph,
        authority,
        after,
        Subscription::Runner { limit },
    )?;
    Ok(serde_json::to_value(batch)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::trace::{TraceEvent, TraceEventCodes};
    use serde_json::json;
    use std::cell::Cell;

    #[test]
    #[expect(clippy::disallowed_methods, reason = "isolated receipt lookup counter")]
    fn incremental_page_skips_consumed_legacy_review_receipts() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch("CREATE VIEW objects(kind,id,body) AS VALUES ('task','t','{}')")?;
        thread_local! { static RECEIPTS: Cell<usize> = const { Cell::new(0) }; }
        db.trace_v2(
            TraceEventCodes::SQLITE_TRACE_STMT,
            Some(|event| {
                if let TraceEvent::Stmt(_, sql) = event {
                    if sql.contains("'graph_submission'") {
                        RECEIPTS.set(RECEIPTS.get() + 1);
                    }
                }
            }),
        );
        for history in [100, 900] {
            let instruction = |cursor| {
                json!({"cursor":cursor,"actor":"user","kind":"instruction",
                                                "node":"t","data":{"authority":"owner","text":"work"}})
            };
            let mut events = vec![instruction(1)];
            for cursor in 2..=history + 1 {
                events.push(json!({"cursor":cursor,"actor":"agent","kind":"submitted","instruction_cursor":1}));
            }
            let after = history + 1;
            events.push(
                json!({"cursor":after + 1,"actor":"user","kind":"intent_decided",
                               "data":{"instruction_cursor":1}}),
            );
            // A decision for the already submitted instruction must still be suppressed.
            let mut graph = json!({"events":events});
            RECEIPTS.set(0);
            let page_after = |graph: &Value| {
                page(
                    &db,
                    "t",
                    graph,
                    "owner".into(),
                    after,
                    Subscription::Runner { limit: 10 },
                )
            };
            assert!(page_after(&graph)?.items.is_empty());
            graph["events"]
                .as_array_mut()
                .unwrap()
                .push(instruction(after + 2));
            let batch = page_after(&graph)?;
            assert_eq!(batch.items.len(), 1);
            assert!(matches!(
                batch.items[0].reason,
                Trigger::InstructionReceived
            ));
            assert_eq!(RECEIPTS.get(), 0, "{history} legacy submissions");
        }
        Ok(())
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "isolated proposal lookup counter"
    )]
    fn incremental_page_resolves_only_relevant_legacy_proposal_acks() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch("CREATE VIEW objects(kind,id,body) AS VALUES ('task','t','{}')")?;
        thread_local! { static PLANS: Cell<usize> = const { Cell::new(0) }; }
        db.trace_v2(
            TraceEventCodes::SQLITE_TRACE_STMT,
            Some(|event| {
                if let TraceEvent::Stmt(stmt, _) = event {
                    if stmt
                        .expanded_sql()
                        .is_some_and(|sql| sql.contains("'plan_revision'"))
                    {
                        PLANS.set(PLANS.get() + 1);
                    }
                }
            }),
        );
        let instruction = |cursor| json!({"cursor":cursor,"node":"t","actor":"user","kind":"instruction","data":{"authority":"owner"}});
        let mut events = vec![instruction(1)];
        for cursor in 2..=901 {
            events.push(json!({"cursor":cursor,"node":"t","kind":"plan_proposed","actor":"agent",
                "data":{"plan_revision":cursor,"instruction_cursor":1,"instruction_cursor_explicit":cursor % 2 == 0}}));
        }
        events.push(instruction(902));
        for explicit in [false, true] {
            let mut rows = events.clone();
            rows.push(json!({"cursor":903,"node":"t","actor":"agent","kind":"plan_proposed",
                "data":{"plan_revision":902,"instruction_cursor":902,"instruction_cursor_explicit":explicit}}));
            PLANS.set(0);
            let batch = page(
                &db,
                "t",
                &json!({"events":rows}),
                "owner".into(),
                901,
                Subscription::Runner { limit: 1 },
            )?;
            assert_eq!(batch.items.len(), 1);
            assert_eq!(PLANS.get(), usize::from(explicit));
        }
        Ok(())
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "isolated delivery lookup counter"
    )]
    fn incremental_wait_resolves_only_unread_delivery_reports() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(
            r#"CREATE VIEW objects(kind,id,body) AS VALUES ('task','t','{}'),
                   ('graph_delivery','first','{"task":"t","authority":"owner"}'),
                   ('graph_delivery','second','{"task":"t","authority":"owner"}');"#,
        )?;
        let graph = json!({"events":[
            {"cursor":1,"actor":"host","kind":"done","data":{"authority":"owner","delivery":"first"}},
            {"cursor":2,"actor":"host","kind":"done","data":{"authority":"owner","delivery":"second"}},
            {"cursor":3,"actor":"agent","kind":"message","data":{"authority":"owner","purpose":"result","delivery_cursor":1}},
            {"cursor":4,"actor":"agent","kind":"message","data":{"authority":"owner","purpose":"result","delivery_cursor":2}}
        ]});
        thread_local! { static LOOKUPS: Cell<usize> = const { Cell::new(0) }; }
        db.trace_v2(
            TraceEventCodes::SQLITE_TRACE_STMT,
            Some(|event| {
                if let TraceEvent::Stmt(stmt, _) = event {
                    if stmt
                        .expanded_sql()
                        .is_some_and(|sql| sql.contains("'graph_delivery'"))
                    {
                        LOOKUPS.set(LOOKUPS.get() + 1);
                    }
                }
            }),
        );
        for (after, expected) in [(0, 2), (1, 1), (2, 0)] {
            LOOKUPS.set(0);
            let batch = page(&db, "t", &graph, "owner".into(), after, Subscription::Wait)?;
            assert!(batch.items.is_empty());
            assert_eq!(LOOKUPS.get(), expected, "after {after}");
        }
        Ok(())
    }
}
