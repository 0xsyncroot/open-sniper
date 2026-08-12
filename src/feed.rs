use std::{
    collections::HashSet,
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use alloy_primitives::{Address, B256, keccak256};
use anyhow::{Context, Result, anyhow, bail};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::StreamExt;
use k256::ecdsa::{RecoveryId, Signature, VerifyingKey};
use serde::Deserialize;
use serde_json::Value;
use tokio::{sync::mpsc, time::sleep};
use tokio_tungstenite::{connect_async, tungstenite::client::IntoClientRequest};

use crate::{
    decoder::{DecodedTx, decode_l2_message},
    telemetry::{HealthLevel, Telemetry, TelemetryEvent},
};

const FEED_PREFIX: &[u8] = b"Arbitrum Nitro Feed:";
const LIVE_MAX_AGE: Duration = Duration::from_secs(3);

#[derive(Clone, Debug)]
pub struct FeedBlock {
    pub sequence: u64,
    pub block_hash: B256,
    pub timestamp: u64,
    pub received_at: std::time::Instant,
    pub decoded_at: std::time::Instant,
    pub live: bool,
    pub transactions: Vec<DecodedTx>,
}

#[derive(Clone, Debug)]
pub struct FeedOptions {
    pub url: String,
    pub chain_id: u64,
    pub allowed_signers: HashSet<Address>,
    pub reconnect_initial: Duration,
    pub telemetry: Option<Telemetry>,
}

#[derive(Debug, Deserialize)]
struct Frame {
    #[serde(default)]
    messages: Vec<Entry>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Entry {
    sequence_number: u64,
    message: MessageWrapper,
    block_hash: B256,
    #[serde(default)]
    block_metadata: Option<String>,
    #[serde(default)]
    signature_v2: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MessageWrapper {
    message: Incoming,
    #[serde(default)]
    delayed_messages_read: u64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Incoming {
    header: Header,
    l2_msg: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Header {
    kind: u8,
    sender: String,
    #[serde(default)]
    block_number: u64,
    timestamp: u64,
    #[serde(default)]
    request_id: Option<String>,
    #[serde(default)]
    base_fee_l1: Option<Value>,
}

pub async fn run(options: FeedOptions, output: mpsc::Sender<FeedBlock>) -> Result<()> {
    let mut last_sequence = None;
    let mut last_hash = None;
    let mut backoff = options.reconnect_initial;

    loop {
        match consume_connection(&options, &output, &mut last_sequence, &mut last_hash).await {
            Ok(()) => backoff = options.reconnect_initial,
            Err(error) => {
                if let Some(telemetry) = &options.telemetry {
                    telemetry.try_record(TelemetryEvent::Health {
                        component: "sequencer_feed",
                        level: HealthLevel::Warn,
                        message: error.to_string(),
                    });
                }
                tracing::warn!(%error, "sequencer feed disconnected");
                sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(8));
            }
        }
    }
}

async fn consume_connection(
    options: &FeedOptions,
    output: &mpsc::Sender<FeedBlock>,
    last_sequence: &mut Option<u64>,
    last_hash: &mut Option<B256>,
) -> Result<()> {
    let mut request = options.url.clone().into_client_request()?;
    if let Some(sequence) = last_sequence {
        request.headers_mut().insert(
            "Arbitrum-Requested-Sequence-Number",
            sequence.to_string().parse()?,
        );
    }
    let (socket, _) = connect_async(request)
        .await
        .with_context(|| format!("connect sequencer feed {}", options.url))?;
    if let Some(telemetry) = &options.telemetry {
        telemetry.try_record(TelemetryEvent::Health {
            component: "sequencer_feed",
            level: HealthLevel::Info,
            message: "connected".into(),
        });
    }
    tracing::info!("connected to sequencer feed");
    let (_, mut reader) = socket.split();

    while let Some(frame) = reader.next().await {
        let frame = frame?;
        let text = match frame {
            tokio_tungstenite::tungstenite::Message::Text(text) => text.to_string(),
            tokio_tungstenite::tungstenite::Message::Binary(bytes) => {
                String::from_utf8(bytes.to_vec()).context("feed sent non-UTF8 JSON")?
            }
            tokio_tungstenite::tungstenite::Message::Close(_) => bail!("feed closed"),
            _ => continue,
        };
        let received_at = std::time::Instant::now();
        let parsed: Frame = serde_json::from_str(&text).context("decode feed JSON")?;
        for entry in parsed.messages {
            verify_entry(&entry, options.chain_id, &options.allowed_signers)?;

            if Some(entry.sequence_number) == *last_sequence {
                if Some(entry.block_hash) != *last_hash {
                    bail!("feed reorg at sequence {}", entry.sequence_number);
                }
                continue;
            }
            if let Some(last) = *last_sequence
                && entry.sequence_number != last + 1
            {
                bail!(
                    "feed sequence gap: expected {}, received {}",
                    last + 1,
                    entry.sequence_number
                );
            }

            let l2 = STANDARD
                .decode(&entry.message.message.l2_msg)
                .context("decode l2Msg base64")?;
            let transactions = decode_l2_message(&l2).context("decode Nitro L2 message")?;
            let decoded_at = std::time::Instant::now();
            let live = is_live(entry.message.message.header.timestamp);
            *last_sequence = Some(entry.sequence_number);
            *last_hash = Some(entry.block_hash);
            output
                .send(FeedBlock {
                    sequence: entry.sequence_number,
                    block_hash: entry.block_hash,
                    timestamp: entry.message.message.header.timestamp,
                    received_at,
                    decoded_at,
                    live,
                    transactions,
                })
                .await
                .map_err(|_| anyhow!("feed consumer stopped"))?;
        }
    }
    bail!("feed stream ended")
}

fn is_live(timestamp: u64) -> bool {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    now.saturating_sub(timestamp) <= LIVE_MAX_AGE.as_secs()
}

fn verify_entry(entry: &Entry, chain_id: u64, allowed: &HashSet<Address>) -> Result<()> {
    let encoded = STANDARD
        .decode(&entry.signature_v2)
        .context("decode feed signature")?;
    if encoded.len() != 65 {
        bail!("invalid feed signature length");
    }
    let signature = Signature::from_slice(&encoded[..64]).context("invalid feed signature")?;
    let parity = match encoded[64] {
        value @ 0..=3 => value,
        value @ 27..=30 => value - 27,
        _ => bail!("invalid feed recovery ID"),
    };
    let recovery_id = RecoveryId::try_from(parity).context("invalid feed recovery ID")?;
    let hash = keccak256(signature_payload(entry, chain_id)?);
    let key = VerifyingKey::recover_from_prehash(hash.as_slice(), &signature, recovery_id)
        .context("recover feed signer")?;
    let uncompressed = key.to_encoded_point(false);
    let signer = Address::from_slice(&keccak256(&uncompressed.as_bytes()[1..])[12..]);
    if !allowed.contains(&signer) {
        bail!("feed signature from unapproved signer {signer}");
    }
    Ok(())
}

fn signature_payload(entry: &Entry, chain_id: u64) -> Result<Vec<u8>> {
    let wrapper = &entry.message;
    let incoming = &wrapper.message;
    let header = &incoming.header;
    let mut out = Vec::with_capacity(256);
    out.extend_from_slice(FEED_PREFIX);
    out.extend_from_slice(&chain_id.to_be_bytes());
    out.extend_from_slice(&entry.sequence_number.to_be_bytes());
    out.extend_from_slice(entry.block_hash.as_slice());
    if let Some(metadata) = &entry.block_metadata {
        out.extend(STANDARD.decode(metadata).context("decode block metadata")?);
    }
    out.extend_from_slice(&wrapper.delayed_messages_read.to_be_bytes());
    out.push(header.kind);
    out.extend(decode_hex(&header.sender, "feed sender")?);
    out.extend_from_slice(&header.block_number.to_be_bytes());
    out.extend_from_slice(&header.timestamp.to_be_bytes());
    if let Some(request_id) = &header.request_id {
        out.extend(decode_hex(request_id, "request ID")?);
    }
    if let Some(base_fee) = &header.base_fee_l1 {
        let value = parse_json_u128(base_fee)?;
        let bytes = value.to_be_bytes();
        let first = bytes
            .iter()
            .position(|byte| *byte != 0)
            .unwrap_or(bytes.len());
        out.extend_from_slice(&bytes[first..]);
    }
    out.extend(
        STANDARD
            .decode(&incoming.l2_msg)
            .context("decode signed l2Msg")?,
    );
    Ok(out)
}

fn parse_json_u128(value: &Value) -> Result<u128> {
    if let Some(number) = value.as_u64() {
        return Ok(u128::from(number));
    }
    let text = value.as_str().ok_or_else(|| anyhow!("invalid baseFeeL1"))?;
    if let Some(hex) = text.strip_prefix("0x") {
        u128::from_str_radix(hex, 16).context("invalid hex baseFeeL1")
    } else {
        text.parse().context("invalid decimal baseFeeL1")
    }
}

fn decode_hex(value: &str, name: &str) -> Result<Vec<u8>> {
    hex::decode(value.strip_prefix("0x").unwrap_or(value))
        .with_context(|| format!("invalid {name}"))
}

pub fn replay(path: &Path, chain_id: u64, signers: &HashSet<Address>) -> Result<Vec<FeedBlock>> {
    let input = std::fs::read_to_string(path)
        .with_context(|| format!("read replay fixture {}", path.display()))?;
    replay_text(&input, chain_id, signers)
}

/// Decode newline-delimited sequencer frames already resident in memory.
///
/// This is shared by replay and the hot-path benchmark so filesystem latency is
/// not accidentally reported as feed decode latency.
pub fn replay_text(
    input: &str,
    chain_id: u64,
    signers: &HashSet<Address>,
) -> Result<Vec<FeedBlock>> {
    let mut blocks = Vec::new();
    for (line_number, line) in input.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let frame: Frame = serde_json::from_str(line)
            .with_context(|| format!("decode replay line {}", line_number + 1))?;
        for entry in frame.messages {
            if !entry.signature_v2.is_empty() {
                verify_entry(&entry, chain_id, signers)
                    .with_context(|| format!("verify replay line {}", line_number + 1))?;
            }
            let l2 = STANDARD.decode(&entry.message.message.l2_msg)?;
            blocks.push(FeedBlock {
                sequence: entry.sequence_number,
                block_hash: entry.block_hash,
                timestamp: entry.message.message.header.timestamp,
                received_at: std::time::Instant::now(),
                decoded_at: std::time::Instant::now(),
                live: false,
                transactions: decode_l2_message(&l2)?,
            });
        }
    }
    Ok(blocks)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hex_and_decimal_fee() {
        assert_eq!(parse_json_u128(&Value::String("0x10".into())).unwrap(), 16);
        assert_eq!(parse_json_u128(&Value::String("16".into())).unwrap(), 16);
        assert_eq!(parse_json_u128(&Value::from(16)).unwrap(), 16);
    }

    #[test]
    fn old_timestamp_is_not_live() {
        assert!(!is_live(1));
    }
}
