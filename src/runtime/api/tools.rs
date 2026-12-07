//! Agent tool schemas and argument validation.
use super::{
    AgentsArgs, AskArgs, BatchArgs, BatchItem, BatchKind, MessagesArgs, ReadArgs, SendArgs,
    SetAuthArgs, SetNameArgs, SetOptionsArgs, SpawnArgs, TargetArgs,
};
use crate::compatibility::AgentCatalog;
use schemars::{JsonSchema, Schema, SchemaGenerator, generate::SchemaSettings};
use serde::{Deserialize, Serialize};
use serde_json::Value;
#[cfg(test)]
use serde_json::json;
use std::{borrow::Cow, collections::BTreeMap, sync::LazyLock};

mod catalog;
mod identity;
#[cfg(test)]
mod identity_tests;
#[cfg(test)]
mod original_examples;
pub(crate) use identity::Tool;
mod validation;
#[cfg(test)]
mod validation_tests;
pub(crate) use catalog::error;
use validation::ArgumentSchema;
pub(crate) use validation::validate_catalog_tool;
#[cfg(test)]
pub(crate) use validation::validate_tool;

#[derive(JsonSchema)]
#[schemars(deny_unknown_fields)]
struct ToolArguments<T> {
    #[schemars(flatten)]
    _arguments: T,
}

#[derive(JsonSchema)]
struct WithRequestId<T> {
    #[serde(flatten)]
    _arguments: T,
    #[serde(rename = "request_id")]
    /// Stable retry identity: 1..128 UTF-8 bytes, no control characters.
    _request_id: String,
}

// Agent tools omit the socket's instructions switch and explicit completion target.
#[derive(JsonSchema)]
struct StatusToolArgs {
    #[schemars(rename = "target")]
    /// ID of the agent to inspect.
    _target: String,
}

#[derive(JsonSchema)]
struct CompleteToolArgs {
    #[schemars(rename = "body")]
    /// Final result and validation evidence, 1..65536 UTF-8 bytes.
    _body: String,
}

#[derive(Serialize)]
struct ToolDefinition {
    #[serde(rename = "type")]
    kind: &'static str,
    name: Tool,
    #[serde(skip)]
    native_parallel_read: bool,
    description: String,
    #[serde(rename = "inputSchema")]
    input_schema: Value,
}

fn generated<T: JsonSchema>() -> Value {
    let mut schema = SchemaSettings::default()
        .with(|settings| settings.inline_subschemas = true)
        .into_generator()
        .into_root_schema_for::<ToolArguments<T>>()
        .to_value();
    // The validator consumes an explicit required list, including the empty list.
    #[expect(clippy::expect_used, reason = "Struct-generated object schema.")]
    schema
        .as_object_mut()
        .expect("tool argument structs generate object schemas")
        .entry("required")
        .or_insert_with(|| Value::Array(Vec::new()));
    strip_metadata(&mut schema);
    schema
}

// Tools expose validation keywords; annotations and Rust representation bounds
// do not constrain requests. Operation handlers enforce their domain limits.
fn strip_metadata(value: &mut Value) {
    let Value::Object(object) = value else { return };
    for key in ["$schema", "title", "default", "format", "maximum"] {
        object.remove(key);
    }
    // Canonicalize integral minima without rounding or saturating other bounds.
    if let Some(minimum) = object.get_mut("minimum")
        && minimum.is_f64()
        && let Some(number) = minimum.as_f64()
        && number.fract() == 0.0
        && let Ok(integer) = format!("{number:.0}").parse::<i64>()
    {
        *minimum = Value::from(integer);
    }
    if let Some(Value::Array(required)) = object.get_mut("required") {
        required.sort_by(|left, right| left.as_str().cmp(&right.as_str()));
    }
    // These are the nested schema positions emitted by our argument types.
    // Do not traverse literal property names, enum values or other user data.
    if let Some(Value::Object(properties)) = object.get_mut("properties") {
        properties.values_mut().for_each(strip_metadata);
    }
    if let Some(items) = object.get_mut("items") {
        strip_metadata(items);
    }
}

impl JsonSchema for BatchItem {
    fn schema_name() -> Cow<'static, str> {
        "BatchItem".into()
    }
    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        // Batch items expose the operation vocabulary together. validate_tool
        // selects each operation and validates its exact arguments in order.
        let members = [
            generated::<WithRequestId<SpawnArgs>>(),
            generated::<WithRequestId<SendArgs>>(),
            generated::<WithRequestId<TargetArgs>>(),
        ];
        let members = members.map(|schema| {
            #[expect(clippy::expect_used, reason = "Known object member schemas.")]
            serde_json::from_value::<BatchSchema>(schema)
                .expect("generated batch member has object properties and required fields")
        });
        let mut properties = BTreeMap::new();
        let mut operation = BatchKind::json_schema(generator).to_value();
        operation["description"] = Value::from("Operation to accept: spawn, send or terminate.");
        properties.insert("op".into(), operation);
        for member in &members {
            properties.extend(member.properties.clone());
        }
        #[expect(clippy::expect_used, reason = "Known object member schemas.")]
        let target = properties
            .get_mut("target")
            .expect("send and terminate have a target");
        target["description"] = Value::from(
            "Agent ID for send or terminate, or @parent / @child (exactly one retained direct \
                child).",
        );
        let mut required = vec![Value::from("op")];
        required.extend(
            members[0]
                .required
                .iter()
                .filter(|field| members.iter().all(|member| member.required.contains(field)))
                .cloned(),
        );
        #[expect(clippy::expect_used, reason = "Known object member schemas.")]
        Schema::try_from(super::value(BatchSchema {
            kind: "object".into(),
            properties,
            required,
            additional_properties: false,
        }))
        .expect("generated batch schema is a JSON object")
    }
}

#[derive(Deserialize, Serialize)]
struct BatchSchema {
    #[serde(rename = "type")]
    kind: String,
    properties: BTreeMap<String, Value>,
    required: Vec<Value>,
    #[serde(rename = "additionalProperties")]
    additional_properties: bool,
}

struct ToolCatalog {
    raw: Value,
    arguments: BTreeMap<Tool, ArgumentSchema>,
    native_parallel_reads: std::collections::BTreeSet<Tool>,
}
impl ToolDefinition {
    fn native_parallel_read(mut self) -> Self {
        self.native_parallel_read = true;
        self
    }
    fn new<T: JsonSchema>(name: Tool, description: &'static str) -> Self {
        Self {
            kind: "function",
            name,
            native_parallel_read: false,
            description: format!("{description} Example: {}", catalog::example(name.as_str())),
            input_schema: generated::<T>(),
        }
    }
}

static TOOLS: LazyLock<ToolCatalog> = LazyLock::new(build_tools);
static RELEASED_V1: LazyLock<ToolCatalog> = LazyLock::new(released_v1);

fn catalog_for(version: AgentCatalog) -> &'static ToolCatalog {
    match version {
        AgentCatalog::V1 => &RELEASED_V1,
        AgentCatalog::V2 => &TOOLS,
    }
}

#[expect(
    clippy::expect_used,
    reason = "The shipped version 1 catalog is pinned and contract-tested."
)]
fn released_v1() -> ToolCatalog {
    #[cfg(feature = "comb")]
    let bytes = include_str!("tool_schemas.json");
    #[cfg(not(feature = "comb"))]
    let bytes = include_str!("tool_schemas_core.json");
    let raw: Value = serde_json::from_str(bytes).expect("released tool catalog JSON");
    let arguments = raw
        .as_array()
        .expect("released catalog array")
        .iter()
        .map(|tool| {
            let name = tool["name"]
                .as_str()
                .and_then(Tool::parse)
                .expect("released tool name");
            let schema =
                ArgumentSchema::deserialize(&tool["inputSchema"]).expect("released input schema");
            (name, schema)
        })
        .collect();
    ToolCatalog {
        raw,
        arguments,
        native_parallel_reads: [Tool::Agents].into(),
    }
}

#[cfg(test)]
#[test]
fn released_hosted_tool_catalogs_preserve_shipped_bytes() {
    use sha2::{Digest, Sha256};
    for (bytes, digest) in [
        (
            include_bytes!("tool_schemas.json").as_slice(),
            "15843b8ac81cafd9b9ec1fa7498e3c68ce4e4f5ee1200f52a3a77bd004c5b759",
        ),
        (
            include_bytes!("tool_schemas_core.json").as_slice(),
            "d310625c6d73e14ca5c85c8bca3a30e532e7e14bb0cf126f45726a1518bca9c1",
        ),
    ] {
        assert_eq!(format!("{:x}", Sha256::digest(bytes)), digest);
    }
}

pub(crate) fn native_parallel_read(catalog: AgentCatalog, name: &str) -> bool {
    Tool::parse(name).is_some_and(|tool| catalog_for(catalog).native_parallel_reads.contains(&tool))
}

#[cfg(test)]
pub(crate) fn tools() -> &'static Value {
    &TOOLS.raw
}

pub(crate) fn catalog_tools(version: AgentCatalog) -> &'static Value {
    &catalog_for(version).raw
}

#[cfg(feature = "comb")]
fn evidence_tool() -> ToolDefinition {
    ToolDefinition::new::<WithRequestId<crate::runtime::collectors::Evidence>>(
        Tool::Evidence,
        catalog::HIVE_EVIDENCE_DESCRIPTION,
    )
}

fn complete_tool() -> ToolDefinition {
    ToolDefinition::new::<WithRequestId<CompleteToolArgs>>(
        Tool::Complete,
        catalog::HIVE_COMPLETE_DESCRIPTION,
    )
}

fn set_name_tool() -> ToolDefinition {
    ToolDefinition::new::<WithRequestId<SetNameArgs>>(
        Tool::SetName,
        catalog::HIVE_SET_NAME_DESCRIPTION,
    )
}

fn set_options_tool() -> ToolDefinition {
    ToolDefinition::new::<WithRequestId<SetOptionsArgs>>(
        Tool::SetOptions,
        catalog::HIVE_SET_OPTIONS_DESCRIPTION,
    )
}

fn mutation_tools() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition::new::<WithRequestId<AskArgs>>(Tool::Ask, catalog::HIVE_ASK_DESCRIPTION),
        ToolDefinition::new::<WithRequestId<BatchArgs>>(
            Tool::Batch,
            catalog::HIVE_BATCH_DESCRIPTION,
        ),
        ToolDefinition::new::<WithRequestId<SpawnArgs>>(
            Tool::Spawn,
            catalog::HIVE_SPAWN_DESCRIPTION,
        ),
        ToolDefinition::new::<WithRequestId<SendArgs>>(Tool::Send, catalog::HIVE_SEND_DESCRIPTION),
        ToolDefinition::new::<WithRequestId<SetAuthArgs>>(
            Tool::SetAuth,
            catalog::HIVE_SET_AUTH_DESCRIPTION,
        ),
        set_options_tool(),
        set_name_tool(),
        ToolDefinition::new::<WithRequestId<TargetArgs>>(
            Tool::Terminate,
            catalog::HIVE_TERMINATE_DESCRIPTION,
        ),
        #[cfg(feature = "comb")]
        evidence_tool(),
        complete_tool(),
    ]
}

fn observation_tools() -> [ToolDefinition; 5] {
    [
        ToolDefinition::new::<super::OptionsCatalogArgs>(
            Tool::OptionsCatalog,
            catalog::HIVE_OPTIONS_CATALOG_DESCRIPTION,
        ),
        ToolDefinition::new::<StatusToolArgs>(Tool::Status, catalog::HIVE_STATUS_DESCRIPTION),
        ToolDefinition::new::<AgentsArgs>(Tool::Agents, catalog::HIVE_AGENTS_DESCRIPTION)
            .native_parallel_read(),
        ToolDefinition::new::<ReadArgs>(Tool::Read, catalog::HIVE_READ_DESCRIPTION),
        ToolDefinition::new::<MessagesArgs>(Tool::Messages, catalog::HIVE_MESSAGES_DESCRIPTION),
    ]
}

fn build_tools() -> ToolCatalog {
    let definitions = mutation_tools()
        .into_iter()
        .chain(observation_tools())
        .collect::<Vec<_>>();
    let arguments = definitions
        .iter()
        .map(|definition| {
            #[expect(clippy::expect_used, reason = "Generated typed object schemas.")]
            let schema = ArgumentSchema::deserialize(&definition.input_schema)
                .expect("generated tool schema has typed properties and required fields");
            (definition.name, schema)
        })
        .collect();
    let native_parallel_reads = definitions
        .iter()
        .filter(|definition| definition.native_parallel_read)
        .map(|definition| definition.name)
        .collect();
    ToolCatalog {
        native_parallel_reads,
        raw: super::value(definitions),
        arguments,
    }
}

pub(crate) fn contextualize(error: crate::error::Error, name: &str) -> crate::error::Error {
    catalog::contextualize(error, name)
}

#[test]
#[cfg(feature = "comb")]
fn evidence_schema_defers_semantics_but_still_rejects_wrong_types_and_enums() {
    for (key, value) in [
        ("summary", json!("")),
        ("summary", json!("x".repeat(65537))),
        ("files", json!([""])),
        ("files", json!(["x".repeat(513)])),
        ("files", json!(vec!["f"; 65])),
        ("commit", json!("")),
    ] {
        let mut args =
            json!({"kind":"review", "summary":"public", "verdict":"findings", "request_id":"r"});
        args[key] = value;
        validate_tool("hive_evidence", &args).unwrap();
    }
    for (key, value) in [
        ("summary", json!(null)),
        ("summary", json!(7)),
        ("commit", json!(false)),
        ("files", json!([7])),
        ("files", json!({})),
        ("kind", json!("other")),
        ("verdict", json!("no-findings")),
    ] {
        let mut args =
            json!({"kind":"review", "summary":"public", "verdict":"findings", "request_id":"r"});
        args[key] = value;
        assert_eq!(
            validate_tool("hive_evidence", &args).unwrap_err().code(),
            "invalid_value"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn m5b_empty_overlay_is_accepted_only_when_clearing_existing_options() {
        validate_tool(
            "hive_set_options",
            &json!({"target":"a", "config":"", "request_id":"id"}),
        )
        .unwrap();
        assert!(
            validate_tool(
                "hive_spawn",
                &json!({"role":"r", "body":"b", "config":"", "request_id":"id"})
            )
            .is_err()
        );
    }

    #[test]
    fn schema_normalization_preserves_property_names_and_enum_values() {
        let expected = json!({
            "type":"object",
            "properties":{
                "title":{"type":"string"},
                "default":{"type":"string"},
                "choice":{"enum":[{"title":"value","default":7}]}
            },
            "required":["default","title"]
        });
        let mut schema = expected.clone();
        schema["title"] = json!("Schema title");
        schema["properties"]["title"]["default"] = json!("Field default");
        schema["required"] = json!(["title", "default"]);
        strip_metadata(&mut schema);
        assert_eq!(schema, expected);
    }

    #[test]
    fn minimum_normalization_preserves_the_numeric_bound() {
        for (minimum, expected) in [
            (json!(0.0), json!(0)),
            (json!(-0.0), json!(0)),
            (json!(1.0), json!(1)),
            (json!(-1.0), json!(-1)),
            (json!(1.75), json!(1.75)),
            (json!(-1.75), json!(-1.75)),
            (
                json!(9_007_199_254_740_993_i64),
                json!(9_007_199_254_740_993_i64),
            ),
            (json!(i64::MAX), json!(i64::MAX)),
            (json!(u64::MAX), json!(u64::MAX)),
            (json!(-9_223_372_036_854_775_808.0), json!(i64::MIN)),
            (
                json!(9_223_372_036_854_775_808.0),
                json!(9_223_372_036_854_775_808.0),
            ),
            (json!(f64::MAX), json!(f64::MAX)),
            (json!(f64::MIN), json!(f64::MIN)),
        ] {
            let mut schema = json!({"type":"integer","minimum":minimum});
            strip_metadata(&mut schema);
            assert_eq!(schema, json!({"type":"integer","minimum":expected}));
        }
    }
}
