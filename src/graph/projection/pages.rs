use super::*;
use serde_json::json;

pub(in crate::graph) fn page(
    db: &Connection,
    task: &str,
    graph: &Value,
    action: &str,
    args: &Value,
) -> Result<Value> {
    permission::controller(db, task)?;
    let number = |key: &str, default| {
        args.get(key)
            .map(|v| {
                v.as_u64()
                    .with_context(|| format!("Expected unsigned {key}"))
            })
            .unwrap_or(Ok(default))
    };
    let after = number("after", 0)?;
    let limit = number("limit", 50)?;
    ensure!(
        (1..=200).contains(&limit),
        "Expected limit between 1 and 200"
    );
    if action == "catalog" {
        let mut items = Vec::new();
        let catalog = crate::runtime::catalog(db, task)?;
        let inputs = catalog["inputs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|name| json!({"kind":"input","name":name}));
        let spools = catalog["spools"].as_object().unwrap().iter().map(|(image,m)|json!({"kind":"spool","image":image,"name":m["name"],"summary":m["summary"]}));
        for (i, mut item) in inputs
            .chain(spools)
            .enumerate()
            .skip(after.try_into().unwrap_or(usize::MAX))
            .take(limit as usize + 1)
        {
            item["cursor"] = json!(i + 1);
            items.push(item);
        }
        return page_result(items, limit, |row| row["cursor"].as_u64());
    }
    let mut items = Vec::new();
    let authority = hash(canonical(&permission::stamp(db, task)?).as_bytes());
    let events = graph["events"].as_array().context("Missing events")?;
    let snapshot = ProducerSnapshot::new(db, task, graph, events, &authority)?;
    for e in events {
        if e["cursor"].as_u64().unwrap() <= after {
            continue;
        }
        match e["kind"].as_str() {
            Some("plan_proposed" | "review_feedback" | "plan_approved") => (),
            Some("instruction") if action == "conversation" => (),
            Some("message") if action == "conversation" && e["actor"] == "agent" => (),
            _ => continue,
        }
        let Some(e) = historical_event(&snapshot, e)? else {
            continue;
        };
        items.push(ConversationItem {
            kind: e.header.kind.flatten().context("Missing event kind")?,
            actor: e.header.actor.flatten().context("Missing event actor")?,
            cursor: e.header.cursor.flatten().context("Missing event cursor")?,
            fields: read(&serde_json::to_value(e.data)?)?,
        });
        if items.len() > limit as usize {
            break;
        }
    }
    page_result(items, limit, |row| Some(row.cursor))
}

fn page_result<T: serde::Serialize>(
    mut items: Vec<T>,
    limit: u64,
    cursor: impl Fn(&T) -> Option<u64>,
) -> Result<Value> {
    let next = if items.len() > limit as usize {
        items.pop();
        items.last().and_then(cursor)
    } else {
        None
    };
    Ok(serde_json::to_value(Page { items, next })?)
}
