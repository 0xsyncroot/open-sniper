use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use open_sniper::submit::RpcClient;

const DEFAULT_ENDPOINT: &str = "https://sequencer.mainnet.chain.robinhood.com";

#[derive(Clone, Copy)]
struct Stats {
    min: Duration,
    p50: Duration,
    p95: Duration,
    p99: Duration,
    mean: Duration,
}

#[tokio::main]
async fn main() -> Result<()> {
    if cfg!(debug_assertions) {
        bail!("run this benchmark with --release");
    }
    let iterations = std::env::args()
        .nth(1)
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(20);
    let endpoint =
        std::env::var("SUBMIT_BENCH_ENDPOINT").unwrap_or_else(|_| DEFAULT_ENDPOINT.to_owned());
    let client = RpcClient::new(endpoint.clone(), Duration::from_secs(10))?;

    println!("Submission connection benchmark: {iterations} warm requests");
    println!("endpoint: {endpoint}");
    println!("probe: deliberately invalid eth_sendRawTransaction; no valid tx is broadcast");

    let cold_started = Instant::now();
    client.verify_submission_endpoint().await?;
    println!(
        "cold DNS+TCP+TLS+HTTP: {}",
        format_duration(cold_started.elapsed())
    );

    let mut samples = Vec::with_capacity(iterations);
    for _ in 0..iterations {
        let started = Instant::now();
        client.verify_submission_endpoint().await?;
        samples.push(started.elapsed());
    }
    print_stats("warm HTTP response", stats(&mut samples));
    println!(
        "This measures endpoint response time, not transaction inclusion. Scheduled mint also keeps the pool alive every 30s and warms at T-5s."
    );
    Ok(())
}

fn stats(samples: &mut [Duration]) -> Stats {
    samples.sort_unstable();
    let sum = samples.iter().map(Duration::as_nanos).sum::<u128>();
    Stats {
        min: samples[0],
        p50: percentile(samples, 50),
        p95: percentile(samples, 95),
        p99: percentile(samples, 99),
        mean: Duration::from_nanos(u64::try_from(sum / samples.len() as u128).unwrap_or(u64::MAX)),
    }
}

fn percentile(samples: &[Duration], percentile: usize) -> Duration {
    samples[(samples.len() - 1) * percentile / 100]
}

fn print_stats(name: &str, stats: Stats) {
    println!(
        "{name:<24} min {:>10}  p50 {:>10}  p95 {:>10}  p99 {:>10}  mean {:>10}",
        format_duration(stats.min),
        format_duration(stats.p50),
        format_duration(stats.p95),
        format_duration(stats.p99),
        format_duration(stats.mean),
    );
}

fn format_duration(value: Duration) -> String {
    let micros = value.as_micros();
    if micros < 1_000 {
        format!("{micros}us")
    } else {
        format!("{:.2}ms", micros as f64 / 1_000.0)
    }
}
