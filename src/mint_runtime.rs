use std::{
    collections::HashSet,
    future::Future,
    str::FromStr,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use alloy_primitives::{Address, B256, U256, utils::format_ether};
use anyhow::{Context, Result, anyhow, bail};
use tokio::{
    sync::mpsc,
    task::JoinHandle,
    time::{Instant as TokioInstant, MissedTickBehavior, interval_at, sleep, sleep_until},
};

use crate::{
    config::DEFAULT_FEED_SIGNER,
    feed::{FeedOptions, run as run_robinhood_feed},
    mint::{
        DetectedDrop, MintChain, MintConfig, MintState, SEADROP, detect_public_drop_update,
        encode_mint_public, load_state, validate_mint,
    },
    mint_feed::{MintFeedBatch, run_base_flashblocks},
    signer::LocalSigner,
    submit::{RpcClient, submit_async},
    telemetry::{Telemetry, TelemetryEvent},
    tx::{SignedTransaction, TransactionTemplate},
};

struct PreparedMint {
    signed: SignedTransaction,
    unit_price: U256,
    encode_sign_us: u64,
}

struct SubmissionResources {
    primary: RpcClient,
    fallback: Option<RpcClient>,
    receipt_rpc: RpcClient,
    telemetry: Telemetry,
}

#[derive(Clone, Copy, Debug)]
struct WarmupMetrics {
    elapsed_us: u64,
    primary_healthy: bool,
    fallback_healthy: Option<bool>,
}

#[derive(Debug)]
struct SubmissionSignal {
    reference_at: Instant,
    reference_kind: &'static str,
    deadline_lateness_us: Option<u64>,
    warmup: Option<JoinHandle<WarmupMetrics>>,
}

impl SubmissionSignal {
    fn immediate(reference_at: Instant, reference_kind: &'static str) -> Self {
        Self {
            reference_at,
            reference_kind,
            deadline_lateness_us: None,
            warmup: None,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct MintTiming {
    reference_kind: &'static str,
    signal_to_send_us: u64,
    deadline_lateness_us: Option<u64>,
    warmup: Option<WarmupMetrics>,
    warmup_completed_before_send: Option<bool>,
}

pub async fn run(
    config: MintConfig,
    signer: &LocalSigner,
    collection: Address,
    dry_run: bool,
) -> Result<()> {
    let (telemetry, _worker) = Telemetry::start(
        config.telemetry_file.clone(),
        config.telemetry_capacity,
        config.telemetry_flush_interval,
        config.telemetry_max_bytes,
    )?;
    let rpc = RpcClient::new(config.rpc_url.clone(), config.request_timeout)?;
    let submit = RpcClient::new(config.submit_rpc.clone(), config.request_timeout)?;
    let fallback = config
        .fallback_submit_rpc
        .clone()
        .map(|url| RpcClient::new(url, config.request_timeout))
        .transpose()?;

    let ((), (), nonce, balance, gas_price, state) = tokio::try_join!(
        rpc.verify_chain(config.chain.chain_id()),
        submit.verify_submission_endpoint(),
        rpc.pending_nonce(signer.address()),
        rpc.balance(signer.address()),
        rpc.gas_price(),
        load_state(
            &rpc,
            config.chain,
            collection,
            signer.address(),
            config.fee_recipient,
            config.allow_unknown_collection,
        ),
    )?;
    let priority_fee = match config.priority_fee_per_gas {
        Some(value) => value,
        None if config.chain == MintChain::Robinhood => 0,
        None => rpc.max_priority_fee_per_gas().await?,
    };
    let max_fee = config
        .max_fee_per_gas
        .unwrap_or_else(|| gas_price.saturating_mul(2).max(priority_fee));
    if max_fee < priority_fee {
        bail!("mint max fee per gas is below priority fee");
    }
    let guarded_unit_price = if state.drop.configured() {
        state.drop.mint_price
    } else {
        config
            .max_unit_price
            .context("MINT_MAX_UNIT_PRICE_ETH is required before an unconfigured launch")?
    };
    let guarded_value = guarded_unit_price
        .checked_mul(U256::from(config.quantity))
        .context("guarded mint value overflow")?;
    let gas_ceiling = U256::from(config.gas_limit) * U256::from(max_fee);
    if !dry_run && balance < guarded_value.saturating_add(gas_ceiling) {
        bail!("wallet balance cannot cover guarded mint value plus gas ceiling");
    }
    let template = TransactionTemplate {
        chain_id: config.chain.chain_id(),
        to: SEADROP,
        gas_limit: config.gas_limit,
        max_fee_per_gas: max_fee,
        max_priority_fee_per_gas: priority_fee,
    };

    println!("Mode: OpenSea SeaDrop public mint");
    println!(
        "Chain: {} ({})",
        config.chain.name(),
        config.chain.chain_id()
    );
    println!("Collection: {collection}");
    println!("Wallet: {}", signer.address());
    println!("Quantity: {}", config.quantity);
    println!("SeaDrop: {SEADROP}");
    println!("Telemetry: {}", config.telemetry_file.display());

    if state.drop.configured() {
        validate_mint(&state, config.quantity, config.max_unit_price)?;
        print_state(&state, config.quantity)?;
        let now = unix_seconds();
        if now > state.drop.end_time {
            bail!("public drop already ended at unix {}", state.drop.end_time);
        }
        let prepared = prepare(
            &template,
            signer,
            nonce,
            collection,
            state.fee_recipient,
            config.quantity,
            &state,
        )?;
        if dry_run {
            record_mint(
                &telemetry,
                "dry_run",
                &config,
                collection,
                &prepared,
                None,
                MintTiming {
                    reference_kind: "dry_run",
                    signal_to_send_us: 0,
                    deadline_lateness_us: None,
                    warmup: None,
                    warmup_completed_before_send: None,
                },
            );
            println!(
                "DRY RUN: signed {} and did not broadcast",
                prepared.signed.hash
            );
            return Ok(());
        }
        let signal = if !state.drop.active_at(now) {
            println!(
                "WAITING: public mint starts at unix {}",
                state.drop.start_time
            );
            wait_until_start(
                config.chain,
                state.drop.start_time,
                config.trigger_offset,
                config.warmup_lead,
                config.keepalive_interval,
                &submit,
                fallback.as_ref(),
            )
            .await?
        } else {
            SubmissionSignal::immediate(Instant::now(), "ready_state")
        };
        return broadcast_and_report(
            &config,
            collection,
            prepared,
            None,
            signal,
            SubmissionResources {
                primary: submit,
                fallback,
                receipt_rpc: rpc,
                telemetry,
            },
        )
        .await;
    }

    if config.max_unit_price.is_none() {
        bail!(
            "public drop is not configured; set MINT_MAX_UNIT_PRICE_ETH before waiting for an activation transaction"
        );
    }
    if config.chain == MintChain::Shape {
        bail!(
            "Shape has no default low-latency transaction feed; start after public-drop startTime is configured, or set a supported provider feed in a later adapter"
        );
    }
    if config.feed_url.is_none() {
        bail!(
            "Base activation sniping requires MINT_FEED from a Flashblocks-aware WSS provider; scheduled public mints need no feed"
        );
    }
    println!("WAITING: public-drop activation transaction");
    let mut feed = spawn_feed(&config, telemetry.clone())?;
    while let Some(batch) = feed.recv().await {
        for transaction in &batch.transactions {
            let detection_started = Instant::now();
            let Some(detected) = detect_public_drop_update(
                transaction,
                collection,
                config.fee_recipient,
                &state.allowed_fee_recipients,
            )?
            else {
                continue;
            };
            let signal_at = batch.received_at;
            let detected_at = Instant::now();
            let detected_state = MintState {
                drop: detected.drop.clone(),
                stats: state.stats.clone(),
                allowed_fee_recipients: state.allowed_fee_recipients.clone(),
                fee_recipient: detected.fee_recipient,
            };
            validate_mint(&detected_state, config.quantity, config.max_unit_price)?;
            let prepared = prepare(
                &template,
                signer,
                nonce,
                collection,
                detected.fee_recipient,
                config.quantity,
                &detected_state,
            )?;
            let detect_us = micros(detection_started, detected_at);
            if dry_run {
                record_mint(
                    &telemetry,
                    "dry_run",
                    &config,
                    collection,
                    &prepared,
                    Some(detected.transaction_hash),
                    MintTiming {
                        reference_kind: "activation_signal",
                        signal_to_send_us: micros(signal_at, Instant::now()),
                        deadline_lateness_us: None,
                        warmup: None,
                        warmup_completed_before_send: None,
                    },
                );
                println!(
                    "DETECTED: public drop activation {}",
                    detected.transaction_hash
                );
                print_state(&detected_state, config.quantity)?;
                println!(
                    "feed decode: {} us",
                    micros(batch.received_at, batch.decoded_at)
                );
                println!("detect: {detect_us} us");
                println!("encode+sign: {} us", prepared.encode_sign_us);
                println!(
                    "DRY RUN: signed {} and did not broadcast",
                    prepared.signed.hash
                );
                return Ok(());
            }
            return broadcast_and_report(
                &config,
                collection,
                prepared,
                Some(detected),
                SubmissionSignal::immediate(signal_at, "activation_signal"),
                SubmissionResources {
                    primary: submit,
                    fallback,
                    receipt_rpc: rpc,
                    telemetry,
                },
            )
            .await;
        }
    }
    Err(anyhow!("mint activation feed ended"))
}

fn prepare(
    template: &TransactionTemplate,
    signer: &LocalSigner,
    nonce: u64,
    collection: Address,
    fee_recipient: Address,
    quantity: u64,
    state: &MintState,
) -> Result<PreparedMint> {
    let value = state.drop.total_value(quantity)?;
    let calldata = encode_mint_public(collection, fee_recipient, quantity);
    let started = Instant::now();
    let signed = template.sign_call(signer, nonce, value, &calldata)?;
    let encode_sign_us = micros(started, Instant::now());
    Ok(PreparedMint {
        signed,
        unit_price: state.drop.mint_price,
        encode_sign_us,
    })
}

async fn broadcast_and_report(
    config: &MintConfig,
    collection: Address,
    prepared: PreparedMint,
    activation: Option<DetectedDrop>,
    mut signal: SubmissionSignal,
    resources: SubmissionResources,
) -> Result<()> {
    // Keep this boundary free of console/file I/O. submit_async spawns the warm
    // HTTP request first; telemetry is non-blocking and starts afterwards.
    let send_at = Instant::now();
    let mut submission = submit_async(
        prepared.signed.clone(),
        resources.primary,
        resources.fallback,
    );
    let signal_to_send_us = micros(signal.reference_at, send_at);
    let (warmup, warmup_completed_before_send) = match signal.warmup.take() {
        Some(handle) if handle.is_finished() => (handle.await.ok(), Some(true)),
        Some(handle) => {
            let telemetry = resources.telemetry.clone();
            tokio::spawn(async move {
                if let Ok(metrics) = handle.await {
                    telemetry.try_record(TelemetryEvent::Health {
                        component: "mint_submission_warmup",
                        level: if metrics.primary_healthy {
                            crate::telemetry::HealthLevel::Info
                        } else {
                            crate::telemetry::HealthLevel::Warn
                        },
                        message: format!(
                            "completed after send: {} us; primary healthy: {}; fallback healthy: {:?}",
                            metrics.elapsed_us,
                            metrics.primary_healthy,
                            metrics.fallback_healthy
                        ),
                    });
                }
            });
            (None, Some(false))
        }
        None => (None, None),
    };
    record_mint(
        &resources.telemetry,
        "submission_started",
        config,
        collection,
        &prepared,
        activation.as_ref().map(|value| value.transaction_hash),
        MintTiming {
            reference_kind: signal.reference_kind,
            signal_to_send_us,
            deadline_lateness_us: signal.deadline_lateness_us,
            warmup,
            warmup_completed_before_send,
        },
    );
    println!("SUBMITTING: {}", prepared.signed.hash);
    println!("encode+sign: {} us", prepared.encode_sign_us);
    println!(
        "{}->submit-spawn: {signal_to_send_us} us",
        signal.reference_kind
    );
    if let Some(lateness) = signal.deadline_lateness_us {
        println!("deadline lateness: {lateness} us");
    }
    match (warmup, warmup_completed_before_send) {
        (Some(metrics), _) => println!(
            "warm-up: {} us (primary: {}, fallback: {:?})",
            metrics.elapsed_us, metrics.primary_healthy, metrics.fallback_healthy
        ),
        (None, Some(false)) => {
            println!("warm-up: still in progress at deadline (send not blocked)")
        }
        _ => {}
    }

    let mut accepted = false;
    while let Some(response) = submission.responses.recv().await {
        let request_us = micros(response.started_at, response.completed_at);
        let reference_to_request_start_us = micros(signal.reference_at, response.started_at);
        resources.telemetry.try_record(TelemetryEvent::Submission {
            endpoint: response.endpoint.clone(),
            tx_hash: prepared.signed.hash,
            accepted: response.result.is_ok(),
            error: response.result.as_ref().err().map(ToString::to_string),
            reference_kind: signal.reference_kind,
            signal_to_request_start_us: reference_to_request_start_us,
            deadline_to_request_start_us: signal
                .deadline_lateness_us
                .map(|_| reference_to_request_start_us),
            request_us,
            signal_to_response_us: micros(signal.reference_at, response.completed_at),
        });
        match response.result {
            Ok(hash) => {
                accepted = true;
                println!(
                    "SUBMITTED: {hash} via {} ({}->request: {} us, request->response: {request_us} us)",
                    response.endpoint, signal.reference_kind, reference_to_request_start_us
                );
            }
            Err(error) => println!("SUBMISSION REJECTED by {}: {error}", response.endpoint),
        }
    }
    if !accepted {
        bail!("all mint submission endpoints rejected the transaction");
    }
    watch_receipt(
        &resources.receipt_rpc,
        prepared.signed.hash,
        &resources.telemetry,
    )
    .await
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
            bail!(
                "mint transaction reverted in block {:?}",
                receipt.block_number
            );
        }
        sleep(Duration::from_millis(100)).await;
    }
    bail!("timed out waiting for mint receipt {hash}")
}

fn spawn_feed(config: &MintConfig, telemetry: Telemetry) -> Result<mpsc::Receiver<MintFeedBatch>> {
    let feed_url = config
        .feed_url
        .clone()
        .context("mint feed is not configured")?;
    let (sender, receiver) = mpsc::channel(32);
    match config.chain {
        MintChain::Robinhood => {
            let signer = Address::from_str(DEFAULT_FEED_SIGNER)?;
            let (rh_sender, mut rh_receiver) = mpsc::channel(32);
            let options = FeedOptions {
                url: feed_url,
                chain_id: config.chain.chain_id(),
                allowed_signers: HashSet::from([signer]),
                reconnect_initial: Duration::from_millis(250),
                telemetry: Some(telemetry),
            };
            tokio::spawn(async move {
                if let Err(error) = run_robinhood_feed(options, rh_sender).await {
                    tracing::error!(%error, "Robinhood mint feed stopped");
                }
            });
            tokio::spawn(async move {
                while let Some(block) = rh_receiver.recv().await {
                    if !block.live {
                        continue;
                    }
                    let batch = MintFeedBatch {
                        received_at: block.received_at,
                        decoded_at: block.decoded_at,
                        block_number: Some(block.sequence),
                        transactions: block.transactions,
                    };
                    if sender.send(batch).await.is_err() {
                        return;
                    }
                }
            });
        }
        MintChain::Base => {
            tokio::spawn(async move {
                if let Err(error) =
                    run_base_flashblocks(feed_url, Duration::from_millis(250), sender).await
                {
                    tracing::error!(%error, "Base mint feed stopped");
                }
            });
        }
        MintChain::Shape => bail!("Shape low-latency feed adapter is not configured"),
    }
    Ok(receiver)
}

async fn wait_until_start(
    chain: MintChain,
    start_time: u64,
    offset: Duration,
    warmup_lead: Duration,
    keepalive_interval: Duration,
    submit: &RpcClient,
    fallback: Option<&RpcClient>,
) -> Result<SubmissionSignal> {
    let target_ms = start_time
        .saturating_mul(1_000)
        .saturating_add(u64::try_from(offset.as_millis()).unwrap_or(u64::MAX));
    let now_ms = unix_millis();
    let until_deadline = Duration::from_millis(target_ms.saturating_sub(now_ms));
    let reference_at = Instant::now() + until_deadline;
    let deadline = TokioInstant::now() + until_deadline;
    let warm_at = deadline
        .checked_sub(warmup_lead)
        .unwrap_or_else(TokioInstant::now)
        .max(TokioInstant::now());

    let keepalive = tokio::spawn(keepalive_until(
        chain,
        warm_at,
        keepalive_interval,
        submit.clone(),
        fallback.cloned(),
    ));
    let warm_primary = submit.clone();
    let warm_fallback = fallback.cloned();
    let warmup = start_warmup_and_wait(warm_at, deadline, async move {
        warm_submission_connections(chain, &warm_primary, warm_fallback.as_ref()).await
    })
    .await;
    keepalive.abort();

    Ok(SubmissionSignal {
        reference_at,
        reference_kind: "scheduled_deadline",
        deadline_lateness_us: Some(unix_micros().saturating_sub(target_ms.saturating_mul(1_000))),
        warmup: Some(warmup),
    })
}

async fn start_warmup_and_wait<F, T>(
    warm_at: TokioInstant,
    deadline: TokioInstant,
    warmup: F,
) -> JoinHandle<T>
where
    F: Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    sleep_until(warm_at).await;
    let handle = tokio::spawn(warmup);
    // Crucially, wait only for the deadline. A slow DNS/TCP/TLS probe remains
    // concurrent and can never postpone spawning eth_sendRawTransaction.
    sleep_until(deadline).await;
    handle
}

async fn keepalive_until(
    chain: MintChain,
    stop_at: TokioInstant,
    period: Duration,
    primary: RpcClient,
    fallback: Option<RpcClient>,
) {
    let first_tick = TokioInstant::now() + period;
    if first_tick >= stop_at {
        sleep_until(stop_at).await;
        return;
    }
    let mut ticker = interval_at(first_tick, period);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = sleep_until(stop_at) => return,
            _ = ticker.tick() => {
                // Health failures are intentionally ignored here: the exact T-N
                // warm-up and final send still run, and neither waits on logging.
                let _ = probe_connections(chain, &primary, fallback.as_ref()).await;
            }
        }
    }
}

async fn warm_submission_connections(
    chain: MintChain,
    primary: &RpcClient,
    fallback: Option<&RpcClient>,
) -> WarmupMetrics {
    let started_at = Instant::now();
    let (primary_result, fallback_result) = probe_connections(chain, primary, fallback).await;
    WarmupMetrics {
        elapsed_us: micros(started_at, Instant::now()),
        primary_healthy: primary_result,
        fallback_healthy: fallback_result,
    }
}

async fn probe_connections(
    chain: MintChain,
    primary: &RpcClient,
    fallback: Option<&RpcClient>,
) -> (bool, Option<bool>) {
    let primary_probe = probe_submission_connection(chain, primary);
    let fallback_probe = async {
        match fallback {
            Some(client) => Some(probe_submission_connection(chain, client).await),
            None => None,
        }
    };
    tokio::join!(primary_probe, fallback_probe)
}

async fn probe_submission_connection(chain: MintChain, client: &RpcClient) -> bool {
    if chain == MintChain::Robinhood {
        client.verify_submission_endpoint().await.is_ok()
    } else {
        client.verify_chain(chain.chain_id()).await.is_ok()
    }
}

fn print_state(state: &MintState, quantity: u64) -> Result<()> {
    println!(
        "Mint price: {} ETH each",
        format_ether(state.drop.mint_price)
    );
    println!(
        "Total value: {} ETH",
        format_ether(state.drop.total_value(quantity)?)
    );
    println!("Start: {}", state.drop.start_time);
    println!("End: {}", state.drop.end_time);
    println!(
        "Per-wallet max: {}",
        state.drop.max_total_mintable_by_wallet
    );
    println!("Fee recipient: {}", state.fee_recipient);
    println!(
        "Supply: {} / {}",
        state.stats.total_supply, state.stats.max_supply
    );
    Ok(())
}

fn record_mint(
    telemetry: &Telemetry,
    status: &'static str,
    config: &MintConfig,
    collection: Address,
    prepared: &PreparedMint,
    activation_tx_hash: Option<B256>,
    timing: MintTiming,
) {
    telemetry.try_record(TelemetryEvent::Mint {
        status,
        chain: config.chain.name(),
        collection,
        quantity: config.quantity,
        unit_price: prepared.unit_price,
        activation_tx_hash,
        signed_tx_hash: Some(prepared.signed.hash),
        encode_sign_us: prepared.encode_sign_us,
        reference_kind: timing.reference_kind,
        signal_to_send_us: timing.signal_to_send_us,
        deadline_lateness_us: timing.deadline_lateness_us,
        warmup_us: timing.warmup.map(|value| value.elapsed_us),
        warmup_primary_healthy: timing.warmup.map(|value| value.primary_healthy),
        warmup_fallback_healthy: timing.warmup.and_then(|value| value.fallback_healthy),
        warmup_completed_before_send: timing.warmup_completed_before_send,
        reason: None,
    });
}

fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn unix_millis() -> u64 {
    u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(u64::MAX)
}

fn unix_micros() -> u64 {
    u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_micros(),
    )
    .unwrap_or(u64::MAX)
}

fn micros(start: Instant, end: Instant) -> u64 {
    u64::try_from(end.saturating_duration_since(start).as_micros()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn slow_warmup_never_blocks_submission_deadline() {
        let now = TokioInstant::now();
        let warm_at = now + Duration::from_secs(4);
        let deadline = now + Duration::from_secs(5);
        let handle = start_warmup_and_wait(warm_at, deadline, async {
            sleep(Duration::from_secs(10)).await;
            7_u8
        })
        .await;

        assert_eq!(TokioInstant::now(), deadline);
        assert!(!handle.is_finished());
        handle.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn completed_warmup_is_available_before_deadline() {
        let now = TokioInstant::now();
        let warm_at = now + Duration::from_secs(4);
        let deadline = now + Duration::from_secs(5);
        let handle = start_warmup_and_wait(warm_at, deadline, async { 11_u8 }).await;

        assert_eq!(TokioInstant::now(), deadline);
        assert!(handle.is_finished());
        assert_eq!(handle.await.unwrap(), 11);
    }
}
