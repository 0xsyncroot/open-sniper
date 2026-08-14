use std::{
    hint::black_box,
    str::FromStr,
    time::{Duration, Instant},
};

use alloy_primitives::{Address, B256, U256};
use anyhow::{Result, bail};
use open_sniper::{
    decoder::DecodedTx,
    mint::{MintState, MintStats, detect_public_drop_update, encode_mint_public, validate_mint},
    signer::LocalSigner,
    tx::TransactionTemplate,
};
use serde::Deserialize;

const WARMUP: usize = 2_000;

#[derive(Deserialize)]
struct Fixture {
    transaction_hash: String,
    to: String,
    input: String,
}

#[derive(Clone, Copy)]
struct Stats {
    min: Duration,
    p50: Duration,
    p95: Duration,
    p99: Duration,
    mean: Duration,
}

fn main() -> Result<()> {
    if cfg!(debug_assertions) {
        bail!("run this benchmark with --release");
    }
    let iterations = std::env::var("BENCH_ITERATIONS")
        .ok()
        .and_then(|value| value.parse().ok())
        .filter(|value| *value > 0)
        .unwrap_or(20_000);
    let fixture: Fixture = serde_json::from_str(include_str!(
        "../../fixtures/mint/robinhood_multiconfigure_activation.json"
    ))?;
    let collection = Address::from_str(&fixture.to)?;
    let transaction = DecodedTx {
        tx_type: 0,
        hash: B256::from_str(&fixture.transaction_hash)?,
        to: Some(collection),
        nonce: 30,
        gas_limit: 447_649,
        value: U256::ZERO,
        data: hex::decode(fixture.input.trim_start_matches("0x"))?,
        raw: Vec::new(),
    };
    let detected = detect_public_drop_update(&transaction, collection, None, &[])?.unwrap();
    let state = MintState {
        drop: detected.drop.clone(),
        stats: MintStats {
            wallet_minted: U256::ZERO,
            total_supply: U256::from(10),
            max_supply: U256::from(500),
        },
        allowed_fee_recipients: vec![detected.fee_recipient],
        fee_recipient: detected.fee_recipient,
    };
    let calldata = encode_mint_public(collection, state.fee_recipient, 1);
    let signer = LocalSigner::from_hex(format!("{:064x}", 1))?;
    let template = TransactionTemplate {
        chain_id: 4663,
        to: open_sniper::mint::SEADROP,
        gas_limit: 500_000,
        max_fee_per_gas: 20_000_000,
        max_priority_fee_per_gas: 0,
    };
    let max_price = U256::from(100_000_000_000_000_u64);
    let value = state.drop.total_value(1)?;

    println!("OpenSea SeaDrop mint benchmark: {iterations} iterations, {WARMUP} warmup");
    println!("fixture: real Robinhood mainnet multiConfigure activation");
    println!(
        "calldata bytes: activation={} mint={}",
        transaction.data.len(),
        calldata.len()
    );
    print_stats(
        "detect multiConfigure",
        measure(iterations, || {
            black_box(
                detect_public_drop_update(
                    black_box(&transaction),
                    black_box(collection),
                    None,
                    black_box(&[]),
                )
                .unwrap()
                .unwrap(),
            );
        }),
    );
    print_stats(
        "price+supply guards",
        measure(iterations, || {
            validate_mint(black_box(&state), 1, Some(max_price)).unwrap();
            black_box(());
        }),
    );
    print_stats(
        "mint calldata encode",
        measure(iterations, || {
            black_box(encode_mint_public(
                black_box(collection),
                black_box(state.fee_recipient),
                1,
            ));
        }),
    );
    print_stats(
        "SeaDrop tx sign",
        measure(iterations, || {
            black_box(
                template
                    .sign_call(black_box(&signer), 7, value, black_box(&calldata))
                    .unwrap(),
            );
        }),
    );
    print_stats(
        "signal->signed total",
        measure(iterations, || {
            let opportunity = detect_public_drop_update(
                black_box(&transaction),
                collection,
                None,
                black_box(&[]),
            )
            .unwrap()
            .unwrap();
            let current = MintState {
                drop: opportunity.drop,
                stats: state.stats.clone(),
                allowed_fee_recipients: Vec::new(),
                fee_recipient: opportunity.fee_recipient,
            };
            validate_mint(&current, 1, Some(max_price)).unwrap();
            let data = encode_mint_public(collection, current.fee_recipient, 1);
            black_box(
                template
                    .sign_call(&signer, 7, current.drop.total_value(1).unwrap(), &data)
                    .unwrap(),
            );
        }),
    );
    println!("Excludes network transit and sequencer scheduling; those are measured separately.");
    Ok(())
}

fn measure(mut iterations: usize, mut operation: impl FnMut()) -> Stats {
    for _ in 0..WARMUP {
        operation();
    }
    let mut samples = Vec::with_capacity(iterations);
    while iterations != 0 {
        let started = Instant::now();
        operation();
        samples.push(started.elapsed());
        iterations -= 1;
    }
    samples.sort_unstable();
    let sum = samples.iter().map(Duration::as_nanos).sum::<u128>();
    Stats {
        min: samples[0],
        p50: percentile(&samples, 50),
        p95: percentile(&samples, 95),
        p99: percentile(&samples, 99),
        mean: duration_from_nanos(sum / samples.len() as u128),
    }
}

fn percentile(samples: &[Duration], percentile: usize) -> Duration {
    samples[(samples.len() - 1) * percentile / 100]
}

fn duration_from_nanos(value: u128) -> Duration {
    Duration::from_nanos(u64::try_from(value).unwrap_or(u64::MAX))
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
    let nanos = value.as_nanos();
    if nanos < 1_000 {
        format!("{nanos}ns")
    } else if nanos < 1_000_000 {
        format!("{:.2}us", nanos as f64 / 1_000.0)
    } else {
        format!("{:.2}ms", nanos as f64 / 1_000_000.0)
    }
}
