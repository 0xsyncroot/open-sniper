use std::{
    path::PathBuf,
    str::FromStr,
    sync::Arc,
    time::{Duration, Instant},
};

use alloy_primitives::{
    Address, B256, U256, keccak256,
    utils::{format_ether, format_units},
};
use anyhow::{Context, Result, anyhow, bail};
use clap::{Parser, Subcommand};
use open_sniper::{
    config::{Config, load_private_key},
    detector::{Detector, LaunchCandidate},
    feed::{FeedBlock, FeedOptions, run as run_feed},
    mint::MintConfig,
    mint_runtime,
    nonce::NonceManager,
    pons::PonsProfile,
    risk::{RiskDecision, analyze},
    signer::LocalSigner,
    submit::{RpcClient, submit_async, verify_executor},
    telemetry::{
        HealthLevel, LifecycleState, OpportunityStatus, StageTimings, Telemetry, TelemetryEvent,
    },
    tx::{SnipeCall, TransactionTemplate},
    update::{self, UpgradeOptions},
    v3_config::{V3CliOverrides, V3Config},
    v3_runtime,
};
use tokio::{
    sync::{mpsc, watch},
    time::sleep,
};
use tokio_tungstenite::connect_async;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(version, about, subcommand_precedence_over_arg = true)]
struct Cli {
    /// Target ERC-20 token address.
    target: Option<String>,
    /// Read the signing key from a mode-0600 regular file instead of PRIVATE_KEY.
    #[arg(long, global = true, value_name = "PATH")]
    private_key_file: Option<PathBuf>,
    /// V4 buy amount in ETH; overrides BUY_AMOUNT_ETH.
    #[arg(long, alias = "buy-amount-eth", value_name = "ETH")]
    buy_amount: Option<String>,
    /// V4 OpenSnipeExecutor address; overrides EXECUTOR_ADDRESS.
    #[arg(long, alias = "executor-address", value_name = "ADDRESS")]
    executor: Option<String>,
    /// Build, simulate and sign but never broadcast.
    #[arg(long)]
    dry_run: bool,
    /// Enable detailed diagnostics (never prints the private key).
    #[arg(long, short)]
    verbose: bool,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Check for or atomically install the latest verified release.
    Upgrade {
        /// Only report whether an update is available.
        #[arg(long)]
        check: bool,
        /// Reinstall even when the installed version is already latest.
        #[arg(long)]
        force: bool,
    },
    /// Verify all configured endpoints, contracts and wallet state.
    Setup,
    /// Decode and evaluate a saved sequencer feed fixture without broadcasting.
    Replay { fixture: PathBuf },
    /// Fast fully on-chain OpenSea SeaDrop public mint.
    Mint {
        /// ERC-721 SeaDrop collection address.
        collection: String,
        /// robinhood (default), base, or shape.
        #[arg(long)]
        chain: Option<String>,
        /// Number of NFTs to mint (default: MINT_QUANTITY or 1).
        #[arg(long)]
        quantity: Option<u64>,
        /// Hard maximum unit mint price in ETH.
        #[arg(long)]
        max_price: Option<String>,
        /// Sign and evaluate without broadcasting.
        #[arg(long)]
        dry_run: bool,
    },
    /// Base Uniswap V3 launch sniper (Flashblocks + preconf).
    Snipe {
        /// Target ERC-20 token address.
        target: String,
        /// Must be `base` for MVP.
        #[arg(long, default_value = "base")]
        chain: String,
        /// Must be `v3` for MVP (`v4` reserved).
        #[arg(long, default_value = "v3")]
        protocol: String,
        /// Buy amount in native Base USDC; overrides V3_BUY_AMOUNT_USDC.
        #[arg(long, value_name = "USDC")]
        buy_amount: Option<String>,
        /// OpenSnipeV3Executor address; overrides V3_EXECUTOR.
        #[arg(long, alias = "executor-address", value_name = "ADDRESS")]
        executor: Option<String>,
        /// Maximum total ETH fee for the snipe transaction; overrides V3_MAX_TX_FEE_WEI.
        #[arg(long, value_name = "ETH")]
        max_fee_eth: Option<String>,
        /// Keep a capped bid only at or above this rank; overrides V3_TARGET_RANK (default 5).
        #[arg(long, value_name = "RANK")]
        target_rank: Option<usize>,
        /// Stop and disconnect the paid atomic feed after this many seconds without a snipe.
        #[arg(long, value_name = "SECONDS")]
        watch_seconds: Option<u64>,
        /// Opt into the configured launch-price/depth caps. By default the full buy amount is
        /// simulated and submitted without rejecting self-caused price impact.
        #[arg(long)]
        strict_price_protection: bool,
        /// Run an atomic buy/sell probe before the main buy. This improves sellability checks but
        /// makes the main buy smaller than the configured gross amount and costs two extra swaps.
        #[arg(long)]
        sell_probe: bool,
        /// Build, simulate and sign but never broadcast.
        #[arg(long)]
        dry_run: bool,
    },
}

#[tokio::main]
async fn main() {
    if let Err(error) = run().await {
        eprintln!("ERROR: {error:#}");
        std::process::exit(1);
    }
}

async fn run() -> Result<()> {
    let cli = Cli::parse();
    init_logging(cli.verbose);
    if let Some(Command::Upgrade { check, force }) = &cli.command {
        return update::run(UpgradeOptions {
            check: *check,
            force: *force,
        })
        .await;
    }
    let signer = LocalSigner::from_hex(load_private_key(cli.private_key_file.as_deref())?)?;

    match cli.command {
        Some(Command::Upgrade { .. }) => unreachable!("upgrade handled before loading signer"),
        Some(Command::Setup) => {
            let config =
                Config::load_with_overrides(cli.buy_amount.as_deref(), cli.executor.as_deref())?;
            setup(&config, &signer).await
        }
        Some(Command::Replay { fixture }) => {
            let config =
                Config::load_with_overrides(cli.buy_amount.as_deref(), cli.executor.as_deref())?;
            run_replay(&config, &signer, fixture).await
        }
        Some(Command::Mint {
            collection,
            chain,
            quantity,
            max_price,
            dry_run,
        }) => {
            let config = MintConfig::load(chain.as_deref(), quantity, max_price.as_deref())?;
            mint_runtime::run(config, &signer, parse_address(&collection)?, dry_run).await
        }
        Some(Command::Snipe {
            target,
            chain,
            protocol,
            buy_amount,
            executor,
            max_fee_eth,
            target_rank,
            watch_seconds,
            strict_price_protection,
            sell_probe,
            dry_run,
        }) => {
            let config = V3Config::load(V3CliOverrides {
                chain: Some(&chain),
                protocol: Some(&protocol),
                buy_amount: buy_amount.as_deref(),
                executor: executor.as_deref(),
                max_fee_eth: max_fee_eth.as_deref(),
                target_rank,
                watch_seconds,
                strict_price_protection,
                sell_probe,
            })?;
            v3_runtime::run(config, &signer, parse_address(&target)?, dry_run).await
        }
        None => {
            let config =
                Config::load_with_overrides(cli.buy_amount.as_deref(), cli.executor.as_deref())?;
            let target = cli
                .target
                .as_deref()
                .context("usage: open-sniper 0xTOKEN [--dry-run]")?;
            snipe(&config, &signer, parse_address(target)?, cli.dry_run).await
        }
    }
}

fn init_logging(verbose: bool) {
    let default = if verbose {
        "open_sniper=debug"
    } else {
        "open_sniper=error"
    };
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| default.into()))
        .with_target(false)
        .compact()
        .init();
}

fn parse_address(value: &str) -> Result<Address> {
    Address::from_str(value).context("invalid token address")
}

async fn setup(config: &Config, signer: &LocalSigner) -> Result<()> {
    let rpc = RpcClient::new(config.rpc_url.clone(), config.request_timeout)?;
    let sequencer = RpcClient::new(config.sequencer_rpc.clone(), config.request_timeout)?;
    rpc.verify_robinhood_mainnet().await?;
    println!("[OK] Wallet {}", signer.address());
    println!("[OK] RPC (chain ID 4663)");

    check_feed(&config.sequencer_feed).await?;
    println!("[OK] Sequencer Feed");
    sequencer.verify_submission_endpoint().await?;
    println!("[OK] Sequencer RPC");

    verify_executor(&rpc, config.executor, signer.address(), config.pool_manager).await?;
    println!("[OK] Executor");
    let balance = rpc.balance(signer.address()).await?;
    if balance < config.buy_amount {
        bail!(
            "wallet balance {} ETH is below configured buy amount",
            format_ether(balance)
        );
    }
    println!("[OK] Balance {} ETH", format_ether(balance));

    for (name, address) in [
        ("V4_POOL_MANAGER", config.pool_manager),
        ("V4_POSITION_MANAGER", config.position_manager),
        ("V4_UNIVERSAL_ROUTER", config.universal_router),
        ("WRAPPED_NATIVE_TOKEN", config.wrapped_native),
    ] {
        if rpc.code(address).await?.is_empty() {
            bail!("{name} has no deployed code at {address}");
        }
    }
    println!("[OK] V4 contracts");
    let (_telemetry, telemetry_worker) = Telemetry::start(
        config.telemetry_file.clone(),
        config.telemetry_capacity,
        config.telemetry_flush_interval,
        config.telemetry_max_bytes,
    )?;
    drop(telemetry_worker);
    println!("[OK] Telemetry {}", config.telemetry_file.display());
    println!("\nREADY");
    Ok(())
}

async fn check_feed(url: &str) -> Result<()> {
    let (mut socket, _) = tokio::time::timeout(Duration::from_secs(5), connect_async(url))
        .await
        .context("sequencer feed connection timed out")??;
    socket.close(None).await?;
    Ok(())
}

async fn preload(
    config: &Config,
    signer: &LocalSigner,
    target: Address,
) -> Result<(
    RpcClient,
    RpcClient,
    Option<RpcClient>,
    Arc<NonceManager>,
    TransactionTemplate,
    u8,
    U256,
    u128,
    Option<PonsProfile>,
)> {
    let rpc = RpcClient::new(config.rpc_url.clone(), config.request_timeout)?;
    let sequencer = RpcClient::new(config.sequencer_rpc.clone(), config.request_timeout)?;
    let fallback = config
        .fallback_submit_rpc
        .clone()
        .map(|url| RpcClient::new(url, config.request_timeout))
        .transpose()?;

    let ((), (), nonce, balance, (), token_code, token_decimals, gas_price) = tokio::try_join!(
        rpc.verify_robinhood_mainnet(),
        sequencer.verify_submission_endpoint(),
        rpc.pending_nonce(signer.address()),
        rpc.balance(signer.address()),
        verify_executor(&rpc, config.executor, signer.address(), config.pool_manager),
        rpc.code(target),
        rpc.token_decimals(target),
        rpc.gas_price(),
    )?;
    if balance < config.buy_amount {
        bail!("wallet balance is below BUY_AMOUNT_ETH before gas");
    }
    if token_code.is_empty() {
        bail!("target token is not deployed at startup");
    }
    let pons_profile = PonsProfile::discover(
        &rpc,
        target,
        config.wrapped_native,
        config.pool_manager,
        config.position_manager,
    )
    .await?;
    if token_decimals > 38 {
        bail!("token decimals above 38 are unsupported");
    }
    let max_fee = config
        .max_fee_per_gas
        .unwrap_or(gas_price.saturating_mul(2));
    if let Some(hook) = config.hook.address {
        let hook_code = rpc.code(hook).await?;
        if hook_code.is_empty() {
            bail!("configured HOOK_ADDRESS has no deployed bytecode");
        }
        let actual = keccak256(&hook_code);
        if actual != config.hook.expected_codehash {
            bail!(
                "configured hook codehash mismatch: expected {}, got {}",
                config.hook.expected_codehash,
                actual
            );
        }
    }
    let template = TransactionTemplate {
        chain_id: config.chain_id,
        to: config.executor,
        gas_limit: config.max_gas_limit,
        max_fee_per_gas: max_fee,
        max_priority_fee_per_gas: config.max_priority_fee_per_gas,
    };
    Ok((
        rpc,
        sequencer,
        fallback,
        Arc::new(NonceManager::new(nonce)),
        template,
        token_decimals,
        balance,
        gas_price,
        pons_profile,
    ))
}

#[derive(Clone, Debug)]
struct ChainSnapshot {
    balance: U256,
    gas_price: u128,
}

fn spawn_background_state(
    rpc: RpcClient,
    wallet: Address,
    nonce: Arc<NonceManager>,
    initial_balance: U256,
    initial_gas_price: u128,
    telemetry: Telemetry,
) -> watch::Receiver<ChainSnapshot> {
    let (sender, receiver) = watch::channel(ChainSnapshot {
        balance: initial_balance,
        gas_price: initial_gas_price,
    });
    tokio::spawn(async move {
        loop {
            match tokio::try_join!(
                rpc.balance(wallet),
                rpc.gas_price(),
                rpc.pending_nonce(wallet),
                rpc.block_number(),
            ) {
                Ok((balance, gas_price, pending_nonce, _head)) => {
                    nonce.resync(pending_nonce);
                    if sender.send(ChainSnapshot { balance, gas_price }).is_err() {
                        return;
                    }
                }
                Err(error) => {
                    telemetry.try_record(TelemetryEvent::Health {
                        component: "background_rpc",
                        level: HealthLevel::Warn,
                        message: error.to_string(),
                    });
                    tracing::warn!(%error, "background RPC state refresh failed");
                }
            }
            sleep(Duration::from_secs(1)).await;
        }
    });
    receiver
}

async fn snipe(
    config: &Config,
    signer: &LocalSigner,
    target: Address,
    dry_run: bool,
) -> Result<()> {
    let (telemetry, _telemetry_worker) = Telemetry::start(
        config.telemetry_file.clone(),
        config.telemetry_capacity,
        config.telemetry_flush_interval,
        config.telemetry_max_bytes,
    )?;
    println!("Target: {target}");
    println!("Wallet: {}", signer.address());
    println!("Buy amount: {} ETH", format_ether(config.buy_amount));
    println!("Telemetry: {}", config.telemetry_file.display());

    let preloaded = preload(config, signer, target).await;
    if let Err(error) = &preloaded {
        telemetry.try_record(TelemetryEvent::Health {
            component: "preload",
            level: HealthLevel::Error,
            message: error.to_string(),
        });
    }
    let (
        rpc,
        sequencer,
        fallback,
        nonce,
        template,
        token_decimals,
        initial_balance,
        initial_gas_price,
        pons_profile,
    ) = preloaded?;
    let background = spawn_background_state(
        rpc.clone(),
        signer.address(),
        nonce.clone(),
        initial_balance,
        initial_gas_price,
        telemetry.clone(),
    );
    let mut detector = Detector::new(
        target,
        config.position_manager,
        config.pool_manager,
        config.allowed_quotes.iter().copied().collect(),
    );
    let mut pons = pons_profile.map(|profile| profile.spawn(rpc.clone()));
    let (feed_sender, mut feed_receiver) = mpsc::channel(32);
    let feed_options = FeedOptions {
        url: config.sequencer_feed.clone(),
        chain_id: config.chain_id,
        allowed_signers: config.feed_signers.clone(),
        reconnect_initial: config.feed_reconnect_initial,
        telemetry: Some(telemetry.clone()),
    };
    let feed_telemetry = telemetry.clone();
    tokio::spawn(async move {
        if let Err(error) = run_feed(feed_options, feed_sender).await {
            feed_telemetry.try_record(TelemetryEvent::Health {
                component: "sequencer_feed",
                level: HealthLevel::Error,
                message: error.to_string(),
            });
            tracing::error!(%error, "feed task stopped");
        }
    });
    println!("\nConnected to sequencer feed");
    println!("WAITING: token launch");
    telemetry.try_record(TelemetryEvent::Lifecycle {
        state: LifecycleState::Waiting,
        target,
    });

    while let Some(block) = feed_receiver.recv().await {
        if !block.live {
            continue;
        }
        for transaction in &block.transactions {
            let detection_start = Instant::now();
            let inspected = if let Some(pons) = &mut pons {
                match pons.inspect(transaction) {
                    Ok(Some(candidate)) => Ok(Some(candidate)),
                    Ok(None) => detector.inspect(transaction),
                    Err(error) => Err(error),
                }
            } else {
                detector.inspect(transaction)
            };
            let candidate = match inspected {
                Ok(Some(candidate)) => candidate,
                Ok(None) => continue,
                Err(error) => {
                    let detected_at = Instant::now();
                    let timings =
                        stage_timings(&block, detection_start, detected_at, None, None, None);
                    telemetry.try_record(opportunity_event(
                        OpportunityStatus::Rejected,
                        target,
                        block.sequence,
                        transaction.hash,
                        config,
                        None,
                        None,
                        None,
                        Some(error.to_string()),
                        timings,
                    ));
                    println!("REJECTED: {error}");
                    return Ok(());
                }
            };
            let detected_at = Instant::now();
            let risk_start = Instant::now();
            let decision = match analyze(config, &candidate) {
                Ok(decision) => decision,
                Err(error) => {
                    let decision_at = Instant::now();
                    let timings = stage_timings(
                        &block,
                        detection_start,
                        detected_at,
                        Some((risk_start, decision_at)),
                        None,
                        None,
                    );
                    telemetry.try_record(opportunity_event(
                        OpportunityStatus::Rejected,
                        target,
                        block.sequence,
                        transaction.hash,
                        config,
                        Some(&candidate),
                        None,
                        None,
                        Some(error.to_string()),
                        timings,
                    ));
                    println!("REJECTED: {error}");
                    return Ok(());
                }
            };
            let decision_at = Instant::now();
            let snapshot = background.borrow().clone();
            let max_fee = config
                .max_fee_per_gas
                .unwrap_or(snapshot.gas_price.saturating_mul(2));
            let worst_gas = U256::from(config.max_gas_limit) * U256::from(max_fee);
            if snapshot.balance < decision.max_spend.saturating_add(worst_gas) {
                let reason = "refreshed wallet balance cannot cover spend plus gas ceiling";
                telemetry.try_record(opportunity_event(
                    OpportunityStatus::Rejected,
                    target,
                    block.sequence,
                    transaction.hash,
                    config,
                    Some(&candidate),
                    Some(&decision),
                    None,
                    Some(reason.into()),
                    stage_timings(
                        &block,
                        detection_start,
                        detected_at,
                        Some((risk_start, decision_at)),
                        None,
                        None,
                    ),
                ));
                println!("REJECTED: refreshed wallet balance cannot cover spend plus gas ceiling");
                return Ok(());
            }
            let reserved_nonce = nonce.reserve();
            let max_block = block.sequence.saturating_add(config.max_block_delay);
            let (buy_hook_data, sell_hook_data) = match &candidate.source {
                open_sniper::detector::LaunchSource::Verified { .. } => (Vec::new(), Vec::new()),
                open_sniper::detector::LaunchSource::DirectV4
                    if decision.expected_hook_codehash != B256::ZERO =>
                {
                    (config.hook.buy_data.clone(), config.hook.sell_data.clone())
                }
                open_sniper::detector::LaunchSource::DirectV4 => (Vec::new(), Vec::new()),
            };
            let call = SnipeCall {
                pool_key: candidate.pool.key.clone(),
                zero_for_one: candidate.direction.zero_for_one,
                amount_in: config.buy_amount,
                min_amount_out: decision.min_amount_out,
                sqrt_price_limit_x96: decision.sqrt_price_limit_x96,
                max_block_number: max_block,
                max_spend: decision.max_spend,
                expected_pool_id: candidate.pool.key.id(),
                expected_hook_codehash: decision.expected_hook_codehash,
                expected_buy_hook_data_hash: keccak256(&buy_hook_data),
                expected_sell_hook_data_hash: keccak256(&sell_hook_data),
                enable_sell_probe: config.enable_sell_probe,
                sell_probe_bps: config.sell_probe_bps,
                min_probe_return_bps: config.min_probe_return_bps,
                buy_hook_data,
                sell_hook_data,
            };
            let encode_start = Instant::now();
            let mut current_template = template.clone();
            current_template.max_fee_per_gas = max_fee;
            let signed = match current_template.sign_snipe(signer, reserved_nonce, &call) {
                Ok(signed) => signed,
                Err(error) => {
                    let signed_at = Instant::now();
                    telemetry.try_record(opportunity_event(
                        OpportunityStatus::Rejected,
                        target,
                        block.sequence,
                        transaction.hash,
                        config,
                        Some(&candidate),
                        Some(&decision),
                        None,
                        Some(format!("transaction signing failed: {error}")),
                        stage_timings(
                            &block,
                            detection_start,
                            detected_at,
                            Some((risk_start, decision_at)),
                            Some((encode_start, signed_at)),
                            None,
                        ),
                    ));
                    println!("REJECTED: transaction signing failed: {error}");
                    return Ok(());
                }
            };
            let signed_at = Instant::now();
            if dry_run {
                let timings = stage_timings(
                    &block,
                    detection_start,
                    detected_at,
                    Some((risk_start, decision_at)),
                    Some((encode_start, signed_at)),
                    None,
                );
                telemetry.try_record(opportunity_event(
                    OpportunityStatus::DryRun,
                    target,
                    block.sequence,
                    transaction.hash,
                    config,
                    Some(&candidate),
                    Some(&decision),
                    Some(signed.hash),
                    None,
                    timings.clone(),
                ));
                println!("DETECTED: V4 pool launch");
                print_dry_run_decision(config, &candidate, &decision);
                print_metrics(&timings);
                println!(
                    "DRY RUN: signed transaction {} was not broadcast",
                    signed.hash
                );
                return Ok(());
            }

            // No console or file I/O is allowed between signing and spawning the
            // direct sequencer request. Telemetry begins only after submit_async.
            let send_started = Instant::now();
            let mut submission = submit_async(signed.clone(), sequencer, fallback);
            let timings = stage_timings(
                &block,
                detection_start,
                detected_at,
                Some((risk_start, decision_at)),
                Some((encode_start, signed_at)),
                Some(send_started),
            );
            telemetry.try_record(opportunity_event(
                OpportunityStatus::SubmissionStarted,
                target,
                block.sequence,
                transaction.hash,
                config,
                Some(&candidate),
                Some(&decision),
                Some(signed.hash),
                None,
                timings.clone(),
            ));
            let response_telemetry = telemetry.clone();
            let signal_received_at = block.received_at;
            let signed_hash = signed.hash;
            let pool_id = candidate.pool.key.id();
            let hook = candidate.pool.key.hooks;
            let active_liquidity = candidate.pool.liquidity;
            let average_premium_bps = decision.average_price_premium_bps;
            let response_timings = timings;
            let mut response_task = tokio::spawn(async move {
                let mut report_printed = false;
                while let Some(response) = submission.responses.recv().await {
                    let accepted = response.result.is_ok();
                    let error = response.result.as_ref().err().map(ToString::to_string);
                    response_telemetry.try_record(TelemetryEvent::Submission {
                        endpoint: response.endpoint.clone(),
                        tx_hash: signed_hash,
                        accepted,
                        error,
                        reference_kind: "sequencer_feed",
                        signal_to_request_start_us: elapsed_us(
                            signal_received_at,
                            response.started_at,
                        ),
                        deadline_to_request_start_us: None,
                        request_us: elapsed_us(response.started_at, response.completed_at),
                        signal_to_response_us: elapsed_us(
                            signal_received_at,
                            response.completed_at,
                        ),
                    });
                    if !report_printed {
                        println!("\nDETECTED: V4 pool launch");
                        println!("Pool: {pool_id}");
                        println!("Liquidity: PASS (active {active_liquidity})");
                        if hook == Address::ZERO {
                            println!("Hook: PASS (zero address, empty hookData)");
                        } else {
                            println!("Hook: PASS ({hook})");
                        }
                        println!("Price: PASS (average premium {average_premium_bps} bps)");
                        println!("Risk: PASS");
                        print_metrics(&response_timings);
                        report_printed = true;
                    }
                    match response.result {
                        Ok(hash) => println!("SUBMITTED: {hash} via {}", response.endpoint),
                        Err(error) => {
                            println!("SUBMISSION REJECTED by {}: {error}", response.endpoint)
                        }
                    }
                }
            });
            // Yield immediately with no console/file I/O so the newly spawned
            // sequencer request can be polled before receipt verification.
            tokio::task::yield_now().await;
            let receipt_result = watch_receipt(&rpc, signed.hash, token_decimals, &telemetry).await;
            if tokio::time::timeout(config.request_timeout, &mut response_task)
                .await
                .is_err()
            {
                response_task.abort();
                telemetry.try_record(TelemetryEvent::Health {
                    component: "submission",
                    level: HealthLevel::Warn,
                    message: format!("{}: submission response task timed out", signed.hash),
                });
            }
            telemetry.try_record(TelemetryEvent::Lifecycle {
                state: LifecycleState::ShuttingDown,
                target,
            });
            if telemetry.dropped_events() != 0 {
                println!("Telemetry dropped events: {}", telemetry.dropped_events());
            }
            receipt_result?;
            return Ok(());
        }
    }
    telemetry.try_record(TelemetryEvent::Health {
        component: "sequencer_feed",
        level: HealthLevel::Error,
        message: "feed task ended".into(),
    });
    Err(anyhow!("sequencer feed task ended"))
}

async fn run_replay(config: &Config, signer: &LocalSigner, fixture: PathBuf) -> Result<()> {
    let blocks = open_sniper::feed::replay(&fixture, config.chain_id, &config.feed_signers)?;
    println!("Replay: {} blocks (broadcast disabled)", blocks.len());
    // Replay uses the same startup and hot path; `--dry-run` behavior is forced.
    let _ = signer;
    let mut detector = Detector::for_replay(
        config.position_manager,
        config.pool_manager,
        config.allowed_quotes.iter().copied().collect(),
    );
    let mut found = 0;
    for block in blocks {
        for transaction in &block.transactions {
            match detector.inspect(transaction) {
                Ok(Some(candidate)) => {
                    found += 1;
                    println!(
                        "DETECTED pool {} in block {}",
                        candidate.pool.key.id(),
                        block.sequence
                    );
                }
                Ok(None) => {}
                Err(error) => println!("REJECTED: {error}"),
            }
        }
    }
    println!("Replay complete: {found} candidate(s), 0 broadcasts");
    Ok(())
}

fn print_dry_run_decision(
    config: &Config,
    candidate: &open_sniper::detector::LaunchCandidate,
    decision: &open_sniper::risk::RiskDecision,
) {
    println!("\nPool: {}", candidate.pool.key.id());
    match &candidate.source {
        open_sniper::detector::LaunchSource::Verified {
            name, locked_quote, ..
        } => println!("Graduation: VERIFIED ({name}, locked quote {locked_quote})"),
        open_sniper::detector::LaunchSource::DirectV4 => {
            println!("Launch: direct V4")
        }
    }
    println!("Liquidity: PASS (active {})", candidate.pool.liquidity);
    if candidate.pool.key.hooks == Address::ZERO {
        println!("Hook: PASS (zero address, empty hookData)");
    } else {
        let (buy_len, sell_len) = match &candidate.source {
            open_sniper::detector::LaunchSource::Verified { .. } => (0, 0),
            open_sniper::detector::LaunchSource::DirectV4
                if decision.expected_hook_codehash != B256::ZERO =>
            {
                (config.hook.buy_data.len(), config.hook.sell_data.len())
            }
            open_sniper::detector::LaunchSource::DirectV4 => (0, 0),
        };
        println!(
            "Hook: PASS ({}; buy/sell hookData {}/{})",
            candidate.pool.key.hooks, buy_len, sell_len
        );
    }
    println!(
        "Price: PASS (average premium {} bps)",
        decision.average_price_premium_bps
    );
    println!("Risk: PASS");
    println!("Predicted amountOut: {}", decision.simulation.amount_out);
    println!("Launch sqrtPriceX96: {}", decision.launch_sqrt_price_x96);
    println!("Hard sqrtPriceLimitX96: {}", decision.sqrt_price_limit_x96);
    println!(
        "Final sqrtPriceX96: {}",
        decision.simulation.final_sqrt_price_x96
    );
    println!("Final tick: {}", decision.simulation.final_tick);
    println!("Price impact: {} bps", decision.final_price_impact_bps);
    println!("minOut absolute: {}", decision.min_amount_out_absolute);
    println!("minOut simulation: {}", decision.min_amount_out_simulation);
    println!("minAmountOut: {}", decision.min_amount_out);
    println!(
        "Probe in/returned: {}/{}",
        decision.probe_amount_in, decision.probe_quote_returned
    );
    println!("Main amount in: {}", decision.main_amount_in);
}

fn stage_timings(
    block: &FeedBlock,
    detection_start: Instant,
    detected: Instant,
    risk: Option<(Instant, Instant)>,
    encoding: Option<(Instant, Instant)>,
    send_started: Option<Instant>,
) -> StageTimings {
    StageTimings {
        feed_decode_us: elapsed_us(block.received_at, block.decoded_at),
        decoded_to_inspect_us: elapsed_us(block.decoded_at, detection_start),
        detect_us: elapsed_us(detection_start, detected),
        risk_us: risk.map(|(start, end)| elapsed_us(start, end)),
        encode_sign_us: encoding.map(|(start, end)| elapsed_us(start, end)),
        signal_to_send_us: send_started.map(|send| elapsed_us(block.received_at, send)),
    }
}

#[allow(clippy::too_many_arguments)]
fn opportunity_event(
    status: OpportunityStatus,
    target: Address,
    sequence: u64,
    launch_tx_hash: B256,
    config: &Config,
    candidate: Option<&LaunchCandidate>,
    decision: Option<&RiskDecision>,
    signed_tx_hash: Option<B256>,
    reason: Option<String>,
    timings: StageTimings,
) -> TelemetryEvent {
    TelemetryEvent::Opportunity {
        status,
        target,
        sequence,
        launch_tx_hash,
        pool_id: candidate.map(|candidate| candidate.pool.key.id()),
        hook: candidate.map(|candidate| candidate.pool.key.hooks),
        currency0: candidate.map(|candidate| candidate.pool.key.currency0),
        currency1: candidate.map(|candidate| candidate.pool.key.currency1),
        fee: candidate.map(|candidate| candidate.pool.key.fee),
        tick_spacing: candidate.map(|candidate| candidate.pool.key.tick_spacing),
        zero_for_one: candidate.map(|candidate| candidate.direction.zero_for_one),
        positions: candidate.map(|candidate| candidate.positions),
        launch_source: candidate.map(|candidate| match &candidate.source {
            open_sniper::detector::LaunchSource::Verified { name, .. } => *name,
            open_sniper::detector::LaunchSource::DirectV4 => "direct-v4",
        }),
        locked_quote: candidate.and_then(|candidate| match &candidate.source {
            open_sniper::detector::LaunchSource::Verified { locked_quote, .. } => {
                Some(*locked_quote)
            }
            open_sniper::detector::LaunchSource::DirectV4 => None,
        }),
        signed_tx_hash,
        expected_hook_codehash: decision.map_or(config.hook.expected_codehash, |decision| {
            decision.expected_hook_codehash
        }),
        sell_probe_enabled: config.enable_sell_probe,
        amount_in: config.buy_amount,
        predicted_amount_out: decision.map(|decision| decision.simulation.amount_out),
        min_amount_out: decision.map(|decision| decision.min_amount_out),
        launch_sqrt_price_x96: decision.map(|decision| decision.launch_sqrt_price_x96),
        final_sqrt_price_x96: decision.map(|decision| decision.simulation.final_sqrt_price_x96),
        final_tick: decision.map(|decision| decision.simulation.final_tick),
        ticks_crossed: decision.map(|decision| decision.simulation.ticks_crossed),
        average_price_premium_bps: decision.map(|decision| decision.average_price_premium_bps),
        final_price_impact_bps: decision.map(|decision| decision.final_price_impact_bps),
        reason,
        timings,
    }
}

fn elapsed_us(start: Instant, end: Instant) -> u64 {
    u64::try_from(end.saturating_duration_since(start).as_micros()).unwrap_or(u64::MAX)
}

fn print_metrics(timings: &StageTimings) {
    println!("\ndecode:    {:>8} µs", timings.feed_decode_us);
    println!("detect:    {:>8} µs", timings.detect_us);
    if let Some(risk) = timings.risk_us {
        println!("simulate+risk:{risk:>5} µs");
    }
    if let Some(sign) = timings.encode_sign_us {
        println!("encode+sign:{sign:>6} µs");
    }
    if let Some(signal_to_send) = timings.signal_to_send_us {
        println!("signal→send:{signal_to_send:>7} µs");
    }
}

async fn watch_receipt(
    rpc: &RpcClient,
    hash: B256,
    token_decimals: u8,
    telemetry: &Telemetry,
) -> Result<()> {
    for _ in 0..120 {
        let receipt = match rpc.receipt(hash).await {
            Ok(receipt) => receipt,
            Err(error) => {
                telemetry.try_record(TelemetryEvent::Health {
                    component: "receipt_watcher",
                    level: HealthLevel::Warn,
                    message: format!("{hash}: {error}"),
                });
                return Err(error);
            }
        };
        if let Some(receipt) = receipt {
            let success = receipt.status.as_deref() == Some("0x1");
            let status = if success { "CONFIRMED" } else { "REVERTED" };
            let mut spent = None;
            let mut received = None;
            println!(
                "{status}: block {} gas {}",
                receipt.block_number.as_deref().unwrap_or("unknown"),
                receipt.gas_used.as_deref().unwrap_or("unknown")
            );
            if success {
                let bought_topic = keccak256(b"Bought(bytes32,uint256,uint256)");
                if let Some(log) = receipt
                    .logs
                    .iter()
                    .find(|log| log.topics.first() == Some(&bought_topic))
                {
                    let data = hex::decode(log.data.strip_prefix("0x").unwrap_or(&log.data))?;
                    if data.len() >= 64 {
                        let bought_spent = U256::from_be_slice(&data[..32]);
                        let bought_received = U256::from_be_slice(&data[32..64]);
                        spent = Some(bought_spent);
                        received = Some(bought_received);
                        println!("Bought:");
                        println!("Spent: {} ETH", format_ether(bought_spent));
                        println!(
                            "Received: {} TOKEN",
                            format_units(bought_received, token_decimals)?
                        );
                        if !bought_received.is_zero() {
                            let scale = U256::from(10).pow(U256::from(token_decimals));
                            let average_x18 = bought_spent * scale / bought_received;
                            println!(
                                "Average price: {} ETH/TOKEN",
                                format_units(average_x18, 18)?
                            );
                        }
                    }
                }
            }
            telemetry.try_record(TelemetryEvent::Receipt {
                tx_hash: hash,
                status: status.into(),
                block_number: receipt.block_number,
                gas_used: receipt.gas_used,
                spent,
                received,
            });
            return Ok(());
        }
        sleep(Duration::from_millis(500)).await;
    }
    let reason = "receipt not available before timeout; transaction may still be pending";
    telemetry.try_record(TelemetryEvent::Health {
        component: "receipt_watcher",
        level: HealthLevel::Warn,
        message: format!("{hash}: {reason}"),
    });
    bail!(reason)
}
