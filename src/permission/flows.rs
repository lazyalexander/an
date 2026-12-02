//! Evaluate one protected operation inside the caller's transaction.
use super::{context, decision_key};
use crate::store::{canonical, find, get, hash, put, uid};
use anyhow::{anyhow, ensure, Result};
use rusqlite::Connection;
use serde_json::{json, Value};
enum Authority<'a> {
    Standard,
    Route(&'a Value),
    Confirm(&'a Value),
    Review(&'a str),
}

pub fn gate(
    db: &Connection,
    task: &str,
    op: &str,
    scope: Value,
    details: Value,
    request: Option<&str>,
    flow: Option<Value>,
) -> Result<Option<Value>> {
    gate_flows(db, task, op, scope, details, request, flow.as_slice())
}
pub fn gate_flows(
    db: &Connection,
    task: &str,
    op: &str,
    scope: Value,
    details: Value,
    request: Option<&str>,
    required: &[Value],
) -> Result<Option<Value>> {
    gate_inner(
        db,
        task,
        op,
        scope,
        details,
        request,
        required,
        Authority::Standard,
    )
}

/// An exceptional disclosure requires confirmation scoped to the frozen evidence.
#[allow(clippy::too_many_arguments)]
pub fn disclosure_gate(
    db: &Connection,
    task: &str,
    op: &str,
    scope: Value,
    details: Value,
    request: Option<&str>,
    required: &[Value],
    approval: Option<&Value>,
) -> Result<Option<Value>> {
    gate_inner(
        db,
        task,
        op,
        scope,
        details,
        request,
        required,
        approval.map_or(Authority::Standard, Authority::Confirm),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn graph_gate(
    db: &rusqlite::Transaction,
    task: &str,
    op: &str,
    scope: Value,
    details: Value,
    request: Option<&str>,
    flow: Value,
    route: Value,
) -> Result<Option<Value>> {
    gate_inner(
        db,
        task,
        op,
        scope,
        details,
        request,
        std::slice::from_ref(&flow),
        Authority::Route(&route),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn review_gate(
    db: &Connection,
    task: &str,
    op: &str,
    scope: Value,
    details: Value,
    request: Option<&str>,
    required: &[Value],
    prior: Option<&str>,
) -> Result<Option<Value>> {
    gate_inner(
        db,
        task,
        op,
        scope,
        details,
        request,
        required,
        prior.map_or(Authority::Standard, Authority::Review),
    )
}

#[allow(clippy::too_many_arguments)]
fn gate_inner(
    db: &Connection,
    task: &str,
    op: &str,
    scope: Value,
    details: Value,
    request: Option<&str>,
    required: &[Value],
    authority: Authority,
) -> Result<Option<Value>> {
    let (route, approval, prior) = match authority {
        Authority::Standard => (None, None, None),
        Authority::Route(route) => (Some(route), None, None),
        Authority::Confirm(scope) => (None, Some(scope), None),
        Authority::Review(request) => (None, None, Some(request)),
    };
    let (turn, flows, host) = context(db, task)?;
    let revisions = json!([turn, flows["revision"], host["revision"]]);
    if let Some(rules) = flows["flows"].as_array() {
        ensure!(
            required.iter().all(|flow| rules.contains(flow)),
            "Denied by workspace flow policy"
        );
    }
    let effect = canonical(&json!([op, scope, details]));
    let mut decision = host["default"].as_str().unwrap_or("unavailable");
    let mut explicit_ask = false;
    for e in host["effects"]
        .as_array()
        .ok_or_else(|| anyhow!("Invalid host policy"))?
    {
        if decision_key(e)? == effect {
            decision = e["decision"].as_str().unwrap_or("unavailable");
            explicit_ask = decision == "ask";
            break;
        }
    }
    ensure!(
        matches!(decision, "allow" | "ask"),
        "Host policy: {decision}"
    );
    let identity = match approval {
        Some(evidence) => json!([revisions, task, op, scope, evidence]),
        None => json!([revisions, task, op, scope]),
    };
    let key = hash(canonical(&identity).as_bytes());
    let intent = match route {
        Some(actual) => crate::intent::authorize(db, task, &revisions, actual)?,
        None if !matches!(op, "log" | "preview" | "export") => {
            crate::intent::authorize(db, task, &revisions, &Value::Null)?
        }
        None => crate::intent::Match::Standard,
    };
    // A changed stamp may invalidate the intent card before a delivery becomes ready.
    // Keep publication individual in a reviewed task even under a default-allow policy.
    let intent = if op == "publish"
        && get(db, "task", task)?["plan_review_required"] == true
        && intent != crate::intent::Match::Pending
    {
        crate::intent::Match::Ask
    } else {
        intent
    };
    let waiting = intent == crate::intent::Match::Pending;
    let individual = approval.is_some()
        || (prior.is_some() && explicit_ask)
        || intent == crate::intent::Match::Ask;
    let approved = approval.is_none() && matches!(intent, crate::intent::Match::Allow(_));
    if let Some(id) = request {
        let mut r = get(db, "request", id)?;
        ensure!(
            r["scope_key"] == key && canonical(&r["details"]) == canonical(&details),
            "Request changed"
        );
        if (r["state"] == "pending" && !approved)
            || (waiting && matches!(r["state"].as_str(), Some("once" | "turn")))
        {
            return Ok(Some(
                json!({"status":"permission_required","request_id":id}),
            ));
        }
        ensure!(
            matches!(r["state"].as_str(), Some("once" | "turn"))
                || (matches!(r["state"].as_str(), Some("pending" | "intent_approved")) && approved),
            "Request denied or already used"
        );
        r["state"] = json!("used");
        put(db, "request", id, &r)?;
        if !approved {
            return Ok(None);
        }
    }
    if let (None, crate::intent::Match::Allow(id)) = (approval, intent) {
        put(
            db,
            "effect",
            &uid(),
            &json!({"task":task,"operation":op,"scope":scope,"details":details,"revisions":revisions,"authority":"intent","intent":id,"route":route}),
        )?;
        return Ok(None);
    }
    if let Some(id) = prior.filter(|_| !waiting && !individual && !explicit_ask) {
        put(
            db,
            "effect",
            &uid(),
            &json!({"task":task,"operation":op,"scope":scope,"details":details,"revisions":revisions,"authority":"review","approval":id}),
        )?;
        return Ok(None);
    }
    if !waiting && !individual && decision == "allow" {
        put(
            db,
            "effect",
            &uid(),
            &json!({"task":task,"operation":op,"scope":scope,"details":details,"revisions":revisions,"authority":"host"}),
        )?;
        return Ok(None);
    }
    if !waiting && !individual && find(db, "grant", &key)?.is_some() {
        return Ok(None);
    }
    let id = uid();
    put(
        db,
        "request",
        &id,
        &json!({"id":id,"task":task,"turn":turn,"operation":op,"revisions":revisions,"scope":scope,"scope_key":key,"details":details,"state":"pending","route":route,"disclosure":approval}),
    )?;
    Ok(Some(
        json!({"status":"permission_required","request_id":id}),
    ))
}
