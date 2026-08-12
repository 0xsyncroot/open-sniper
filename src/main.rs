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
    detector::Detector,
    feed::{FeedOptions, run as run_feed},
    nonce::NonceManager,
    risk::{TokenAssessment, analyze},
    signer::LocalSigner,
    submit::{RpcClient, submit_async, verify_executor},
    tx::{SnipeCall, TransactionTemplate},
};
use tokio::{
    sync::{mpsc, watch},
    time::sleep,
};
use tokio_tungstenite::connect_async;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(version, about)]
struct Cli {
    /// Target ERC-20 token address.
    target: Option<String>,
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
    /// Verify all configured endpoints, contracts and wallet state.
    Setup,
    /// Decode and evaluate a saved sequencer feed fixture without broadcasting.
    Replay { fixture: PathBuf },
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
    let config = Config::load()?;
    let signer = LocalSigner::from_hex(load_private_key()?)?;

    match cli.command {
        Some(Command::Setup) => setup(&config, &signer).await,
        Some(Command::Replay { fixture }) => run_replay(&config, &signer, fixture).await,
        None => {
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
        "open_sniper=warn"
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
    TokenAssessment,
    u8,
    U256,
    u128,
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
    let token = TokenAssessment::from_bytecode(&token_code, &config.known_token_codehashes);
    if token.bytecode_len == 0 {
        bail!("target token is not deployed at startup");
    }
    if token.proxy_or_delegatecall || !token.allowlisted {
        bail!(
            "strict mode refuses target token codehash {}",
            token.codehash
        );
    }
    if token_decimals > 38 {
        bail!("strict mode rejects token decimals above 38");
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
        token,
        token_decimals,
        balance,
        gas_price,
    ))
}

#[derive(Clone, Debug)]
struct ChainSnapshot {
    balance: U256,
    gas_price: u128,
    updated_at: Instant,
}

fn spawn_background_state(
    rpc: RpcClient,
    wallet: Address,
    nonce: Arc<NonceManager>,
    initial_balance: U256,
    initial_gas_price: u128,
) -> watch::Receiver<ChainSnapshot> {
    let (sender, receiver) = watch::channel(ChainSnapshot {
        balance: initial_balance,
        gas_price: initial_gas_price,
        updated_at: Instant::now(),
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
                    if sender
                        .send(ChainSnapshot {
                            balance,
                            gas_price,
                            updated_at: Instant::now(),
                        })
                        .is_err()
                    {
                        return;
                    }
                }
                Err(error) => tracing::warn!(%error, "background RPC state refresh failed"),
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
    println!("Target: {target}");
    println!("Wallet: {}", signer.address());
    println!("Buy amount: {} ETH", format_ether(config.buy_amount));

    let (
        rpc,
        sequencer,
        fallback,
        nonce,
        template,
        token,
        token_decimals,
        initial_balance,
        initial_gas_price,
    ) = preload(config, signer, target).await?;
    let background = spawn_background_state(
        rpc.clone(),
        signer.address(),
        nonce.clone(),
        initial_balance,
        initial_gas_price,
    );
    let mut detector = Detector::new(
        target,
        config.position_manager,
        config.pool_manager,
        config.allowed_quotes.iter().copied().collect(),
    );
    let (feed_sender, mut feed_receiver) = mpsc::channel(32);
    let feed_options = FeedOptions {
        url: config.sequencer_feed.clone(),
        chain_id: config.chain_id,
        allowed_signers: config.feed_signers.clone(),
        reconnect_initial: config.feed_reconnect_initial,
    };
    tokio::spawn(async move {
        if let Err(error) = run_feed(feed_options, feed_sender).await {
            tracing::error!(%error, "feed task stopped");
        }
    });
    println!("\nConnected to sequencer feed");
    println!("WAITING: token launch");

    while let Some(block) = feed_receiver.recv().await {
        if !block.live {
            continue;
        }
        for transaction in &block.transactions {
            let detection_start = Instant::now();
            let candidate = match detector.inspect(transaction) {
                Ok(Some(candidate)) => candidate,
                Ok(None) => continue,
                Err(error) => {
                    println!("REJECTED: {error}");
                    return Ok(());
                }
            };
            let detected_at = Instant::now();
            println!("DETECTED: V4 pool launch");
            println!("ANALYZING");
            let risk_start = Instant::now();
            let decision = match analyze(config, &candidate, &token) {
                Ok(decision) => decision,
                Err(error) => {
                    println!("REJECTED: {error}");
                    return Ok(());
                }
            };
            let decision_at = Instant::now();
            let snapshot = background.borrow().clone();
            if snapshot.updated_at.elapsed() > Duration::from_secs(3) {
                println!("REJECTED: background RPC state is stale");
                return Ok(());
            }
            let max_fee = config
                .max_fee_per_gas
                .unwrap_or(snapshot.gas_price.saturating_mul(2));
            let worst_gas = U256::from(config.max_gas_limit) * U256::from(max_fee);
            if snapshot.balance < decision.max_spend.saturating_add(worst_gas) {
                println!("REJECTED: refreshed wallet balance cannot cover spend plus gas ceiling");
                return Ok(());
            }
            let reserved_nonce = nonce.reserve();
            let max_block = block.sequence.saturating_add(config.max_block_delay);
            let call = SnipeCall {
                pool_key: candidate.pool.key.clone(),
                zero_for_one: candidate.direction.zero_for_one,
                amount_in: config.buy_amount,
                min_amount_out: decision.min_amount_out,
                sqrt_price_limit_x96: decision.sqrt_price_limit_x96,
                max_block_number: max_block,
                max_spend: decision.max_spend,
                expected_pool_id: candidate.pool.key.id(),
                expected_hook_codehash: config.hook.expected_codehash,
                expected_buy_hook_data_hash: config.hook.buy_data_hash(),
                expected_sell_hook_data_hash: config.hook.sell_data_hash(),
                enable_sell_probe: config.enable_sell_probe,
                sell_probe_bps: config.sell_probe_bps,
                min_probe_return_bps: config.min_probe_return_bps,
                buy_hook_data: config.hook.buy_data.clone(),
                sell_hook_data: config.hook.sell_data.clone(),
            };
            let encode_start = Instant::now();
            let mut current_template = template.clone();
            current_template.max_fee_per_gas = max_fee;
            let signed = current_template.sign_snipe(signer, reserved_nonce, &call)?;
            let signed_at = Instant::now();

            print_decision(config, &candidate, &decision, dry_run);
            print_metrics(
                block.received_at,
                block.decoded_at,
                detection_start,
                detected_at,
                risk_start,
                decision_at,
                encode_start,
                signed_at,
                None,
            );
            if dry_run {
                println!(
                    "DRY RUN: signed transaction {} was not broadcast",
                    signed.hash
                );
                return Ok(());
            }

            println!("\nSUBMITTING");
            let send_started = Instant::now();
            let mut submission = submit_async(signed.clone(), sequencer, fallback);
            println!("SUBMITTED: {}", signed.hash);
            print_metrics(
                block.received_at,
                block.decoded_at,
                detection_start,
                detected_at,
                risk_start,
                decision_at,
                encode_start,
                signed_at,
                Some(send_started),
            );
            let response_task = tokio::spawn(async move {
                while let Some((endpoint, result)) = submission.responses.recv().await {
                    match result {
                        Ok(hash) => tracing::info!(%endpoint, %hash, "submission accepted"),
                        Err(error) => tracing::warn!(%endpoint, %error, "submission rejected"),
                    }
                }
            });
            watch_receipt(&rpc, signed.hash, token_decimals).await?;
            response_task.abort();
            return Ok(());
        }
    }
    Err(anyhow!("sequencer feed task ended"))
}

async fn run_replay(config: &Config, signer: &LocalSigner, fixture: PathBuf) -> Result<()> {
    let blocks = open_sniper::feed::replay(&fixture, config.chain_id, &config.feed_signers)?;
    println!("Replay: {} blocks (broadcast disabled)", blocks.len());
    // Replay uses the same strict startup and hot path; `--dry-run` behavior is forced.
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

fn print_decision(
    config: &Config,
    candidate: &open_sniper::detector::LaunchCandidate,
    decision: &open_sniper::risk::RiskDecision,
    dry: bool,
) {
    println!("\nPool: {}", candidate.pool.key.id());
    println!("Liquidity: PASS (active {})", candidate.pool.liquidity);
    if candidate.pool.key.hooks == Address::ZERO {
        println!("Hook: PASS (zero address, empty hookData)");
    } else {
        println!(
            "Hook: PASS ({}; buy/sell hookData {}/{})",
            candidate.pool.key.hooks,
            config.hook.buy_data.len(),
            config.hook.sell_data.len()
        );
    }
    println!(
        "Price: PASS (average premium {} bps)",
        decision.average_price_premium_bps
    );
    println!("Risk: PASS");
    if dry {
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
}

#[allow(clippy::too_many_arguments)]
fn print_metrics(
    received: Instant,
    decoded: Instant,
    detection_start: Instant,
    detected: Instant,
    risk_start: Instant,
    decision: Instant,
    encode_start: Instant,
    signed: Instant,
    send_started: Option<Instant>,
) {
    println!(
        "\ndecode:    {:>8} µs",
        decoded.duration_since(received).as_micros()
    );
    println!(
        "detect:    {:>8} µs",
        detected.duration_since(detection_start).as_micros()
    );
    println!(
        "simulate+risk:{:>5} µs",
        decision.duration_since(risk_start).as_micros()
    );
    println!(
        "encode+sign:{:>6} µs",
        signed.duration_since(encode_start).as_micros()
    );
    if let Some(send) = send_started {
        println!(
            "signal→send:{:>7} µs",
            send.duration_since(received).as_micros()
        );
    }
}

async fn watch_receipt(rpc: &RpcClient, hash: B256, token_decimals: u8) -> Result<()> {
    for _ in 0..120 {
        if let Some(receipt) = rpc.receipt(hash).await? {
            let success = receipt.status.as_deref() == Some("0x1");
            let status = if success { "CONFIRMED" } else { "REVERTED" };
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
                        let spent = U256::from_be_slice(&data[..32]);
                        let received = U256::from_be_slice(&data[32..64]);
                        println!("Bought:");
                        println!("Spent: {} ETH", format_ether(spent));
                        println!(
                            "Received: {} TOKEN",
                            format_units(received, token_decimals)?
                        );
                        if !received.is_zero() {
                            let scale = U256::from(10).pow(U256::from(token_decimals));
                            let average_x18 = spent * scale / received;
                            println!(
                                "Average price: {} ETH/TOKEN",
                                format_units(average_x18, 18)?
                            );
                        }
                    }
                }
            }
            return Ok(());
        }
        sleep(Duration::from_millis(500)).await;
    }
    bail!("receipt not available before timeout; transaction may still be pending")
}
