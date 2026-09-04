use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use open_sniper::v3_feed::{FeedSource, FeedStatus, ShadowTransaction, run_shadow_transactions};
use tokio::{sync::mpsc, time::sleep};

#[tokio::main]
async fn main() -> Result<()> {
    let url = std::env::var("V3_SHADOW_FEED")
        .or_else(|_| std::env::var("V3_FEED"))
        .context("V3_SHADOW_FEED must be a provider WSS with newFlashblockTransactions(true)")?;
    let duration = Duration::from_secs(
        std::env::var("V3_WATCH_SECONDS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(60),
    );
    let (transaction_sender, mut transactions) = mpsc::channel::<ShadowTransaction>(8_192);
    let (status_sender, mut statuses) = mpsc::channel::<FeedStatus>(64);
    let started = Instant::now();
    let mut task = tokio::spawn(run_shadow_transactions(
        url,
        Duration::from_millis(250),
        transaction_sender,
        status_sender,
    ));

    println!("Base V3 atomic transaction feed probe");
    println!("duration: {}s", duration.as_secs());

    let deadline = sleep(duration);
    tokio::pin!(deadline);
    let mut connected_at = None;
    let mut first_transaction_at = None;
    let mut transaction_count = 0_u64;
    let mut log_count = 0_u64;
    let mut disconnects = Vec::new();

    loop {
        tokio::select! {
            () = &mut deadline => break,
            Some(status) = statuses.recv() => match status {
                FeedStatus::Connected(FeedSource::ShadowTransactions) => {
                    connected_at.get_or_insert_with(Instant::now);
                }
                FeedStatus::Disconnected(FeedSource::ShadowTransactions, message) => {
                    disconnects.push(message);
                }
                _ => {}
            },
            Some(transaction) = transactions.recv() => {
                transaction_count = transaction_count.saturating_add(1);
                log_count = log_count.saturating_add(u64::try_from(transaction.logs.len())?);
                first_transaction_at.get_or_insert(transaction.received_at);
            }
            result = &mut task => {
                result.context("atomic transaction feed probe task panicked")??;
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
        "first_transaction_ms: {}",
        first_transaction_at
            .map(|at| at
                .saturating_duration_since(started)
                .as_millis()
                .to_string())
            .unwrap_or_else(|| "none".into())
    );
    println!("transactions: {transaction_count}");
    println!("logs: {log_count}");
    println!("disconnects_or_rate_limits: {}", disconnects.len());
    for message in disconnects {
        println!("feed_error: {message}");
    }
    Ok(())
}
