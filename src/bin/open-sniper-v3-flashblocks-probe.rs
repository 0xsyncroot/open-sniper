use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::time::{sleep, timeout};
use tokio_tungstenite::{connect_async, tungstenite::Message};

#[tokio::main]
async fn main() -> Result<()> {
    let url = std::env::var("V3_SHADOW_FEED")
        .or_else(|_| std::env::var("V3_FEED"))
        .context("V3_SHADOW_FEED must be a provider WSS with newFlashblocks support")?;
    let duration = Duration::from_secs(
        std::env::var("V3_WATCH_SECONDS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(15),
    );
    let started = Instant::now();
    let (mut socket, _) = timeout(Duration::from_secs(5), connect_async(&url))
        .await
        .context("WebSocket connect timeout")?
        .context("connect Flashblocks WebSocket")?;
    socket
        .send(Message::Text(
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "eth_subscribe",
                "params": ["newFlashblocks"]
            })
            .to_string()
            .into(),
        ))
        .await
        .context("send newFlashblocks subscription")?;

    println!("Base newFlashblocks structure probe");
    println!("endpoint: {}", redact_endpoint(&url));
    println!("duration: {}s", duration.as_secs());

    let deadline = sleep(duration);
    tokio::pin!(deadline);
    let mut ack_at = None;
    let mut first_event_at = None;
    let mut last_event_at = None;
    let mut max_gap = Duration::ZERO;
    let mut blocks = BTreeSet::new();
    let mut updates_per_block = BTreeMap::<u64, u64>::new();
    let mut event_count = 0_u64;
    let mut first_cursor = None;
    let mut last_cursor = None;
    let mut provider_schema = None;
    let mut rpc_errors = Vec::new();

    loop {
        tokio::select! {
            () = &mut deadline => break,
            message = socket.next() => {
                let Some(message) = message else {
                    bail!("newFlashblocks socket closed before probe deadline");
                };
                let message = message.context("read newFlashblocks message")?;
                let Message::Text(text) = message else {
                    continue;
                };
                let value: Value = serde_json::from_str(&text)
                    .context("decode newFlashblocks JSON")?;
                if value.get("id").and_then(Value::as_u64) == Some(1) {
                    if let Some(error) = value.get("error") {
                        rpc_errors.push(error.to_string());
                    } else if value.get("result").and_then(Value::as_str).is_some() {
                        ack_at.get_or_insert_with(Instant::now);
                    }
                    continue;
                }
                let Some(result) = value.pointer("/params/result") else {
                    continue;
                };
                let (block_number, index, schema) =
                    if let Some(index) = result.get("index").and_then(parse_quantity) {
                        let block_number = result
                            .pointer("/metadata/block_number")
                            .and_then(parse_quantity)
                            .or_else(|| {
                                result.pointer("/base/block_number").and_then(parse_quantity)
                            })
                            .context("newFlashblocks event has no valid block number")?;
                        (block_number, index, "flashblock_object")
                    } else if let Some(block_number) =
                        result.get("number").and_then(parse_quantity)
                    {
                        let observed_update = updates_per_block.entry(block_number).or_default();
                        let index = *observed_update;
                        *observed_update = observed_update.saturating_add(1);
                        (block_number, index, "alchemy_accumulated_block")
                    } else {
                        bail!(
                            "newFlashblocks event has no usable cursor; provider shape: {}",
                            describe_shape(result)
                        );
                    };
                provider_schema.get_or_insert(schema);
                let now = Instant::now();
                first_event_at.get_or_insert(now);
                if let Some(previous) = last_event_at.replace(now) {
                    max_gap = max_gap.max(now.saturating_duration_since(previous));
                }
                let cursor = (block_number, index);
                first_cursor.get_or_insert(cursor);
                last_cursor = Some(cursor);
                blocks.insert(block_number);
                event_count = event_count.saturating_add(1);
            }
        }
    }

    println!("subscription_ack_ms: {}", elapsed_ms(ack_at, started));
    println!("first_event_ms: {}", elapsed_ms(first_event_at, started));
    println!("flashblock_events: {event_count}");
    println!("distinct_l2_blocks: {}", blocks.len());
    println!("provider_schema: {}", provider_schema.unwrap_or("none"));
    println!("first_cursor: {}", format_cursor(first_cursor));
    println!("last_cursor: {}", format_cursor(last_cursor));
    println!("max_inter_event_gap_ms: {}", max_gap.as_millis());
    println!("rpc_errors: {}", rpc_errors.len());
    for error in rpc_errors {
        println!("feed_error: {error}");
    }
    Ok(())
}

fn parse_quantity(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| {
        value
            .as_str()
            .and_then(|value| value.strip_prefix("0x"))
            .and_then(|value| u64::from_str_radix(value, 16).ok())
    })
}

fn describe_shape(value: &Value) -> String {
    match value {
        Value::Object(object) => {
            format!(
                "object keys=[{}]",
                object.keys().cloned().collect::<Vec<_>>().join(",")
            )
        }
        Value::Array(values) => format!(
            "array len={} first={}",
            values.len(),
            values
                .first()
                .map(describe_shape)
                .unwrap_or_else(|| "empty".into())
        ),
        Value::String(_) => "string".into(),
        Value::Number(_) => "number".into(),
        Value::Bool(_) => "boolean".into(),
        Value::Null => "null".into(),
    }
}

fn elapsed_ms(at: Option<Instant>, started: Instant) -> String {
    at.map(|at| {
        at.saturating_duration_since(started)
            .as_millis()
            .to_string()
    })
    .unwrap_or_else(|| "none".into())
}

fn format_cursor(cursor: Option<(u64, u64)>) -> String {
    cursor
        .map(|(block, index)| format!("block={block},index_or_observed_update={index}"))
        .unwrap_or_else(|| "none".into())
}

fn redact_endpoint(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return "<redacted>".into();
    };
    let mut parts = rest.split('/');
    let Some(host) = parts.next() else {
        return "<redacted>".into();
    };
    match parts.next() {
        Some(path) => format!("{scheme}://{host}/{path}/<redacted>"),
        None => format!("{scheme}://{host}"),
    }
}
