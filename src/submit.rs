use std::{
    sync::Arc,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

use alloy_primitives::{Address, B256, U256, keccak256};
use anyhow::{Context, Result, anyhow, bail};
use reqwest::Client;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::{
    ROBINHOOD_MAINNET_CHAIN_ID,
    tx::{SignedTransaction, decode_hex_quantity},
};

#[derive(Clone, Debug)]
pub struct RpcClient {
    url: Arc<str>,
    client: Client,
    next_id: Arc<AtomicU64>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Receipt {
    pub transaction_hash: B256,
    pub block_number: Option<String>,
    pub status: Option<String>,
    pub gas_used: Option<String>,
    #[serde(default)]
    pub logs: Vec<RpcLog>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct RpcLog {
    #[serde(default)]
    pub topics: Vec<B256>,
    pub data: String,
}

#[derive(Debug)]
pub struct Submission {
    pub responses: mpsc::Receiver<SubmissionResponse>,
}

#[derive(Debug)]
pub struct SubmissionResponse {
    pub endpoint: String,
    pub result: Result<B256>,
    pub started_at: Instant,
    pub completed_at: Instant,
}

#[derive(Clone, Copy, Debug)]
pub struct FeeHistorySnapshot {
    pub next_base_fee_per_gas: u128,
    pub reward_percentile_per_gas: u128,
}

#[derive(Clone, Debug)]
pub struct SubmissionFanout {
    workers: Vec<mpsc::Sender<SubmissionJob>>,
}

#[derive(Debug)]
struct SubmissionJob {
    body: Arc<Vec<u8>>,
    expected: B256,
    responses: mpsc::Sender<SubmissionResponse>,
}

impl RpcClient {
    pub fn new(url: impl Into<Arc<str>>, timeout: Duration) -> Result<Self> {
        let client = Client::builder()
            .tcp_nodelay(true)
            // Scheduled mints can wait for hours. Keep reusable sockets longer;
            // the mint scheduler also probes them periodically and again before
            // the deadline so an expired idle connection cannot block FCFS send.
            .pool_idle_timeout(Duration::from_secs(600))
            .pool_max_idle_per_host(4)
            .timeout(timeout)
            .http2_adaptive_window(true)
            .build()?;
        Ok(Self {
            url: url.into(),
            client,
            next_id: Arc::new(AtomicU64::new(1)),
        })
    }

    #[must_use]
    pub fn label(&self) -> String {
        self.url.to_string()
    }

    pub async fn request(&self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let response = self
            .client
            .post(self.url.as_ref())
            .json(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .send()
            .await
            .with_context(|| format!("RPC request {method} to {}", self.url))?;
        let status = response.status();
        let body: Value = response.json().await.context("decode RPC response")?;
        if !status.is_success() {
            bail!("RPC HTTP {status}: {body}");
        }
        if let Some(error) = body.get("error") {
            bail!("RPC {method} error: {error}");
        }
        body.get("result")
            .cloned()
            .ok_or_else(|| anyhow!("RPC {method} response has no result"))
    }

    pub async fn chain_id(&self) -> Result<u64> {
        let result = self.request("eth_chainId", json!([])).await?;
        let value = string_result(&result)?;
        let chain = decode_hex_quantity(value)?;
        u64::try_from(chain).context("chain ID exceeds u64")
    }

    pub async fn verify_robinhood_mainnet(&self) -> Result<()> {
        self.verify_chain(ROBINHOOD_MAINNET_CHAIN_ID).await
    }

    pub async fn verify_chain(&self, expected: u64) -> Result<()> {
        let chain = self.chain_id().await?;
        if chain != expected {
            bail!("RPC chain ID is {chain}, expected {expected}");
        }
        Ok(())
    }

    /// Verifies that a submission-only endpoint exposes `eth_sendRawTransaction`
    /// without sending a valid transaction. A healthy endpoint must reject the
    /// deliberately empty raw payload with any error except "method not found".
    pub async fn verify_submission_endpoint(&self) -> Result<()> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let response = self
            .client
            .post(self.url.as_ref())
            .json(&json!({
                "jsonrpc":"2.0",
                "id":id,
                "method":"eth_sendRawTransaction",
                "params":["0x"]
            }))
            .send()
            .await
            .with_context(|| format!("submission health check to {}", self.url))?;
        let body: Value = response
            .json()
            .await
            .context("decode submission health response")?;
        validate_submission_probe(&body)
    }

    pub async fn balance(&self, address: Address) -> Result<U256> {
        self.balance_at(address, "latest").await
    }

    pub async fn pending_balance(&self, address: Address) -> Result<U256> {
        self.balance_at(address, "pending").await
    }

    async fn balance_at(&self, address: Address, block: &str) -> Result<U256> {
        let result = self
            .request("eth_getBalance", json!([address, block]))
            .await?;
        decode_hex_quantity(string_result(&result)?)
    }

    pub async fn pending_nonce(&self, address: Address) -> Result<u64> {
        self.transaction_count(address, "pending").await
    }

    pub async fn latest_nonce(&self, address: Address) -> Result<u64> {
        self.transaction_count(address, "latest").await
    }

    async fn transaction_count(&self, address: Address, block: &str) -> Result<u64> {
        let result = self
            .request("eth_getTransactionCount", json!([address, block]))
            .await?;
        u64::try_from(decode_hex_quantity(string_result(&result)?)?).context("nonce exceeds u64")
    }

    pub async fn block_number(&self) -> Result<u64> {
        let result = self.request("eth_blockNumber", json!([])).await?;
        u64::try_from(decode_hex_quantity(string_result(&result)?)?)
            .context("block number exceeds u64")
    }

    pub async fn gas_price(&self) -> Result<u128> {
        let result = self.request("eth_gasPrice", json!([])).await?;
        u128::try_from(decode_hex_quantity(string_result(&result)?)?)
            .context("gas price exceeds u128")
    }

    pub async fn max_priority_fee_per_gas(&self) -> Result<u128> {
        let result = self.request("eth_maxPriorityFeePerGas", json!([])).await?;
        u128::try_from(decode_hex_quantity(string_result(&result)?)?)
            .context("priority fee exceeds u128")
    }

    pub async fn fee_history(
        &self,
        block_count: u64,
        reward_percentile: f64,
    ) -> Result<FeeHistorySnapshot> {
        if block_count == 0 || !(0.0..=100.0).contains(&reward_percentile) {
            bail!("invalid eth_feeHistory request");
        }
        let result = self
            .request(
                "eth_feeHistory",
                json!([format!("0x{block_count:x}"), "latest", [reward_percentile]]),
            )
            .await?;
        let base_fees = result
            .get("baseFeePerGas")
            .and_then(Value::as_array)
            .context("eth_feeHistory response has no baseFeePerGas")?;
        let next_base_fee_per_gas = base_fees
            .last()
            .and_then(Value::as_str)
            .context("eth_feeHistory response has no next base fee")
            .and_then(|value| {
                u128::try_from(decode_hex_quantity(value)?).context("base fee exceeds u128")
            })?;
        let reward_percentile_per_gas = result
            .get("reward")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|row| row.as_array().and_then(|values| values.first()))
            .filter_map(Value::as_str)
            .map(|value| {
                decode_hex_quantity(value)
                    .and_then(|value| u128::try_from(value).context("priority fee exceeds u128"))
            })
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .max()
            .unwrap_or_default();
        Ok(FeeHistorySnapshot {
            next_base_fee_per_gas,
            reward_percentile_per_gas,
        })
    }

    pub async fn l1_fee_upper_bound(&self, unsigned_transaction_size: usize) -> Result<U256> {
        const GAS_PRICE_ORACLE: Address = Address::new([
            0x42, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x0f,
        ]);
        let size = U256::from(unsigned_transaction_size);
        let data = encode_single_u256_call("getL1FeeUpperBound(uint256)", size);
        decode_abi_u256(
            &self
                .eth_call(GAS_PRICE_ORACLE, &data)
                .await
                .context("query Base L1 fee upper bound")?,
        )
    }

    pub async fn operator_fee(&self, gas_limit: u64) -> Result<U256> {
        const GAS_PRICE_ORACLE: Address = Address::new([
            0x42, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x0f,
        ]);
        let data = encode_single_u256_call("getOperatorFee(uint256)", U256::from(gas_limit));
        decode_abi_u256(
            &self
                .eth_call(GAS_PRICE_ORACLE, &data)
                .await
                .context("query Base operator fee")?,
        )
    }

    pub async fn code(&self, address: Address) -> Result<Vec<u8>> {
        let result = self
            .request("eth_getCode", json!([address, "latest"]))
            .await?;
        decode_hex_data(string_result(&result)?)
    }

    pub async fn eth_call(&self, to: Address, data: &[u8]) -> Result<Vec<u8>> {
        self.eth_call_at(to, data, "latest").await
    }

    pub async fn eth_call_pending(&self, to: Address, data: &[u8]) -> Result<Vec<u8>> {
        self.eth_call_at(to, data, "pending").await
    }

    async fn eth_call_at(&self, to: Address, data: &[u8], block: &str) -> Result<Vec<u8>> {
        let result = self
            .request(
                "eth_call",
                json!([{"to":to,"data":format!("0x{}", hex::encode(data))}, block]),
            )
            .await?;
        decode_hex_data(string_result(&result)?)
    }

    pub async fn token_decimals(&self, token: Address) -> Result<u8> {
        let result = self.eth_call(token, &keccak256(b"decimals()")[..4]).await?;
        if result.len() < 32 {
            bail!("token decimals() returned truncated data");
        }
        u8::try_from(U256::from_be_slice(&result[..32])).context("token decimals exceed uint8")
    }

    pub async fn erc20_balance(&self, token: Address, owner: Address) -> Result<U256> {
        let data = encode_address_call("balanceOf(address)", owner);
        decode_abi_u256(
            &self
                .eth_call_pending(token, &data)
                .await
                .context("query ERC-20 balance")?,
        )
    }

    pub async fn erc20_allowance(
        &self,
        token: Address,
        owner: Address,
        spender: Address,
    ) -> Result<U256> {
        let data = encode_two_address_call("allowance(address,address)", owner, spender);
        decode_abi_u256(
            &self
                .eth_call_pending(token, &data)
                .await
                .context("query ERC-20 allowance")?,
        )
    }

    pub async fn send_raw(&self, raw: &[u8]) -> Result<B256> {
        let result = self
            .request(
                "eth_sendRawTransaction",
                json!([format!("0x{}", hex::encode(raw))]),
            )
            .await?;
        string_result(&result)?
            .parse()
            .context("invalid submitted transaction hash")
    }

    async fn send_prepared(&self, body: &[u8]) -> Result<B256> {
        let response = self
            .client
            .post(self.url.as_ref())
            .header("content-type", "application/json")
            .body(body.to_vec())
            .send()
            .await
            .with_context(|| format!("prepared submission to {}", self.url))?;
        let status = response.status();
        let body: Value = response
            .json()
            .await
            .context("decode submission response")?;
        if !status.is_success() {
            bail!("RPC HTTP {status}: {body}");
        }
        if let Some(error) = body.get("error") {
            bail!("RPC eth_sendRawTransaction error: {error}");
        }
        body.get("result")
            .and_then(Value::as_str)
            .context("submission response has no transaction hash")?
            .parse()
            .context("invalid submitted transaction hash")
    }

    pub async fn receipt(&self, hash: B256) -> Result<Option<Receipt>> {
        let result = self
            .request("eth_getTransactionReceipt", json!([hash]))
            .await?;
        if result.is_null() {
            Ok(None)
        } else {
            Ok(Some(serde_json::from_value(result)?))
        }
    }
}

impl SubmissionFanout {
    pub fn new(clients: Vec<RpcClient>) -> Result<Self> {
        if clients.is_empty() {
            bail!("submission fanout requires at least one endpoint");
        }
        let mut workers = Vec::with_capacity(clients.len());
        for client in clients {
            let (sender, mut receiver) = mpsc::channel::<SubmissionJob>(4);
            tokio::spawn(async move {
                while let Some(job) = receiver.recv().await {
                    let label = client.label();
                    let started_at = Instant::now();
                    let result = client.send_prepared(&job.body).await.and_then(|hash| {
                        if hash == job.expected {
                            Ok(hash)
                        } else {
                            bail!("RPC returned mismatched transaction hash {hash}")
                        }
                    });
                    let completed_at = Instant::now();
                    let _ = job
                        .responses
                        .send(SubmissionResponse {
                            endpoint: label,
                            result,
                            started_at,
                            completed_at,
                        })
                        .await;
                }
            });
            workers.push(sender);
        }
        Ok(Self { workers })
    }

    #[must_use]
    pub fn submit(&self, transaction: &SignedTransaction) -> Submission {
        let body = Arc::new(
            serde_json::to_vec(&json!({
                "jsonrpc":"2.0",
                "id":1,
                "method":"eth_sendRawTransaction",
                "params":[format!("0x{}", hex::encode(&transaction.raw))]
            }))
            .expect("serialize fixed JSON-RPC submission"),
        );
        let (responses_sender, responses) = mpsc::channel(self.workers.len());
        for worker in &self.workers {
            let job = SubmissionJob {
                body: body.clone(),
                expected: transaction.hash,
                responses: responses_sender.clone(),
            };
            if worker.try_send(job).is_err() {
                let sender = responses_sender.clone();
                tokio::spawn(async move {
                    let now = Instant::now();
                    let _ = sender
                        .send(SubmissionResponse {
                            endpoint: "submission_worker".into(),
                            result: Err(anyhow!("submission worker queue is unavailable")),
                            started_at: now,
                            completed_at: now,
                        })
                        .await;
                });
            }
        }
        drop(responses_sender);
        Submission { responses }
    }
}

#[must_use]
pub fn submit_async(
    transaction: SignedTransaction,
    primary: RpcClient,
    fallback: Option<RpcClient>,
) -> Submission {
    let capacity = if fallback.is_some() { 2 } else { 1 };
    let (sender, responses) = mpsc::channel(capacity);
    spawn_send(
        primary,
        transaction.raw.clone(),
        transaction.hash,
        sender.clone(),
    );
    if let Some(fallback) = fallback {
        spawn_send(fallback, transaction.raw, transaction.hash, sender);
    }
    Submission { responses }
}

fn spawn_send(
    client: RpcClient,
    raw: Vec<u8>,
    expected: B256,
    sender: mpsc::Sender<SubmissionResponse>,
) {
    tokio::spawn(async move {
        let label = client.label();
        let started_at = Instant::now();
        let result = client.send_raw(&raw).await.and_then(|hash| {
            if hash == expected {
                Ok(hash)
            } else {
                bail!("RPC returned mismatched transaction hash {hash}")
            }
        });
        let completed_at = Instant::now();
        let _ = sender
            .send(SubmissionResponse {
                endpoint: label,
                result,
                started_at,
                completed_at,
            })
            .await;
    });
}

pub async fn verify_v3_executor(
    rpc: &RpcClient,
    executor: Address,
    owner: Address,
    factory: Address,
    quote_token: Address,
) -> Result<()> {
    if rpc.code(executor).await?.is_empty() {
        bail!("V3_EXECUTOR has no deployed code");
    }
    let owner_result = rpc.eth_call(executor, &keccak256(b"owner()")[..4]).await?;
    let actual_owner = decode_abi_address(&owner_result).context("decode V3 executor owner()")?;
    if actual_owner != owner {
        bail!("V3 executor owner is {actual_owner}, configured wallet is {owner}");
    }
    let factory_result = rpc
        .eth_call(executor, &keccak256(b"factory()")[..4])
        .await?;
    let actual_factory =
        decode_abi_address(&factory_result).context("decode V3 executor factory()")?;
    if actual_factory != factory {
        bail!("V3 executor factory is {actual_factory}, configured value is {factory}");
    }
    let quote_result = rpc
        .eth_call(executor, &keccak256(b"quoteToken()")[..4])
        .await?;
    let actual_quote =
        decode_abi_address(&quote_result).context("decode V3 executor quoteToken()")?;
    if actual_quote != quote_token {
        bail!("V3 executor quote token is {actual_quote}, configured value is {quote_token}");
    }
    Ok(())
}

pub async fn verify_executor(
    rpc: &RpcClient,
    executor: Address,
    owner: Address,
    manager: Address,
) -> Result<()> {
    if rpc.code(executor).await?.is_empty() {
        bail!("EXECUTOR_ADDRESS has no deployed code");
    }
    let owner_result = rpc.eth_call(executor, &keccak256(b"owner()")[..4]).await?;
    let actual_owner = decode_abi_address(&owner_result).context("decode executor owner()")?;
    if actual_owner != owner {
        bail!("executor owner is {actual_owner}, configured wallet is {owner}");
    }
    let manager_result = rpc
        .eth_call(executor, &keccak256(b"poolManager()")[..4])
        .await?;
    let actual_manager =
        decode_abi_address(&manager_result).context("decode executor poolManager()")?;
    if actual_manager != manager {
        bail!("executor PoolManager is {actual_manager}, configured value is {manager}");
    }
    Ok(())
}

fn decode_abi_address(data: &[u8]) -> Result<Address> {
    if data.len() < 32 || data[..12].iter().any(|byte| *byte != 0) {
        bail!("invalid ABI address result");
    }
    Ok(Address::from_slice(&data[12..32]))
}

fn decode_abi_u256(data: &[u8]) -> Result<U256> {
    if data.len() < 32 {
        bail!("invalid ABI uint256 result");
    }
    Ok(U256::from_be_slice(&data[..32]))
}

fn encode_single_u256_call(signature: &str, value: U256) -> Vec<u8> {
    let mut data = Vec::with_capacity(36);
    data.extend_from_slice(&keccak256(signature.as_bytes())[..4]);
    data.extend_from_slice(&value.to_be_bytes::<32>());
    data
}

fn encode_address_call(signature: &str, address: Address) -> Vec<u8> {
    let mut data = Vec::with_capacity(36);
    data.extend_from_slice(&keccak256(signature.as_bytes())[..4]);
    data.extend_from_slice(&[0_u8; 12]);
    data.extend_from_slice(address.as_slice());
    data
}

fn encode_two_address_call(signature: &str, first: Address, second: Address) -> Vec<u8> {
    let mut data = Vec::with_capacity(68);
    data.extend_from_slice(&keccak256(signature.as_bytes())[..4]);
    for address in [first, second] {
        data.extend_from_slice(&[0_u8; 12]);
        data.extend_from_slice(address.as_slice());
    }
    data
}

fn string_result(value: &Value) -> Result<&str> {
    value
        .as_str()
        .ok_or_else(|| anyhow!("RPC result is not a string"))
}

fn decode_hex_data(value: &str) -> Result<Vec<u8>> {
    hex::decode(value.strip_prefix("0x").unwrap_or(value)).context("invalid RPC hex data")
}

fn validate_submission_probe(body: &Value) -> Result<()> {
    if body.get("result").is_some() {
        bail!("submission endpoint unexpectedly accepted empty transaction bytes");
    }
    let error = body
        .get("error")
        .ok_or_else(|| anyhow!("submission endpoint returned neither result nor error"))?;
    if error.get("code").and_then(Value::as_i64) == Some(-32601) {
        bail!("submission endpoint does not expose eth_sendRawTransaction");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abi_address_result_is_strict() {
        let address = Address::with_last_byte(7);
        let mut word = [0_u8; 32];
        word[12..].copy_from_slice(address.as_slice());
        assert_eq!(decode_abi_address(&word).unwrap(), address);
    }

    #[test]
    fn submission_probe_requires_available_but_rejecting_method() {
        assert!(
            validate_submission_probe(&json!({
                "error":{"code":-32602,"message":"invalid transaction bytes"}
            }))
            .is_ok()
        );
        assert!(
            validate_submission_probe(&json!({
                "error":{"code":-32601,"message":"method not found"}
            }))
            .is_err()
        );
        assert!(validate_submission_probe(&json!({"result":"0xdead"})).is_err());
    }
}
