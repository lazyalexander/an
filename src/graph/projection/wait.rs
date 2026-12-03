use super::*;
use crate::graph::attempt::AttemptStatus;
use serde::Serialize;

#[derive(Serialize)]
struct Wait {
    revision: u64,
    cursor: u64,
    latest_instruction_cursor: Option<u64>,
    #[serde(flatten)]
    reason: Reason,
}

#[derive(Serialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
enum Reason {
    InstructionReceived {
        instruction_cursor: u64,
        text: Option<String>,
    },
    Completed {
        deliveries: Vec<Delivery>,
    },
    PlanApproved(PlanWake),
    ReviewFeedback(PlanWake),
    PlanProposalRequired,
    AwaitingPlanReview {
        plan_id: Option<String>,
        plan_revision: Option<u64>,
    },
    Failed {
        node: String,
    },
    AwaitingPerson {
        node: String,
    },
    AwaitingPermission,
    Timeout,
}
#[derive(Serialize)]
struct PlanWake {
    stage: Option<String>,
    plan_id: Option<String>,
    plan_revision: Option<u64>,
    digest: Option<String>,
    review_id: Option<String>,
    action: Option<String>,
    feedback: Option<String>,
}
#[derive(Serialize)]
struct Delivery {
    id: String,
    files: Option<Vec<String>>,
    cursor: u64,
}

pub(in crate::graph) fn wait(
    db: &Connection,
    task: &str,
    graph: &Value,
    after: u64,
) -> Result<Value> {
    let events = graph["events"].as_array().context("Missing graph events")?;
    let authority = hash(canonical(&permission::stamp(db, task)?).as_bytes());
    let mut response = Wait {
        revision: read(&graph["revision"])?,
        cursor: events.len() as u64,
        latest_instruction_cursor: plan::latest_instruction(graph, &authority)?
            .and_then(|e| e["cursor"].as_u64()),
        reason: Reason::Timeout,
    };
    if after >= response.cursor {
        response.reason = settled(db, task, graph, events, &authority)?;
        return Ok(serde_json::to_value(response)?);
    }
    let snapshot = ProducerSnapshot::new(db, task, graph, events, &authority)?;
    for row in &events[after as usize..] {
        let cursor = read(&row["cursor"])?;
        if row["kind"] == "plan_approved"
            && find(
                db,
                "plan_state",
                &plan::revision_key(task, &row["data"]["plan_revision"]),
            )?
            .is_some_and(|state| state["status"] == "graph_changed")
        {
            continue;
        }
        if !matches!(
            row["kind"].as_str(),
            Some("instruction" | "review_feedback" | "plan_approved")
        ) && !delivery_visible(db, task, row, &authority)?
        {
            continue;
        }
        let Some(event) = event(&snapshot, row)? else {
            continue;
        };
        response.reason = match event.data.flatten() {
            Some(EventData::Instruction(i)) => Reason::InstructionReceived {
                instruction_cursor: cursor,
                text: i.text.flatten(),
            },
            Some(EventData::Activity(activity)) => {
                let id = activity
                    .fields
                    .delivery
                    .flatten()
                    .context("Missing delivery")?;
                Reason::Completed {
                    deliveries: vec![delivery(db, task, &id, cursor)?],
                }
            }
            Some(EventData::Review(r)) => {
                let wake = PlanWake {
                    stage: r.stage.flatten(),
                    plan_id: r.plan_id.flatten(),
                    plan_revision: r.plan_revision.flatten(),
                    digest: r.digest.flatten(),
                    review_id: r.review_id.flatten(),
                    action: r.action.flatten(),
                    feedback: r.feedback.flatten(),
                };
                if row["kind"] == "plan_approved" {
                    Reason::PlanApproved(wake)
                } else {
                    Reason::ReviewFeedback(wake)
                }
            }
            _ => continue,
        };
        response.cursor = cursor;
        return Ok(serde_json::to_value(response)?);
    }
    response.reason = settled(db, task, graph, events, &authority)?;
    Ok(serde_json::to_value(response)?)
}

fn settled(
    db: &Connection,
    task: &str,
    graph: &Value,
    events: &[Value],
    authority: &str,
) -> Result<Reason> {
    let activity = graph["activity"]
        .as_object()
        .context("Missing graph activity")?;
    let head = &graph["plan"];
    if head["status"] == "graph_changed" && plan::visible_revision(db, task, head, authority)? {
        return Ok(Reason::PlanProposalRequired);
    }
    if head["status"] == "pending" && plan::visible_revision(db, task, head, authority)? {
        return Ok(Reason::AwaitingPlanReview {
            plan_id: read(&head["plan_id"])?,
            plan_revision: read(&head["plan_revision"])?,
        });
    }
    if let Some((node, _)) = activity.iter().find(|(_, a)| {
        matches!(
            AttemptStatus::of(a),
            AttemptStatus::Failed | AttemptStatus::Unknown | AttemptStatus::Cancelled
        )
    }) {
        return Ok(Reason::Failed { node: node.clone() });
    }
    if !activity.is_empty()
        && activity
            .values()
            .all(|a| AttemptStatus::of(a).allows_task_close())
    {
        let mut deliveries = Vec::new();
        for row in events {
            if delivery_visible(db, task, row, authority)? {
                deliveries.push(delivery(
                    db,
                    task,
                    row["data"]["delivery"]
                        .as_str()
                        .context("Missing delivery")?,
                    read(&row["cursor"])?,
                )?);
            }
        }
        return Ok(Reason::Completed { deliveries });
    }
    if let Some((node, _)) = activity.iter().find(|(_, a)| {
        a["authority"] == authority
            && (AttemptStatus::of(a) == AttemptStatus::Waiting
                || matches!(
                    a["waiting_reason"]["reason"].as_str(),
                    Some("decision" | "publication_review")
                ))
    }) {
        return Ok(Reason::AwaitingPerson { node: node.clone() });
    }
    Ok(
        if !permission::pending(db, task)?.is_empty()
            || intent::show(db, task)?["status"] == "pending"
        {
            Reason::AwaitingPermission
        } else {
            Reason::Timeout
        },
    )
}

fn delivery(db: &Connection, task: &str, id: &str, cursor: u64) -> Result<Delivery> {
    let row = get(db, "graph_delivery", id)?;
    ensure!(row["task"] == task, "Delivery outside task");
    Ok(Delivery {
        id: id.to_owned(),
        files: read(&row["outputs"])?,
        cursor,
    })
}
