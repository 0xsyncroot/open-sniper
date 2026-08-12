use std::{
    collections::HashSet,
    env,
    str::FromStr,
    time::{Duration, Instant},
};

use alloy_primitives::Address;
use anyhow::{Context, Result, bail};
use open_sniper::{
    config::{DEFAULT_FEED_SIGNER, DEFAULT_FEED_URL, DEFAULT_RPC_URL, DEFAULT_SEQUENCER_RPC},
    feed::{FeedOptions, run},
    submit::RpcClient,
};
use serde_json::json;
use tokio::sync::mpsc;

#[tokio::main]
async fn main() -> Result<()> {
    let wanted = env::args()
        .nth(1)
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(20);
    let signer = Address::from_str(DEFAULT_FEED_SIGNER)?;
    let (sender, mut receiver) = mpsc::channel(32);
    let task = tokio::spawn(run(
        FeedOptions {
            url: DEFAULT_FEED_URL.into(),
            chain_id: 4663,
            allowed_signers: HashSet::from([signer]),
            reconnect_initial: Duration::from_millis(250),
            telemetry: None,
        },
        sender,
    ));

    let collect = async {
        let mut samples = Vec::with_capacity(wanted);
        let mut transactions = 0_usize;
        while samples.len() < wanted {
            let block = receiver.recv().await.context("feed task stopped")?;
            samples.push(
                block
                    .decoded_at
                    .duration_since(block.received_at)
                    .as_nanos(),
            );
            transactions += block.transactions.len();
        }
        Result::<_, anyhow::Error>::Ok((samples, transactions))
    };
    let (mut samples, transactions) = tokio::time::timeout(Duration::from_secs(30), collect)
        .await
        .context("timed out waiting for live sequencer frames")??;
    task.abort();
    if samples.is_empty() {
        bail!("no feed samples collected");
    }
    samples.sort_unstable();
    let mean = samples.iter().copied().sum::<u128>() / samples.len() as u128;
    println!("Robinhood live signed-feed decode ({wanted} blocks, {transactions} transactions)");
    println!(
        "min={}  p50={}  p95={}  p99={}  mean={}",
        format_ns(samples[0]),
        format_ns(percentile(&samples, 50)),
        format_ns(percentile(&samples, 95)),
        format_ns(percentile(&samples, 99)),
        format_ns(mean)
    );
    println!(
        "Includes JSON, signature recovery/allowlist, base64, Nitro and transaction RLP decode."
    );
    println!("Excludes network transit before the WebSocket frame reaches this process.");

    let timeout = Duration::from_secs(5);
    let public_rpc = RpcClient::new(DEFAULT_RPC_URL, timeout)?;
    let sequencer_rpc = RpcClient::new(DEFAULT_SEQUENCER_RPC, timeout)?;
    print_network_stats(
        "Warm public RPC eth_blockNumber RTT",
        measure_rpc(&public_rpc, "eth_blockNumber", wanted).await?,
    );
    print_network_stats(
        "Warm sequencer submit probe RTT",
        measure_submission_probe(&sequencer_rpc, wanted).await?,
    );
    println!("RPC measurements reuse one HTTP/TLS client; the first warm-up call is excluded.");
    println!("The submit probe sends invalid empty bytes, which cannot become a transaction.");
    println!("It measures error-response RTT, not valid transaction acceptance time.");
    println!("No transaction is signed or broadcast by this benchmark.");
    Ok(())
}

async fn measure_rpc(client: &RpcClient, method: &str, count: usize) -> Result<Vec<u128>> {
    client.request(method, json!([])).await?;
    let mut samples = Vec::with_capacity(count);
    for _ in 0..count {
        let started = Instant::now();
        client.request(method, json!([])).await?;
        samples.push(started.elapsed().as_nanos());
    }
    samples.sort_unstable();
    Ok(samples)
}

async fn measure_submission_probe(client: &RpcClient, count: usize) -> Result<Vec<u128>> {
    client.verify_submission_endpoint().await?;
    let mut samples = Vec::with_capacity(count);
    for _ in 0..count {
        let started = Instant::now();
        client.verify_submission_endpoint().await?;
        samples.push(started.elapsed().as_nanos());
    }
    samples.sort_unstable();
    Ok(samples)
}

fn print_network_stats(label: &str, samples: Vec<u128>) {
    let mean = samples.iter().copied().sum::<u128>() / samples.len() as u128;
    println!(
        "{label}: min={}  p50={}  p95={}  p99={}  mean={}",
        format_ns(samples[0]),
        format_ns(percentile(&samples, 50)),
        format_ns(percentile(&samples, 95)),
        format_ns(percentile(&samples, 99)),
        format_ns(mean)
    );
}

fn percentile(samples: &[u128], percentile: usize) -> u128 {
    samples[(samples.len() - 1) * percentile / 100]
}

fn format_ns(nanos: u128) -> String {
    if nanos < 1_000 {
        format!("{nanos}ns")
    } else if nanos < 1_000_000 {
        format!("{:.2}us", nanos as f64 / 1_000.0)
    } else {
        format!("{:.2}ms", nanos as f64 / 1_000_000.0)
    }
}
