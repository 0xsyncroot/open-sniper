use std::time::{Duration, Instant};

use alloy_primitives::Address;
use anyhow::{Context, Result};
use open_sniper::{
    v3::events::swap_topic,
    v3_feed::{FeedSource, FeedStatus, PreconfirmedLog, run_pending_logs},
};
use tokio::{sync::mpsc, time::sleep};

const WETH_USDC_500: &str = "0xd0b53D9277642d899DF5C87A3966A349A798F224";

#[tokio::main]
async fn main() -> Result<()> {
    let url = std::env::var("V3_FEED")
        .context("V3_FEED must be a provider WSS with pendingLogs support")?;
    let pool: Address = std::env::var("V3_WATCH_POOL")
        .unwrap_or_else(|_| WETH_USDC_500.into())
        .parse()
        .context("V3_WATCH_POOL is not an address")?;
    let duration = Duration::from_secs(
        std::env::var("V3_WATCH_SECONDS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(60),
    );
    let (log_sender, mut logs) = mpsc::channel::<PreconfirmedLog>(4_096);
    let (status_sender, mut statuses) = mpsc::channel::<FeedStatus>(64);
    let started = Instant::now();
    let mut task = tokio::spawn(run_pending_logs(
        url.clone(),
        Duration::from_millis(250),
        vec![pool],
        vec![swap_topic()],
        log_sender,
        status_sender,
    ));

    println!("Base V3 pendingLogs probe");
    println!("endpoint: {}", redact_endpoint(&url));
    println!("pool: {pool}");
    println!("duration: {}s", duration.as_secs());

    let deadline = sleep(duration);
    tokio::pin!(deadline);
    let mut connected_at = None;
    let mut first_log_at = None;
    let mut last_log_at = None;
    let mut max_gap = Duration::ZERO;
    let mut log_count = 0_u64;
    let mut disconnects = Vec::new();

    loop {
        tokio::select! {
            () = &mut deadline => break,
            Some(status) = statuses.recv() => match status {
                FeedStatus::Connected(FeedSource::PrimaryLogs) => {
                    connected_at.get_or_insert_with(Instant::now);
                }
                FeedStatus::Disconnected(FeedSource::PrimaryLogs, message) => {
                    disconnects.push(message);
                }
                _ => {}
            },
            Some(log) = logs.recv() => {
                log_count = log_count.saturating_add(1);
                first_log_at.get_or_insert(log.received_at);
                if let Some(previous) = last_log_at.replace(log.received_at) {
                    max_gap = max_gap.max(log.received_at.saturating_duration_since(previous));
                }
            }
            result = &mut task => {
                result.context("pendingLogs probe task panicked")??;
                break;
            }
        }
    }

    println!(
        "subscription_ack_ms: {}",
        connected_at
            .map(|at| at
                .saturating_duration_since(started)
                .as_millis()
                .to_string())
            .unwrap_or_else(|| "none".into())
    );
    println!(
        "first_log_ms: {}",
        first_log_at
            .map(|at| at
                .saturating_duration_since(started)
                .as_millis()
                .to_string())
            .unwrap_or_else(|| "none".into())
    );
    println!("matching_logs: {log_count}");
    println!("max_inter_log_gap_ms: {}", max_gap.as_millis());
    println!("disconnects_or_rate_limits: {}", disconnects.len());
    for message in disconnects {
        println!("feed_error: {message}");
    }
    Ok(())
}

fn redact_endpoint(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return "<redacted>".into();
    };
    let mut parts = rest.split('/');
    let Some(host) = parts.next() else {
        return "<redacted>".into();
    };
    let first_path = parts.next();
    match first_path {
        Some(path) => format!("{scheme}://{host}/{path}/<redacted>"),
        None => format!("{scheme}://{host}"),
    }
}
