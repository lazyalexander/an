//! Confirmation-stage review: publish once, or return the work to the agent.
use super::*;

fn confirm_task() -> Fixture {
    let f = Fixture::graph_task();
    let mut admission = f.stored("admission", "demo");
    admission["manifest"]["panels"]["approve"] = json!({"kind":"surface","title":"Confirm page",
        "bindings":["doc"],"decision":{"type":"confirm"}});
    f.insert("admission", "demo", admission);
    f.graph("submit", json!({"base_revision":0,"idempotency_key":"confirm","nodes":[
        {"id":"confirm","kind":"surface","panel":"approve","spool":"test@demo","inputs":{"doc":{"input":"package"}},"outputs":["response"]},
        {"id":"deliver","kind":"delivery","after":["confirm"],"inputs":{"page":{"input":"package"}},"outputs":[]}
    ]})).unwrap();
    f.decide_graph("once");
    // From here on, publication must be approved individually.
    let mut task = f.stored("task", "task");
    task["plan_review_required"] = json!(true);
    f.insert("task", "task", task);
    f
}

fn waiting(f: &Fixture) -> Value {
    let state = f.graph("view", json!({})).unwrap();
    let activity = state["activity"]["confirm"].clone();
    assert_eq!(activity["status"], "waiting", "{state}");
    json!({"node":"confirm","request":activity["id"]})
}

fn review(f: &Fixture, action: &str, feedback: Option<&str>, key: &str) -> Result<Value, String> {
    let mut args = waiting_or_last(f);
    args["action"] = json!(action);
    args["idempotency_key"] = json!(key);
    if let Some(text) = feedback {
        args["feedback"] = json!(text);
    }
    f.graph("publication-review", args)
}

fn waiting_or_last(f: &Fixture) -> Value {
    let state = f.graph("view", json!({})).unwrap();
    json!({"node":"confirm","request":state["activity"]["confirm"]["id"]})
}

fn with_consumed_plan(f: &Fixture) {
    let mut graph = f.stored("graph", "task");
    graph["plan"] = json!({"plan_id":"p","plan_revision":1,"digest":"d","status":"consumed",
        "authority":fixture_authority("active")});
    f.insert("graph", "task", graph);
    f.insert(
        "plan_state",
        &json!(["task", 1]).to_string(),
        json!({"status":"consumed"}),
    );
}

#[test]
fn publish_releases_the_waiting_delivery_once_without_another_request() {
    let f = confirm_task();
    let target = waiting(&f);
    assert!(review(&f, "publish", None, "early")
        .unwrap_err()
        .contains("Open the confirmation"));
    f.graph("viewed", target).unwrap();
    let receipt = review(&f, "publish", None, "publish").unwrap();
    assert_eq!(receipt["status"], "published");
    // Replaying the same key returns the same receipt; a new key finds the panel closed.
    assert_eq!(review(&f, "publish", None, "publish").unwrap(), receipt);
    assert!(review(&f, "publish", None, "again").is_err());
    let state = f.graph("view", json!({})).unwrap();
    assert_eq!(state["activity"]["deliver"]["status"], "done", "{state}");
    assert!(f
        .graph("requests", json!({}))
        .unwrap()
        .as_array()
        .unwrap()
        .is_empty());
    let approval: String =
        f.db.query_row(
            "SELECT json_extract(body,'$.state') FROM objects WHERE kind='publication_approval'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(approval, "used");
}

#[test]
fn returning_from_confirmation_retires_the_delivery_and_wakes_the_agent() {
    for (action, feedback) in [
        ("changes_requested", Some("Shorten the FAQ.")),
        ("rejected", None),
    ] {
        let f = confirm_task();
        with_consumed_plan(&f);
        f.graph("viewed", waiting(&f)).unwrap();
        if action == "changes_requested" {
            assert!(review(&f, action, None, "empty")
                .unwrap_err()
                .contains("nonempty feedback"));
        }
        let receipt = review(&f, action, feedback, "return").unwrap();
        assert_eq!(receipt["status"], action);
        let state = f.graph("view", json!({})).unwrap();
        assert_eq!(state["activity"]["confirm"]["status"], "superseded");
        assert_eq!(state["activity"]["deliver"]["status"], "superseded");
        assert_eq!(state["plan"]["status"], action);
        assert!(f
            .graph("deliveries", json!({}))
            .unwrap()
            .to_string()
            .find("deliver")
            .is_none());
        let batch = f
            .graph("wake-batch", json!({"after":0,"limit":200}))
            .unwrap();
        let item = batch["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["event"]["kind"] == "review_feedback")
            .unwrap_or_else(|| panic!("{batch}"))
            .clone();
        assert_eq!(item["event"]["data"]["stage"], "confirm");
        assert_eq!(item["event"]["data"]["action"], action);
        assert_eq!(item["event"]["data"]["feedback"], feedback.unwrap_or(""));
        // The returned candidate can no longer be published.
        assert!(review(&f, "publish", None, "late").is_err());
    }
}

#[test]
fn returning_requires_plan_review() {
    let f = confirm_task();
    let mut task = f.stored("task", "task");
    task["plan_review_required"] = json!(false);
    f.insert("task", "task", task);
    f.graph("viewed", waiting(&f)).unwrap();
    assert!(review(&f, "rejected", None, "r")
        .unwrap_err()
        .contains("requires plan review"));
}
