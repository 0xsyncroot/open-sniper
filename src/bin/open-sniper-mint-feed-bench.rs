use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use open_sniper::mint_feed::run_base_flashblocks;
use tokio::sync::mpsc;

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "open_sniper=warn".into()),
        )
        .with_target(false)
        .compact()
        .init();
    let wanted = std::env::args()
        .nth(1)
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(20);
    let url = std::env::var("BASE_FLASHBLOCKS_WSS")
        .context("set BASE_FLASHBLOCKS_WSS to a Flashblocks-aware provider")?;
    let (sender, mut receiver) = mpsc::channel(32);
    let task = tokio::spawn(run_base_flashblocks(
        url,
        Duration::from_millis(250),
        sender,
    ));
    let collect = async {
        let mut decode = Vec::with_capacity(wanted);
        let mut interval = Vec::with_capacity(wanted.saturating_sub(1));
        let mut previous: Option<Instant> = None;
        let mut transactions = 0_usize;
        while decode.len() < wanted {
            let batch = receiver.recv().await.context("Base feed stopped")?;
            decode.push(
                batch
                    .decoded_at
                    .duration_since(batch.received_at)
                    .as_nanos(),
            );
            if let Some(previous) = previous {
                interval.push(batch.received_at.duration_since(previous).as_nanos());
            }
            previous = Some(batch.received_at);
            transactions += batch.transactions.len();
        }
        Result::<_, anyhow::Error>::Ok((decode, interval, transactions))
    };
    let (mut decode, mut interval, transactions) =
        tokio::time::timeout(Duration::from_secs(30), collect)
            .await
            .context("timed out waiting for Base Flashblocks")??;
    task.abort();
    if decode.is_empty() {
        bail!("no Base Flashblocks received");
    }
    decode.sort_unstable();
    interval.sort_unstable();
    print_stats(
        &format!("Base Flashblocks JSON+RLP decode ({wanted} batches, {transactions} tx)"),
        &decode,
    );
    if !interval.is_empty() {
        print_stats("Non-empty Flashblock arrival interval", &interval);
    }
    println!("Decode excludes network transit before each WebSocket frame reaches this process.");
    println!("Arrival interval is traffic-dependent and is not end-to-end signal latency.");
    Ok(())
}

fn print_stats(label: &str, samples: &[u128]) {
    let mean = samples.iter().copied().sum::<u128>() / samples.len() as u128;
    println!(
        "{label}: min={} p50={} p95={} p99={} mean={}",
        format_ns(samples[0]),
        format_ns(percentile(samples, 50)),
        format_ns(percentile(samples, 95)),
        format_ns(percentile(samples, 99)),
        format_ns(mean),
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
