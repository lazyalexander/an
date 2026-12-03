//! Wire records are independent of the JSON checkpoints. Old registries can
//! omit fields or explicitly store null. Preserve that distinction on output.
use serde::{de::DeserializeOwned, Deserialize, Deserializer, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

pub(super) type Map<T> = BTreeMap<String, T>;

fn present<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
    d: D,
) -> Result<Option<Option<T>>, D::Error> {
    Option::deserialize(d).map(Some)
}

pub(super) fn read<T: DeserializeOwned>(value: &Value) -> anyhow::Result<T> {
    T::deserialize(value).map_err(|_| anyhow::anyhow!("Invalid stored graph response field"))
}

macro_rules! record {
    ($name:ident { $($(#[$attr:meta])* $key:ident : $ty:ty),* $(,)? }) => {
        #[derive(Default, Serialize, Deserialize)]
        pub(super) struct $name {
            $($(#[$attr])* #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")]
            pub $key: Option<Option<$ty>>,)*
        }
    };
}

record!(Position {
    seen_cursor: u64,
    received_cursor: u64,
    events_advanced: bool,
});
record!(Reference {
    node: String,
    port: String,
    input: String,
    revision: String,
    attempt: String,
});
record!(Edge {
    node: String,
    port: String,
    input: String,
});
record!(SaveTarget {
    node: String,
    port: String
});
record!(ConfirmationTarget { node: String });
record!(Version {
    artifact: String,
    version: u64,
    block: String,
});
record!(Binding {
    source: String,
    revision: String,
    tool: String,
    call: String,
    blocks: Vec<Version>,
    spool: String,
    run: String,
    attempt: String,
});
record!(Waiting {
    reason: String,
    limit: u64,
    tool: String,
});
record!(Usage {
    input_tokens: u64,
    output_tokens: u64,
});
record!(ModelCall {
    node: String,
    state: String,
    task: String,
    attempt: String,
    alias: String,
    model: Legacy<ModelDescriptor>,
    kind: String,
    output_name: String,
    input: String,
    input_origin: String,
    output: String,
    authority: String,
    bindings: Map<Binding>,
    reserved_at: u64,
    usage: Usage,
    port: u64,
    timeout: u64,
    input_limit: u64,
    output_limit: u64,
    error: String,
    sent_at: u64,
    settled_at: u64,
    actual_model: String,
    observed_digest: String,
});
record!(RunEvidence {
    authority: String,
    run: String,
    spool: String,
    argv: Vec<String>,
    work: String,
    code: String,
    code_omissions: Vec<String>,
    input: String,
    outputs: Vec<String>,
    exit_code: i64,
    started_at: serde_json::Number,
    exited_at: serde_json::Number,
    log: String,
    audit: String,
});
#[derive(Serialize)]
#[serde(untagged)]
pub(super) enum Evidence {
    Run(Box<RunEvidence>),
    Model(Box<ModelCall>),
}

#[derive(Deserialize, Serialize)]
#[serde(untagged)]
pub(super) enum Legacy<T> {
    Name(String),
    Record(T),
}

record!(Action {
    operation: String,
    document: Legacy<Version>,
    label: String,
    workspace: String,
    node: String,
    attempt: String,
    id: String,
    confirmed: bool,
    actor: String,
    request: String,
});
record!(Decision {
    r#type: String,
    field: String,
    value_type: String,
    options: Vec<Scalar>,
    default: Scalar,
    extra: Map<String>,
});
record!(Panel {
    kind: String,
    title: String,
    bindings: Vec<String>,
    optional: Vec<String>,
    html: String,
    decision: Decision,
});
record!(Package {
    declaration: Panel,
    code_revision: String,
    manifest_digest: String,
});
#[derive(Deserialize, Serialize)]
#[serde(untagged)]
pub(super) enum Scalar {
    Text(String),
    Number(serde_json::Number),
    Bool(bool),
}
record!(Schema {
    r#type: String,
    properties: Map<Schema>,
    required: Vec<String>,
    items: Box<Schema>,
    #[serde(rename = "additionalProperties")]
    additional_properties: bool,
    description: String,
    title: String,
    // Enum entries are literal response documents, including arrays and objects.
    r#enum: Vec<Value>,
    minimum: serde_json::Number,
    maximum: serde_json::Number,
});

/// Keep required endpoint fields strict when reading an old checkpoint. Its
/// optional revision and attempt decorations are independently decoded strings.
pub(super) fn stored_edges(
    row: &Value,
    visible: impl Fn(&Value, &Value, bool) -> anyhow::Result<bool>,
) -> anyhow::Result<Value> {
    enum Target {
        Input,
        Save,
        Confirmation,
    }
    let decode = |reference: &Value, target: Target| -> anyhow::Result<Value> {
        let field = |key| super::super::field(reference, key);
        let mut edge = match target {
            Target::Input
                if reference["input"].is_string()
                    && !(reference["node"].is_string() && reference["port"].is_string()) =>
            {
                serde_json::json!({"input":field("input")?})
            }
            Target::Confirmation => serde_json::json!({"node":field("node")?}),
            _ => serde_json::json!({"node":field("node")?,"port":field("port")?}),
        };
        let decoration: serde_json::Map<_, _> = ["attempt", "revision"]
            .into_iter()
            .filter_map(|key| Some((key.to_owned(), Value::from(reference[key].as_str()?))))
            .collect();
        if !decoration.is_empty() {
            let decoration = Value::Object(decoration);
            if visible(
                reference,
                &decoration,
                matches!(target, Target::Confirmation),
            )? {
                for (key, value) in decoration.as_object().unwrap() {
                    edge[key] = value.clone();
                }
            }
        }
        Ok(edge)
    };
    let mut stored = row.clone();
    if let Some(inputs) = stored.get_mut("inputs").and_then(Value::as_object_mut) {
        for reference in inputs.values_mut() {
            *reference = decode(reference, Target::Input)?;
        }
    }
    for (field, target) in [
        ("save", Target::Save),
        ("confirm_delivery", Target::Confirmation),
    ] {
        if let Some(reference) = stored.get_mut(field).filter(|v| !v.is_null()) {
            *reference = decode(reference, target)?;
        }
    }
    Ok(stored)
}

// Admission checks the complete record. Old checkpoints may contain malformed
// optional metadata. Decode each such field independently for existing readers.
macro_rules! node_record {
    ({ $($structure:ident: $st:ty,)* } { $($metadata:ident: $mt:ty,)* }) => {
        record!(Node { $($structure: $st,)* $($metadata: $mt,)* });
        impl Node {
            pub(super) fn stored(row: &Value) -> anyhow::Result<Self> {
                let row = row.as_object().ok_or_else(|| anyhow::anyhow!("Invalid stored node definition"))?;
                Ok(Self {
                    $($structure: row.get(stringify!($structure)).map(read).transpose()?,)*
                    $($metadata: row.get(stringify!($metadata)).and_then(|v| Option::<$mt>::deserialize(v).ok()),)*
                })
            }
        }
    };
}
node_record!({
    id: String,
    kind: String,
    inputs: Map<Reference>,
    outputs: Vec<String>,
    after: Vec<String>,
    save: Reference,
    continuation: String,
    confirm_delivery: Reference,
} {
    title: String,
    argv: Vec<String>,
    spool: String,
    model: String,
    tool: String,
    panel: String,
    package: Legacy<Package>,
    response: Schema,
    actions: Vec<Action>,
    versions: Map<Version>,
    publication_review: Version,
    await_decision: Version,
    review_grant: String,
    follow_up: String,
    review_blocks: Map<Vec<Version>>,
    operation: String,
    parameters: Map<String>,
});
record!(Topology {
    id: String,
    kind: String,
    inputs: Map<Edge>,
    outputs: Vec<String>,
    after: Vec<String>,
    save: SaveTarget,
    continuation: String,
    confirm_delivery: ConfirmationTarget,
});
record!(Identity {
    id: String,
    kind: String,
});
#[derive(Serialize)]
#[serde(untagged)]
pub(super) enum Definition {
    Owned(Box<Node>),
    Public(Box<Topology>),
    Identity(Identity),
}

// The admitted panel defines the user's response document.
record!(ActivityFields {
    status: String,
    id: String,
    attempt: u64,
    authority: String,
    bindings: Map<Binding>,
    outputs: Map<Binding>,
    requests: Map<String>,
    proposal_request: String,
    after_cleanup: String,
    waiting_reason: Waiting,
    instance: String,
    run: String,
    decision_receipt: String,
    release_receipt: String,
    delivery: String,
    save_node: String,
    error: String,
    seen: bool,
    confirmations: Vec<Action>,
    response: Value,
});
#[derive(Serialize)]
pub(super) struct Activity {
    #[serde(flatten)]
    pub fields: ActivityFields,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evidence: Option<Option<Evidence>>,
}

record!(Plan {
    plan_id: String,
    plan_revision: u64,
    digest: String,
    status: String,
    cursor: u64,
    instruction_cursor_explicit: bool,
    instruction_cursor: u64,
    previous_plan_revision: u64,
    authority: String,
});
record!(Review {
    task: String,
    stage: String,
    plan_id: String,
    plan_revision: u64,
    digest: String,
    action: String,
    feedback: String,
    review_id: String,
    cursor: u64,
    authority: String,
    controller: String,
    time_ms: u64,
    idempotency_key: String,
});
record!(Instruction {
    authority: String,
    text: String,
    seen_revision: u64,
    revision: u64,
    stale: bool,
    context: Position,
});
record!(Message {
    authority: String,
    text: String,
    purpose: String,
    reply_to: u64,
    delivery_cursor: u64,
    revision: u64,
});
record!(Control {
    authority: String,
    cancelled: Vec<String>,
    cancelling: Vec<String>,
});
record!(Submission {
    revision: u64,
    retry: Vec<String>,
    supersede: Vec<String>,
    nodes: Vec<String>,
    instruction_cursor: u64,
    decision_receipt: String,
    plan_revision: u64,
});
record!(Stamp { authority: String });
record!(DecisionEvent {
    intent: String,
    authority: String,
    instruction_cursor: u64,
    decisions: Vec<String>,
});
record!(SurfaceEvent {
    authority: String,
    request: String,
    bindings: Map<Binding>,
    revision: String,
    response: Value,
    confirmations: Vec<Action>,
});
record!(Expansion {
    authority: String,
    attempt: String,
    decision_receipt: String,
    nodes: Vec<String>,
});
record!(Save {
    authority: String,
    request: String,
    run: String,
    revision: String,
});
record!(Bridge {
    authority: String,
    attempt: String,
    artifact: String,
    call: String,
});
record!(Provenance {
    authority: String,
    receipt: String,
});
record!(EventHeader {
    cursor: u64,
    time_ms: u64,
    kind: String,
    actor: String,
    node: String,
});
#[derive(Serialize)]
pub(crate) struct Event {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) instruction_ack: Option<super::super::InstructionAck>,
    #[serde(flatten)]
    pub(super) header: EventHeader,
    #[serde(flatten)]
    pub(super) submission: Option<Submission>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) data: Option<Option<EventData>>,
}
#[derive(Serialize)]
#[serde(untagged)]
pub(super) enum EventData {
    Activity(Box<Activity>),
    Instruction(Instruction),
    Message(Message),
    Control(Control),
    Plan(Plan),
    Review(Review),
    Decision(DecisionEvent),
    Surface(SurfaceEvent),
    Expansion(Expansion),
    Save(Save),
    Bridge(Bridge),
    Provenance(Provenance),
    Stamp(Stamp),
}
record!(Receipt {
    revision: u64,
    cursor: u64,
    status: String,
});
record!(RouteSource {
    input: String,
    node: String,
    port: String,
    producer_port: String,
});
record!(Route {
    operation: String,
    origin: String,
    source: RouteSource,
    destination: String,
    revision: String,
    producer_argv: Vec<String>,
});
#[derive(Serialize, Deserialize)]
pub(super) struct Scope {
    id: Option<String>,
    instruction_cursor: Option<u64>,
    status: Option<String>,
    routes: Option<Vec<Route>>,
    decisions: Option<Vec<String>>,
}
#[derive(Serialize)]
pub(super) struct Graph {
    pub revision: u64,
    pub nodes: Map<Definition>,
    pub activity: Map<Activity>,
    pub events: Vec<Event>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub control: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub drivers: Option<Map<String>>,
}
#[derive(Serialize)]
pub(super) struct State {
    #[serde(flatten)]
    pub graph: Graph,
    pub cursor: usize,
    pub authority: String,
    pub plan_review_required: bool,
    pub model_calls: Vec<ModelCall>,
    pub turn_scopes: Vec<Scope>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<Plan>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_cursor: Option<u64>,
}

record!(ReviewReceipt {
    review_id: String,
    status: String,
    plan_revision: u64,
    cursor: u64,
});

record!(ModelGrant {
    alias: String,
    model: Legacy<ModelDescriptor>,
    budget: u64,
});
record!(Intent {
    id: String,
    task: String,
    model: ModelGrant,
    routes: Vec<Route>,
    status: String,
    turn_scope: bool,
    instruction_cursor: u64,
    decisions: Vec<String>,
});
record!(ConversationFields {
    text: String,
    purpose: String,
    reply_to: u64,
    delivery_cursor: u64,
    plan_id: String,
    plan_revision: u64,
    instruction_cursor: u64,
    instruction_cursor_explicit: bool,
    previous_plan_revision: u64,
    digest: String,
    status: String,
    stage: String,
    review_id: String,
    action: String,
    feedback: String,
});
#[derive(Serialize)]
pub(super) struct ConversationItem {
    pub kind: String,
    pub actor: String,
    pub cursor: u64,
    #[serde(flatten)]
    pub fields: ConversationFields,
}
#[derive(Serialize)]
pub(super) struct Page<T> {
    pub items: Vec<T>,
    pub next: Option<u64>,
}

#[derive(Serialize)]
pub(super) struct Request {
    pub id: String,
    pub operation: String,
    // These are the operation's positional permission arguments, including
    // variable port maps and block selections. They are bound by the gate.
    pub node: String,
    pub port: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_port: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<RequestScope>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<RequestDetails>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub intent: Option<String>,
}

record!(ModelDescriptor {
    kind: String,
    backend: String,
    model: String,
});

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
pub(super) enum RequestScope {
    Blocks((Vec<Version>, String, String)),
    Model((String, String, String, Legacy<ModelDescriptor>, String)),
    Names(Vec<Option<String>>),
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
pub(super) enum RequestDetails {
    Model((String, String, Legacy<ModelDescriptor>)),
    NamedInputs((String, Vec<String>, Vec<String>, String, Map<String>)),
    Input((String, Vec<String>, Vec<String>)),
    Names(Vec<Option<String>>),
}

record!(MessageReceipt {
    revision: u64,
    cursor: u64,
});
record!(ProposalReceipt {
    instruction_ack: u64,
    plan_id: String,
    plan_revision: u64,
    digest: String,
    status: String,
    cursor: u64,
    instruction_cursor_explicit: bool,
    instruction_cursor: u64,
    previous_plan_revision: u64,
});
