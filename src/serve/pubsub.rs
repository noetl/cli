//! `format: pubsub_push`: a route that receives Google Cloud Pub/Sub push
//! deliveries.
//!
//! ```yaml
//!     webhook:
//!       path: orders/events
//!       format: pubsub_push
//!       auth:
//!         kind: google_oidc
//!         service_accounts: [orders-push@PROJECT.iam.gserviceaccount.com]
//!       input_schema:                   # checks the decoded message data (`$` is message.data)
//!         type: object
//!         properties:
//!           order_id: { type: string }
//!         required: [order_id]
//!       pubsub:                         # optional
//!         wrapper: envelope             # envelope (default) | none (a subscription created with --push-no-wrapper)
//!         attribute_headers: [event-type]  # wrapper: none only: request headers to keep as attributes
//! ```
//!
//! **Envelope** (the default push format): the body must be
//! `{"message": {"data", "attributes", "messageId", "publishTime",
//! "orderingKey"}, "subscription", "deliveryAttempt"}`. `message`,
//! `messageId` (or `message_id`), `publishTime` (or `publish_time`, RFC 3339)
//! and `subscription` are required; `data` is base64 (standard alphabet) and
//! may be absent; `attributes` is a map of strings (at most 100, keys up to
//! 256 bytes, values up to 1024). Anything else in the envelope is ignored.
//! A body that is not such an envelope gets `400`.
//!
//! **No wrapper** (`--push-no-wrapper`): the body is the message data itself,
//! with any `Content-Type`. With `--push-no-wrapper-write-metadata` the
//! message id, publish time, subscription and ordering key arrive as
//! `x-goog-pubsub-message-id`, `x-goog-pubsub-publish-time`,
//! `x-goog-pubsub-subscription-name` and `x-goog-pubsub-ordering-key`
//! headers, and each attribute as a header of its own name; only the headers
//! listed in `attribute_headers` become attributes (an attribute cannot be
//! told apart from any other header). Without the metadata there is no
//! message id, so no idempotency key.
//!
//! The data is decoded as JSON when it parses, else kept as a string (UTF-8;
//! other bytes get `400`), then checked against `input_schema` (`422` with
//! the failing locations, as for any route). The schema may have any root
//! type and need not be closed (the data sits under `message.data`, so it
//! cannot reach other workload keys). The playbook gets **typed**,
//! defanged (`{{` → `{ {`) workload values, never template-rendered:
//!
//! | key | value |
//! |---|---|
//! | `workload.message.data` | the decoded data (an object, array, number, string, ... or `null` without data) |
//! | `workload.message.attributes` | the attributes (a map of strings, `{}` without any) |
//! | `workload.message.message_id` | the message id (`null` without wrapper metadata) |
//! | `workload.message.publish_time` | the publish time as sent (`null` without it) |
//! | `workload.message.ordering_key` | the ordering key, when set |
//! | `workload.message.delivery_attempt` | the delivery attempt, when the subscription has a dead-letter topic |
//! | `workload.subscription` | the subscription name (`null` without it) |
//!
//! `message` and `subscription` replace workload defaults of the same name;
//! nothing else is set by the caller.
//!
//! **Acknowledgement.** Pub/Sub treats `102`, `200`, `201`, `202` and `204`
//! as an ack and anything else as a nack (redelivered with backoff, then to
//! the dead-letter topic if one is set). A finished run answers `204`; a
//! failed run `500`, a timeout `504`, a busy server `503` / `429` (all
//! retried); a malformed envelope `400` and data against the schema `422`
//! (also retried by Pub/Sub, so set a dead-letter topic). A route must be
//! `mode: sync`: a `202` would ack the message before the run.
//!
//! A redelivery that gets `409` (its first run still going) counts as a
//! delivery attempt toward a dead-letter topic's `max_delivery_attempts`:
//! keep the route's `timeout` below the subscription's ack deadline, so a
//! run rarely outlives it.
//!
//! **Idempotency.** Pub/Sub delivers at least once. The route's idempotency
//! key is the message id (scoped by subscription) by default: a redelivery
//! of a message whose run finished gets `200` again (an ack) without a run;
//! one still running gets `409` (a nack, retried later); a failed run
//! releases the key so the redelivery runs. `idempotency: {ttl_secs}` sets
//! how long ids are remembered (default 24 h); `header` and
//! `on_conflict: reject` do not apply. The digest compared on a repeated key
//! covers the message (id, data, attributes, ordering key), not the
//! envelope, which changes between deliveries (`deliveryAttempt`).

use axum::http::HeaderMap;
use base64::Engine;
use serde_json::{json, Map, Value};

/// Pub/Sub's own attribute limits.
const MAX_ATTRIBUTES: usize = 100;
const MAX_ATTRIBUTE_KEY: usize = 256;
const MAX_ATTRIBUTE_VALUE: usize = 1024;
const MAX_ORDERING_KEY: usize = 1024;
const MAX_MESSAGE_ID: usize = 200;
const MAX_SUBSCRIPTION: usize = 512;
const MAX_ATTRIBUTE_HEADERS: usize = 32;

/// `expose.webhook.pubsub.wrapper`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wrapper {
    Envelope,
    None,
}

/// `format: pubsub_push` settings (`expose.webhook.pubsub`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PubsubPush {
    pub wrapper: Wrapper,
    /// `wrapper: none`: request headers (lowercase) kept as attributes.
    pub attribute_headers: Vec<String>,
}

pub fn parse(v: Option<&serde_yaml::Value>) -> Result<PubsubPush, String> {
    let Some(v) = v else {
        return Ok(PubsubPush {
            wrapper: Wrapper::Envelope,
            attribute_headers: vec![],
        });
    };
    let Some(map) = v.as_mapping() else {
        return Err("`expose.webhook.pubsub` must be a mapping".into());
    };
    for k in map.keys() {
        let k = k.as_str().unwrap_or("?");
        if !["wrapper", "attribute_headers"].contains(&k) {
            return Err(format!(
                "`expose.webhook.pubsub.{k}` is not supported (supported: wrapper, attribute_headers)"
            ));
        }
    }
    let wrapper = match v.get("wrapper").map(|w| w.as_str()) {
        None | Some(Some("envelope")) => Wrapper::Envelope,
        Some(Some("none")) => Wrapper::None,
        _ => return Err("`expose.webhook.pubsub.wrapper` must be envelope or none".into()),
    };
    let mut attribute_headers = Vec::new();
    if let Some(list) = v.get("attribute_headers") {
        if wrapper != Wrapper::None {
            return Err("`expose.webhook.pubsub.attribute_headers` applies to wrapper: none only".into());
        }
        let list = list
            .as_sequence()
            .ok_or("`expose.webhook.pubsub.attribute_headers` must be a list of header names")?;
        if list.len() > MAX_ATTRIBUTE_HEADERS {
            return Err(format!(
                "`expose.webhook.pubsub.attribute_headers` lists more than {MAX_ATTRIBUTE_HEADERS} headers"
            ));
        }
        for h in list {
            let h = h
                .as_str()
                .map(|h| h.trim().to_ascii_lowercase())
                .filter(|h| axum::http::HeaderName::from_bytes(h.as_bytes()).is_ok())
                .ok_or("`expose.webhook.pubsub.attribute_headers` entries must be HTTP header names")?;
            if ["authorization", "proxy-authorization", "cookie"].contains(&h.as_str())
                || h.starts_with("x-goog-pubsub-")
            {
                return Err(format!("`expose.webhook.pubsub.attribute_headers` cannot list `{h}`"));
            }
            if !attribute_headers.contains(&h) {
                attribute_headers.push(h);
            }
        }
    }
    Ok(PubsubPush {
        wrapper,
        attribute_headers,
    })
}

/// One push delivery, decoded (not yet defanged).
#[derive(Debug)]
pub struct Delivery {
    /// The decoded message data.
    pub data: Value,
    /// `{message: {...}, subscription}` without `data` (put back by
    /// [`Delivery::into_workload`]).
    message: Map<String, Value>,
    subscription: Option<String>,
    message_id: Option<String>,
    /// SHA-256 input for a repeated key: the message, not the envelope.
    digest_input: Vec<u8>,
}

impl Delivery {
    /// The idempotency key: the message id, scoped by subscription.
    pub fn key(&self) -> Option<String> {
        self.message_id
            .as_ref()
            .map(|id| format!("{}\n{id}", self.subscription.as_deref().unwrap_or("")))
    }

    pub fn digest_input(&self) -> &[u8] {
        &self.digest_input
    }

    /// The workload: `message` (with `data`) and `subscription`.
    pub fn into_workload(self, data: Value) -> Map<String, Value> {
        let mut message = self.message;
        message.insert("data".into(), data);
        let mut w = Map::new();
        w.insert("message".into(), Value::Object(message));
        w.insert(
            "subscription".into(),
            self.subscription.map(Value::String).unwrap_or(Value::Null),
        );
        w
    }
}

/// Decode message data: JSON when it parses, else UTF-8 text.
fn decode_data(bytes: &[u8]) -> Result<Value, String> {
    if bytes.is_empty() {
        return Ok(Value::Null);
    }
    if let Ok(v) = serde_json::from_slice::<Value>(bytes) {
        return Ok(v);
    }
    std::str::from_utf8(bytes)
        .map(|s| Value::String(s.to_string()))
        .map_err(|_| "the message data is neither JSON nor UTF-8 text".to_string())
}

fn str_field<'a>(m: &'a Map<String, Value>, camel: &str, snake: &str) -> Result<Option<&'a str>, String> {
    match m.get(camel).or_else(|| m.get(snake)) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(format!("`message.{camel}` must be a string")),
    }
}

fn check_id(id: &str) -> Result<(), String> {
    if id.is_empty() || id.len() > MAX_MESSAGE_ID || !id.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(format!(
            "the message id must be 1..={MAX_MESSAGE_ID} visible ASCII characters"
        ));
    }
    Ok(())
}

fn check_time(t: &str) -> Result<(), String> {
    chrono::DateTime::parse_from_rfc3339(t)
        .map(|_| ())
        .map_err(|_| "the publish time must be an RFC 3339 timestamp".to_string())
}

fn check_subscription(s: &str) -> Result<(), String> {
    if s.is_empty() || s.len() > MAX_SUBSCRIPTION || !s.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(format!(
            "the subscription must be 1..={MAX_SUBSCRIPTION} visible ASCII characters"
        ));
    }
    Ok(())
}

fn check_attribute(k: &str, v: &str) -> Result<(), String> {
    if k.is_empty() || k.len() > MAX_ATTRIBUTE_KEY || v.len() > MAX_ATTRIBUTE_VALUE {
        return Err(format!(
            "an attribute key must be 1..={MAX_ATTRIBUTE_KEY} bytes and its value at most {MAX_ATTRIBUTE_VALUE}"
        ));
    }
    Ok(())
}

fn digest_input(id: Option<&str>, data: &[u8], attributes: &Map<String, Value>, ordering_key: Option<&str>) -> Vec<u8> {
    // Sorted attributes, whatever the map's own order.
    let sorted: std::collections::BTreeMap<&String, &Value> = attributes.iter().collect();
    let b64 = base64::engine::general_purpose::STANDARD.encode(data);
    serde_json::to_vec(&json!({"id": id, "data": b64, "attributes": sorted, "ordering_key": ordering_key}))
        .unwrap_or_default()
}

/// Parse a wrapped push body. `Err` is a `400` reason.
pub fn from_envelope(body: &[u8]) -> Result<Delivery, String> {
    let parsed: Value = serde_json::from_slice(body).map_err(|_| "the body is not valid JSON".to_string())?;
    let Value::Object(env) = parsed else {
        return Err("the body must be a Pub/Sub push envelope (a JSON object)".into());
    };
    let Some(Value::Object(msg)) = env.get("message") else {
        return Err("the envelope has no `message` object".into());
    };
    let subscription = match env.get("subscription") {
        Some(Value::String(s)) => s.clone(),
        _ => return Err("the envelope has no `subscription` string".into()),
    };
    check_subscription(&subscription)?;
    let id = str_field(msg, "messageId", "message_id")?.ok_or("the message has no `messageId`")?;
    check_id(id)?;
    let publish_time = str_field(msg, "publishTime", "publish_time")?.ok_or("the message has no `publishTime`")?;
    check_time(publish_time)?;
    let raw = match msg.get("data") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::String(s)) => base64::engine::general_purpose::STANDARD
            .decode(s.as_bytes())
            .map_err(|_| "`message.data` is not base64".to_string())?,
        Some(_) => return Err("`message.data` must be a base64 string".into()),
    };
    let attributes = match msg.get("attributes") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(a)) => {
            if a.len() > MAX_ATTRIBUTES {
                return Err(format!("the message has more than {MAX_ATTRIBUTES} attributes"));
            }
            for (k, v) in a {
                let v = v.as_str().ok_or("`message.attributes` values must be strings")?;
                check_attribute(k, v)?;
            }
            a.clone()
        }
        Some(_) => return Err("`message.attributes` must be a map of strings".into()),
    };
    let ordering_key = str_field(msg, "orderingKey", "ordering_key")?.filter(|k| !k.is_empty());
    if ordering_key.is_some_and(|k| k.len() > MAX_ORDERING_KEY) {
        return Err(format!("the ordering key is longer than {MAX_ORDERING_KEY} bytes"));
    }
    let delivery_attempt = match env.get("deliveryAttempt").or_else(|| env.get("delivery_attempt")) {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_u64()
                .filter(|n| *n >= 1)
                .ok_or("`deliveryAttempt` must be a positive integer")?,
        ),
    };
    let data = decode_data(&raw)?;
    let mut message = Map::new();
    message.insert("attributes".into(), Value::Object(attributes.clone()));
    message.insert("message_id".into(), json!(id));
    message.insert("publish_time".into(), json!(publish_time));
    if let Some(k) = ordering_key {
        message.insert("ordering_key".into(), json!(k));
    }
    if let Some(n) = delivery_attempt {
        message.insert("delivery_attempt".into(), json!(n));
    }
    Ok(Delivery {
        data,
        digest_input: digest_input(Some(id), &raw, &attributes, ordering_key),
        message,
        subscription: Some(subscription),
        message_id: Some(id.to_string()),
    })
}

/// A header's value as UTF-8 text (an attribute or ordering key may hold
/// any Unicode), trimmed; `None` when absent or empty.
fn header_str<'h>(headers: &'h HeaderMap, name: &str) -> Result<Option<&'h str>, String> {
    match headers.get(name) {
        None => Ok(None),
        Some(v) => std::str::from_utf8(v.as_bytes())
            .map(|s| Some(s.trim()).filter(|s| !s.is_empty()))
            .map_err(|_| format!("the `{name}` header is not UTF-8")),
    }
}

/// Parse an unwrapped push (`wrapper: none`). `Err` is a `400` reason.
pub fn from_unwrapped(body: &[u8], headers: &HeaderMap, cfg: &PubsubPush) -> Result<Delivery, String> {
    let id = header_str(headers, "x-goog-pubsub-message-id")?;
    if let Some(id) = id {
        check_id(id)?;
    }
    let publish_time = header_str(headers, "x-goog-pubsub-publish-time")?;
    if let Some(t) = publish_time {
        check_time(t)?;
    }
    let subscription = header_str(headers, "x-goog-pubsub-subscription-name")?;
    if let Some(s) = subscription {
        check_subscription(s)?;
    }
    let ordering_key = header_str(headers, "x-goog-pubsub-ordering-key")?;
    if ordering_key.is_some_and(|k| k.len() > MAX_ORDERING_KEY) {
        return Err(format!("the ordering key is longer than {MAX_ORDERING_KEY} bytes"));
    }
    let mut attributes = Map::new();
    for name in &cfg.attribute_headers {
        if let Some(v) = header_str(headers, name)? {
            check_attribute(name, v)?;
            attributes.insert(name.clone(), json!(v));
        }
    }
    let data = decode_data(body)?;
    let mut message = Map::new();
    message.insert("attributes".into(), Value::Object(attributes.clone()));
    message.insert("message_id".into(), json!(id));
    message.insert("publish_time".into(), json!(publish_time));
    if let Some(k) = ordering_key {
        message.insert("ordering_key".into(), json!(k));
    }
    Ok(Delivery {
        data,
        digest_input: digest_input(id, body, &attributes, ordering_key),
        message,
        subscription: subscription.map(str::to_string),
        message_id: id.map(str::to_string),
    })
}
