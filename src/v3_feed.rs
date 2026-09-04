use std::time::{Duration, Instant};

use alloy_primitives::{Address, B256};
use anyhow::{Context, Result, anyhow, bail};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{sync::mpsc, time::sleep};
use tokio_tungstenite::{connect_async, tungstenite::Message};

#[derive(Clone, Debug)]
pub struct PreconfirmedLog {
    pub received_at: Instant,
    pub address: Address,
    pub topics: Vec<B256>,
    pub data: Vec<u8>,
    pub block_number: u64,
    pub transaction_hash: B256,
    pub transaction_index: u64,
    pub log_index: u64,
}

#[derive(Clone, Debug)]
pub struct ShadowTransaction {
    pub received_at: Instant,
    pub hash: B256,
    pub block_number: u64,
    pub transaction_index: u64,
    pub succeeded: bool,
    pub max_fee_per_gas: u128,
    pub max_priority_fee_per_gas: u128,
    pub logs: Vec<PreconfirmedLog>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FeedSource {
    PrimaryLogs,
    ShadowTransactions,
}

#[derive(Clone, Debug)]
pub enum FeedStatus {
    Connected(FeedSource),
    Disconnected(FeedSource, String),
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawLog {
    address: Address,
    #[serde(default)]
    topics: Vec<B256>,
    data: String,
    block_number: Option<String>,
    transaction_hash: Option<B256>,
    transaction_index: Option<String>,
    log_index: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawShadowTransaction {
    hash: B256,
    block_number: String,
    transaction_index: String,
    status: String,
    #[serde(default)]
    max_fee_per_gas: Option<String>,
    #[serde(default)]
    max_priority_fee_per_gas: Option<String>,
    #[serde(default)]
    logs: Vec<RawLog>,
}

pub async fn run_pending_logs(
    url: String,
    reconnect_initial: Duration,
    addresses: Vec<Address>,
    topics: Vec<B256>,
    sender: mpsc::Sender<PreconfirmedLog>,
    status: mpsc::Sender<FeedStatus>,
) -> Result<()> {
    if addresses.is_empty() || topics.is_empty() {
        bail!("pendingLogs requires non-empty address and topic filters");
    }
    let params = json!([
        "pendingLogs",
        {
            "address": addresses,
            "topics": [topics],
        }
    ]);
    reconnect_loop(
        url,
        reconnect_initial,
        params,
        FeedSource::PrimaryLogs,
        status,
        move |value, received_at| {
            let parsed = decode_pending_log(value, received_at)?;
            match sender.try_send(parsed) {
                Ok(()) => Ok(()),
                Err(mpsc::error::TrySendError::Full(_)) => {
                    bail!("V3 primary log queue overflowed; feed must resynchronize")
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    Err(anyhow!("V3 primary log receiver stopped"))
                }
            }
        },
    )
    .await
}

pub async fn run_shadow_transactions(
    url: String,
    reconnect_initial: Duration,
    sender: mpsc::Sender<ShadowTransaction>,
    status: mpsc::Sender<FeedStatus>,
) -> Result<()> {
    reconnect_loop(
        url,
        reconnect_initial,
        json!(["newFlashblockTransactions", true]),
        FeedSource::ShadowTransactions,
        status,
        move |value, received_at| {
            let transaction = decode_shadow_transaction(value, received_at)?;
            match sender.try_send(transaction) {
                Ok(()) => Ok(()),
                Err(mpsc::error::TrySendError::Full(_)) => {
                    bail!("V3 atomic transaction queue overflowed; feed must resynchronize")
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    Err(anyhow!("V3 shadow receiver stopped"))
                }
            }
        },
    )
    .await
}

/// Decode one `pendingLogs` result. Kept separate from WebSocket I/O so feed
/// fixtures and hot-path benchmarks exercise the exact production parser.
pub fn decode_pending_log(value: Value, received_at: Instant) -> Result<PreconfirmedLog> {
    let raw: RawLog = serde_json::from_value(value)?;
    parse_log(raw, received_at, None)
}

/// Decode one `newFlashblockTransactions(true)` result used as a correctness
/// shadow. Logs inherit transaction identity fields when the provider omits
/// them, but every log must retain its own `logIndex` ordering cursor.
pub fn decode_shadow_transaction(value: Value, received_at: Instant) -> Result<ShadowTransaction> {
    let raw: RawShadowTransaction = serde_json::from_value(value)?;
    let block_number = parse_quantity_u64(&raw.block_number)?;
    let transaction_index = parse_quantity_u64(&raw.transaction_index)?;
    let succeeded = parse_quantity_u64(&raw.status)? == 1;
    let mut logs = Vec::with_capacity(raw.logs.len());
    for log in raw.logs {
        logs.push(parse_log(
            log,
            received_at,
            Some((raw.hash, block_number, transaction_index)),
        )?);
    }
    Ok(ShadowTransaction {
        received_at,
        hash: raw.hash,
        block_number,
        transaction_index,
        succeeded,
        max_fee_per_gas: raw
            .max_fee_per_gas
            .as_deref()
            .map(parse_quantity_u128)
            .transpose()?
            .unwrap_or_default(),
        max_priority_fee_per_gas: raw
            .max_priority_fee_per_gas
            .as_deref()
            .map(parse_quantity_u128)
            .transpose()?
            .unwrap_or_default(),
        logs,
    })
}

async fn reconnect_loop<F>(
    url: String,
    reconnect_initial: Duration,
    subscription_params: Value,
    source: FeedSource,
    status: mpsc::Sender<FeedStatus>,
    mut handle: F,
) -> Result<()>
where
    F: FnMut(Value, Instant) -> Result<()>,
{
    let mut reconnect = reconnect_initial;
    loop {
        match consume(&url, &subscription_params, source, &status, &mut handle).await {
            Ok(()) => return Ok(()),
            Err(error) => {
                // Preserve the complete anyhow context chain. A top-level
                // `connect Base V3 feed ...` message alone hides whether the
                // provider rejected the WebSocket upgrade, TLS failed, or the
                // subscription itself was rate-limited.
                let message = format!("{error:#}");
                let _ = status.send(FeedStatus::Disconnected(source, message)).await;
                sleep(reconnect).await;
                reconnect = reconnect.saturating_mul(2).min(Duration::from_secs(5));
            }
        }
    }
}

async fn consume<F>(
    url: &str,
    subscription_params: &Value,
    source: FeedSource,
    status: &mpsc::Sender<FeedStatus>,
    handle: &mut F,
) -> Result<()>
where
    F: FnMut(Value, Instant) -> Result<()>,
{
    let (mut socket, _) = connect_async(url)
        .await
        .with_context(|| format!("connect Base V3 feed {url}"))?;
    socket
        .send(Message::Text(
            json!({
                "jsonrpc":"2.0",
                "id":1,
                "method":"eth_subscribe",
                "params":subscription_params,
            })
            .to_string()
            .into(),
        ))
        .await?;
    loop {
        let message = socket
            .next()
            .await
            .context("Base V3 feed ended before subscription acknowledgement")??;
        match message {
            Message::Ping(payload) => socket.send(Message::Pong(payload)).await?,
            Message::Pong(_) => {}
            Message::Close(_) => bail!("Base V3 feed closed before subscription acknowledgement"),
            Message::Text(text) => {
                if parse_subscription_ack(&text, handle)? {
                    break;
                }
            }
            Message::Binary(bytes) => {
                let text = String::from_utf8(bytes.to_vec())?;
                if parse_subscription_ack(&text, handle)? {
                    break;
                }
            }
            _ => {}
        }
    }
    status
        .send(FeedStatus::Connected(source))
        .await
        .map_err(|_| anyhow!("V3 feed status receiver stopped"))?;

    while let Some(message) = socket.next().await {
        let message = message?;
        match message {
            Message::Ping(payload) => {
                socket.send(Message::Pong(payload)).await?;
                continue;
            }
            Message::Pong(_) => continue,
            Message::Close(_) => bail!("Base V3 feed socket closed"),
            Message::Text(text) => parse_notification(&text, handle)?,
            Message::Binary(bytes) => {
                let text = String::from_utf8(bytes.to_vec())?;
                parse_notification(&text, handle)?;
            }
            _ => {}
        }
    }
    bail!("Base V3 feed ended")
}

fn parse_subscription_ack<F>(text: &str, handle: &mut F) -> Result<bool>
where
    F: FnMut(Value, Instant) -> Result<()>,
{
    let value: Value = serde_json::from_str(text)?;
    if let Some(error) = value.get("error") {
        bail!("Base V3 subscription error: {error}");
    }
    if value.get("id") == Some(&Value::from(1)) {
        let subscription = value
            .get("result")
            .and_then(Value::as_str)
            .filter(|value| value.starts_with("0x") && value.len() > 2)
            .context("Base V3 subscription acknowledgement has no valid subscription ID")?;
        tracing::debug!(%subscription, "Base V3 subscription acknowledged");
        return Ok(true);
    }
    parse_notification(text, handle)?;
    Ok(false)
}

fn parse_notification<F>(text: &str, handle: &mut F) -> Result<()>
where
    F: FnMut(Value, Instant) -> Result<()>,
{
    let received_at = Instant::now();
    let value: Value = serde_json::from_str(text)?;
    if let Some(error) = value.get("error") {
        bail!("Base V3 subscription error: {error}");
    }
    let Some(result) = value.pointer("/params/result") else {
        return Ok(());
    };
    handle(result.clone(), received_at)
}

fn parse_log(
    raw: RawLog,
    received_at: Instant,
    parent: Option<(B256, u64, u64)>,
) -> Result<PreconfirmedLog> {
    let (parent_hash, parent_block, parent_index) = parent.unwrap_or_default();
    Ok(PreconfirmedLog {
        received_at,
        address: raw.address,
        topics: raw.topics,
        data: decode_hex_data(&raw.data)?,
        block_number: raw
            .block_number
            .as_deref()
            .map(parse_quantity_u64)
            .transpose()?
            .unwrap_or(parent_block),
        transaction_hash: raw.transaction_hash.unwrap_or(parent_hash),
        transaction_index: raw
            .transaction_index
            .as_deref()
            .map(parse_quantity_u64)
            .transpose()?
            .unwrap_or(parent_index),
        log_index: raw
            .log_index
            .as_deref()
            .map(parse_quantity_u64)
            .transpose()?
            .context("preconfirmed log is missing logIndex")?,
    })
}

fn parse_quantity_u64(value: &str) -> Result<u64> {
    let clean = value.strip_prefix("0x").unwrap_or(value);
    u64::from_str_radix(clean, 16).with_context(|| format!("invalid hex quantity {value}"))
}

fn parse_quantity_u128(value: &str) -> Result<u128> {
    let clean = value.strip_prefix("0x").unwrap_or(value);
    u128::from_str_radix(clean, 16).with_context(|| format!("invalid hex quantity {value}"))
}

fn decode_hex_data(value: &str) -> Result<Vec<u8>> {
    hex::decode(value.strip_prefix("0x").unwrap_or(value)).context("invalid event data hex")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_primary_pending_log_notification() {
        let address = Address::with_last_byte(1);
        let hash = B256::with_last_byte(2);
        let topic = B256::with_last_byte(3);
        let input = json!({
            "jsonrpc":"2.0",
            "method":"eth_subscription",
            "params":{"result":{
                "address":address,
                "topics":[topic],
                "data":"0x1234",
                "blockNumber":"0xa",
                "transactionHash":hash,
                "transactionIndex":"0x2",
                "logIndex":"0x3"
            }}
        });
        let mut parsed = None;
        parse_notification(&input.to_string(), &mut |value, received_at| {
            parsed = Some(decode_pending_log(value, received_at)?);
            Ok(())
        })
        .unwrap();
        let parsed = parsed.unwrap();
        assert_eq!(parsed.address, address);
        assert_eq!(parsed.block_number, 10);
        assert_eq!(parsed.data, [0x12, 0x34]);
    }

    #[test]
    fn subscription_confirmation_is_ignored() {
        let mut called = false;
        parse_notification(r#"{"jsonrpc":"2.0","id":1,"result":"0x1"}"#, &mut |_, _| {
            called = true;
            Ok(())
        })
        .unwrap();
        assert!(!called);
    }

    #[test]
    fn connected_state_requires_valid_subscription_ack() {
        let mut called = false;
        assert!(
            parse_subscription_ack(
                r#"{"jsonrpc":"2.0","id":1,"result":"0xfeed"}"#,
                &mut |_, _| {
                    called = true;
                    Ok(())
                },
            )
            .unwrap()
        );
        assert!(!called);
        assert!(
            parse_subscription_ack(
                r#"{"jsonrpc":"2.0","id":1,"result":""}"#,
                &mut |_, _| Ok(()),
            )
            .is_err()
        );
    }

    #[test]
    fn shadow_marks_reverted_transaction_and_inherits_identity() {
        let address = Address::with_last_byte(1);
        let hash = B256::with_last_byte(2);
        let topic = B256::with_last_byte(3);
        let parsed = decode_shadow_transaction(
            json!({
                "hash":hash,
                "blockNumber":"0xa",
                "transactionIndex":"0x2",
                "status":"0x0",
                "maxFeePerGas":"0x64",
                "maxPriorityFeePerGas":"0x7",
                "logs":[{
                    "address":address,
                    "topics":[topic],
                    "data":"0x1234",
                    "logIndex":"0x3"
                }]
            }),
            Instant::now(),
        )
        .unwrap();
        assert!(!parsed.succeeded);
        assert_eq!(parsed.hash, hash);
        assert_eq!(parsed.max_fee_per_gas, 100);
        assert_eq!(parsed.max_priority_fee_per_gas, 7);
        assert_eq!(parsed.logs[0].transaction_hash, hash);
        assert_eq!(parsed.logs[0].block_number, 10);
        assert_eq!(parsed.logs[0].transaction_index, 2);
    }

    #[test]
    fn rejects_log_without_stable_log_index() {
        let value = json!({
            "address":Address::with_last_byte(1),
            "topics":[],
            "data":"0x",
            "blockNumber":"0xa",
            "transactionHash":B256::with_last_byte(2),
            "transactionIndex":"0x2"
        });
        assert!(decode_pending_log(value, Instant::now()).is_err());
    }
}
