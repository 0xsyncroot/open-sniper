use std::{
    hint::black_box,
    path::PathBuf,
    time::{Duration, Instant},
};

use alloy_primitives::{Address, B256, U256};
use anyhow::{Result, bail};
use open_sniper::{
    signer::LocalSigner,
    tx::{TransactionTemplate, V3SnipeCall},
    v3::{
        EventDetector, V3PoolDescriptor, V3PoolKey, V3PoolState, compute_pool_address,
        events::mint_topic,
    },
    v3_config::{V3Config, V3FeeMode, V3Protocol},
    v3_feed::{decode_pending_log, decode_shadow_transaction},
    v3_risk,
    v4::math::q96,
};
use serde_json::{Value, json};

const FIXTURE_LIQUIDITY: u128 = 1_000_000_000_000_000_000_000_000;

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
    let iterations = std::env::args()
        .nth(1)
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|value| *value >= 100)
        .unwrap_or(20_000);
    let fixture = Fixture::new()?;

    // Establish a deterministic golden result before timing. Every measured
    // iteration must reproduce it exactly or the benchmark exits non-zero.
    let golden = fixture.execute_once()?;
    for _ in 0..1_000.min(iterations) {
        black_box(fixture.execute_once()?);
    }

    let mut decode_samples = Vec::with_capacity(iterations);
    for _ in 0..iterations {
        let started = Instant::now();
        let value: Value = serde_json::from_slice(black_box(&fixture.log_json))?;
        let log = decode_pending_log(value, Instant::now())?;
        decode_samples.push(started.elapsed());
        black_box(log);
    }

    let mut atomic_decode_samples = Vec::with_capacity(iterations);
    for _ in 0..iterations {
        let started = Instant::now();
        let value: Value = serde_json::from_slice(black_box(&fixture.shadow_json))?;
        let transaction = decode_shadow_transaction(value, Instant::now())?;
        atomic_decode_samples.push(started.elapsed());
        black_box(transaction);
    }

    let parsed: Value = serde_json::from_slice(&fixture.shadow_json)?;
    let transaction = decode_shadow_transaction(parsed, Instant::now())?;
    let mut detect_samples = Vec::with_capacity(iterations);
    for _ in 0..iterations {
        let mut detector = fixture.detector.clone();
        let started = Instant::now();
        let candidate = detector
            .inspect_transaction(black_box(&transaction))?
            .ok_or_else(|| anyhow::anyhow!("fixture mint was not detected"))?;
        detect_samples.push(started.elapsed());
        black_box(candidate);
    }

    let mut detector = fixture.detector.clone();
    let candidate = detector.inspect_transaction(&transaction)?.unwrap();
    let mut risk_samples = Vec::with_capacity(iterations);
    for _ in 0..iterations {
        let started = Instant::now();
        let decision = v3_risk::analyze(black_box(&fixture.config), black_box(&candidate))?;
        risk_samples.push(started.elapsed());
        black_box(decision);
    }

    let decision = v3_risk::analyze(&fixture.config, &candidate)?;
    let call = fixture.call(&candidate, &decision);
    let mut sign_samples = Vec::with_capacity(iterations);
    for _ in 0..iterations {
        let started = Instant::now();
        let signed =
            fixture
                .template
                .sign_v3_snipe(black_box(&fixture.signer), 7, black_box(&call))?;
        sign_samples.push(started.elapsed());
        black_box(signed);
    }

    let mut full_samples = Vec::with_capacity(iterations);
    for _ in 0..iterations {
        // Cloning the already-warm detector is fixture reset, not production
        // work, so it deliberately sits outside the measured interval.
        let mut detector = fixture.detector.clone();
        let started = Instant::now();
        let value: Value = serde_json::from_slice(black_box(&fixture.shadow_json))?;
        let transaction = decode_shadow_transaction(value, started)?;
        let candidate = detector
            .inspect_transaction(&transaction)?
            .ok_or_else(|| anyhow::anyhow!("fixture mint was not detected"))?;
        let decision = v3_risk::analyze(&fixture.config, &candidate)?;
        let call = fixture.call(&candidate, &decision);
        let signed = fixture.template.sign_v3_snipe(&fixture.signer, 7, &call)?;
        full_samples.push(started.elapsed());
        if candidate.state.liquidity != FIXTURE_LIQUIDITY
            || decision.simulation.amount_out != golden.amount_out
            || decision.min_amount_out != golden.min_amount_out
            || signed.hash != golden.signed_hash
        {
            bail!("V3 simulated-token benchmark produced a non-deterministic result");
        }
        black_box(signed);
    }

    println!("Base V3 simulated-token hot-path benchmark ({iterations} iterations)");
    println!("fixture: USDC/token, fee=3000, active liquidity={FIXTURE_LIQUIDITY}");
    println!(
        "accuracy: {iterations}/{iterations} exact matches; amountOut={} minOut={} txHash={}",
        golden.amount_out, golden.min_amount_out, golden.signed_hash
    );
    print_stats("pendingLogs JSON decode", stats(&mut decode_samples));
    print_stats("atomic tx JSON decode", stats(&mut atomic_decode_samples));
    print_stats("atomic event detect", stats(&mut detect_samples));
    print_stats("risk simulation+guards", stats(&mut risk_samples));
    print_stats("EIP-1559 encode+sign", stats(&mut sign_samples));
    print_stats("full signal-to-signed", stats(&mut full_samples));

    let one_sided = Fixture::one_sided()?;
    let one_sided_golden = one_sided.execute_once()?;
    for _ in 0..1_000.min(iterations) {
        black_box(one_sided.execute_pending_once()?);
    }
    let mut one_sided_samples = Vec::with_capacity(iterations);
    for _ in 0..iterations {
        let started = Instant::now();
        let result = one_sided.execute_pending_once()?;
        one_sided_samples.push(started.elapsed());
        if result.amount_out != one_sided_golden.amount_out
            || result.min_amount_out != one_sided_golden.min_amount_out
            || result.signed_hash != one_sided_golden.signed_hash
        {
            bail!("one-sided V3 benchmark produced a non-deterministic result");
        }
        black_box(result);
    }
    println!(
        "one-sided accuracy: {iterations}/{iterations} exact 1500-USDC full-input matches; amountOut={} minOut={}",
        one_sided_golden.amount_out, one_sided_golden.min_amount_out
    );
    print_stats("one-sided pending->signed", stats(&mut one_sided_samples));
    println!("scope: local CPU only; excludes WebSocket/HTTP RTT and Base inclusion time");
    Ok(())
}

struct Fixture {
    config: V3Config,
    detector: EventDetector,
    log_json: Vec<u8>,
    shadow_json: Vec<u8>,
    signer: LocalSigner,
    template: TransactionTemplate,
}

struct Golden {
    amount_out: U256,
    min_amount_out: U256,
    signed_hash: B256,
}

impl Fixture {
    fn new() -> Result<Self> {
        Self::with_one_sided_launch(false)
    }

    fn one_sided() -> Result<Self> {
        Self::with_one_sided_launch(true)
    }

    fn with_one_sided_launch(one_sided: bool) -> Result<Self> {
        let factory = Address::with_last_byte(1);
        let quote_token = Address::with_last_byte(2);
        let target = Address::with_last_byte(3);
        let executor = Address::with_last_byte(4);
        let key = V3PoolKey::new(quote_token, target, 3_000)?;
        let pool = compute_pool_address(factory, key.token0, key.token1, key.fee);
        let state = V3PoolState::initialized(key, q96())?;
        let detector = EventDetector::new(
            target,
            quote_token,
            vec![V3PoolDescriptor {
                pool,
                key,
                tick_spacing: 60,
                state: Some(state),
            }],
        )?;

        let (lower, upper, amount0, amount1, buy_amount) = if one_sided {
            // Quote is token0 and target is token1. A position wholly below
            // tick zero contains target only; the first quote->target buy must
            // cross tick -60 before any active liquidity exists.
            (
                -600,
                -60,
                U256::ZERO,
                U256::from(1_000_000_000_000_000_000_u128),
                U256::from(1_500_000_000_u64),
            )
        } else {
            (
                -600,
                600,
                U256::from(1_000_000_000_000_000_000_u128),
                U256::from(1_000_000_000_000_000_000_u128),
                U256::from(100_000_000_u64),
            )
        };
        let mut data = vec![0_u8; 32]; // non-indexed sender
        push_word(&mut data, U256::from(FIXTURE_LIQUIDITY));
        push_word(&mut data, amount0);
        push_word(&mut data, amount1);
        let log_value = json!({
            "address":pool,
            "topics":[mint_topic(), B256::ZERO, topic_i24(lower), topic_i24(upper)],
            "data":format!("0x{}", hex::encode(data)),
            "blockNumber":"0x64",
            "transactionHash":B256::with_last_byte(5),
            "transactionIndex":"0x2",
            "logIndex":"0x3"
        });
        let log_json = serde_json::to_vec(&log_value)?;
        let shadow_json = serde_json::to_vec(&json!({
            "hash": B256::with_last_byte(5),
            "blockNumber": "0x64",
            "transactionIndex": "0x2",
            "status": "0x1",
            "maxFeePerGas": "0x2dc6c0",
            "maxPriorityFeePerGas": "0xf4240",
            "logs": [log_value],
        }))?;
        let config = V3Config {
            chain_id: 8453,
            protocol: V3Protocol::UniswapV3,
            rpc_url: String::new(),
            submit_rpc: String::new(),
            fallback_submit_rpc: None,
            feed_url: String::new(),
            shadow_feed_url: String::new(),
            factory,
            position_manager: Address::ZERO,
            quote_token,
            executor,
            buy_amount,
            strict_price_protection: false,
            max_price_premium_bps: 1_000,
            max_price_impact_bps: 1_000,
            simulation_tolerance_bps: 200,
            max_gas_limit: 500_000,
            max_block_delay: 1,
            max_fee_per_gas: None,
            fee_mode: V3FeeMode::Adaptive,
            fixed_priority_fee_per_gas: None,
            priority_fee_floor: 1_000_000,
            priority_fee_cap: Some(100_000_000),
            max_transaction_fee: Some(U256::from(100_000_000_000_000_u64)),
            competitive_target_rank: 5,
            enable_sell_probe: false,
            sell_probe_bps: 50,
            min_probe_return_bps: 9_000,
            liquidity_probe_multiplier_bps: 20_000,
            max_ticks_crossed: 8,
            allowed_fees: vec![3_000],
            max_feed_lag_blocks: 1,
            launch_window_blocks: 2,
            watch_timeout: None,
            feed_reconnect_initial: Duration::from_millis(250),
            request_timeout: Duration::from_secs(5),
            keepalive_interval: Duration::from_secs(30),
            telemetry_file: PathBuf::new(),
            telemetry_capacity: 8,
            telemetry_flush_interval: Duration::from_millis(250),
            telemetry_max_bytes: 1_048_576,
        };
        Ok(Self {
            config,
            detector,
            log_json,
            shadow_json,
            signer: LocalSigner::from_hex(format!("{:064x}", 1))?,
            template: TransactionTemplate {
                chain_id: 8453,
                to: executor,
                gas_limit: 500_000,
                max_fee_per_gas: 3_000_000,
                max_priority_fee_per_gas: 1_000_000,
            },
        })
    }

    fn execute_once(&self) -> Result<Golden> {
        let value: Value = serde_json::from_slice(&self.shadow_json)?;
        let transaction = decode_shadow_transaction(value, Instant::now())?;
        let mut detector = self.detector.clone();
        let candidate = detector
            .inspect_transaction(&transaction)?
            .ok_or_else(|| anyhow::anyhow!("fixture mint was not detected"))?;
        let decision = v3_risk::analyze(&self.config, &candidate)?;
        let call = self.call(&candidate, &decision);
        let signed = self.template.sign_v3_snipe(&self.signer, 7, &call)?;
        Ok(Golden {
            amount_out: decision.simulation.amount_out,
            min_amount_out: decision.min_amount_out,
            signed_hash: signed.hash,
        })
    }

    fn execute_pending_once(&self) -> Result<Golden> {
        let value: Value = serde_json::from_slice(&self.log_json)?;
        let log = decode_pending_log(value, Instant::now())?;
        let mut detector = self.detector.clone();
        let candidate = detector
            .inspect(&log)?
            .ok_or_else(|| anyhow::anyhow!("fixture pending Mint was not detected"))?;
        if candidate.state.liquidity != 0 {
            bail!("one-sided fixture unexpectedly has active liquidity");
        }
        let decision = v3_risk::analyze(&self.config, &candidate)?;
        if decision.simulation.amount_in != self.config.buy_amount
            || decision.probe_amount_in != U256::ZERO
        {
            bail!("one-sided fixture did not simulate the complete exact input");
        }
        let call = self.call(&candidate, &decision);
        let signed = self.template.sign_v3_snipe(&self.signer, 7, &call)?;
        Ok(Golden {
            amount_out: decision.simulation.amount_out,
            min_amount_out: decision.min_amount_out,
            signed_hash: signed.hash,
        })
    }

    fn call(
        &self,
        candidate: &open_sniper::v3::V3LaunchCandidate,
        decision: &open_sniper::v3_risk::V3RiskDecision,
    ) -> V3SnipeCall {
        V3SnipeCall {
            pool: candidate.pool,
            expected_token_out: if candidate.state.key.token0 == self.config.quote_token {
                candidate.state.key.token1
            } else {
                candidate.state.key.token0
            },
            amount_in: self.config.buy_amount,
            min_amount_out: decision.min_amount_out,
            sqrt_price_limit_x96: decision.sqrt_price_limit_x96,
            max_block_number: 101,
            enable_sell_probe: self.config.enable_sell_probe,
            sell_probe_bps: self.config.sell_probe_bps,
            min_probe_return_bps: self.config.min_probe_return_bps,
        }
    }
}

fn push_word(out: &mut Vec<u8>, value: U256) {
    out.extend_from_slice(&value.to_be_bytes::<32>());
}

fn topic_i24(value: i32) -> B256 {
    let fill = if value < 0 { 0xff } else { 0 };
    let mut out = [fill; 32];
    out[29..].copy_from_slice(&value.to_be_bytes()[1..]);
    B256::from(out)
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
    let nanos = value.as_nanos();
    if nanos < 1_000 {
        format!("{nanos}ns")
    } else if nanos < 1_000_000 {
        format!("{:.2}us", nanos as f64 / 1_000.0)
    } else {
        format!("{:.2}ms", nanos as f64 / 1_000_000.0)
    }
}
