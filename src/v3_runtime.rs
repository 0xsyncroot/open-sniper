use std::time::{Duration, Instant};

use alloy_primitives::{
    Address, B256, U256, keccak256,
    utils::{format_ether, format_units},
};
use anyhow::{Context, Result, bail};
use tokio::{
    sync::mpsc,
    sync::watch,
    time::{MissedTickBehavior, interval, sleep},
};

use crate::{
    nonce::NonceManager,
    signer::LocalSigner,
    submit::{Receipt, RpcClient, SubmissionFanout, verify_v3_executor},
    telemetry::{
        HealthLevel, LifecycleState, OpportunityStatus, StageTimings, Telemetry, TelemetryEvent,
    },
    tx::{SignedTransaction, TransactionTemplate, V3SnipeCall},
    v3::{
        EventDetector, V3LaunchCandidate, V3PoolDescriptor, V3PoolKey, V3PoolState,
        compute_pool_address, event_topics,
    },
    v3_config::{V3Config, V3FeeMode},
    v3_feed::{
        FeedSource, FeedStatus, PreconfirmedLog, ShadowTransaction, run_pending_logs,
        run_shadow_transactions,
    },
    v3_risk::{self, V3RiskDecision},
};

const FEE_HISTORY_BLOCKS: u64 = 20;
const FEE_HISTORY_PERCENTILE: f64 = 95.0;
const ADAPTIVE_BUMP_BPS: u128 = 11_000;
const FEE_BPS: u128 = 10_000;
// Base requires at least a 10% fee bump for same-nonce replacement. Use
// 12.5% to leave deterministic integer-rounding/provider-policy headroom.
const REPLACEMENT_BUMP_BPS: u128 = 1_250;
const SUBMISSION_STATUS_POLL: Duration = Duration::from_millis(50);
const REPLACEMENT_RETRY_BACKOFF: Duration = Duration::from_millis(100);
const REPLACEMENT_ESCALATION_INTERVAL: Duration = Duration::from_millis(200);
const COMPETITIVE_SAMPLE_LIMIT: usize = 512;
const L1_FEE_UNSIGNED_SIZE_BOUND: usize = 512;
const CHAIN_SNAPSHOT_MAX_AGE: Duration = Duration::from_secs(3);
const APPROVAL_GAS_LIMIT: u64 = 100_000;
const ATOMIC_FEED_ACK_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Debug)]
struct ChainSnapshot {
    updated_at: Instant,
    eth_balance: U256,
    quote_balance: U256,
    quote_allowance: U256,
    head: u64,
    pending_nonce: u64,
    next_base_fee: u128,
    suggested_priority: u128,
    history_priority: u128,
    l1_fee_upper_bound: U256,
    operator_fee_upper_bound: U256,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FeeDecision {
    priority_fee_per_gas: u128,
    max_fee_per_gas: u128,
    worst_case_total_fee: U256,
    estimated_competitive_rank: Option<usize>,
}

#[derive(Clone, Copy, Debug)]
struct CompetitiveFeeSample {
    max_fee_per_gas: u128,
    max_priority_fee_per_gas: u128,
}

#[derive(Clone, Debug, Default)]
struct CompetitiveFeeWindow {
    samples: Vec<CompetitiveFeeSample>,
}

struct CandidateSignal {
    candidate: V3LaunchCandidate,
    log: PreconfirmedLog,
    detection_start: Instant,
    detected_at: Instant,
    competitive_fees: CompetitiveFeeWindow,
    reference_kind: &'static str,
}

struct ReplacementState {
    current_signed: SignedTransaction,
    current_fee: FeeDecision,
    known_hashes: Vec<B256>,
    last_attempted_fee: Option<(FeeDecision, Instant)>,
    last_cap_error: Option<String>,
    submitted_at: Instant,
}

struct ApprovalContext<'a> {
    signer: &'a LocalSigner,
    rpc: &'a RpcClient,
    submit_rpc: &'a RpcClient,
    fanout: &'a SubmissionFanout,
    telemetry: &'a Telemetry,
    dry_run: bool,
}

#[derive(Clone, Copy)]
struct WalletQuoteContext {
    wallet: Address,
    quote_token: Address,
    executor: Address,
    gas_limit: u64,
}

impl CompetitiveFeeWindow {
    fn prior_to(&mut self, transaction: &ShadowTransaction) -> Self {
        let prior = self.clone();
        self.observe(transaction);
        prior
    }

    fn observe(&mut self, transaction: &ShadowTransaction) {
        self.samples.push(CompetitiveFeeSample {
            max_fee_per_gas: transaction.max_fee_per_gas,
            max_priority_fee_per_gas: transaction.max_priority_fee_per_gas,
        });
        if self.samples.len() > COMPETITIVE_SAMPLE_LIMIT {
            self.samples
                .drain(..self.samples.len() - COMPETITIVE_SAMPLE_LIMIT);
        }
    }
}

pub async fn run(
    config: V3Config,
    signer: &LocalSigner,
    target: Address,
    dry_run: bool,
) -> Result<()> {
    if target == config.quote_token {
        bail!("target token cannot be Base native USDC");
    }
    validate_live_fee_policy(&config, dry_run)?;
    let (telemetry, _worker) = Telemetry::start(
        config.telemetry_file.clone(),
        config.telemetry_capacity,
        config.telemetry_flush_interval,
        config.telemetry_max_bytes,
    )?;
    println!("Mode: Base Uniswap V3 atomic Flashblocks sniper");
    println!("Target: {target}");
    println!("Wallet: {}", signer.address());
    println!(
        "Buy amount: {} USDC",
        format_units(config.buy_amount, 6).context("format USDC buy amount")?
    );
    println!("Executor: {}", config.executor);
    println!("Primary feed: {}", config.feed_url);
    println!("Atomic feed: {}", config.shadow_feed_url);
    println!("Fee mode: {:?}", config.fee_mode);
    println!("Competitive target: top {}", config.competitive_target_rank);
    if config.fee_mode == V3FeeMode::Adaptive {
        println!(
            "Replacement bidding: active; same nonce, 12.5% minimum bump, deadline/cap enforced"
        );
    } else {
        println!("Replacement bidding: disabled in fixed fee mode");
    }
    if config.strict_price_protection {
        println!("Execution policy: strict configured launch-price/depth caps");
    } else {
        println!("Execution policy: full configured amount; self-impact/depth cap disabled");
    }
    if let Some(max_fee) = config.max_transaction_fee {
        println!(
            "Maximum total transaction fee: {} ETH",
            format_ether(max_fee)
        );
    }
    if config.enable_sell_probe {
        println!("Swap path: atomic sell-probe plus main buy");
    } else {
        println!("Swap path: one exact-input buy using the full configured amount");
    }
    if let Some(timeout) = config.watch_timeout {
        println!("Atomic watch window: {}s", timeout.as_secs());
    }

    let rpc = RpcClient::new(config.rpc_url.clone(), config.request_timeout)?;
    let primary_submit = RpcClient::new(config.submit_rpc.clone(), config.request_timeout)?;
    let fallback_submit = config
        .fallback_submit_rpc
        .clone()
        .map(|url| RpcClient::new(url, config.request_timeout))
        .transpose()?;

    let fallback_check = async {
        if let Some(fallback) = &fallback_submit {
            tokio::try_join!(
                fallback.verify_chain(config.chain_id),
                fallback.verify_submission_endpoint(),
            )?;
            return Ok::<Option<u64>, anyhow::Error>(Some(
                fallback.pending_nonce(signer.address()).await?,
            ));
        }
        Ok::<Option<u64>, anyhow::Error>(None)
    };
    let (
        (),
        ((), ()),
        fallback_nonce,
        (),
        read_nonce,
        latest_nonce,
        submit_nonce,
        balance,
        token_code,
    ) = tokio::try_join!(
        rpc.verify_chain(config.chain_id),
        async {
            tokio::try_join!(
                primary_submit.verify_chain(config.chain_id),
                primary_submit.verify_submission_endpoint(),
            )
        },
        fallback_check,
        verify_v3_executor(
            &rpc,
            config.executor,
            signer.address(),
            config.factory,
            config.quote_token,
        ),
        rpc.pending_nonce(signer.address()),
        rpc.latest_nonce(signer.address()),
        primary_submit.pending_nonce(signer.address()),
        rpc.balance(signer.address()),
        rpc.code(target),
    )?;
    if read_nonce != latest_nonce {
        bail!(
            "wallet already has pending transactions (latest nonce {latest_nonce}, pending nonce {read_nonce}); use an isolated hot wallet"
        );
    }
    if read_nonce != submit_nonce {
        bail!(
            "pending nonce mismatch between read RPC ({read_nonce}) and submit RPC ({submit_nonce}); use an isolated hot wallet"
        );
    }
    if let Some(fallback_nonce) = fallback_nonce
        && fallback_nonce != submit_nonce
    {
        bail!(
            "pending nonce mismatch between primary submit RPC ({submit_nonce}) and fallback RPC ({fallback_nonce}); remove the stale endpoint or use an isolated hot wallet"
        );
    }
    if token_code.is_empty() {
        bail!("target token has no bytecode");
    }
    let quote_decimals = rpc.token_decimals(config.quote_token).await?;
    if quote_decimals != 6 {
        bail!("configured Base native USDC reports {quote_decimals} decimals, expected 6");
    }

    let mut submit_clients = vec![primary_submit.clone()];
    if let Some(fallback) = &fallback_submit {
        submit_clients.push(fallback.clone());
    }
    let fanout = SubmissionFanout::new(submit_clients.clone())?;
    for client in submit_clients {
        spawn_keepalive(
            config.keepalive_interval,
            config.chain_id,
            client,
            telemetry.clone(),
        );
    }

    let mut initial_snapshot = load_chain_snapshot(
        &rpc,
        &primary_submit,
        signer.address(),
        config.quote_token,
        config.executor,
        config.max_gas_limit,
    )
    .await?;
    if initial_snapshot.pending_nonce != submit_nonce {
        bail!(
            "wallet pending nonce changed during V3 preload; restart with an isolated hot wallet"
        );
    }
    if initial_snapshot.eth_balance != balance {
        tracing::debug!("wallet balance changed during V3 preload");
    }
    initial_snapshot = ensure_quote_approval(
        &config,
        initial_snapshot,
        ApprovalContext {
            signer,
            rpc: &rpc,
            submit_rpc: &primary_submit,
            fanout: &fanout,
            telemetry: &telemetry,
            dry_run,
        },
    )
    .await?;
    let descriptors = preload_pool_descriptors(&rpc, &config, target).await?;
    reject_already_active(&descriptors)?;
    // Keep the filtered pendingLogs and full atomic streams independent. The
    // pending Mint is the lowest-latency launch signal; the full transaction
    // stream remains the fee oracle and an atomic correctness fallback. Sharing
    // detector state would apply the same pool events twice when both providers
    // deliver the launch as expected.
    let mut primary_detector = EventDetector::new(target, config.quote_token, descriptors.clone())?;
    let mut atomic_detector = EventDetector::new(target, config.quote_token, descriptors)?;
    let pool_addresses = primary_detector.pool_addresses();
    let nonce = NonceManager::new(initial_snapshot.pending_nonce);
    let mut background = spawn_background_state(
        rpc.clone(),
        primary_submit.clone(),
        WalletQuoteContext {
            wallet: signer.address(),
            quote_token: config.quote_token,
            executor: config.executor,
            gas_limit: config.max_gas_limit,
        },
        initial_snapshot,
        telemetry.clone(),
    );

    let (primary_sender, mut primary_receiver) = mpsc::channel::<PreconfirmedLog>(1_024);
    let (shadow_sender, mut shadow_receiver) = mpsc::channel::<ShadowTransaction>(256);
    let (status_sender, mut status_receiver) = mpsc::channel::<FeedStatus>(32);
    spawn_primary_feed(
        &config,
        pool_addresses,
        primary_sender,
        status_sender.clone(),
        telemetry.clone(),
    );
    spawn_shadow_feed(&config, shadow_sender, status_sender, telemetry.clone());

    println!("\nCONNECTING: atomic Flashblocks transaction feed");

    let mut last_primary_cursor: Option<(u64, u64, u64)> = None;
    let mut shadow_connected = false;
    let mut shadow_disconnected_once = false;
    let mut last_shadow_cursor: Option<(u64, u64)> = None;
    let mut first_candidate_block: Option<u64> = None;
    let mut competitive_fees = CompetitiveFeeWindow::default();
    let mut waiting_announced = false;
    let mut last_atomic_error: Option<String> = None;
    let atomic_ack_deadline = sleep(ATOMIC_FEED_ACK_TIMEOUT);
    tokio::pin!(atomic_ack_deadline);
    let watch_timeout = config.watch_timeout;
    let watch_deadline = async move {
        match watch_timeout {
            Some(timeout) => sleep(timeout).await,
            None => std::future::pending::<()>().await,
        }
    };
    tokio::pin!(watch_deadline);

    loop {
        tokio::select! {
            biased;

            () = &mut atomic_ack_deadline, if !waiting_announced => {
                let detail = last_atomic_error.as_deref().unwrap_or("no provider status received");
                bail!(
                    "atomic Flashblocks feed did not acknowledge newFlashblockTransactions(true) within {}s: {detail}",
                    ATOMIC_FEED_ACK_TIMEOUT.as_secs()
                );
            }

            () = &mut watch_deadline => {
                bail!(
                    "V3 watch window expired after {}s without an acceptable launch",
                    watch_timeout.expect("completed watch deadline has a timeout").as_secs()
                );
            }

            Some(status) = status_receiver.recv() => {
                match status {
                    FeedStatus::Connected(FeedSource::PrimaryLogs) => {
                        telemetry.try_record(TelemetryEvent::Health {
                            component: "v3_pending_logs",
                            level: HealthLevel::Info,
                            message: "connected".into(),
                        });
                    }
                    FeedStatus::Disconnected(FeedSource::PrimaryLogs, message) => {
                        telemetry.try_record(TelemetryEvent::Health {
                            component: "v3_pending_logs",
                            level: HealthLevel::Warn,
                            message,
                        });
                    }
                    FeedStatus::Connected(FeedSource::ShadowTransactions) => {
                        if shadow_disconnected_once {
                            let descriptors = preload_pool_descriptors(&rpc, &config, target).await?;
                            reject_already_active(&descriptors).context(
                                "atomic transaction feed reconnected after first liquidity was already active; launch was missed"
                            )?;
                            primary_detector.replace_descriptors(descriptors.clone())?;
                            atomic_detector.replace_descriptors(descriptors)?;
                            last_shadow_cursor = None;
                        }
                        shadow_connected = true;
                        if !waiting_announced {
                            waiting_announced = true;
                            println!(
                                "WAITING: atomic feed acknowledged; watching first V3 liquidity Mint (including one-sided ranges)"
                            );
                            telemetry.try_record(TelemetryEvent::Lifecycle {
                                state: LifecycleState::Waiting,
                                target,
                            });
                        }
                        telemetry.try_record(TelemetryEvent::Health {
                            component: "v3_atomic_transactions",
                            level: HealthLevel::Info,
                            message: "connected".into(),
                        });
                    }
                    FeedStatus::Disconnected(FeedSource::ShadowTransactions, message) => {
                        shadow_connected = false;
                        shadow_disconnected_once = true;
                        last_atomic_error = Some(message.clone());
                        telemetry.try_record(TelemetryEvent::Health {
                            component: "v3_atomic_transactions",
                            level: HealthLevel::Warn,
                            message,
                        });
                    }
                }
            }

            Some(log) = primary_receiver.recv() => {
                let cursor = (log.block_number, log.transaction_index, log.log_index);
                if last_primary_cursor.is_some_and(|previous| cursor <= previous) {
                    telemetry.try_record(TelemetryEvent::Health {
                        component: "v3_pending_logs",
                        level: HealthLevel::Warn,
                        message: format!("duplicate or out-of-order log cursor {cursor:?}"),
                    });
                    continue;
                }
                last_primary_cursor = Some(cursor);
                if !shadow_connected {
                    continue;
                }

                let signal = match candidate_from_primary_log(
                    &mut primary_detector,
                    log,
                    &competitive_fees,
                ) {
                    Ok(Some(signal)) => signal,
                    Ok(None) => continue,
                    Err(error) => {
                        telemetry.try_record(TelemetryEvent::Health {
                            component: "v3_event_detector",
                            level: HealthLevel::Warn,
                            message: format!("ignored filtered preconfirmed log: {error}"),
                        });
                        continue;
                    }
                };
                let snapshot = background.borrow().clone();
                if !candidate_snapshot_is_fresh(
                    &config,
                    &snapshot,
                    signal.log.block_number,
                    "v3_pending_logs",
                    &telemetry,
                ) {
                    continue;
                }
                let first_block = *first_candidate_block.get_or_insert(signal.log.block_number);
                if signal.log.block_number
                    > first_block.saturating_add(config.launch_window_blocks)
                {
                    bail!("V3 launch safety window expired without an acceptable candidate");
                }
                if process_candidate(
                    &config,
                    signer,
                    target,
                    dry_run,
                    &telemetry,
                    &fanout,
                    &rpc,
                    &nonce,
                    &snapshot,
                    &background,
                    &mut shadow_receiver,
                    signal,
                )
                .await?
                {
                    return Ok(());
                }
            }

            changed = background.changed() => {
                changed.context("V3 background chain-state watcher stopped")?;
                if let Some(first_block) = first_candidate_block
                    && background.borrow().head
                        > first_block.saturating_add(config.launch_window_blocks)
                {
                    bail!("V3 launch safety window expired without an acceptable candidate");
                }
            }

            Some(shadow) = shadow_receiver.recv() => {
                if !shadow_connected {
                    continue;
                }
                let cursor = (shadow.block_number, shadow.transaction_index);
                if last_shadow_cursor.is_some_and(|previous| cursor <= previous) {
                    telemetry.try_record(TelemetryEvent::Health {
                        component: "v3_atomic_transactions",
                        level: HealthLevel::Warn,
                        message: format!("duplicate or out-of-order transaction cursor {cursor:?}"),
                    });
                    continue;
                }
                last_shadow_cursor = Some(cursor);
                let prior_competitive_fees = competitive_fees.prior_to(&shadow);

                let snapshot = background.borrow().clone();
                if !candidate_snapshot_is_fresh(
                    &config,
                    &snapshot,
                    shadow.block_number,
                    "v3_atomic_transactions",
                    &telemetry,
                ) {
                    continue;
                }

                let detection_start = Instant::now();
                let candidate = match atomic_detector.inspect_transaction(&shadow) {
                    Ok(Some(candidate)) => candidate,
                    Ok(None) => continue,
                    Err(error) => {
                        telemetry.try_record(TelemetryEvent::Health {
                            component: "v3_event_detector",
                            level: HealthLevel::Warn,
                            message: format!("ignored atomic preconfirmed transaction: {error}"),
                        });
                        continue;
                    }
                };
                let log = shadow
                    .logs
                    .last()
                    .context("candidate transaction has no final log")?
                    .clone();
                let detected_at = Instant::now();
                let first_block = *first_candidate_block.get_or_insert(log.block_number);
                if log.block_number > first_block.saturating_add(config.launch_window_blocks) {
                    bail!("V3 launch safety window expired without an acceptable candidate");
                }
                let signal = CandidateSignal {
                    candidate,
                    log,
                    detection_start,
                    detected_at,
                    competitive_fees: prior_competitive_fees,
                    reference_kind: "v3_atomic_transaction",
                };
                if process_candidate(
                    &config,
                    signer,
                    target,
                    dry_run,
                    &telemetry,
                    &fanout,
                    &rpc,
                    &nonce,
                    &snapshot,
                    &background,
                    &mut shadow_receiver,
                    signal,
                )
                .await?
                {
                    return Ok(());
                }
            }

            else => bail!("all Base V3 feed channels ended"),
        }
    }
}

fn candidate_from_primary_log(
    detector: &mut EventDetector,
    log: PreconfirmedLog,
    competitive_fees: &CompetitiveFeeWindow,
) -> Result<Option<CandidateSignal>> {
    let detection_start = Instant::now();
    let Some(candidate) = detector.inspect(&log)? else {
        return Ok(None);
    };
    Ok(Some(CandidateSignal {
        candidate,
        log,
        detection_start,
        detected_at: Instant::now(),
        competitive_fees: competitive_fees.clone(),
        reference_kind: "v3_pending_log",
    }))
}

fn candidate_snapshot_is_fresh(
    config: &V3Config,
    snapshot: &ChainSnapshot,
    signal_block: u64,
    component: &'static str,
    telemetry: &Telemetry,
) -> bool {
    if snapshot.updated_at.elapsed() > CHAIN_SNAPSHOT_MAX_AGE {
        telemetry.try_record(TelemetryEvent::Health {
            component: "v3_background_state",
            level: HealthLevel::Error,
            message: "chain/fee snapshot is stale; candidate rejected".into(),
        });
        return false;
    }
    if signal_block.saturating_add(config.max_feed_lag_blocks) < snapshot.head {
        telemetry.try_record(TelemetryEvent::Health {
            component,
            level: HealthLevel::Error,
            message: format!(
                "stale feed block {signal_block} while canonical head is {}",
                snapshot.head
            ),
        });
        return false;
    }
    true
}

#[allow(clippy::too_many_arguments)]
async fn process_candidate(
    config: &V3Config,
    signer: &LocalSigner,
    target: Address,
    dry_run: bool,
    telemetry: &Telemetry,
    fanout: &SubmissionFanout,
    rpc: &RpcClient,
    nonce: &NonceManager,
    snapshot: &ChainSnapshot,
    background: &watch::Receiver<ChainSnapshot>,
    shadow_receiver: &mut mpsc::Receiver<ShadowTransaction>,
    signal: CandidateSignal,
) -> Result<bool> {
    let CandidateSignal {
        candidate,
        log,
        detection_start,
        detected_at,
        competitive_fees,
        reference_kind,
    } = signal;
    let decision = match v3_risk::analyze(config, &candidate) {
        Ok(decision) => decision,
        Err(error) => {
            println!("REJECTED: V3 launch candidate via {reference_kind}: {error:#}");
            let timings = event_timings(&log, detection_start, detected_at, None, None);
            record_opportunity(
                telemetry,
                OpportunityStatus::Rejected,
                target,
                log.block_number,
                &candidate,
                None,
                config,
                None,
                Some(error.to_string()),
                timings,
            );
            return Ok(false);
        }
    };
    let decision_at = Instant::now();
    let fee = match choose_competitive_fee(config, snapshot, &competitive_fees) {
        Ok(fee) => fee,
        Err(error) => {
            println!("REJECTED: V3 launch fee via {reference_kind}: {error:#}");
            record_opportunity(
                telemetry,
                OpportunityStatus::Rejected,
                target,
                log.block_number,
                &candidate,
                Some(&decision),
                config,
                None,
                Some(error.to_string()),
                event_timings(
                    &log,
                    detection_start,
                    detected_at,
                    Some((detected_at, decision_at)),
                    None,
                ),
            );
            return Ok(false);
        }
    };
    if snapshot.eth_balance < fee.worst_case_total_fee {
        bail!("wallet ETH balance cannot cover Base worst-case transaction fee");
    }
    if snapshot.quote_balance < config.buy_amount {
        bail!("wallet native USDC balance is below the configured buy amount");
    }
    if !dry_run && snapshot.quote_allowance < config.buy_amount {
        bail!("native USDC allowance to V3 executor is below the buy amount");
    }
    if snapshot.pending_nonce != nonce.peek() {
        bail!(
            "wallet pending nonce changed while waiting for launch; refusing to chain behind an external transaction"
        );
    }

    let call = V3SnipeCall {
        pool: candidate.pool,
        expected_token_out: target,
        amount_in: config.buy_amount,
        min_amount_out: decision.min_amount_out,
        sqrt_price_limit_x96: decision.sqrt_price_limit_x96,
        max_block_number: log.block_number.saturating_add(config.max_block_delay),
        enable_sell_probe: config.enable_sell_probe,
        sell_probe_bps: config.sell_probe_bps,
        min_probe_return_bps: config.min_probe_return_bps,
    };
    let template = TransactionTemplate {
        chain_id: config.chain_id,
        to: config.executor,
        gas_limit: config.max_gas_limit,
        max_fee_per_gas: fee.max_fee_per_gas,
        max_priority_fee_per_gas: fee.priority_fee_per_gas,
    };
    let encode_start = Instant::now();
    let signed = template.sign_v3_snipe(signer, nonce.reserve(), &call)?;
    let signed_at = Instant::now();
    let mut timings = event_timings(
        &log,
        detection_start,
        detected_at,
        Some((detected_at, decision_at)),
        Some((encode_start, signed_at)),
    );

    if dry_run {
        record_opportunity(
            telemetry,
            OpportunityStatus::DryRun,
            target,
            log.block_number,
            &candidate,
            Some(&decision),
            config,
            Some(signed.hash),
            None,
            timings.clone(),
        );
        print_decision(&candidate.pool, &decision, &timings, fee);
        println!(
            "DRY RUN: signed transaction {} was not broadcast",
            signed.hash
        );
        return Ok(true);
    }

    let send_started = Instant::now();
    let mut submission = fanout.submit(&signed);
    timings.signal_to_send_us = Some(micros(log.received_at, send_started));
    record_opportunity(
        telemetry,
        OpportunityStatus::SubmissionStarted,
        target,
        log.block_number,
        &candidate,
        Some(&decision),
        config,
        Some(signed.hash),
        None,
        timings,
    );
    println!(
        "DETECTED: V3 pool launch {} via {reference_kind}",
        candidate.pool
    );
    println!("SUBMITTING: {}", signed.hash);

    let mut accepted = false;
    while let Some(response) = submission.responses.recv().await {
        let request_us = micros(response.started_at, response.completed_at);
        let result = response.result;
        telemetry.try_record(TelemetryEvent::Submission {
            endpoint: response.endpoint.clone(),
            tx_hash: signed.hash,
            accepted: result.is_ok(),
            error: result.as_ref().err().map(ToString::to_string),
            reference_kind,
            signal_to_request_start_us: micros(log.received_at, response.started_at),
            deadline_to_request_start_us: None,
            request_us,
            signal_to_response_us: micros(log.received_at, response.completed_at),
        });
        match result {
            Ok(hash) => {
                println!(
                    "SUBMITTED: {hash} via {} ({request_us} us)",
                    response.endpoint
                );
                accepted = true;
                break;
            }
            Err(error) => {
                println!("SUBMISSION REJECTED by {}: {error}", response.endpoint);
            }
        }
    }
    if !accepted {
        bail!("all V3 submission endpoints rejected the transaction");
    }
    monitor_competitive_submission(
        config,
        signer,
        telemetry,
        fanout,
        rpc,
        background,
        shadow_receiver,
        &call,
        signed,
        fee,
        competitive_fees,
        log.received_at,
    )
    .await?;
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
async fn monitor_competitive_submission(
    config: &V3Config,
    signer: &LocalSigner,
    telemetry: &Telemetry,
    fanout: &SubmissionFanout,
    rpc: &RpcClient,
    background: &watch::Receiver<ChainSnapshot>,
    shadow_receiver: &mut mpsc::Receiver<ShadowTransaction>,
    call: &V3SnipeCall,
    initial_signed: SignedTransaction,
    initial_fee: FeeDecision,
    mut competition: CompetitiveFeeWindow,
    signal_received_at: Instant,
) -> Result<()> {
    let nonce = initial_signed.nonce;
    let initial_hash = initial_signed.hash;
    let mut replacement = ReplacementState {
        current_signed: initial_signed,
        current_fee: initial_fee,
        known_hashes: vec![initial_hash],
        last_attempted_fee: None,
        last_cap_error: None,
        submitted_at: Instant::now(),
    };
    let mut atomic_open = true;
    let mut receipt_poll = interval(SUBMISSION_STATUS_POLL);
    receipt_poll.set_missed_tick_behavior(MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            shadow = shadow_receiver.recv(), if atomic_open => {
                let Some(shadow) = shadow else {
                    atomic_open = false;
                    telemetry.try_record(TelemetryEvent::Health {
                        component: "v3_replacement_monitor",
                        level: HealthLevel::Warn,
                        message: "atomic feed channel ended after submission; receipt polling remains active".into(),
                    });
                    continue;
                };

                if replacement.known_hashes.contains(&shadow.hash) {
                    if !shadow.succeeded {
                        bail!("V3 snipe {} was preconfirmed with reverted status", shadow.hash);
                    }
                    println!(
                        "PRECONFIRMED: {} in Base block {} tx index {}; fee replacement stopped",
                        shadow.hash, shadow.block_number, shadow.transaction_index
                    );
                    watch_receipt(rpc, shadow.hash, telemetry).await?;
                    return Ok(());
                }
                if shadow.block_number > call.max_block_number {
                    bail!(
                        "V3 snipe was not preconfirmed by max block {}; executor deadline prevents a late USDC swap",
                        call.max_block_number
                    );
                }

                competition.observe(&shadow);
                if config.fee_mode == V3FeeMode::Fixed {
                    continue;
                }
                let snapshot = background.borrow().clone();
                if snapshot.head > call.max_block_number {
                    bail!(
                        "V3 snipe deadline block {} passed before fee replacement",
                        call.max_block_number
                    );
                }
                if snapshot.pending_nonce > nonce.saturating_add(1) {
                    bail!(
                        "wallet pending nonce advanced beyond the submitted V3 snipe while replacement bidding"
                    );
                }

                maybe_replace_submitted_snipe(
                    config,
                    signer,
                    telemetry,
                    fanout,
                    &snapshot,
                    call,
                    &competition,
                    signal_received_at,
                    &mut replacement,
                    false,
                )
                .await?;
            }

            _ = receipt_poll.tick() => {
                for hash in replacement.known_hashes.iter().rev().copied() {
                    match rpc.receipt(hash).await {
                        Ok(Some(receipt)) => {
                            complete_v3_receipt(hash, receipt, telemetry)?;
                            return Ok(());
                        }
                        Ok(None) => {}
                        Err(error) => telemetry.try_record(TelemetryEvent::Health {
                            component: "v3_replacement_receipt",
                            level: HealthLevel::Warn,
                            message: error.to_string(),
                        }),
                    }
                }
                let snapshot = background.borrow().clone();
                if snapshot.head > call.max_block_number {
                    bail!(
                        "V3 snipe was not included by max block {}; executor deadline prevents a late USDC swap",
                        call.max_block_number
                    );
                }
                if config.fee_mode == V3FeeMode::Adaptive
                    && replacement.submitted_at.elapsed() >= REPLACEMENT_ESCALATION_INTERVAL
                {
                    if snapshot.pending_nonce > nonce.saturating_add(1) {
                        bail!(
                            "wallet pending nonce advanced beyond the submitted V3 snipe while replacement bidding"
                        );
                    }
                    maybe_replace_submitted_snipe(
                        config,
                        signer,
                        telemetry,
                        fanout,
                        &snapshot,
                        call,
                        &competition,
                        signal_received_at,
                        &mut replacement,
                        true,
                    )
                    .await?;
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn maybe_replace_submitted_snipe(
    config: &V3Config,
    signer: &LocalSigner,
    telemetry: &Telemetry,
    fanout: &SubmissionFanout,
    snapshot: &ChainSnapshot,
    call: &V3SnipeCall,
    competition: &CompetitiveFeeWindow,
    signal_received_at: Instant,
    state: &mut ReplacementState,
    force_after_flashblock_timeout: bool,
) -> Result<()> {
    let next_fee = match choose_replacement_fee(
        config,
        snapshot,
        competition,
        state.current_fee,
        force_after_flashblock_timeout,
    ) {
        Ok(Some(fee)) => fee,
        Ok(None) => return Ok(()),
        Err(error) => {
            let message = error.to_string();
            if state.last_cap_error.as_deref() != Some(message.as_str()) {
                println!("REPLACEMENT HOLD: {message}");
                telemetry.try_record(TelemetryEvent::Health {
                    component: "v3_replacement_monitor",
                    level: HealthLevel::Warn,
                    message: message.clone(),
                });
                state.last_cap_error = Some(message);
            }
            return Ok(());
        }
    };
    if state.last_attempted_fee.is_some_and(|(attempted, at)| {
        attempted == next_fee && at.elapsed() < REPLACEMENT_RETRY_BACKOFF
    }) {
        return Ok(());
    }
    state.last_attempted_fee = Some((next_fee, Instant::now()));
    if snapshot.eth_balance < next_fee.worst_case_total_fee {
        bail!("wallet ETH balance cannot cover the replacement worst-case fee");
    }

    let template = TransactionTemplate {
        chain_id: config.chain_id,
        to: config.executor,
        gas_limit: config.max_gas_limit,
        max_fee_per_gas: next_fee.max_fee_per_gas,
        max_priority_fee_per_gas: next_fee.priority_fee_per_gas,
    };
    let signed = template.sign_v3_snipe(signer, state.current_signed.nonce, call)?;
    state.known_hashes.push(signed.hash);
    println!(
        "REPLACING: {} -> {} priority {} wei maxFee {} wei rank top {:?}",
        state.current_signed.hash,
        signed.hash,
        next_fee.priority_fee_per_gas,
        next_fee.max_fee_per_gas,
        next_fee.estimated_competitive_rank,
    );
    if submit_replacement(fanout, telemetry, &signed, signal_received_at).await {
        state.current_signed = signed;
        state.current_fee = next_fee;
        state.last_cap_error = None;
        state.submitted_at = Instant::now();
    }
    Ok(())
}

async fn submit_replacement(
    fanout: &SubmissionFanout,
    telemetry: &Telemetry,
    signed: &SignedTransaction,
    signal_received_at: Instant,
) -> bool {
    let mut submission = fanout.submit(signed);
    while let Some(response) = submission.responses.recv().await {
        let request_us = micros(response.started_at, response.completed_at);
        let result = response.result;
        telemetry.try_record(TelemetryEvent::Submission {
            endpoint: response.endpoint.clone(),
            tx_hash: signed.hash,
            accepted: result.is_ok(),
            error: result.as_ref().err().map(ToString::to_string),
            reference_kind: "v3_fee_replacement",
            signal_to_request_start_us: micros(signal_received_at, response.started_at),
            deadline_to_request_start_us: None,
            request_us,
            signal_to_response_us: micros(signal_received_at, response.completed_at),
        });
        match result {
            Ok(hash) => {
                println!(
                    "REPLACEMENT SUBMITTED: {hash} via {} ({request_us} us)",
                    response.endpoint
                );
                return true;
            }
            Err(error) => println!("REPLACEMENT REJECTED by {}: {error}", response.endpoint),
        }
    }
    false
}

fn complete_v3_receipt(hash: B256, receipt: Receipt, telemetry: &Telemetry) -> Result<()> {
    if receipt.transaction_hash != hash {
        bail!(
            "receipt transaction hash mismatch: requested {hash}, got {}",
            receipt.transaction_hash
        );
    }
    let success = receipt.status.as_deref() == Some("0x1");
    telemetry.try_record(TelemetryEvent::Receipt {
        tx_hash: hash,
        status: if success { "confirmed" } else { "reverted" }.into(),
        block_number: receipt.block_number.clone(),
        gas_used: receipt.gas_used.clone(),
        spent: None,
        received: None,
    });
    if !success {
        bail!(
            "V3 snipe {hash} reverted in block {:?}",
            receipt.block_number
        );
    }
    println!(
        "CONFIRMED: {} block {} gas {}",
        hash,
        receipt.block_number.as_deref().unwrap_or("unknown"),
        receipt.gas_used.as_deref().unwrap_or("unknown")
    );
    Ok(())
}

fn validate_live_fee_policy(config: &V3Config, dry_run: bool) -> Result<()> {
    if dry_run {
        return Ok(());
    }
    if config.max_transaction_fee.is_none() {
        bail!("live V3 mode requires V3_MAX_TX_FEE_WEI");
    }
    Ok(())
}

async fn ensure_quote_approval(
    config: &V3Config,
    snapshot: ChainSnapshot,
    context: ApprovalContext<'_>,
) -> Result<ChainSnapshot> {
    if snapshot.quote_balance < config.buy_amount {
        bail!("wallet native USDC balance is below the configured buy amount");
    }
    if snapshot.quote_allowance >= config.buy_amount {
        println!("USDC approval: ready before watch");
        return Ok(snapshot);
    }
    if context.dry_run {
        println!(
            "DRY RUN: native USDC allowance is below buy amount; live mode would approve the exact amount before watch"
        );
        return Ok(snapshot);
    }

    let fee = choose_fee(config, &snapshot).context("price pre-watch USDC approval")?;
    if snapshot.eth_balance < fee.worst_case_total_fee {
        bail!("wallet ETH balance cannot cover pre-watch USDC approval fee cap");
    }
    let template = TransactionTemplate {
        chain_id: config.chain_id,
        to: config.quote_token,
        gas_limit: APPROVAL_GAS_LIMIT,
        max_fee_per_gas: fee.max_fee_per_gas,
        max_priority_fee_per_gas: fee.priority_fee_per_gas,
    };
    let data = encode_erc20_approve(config.executor, config.buy_amount);
    let signed = template.sign_call(context.signer, snapshot.pending_nonce, U256::ZERO, &data)?;
    println!(
        "APPROVING: exact native USDC budget before watch ({})",
        signed.hash
    );
    let mut submission = context.fanout.submit(&signed);
    let mut accepted = false;
    while let Some(response) = submission.responses.recv().await {
        match response.result {
            Ok(hash) => {
                println!("APPROVAL SUBMITTED: {hash} via {}", response.endpoint);
                accepted = true;
                break;
            }
            Err(error) => {
                println!("APPROVAL REJECTED by {}: {error}", response.endpoint);
            }
        }
    }
    if !accepted {
        bail!("all submission endpoints rejected the pre-watch USDC approval");
    }
    watch_receipt(context.rpc, signed.hash, context.telemetry).await?;

    let refreshed = load_chain_snapshot(
        context.rpc,
        context.submit_rpc,
        context.signer.address(),
        config.quote_token,
        config.executor,
        config.max_gas_limit,
    )
    .await?;
    if refreshed.quote_allowance < config.buy_amount {
        bail!("USDC approval receipt succeeded but pending allowance is still insufficient");
    }
    if refreshed.pending_nonce != snapshot.pending_nonce.saturating_add(1) {
        bail!("wallet nonce did not advance exactly once after USDC approval");
    }
    println!("USDC approval: confirmed; starting liquidity watch");
    Ok(refreshed)
}

fn encode_erc20_approve(spender: Address, amount: U256) -> Vec<u8> {
    let mut data = Vec::with_capacity(68);
    data.extend_from_slice(&keccak256("approve(address,uint256)")[..4]);
    data.extend_from_slice(&[0_u8; 12]);
    data.extend_from_slice(spender.as_slice());
    data.extend_from_slice(&amount.to_be_bytes::<32>());
    data
}

async fn load_chain_snapshot(
    rpc: &RpcClient,
    submit: &RpcClient,
    wallet: Address,
    quote_token: Address,
    executor: Address,
    gas_limit: u64,
) -> Result<ChainSnapshot> {
    let (
        eth_balance,
        quote_balance,
        quote_allowance,
        head,
        pending_nonce,
        history,
        suggested_priority,
        l1_fee,
        operator_fee,
    ) = tokio::try_join!(
        rpc.pending_balance(wallet),
        rpc.erc20_balance(quote_token, wallet),
        rpc.erc20_allowance(quote_token, wallet, executor),
        rpc.block_number(),
        submit.pending_nonce(wallet),
        rpc.fee_history(FEE_HISTORY_BLOCKS, FEE_HISTORY_PERCENTILE),
        rpc.max_priority_fee_per_gas(),
        rpc.l1_fee_upper_bound(L1_FEE_UNSIGNED_SIZE_BOUND),
        rpc.operator_fee(gas_limit),
    )?;
    Ok(ChainSnapshot {
        updated_at: Instant::now(),
        eth_balance,
        quote_balance,
        quote_allowance,
        head,
        pending_nonce,
        next_base_fee: history.next_base_fee_per_gas,
        suggested_priority,
        history_priority: history.reward_percentile_per_gas,
        l1_fee_upper_bound: l1_fee,
        operator_fee_upper_bound: operator_fee,
    })
}

fn spawn_background_state(
    rpc: RpcClient,
    submit: RpcClient,
    context: WalletQuoteContext,
    initial: ChainSnapshot,
    telemetry: Telemetry,
) -> watch::Receiver<ChainSnapshot> {
    let (sender, receiver) = watch::channel(initial);
    tokio::spawn(async move {
        loop {
            match load_chain_snapshot(
                &rpc,
                &submit,
                context.wallet,
                context.quote_token,
                context.executor,
                context.gas_limit,
            )
            .await
            {
                Ok(snapshot) => {
                    if sender.send(snapshot).is_err() {
                        return;
                    }
                }
                Err(error) => telemetry.try_record(TelemetryEvent::Health {
                    component: "v3_background_state",
                    level: HealthLevel::Warn,
                    message: error.to_string(),
                }),
            }
            sleep(Duration::from_secs(1)).await;
        }
    });
    receiver
}

fn choose_fee(config: &V3Config, snapshot: &ChainSnapshot) -> Result<FeeDecision> {
    let priority_fee_per_gas = match config.fee_mode {
        V3FeeMode::Fixed => config
            .fixed_priority_fee_per_gas
            .context("fixed fee mode has no configured priority fee")?,
        V3FeeMode::Adaptive => {
            let market = snapshot
                .suggested_priority
                .max(snapshot.history_priority)
                .max(config.priority_fee_floor);
            let bump = market.saturating_mul(ADAPTIVE_BUMP_BPS - FEE_BPS) / FEE_BPS;
            let bid = market.saturating_add(bump);
            if let Some(cap) = config.priority_fee_cap
                && bid > cap
            {
                bail!("adaptive priority bid {bid} exceeds configured cap {cap}");
            }
            bid
        }
    };
    build_fee_decision(config, snapshot, priority_fee_per_gas, None)
}

fn choose_competitive_fee(
    config: &V3Config,
    snapshot: &ChainSnapshot,
    competition: &CompetitiveFeeWindow,
) -> Result<FeeDecision> {
    if config.fee_mode == V3FeeMode::Fixed {
        return choose_fee(config, snapshot);
    }

    let market = snapshot
        .suggested_priority
        .max(snapshot.history_priority)
        .max(config.priority_fee_floor);
    let market_bid = bumped_fee(market);
    let observed = competitive_priorities(snapshot, competition);
    if observed.is_empty() {
        return choose_fee(config, snapshot);
    }

    // First try to beat the current leader by 10%. Base's builder will not
    // reorder a transaction that was already committed, but this maximizes our
    // priority among transactions still waiting for the next selection pass.
    let leader_bid = bumped_fee(observed[0]);
    let preferred_bid = market_bid.max(leader_bid);
    let hard_cap = competitive_priority_cap(config, snapshot)?;
    let bid = preferred_bid.min(hard_cap);
    if bid == 0 {
        bail!("configured Base fee caps leave no executable priority fee");
    }
    let estimated_rank = observed.iter().filter(|fee| **fee >= bid).count() + 1;
    if preferred_bid > hard_cap && estimated_rank > config.competitive_target_rank {
        bail!(
            "fee cap cannot reach competitive top {}: estimated rank {estimated_rank} at {hard_cap} wei priority",
            config.competitive_target_rank
        );
    }
    build_fee_decision(config, snapshot, bid, Some(estimated_rank))
}

fn competitive_priorities(
    snapshot: &ChainSnapshot,
    competition: &CompetitiveFeeWindow,
) -> Vec<u128> {
    let mut observed = competition
        .samples
        .iter()
        .map(|sample| {
            sample.max_priority_fee_per_gas.min(
                sample
                    .max_fee_per_gas
                    .saturating_sub(snapshot.next_base_fee),
            )
        })
        .filter(|fee| *fee != 0)
        .collect::<Vec<_>>();
    observed.sort_unstable_by(|left, right| right.cmp(left));
    observed
}

fn choose_replacement_fee(
    config: &V3Config,
    snapshot: &ChainSnapshot,
    competition: &CompetitiveFeeWindow,
    current: FeeDecision,
    force_after_flashblock_timeout: bool,
) -> Result<Option<FeeDecision>> {
    if config.fee_mode == V3FeeMode::Fixed {
        return Ok(None);
    }
    let observed = competitive_priorities(snapshot, competition);
    let current_effective = current.priority_fee_per_gas.min(
        current
            .max_fee_per_gas
            .saturating_sub(snapshot.next_base_fee),
    );
    let leader = observed.first().copied().unwrap_or(current_effective);
    let current_base_coverage = snapshot
        .next_base_fee
        .saturating_mul(2)
        .saturating_add(current.priority_fee_per_gas);
    if !force_after_flashblock_timeout
        && leader < current_effective
        && current.max_fee_per_gas >= current_base_coverage
    {
        return Ok(None);
    }

    let market = snapshot
        .suggested_priority
        .max(snapshot.history_priority)
        .max(config.priority_fee_floor);
    let minimum_replacement_priority = replacement_bumped_fee(current.priority_fee_per_gas);
    let preferred_priority = minimum_replacement_priority
        .max(bumped_fee(leader))
        .max(bumped_fee(market));
    let priority_cap = competitive_priority_cap(config, snapshot)?;
    let priority = preferred_priority.min(priority_cap);
    if priority < minimum_replacement_priority {
        bail!(
            "fee cap cannot satisfy the Base same-nonce replacement bump from {} wei priority",
            current.priority_fee_per_gas
        );
    }

    let hard_max_fee = hard_max_fee_per_gas(config, snapshot);
    let minimum_replacement_max_fee = replacement_bumped_fee(current.max_fee_per_gas);
    let max_fee_per_gas = minimum_replacement_max_fee.max(
        snapshot
            .next_base_fee
            .saturating_mul(2)
            .saturating_add(priority),
    );
    if max_fee_per_gas > hard_max_fee {
        bail!(
            "fee cap cannot satisfy the Base same-nonce replacement bump from {} wei maxFee",
            current.max_fee_per_gas
        );
    }
    let effective = priority.min(max_fee_per_gas.saturating_sub(snapshot.next_base_fee));
    let estimated_rank = observed.iter().filter(|fee| **fee >= effective).count() + 1;
    if preferred_priority > priority_cap && estimated_rank > config.competitive_target_rank {
        bail!(
            "replacement fee cap cannot retain competitive top {}: estimated rank {estimated_rank} at {effective} wei priority",
            config.competitive_target_rank
        );
    }
    Ok(Some(build_exact_fee_decision(
        config,
        snapshot,
        priority,
        max_fee_per_gas,
        Some(estimated_rank),
    )?))
}

fn bumped_fee(value: u128) -> u128 {
    let bump = value.saturating_mul(ADAPTIVE_BUMP_BPS - FEE_BPS) / FEE_BPS;
    value.saturating_add(bump).max(value.saturating_add(1))
}

fn replacement_bumped_fee(value: u128) -> u128 {
    let increment = value
        .saturating_mul(REPLACEMENT_BUMP_BPS)
        .saturating_add(FEE_BPS - 1)
        / FEE_BPS;
    value.saturating_add(increment).max(value.saturating_add(1))
}

fn hard_max_fee_per_gas(config: &V3Config, snapshot: &ChainSnapshot) -> u128 {
    let mut cap = config.max_fee_per_gas.unwrap_or(u128::MAX);
    if let Some(total_cap) = config.max_transaction_fee {
        let fixed = snapshot
            .l1_fee_upper_bound
            .saturating_add(snapshot.operator_fee_upper_bound);
        let execution_budget = total_cap.saturating_sub(fixed);
        let per_gas = execution_budget / U256::from(config.max_gas_limit);
        cap = cap.min(u128::try_from(per_gas).unwrap_or(u128::MAX));
    }
    cap
}

fn competitive_priority_cap(config: &V3Config, snapshot: &ChainSnapshot) -> Result<u128> {
    let base_component = snapshot.next_base_fee.saturating_mul(2);
    let cap = config
        .priority_fee_cap
        .unwrap_or(u128::MAX)
        .min(hard_max_fee_per_gas(config, snapshot).saturating_sub(base_component));
    Ok(cap)
}

fn build_fee_decision(
    config: &V3Config,
    snapshot: &ChainSnapshot,
    priority_fee_per_gas: u128,
    estimated_competitive_rank: Option<usize>,
) -> Result<FeeDecision> {
    let required_max_fee = snapshot
        .next_base_fee
        .saturating_mul(2)
        .saturating_add(priority_fee_per_gas);
    let max_fee_per_gas = match config.max_fee_per_gas {
        Some(value) if value < required_max_fee => {
            bail!("configured V3 max fee is below 2*baseFee + priorityFee")
        }
        Some(value) => value,
        None => required_max_fee,
    };
    build_exact_fee_decision(
        config,
        snapshot,
        priority_fee_per_gas,
        max_fee_per_gas,
        estimated_competitive_rank,
    )
}

fn build_exact_fee_decision(
    config: &V3Config,
    snapshot: &ChainSnapshot,
    priority_fee_per_gas: u128,
    max_fee_per_gas: u128,
    estimated_competitive_rank: Option<usize>,
) -> Result<FeeDecision> {
    let worst_case_total_fee = U256::from(config.max_gas_limit)
        .saturating_mul(U256::from(max_fee_per_gas))
        .saturating_add(snapshot.l1_fee_upper_bound)
        .saturating_add(snapshot.operator_fee_upper_bound);
    if let Some(cap) = config.max_transaction_fee
        && worst_case_total_fee > cap
    {
        bail!("Base worst-case transaction fee exceeds V3_MAX_TX_FEE_WEI");
    }
    Ok(FeeDecision {
        priority_fee_per_gas,
        max_fee_per_gas,
        worst_case_total_fee,
        estimated_competitive_rank,
    })
}

async fn preload_pool_descriptors(
    rpc: &RpcClient,
    config: &V3Config,
    target: Address,
) -> Result<Vec<V3PoolDescriptor>> {
    let mut descriptors = Vec::with_capacity(config.allowed_fees.len());
    for fee in &config.allowed_fees {
        let tick_spacing = factory_tick_spacing(rpc, config.factory, *fee).await?;
        if tick_spacing == 0 {
            continue;
        }
        let key = V3PoolKey::new_with_tick_spacing(config.quote_token, target, *fee, tick_spacing)?;
        let pool = compute_pool_address(config.factory, key.token0, key.token1, key.fee);
        let registered = factory_get_pool(rpc, config.factory, key).await?;
        if registered != Address::ZERO && registered != pool {
            bail!("factory pool address differs from canonical CREATE2 result");
        }
        let code = rpc.code(pool).await?;
        let state = if code.is_empty() {
            if registered != Address::ZERO {
                bail!("factory reports a V3 pool with no deployed bytecode");
            }
            None
        } else {
            let (sqrt, tick, liquidity) = pool_state(rpc, pool).await?;
            if sqrt.is_zero() {
                None
            } else {
                let mut state =
                    V3PoolState::initialized_with_tick_spacing(key, sqrt, tick_spacing)?;
                if state.tick != tick {
                    bail!("preloaded V3 slot0 tick differs from sqrtPriceX96");
                }
                state.liquidity = liquidity;
                Some(state)
            }
        };
        descriptors.push(V3PoolDescriptor {
            pool,
            key,
            tick_spacing,
            state,
        });
    }
    Ok(descriptors)
}

fn reject_already_active(descriptors: &[V3PoolDescriptor]) -> Result<()> {
    if descriptors
        .iter()
        .filter_map(|descriptor| descriptor.state.as_ref())
        .any(|state| state.liquidity != 0)
    {
        bail!("target already has active liquidity in an allowed Uniswap V3 pool");
    }
    Ok(())
}

async fn factory_tick_spacing(rpc: &RpcClient, factory: Address, fee: u32) -> Result<i32> {
    let data = encode_call_words("feeAmountTickSpacing(uint24)", &[U256::from(fee)]);
    let output = rpc.eth_call(factory, &data).await?;
    decode_abi_i24(&output)
}

async fn factory_get_pool(rpc: &RpcClient, factory: Address, key: V3PoolKey) -> Result<Address> {
    let data = encode_call_words(
        "getPool(address,address,uint24)",
        &[
            U256::from_be_slice(key.token0.as_slice()),
            U256::from_be_slice(key.token1.as_slice()),
            U256::from(key.fee),
        ],
    );
    decode_abi_address(&rpc.eth_call(factory, &data).await?)
}

async fn pool_state(rpc: &RpcClient, pool: Address) -> Result<(U256, i32, u128)> {
    let slot0_call = &keccak256("slot0()")[..4];
    let liquidity_call = &keccak256("liquidity()")[..4];
    let (slot0, liquidity) = tokio::try_join!(
        rpc.eth_call(pool, slot0_call),
        rpc.eth_call(pool, liquidity_call),
    )?;
    if slot0.len() < 64 || liquidity.len() < 32 {
        bail!("V3 pool state call returned truncated data");
    }
    let sqrt = U256::from_be_slice(&slot0[..32]);
    let tick = decode_abi_i24(&slot0[32..64])?;
    let liquidity = U256::from_be_slice(&liquidity[..32]);
    Ok((sqrt, tick, u128::try_from(liquidity)?))
}

fn encode_call_words(signature: &str, words: &[U256]) -> Vec<u8> {
    let mut data = Vec::with_capacity(4 + words.len() * 32);
    data.extend_from_slice(&keccak256(signature)[..4]);
    for word in words {
        data.extend_from_slice(&word.to_be_bytes::<32>());
    }
    data
}

fn decode_abi_address(data: &[u8]) -> Result<Address> {
    if data.len() < 32 || data[..12].iter().any(|byte| *byte != 0) {
        bail!("invalid ABI address result");
    }
    Ok(Address::from_slice(&data[12..32]))
}

fn decode_abi_i24(data: &[u8]) -> Result<i32> {
    if data.len() < 32 {
        bail!("invalid ABI int24 result");
    }
    let fill = if data[29] & 0x80 != 0 { 0xff } else { 0 };
    if data[..29].iter().any(|byte| *byte != fill) {
        bail!("non-canonical ABI int24 result");
    }
    Ok(i32::from_be_bytes([fill, data[29], data[30], data[31]]))
}

fn spawn_primary_feed(
    config: &V3Config,
    addresses: Vec<Address>,
    sender: mpsc::Sender<PreconfirmedLog>,
    status: mpsc::Sender<FeedStatus>,
    telemetry: Telemetry,
) {
    let url = config.feed_url.clone();
    let reconnect = config.feed_reconnect_initial;
    tokio::spawn(async move {
        if let Err(error) =
            run_pending_logs(url, reconnect, addresses, event_topics(), sender, status).await
        {
            telemetry.try_record(TelemetryEvent::Health {
                component: "v3_pending_logs",
                level: HealthLevel::Error,
                message: error.to_string(),
            });
        }
    });
}

fn spawn_shadow_feed(
    config: &V3Config,
    sender: mpsc::Sender<ShadowTransaction>,
    status: mpsc::Sender<FeedStatus>,
    telemetry: Telemetry,
) {
    let url = config.shadow_feed_url.clone();
    let reconnect = config.feed_reconnect_initial;
    tokio::spawn(async move {
        if let Err(error) = run_shadow_transactions(url, reconnect, sender, status).await {
            telemetry.try_record(TelemetryEvent::Health {
                component: "v3_atomic_transactions",
                level: HealthLevel::Error,
                message: error.to_string(),
            });
        }
    });
}

fn spawn_keepalive(period: Duration, chain_id: u64, client: RpcClient, telemetry: Telemetry) {
    tokio::spawn(async move {
        loop {
            sleep(period).await;
            if let Err(error) = client.verify_chain(chain_id).await {
                telemetry.try_record(TelemetryEvent::Health {
                    component: "v3_submission_keepalive",
                    level: HealthLevel::Warn,
                    message: format!("{}: {error}", client.label()),
                });
            }
        }
    });
}

async fn watch_receipt(rpc: &RpcClient, hash: B256, telemetry: &Telemetry) -> Result<()> {
    for _ in 0..600 {
        if let Some(receipt) = rpc.receipt(hash).await? {
            let success = receipt.status.as_deref() == Some("0x1");
            telemetry.try_record(TelemetryEvent::Receipt {
                tx_hash: hash,
                status: if success { "confirmed" } else { "reverted" }.into(),
                block_number: receipt.block_number.clone(),
                gas_used: receipt.gas_used.clone(),
                spent: None,
                received: None,
            });
            if success {
                println!(
                    "CONFIRMED: block {} gas {}",
                    receipt.block_number.as_deref().unwrap_or("unknown"),
                    receipt.gas_used.as_deref().unwrap_or("unknown")
                );
                return Ok(());
            }
            bail!("V3 snipe reverted in block {:?}", receipt.block_number);
        }
        sleep(Duration::from_millis(100)).await;
    }
    bail!("timed out waiting for V3 snipe receipt {hash}")
}

#[allow(clippy::too_many_arguments)]
fn record_opportunity(
    telemetry: &Telemetry,
    status: OpportunityStatus,
    target: Address,
    sequence: u64,
    candidate: &crate::v3::detector::V3LaunchCandidate,
    decision: Option<&V3RiskDecision>,
    config: &V3Config,
    signed_tx_hash: Option<B256>,
    reason: Option<String>,
    timings: StageTimings,
) {
    telemetry.try_record(TelemetryEvent::Opportunity {
        status,
        target,
        sequence,
        launch_tx_hash: candidate.launch_tx_hash,
        pool_id: None,
        hook: None,
        currency0: Some(candidate.state.key.token0),
        currency1: Some(candidate.state.key.token1),
        fee: Some(candidate.state.key.fee),
        tick_spacing: Some(candidate.state.tick_spacing),
        zero_for_one: Some(candidate.direction.zero_for_one),
        positions: Some(candidate.positions),
        launch_source: Some("v3_pending_logs"),
        locked_quote: None,
        signed_tx_hash,
        expected_hook_codehash: B256::ZERO,
        sell_probe_enabled: config.enable_sell_probe,
        amount_in: config.buy_amount,
        predicted_amount_out: decision.map(|value| value.simulation.amount_out),
        min_amount_out: decision.map(|value| value.min_amount_out),
        launch_sqrt_price_x96: decision.map(|value| value.launch_sqrt_price_x96),
        final_sqrt_price_x96: decision.map(|value| value.simulation.final_sqrt_price_x96),
        final_tick: decision.map(|value| value.simulation.final_tick),
        ticks_crossed: decision.map(|value| value.simulation.ticks_crossed),
        average_price_premium_bps: decision.map(|value| value.average_price_premium_bps),
        final_price_impact_bps: decision.map(|value| value.final_price_impact_bps),
        reason,
        timings,
    });
}

fn event_timings(
    log: &PreconfirmedLog,
    detection_start: Instant,
    detected_at: Instant,
    risk: Option<(Instant, Instant)>,
    encode: Option<(Instant, Instant)>,
) -> StageTimings {
    StageTimings {
        feed_decode_us: 0,
        decoded_to_inspect_us: micros(log.received_at, detection_start),
        detect_us: micros(detection_start, detected_at),
        risk_us: risk.map(|(start, end)| micros(start, end)),
        encode_sign_us: encode.map(|(start, end)| micros(start, end)),
        signal_to_send_us: None,
    }
}

fn print_decision(
    pool: &Address,
    decision: &V3RiskDecision,
    timings: &StageTimings,
    fee: FeeDecision,
) {
    println!("DETECTED: V3 pool {pool}");
    println!(
        "sim out: {} minOut: {} premium: {} bps impact: {} bps",
        decision.simulation.amount_out,
        decision.min_amount_out,
        decision.average_price_premium_bps,
        decision.final_price_impact_bps
    );
    println!(
        "detect: {} us risk: {:?} us encode+sign: {:?} us priority: {} wei maxFee: {} wei",
        timings.detect_us,
        timings.risk_us,
        timings.encode_sign_us,
        fee.priority_fee_per_gas,
        fee.max_fee_per_gas,
    );
    if let Some(rank) = fee.estimated_competitive_rank {
        println!("estimated fee rank in current Flashblock sample: top {rank}");
    }
}

fn micros(start: Instant, end: Instant) -> u64 {
    u64::try_from(end.saturating_duration_since(start).as_micros()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::v3_config::V3Protocol;

    fn topic_i24(value: i32) -> B256 {
        let fill = if value < 0 { 0xff } else { 0 };
        let mut out = [fill; 32];
        out[29..].copy_from_slice(&value.to_be_bytes()[1..]);
        B256::from(out)
    }

    fn config(mode: V3FeeMode) -> V3Config {
        V3Config {
            chain_id: 8453,
            protocol: V3Protocol::UniswapV3,
            rpc_url: String::new(),
            submit_rpc: String::new(),
            fallback_submit_rpc: None,
            feed_url: String::new(),
            shadow_feed_url: String::new(),
            factory: Address::ZERO,
            position_manager: Address::ZERO,
            quote_token: Address::ZERO,
            executor: Address::ZERO,
            buy_amount: U256::from(1),
            strict_price_protection: false,
            max_price_premium_bps: 1_000,
            max_price_impact_bps: 1_000,
            simulation_tolerance_bps: 200,
            max_gas_limit: 200_000,
            max_block_delay: 1,
            max_fee_per_gas: None,
            fee_mode: mode,
            fixed_priority_fee_per_gas: Some(7),
            priority_fee_floor: 10,
            priority_fee_cap: Some(100),
            max_transaction_fee: Some(U256::from(100_000_000_u64)),
            competitive_target_rank: 5,
            enable_sell_probe: true,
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
        }
    }

    fn snapshot() -> ChainSnapshot {
        ChainSnapshot {
            updated_at: Instant::now(),
            eth_balance: U256::MAX,
            quote_balance: U256::MAX,
            quote_allowance: U256::MAX,
            head: 10,
            pending_nonce: 1,
            next_base_fee: 20,
            suggested_priority: 30,
            history_priority: 40,
            l1_fee_upper_bound: U256::from(50),
            operator_fee_upper_bound: U256::from(60),
        }
    }

    fn competition(priorities: &[u128]) -> CompetitiveFeeWindow {
        CompetitiveFeeWindow {
            samples: priorities
                .iter()
                .map(|priority| CompetitiveFeeSample {
                    max_fee_per_gas: priority.saturating_add(20),
                    max_priority_fee_per_gas: *priority,
                })
                .collect(),
        }
    }

    #[test]
    fn pending_mint_becomes_candidate_without_atomic_transaction() {
        let quote = Address::with_last_byte(2);
        let target = Address::with_last_byte(3);
        let pool = Address::with_last_byte(9);
        let key = V3PoolKey::new(quote, target, 3_000).unwrap();
        let state = V3PoolState::initialized_with_tick_spacing(
            key,
            crate::v4::math::get_sqrt_price_at_tick(-60).unwrap(),
            60,
        )
        .unwrap();
        let mut detector = EventDetector::new(
            target,
            quote,
            vec![V3PoolDescriptor {
                pool,
                key,
                tick_spacing: 60,
                state: Some(state),
            }],
        )
        .unwrap();
        let mut data = vec![0_u8; 32];
        data.extend_from_slice(&U256::from(1_000_000_u64).to_be_bytes::<32>());
        data.extend_from_slice(&U256::from(10_u8).to_be_bytes::<32>());
        data.extend_from_slice(&U256::from(10_u8).to_be_bytes::<32>());
        let log = PreconfirmedLog {
            received_at: Instant::now(),
            address: pool,
            topics: vec![
                keccak256("Mint(address,address,int24,int24,uint128,uint256,uint256)"),
                B256::ZERO,
                topic_i24(0),
                topic_i24(600),
            ],
            data,
            block_number: 10,
            transaction_hash: B256::with_last_byte(0x42),
            transaction_index: 7,
            log_index: 11,
        };

        let signal = candidate_from_primary_log(&mut detector, log, &competition(&[3, 2, 1]))
            .unwrap()
            .expect("pending Mint must be actionable without an atomic transaction");
        assert_eq!(signal.reference_kind, "v3_pending_log");
        assert_eq!(signal.candidate.pool, pool);
        assert_eq!(signal.candidate.state.liquidity, 0);
        assert_eq!(signal.candidate.state.ticks.len(), 2);
        assert_eq!(signal.competitive_fees.samples.len(), 3);
    }

    #[test]
    fn replays_real_one_sided_base_usdc_launch() {
        let quote: Address = "0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913"
            .parse()
            .unwrap();
        let target: Address = "0x07cf5042EaFaDBB52Ba003253509b8159B11fD80"
            .parse()
            .unwrap();
        let pool: Address = "0xaF7E7a26A990D571AC14C187CF5e5eEFE2a6E34f"
            .parse()
            .unwrap();
        let owner: Address = "0x03a520b32c04bf3beef7beb72e919cf822ed34f1"
            .parse()
            .unwrap();
        let key = V3PoolKey::new(target, quote, 3_000).unwrap();
        let state = V3PoolState::initialized_with_tick_spacing(
            key,
            U256::from(56_011_133_511_133_198_221_175_u128),
            60,
        )
        .unwrap();
        assert_eq!(state.tick, -283_260);

        let mut detector = EventDetector::new(
            target,
            quote,
            vec![V3PoolDescriptor {
                pool,
                key,
                tick_spacing: 60,
                state: Some(state),
            }],
        )
        .unwrap();
        let mut data = vec![0_u8; 12];
        data.extend_from_slice(owner.as_slice());
        data.extend_from_slice(&U256::from(28_363_354_143_189_444_u128).to_be_bytes::<32>());
        data.extend_from_slice(
            &U256::from(39_999_999_999_999_998_749_132_u128).to_be_bytes::<32>(),
        );
        data.extend_from_slice(&U256::ZERO.to_be_bytes::<32>());
        let log = PreconfirmedLog {
            received_at: Instant::now(),
            address: pool,
            topics: vec![
                keccak256("Mint(address,address,int24,int24,uint128,uint256,uint256)"),
                B256::left_padding_from(owner.as_slice()),
                topic_i24(-283_200),
                topic_i24(887_220),
            ],
            data,
            block_number: 50_570_490,
            transaction_hash: "0x9ad353d6e79414b335ef57999ebb44793e715a5ec94efdc1af401f11df3f6f0d"
                .parse()
                .unwrap(),
            transaction_index: 143,
            log_index: 166,
        };
        let signal = candidate_from_primary_log(&mut detector, log, &competition(&[1_000_000_000]))
            .unwrap()
            .expect("real one-sided Mint must emit a candidate");
        assert_eq!(signal.candidate.state.liquidity, 0);

        let mut cfg = config(V3FeeMode::Adaptive);
        cfg.quote_token = quote;
        cfg.max_gas_limit = 500_000;
        cfg.enable_sell_probe = false;
        cfg.buy_amount = U256::from(250_000_000_u64);
        let decision = v3_risk::analyze(&cfg, &signal.candidate)
            .expect("250 USDC must pass the complete launch safety policy");
        assert!(decision.simulation.amount_out > U256::ZERO);
        assert_eq!(decision.probe_amount_in, U256::ZERO);
        assert_eq!(decision.simulation.amount_in, cfg.buy_amount);

        cfg.buy_amount = U256::from(1_500_000_000_u64);
        let full_amount = v3_risk::analyze(&cfg, &signal.candidate)
            .expect("1500 USDC must fill when self-impact protection is disabled");
        assert_eq!(full_amount.probe_amount_in, U256::ZERO);
        assert_eq!(full_amount.main_amount_in, cfg.buy_amount);
        assert_eq!(full_amount.simulation.amount_in, cfg.buy_amount);
        assert!(full_amount.min_amount_out > U256::ZERO);

        cfg.strict_price_protection = true;
        let error = v3_risk::analyze(&cfg, &signal.candidate).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("usable liquidity is below the adaptive buy-amount depth probe")
        );
    }

    #[test]
    fn adaptive_fee_uses_market_bump_and_complete_fee_components() {
        let fee = choose_fee(&config(V3FeeMode::Adaptive), &snapshot()).unwrap();
        assert_eq!(fee.priority_fee_per_gas, 44);
        assert_eq!(fee.max_fee_per_gas, 84);
        assert_eq!(
            fee.worst_case_total_fee,
            U256::from(200_000_u64 * 84 + 50 + 60)
        );
    }

    #[test]
    fn fixed_fee_uses_operator_value() {
        let fee = choose_fee(&config(V3FeeMode::Fixed), &snapshot()).unwrap();
        assert_eq!(fee.priority_fee_per_gas, 7);
        assert_eq!(fee.max_fee_per_gas, 47);
    }

    #[test]
    fn competitive_fee_beats_observed_leader_when_cap_allows() {
        let mut config = config(V3FeeMode::Adaptive);
        config.priority_fee_cap = Some(1_000);
        let fee = choose_competitive_fee(&config, &snapshot(), &competition(&[80, 70, 60, 50, 40]))
            .unwrap();
        assert_eq!(fee.priority_fee_per_gas, 88);
        assert_eq!(fee.estimated_competitive_rank, Some(1));
    }

    #[test]
    fn competitive_fee_uses_hard_cap_when_it_still_reaches_top_five() {
        let mut config = config(V3FeeMode::Adaptive);
        config.priority_fee_cap = Some(55);
        let fee =
            choose_competitive_fee(&config, &snapshot(), &competition(&[100, 90, 80, 70, 40]))
                .unwrap();
        assert_eq!(fee.priority_fee_per_gas, 55);
        assert_eq!(fee.estimated_competitive_rank, Some(5));
    }

    #[test]
    fn competitive_fee_rejects_when_hard_cap_cannot_reach_top_five() {
        let mut config = config(V3FeeMode::Adaptive);
        config.priority_fee_cap = Some(55);
        let error =
            choose_competitive_fee(&config, &snapshot(), &competition(&[100, 90, 80, 70, 60]))
                .unwrap_err();
        assert!(error.to_string().contains("cannot reach competitive top 5"));
    }

    #[test]
    fn competitive_fee_uses_configured_target_rank() {
        let mut config = config(V3FeeMode::Adaptive);
        config.priority_fee_cap = Some(85);
        config.competitive_target_rank = 3;
        let fee =
            choose_competitive_fee(&config, &snapshot(), &competition(&[100, 90, 80, 70, 60]))
                .unwrap();
        assert_eq!(fee.priority_fee_per_gas, 85);
        assert_eq!(fee.estimated_competitive_rank, Some(3));

        config.priority_fee_cap = Some(75);
        let error =
            choose_competitive_fee(&config, &snapshot(), &competition(&[100, 90, 80, 70, 60]))
                .unwrap_err();
        assert!(error.to_string().contains("cannot reach competitive top 3"));
    }

    #[test]
    fn replacement_fee_beats_new_leader_and_bumps_both_eip1559_caps() {
        let mut config = config(V3FeeMode::Adaptive);
        config.priority_fee_cap = Some(1_000);
        let snapshot = snapshot();
        let current = build_exact_fee_decision(&config, &snapshot, 88, 128, Some(1)).unwrap();
        let next = choose_replacement_fee(
            &config,
            &snapshot,
            &competition(&[100, 90, 80]),
            current,
            false,
        )
        .unwrap()
        .expect("new leader must trigger a same-nonce replacement");
        assert_eq!(next.priority_fee_per_gas, 110);
        assert_eq!(next.max_fee_per_gas, 150);
        assert!(next.priority_fee_per_gas >= replacement_bumped_fee(current.priority_fee_per_gas));
        assert!(next.max_fee_per_gas >= replacement_bumped_fee(current.max_fee_per_gas));
        assert_eq!(next.estimated_competitive_rank, Some(1));
    }

    #[test]
    fn replacement_uses_cap_when_it_still_retains_target_rank() {
        let mut config = config(V3FeeMode::Adaptive);
        config.competitive_target_rank = 3;
        config.priority_fee_cap = Some(85);
        let snapshot = snapshot();
        let current = build_exact_fee_decision(&config, &snapshot, 50, 90, Some(1)).unwrap();
        let next = choose_replacement_fee(
            &config,
            &snapshot,
            &competition(&[100, 90, 80, 70]),
            current,
            false,
        )
        .unwrap()
        .expect("cap still reaches configured top three");
        assert_eq!(next.priority_fee_per_gas, 85);
        assert_eq!(next.estimated_competitive_rank, Some(3));
    }

    #[test]
    fn replacement_holds_when_cap_cannot_satisfy_same_nonce_bump() {
        let mut config = config(V3FeeMode::Adaptive);
        config.priority_fee_cap = Some(95);
        let snapshot = snapshot();
        let current = build_exact_fee_decision(&config, &snapshot, 88, 128, Some(1)).unwrap();
        let error = choose_replacement_fee(
            &config,
            &snapshot,
            &competition(&[100, 90, 80]),
            current,
            false,
        )
        .unwrap_err();
        assert!(error.to_string().contains("same-nonce replacement bump"));
    }

    #[test]
    fn replacement_is_not_sent_while_current_bid_still_leads() {
        let config = config(V3FeeMode::Adaptive);
        let snapshot = snapshot();
        let current = build_exact_fee_decision(&config, &snapshot, 88, 128, Some(1)).unwrap();
        assert!(
            choose_replacement_fee(
                &config,
                &snapshot,
                &competition(&[80, 70, 60]),
                current,
                false,
            )
            .unwrap()
            .is_none()
        );
    }

    #[test]
    fn replacement_escalates_after_one_flashblock_without_preconfirmation() {
        let mut config = config(V3FeeMode::Adaptive);
        config.priority_fee_cap = Some(1_000);
        let snapshot = snapshot();
        let current = build_exact_fee_decision(&config, &snapshot, 88, 128, Some(1)).unwrap();
        let next = choose_replacement_fee(
            &config,
            &snapshot,
            &CompetitiveFeeWindow::default(),
            current,
            true,
        )
        .unwrap()
        .expect("one missed 200ms Flashblock must force an escalation");
        assert_eq!(next.priority_fee_per_gas, replacement_bumped_fee(88));
        assert!(next.max_fee_per_gas >= replacement_bumped_fee(128));
    }

    #[test]
    fn replacement_signing_reuses_nonce_and_exact_call_with_higher_fees() {
        let signer = LocalSigner::from_hex(format!("{:064x}", 1)).unwrap();
        let call = V3SnipeCall {
            pool: Address::with_last_byte(1),
            expected_token_out: Address::with_last_byte(2),
            amount_in: U256::from(1_500_000_000_u64),
            min_amount_out: U256::from(1),
            sqrt_price_limit_x96: U256::from(crate::v4::math::MIN_SQRT_PRICE + 1),
            max_block_number: 101,
            enable_sell_probe: false,
            sell_probe_bps: 50,
            min_probe_return_bps: 9_000,
        };
        let initial = TransactionTemplate {
            chain_id: 8_453,
            to: Address::with_last_byte(3),
            gas_limit: 500_000,
            max_fee_per_gas: 128,
            max_priority_fee_per_gas: 88,
        }
        .sign_v3_snipe(&signer, 7, &call)
        .unwrap();
        let replacement = TransactionTemplate {
            chain_id: 8_453,
            to: Address::with_last_byte(3),
            gas_limit: 500_000,
            max_fee_per_gas: 150,
            max_priority_fee_per_gas: 110,
        }
        .sign_v3_snipe(&signer, 7, &call)
        .unwrap();

        assert_eq!(initial.nonce, 7);
        assert_eq!(replacement.nonce, initial.nonce);
        assert_ne!(replacement.hash, initial.hash);
        assert_ne!(replacement.raw, initial.raw);
    }

    #[test]
    fn total_eth_fee_cap_also_limits_competitive_rank_bid() {
        let mut config = config(V3FeeMode::Adaptive);
        config.priority_fee_cap = Some(1_000);
        // fixed components 110 + 200,000 gas * (2*20 base + 55 priority)
        config.max_transaction_fee = Some(U256::from(19_000_110_u64));
        let fee =
            choose_competitive_fee(&config, &snapshot(), &competition(&[100, 90, 80, 70, 40]))
                .unwrap();
        assert_eq!(fee.priority_fee_per_gas, 55);
        assert_eq!(fee.worst_case_total_fee, U256::from(19_000_110_u64));
        assert_eq!(fee.estimated_competitive_rank, Some(5));
    }

    #[test]
    fn approval_calldata_is_canonical_exact_amount() {
        let spender = Address::with_last_byte(0x42);
        let amount = U256::from(100_000_000_u64);
        let calldata = encode_erc20_approve(spender, amount);
        assert_eq!(calldata.len(), 68);
        assert_eq!(&calldata[..4], &[0x09, 0x5e, 0xa7, 0xb3]);
        assert_eq!(&calldata[4..16], &[0_u8; 12]);
        assert_eq!(&calldata[16..36], spender.as_slice());
        assert_eq!(&calldata[36..], &amount.to_be_bytes::<32>());
    }
}
