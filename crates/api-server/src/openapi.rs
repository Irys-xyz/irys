//! The public OpenAPI document and the checks that keep it aligned with the handlers.
//!
//! The document lists only [`PublicRoute`](irys_api_routes::PublicRoute) methods that have an
//! operation id. A test build replaces a Problem the operation does not name with `500 INTERNAL`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use actix_web::HttpResponse;
use irys_api_routes::PublicRoute;
use irys_api_routes::problem::{NodeCode, ProblemCode as _};
use irys_types::{DataCommitment, IrysAddress, TxChunkOffset};
use serde::Serialize;
use serde_json::{Map, Value, json};
use utoipa::openapi::RefOr;
use utoipa::openapi::schema::{KnownFormat, ObjectBuilder, Schema, SchemaFormat, SchemaType, Type};
use utoipa::{OpenApi, PartialSchema, ToSchema};

/// What a test build does with one Problem a handler already chose.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Enforcement {
    /// The operation names this status and code.
    Keep,
    /// The operation does not name it. The answer becomes `500 INTERNAL`.
    Internal,
}

/// Codes named by the post-processed document, keyed by method then path template.
#[derive(Clone, Debug)]
pub struct DeclaredCodes {
    routes: BTreeMap<String, BTreeMap<String, BTreeMap<u16, BTreeSet<String>>>>,
}

impl DeclaredCodes {
    /// Read method, path template, status and codes from a post-processed document.
    ///
    /// Probes and passthrough operations are absent. `METHOD_NOT_ALLOWED` and `ROUTE_NOT_FOUND`
    /// are not an operation's own answer, so [`Self::enforce`] leaves them alone.
    #[must_use]
    pub fn from_document(document: &Value) -> Self {
        let mut routes = BTreeMap::new();
        let Some(paths) = document.get("paths").and_then(Value::as_object) else {
            return Self { routes };
        };
        for (path, item) in paths {
            if path == "/health" || path == "/readyz" {
                continue;
            }
            let Some(item) = item.as_object() else {
                continue;
            };
            for (method, operation) in item {
                if operation.get("x-irys-passthrough") == Some(&Value::Bool(true)) {
                    continue;
                }
                let Some(responses) = operation.get("responses").and_then(Value::as_object) else {
                    continue;
                };
                let mut statuses = BTreeMap::new();
                for (status, response) in responses {
                    if response
                        .get("content")
                        .and_then(|content| content.get("application/problem+json"))
                        .is_none()
                    {
                        continue;
                    }
                    let Ok(status_code) = status.parse::<u16>() else {
                        continue;
                    };
                    let description = response
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    statuses.insert(status_code, codes_for_status(description, status_code));
                }
                routes
                    .entry(method.to_ascii_uppercase())
                    .or_default()
                    .insert(path.clone(), statuses);
            }
        }
        Self { routes }
    }

    /// `Keep` when the operation names `code` at `status`, or the code is not an operation's to declare.
    #[must_use]
    pub fn enforce(&self, method: &str, path: &str, status: u16, code: &str) -> Enforcement {
        if code == "METHOD_NOT_ALLOWED" || code == "ROUTE_NOT_FOUND" {
            return Enforcement::Keep;
        }
        let Some(statuses) = self
            .routes
            .get(&method.to_ascii_uppercase())
            .and_then(|paths| paths.get(path))
        else {
            return Enforcement::Keep;
        };
        if statuses
            .get(&status)
            .is_some_and(|codes| codes.contains(code))
        {
            Enforcement::Keep
        } else {
            Enforcement::Internal
        }
    }
}

/// `GET /openapi.json`. The document route has no operation id, so it is not inside the document.
pub async fn openapi_route() -> HttpResponse {
    HttpResponse::Ok()
        .content_type("application/json")
        .body(served().text.clone())
}

/// Codes a debug build checks against handler answers. Built from the served document.
#[must_use]
pub fn declared_codes() -> DeclaredCodes {
    DeclaredCodes::from_document(&served().value)
}

struct ServedDocument {
    value: Value,
    text: String,
}

fn served() -> &'static ServedDocument {
    static SERVED: OnceLock<ServedDocument> = OnceLock::new();
    SERVED.get_or_init(|| {
        let value = build_document();
        let text = canonical_text(&value);
        ServedDocument { value, text }
    })
}

fn build_document() -> Value {
    let mut document =
        serde_json::to_value(ApiDoc::openapi()).expect("the OpenAPI document is JSON");
    if let Some(version) = document.get_mut("openapi") {
        *version = json!("3.1.0");
    }
    if let Some(info) = document.get_mut("info").and_then(Value::as_object_mut) {
        info.insert(
            "version".to_owned(),
            json!(irys_types::get_version().to_string()),
        );
        // utoipa emits an empty license when the crate sets none.
        info.remove("license");
    }
    stamp_passthrough(&mut document);
    drop_module_tags(&mut document);
    annotate_responses(&mut document);
    // Option fields are omitted on the wire. Protocol components keep canonical null.
    strip_omitted_nulls(&mut document);
    inline_nullable_protocol_fee(&mut document);
    mark_protocol_objects(&mut document);
    close_commitment_request_variants(&mut document);
    close_execution_rpc_request(&mut document);
    // Rust `Default` is not a protocol default. A zero or null default would describe the wrong JSON.
    strip_schema_defaults(&mut document);
    document
}

/// HTTP `Option` fields are omitted. A schema outside a protocol component must not admit null.
fn strip_omitted_nulls(document: &mut Value) {
    let Some(root) = document.as_object_mut() else {
        return;
    };
    if let Some(schemas) = root
        .get_mut("components")
        .and_then(Value::as_object_mut)
        .and_then(|components| components.get_mut("schemas"))
        .and_then(Value::as_object_mut)
    {
        for (name, schema) in schemas.iter_mut() {
            if PROTOCOL_SCHEMA_NAMES
                .iter()
                .any(|protocol| protocol == name)
            {
                continue;
            }
            strip_null_schema(schema);
        }
    }
    if let Some(paths) = root.get_mut("paths") {
        strip_null_schema(paths);
    }
}

fn strip_null_schema(value: &mut Value) {
    match value {
        Value::Array(items) => {
            for item in items {
                strip_null_schema(item);
            }
        }
        Value::Object(map) => {
            if schema_object(map) {
                remove_null_admission(map);
            }
            let keys: Vec<String> = map.keys().cloned().collect();
            for key in keys {
                if key == "example" || key == "examples" {
                    continue;
                }
                if let Some(child) = map.get_mut(&key) {
                    strip_null_schema(child);
                }
            }
        }
        _ => {}
    }
}

fn schema_object(map: &Map<String, Value>) -> bool {
    map.contains_key("type")
        || map.contains_key("nullable")
        || map.contains_key("oneOf")
        || map.contains_key("anyOf")
        || map.contains_key("allOf")
        || map.contains_key("properties")
        || map.contains_key("$ref")
}

fn remove_null_admission(map: &mut Map<String, Value>) {
    if map.get("nullable") == Some(&Value::Bool(true)) {
        map.remove("nullable");
    }
    if let Some(Value::Array(kinds)) = map.get_mut("type") {
        kinds.retain(|kind| kind.as_str() != Some("null"));
    }
    if let Some(Value::Array(kinds)) = map.get("type").cloned()
        && kinds.len() == 1
    {
        map.insert("type".to_owned(), kinds[0].clone());
    }
    for key in ["oneOf", "anyOf"] {
        if let Some(Value::Array(items)) = map.get_mut(key) {
            items.retain(|item| !is_null_only_schema(item));
        }
        let single = map
            .get(key)
            .and_then(Value::as_array)
            .is_some_and(|items| items.len() == 1);
        if !single {
            continue;
        }
        let Some(Value::Array(mut items)) = map.remove(key) else {
            continue;
        };
        let Some(Value::Object(inner)) = items.pop() else {
            continue;
        };
        for (name, child) in inner {
            map.entry(name).or_insert(child);
        }
    }
}

fn is_null_only_schema(value: &Value) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    object.get("type").and_then(Value::as_str) == Some("null") && !object.contains_key("$ref")
}

/// `permFee` is canonical JSON and may be null. A oneOf of null and a `$ref` cannot stay:
/// the request rule checks each branch, and a `$ref` sibling does not add null.
fn inline_nullable_protocol_fee(document: &mut Value) {
    let Some(fee) =
        document.pointer_mut("/components/schemas/DataTransactionRequest/properties/permFee")
    else {
        return;
    };
    if fee.get("oneOf").is_none() {
        return;
    }
    *fee = json!({
        "description": "A fee as a decimal string.",
        "pattern": "^[0-9]+$",
        "type": ["string", "null"]
    });
}

fn close_commitment_request_variants(document: &mut Value) {
    let Some(items) = document
        .pointer_mut("/components/schemas/CommitmentTypeRequest/oneOf")
        .and_then(Value::as_array_mut)
    else {
        return;
    };
    for item in items {
        let Some(object) = item.as_object_mut() else {
            continue;
        };
        if object.get("$ref").is_some() {
            continue;
        }
        let is_object = object.get("type").and_then(Value::as_str) == Some("object")
            || object.contains_key("properties");
        if is_object && !object.contains_key("additionalProperties") {
            object.insert("additionalProperties".to_owned(), Value::Bool(false));
        }
    }
}

/// The body the execution client understands. The node does not check it: the client answers a
/// wrong call with its own JSON-RPC error.
fn close_execution_rpc_request(document: &mut Value) {
    let Some(schema) = document
        .get_mut("paths")
        .and_then(Value::as_object_mut)
        .and_then(|paths| paths.get_mut("/v1/execution-rpc"))
        .and_then(Value::as_object_mut)
        .and_then(|item| item.get_mut("post"))
        .and_then(Value::as_object_mut)
        .and_then(|operation| operation.get_mut("requestBody"))
        .and_then(Value::as_object_mut)
        .and_then(|body| body.get_mut("content"))
        .and_then(Value::as_object_mut)
        .and_then(|content| content.get_mut("application/json"))
        .and_then(Value::as_object_mut)
        .and_then(|media| media.get_mut("schema"))
    else {
        return;
    };
    *schema = execution_rpc_request_schema();
}

fn execution_rpc_call_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["jsonrpc", "method"],
        "properties": {
            "jsonrpc": {"type": "string"},
            "method": {"type": "string"},
            "params": {},
            "id": {}
        }
    })
}

fn execution_rpc_request_schema() -> Value {
    json!({
        "oneOf": [
            execution_rpc_call_schema(),
            {
                "type": "array",
                "additionalProperties": false,
                "minItems": 1,
                "items": execution_rpc_call_schema()
            }
        ]
    })
}

fn strip_schema_defaults(value: &mut Value) {
    match value {
        Value::Array(items) => {
            for item in items {
                strip_schema_defaults(item);
            }
        }
        Value::Object(map) => {
            let is_schema = map.contains_key("type")
                || map.contains_key("$ref")
                || map.contains_key("oneOf")
                || map.contains_key("allOf")
                || map.contains_key("anyOf")
                || map.contains_key("properties");
            if is_schema {
                map.remove("default");
            }
            for child in map.values_mut() {
                strip_schema_defaults(child);
            }
        }
        _ => {}
    }
}

/// The public HTTP API. Only routes with an operation id are listed.
#[derive(OpenApi)]
#[openapi(
    info(
        title = "Irys",
        description = "Public HTTP API of an Irys node.",
        // `build_document` writes the build version of the node.
        version = "0.0.0"
    ),
    paths(
        crate::routes::index::info_route,
        crate::routes::index::health_route,
        crate::routes::index::readyz_route,
        crate::routes::index::genesis_route,
        crate::routes::block::get_block_without_poa,
        crate::routes::block::get_block_with_poa,
        crate::routes::block_index::blocks_route,
        crate::routes::block_tree::get_block_tree_forks,
        crate::routes::commitment::post_commitment_tx,
        crate::routes::post_chunk::post_chunk,
        crate::routes::get_chunk::get_chunk_by_data_commitment_offset,
        crate::routes::get_chunk::get_chunk_by_ledger_offset,
        crate::routes::proxy::proxy,
        crate::routes::config::get_config,
        crate::routes::peer_list::network_peers_route,
        crate::routes::tip::tip_route,
        crate::routes::price::get_price,
        crate::routes::price::get_stake_price,
        crate::routes::price::get_unstake_price,
        crate::routes::price::get_pledge_price,
        crate::routes::price::get_unpledge_price,
        crate::routes::tx::post_tx,
        crate::routes::tx::get_transaction_api,
        crate::routes::tx::get_tx_status,
        crate::routes::tx::get_tx_promotion_status,
        crate::routes::tx::get_tx_ingress_status,
        crate::routes::tx::get_tx_local_start_offset,
        crate::routes::anchor::anchor_route,
        crate::routes::balance::get_balance,
        crate::routes::ledger::get_miner_summary,
        crate::routes::ledger::get_ledger_assignments,
        crate::routes::ledger::get_all_assignments,
        crate::routes::ledger::get_tx_by_ledger_offset,
        crate::routes::ledger::get_tx_by_slot_offset,
        crate::routes::ledger::get_txs_by_ledger_offset_range,
        crate::routes::ledger::get_txs_by_slot_offset_range,
        crate::routes::ledger::get_current_epoch,
        crate::routes::ledger::get_current_partition_assignments,
        crate::routes::ledger::get_epoch_latest,
        crate::routes::ledger::get_epoch_ledger_summary,
        crate::routes::ledger::get_ledger_slot,
        crate::routes::storage::capacity::get_capacity,
        crate::routes::storage::get_intervals,
        crate::routes::storage::get_chunk_counts,
        crate::routes::storage::get_partition_intervals,
        crate::routes::storage::post_persisted,
        crate::routes::mempool::get_mempool_status,
        crate::routes::mempool::get_mempool_txs,
        crate::routes::mining::get_mining_info,
        crate::routes::supply::supply,
    ),
    components(schemas(
        irys_types::openapi::DecimalString,
        irys_types::openapi::DateTimeString,
        irys_types::openapi::LedgerId,
        irys_types::openapi::MetadataFormat,
        irys_types::H256,
        crate::routes::block_index::BlockOrder,
        IngressProofSigner,
        PersistedQueryItem,
    ))
)]
struct ApiDoc;

/// JSON of one ingress-proof signer. The actor type lives in another crate, so this schema
/// describes the object the handler already returns.
pub struct IngressProofSigner;

impl PartialSchema for IngressProofSigner {
    fn schema() -> RefOr<Schema> {
        ObjectBuilder::new()
            .property("address", IrysAddress::schema())
            .property("assigned", boolean())
            .property("eligible", boolean())
            .required("address")
            .required("assigned")
            .required("eligible")
            .into()
    }
}

impl ToSchema for IngressProofSigner {
    fn name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("IngressProofSigner")
    }
}

/// JSON of one persisted-placement query item. Offsets stay JSON integers.
pub struct PersistedQueryItem;

impl PartialSchema for PersistedQueryItem {
    fn schema() -> RefOr<Schema> {
        ObjectBuilder::new()
            .property("offset", integer())
            .property("dataCommitment", DataCommitment::schema())
            .property("txOffset", TxChunkOffset::schema())
            .required("offset")
            .required("dataCommitment")
            .required("txOffset")
            .into()
    }
}

impl ToSchema for PersistedQueryItem {
    fn name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("PersistedQueryItem")
    }
}

fn boolean() -> RefOr<Schema> {
    ObjectBuilder::new()
        .schema_type(SchemaType::new(Type::Boolean))
        .into()
}

fn integer() -> RefOr<Schema> {
    ObjectBuilder::new()
        .schema_type(SchemaType::new(Type::Integer))
        .format(Some(SchemaFormat::KnownFormat(KnownFormat::Int32)))
        .into()
}

/// utoipa names a tag from the module path when the operation sets none. Those names are not public.
fn drop_module_tags(document: &mut Value) {
    let Some(paths) = document.get_mut("paths").and_then(Value::as_object_mut) else {
        return;
    };
    for item in paths.values_mut() {
        let Some(item) = item.as_object_mut() else {
            continue;
        };
        for operation in item.values_mut() {
            let Some(operation) = operation.as_object_mut() else {
                continue;
            };
            let Some(Value::Array(tags)) = operation.get_mut("tags") else {
                continue;
            };
            tags.retain(|tag| !tag.as_str().is_some_and(|text| text.contains("::")));
            if tags.is_empty() {
                operation.remove("tags");
            }
        }
    }
}

fn stamp_passthrough(document: &mut Value) {
    for route in PublicRoute::ALL {
        if route.passthrough().is_none() {
            continue;
        }
        let Some(item) = document
            .get_mut("paths")
            .and_then(Value::as_object_mut)
            .and_then(|paths| paths.get_mut(route.template()))
            .and_then(Value::as_object_mut)
        else {
            continue;
        };
        for method in route.methods() {
            if route.operation_id(*method).is_none() {
                continue;
            }
            let key = method.as_str().to_ascii_lowercase();
            if let Some(operation) = item.get_mut(&key).and_then(Value::as_object_mut) {
                operation.insert("x-irys-passthrough".to_owned(), Value::Bool(true));
            }
        }
    }
}

fn annotate_responses(document: &mut Value) {
    let Some(paths) = document.get_mut("paths").and_then(Value::as_object_mut) else {
        return;
    };
    for item in paths.values_mut() {
        let Some(item) = item.as_object_mut() else {
            continue;
        };
        for operation in item.values_mut() {
            let Some(responses) = operation
                .get_mut("responses")
                .and_then(Value::as_object_mut)
            else {
                continue;
            };
            for (status, response) in responses {
                declare_traceparent(response);
                if matches!(status.as_str(), "503" | "504")
                    && let Some(header) = response
                        .pointer_mut("/headers/Retry-After")
                        .and_then(Value::as_object_mut)
                {
                    header.insert("required".to_owned(), Value::Bool(true));
                }
                annotate_problem_response(status, response);
            }
        }
    }
}

fn declare_traceparent(response: &mut Value) {
    let Some(response) = response.as_object_mut() else {
        return;
    };
    let headers = response
        .entry("headers")
        .or_insert_with(|| Value::Object(Map::new()));
    let Some(headers) = headers.as_object_mut() else {
        return;
    };
    headers.insert("traceparent".to_owned(), traceparent_header());
}

fn traceparent_header() -> Value {
    json!({
        "description": "W3C trace context of this request. The same trace id is the traceId of a Problem body.",
        "required": true,
        "schema": {"type": "string"}
    })
}

const PROBLEM_MEDIA: &str = "application/problem+json";
const EXAMPLE_TRACE_ID: &str = "0af7651916cd43dd8448eb211c80319c";
const PROBLEM_REQUIRED: [&str; 5] = ["type", "title", "status", "code", "traceId"];

fn annotate_problem_response(status: &str, response: &mut Value) {
    if response
        .get("content")
        .and_then(|content| content.get(PROBLEM_MEDIA))
        .is_none()
    {
        return;
    }
    let Ok(status_code) = status.parse::<u16>() else {
        return;
    };
    let codes = {
        let description = response
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("");
        codes_in_order(description, status_code)
    };
    if codes.is_empty() {
        return;
    }
    let retry = response.pointer("/headers/Retry-After/required") == Some(&Value::Bool(true));
    let Some(media) = response
        .get_mut("content")
        .and_then(|content| content.get_mut(PROBLEM_MEDIA))
        .and_then(Value::as_object_mut)
    else {
        return;
    };
    if let Some(schema) = media.get_mut("schema") {
        narrow_problem_schema(schema, &codes);
    }
    media.insert("examples".to_owned(), problem_examples(&codes, retry));
}

fn problem_examples(codes: &[String], retry: bool) -> Value {
    let mut examples = Map::new();
    for code in codes {
        let Some(facts) = NodeCode::ALL
            .iter()
            .copied()
            .find(|item| item.as_str() == code)
        else {
            continue;
        };
        let mut value = Map::new();
        value.insert("type".to_owned(), json!(facts.type_uri()));
        value.insert("title".to_owned(), json!(facts.title()));
        value.insert("status".to_owned(), json!(facts.status()));
        value.insert("code".to_owned(), json!(code));
        value.insert("traceId".to_owned(), json!(EXAMPLE_TRACE_ID));
        if retry {
            // Several unavailable answers wait different times. The example uses one second.
            value.insert("retryAfterSecs".to_owned(), json!(1));
        }
        if code == "INSUFFICIENT_BALANCE" {
            value.insert("requiredAmount".to_owned(), json!("1"));
            value.insert("balance".to_owned(), json!("0"));
        }
        let mut example = Map::new();
        example.insert("summary".to_owned(), json!(code));
        example.insert("value".to_owned(), Value::Object(value));
        examples.insert(code.clone(), Value::Object(example));
    }
    Value::Object(examples)
}

fn narrow_problem_schema(schema: &mut Value, codes: &[String]) {
    if let Some(reference) = pure_problem_ref(schema).map(str::to_owned) {
        *schema = narrowed_schema(&reference, codes);
        return;
    }
    let Some(object) = schema.as_object_mut() else {
        return;
    };
    let refers = object
        .get("allOf")
        .is_some_and(|part| find_problem_schema(part).is_some());
    if !refers {
        return;
    }
    if let Some(all_of) = object.get_mut("allOf").and_then(Value::as_array_mut) {
        all_of.push(json!({
            "type": "object",
            "properties": {
                "code": { "type": "string", "enum": codes }
            }
        }));
    }
    let required = object
        .entry("required".to_owned())
        .or_insert_with(|| Value::Array(Vec::new()));
    if let Some(list) = required.as_array_mut() {
        for name in PROBLEM_REQUIRED {
            if !list.iter().any(|item| item.as_str() == Some(name)) {
                list.push(json!(name));
            }
        }
    }
}

fn narrowed_schema(reference: &str, codes: &[String]) -> Value {
    json!({
        "allOf": [
            { "$ref": reference },
            {
                "type": "object",
                "properties": {
                    "code": { "type": "string", "enum": codes }
                }
            }
        ],
        "required": PROBLEM_REQUIRED
    })
}

fn pure_problem_ref(schema: &Value) -> Option<&str> {
    let object = schema.as_object()?;
    if object.len() != 1 {
        return None;
    }
    let reference = object.get("$ref")?.as_str()?;
    problem_schema_name(reference)?;
    Some(reference)
}

fn find_problem_schema(schema: &Value) -> Option<&str> {
    match schema {
        Value::Object(map) => {
            if let Some(Value::String(reference)) = map.get("$ref")
                && let Some(name) = problem_schema_name(reference)
            {
                return Some(name);
            }
            map.values().find_map(find_problem_schema)
        }
        Value::Array(items) => items.iter().find_map(find_problem_schema),
        _ => None,
    }
}

fn problem_schema_name(reference: &str) -> Option<&str> {
    let name = reference.strip_prefix("#/components/schemas/")?;
    let rest = name.strip_prefix("Problem_")?;
    if rest.is_empty() || !rest.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return None;
    }
    Some(name)
}

/// Mark each protocol schema and every inline schema nested inside it, scalars included.
///
/// A `$ref` is not followed. The lint exempts only the schema object that carries the marker.
fn mark_protocol_objects(document: &mut Value) {
    let Some(schemas) = document
        .pointer_mut("/components/schemas")
        .and_then(Value::as_object_mut)
    else {
        return;
    };
    let names: Vec<String> = schemas
        .keys()
        .filter(|name| {
            PROTOCOL_SCHEMA_NAMES
                .iter()
                .any(|protocol| protocol == name)
        })
        .cloned()
        .collect();
    for name in names {
        if let Some(schema) = schemas.get_mut(&name) {
            mark_inline_tree(schema);
        }
    }
}

fn mark_inline_tree(schema: &mut Value) {
    if !schema.is_object() || schema.get("$ref").is_some() {
        return;
    }
    if let Some(object) = schema.as_object_mut() {
        object.insert("x-irys-protocol-object".to_owned(), Value::Bool(true));
    }
    let Some(object) = schema.as_object_mut() else {
        return;
    };
    if let Some(properties) = object.get_mut("properties").and_then(Value::as_object_mut) {
        for child in properties.values_mut() {
            mark_inline_tree(child);
        }
    }
    if object.get("items").is_some_and(Value::is_array) {
        if let Some(items) = object.get_mut("items").and_then(Value::as_array_mut) {
            for item in items {
                mark_inline_tree(item);
            }
        }
    } else if let Some(items) = object.get_mut("items") {
        mark_inline_tree(items);
    }
    if let Some(extra) = object.get_mut("additionalProperties")
        && extra.is_object()
    {
        mark_inline_tree(extra);
    }
    for key in ["allOf", "oneOf", "anyOf", "prefixItems"] {
        if let Some(items) = object.get_mut(key).and_then(Value::as_array_mut) {
            for item in items {
                mark_inline_tree(item);
            }
        }
    }
    if let Some(not_schema) = object.get_mut("not") {
        mark_inline_tree(not_schema);
    }
}

const PROTOCOL_SCHEMA_NAMES: &[&str] = &[
    "CombinedBlockHeader",
    "ConsensusConfig",
    "ChunkFormat",
    "IrysTransactionResponse",
    "DataTransactionRequest",
    "CommitmentTransactionRequest",
    "CommitmentTypeRequest",
    "ChunkRequest",
];

fn backticked(text: &str) -> Vec<&str> {
    let mut tokens = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find('`') {
        rest = &rest[start + 1..];
        let Some(end) = rest.find('`') else {
            break;
        };
        tokens.push(&rest[..end]);
        rest = &rest[end + 1..];
    }
    tokens
}

/// Registered codes in `description` whose status is `status`, in description order, once each.
fn codes_in_order(description: &str, status: u16) -> Vec<String> {
    let mut codes = Vec::new();
    for token in backticked(description) {
        let known = NodeCode::ALL
            .iter()
            .any(|code| code.as_str() == token && code.status() == status);
        if known && !codes.iter().any(|code| code == token) {
            codes.push(token.to_owned());
        }
    }
    codes
}

fn codes_for_status(description: &str, status: u16) -> BTreeSet<String> {
    codes_in_order(description, status).into_iter().collect()
}

/// Sort object keys so a snapshot does not move when the builder's map order changes.
#[must_use]
fn canonical_json(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut sorted = Map::new();
            let mut keys: Vec<_> = map.keys().cloned().collect();
            keys.sort();
            for key in keys {
                if let Some(child) = map.get(&key) {
                    sorted.insert(key, canonical_json(child));
                }
            }
            Value::Object(sorted)
        }
        Value::Array(items) => Value::Array(items.iter().map(canonical_json).collect()),
        other => other.clone(),
    }
}

/// Canonical text of the served document. Object keys are sorted and a trailing newline is kept.
fn canonical_text(value: &impl Serialize) -> String {
    let value = serde_json::to_value(value).expect("the document is JSON");
    let mut text = serde_json::to_string_pretty(&canonical_json(&value)).expect("pretty JSON");
    text.push('\n');
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use irys_api_routes::Method;
    use irys_api_routes::problem::{NodeCode, Problem};
    use serde_json::json;

    fn document() -> Value {
        served().value.clone()
    }

    /// `GET /v1/info` style pairs for every catalog method that has an operation id.
    fn catalog_operations() -> BTreeSet<(String, String)> {
        PublicRoute::ALL
            .iter()
            .flat_map(|route| {
                route.methods().iter().filter_map(|method| {
                    route
                        .operation_id(*method)
                        .map(|_| (method.as_str().to_owned(), route.template().to_owned()))
                })
            })
            .collect()
    }

    /// Method and path pairs in a document. The method is uppercase.
    fn document_operations(document: &Value) -> BTreeSet<(String, String)> {
        let mut operations = BTreeSet::new();
        let Some(paths) = document.get("paths").and_then(Value::as_object) else {
            return operations;
        };
        for (path, item) in paths {
            let Some(item) = item.as_object() else {
                continue;
            };
            for method in item.keys() {
                if method.starts_with('x') || method == "parameters" || method == "summary" {
                    continue;
                }
                operations.insert((method.to_ascii_uppercase(), path.clone()));
            }
        }
        operations
    }

    fn protocol_fixture() -> Value {
        json!({
            "components": {
                "schemas": {
                    "CombinedBlockHeader": {
                        "type": "object",
                        "properties": {
                            "poa": {
                                "type": "object",
                                "properties": {
                                    "partitionHash": {"type": "string"}
                                }
                            }
                        }
                    },
                    "DecimalString": {"type": "string", "pattern": "^[0-9]+$"}
                }
            }
        })
    }

    #[test]
    fn document_lists_only_public_routes_that_have_an_operation_id() {
        let document = document();
        assert_eq!(
            document_operations(&document),
            catalog_operations(),
            "the document path and method set must equal the catalog operations"
        );
        let text = canonical_text(&document);
        assert!(
            !text.contains("/internal/") && !text.contains("/v1/peer-list"),
            "legacy and internal routes stay out of the document"
        );
        assert!(
            !text.contains("crate::"),
            "module paths stay out of the public document"
        );
    }

    #[test]
    fn each_property_name_is_camel_case() {
        fn walk(value: &Value, at: &str) {
            if let Some(fields) = value.get("properties").and_then(Value::as_object) {
                for name in fields.keys() {
                    assert!(
                        name.chars().all(|c| c.is_ascii_alphanumeric())
                            && name.starts_with(|c: char| c.is_ascii_lowercase()),
                        "{at}.{name} is not the JSON name"
                    );
                }
            }
            match value {
                Value::Object(map) => map
                    .iter()
                    .for_each(|(key, child)| walk(child, &format!("{at}.{key}"))),
                Value::Array(items) => items.iter().for_each(|item| walk(item, at)),
                _ => {}
            }
        }
        walk(&document(), "$");
    }

    #[test]
    fn each_reference_names_a_schema() {
        fn walk(value: &Value, schemas: &Map<String, Value>) {
            match value {
                Value::Object(map) => {
                    if let Some(reference) = map.get("$ref").and_then(Value::as_str) {
                        let name = reference.trim_start_matches("#/components/schemas/");
                        assert!(schemas.contains_key(name), "{reference} does not exist");
                    }
                    map.values().for_each(|child| walk(child, schemas));
                }
                Value::Array(items) => items.iter().for_each(|item| walk(item, schemas)),
                _ => {}
            }
        }
        let document = document();
        let schemas = document["components"]["schemas"]
            .as_object()
            .expect("schemas");
        walk(&document, schemas);
    }

    #[test]
    fn an_undeclared_problem_code_becomes_internal() {
        let declared = DeclaredCodes::from_document(&json!({
            "paths": {
                "/v1/info": {
                    "get": {
                        "responses": {
                            "500": {
                                "description": "`INTERNAL`",
                                "content": {"application/problem+json": {"schema": {}}}
                            }
                        }
                    }
                }
            }
        }));
        assert_eq!(
            declared.enforce("GET", "/v1/info", 404, "NOT_FOUND"),
            Enforcement::Internal
        );
    }

    #[test]
    fn a_declared_problem_code_is_kept() {
        let declared = DeclaredCodes::from_document(&json!({
            "paths": {
                "/v1/info": {
                    "get": {
                        "responses": {
                            "500": {
                                "description": "`INTERNAL`",
                                "content": {"application/problem+json": {"schema": {}}}
                            }
                        }
                    }
                }
            }
        }));
        assert_eq!(
            declared.enforce("GET", "/v1/info", 500, "INTERNAL"),
            Enforcement::Keep
        );
    }

    #[test]
    fn method_not_allowed_and_route_not_found_are_not_rewritten() {
        let declared = DeclaredCodes::from_document(&json!({
            "paths": {
                "/v1/info": {
                    "get": {
                        "responses": {
                            "500": {
                                "description": "`INTERNAL`",
                                "content": {"application/problem+json": {"schema": {}}}
                            }
                        }
                    }
                }
            }
        }));
        assert_eq!(
            declared.enforce("GET", "/v1/info", 405, "METHOD_NOT_ALLOWED"),
            Enforcement::Keep
        );
        assert_eq!(
            declared.enforce("GET", "/no/such", 404, "ROUTE_NOT_FOUND"),
            Enforcement::Keep
        );
    }

    #[test]
    fn protocol_marker_covers_the_schema_and_each_nested_inline_schema() {
        let mut document = protocol_fixture();
        mark_protocol_objects(&mut document);
        let block = &document["components"]["schemas"]["CombinedBlockHeader"];
        assert_eq!(block["x-irys-protocol-object"], json!(true));
        assert_eq!(
            block["properties"]["poa"]["x-irys-protocol-object"],
            json!(true),
            "the lint exempts only the object that carries the marker"
        );
        assert_eq!(
            block["properties"]["poa"]["properties"]["partitionHash"]["x-irys-protocol-object"],
            json!(true),
            "a nested scalar schema needs its own marker"
        );
        assert!(
            document["components"]["schemas"]["DecimalString"]
                .get("x-irys-protocol-object")
                .is_none()
        );
    }

    #[test]
    fn optional_http_fields_omit_null_in_the_document() {
        let document = document();
        let next_cursor =
            &document["components"]["schemas"]["BlocksPage"]["properties"]["nextCursor"];
        assert!(
            !next_cursor.to_string().contains("null"),
            "an omitted cursor is not null: {next_cursor}"
        );
        let detail = &document["components"]["schemas"]["Problem_NodeCode"]["properties"]["detail"];
        assert!(
            !detail.to_string().contains("null"),
            "an omitted problem detail is not null: {detail}"
        );
        let difficulty = &document["components"]["schemas"]["MiningVdfLimiterInfo"]["properties"]["vdfDifficulty"];
        assert!(
            difficulty.get("oneOf").is_none() && !difficulty.to_string().contains("null"),
            "an omitted difficulty collapses off oneOf: {difficulty}"
        );
    }

    #[test]
    fn protocol_nulls_and_wide_integers_stay_and_carry_the_marker() {
        let document = document();
        let chunk = &document["components"]["schemas"]["CombinedBlockHeader"]["properties"]["poa"]
            ["properties"]["chunk"];
        assert_eq!(chunk["x-irys-protocol-object"], json!(true));
        assert!(
            chunk["type"]
                .as_array()
                .is_some_and(|kinds| kinds.iter().any(|kind| kind == "null")),
            "a canonical proof chunk stays nullable: {chunk}"
        );
        let data_size =
            &document["components"]["schemas"]["ChunkFormat"]["oneOf"][1]["properties"]["dataSize"];
        assert_eq!(data_size["format"], json!("int64"));
        assert_eq!(data_size["x-irys-protocol-object"], json!(true));
        let unpacked =
            &document["components"]["schemas"]["ChunkFormat"]["oneOf"][0]["properties"]["type"];
        assert_eq!(unpacked["enum"], json!(["unpacked"]));
        assert_eq!(unpacked["x-irys-protocol-object"], json!(true));
    }

    #[test]
    fn a_protocol_fee_keeps_null_without_a_one_of() {
        let document = document();
        let perm_fee =
            &document["components"]["schemas"]["DataTransactionRequest"]["properties"]["permFee"];
        assert!(
            perm_fee.get("oneOf").is_none(),
            "a request oneOf is not a closed body: {perm_fee}"
        );
        assert!(
            perm_fee["type"]
                .as_array()
                .is_some_and(|kinds| kinds.iter().any(|kind| kind == "null")),
            "canonical JSON sends permFee null: {perm_fee}"
        );
        assert_eq!(perm_fee["pattern"], json!("^[0-9]+$"));
        assert_eq!(perm_fee["x-irys-protocol-object"], json!(true));
    }

    #[test]
    fn commitment_request_variants_reject_unknown_members() {
        let document = document();
        let variants = document["components"]["schemas"]["CommitmentTypeRequest"]["oneOf"]
            .as_array()
            .expect("commitment oneOf");
        assert!(!variants.is_empty());
        for variant in variants {
            assert_eq!(
                variant["additionalProperties"],
                json!(false),
                "unknown commitment members are rejected: {variant}"
            );
        }
    }

    #[test]
    fn execution_rpc_request_is_a_closed_call_or_batch() {
        let document = document();
        let schema = &document["paths"]["/v1/execution-rpc"]["post"]["requestBody"]["content"]["application/json"]
            ["schema"];
        let variants = schema["oneOf"].as_array().expect("oneOf");
        assert_eq!(variants.len(), 2);
        assert_eq!(variants[0]["type"], json!("object"));
        assert_eq!(variants[0]["additionalProperties"], json!(false));
        assert_eq!(variants[1]["type"], json!("array"));
        assert_eq!(variants[1]["minItems"], json!(1));
        assert_eq!(variants[1]["additionalProperties"], json!(false));
        assert_eq!(variants[1]["items"]["additionalProperties"], json!(false));
    }

    #[test]
    fn every_path_placeholder_is_a_declared_parameter() {
        let document = document();
        let paths = document["paths"].as_object().expect("paths");
        let mut seen = 0_u32;
        for (path, item) in paths {
            let Some(item) = item.as_object() else {
                continue;
            };
            let mut placeholders = Vec::new();
            let mut rest = path.as_str();
            while let Some(start) = rest.find('{') {
                rest = &rest[start + 1..];
                let end = rest.find('}').expect("placeholder is closed");
                placeholders.push(&rest[..end]);
                rest = &rest[end + 1..];
            }
            if placeholders.is_empty() {
                continue;
            }
            seen += 1;
            for (method, operation) in item {
                if method.starts_with('x') || method == "parameters" || method == "summary" {
                    continue;
                }
                let declared: BTreeSet<&str> = operation
                    .get("parameters")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter(|parameter| parameter.get("in").and_then(Value::as_str) == Some("path"))
                    .filter_map(|parameter| parameter.get("name").and_then(Value::as_str))
                    .collect();
                for name in &placeholders {
                    assert!(
                        declared.contains(name),
                        "{method} {path} does not declare path parameter {name}"
                    );
                }
            }
        }
        assert!(seen > 0, "the document has no path parameters");
        let parameters = document["paths"]["/v1/balances/{address}"]["get"]["parameters"]
            .as_array()
            .expect("balance parameters");
        assert!(
            parameters
                .iter()
                .any(|parameter| { parameter["name"] == "block" && parameter["in"] == "query" }),
            "the balance query is part of the document"
        );
    }

    #[test]
    fn every_public_integer_is_int32() {
        let document = document();
        let mut offenders = Vec::new();
        collect_wide_integers(&document, "", &mut offenders);
        assert!(
            offenders.is_empty(),
            "integers outside a protocol object are int32: {offenders:?}"
        );
    }

    #[test]
    fn every_public_string_enum_is_screaming_snake() {
        let document = document();
        let mut offenders = Vec::new();
        collect_enum_spellings(&document, "", &mut offenders);
        assert!(
            offenders.is_empty(),
            "string enum values outside a protocol object are SCREAMING_SNAKE_CASE: {offenders:?}"
        );
    }

    fn collect_enum_spellings(value: &Value, path: &str, offenders: &mut Vec<String>) {
        match value {
            Value::Object(map) => {
                let marked = map.get("x-irys-protocol-object") == Some(&json!(true))
                    || map.get("x-irys-external-identifier") == Some(&json!(true));
                if !marked
                    && map.get("type").and_then(Value::as_str) == Some("string")
                    && let Some(entries) = map.get("enum").and_then(Value::as_array)
                {
                    for entry in entries {
                        let Some(text) = entry.as_str() else {
                            continue;
                        };
                        if !screaming_snake(text) {
                            offenders.push(format!("{path}={text}"));
                        }
                    }
                }
                if marked {
                    return;
                }
                for (key, child) in map {
                    collect_enum_spellings(child, &format!("{path}/{key}"), offenders);
                }
            }
            Value::Array(items) => {
                for (index, child) in items.iter().enumerate() {
                    collect_enum_spellings(child, &format!("{path}/{index}"), offenders);
                }
            }
            Value::String(_) | Value::Number(_) | Value::Bool(_) | Value::Null => {}
        }
    }

    fn screaming_snake(text: &str) -> bool {
        let mut chars = text.chars();
        let Some(first) = chars.next() else {
            return false;
        };
        if !first.is_ascii_uppercase() {
            return false;
        }
        let mut underscore = false;
        for char in chars {
            if char == '_' {
                if underscore {
                    return false;
                }
                underscore = true;
                continue;
            }
            if !char.is_ascii_uppercase() && !char.is_ascii_digit() {
                return false;
            }
            underscore = false;
        }
        !underscore
    }

    /// A schema that carries the protocol marker keeps its own integer width.
    /// The marker does not cover a child, so each integer is checked on its own.
    fn collect_wide_integers(value: &Value, path: &str, offenders: &mut Vec<String>) {
        match value {
            Value::Object(map) => {
                let marked = map.get("x-irys-protocol-object") == Some(&json!(true));
                if !marked
                    && map.get("type").and_then(Value::as_str) == Some("integer")
                    && map.get("format").and_then(Value::as_str) != Some("int32")
                {
                    offenders.push(path.to_owned());
                }
                if marked {
                    return;
                }
                for (key, child) in map {
                    collect_wide_integers(child, &format!("{path}/{key}"), offenders);
                }
            }
            Value::Array(items) => {
                for (index, child) in items.iter().enumerate() {
                    collect_wide_integers(child, &format!("{path}/{index}"), offenders);
                }
            }
            Value::String(_) | Value::Number(_) | Value::Bool(_) | Value::Null => {}
        }
    }

    #[test]
    fn problem_examples_deserialize_into_problem_bodies() {
        let document = document();
        let mut seen = 0_u32;
        walk_examples(&document, &mut |example| {
            seen += 1;
            let problem: Problem<NodeCode> = serde_json::from_value(example.clone())
                .unwrap_or_else(|error| panic!("example does not deserialize: {error}: {example}"));
            if problem.code == NodeCode::InsufficientBalance {
                let required = example.get("requiredAmount").and_then(Value::as_str);
                let balance = example.get("balance").and_then(Value::as_str);
                assert!(
                    required.is_some_and(decimal_string),
                    "INSUFFICIENT_BALANCE example needs requiredAmount"
                );
                assert!(
                    balance.is_some_and(decimal_string),
                    "INSUFFICIENT_BALANCE example needs balance"
                );
            }
            let _ = problem.trace_id;
        });
        assert!(seen > 0, "the document has no examples to check");
    }

    fn decimal_string(text: &str) -> bool {
        !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
    }

    fn walk_examples(value: &Value, visit: &mut dyn FnMut(&Value)) {
        match value {
            Value::Object(map) => {
                if let Some(Value::Object(examples)) = map.get("examples") {
                    for example in examples.values() {
                        if let Some(body) = example.get("value") {
                            visit(body);
                        }
                    }
                }
                for child in map.values() {
                    walk_examples(child, visit);
                }
            }
            Value::Array(items) => {
                for item in items {
                    walk_examples(item, visit);
                }
            }
            _ => {}
        }
    }

    #[test]
    fn amounts_and_identifiers_and_times_use_the_wire_patterns() {
        let document = document();
        let schemas = document
            .pointer("/components/schemas")
            .and_then(Value::as_object)
            .expect("components.schemas");
        assert_eq!(
            schemas["DecimalString"]["pattern"],
            json!("^[0-9]+$"),
            "heights, offsets, sizes and amounts are decimal strings"
        );
        assert_eq!(schemas["H256"]["pattern"], json!("^[1-9A-HJ-NP-Za-km-z]+$"));
        assert_eq!(schemas["DateTimeString"]["format"], json!("date-time"));
        for (schema, field) in [
            ("PromotionStatus", "promotionHeight"),
            ("IngressStatus", "promotionHeight"),
            ("TxOffset", "dataStartOffset"),
        ] {
            let property = &schemas[schema]["properties"][field];
            let text = property.to_string();
            assert!(
                text.contains("DecimalString"),
                "{schema}.{field} is a decimal string on the wire: {text}"
            );
            assert!(
                !text.contains("int64") && !text.contains("\"integer\""),
                "{schema}.{field} is not a JSON integer: {text}"
            );
        }
    }

    #[test]
    fn probes_are_not_policed_and_head_is_absent() {
        let operations = catalog_operations();
        assert!(operations.contains(&("GET".to_owned(), "/health".to_owned())));
        assert!(operations.contains(&("GET".to_owned(), "/readyz".to_owned())));
        assert!(operations.iter().all(|(method, _)| method != "HEAD"));
        assert!(Method::Head.as_str() == "HEAD");
    }

    #[test]
    fn each_problem_response_closes_the_code_enum() {
        let document = document();
        let mut seen = 0_u32;
        let paths = document["paths"].as_object().expect("paths");
        for (path, item) in paths {
            let Some(item) = item.as_object() else {
                continue;
            };
            for (method, operation) in item {
                if method.starts_with('x') || method == "parameters" {
                    continue;
                }
                let Some(responses) = operation.get("responses").and_then(Value::as_object) else {
                    continue;
                };
                for (status, response) in responses {
                    let Some(media) = response
                        .get("content")
                        .and_then(|content| content.get("application/problem+json"))
                    else {
                        continue;
                    };
                    seen += 1;
                    let status_code: u16 = status.parse().expect("status");
                    let description = response
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let expected = codes_for_status(description, status_code);
                    assert!(
                        !expected.is_empty(),
                        "{method} {path} {status} names no code of that status"
                    );
                    let actual = code_enum(&media["schema"]);
                    assert_eq!(
                        actual, expected,
                        "{method} {path} {status} code enum must be the codes named for that status"
                    );
                }
            }
        }
        assert!(seen > 0, "the document has no problem responses");
    }

    fn code_enum(schema: &Value) -> BTreeSet<String> {
        let mut codes = BTreeSet::new();
        fn walk(schema: &Value, codes: &mut BTreeSet<String>) {
            if let Some(list) = schema
                .pointer("/properties/code/enum")
                .and_then(Value::as_array)
            {
                codes.extend(
                    list.iter()
                        .filter_map(|item| item.as_str().map(str::to_owned)),
                );
            }
            for key in ["allOf", "oneOf", "anyOf"] {
                if let Some(items) = schema.get(key).and_then(Value::as_array) {
                    for item in items {
                        walk(item, codes);
                    }
                }
            }
        }
        walk(schema, &mut codes);
        codes
    }

    #[test]
    fn the_block_header_marks_each_nested_inline_object() {
        let document = document();
        let block = &document["components"]["schemas"]["CombinedBlockHeader"];
        assert_eq!(block["x-irys-protocol-object"], json!(true));
        assert_eq!(
            block["properties"]["poa"]["x-irys-protocol-object"],
            json!(true)
        );
        assert_eq!(
            block["properties"]["vdfLimiterInfo"]["x-irys-protocol-object"],
            json!(true)
        );
        assert!(
            document["components"]["schemas"]["DecimalString"]
                .get("x-irys-protocol-object")
                .is_none()
        );
    }

    #[test]
    fn the_document_version_is_the_node_version() {
        let document = document();
        assert_eq!(document["openapi"], json!("3.1.0"));
        assert_eq!(
            document["info"]["version"],
            json!(irys_types::get_version().to_string())
        );
        assert_eq!(
            document["paths"]["/v1/execution-rpc"]["post"]["x-irys-passthrough"],
            json!(true)
        );
        let declared = DeclaredCodes::from_document(&document);
        assert_eq!(
            declared.enforce("POST", "/v1/execution-rpc", 500, "INTERNAL"),
            Enforcement::Keep,
            "a passthrough operation is not policed"
        );
    }

    #[test]
    fn the_snapshot_matches_the_served_document() {
        let path = snapshot_path();
        let text = canonical_text(&document());
        if std::env::var_os("UPDATE_SNAPSHOTS").is_some() {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("snapshot directory");
            }
            std::fs::write(&path, &text).expect("write snapshot");
        }
        let saved = std::fs::read_to_string(&path).unwrap_or_default();
        assert_eq!(
            saved, text,
            "the snapshot differs; regenerate with UPDATE_SNAPSHOTS=1"
        );
    }

    fn snapshot_path() -> std::path::PathBuf {
        let manifest = std::env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR");
        std::path::PathBuf::from(manifest).join("openapi/openapi.json")
    }
}
