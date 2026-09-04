use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufWriter, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel},
    },
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

use alloy_primitives::{Address, B256, U256};
use anyhow::{Context, Result, bail};
use serde::Serialize;
const SCHEMA_VERSION: u8 = 3;

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LifecycleState {
    Waiting,
    ShuttingDown,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OpportunityStatus {
    Rejected,
    DryRun,
    SubmissionStarted,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HealthLevel {
    Info,
    Warn,
    Error,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct StageTimings {
    pub feed_decode_us: u64,
    pub decoded_to_inspect_us: u64,
    pub detect_us: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub risk_us: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub encode_sign_us: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signal_to_send_us: Option<u64>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
// Inline opportunity records avoid heap indirection on the caller; the
// bounded queue allocates its fixed storage once before feed processing.
#[allow(clippy::large_enum_variant)]
pub enum TelemetryEvent {
    Lifecycle {
        state: LifecycleState,
        target: Address,
    },
    Opportunity {
        status: OpportunityStatus,
        target: Address,
        sequence: u64,
        launch_tx_hash: B256,
        #[serde(skip_serializing_if = "Option::is_none")]
        pool_id: Option<B256>,
        #[serde(skip_serializing_if = "Option::is_none")]
        hook: Option<Address>,
        #[serde(skip_serializing_if = "Option::is_none")]
        currency0: Option<Address>,
        #[serde(skip_serializing_if = "Option::is_none")]
        currency1: Option<Address>,
        #[serde(skip_serializing_if = "Option::is_none")]
        fee: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        tick_spacing: Option<i32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        zero_for_one: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        positions: Option<usize>,
        #[serde(skip_serializing_if = "Option::is_none")]
        launch_source: Option<&'static str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        locked_quote: Option<U256>,
        #[serde(skip_serializing_if = "Option::is_none")]
        signed_tx_hash: Option<B256>,
        expected_hook_codehash: B256,
        sell_probe_enabled: bool,
        amount_in: U256,
        #[serde(skip_serializing_if = "Option::is_none")]
        predicted_amount_out: Option<U256>,
        #[serde(skip_serializing_if = "Option::is_none")]
        min_amount_out: Option<U256>,
        #[serde(skip_serializing_if = "Option::is_none")]
        launch_sqrt_price_x96: Option<U256>,
        #[serde(skip_serializing_if = "Option::is_none")]
        final_sqrt_price_x96: Option<U256>,
        #[serde(skip_serializing_if = "Option::is_none")]
        final_tick: Option<i32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        ticks_crossed: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        average_price_premium_bps: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        final_price_impact_bps: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        timings: StageTimings,
    },
    Submission {
        endpoint: String,
        tx_hash: B256,
        accepted: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        reference_kind: &'static str,
        signal_to_request_start_us: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        deadline_to_request_start_us: Option<u64>,
        request_us: u64,
        signal_to_response_us: u64,
    },
    Mint {
        status: &'static str,
        chain: &'static str,
        collection: Address,
        quantity: u64,
        unit_price: U256,
        #[serde(skip_serializing_if = "Option::is_none")]
        activation_tx_hash: Option<B256>,
        #[serde(skip_serializing_if = "Option::is_none")]
        signed_tx_hash: Option<B256>,
        encode_sign_us: u64,
        reference_kind: &'static str,
        signal_to_send_us: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        deadline_lateness_us: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        warmup_us: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        warmup_primary_healthy: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        warmup_fallback_healthy: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        warmup_completed_before_send: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    Receipt {
        tx_hash: B256,
        status: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        block_number: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        gas_used: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        spent: Option<U256>,
        #[serde(skip_serializing_if = "Option::is_none")]
        received: Option<U256>,
    },
    Health {
        component: &'static str,
        level: HealthLevel,
        message: String,
    },
}

#[derive(Debug)]
struct QueuedEvent {
    occurred_unix_ms: u64,
    event: TelemetryEvent,
}

#[derive(Debug)]
// Keeping events inline avoids a heap allocation in try_record; the bounded
// channel deliberately pays a small fixed memory cost at startup instead.
#[allow(clippy::large_enum_variant)]
enum Message {
    Event(QueuedEvent),
    Shutdown,
}

#[derive(Clone, Debug)]
pub struct Telemetry {
    sender: SyncSender<Message>,
    dropped: Arc<AtomicU64>,
}

#[derive(Debug)]
pub struct TelemetryWorker {
    sender: SyncSender<Message>,
    thread: Option<thread::JoinHandle<()>>,
}

#[derive(Serialize)]
struct Record<'a> {
    schema_version: u8,
    occurred_unix_ms: u64,
    dropped_events_total: u64,
    #[serde(flatten)]
    event: &'a TelemetryEvent,
}

impl Telemetry {
    pub fn start(
        path: PathBuf,
        capacity: usize,
        flush_interval: Duration,
        max_bytes: u64,
    ) -> Result<(Self, TelemetryWorker)> {
        if capacity == 0 {
            bail!("telemetry channel capacity must be greater than zero");
        }
        if max_bytes < 1_048_576 {
            bail!("telemetry max bytes must be at least 1 MiB");
        }
        let writer = RollingJsonlWriter::open(path, max_bytes)?;
        let (sender, receiver) = sync_channel(capacity);
        let dropped = Arc::new(AtomicU64::new(0));
        let writer_dropped = dropped.clone();
        let worker = thread::Builder::new()
            .name("open-sniper-telemetry".into())
            .spawn(move || run_writer(receiver, writer, flush_interval, &writer_dropped))
            .context("spawn telemetry writer thread")?;
        Ok((
            Self {
                sender: sender.clone(),
                dropped,
            },
            TelemetryWorker {
                sender,
                thread: Some(worker),
            },
        ))
    }

    /// Enqueues telemetry without waiting. A full or failed logger always drops
    /// the event instead of adding latency to transaction construction/submission.
    pub fn try_record(&self, event: TelemetryEvent) {
        let queued = QueuedEvent {
            occurred_unix_ms: unix_millis(),
            event,
        };
        if self.sender.try_send(Message::Event(queued)).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[must_use]
    pub fn dropped_events(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

impl Drop for TelemetryWorker {
    fn drop(&mut self) {
        // Shutdown happens after the latency-critical operation. Blocking here
        // is intentional so accepted/reverted evidence is flushed before exit.
        let _ = self.sender.send(Message::Shutdown);
        if let Some(worker) = self.thread.take() {
            let _ = worker.join();
        }
    }
}

fn run_writer(
    receiver: Receiver<Message>,
    mut writer: RollingJsonlWriter,
    flush_interval: Duration,
    dropped: &AtomicU64,
) {
    let mut last_flush = std::time::Instant::now();
    let mut write_error_reported = false;
    loop {
        match receiver.recv_timeout(flush_interval) {
            Ok(Message::Event(queued)) => {
                let record = Record {
                    schema_version: SCHEMA_VERSION,
                    occurred_unix_ms: queued.occurred_unix_ms,
                    dropped_events_total: dropped.load(Ordering::Relaxed),
                    event: &queued.event,
                };
                if let Err(error) = writer.write_record(&record) {
                    dropped.fetch_add(1, Ordering::Relaxed);
                    if !write_error_reported {
                        eprintln!("telemetry write failed: {error}");
                        write_error_reported = true;
                    }
                }
                if last_flush.elapsed() < flush_interval {
                    continue;
                }
            }
            Ok(Message::Shutdown) | Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {}
        }
        if let Err(error) = writer.flush()
            && !write_error_reported
        {
            eprintln!("telemetry flush failed: {error}");
            write_error_reported = true;
        }
        last_flush = std::time::Instant::now();
    }
    let _ = writer.flush();
}

struct RollingJsonlWriter {
    path: PathBuf,
    writer: BufWriter<File>,
    bytes_written: u64,
    max_bytes: u64,
}

impl RollingJsonlWriter {
    fn open(path: PathBuf, max_bytes: u64) -> Result<Self> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)
                .with_context(|| format!("create telemetry directory {}", parent.display()))?;
        }
        let file = open_private_append(&path)?;
        let bytes_written = file.metadata()?.len();
        Ok(Self {
            path,
            writer: BufWriter::with_capacity(64 * 1024, file),
            bytes_written,
            max_bytes,
        })
    }

    fn write_record(&mut self, record: &Record<'_>) -> io::Result<()> {
        let mut line = serde_json::to_vec(record).map_err(io::Error::other)?;
        line.push(b'\n');
        let line_length = u64::try_from(line.len()).map_err(io::Error::other)?;
        if self.bytes_written != 0
            && self.bytes_written.saturating_add(line_length) > self.max_bytes
        {
            self.rotate()?;
        }
        self.writer.write_all(&line)?;
        self.bytes_written = self.bytes_written.saturating_add(line_length);
        Ok(())
    }

    fn rotate(&mut self) -> io::Result<()> {
        self.writer.flush()?;
        let backup = backup_path(&self.path);
        if backup.exists() {
            fs::remove_file(&backup)?;
        }
        fs::rename(&self.path, &backup)?;
        self.writer = BufWriter::with_capacity(64 * 1024, open_private_append(&self.path)?);
        self.bytes_written = 0;
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
}

fn open_private_append(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    options.mode(0o600);
    let file = options.open(path)?;
    #[cfg(unix)]
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(file)
}

fn backup_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".1");
    path.with_file_name(name)
}

fn unix_millis() -> u64 {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    u64::try_from(millis).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_channel_drops_instead_of_blocking() {
        let (sender, _receiver) = sync_channel(1);
        let telemetry = Telemetry {
            sender,
            dropped: Arc::new(AtomicU64::new(0)),
        };
        telemetry.try_record(TelemetryEvent::Lifecycle {
            state: LifecycleState::Waiting,
            target: Address::ZERO,
        });
        telemetry.try_record(TelemetryEvent::Lifecycle {
            state: LifecycleState::Waiting,
            target: Address::ZERO,
        });
        assert_eq!(telemetry.dropped_events(), 1);
    }

    #[test]
    fn writes_jsonl_and_flushes_on_shutdown() {
        let path = std::env::temp_dir().join(format!(
            "open-sniper-telemetry-{}-{}.jsonl",
            std::process::id(),
            unix_millis()
        ));
        let (telemetry, worker) =
            Telemetry::start(path.clone(), 8, Duration::from_secs(60), 1_048_576).unwrap();
        telemetry.try_record(TelemetryEvent::Lifecycle {
            state: LifecycleState::Waiting,
            target: Address::with_last_byte(7),
        });
        drop(worker);
        let contents = fs::read_to_string(&path).unwrap();
        assert!(contents.contains("\"event\":\"lifecycle\""));
        assert!(contents.ends_with('\n'));
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn serializes_complete_opportunity_without_raw_transaction() {
        let event = TelemetryEvent::Opportunity {
            status: OpportunityStatus::SubmissionStarted,
            target: Address::with_last_byte(1),
            sequence: 42,
            launch_tx_hash: B256::with_last_byte(2),
            pool_id: Some(B256::with_last_byte(3)),
            hook: Some(Address::ZERO),
            currency0: Some(Address::ZERO),
            currency1: Some(Address::with_last_byte(1)),
            fee: Some(3_000),
            tick_spacing: Some(60),
            zero_for_one: Some(true),
            positions: Some(1),
            launch_source: Some("pons-v2"),
            locked_quote: Some(U256::from(500)),
            signed_tx_hash: Some(B256::with_last_byte(4)),
            expected_hook_codehash: B256::ZERO,
            sell_probe_enabled: true,
            amount_in: U256::from(100),
            predicted_amount_out: Some(U256::from(200)),
            min_amount_out: Some(U256::from(190)),
            launch_sqrt_price_x96: Some(U256::from(1)),
            final_sqrt_price_x96: Some(U256::from(2)),
            final_tick: Some(1),
            ticks_crossed: Some(0),
            average_price_premium_bps: Some(100),
            final_price_impact_bps: Some(50),
            reason: None,
            timings: StageTimings {
                signal_to_send_us: Some(75),
                ..StageTimings::default()
            },
        };
        let json = serde_json::to_string(&event).unwrap();
        assert!(json.contains("\"event\":\"opportunity\""));
        assert!(json.contains("\"signal_to_send_us\":75"));
        assert!(json.contains("\"launch_source\":\"pons-v2\""));
        assert!(!json.contains("raw_transaction"));
        assert!(!json.contains("private_key"));
    }

    #[test]
    fn serializes_scheduled_mint_deadline_metrics() {
        let event = TelemetryEvent::Mint {
            status: "submission_started",
            chain: "robinhood",
            collection: Address::with_last_byte(1),
            quantity: 1,
            unit_price: U256::from(100),
            activation_tx_hash: None,
            signed_tx_hash: Some(B256::with_last_byte(2)),
            encode_sign_us: 129,
            reference_kind: "scheduled_deadline",
            signal_to_send_us: 17,
            deadline_lateness_us: Some(23),
            warmup_us: Some(1_500),
            warmup_primary_healthy: Some(true),
            warmup_fallback_healthy: None,
            warmup_completed_before_send: Some(true),
            reason: None,
        };
        let json = serde_json::to_string(&event).unwrap();
        assert!(json.contains("\"reference_kind\":\"scheduled_deadline\""));
        assert!(json.contains("\"deadline_lateness_us\":23"));
        assert!(json.contains("\"warmup_us\":1500"));
        assert!(!json.contains("warmup_fallback_healthy"));
    }
}
