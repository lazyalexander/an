use super::*;

pub(super) fn read(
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
    let mut items = Vec::new();
    if action == "catalog" {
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
    } else {
        let authority = hash(canonical(&permission::stamp(db, task)?).as_bytes());
        let events = graph["events"].as_array().context("Missing events")?;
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
            if !view::event_visible(db, task, events, e, &authority)? {
                continue;
            }
            let mut row = json!({"kind":e["kind"],"actor":e["actor"],"cursor":e["cursor"]});
            for key in [
                "text",
                "purpose",
                "reply_to",
                "delivery_cursor",
                "plan_id",
                "plan_revision",
                "instruction_cursor",
                "instruction_cursor_explicit",
                "previous_plan_revision",
                "digest",
                "status",
                "stage",
                "review_id",
                "action",
                "feedback",
            ] {
                if let Some(v) = e["data"].get(key) {
                    row[key] = v.clone();
                }
            }
            if e["kind"] == "plan_proposed" {
                plan::restore_proposal_links(db, task, &mut row)?;
            }
            items.push(row);
            if items.len() > limit as usize {
                break;
            }
        }
    }
    let next = if items.len() > limit as usize {
        items.pop();
        items.last().unwrap()["cursor"].clone()
    } else {
        Value::Null
    };
    Ok(json!({"items":items,"next":next}))
}
