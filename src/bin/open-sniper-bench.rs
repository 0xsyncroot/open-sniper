use std::{
    collections::HashSet,
    env,
    hint::black_box,
    str::FromStr,
    time::{Duration, Instant},
};

use alloy_primitives::{Address, B256, U256};
use anyhow::{Context, Result, bail};
use open_sniper::{
    config::{Config, DEFAULT_FEED_URL, DEFAULT_RPC_URL, DEFAULT_SEQUENCER_RPC},
    decoder::decode_transaction,
    detector::{Detector, LaunchCandidate, LaunchSource},
    feed::replay_text,
    hook::{HookPolicy, decode_hook_data},
    risk::analyze,
    signer::LocalSigner,
    telemetry::{LifecycleState, Telemetry, TelemetryEvent},
    tx::{SnipeCall, TransactionTemplate},
    v4::{
        math::{
            absolute_min_amount_out, average_price_premium_bps, get_sqrt_price_at_tick,
            liquidity_for_amounts, price_impact_bps, simulation_min_amount_out,
            sqrt_price_from_amounts, sqrt_price_limit,
        },
        simulator::simulate_exact_input,
        state::{PoolKey, PoolState},
    },
};

const DEFAULT_ITERATIONS: usize = 20_000;
const WARMUP_ITERATIONS: usize = 2_000;

#[derive(Clone, Copy)]
struct Stats {
    min: u128,
    p50: u128,
    p95: u128,
    p99: u128,
    mean: u128,
}

fn measure(mut operation: impl FnMut()) -> Stats {
    for _ in 0..WARMUP_ITERATIONS {
        operation();
    }
    let iterations = iterations();
    let mut samples = Vec::with_capacity(iterations);
    for _ in 0..iterations {
        let start = Instant::now();
        operation();
        samples.push(start.elapsed().as_nanos());
    }
    samples.sort_unstable();
    let sum: u128 = samples.iter().copied().sum();
    Stats {
        min: samples[0],
        p50: percentile(&samples, 50),
        p95: percentile(&samples, 95),
        p99: percentile(&samples, 99),
        mean: sum / samples.len() as u128,
    }
}

fn iterations() -> usize {
    env::args()
        .nth(1)
        .and_then(|value| value.parse().ok())
        .filter(|value| *value > 0)
        .unwrap_or(DEFAULT_ITERATIONS)
}

fn percentile(samples: &[u128], percentile: usize) -> u128 {
    samples[(samples.len() - 1) * percentile / 100]
}

fn format_duration(nanos: u128) -> String {
    if nanos < 1_000 {
        format!("{nanos} ns")
    } else if nanos < 1_000_000 {
        format!("{:.2} us", nanos as f64 / 1_000.0)
    } else {
        format!("{:.2} ms", nanos as f64 / 1_000_000.0)
    }
}

fn print_stats(name: &str, stats: Stats) {
    println!(
        "{name:<22} min {:>10}  p50 {:>10}  p95 {:>10}  p99 {:>10}  mean {:>10}",
        format_duration(stats.min),
        format_duration(stats.p50),
        format_duration(stats.p95),
        format_duration(stats.p99),
        format_duration(stats.mean),
    );
}

fn main() -> Result<()> {
    if !cfg!(debug_assertions) {
        run()
    } else {
        anyhow::bail!("run this benchmark with --release")
    }
}

fn run() -> Result<()> {
    let fixture = include_str!("../../fixtures/feed/standard_position_manager_launch.json");
    let signers = HashSet::new();
    let blocks = replay_text(fixture, 4663, &signers)?;
    let transaction = blocks[0].transactions[0].clone();
    let position_manager = "0x0000000000000000000000000000000000000010".parse::<Address>()?;
    let mut detector = Detector::for_replay(
        position_manager,
        Address::with_last_byte(9),
        vec![Address::ZERO],
    );
    let split_calls = decode_multicall_calls(&transaction.data)?;
    if split_calls.len() != 2 {
        bail!("benchmark launch must contain initialize and liquidity calls");
    }
    let mut initialize_transaction = transaction.clone();
    initialize_transaction.data = split_calls[0].clone();
    let mut liquidity_transaction = transaction.clone();
    liquidity_transaction.data = split_calls[1].clone();
    let mut split_detector = Detector::for_replay(
        position_manager,
        Address::with_last_byte(9),
        vec![Address::ZERO],
    );
    let mut wrapped_transaction = transaction.clone();
    wrapped_transaction.to = Some(Address::with_last_byte(0x44));
    wrapped_transaction.data = Vec::with_capacity(32 + transaction.data.len());
    wrapped_transaction.data.extend_from_slice(&[0_u8; 12]);
    wrapped_transaction
        .data
        .extend_from_slice(position_manager.as_slice());
    wrapped_transaction
        .data
        .extend_from_slice(&transaction.data);
    let mut wrapped_detector = Detector::for_replay(
        position_manager,
        Address::with_last_byte(9),
        vec![Address::ZERO],
    );
    let candidate = detector
        .inspect(&transaction)?
        .context("benchmark fixture contains no launch")?;
    let amount_in = U256::from(1_000_000_000_000_u64);
    let price_limit = sqrt_price_limit(
        candidate.pool.sqrt_price_x96,
        candidate.direction.target_is_currency0,
        3_000,
    )?;
    let simulation = simulate_exact_input(
        &candidate.pool,
        candidate.direction.zero_for_one,
        amount_in,
        price_limit,
    )?;
    let min_out = simulation_min_amount_out(simulation.amount_out, 200)?;
    let signer = LocalSigner::from_hex(format!("{:064x}", 1))?;
    let template = TransactionTemplate {
        chain_id: 4663,
        to: Address::with_last_byte(2),
        gas_limit: 900_000,
        max_fee_per_gas: 100_000_000,
        max_priority_fee_per_gas: 0,
    };
    let call = SnipeCall {
        pool_key: candidate.pool.key.clone(),
        zero_for_one: candidate.direction.zero_for_one,
        amount_in,
        min_amount_out: min_out,
        sqrt_price_limit_x96: price_limit,
        max_block_number: 1_000,
        max_spend: amount_in,
        expected_pool_id: candidate.pool.key.id(),
        expected_hook_codehash: B256::ZERO,
        expected_buy_hook_data_hash: alloy_primitives::keccak256([]),
        expected_sell_hook_data_hash: alloy_primitives::keccak256([]),
        enable_sell_probe: false,
        sell_probe_bps: 50,
        min_probe_return_bps: 9_000,
        buy_hook_data: vec![],
        sell_hook_data: vec![],
    };
    let config_without_probe = benchmark_config(false);
    let config_with_probe = benchmark_config(true);
    let mut non_swap_hook_candidate = candidate.clone();
    non_swap_hook_candidate.pool.key.hooks = Address::with_last_byte(1);
    let mut unknown_swap_hook_candidate = candidate.clone();
    unknown_swap_hook_candidate.pool.key.hooks = Address::with_last_byte(0x80);
    let mut thin_candidate = candidate.clone();
    thin_candidate.pool.liquidity = 1;
    let verified_candidate = pons_candidate_fixture()?;
    let mut pons_config = benchmark_config(true);
    pons_config.buy_amount = U256::from(100_000_000_000_000_000_u128);
    let yard_fixture = include_str!("../../fixtures/feed/yard_native_pool_launch.json");
    let yard_position_manager = "0x58daec3116aae6d93017baaea7749052e8a04fa7".parse::<Address>()?;
    let mut yard_detector = Detector::for_replay(
        yard_position_manager,
        "0x8366a39cc670b4001a1121b8f6a443a643e40951".parse::<Address>()?,
        vec![Address::ZERO],
    );
    let hook_hex = format!("0x{}", "ab".repeat(128));

    println!(
        "open-sniper hot-path benchmark: {} measured iterations, {} warmup",
        iterations(),
        WARMUP_ITERATIONS
    );
    println!("fixture: EIP-1559 PositionManager launch (synthetic) + historical YARD launch");
    println!("clock resolution/measurement overhead is included in component samples\n");

    println!("[A] Feed and detection");

    print_stats(
        "feed JSON+base64+RLP",
        measure(|| {
            black_box(replay_text(black_box(fixture), 4663, black_box(&signers)).unwrap());
        }),
    );
    print_stats(
        "raw tx RLP decode",
        measure(|| {
            black_box(decode_transaction(black_box(&transaction.raw)).unwrap());
        }),
    );
    print_stats(
        "launch detection",
        measure(|| {
            black_box(detector.inspect(black_box(&transaction)).unwrap());
        }),
    );
    print_stats(
        "split init+add detect",
        measure(|| {
            assert!(
                split_detector
                    .inspect(black_box(&initialize_transaction))
                    .unwrap()
                    .is_none()
            );
            black_box(
                split_detector
                    .inspect(black_box(&liquidity_transaction))
                    .unwrap()
                    .unwrap(),
            );
        }),
    );
    print_stats(
        "wrapped PM detection",
        measure(|| {
            black_box(
                wrapped_detector
                    .inspect(black_box(&wrapped_transaction))
                    .unwrap()
                    .unwrap(),
            );
        }),
    );
    print_stats(
        "YARD replay+reject",
        measure(|| {
            let blocks = replay_text(black_box(yard_fixture), 4663, black_box(&signers)).unwrap();
            black_box(
                yard_detector
                    .inspect(&blocks[0].transactions[0])
                    .unwrap_err(),
            );
        }),
    );

    println!("\n[B] Simulation and safety decision");
    print_stats(
        "Pons reconstruct math",
        measure(|| {
            black_box(pons_candidate_fixture().unwrap());
        }),
    );
    print_stats(
        "V4 exact-input math",
        measure(|| {
            black_box(
                simulate_exact_input(
                    black_box(&candidate.pool),
                    candidate.direction.zero_for_one,
                    black_box(amount_in),
                    black_box(price_limit),
                )
                .unwrap(),
            );
        }),
    );
    print_stats(
        "risk, no sell probe",
        measure(|| {
            black_box(analyze(&config_without_probe, black_box(&candidate)).unwrap());
        }),
    );
    print_stats(
        "risk, sell probe",
        measure(|| {
            black_box(analyze(&config_with_probe, black_box(&candidate)).unwrap());
        }),
    );
    print_stats(
        "Pons risk+fee",
        measure(|| {
            black_box(analyze(&pons_config, black_box(&verified_candidate)).unwrap());
        }),
    );
    print_stats(
        "non-swap hook accept",
        measure(|| {
            black_box(analyze(&config_with_probe, black_box(&non_swap_hook_candidate)).unwrap());
        }),
    );
    print_stats(
        "swap hook reject",
        measure(|| {
            black_box(
                analyze(&config_with_probe, black_box(&unknown_swap_hook_candidate)).unwrap_err(),
            );
        }),
    );
    print_stats(
        "thin liquidity reject",
        measure(|| {
            black_box(analyze(&config_with_probe, black_box(&thin_candidate)).unwrap_err());
        }),
    );

    println!("\n[C] hookData cost (hex parsing is startup-only)");
    print_stats(
        "parse hookData 128B",
        measure(|| {
            black_box(decode_hook_data(black_box(&hook_hex)).unwrap());
        }),
    );
    let telemetry_path = std::env::temp_dir().join(format!(
        "open-sniper-benchmark-{}.jsonl",
        std::process::id()
    ));
    let telemetry_capacity = iterations()
        .saturating_add(WARMUP_ITERATIONS)
        .saturating_add(1_024);
    let (telemetry, telemetry_worker) = Telemetry::start(
        telemetry_path.clone(),
        telemetry_capacity,
        Duration::from_secs(60),
        67_108_864,
    )?;
    let telemetry_event = TelemetryEvent::Lifecycle {
        state: LifecycleState::Waiting,
        target: Address::with_last_byte(1),
    };
    print_stats(
        "telemetry try_send",
        measure(|| telemetry.try_record(black_box(telemetry_event.clone()))),
    );
    drop(telemetry_worker);
    std::fs::remove_file(telemetry_path).ok();

    println!("\n[D] Executor transaction construction");
    print_stats(
        "executor encode+sign",
        measure(|| {
            black_box(
                template
                    .sign_snipe(black_box(&signer), 7, black_box(&call))
                    .unwrap(),
            );
        }),
    );
    for size in [32_usize, 128, 512] {
        let mut with_data = call.clone();
        with_data.buy_hook_data = vec![0xab; size];
        with_data.sell_hook_data = vec![0xcd; size];
        with_data.expected_buy_hook_data_hash =
            alloy_primitives::keccak256(&with_data.buy_hook_data);
        with_data.expected_sell_hook_data_hash =
            alloy_primitives::keccak256(&with_data.sell_hook_data);
        print_stats(
            &format!("encode+sign hook {size}B"),
            measure(|| {
                black_box(
                    template
                        .sign_snipe(&signer, 7, black_box(&with_data))
                        .unwrap(),
                );
            }),
        );
    }

    println!("\n[E] Combined hot path");
    print_stats(
        "decision->signed",
        measure(|| {
            let result = simulate_exact_input(
                &candidate.pool,
                candidate.direction.zero_for_one,
                amount_in,
                price_limit,
            )
            .unwrap();
            let average = average_price_premium_bps(
                amount_in,
                result.amount_out,
                candidate.pool.sqrt_price_x96,
                candidate.direction.target_is_currency0,
            )
            .unwrap();
            let impact = price_impact_bps(
                candidate.pool.sqrt_price_x96,
                result.final_sqrt_price_x96,
                candidate.direction.target_is_currency0,
            )
            .unwrap();
            let absolute = absolute_min_amount_out(
                amount_in,
                candidate.pool.sqrt_price_x96,
                candidate.direction.target_is_currency0,
                3_000,
            )
            .unwrap();
            let dynamic = simulation_min_amount_out(result.amount_out, 200).unwrap();
            let mut patched = call.clone();
            patched.min_amount_out = absolute.max(dynamic);
            black_box((average, impact));
            black_box(template.sign_snipe(&signer, 7, &patched).unwrap());
        }),
    );
    print_stats(
        "full risk+sign, no probe",
        measure(|| {
            let decision = analyze(&config_without_probe, &candidate).unwrap();
            let mut patched = call.clone();
            patched.min_amount_out = decision.min_amount_out;
            patched.sqrt_price_limit_x96 = decision.sqrt_price_limit_x96;
            black_box(template.sign_snipe(&signer, 7, &patched).unwrap());
        }),
    );
    print_stats(
        "full risk+sign, probe",
        measure(|| {
            let decision = analyze(&config_with_probe, &candidate).unwrap();
            let mut patched = call.clone();
            patched.min_amount_out = decision.min_amount_out;
            patched.sqrt_price_limit_x96 = decision.sqrt_price_limit_x96;
            patched.enable_sell_probe = true;
            black_box(template.sign_snipe(&signer, 7, &patched).unwrap());
        }),
    );
    print_stats(
        "Pons risk+sign",
        measure(|| {
            let decision = analyze(&pons_config, &verified_candidate).unwrap();
            let mut patched = call.clone();
            patched.min_amount_out = decision.min_amount_out;
            patched.sqrt_price_limit_x96 = decision.sqrt_price_limit_x96;
            patched.enable_sell_probe = true;
            patched.pool_key = verified_candidate.pool.key.clone();
            patched.zero_for_one = verified_candidate.direction.zero_for_one;
            patched.amount_in = pons_config.buy_amount;
            patched.max_spend = pons_config.buy_amount;
            patched.expected_pool_id = verified_candidate.pool.key.id();
            patched.expected_hook_codehash = decision.expected_hook_codehash;
            black_box(template.sign_snipe(&signer, 7, &patched).unwrap());
        }),
    );
    print_stats(
        "Pons rebuild+risk+sign",
        measure(|| {
            let launch = pons_candidate_fixture().unwrap();
            let decision = analyze(&pons_config, &launch).unwrap();
            let mut patched = call.clone();
            patched.pool_key = launch.pool.key.clone();
            patched.zero_for_one = launch.direction.zero_for_one;
            patched.amount_in = pons_config.buy_amount;
            patched.max_spend = pons_config.buy_amount;
            patched.expected_pool_id = launch.pool.key.id();
            patched.min_amount_out = decision.min_amount_out;
            patched.sqrt_price_limit_x96 = decision.sqrt_price_limit_x96;
            patched.enable_sell_probe = true;
            patched.expected_hook_codehash = decision.expected_hook_codehash;
            black_box(template.sign_snipe(&signer, 7, &patched).unwrap());
        }),
    );
    print_stats(
        "decode->detect->signed",
        measure(|| {
            let decoded = decode_transaction(&transaction.raw).unwrap();
            let launch = detector.inspect(&decoded).unwrap().unwrap();
            let limit = sqrt_price_limit(
                launch.pool.sqrt_price_x96,
                launch.direction.target_is_currency0,
                3_000,
            )
            .unwrap();
            let result = simulate_exact_input(
                &launch.pool,
                launch.direction.zero_for_one,
                amount_in,
                limit,
            )
            .unwrap();
            let mut patched = call.clone();
            patched.pool_key = launch.pool.key.clone();
            patched.expected_pool_id = launch.pool.key.id();
            patched.sqrt_price_limit_x96 = limit;
            patched.min_amount_out = simulation_min_amount_out(result.amount_out, 200).unwrap();
            black_box(template.sign_snipe(&signer, 7, &patched).unwrap());
        }),
    );

    println!(
        "\nExcluded: WebSocket/network arrival, feed signature verification, TLS submission, RPC."
    );
    Ok(())
}

fn decode_multicall_calls(data: &[u8]) -> Result<Vec<Vec<u8>>> {
    let array_start = 4_usize
        .checked_add(abi_word_usize(data, 4)?)
        .context("multicall offset overflow")?;
    let count = abi_word_usize(data, array_start)?;
    let heads = array_start
        .checked_add(32)
        .context("multicall heads overflow")?;
    let mut calls = Vec::with_capacity(count);
    for index in 0..count {
        let relative = abi_word_usize(data, heads + index * 32)?;
        let start = heads
            .checked_add(relative)
            .context("multicall bytes offset overflow")?;
        let length = abi_word_usize(data, start)?;
        let body = start
            .checked_add(32)
            .context("multicall bytes body overflow")?;
        let end = body
            .checked_add(length)
            .context("multicall bytes length overflow")?;
        calls.push(
            data.get(body..end)
                .context("truncated multicall bytes")?
                .to_vec(),
        );
    }
    Ok(calls)
}

fn abi_word_usize(data: &[u8], offset: usize) -> Result<usize> {
    let word = data
        .get(offset..offset + 32)
        .context("truncated ABI word")?;
    if word[..24].iter().any(|byte| *byte != 0) {
        bail!("ABI value exceeds usize");
    }
    Ok(usize::try_from(u64::from_be_bytes(word[24..].try_into()?))?)
}

fn pons_candidate_fixture() -> Result<LaunchCandidate> {
    let target = Address::from_str("0xc8af2cc77bae2274ff7f8949e01e6c58f7a9c00d")?;
    let hook = Address::from_str("0xE5e702641Ea86F4ae6cC3cDaeD2B886f976Be044")?;
    let swept_quote = U256::from(4_200_000_000_000_000_083_u128);
    let swept_tokens = U256::from_str_radix("ec565a76cddb7f1db6db6d", 16)?;
    let virtual_quote = swept_quote + U256::from(1_680_000_000_000_000_000_u128);
    let pool_tokens = swept_tokens * swept_quote / virtual_quote;
    let sqrt_price_x96 = sqrt_price_from_amounts(swept_quote, pool_tokens)?;
    let reference_sqrt_price_x96 = sqrt_price_from_amounts(virtual_quote, swept_tokens)?;
    let key = PoolKey {
        currency0: Address::ZERO,
        currency1: target,
        fee: 0,
        tick_spacing: 200,
        hooks: hook,
    };
    let tick_lower = -887_200;
    let tick_upper = 887_200;
    let liquidity = liquidity_for_amounts(
        sqrt_price_x96,
        get_sqrt_price_at_tick(tick_lower)?,
        get_sqrt_price_at_tick(tick_upper)?,
        swept_quote,
        pool_tokens,
    )?;
    let mut pool = PoolState::initialized(key, sqrt_price_x96)?;
    pool.add_position(tick_lower, tick_upper, liquidity)?;
    let direction = pool.key.buy_direction(target, &[Address::ZERO])?;
    Ok(LaunchCandidate {
        launch_tx_hash: B256::with_last_byte(20),
        pool,
        direction,
        positions: 1,
        source: LaunchSource::Verified {
            name: "pons-v2",
            reference_sqrt_price_x96,
            locked_quote: swept_quote,
            hook_codehash: B256::from_str(
                "0xc21b1e6c1b45403e81a581f22ed6d9c747997af1cfdac1b1dc9f4b1d346a10db",
            )?,
            hook_output_fee_bps: 100,
        },
    })
}

fn benchmark_config(enable_sell_probe: bool) -> Config {
    Config {
        rpc_url: DEFAULT_RPC_URL.into(),
        sequencer_feed: DEFAULT_FEED_URL.into(),
        sequencer_rpc: DEFAULT_SEQUENCER_RPC.into(),
        fallback_submit_rpc: None,
        chain_id: 4663,
        buy_amount: U256::from(1_000_000_000_000_u64),
        max_price_premium_bps: 1_000,
        max_price_impact_bps: 1_000,
        simulation_tolerance_bps: 200,
        max_gas_limit: 900_000,
        max_block_delay: 1,
        max_fee_per_gas: None,
        max_priority_fee_per_gas: 0,
        enable_sell_probe,
        sell_probe_bps: 50,
        min_probe_return_bps: 9_000,
        executor: Address::with_last_byte(2),
        pool_manager: Address::with_last_byte(9),
        position_manager: Address::with_last_byte(16),
        universal_router: Address::with_last_byte(17),
        wrapped_native: Address::with_last_byte(18),
        allowed_quotes: HashSet::from([Address::ZERO]),
        hook: HookPolicy {
            address: None,
            expected_codehash: B256::ZERO,
            buy_data: vec![],
            sell_data: vec![],
        },
        feed_signers: HashSet::from([Address::with_last_byte(19)]),
        liquidity_probe_multiplier_bps: 20_000,
        max_pool_seed_deviation_bps: 200,
        max_ticks_crossed: 8,
        feed_reconnect_initial: Duration::from_millis(250),
        request_timeout: Duration::from_secs(5),
        telemetry_file: std::env::temp_dir().join("open-sniper-benchmark.jsonl"),
        telemetry_capacity: 4096,
        telemetry_flush_interval: Duration::from_millis(250),
        telemetry_max_bytes: 67_108_864,
    }
}
