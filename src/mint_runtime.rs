use std::{
    collections::HashSet,
    str::FromStr,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use alloy_primitives::{Address, B256, U256, utils::format_ether};
use anyhow::{Context, Result, anyhow, bail};
use tokio::{sync::mpsc, time::sleep};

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
                prepared.encode_sign_us,
            );
            println!(
                "DRY RUN: signed {} and did not broadcast",
                prepared.signed.hash
            );
            return Ok(());
        }
        if !state.drop.active_at(now) {
            println!(
                "WAITING: public mint starts at unix {}",
                state.drop.start_time
            );
            wait_until_start(
                config.chain,
                state.drop.start_time,
                config.trigger_offset,
                &submit,
            )
            .await?;
        }
        let signal_at = Instant::now();
        return broadcast_and_report(
            &config,
            collection,
            prepared,
            None,
            signal_at,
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
                    micros(signal_at, Instant::now()),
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
                signal_at,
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
    signal_at: Instant,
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
    let signal_to_send_us = micros(signal_at, send_at);
    record_mint(
        &resources.telemetry,
        "submission_started",
        config,
        collection,
        &prepared,
        activation.as_ref().map(|value| value.transaction_hash),
        signal_to_send_us,
    );
    println!("SUBMITTING: {}", prepared.signed.hash);
    println!("encode+sign: {} us", prepared.encode_sign_us);
    println!("signal->send: {signal_to_send_us} us");

    let mut accepted = false;
    while let Some(response) = submission.responses.recv().await {
        let request_us = micros(response.started_at, response.completed_at);
        resources.telemetry.try_record(TelemetryEvent::Submission {
            endpoint: response.endpoint.clone(),
            tx_hash: prepared.signed.hash,
            accepted: response.result.is_ok(),
            error: response.result.as_ref().err().map(ToString::to_string),
            signal_to_request_start_us: micros(signal_at, response.started_at),
            request_us,
            signal_to_response_us: micros(signal_at, response.completed_at),
        });
        match response.result {
            Ok(hash) => {
                accepted = true;
                println!(
                    "SUBMITTED: {hash} via {} ({request_us} us)",
                    response.endpoint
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
    submit: &RpcClient,
) -> Result<()> {
    let target_ms = start_time
        .saturating_mul(1_000)
        .saturating_add(u64::try_from(offset.as_millis()).unwrap_or(u64::MAX));
    let now_ms = unix_millis();
    if target_ms > now_ms.saturating_add(750) {
        sleep(Duration::from_millis(target_ms - now_ms - 750)).await;
    }
    // Warm the exact HTTP/TLS pool shortly before the deadline.
    if chain == MintChain::Robinhood {
        submit.verify_submission_endpoint().await?;
    } else {
        submit.chain_id().await?;
    }
    let now_ms = unix_millis();
    if target_ms > now_ms {
        sleep(Duration::from_millis(target_ms - now_ms)).await;
    }
    Ok(())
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
    signal_to_send_us: u64,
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
        signal_to_send_us,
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

fn micros(start: Instant, end: Instant) -> u64 {
    u64::try_from(end.saturating_duration_since(start).as_micros()).unwrap_or(u64::MAX)
}
