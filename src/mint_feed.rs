use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::json;
use tokio::{sync::mpsc, time::sleep};
use tokio_tungstenite::{connect_async, tungstenite::Message};

use crate::decoder::{DecodedTx, decode_transaction};

#[derive(Clone, Debug)]
pub struct MintFeedBatch {
    pub received_at: Instant,
    pub decoded_at: Instant,
    /// L2 block number from Flashblocks `metadata.block_number` or `base.block_number`.
    pub block_number: Option<u64>,
    pub transactions: Vec<DecodedTx>,
}

#[derive(Debug, Deserialize)]
struct Notification {
    params: Option<Params>,
    #[serde(default)]
    error: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct Params {
    result: Flashblock,
}

#[derive(Debug, Deserialize)]
struct Flashblock {
    #[serde(default)]
    base: Option<BaseHeader>,
    diff: Diff,
    #[serde(default)]
    metadata: Option<Metadata>,
}

#[derive(Debug, Deserialize)]
struct BaseHeader {
    #[serde(default)]
    block_number: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct Diff {
    #[serde(default)]
    transactions: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct Metadata {
    #[serde(default)]
    block_number: Option<serde_json::Value>,
}

fn parse_block_number(value: &serde_json::Value) -> Option<u64> {
    match value {
        serde_json::Value::Number(number) => number.as_u64(),
        serde_json::Value::String(raw) => {
            let raw = raw.strip_prefix("0x").unwrap_or(raw);
            u64::from_str_radix(raw, 16)
                .ok()
                .or_else(|| raw.parse().ok())
        }
        _ => None,
    }
}

fn flashblock_number(flashblock: &Flashblock) -> Option<u64> {
    flashblock
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.block_number.as_ref())
        .and_then(parse_block_number)
        .or_else(|| {
            flashblock
                .base
                .as_ref()
                .and_then(|base| base.block_number.as_ref())
                .and_then(parse_block_number)
        })
}

/// Stream Base Flashblocks directly as raw RLP transactions. Flashblocks are
/// already sequencer ordered, so activation detection does not need an RPC
/// lookup per transaction.
pub async fn run_base_flashblocks(
    url: String,
    reconnect_initial: Duration,
    sender: mpsc::Sender<MintFeedBatch>,
) -> Result<()> {
    let mut reconnect = reconnect_initial;
    loop {
        match consume(&url, &sender).await {
            Ok(()) => return Ok(()),
            Err(error) => {
                tracing::warn!(error = ?error, "Base Flashblocks feed disconnected");
                sleep(reconnect).await;
                reconnect = reconnect.saturating_mul(2).min(Duration::from_secs(5));
            }
        }
    }
}

async fn consume(url: &str, sender: &mpsc::Sender<MintFeedBatch>) -> Result<()> {
    let (mut socket, _) = connect_async(url)
        .await
        .with_context(|| format!("connect Base Flashblocks feed {url}"))?;
    socket
        .send(Message::Text(
            json!({
                "jsonrpc":"2.0",
                "id":1,
                "method":"eth_subscribe",
                "params":["newFlashblocks"]
            })
            .to_string()
            .into(),
        ))
        .await?;

    while let Some(message) = socket.next().await {
        let message = message?;
        if message.is_ping() || message.is_pong() {
            continue;
        }
        let text = match message {
            Message::Text(text) => text,
            Message::Binary(bytes) => String::from_utf8(bytes.to_vec())?.into(),
            Message::Close(_) => bail!("Base Flashblocks socket closed"),
            _ => continue,
        };
        let received_at = Instant::now();
        let notification: Notification = serde_json::from_str(&text)?;
        if let Some(error) = notification.error {
            bail!("Base Flashblocks subscription error: {error}");
        }
        let Some(params) = notification.params else {
            continue;
        };
        let flashblock = params.result;
        let block_number = flashblock_number(&flashblock);
        let mut transactions = Vec::with_capacity(flashblock.diff.transactions.len());
        for encoded in flashblock.diff.transactions {
            let raw = hex::decode(encoded.strip_prefix("0x").unwrap_or(&encoded))
                .context("decode Base Flashblock transaction hex")?;
            transactions
                .push(decode_transaction(&raw).context("decode Base Flashblock transaction RLP")?);
        }
        let decoded_at = Instant::now();
        if transactions.is_empty() {
            continue;
        }
        sender
            .send(MintFeedBatch {
                received_at,
                decoded_at,
                block_number,
                transactions,
            })
            .await
            .map_err(|_| anyhow!("mint feed receiver stopped"))?;
    }
    bail!("Base Flashblocks feed ended")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignores_subscription_confirmation_shape() {
        let parsed: Notification =
            serde_json::from_str(r#"{"jsonrpc":"2.0","id":1,"result":"0x1"}"#).unwrap();
        assert!(parsed.params.is_none());
    }
}
