# Base Uniswap V3 sniper — audit và hướng dẫn vận hành

## Trạng thái

Path Base V3 đã được triển khai theo thứ tự ưu tiên: **tốc độ → an toàn tiền → phí**.
Executor trong repo đã được deploy bằng ví operator hiện tại. Trạng thái hiện tại là:

- Hoàn tất code Rust, contract, test token/pool giả lập, benchmark local và swap qua V3 core thật
  trên Base mainnet fork.
- Executor Base: `0x3218081b3010a1F89DEdF81BCe002A539cA5a148`; owner, Factory và native
  USDC đã được đọc lại on-chain. Balance ví thay đổi theo thời điểm nên runtime luôn đọc lại khi chạy.
- Không được coi benchmark CPU là cam kết thời gian inclusion trên Base.

Lệnh mới không làm thay đổi path Robinhood V4 hoặc SeaDrop:

```bash
open-sniper snipe 0xTOKEN \
  --buy-amount 100 \
  --max-fee-eth 0.0001 \
  --target-rank 5 \
  --watch-seconds 180
```

`--max-fee-eth` là trần **tổng phí transaction bằng ETH**, không phải chỉ priority fee.
`--target-rank N` cấu hình ngưỡng cạnh tranh: nếu hard cap chỉ đạt rank lớn hơn N thì reject.
`--watch-seconds` tự ngắt atomic WSS nếu hết cửa sổ launch mà chưa có candidate.
Không truyền `--watch-seconds` nghĩa là chờ vô hạn đến khi snipe, lỗi hoặc người vận hành dừng.
Mặc định `--buy-amount` là một swap exact-input dùng đủ số USDC; không reject chỉ vì chính lệnh
mua làm price impact lớn. `--strict-price-protection` bật lại depth/premium/impact cap cấu hình.
`--sell-probe` bật probe mua-bán trước main buy; mặc định tắt để nhanh và mua đủ amount.

## Kiến trúc sau audit

```text
pendingLogs (filtered, tín hiệu Mint có latency thấp nhất)
  → detector riêng áp dụng Initialize/Mint theo canonical pool
  → phát candidate ngay cả khi liquidity() = 0 nhưng có initialized tick phía trước
  → sim exact-input đủ buy amount, kể cả cross empty gap vào one-sided range
  → minOut theo output mô phỏng; strict caps/sell-probe là opt-in
  → cố beat leader fee; fallback cap chỉ khi rank ước tính còn trong target rank
  → encode ABI gọn + ký EIP-1559 local
  → fan-out qua các HTTP connection đã warm
  → theo dõi receipt

newFlashblockTransactions(true) (full transaction + fee oracle + atomic fallback)
  → xác minh status và identity/cursor của toàn bộ logs
  → áp dụng Initialize/Mint/Burn/Swap trên detector clone rồi commit một lần
  → bỏ candidate nếu Mint bị Burn hết trong cùng transaction
  → cung cấp fee sample cho target-rank và vẫn có thể kích hoạt snipe nếu pendingLogs không tới
```

Hai stream dùng hai detector độc lập để cùng một event không bị apply hai lần. Atomic feed vẫn phải
ACK trước khi runtime nhận candidate từ `pendingLogs`; nếu atomic feed mất kết nối, runtime ngừng
quyết định. Candidate pending có thể xuất hiện trước Burn/Swap sau nó, nhưng executor kiểm tra lại
canonical pool, giá hiện tại, exact full-fill và `minAmountOut` on-chain. State xấu hơn làm transaction
revert thay vì chi USDC một phần; rủi ro còn lại là phí gas của transaction revert.

Các module chính:

| Tầng | File | Vai trò |
|---|---|---|
| Filtered/atomic feed | `src/v3_feed.rs` | `pendingLogs` và `newFlashblockTransactions(true)`, ACK, reconnect, fail-closed queue |
| Event detector | `src/v3/events.rs` | Decode event chuẩn V3 và giữ state theo từng canonical pool |
| State/simulator | `src/v3/state.rs`, `src/v3/simulator.rs` | Tick liquidity checked arithmetic, swap exact-input qua nhiều range |
| Risk | `src/v3_risk.rs` | Exact-input fill, optional strict depth/price, optional sell-probe và `minAmountOut` |
| Fee/runtime | `src/v3_runtime.rs` | Preload, nonce, fee snapshot, caps, sign và submit |
| Submit | `src/submit.rs` | Persistent workers, một lần serialize raw transaction, dual endpoint |
| Executor | `contracts/OpenSnipeV3Executor.sol` | Direct pool swap, callback context EIP-1153, guards và refund |

## 1. Tối ưu tốc độ

### Signal nhanh nhất là pending Mint; atomic stream là fallback và fee oracle

Runtime subscribe `pendingLogs` với:

- `address`: các địa chỉ pool CREATE2 của native USDC/target và fee tier được bật.
- `topics[0]`: `Initialize`, `Mint`, `Burn`, `Swap`.

Cách này không còn decode RLP toàn bộ flashblock và không đoán liquidity từ
`amount0Desired/amount1Desired`. `Mint.amount` trong event là liquidity thực đã được pool ghi
nhận. Base mô tả `pendingLogs` là stream log preconfirmed có filter giống `eth_getLogs`:
[Base pendingLogs](https://docs.base.org/base-chain/api-reference/flashblocks-api/pendingLogs).

`pendingLogs` phát từng log nên runtime dùng Mint hợp lệ làm tín hiệu sớm nhất. Một detector khác xử
lý `newFlashblockTransactions(true)` nguyên tử để loại reverted transaction/Mint→Burn, cập nhật fee
competition và làm fallback khi pending log bị miss. Queue atomic overflow hoặc feed mất kết nối làm
path dừng/resync, không drop im lặng:
[Base newFlashblockTransactions](https://docs.base.org/base-chain/api-reference/flashblocks-api/newFlashblockTransactions).

Không dùng `metadata.block_number` của raw flashblock để đặt deadline. Base ghi rõ metadata của
flashblock có thể thay đổi trước khi block được seal:
[Flashblocks API overview](https://docs.base.org/base-chain/api-reference/flashblocks-api/flashblocks-api-overview).

### Không có RPC sau signal

Trước khi chờ launch, runtime đã:

- xác minh chain, executor owner/factory/native USDC và target bytecode;
- hỏi Factory về tick spacing của từng fee tier, tính CREATE2 và preload `slot0/liquidity`;
- kiểm tra pending nonce giữa read RPC và submit RPC;
- tạo worker submit lâu dài, warm HTTP/TLS;
- kiểm tra USDC balance, rồi gửi approval **đúng buy amount** và chờ receipt trước khi watch;
- cập nhật ETH/USDC balance, allowance, head, nonce, fee/L1/operator mỗi giây ở background.

Sau `Mint` signal, critical path chỉ còn detect → sim exact-input → sign → đẩy vào worker. Base cho biết
Flashblocks phát khoảng mỗi 200 ms và khuyến nghị persistent connection/low-latency region:
[Flashblocks FAQ](https://docs.base.org/base-chain/flashblocks/faq).

### ABI executor gọn

```solidity
function snipe(
    address pool,
    address expectedTokenOut,
    uint256 amountIn,
    uint256 minAmountOut,
    uint160 sqrtPriceLimitX96,
    uint64 maxBlockNumber,
    uint32 probeConfig
) external;
```

Calldata cố định 228 byte. `amountIn` là native USDC raw units; token, direction và fee được xác
minh trực tiếp từ pool và `expectedTokenOut` khóa đúng target CLI. Transaction snipe có `value=0`.
`probeConfig` đóng gói `sellProbeBps` ở 16 bit cao và `minProbeReturnBps` ở 16 bit thấp.
Mặc định `probeConfig=0`, nên executor thực hiện đúng một swap và callback kéo đủ `amountIn` USDC.

## 2. An toàn tiền

Runtime fail-closed ở các điểm sau:

1. Chỉ theo dõi pool native USDC/target có địa chỉ CREATE2 đúng và `Factory.getPool` không mâu thuẫn.
2. Tick spacing đọc từ Factory, nên hỗ trợ cả fee tier custom đã được Factory enable; không suy ra
   tick spacing từ bảng bốn fee phổ biến.
3. `Initialize`, `Mint`, `Burn`, `Swap` dùng canonical ABI; `int24/uint128` phải encode chuẩn.
4. Cursor `(blockNumber, transactionIndex, logIndex)` trùng hoặc lùi bị bỏ qua; feed quá lag bị
   từ chối.
5. Mất atomic transaction feed thì dừng xử lý. Khi reconnect, state được preload lại; nếu liquidity đã active
   trong thời gian mất feed, runtime dừng vì đã lỡ launch.
6. State dùng checked add/sub, không saturating khi cập nhật liquidity.
7. Risk sim bắt buộc tiêu thụ đủ exact input, output khác 0, không cross quá số tick cấu hình và đặt
   `minAmountOut` từ output mô phỏng. Depth/premium/impact 10% chỉ áp dụng khi bật
   `--strict-price-protection`; mặc định không reject price impact do chính buy amount gây ra.
8. Live mode bắt buộc có cap tổng phí; USDC phải đủ buy amount và ETH phải đủ worst-case gas fee.
9. Read/primary/fallback RPC phải có cùng pending nonce; `latest == pending` ở startup. Bất kỳ
   nonce drift nào trong lúc chờ đều dừng path, vì vậy phải dùng ví hot riêng không có tx pending.
10. Snapshot chain/fee cũ quá 3 giây bị từ chối; không dùng fee/balance stale để submit.
11. Deadline mặc định là block signal + 1, tránh giao dịch cũ được thực thi muộn.

Executor bổ sung lớp bảo vệ on-chain:

- `onlyOwner`; pool phải có code, đúng native USDC/target pair và được Factory đăng ký.
- Direction/fee/token output được derive on-chain, không tin calldata từ bot.
- `slot0` xác minh price limit nằm đúng phía giá hiện tại và trong TickMath bounds.
- Callback chỉ nhận từ pool đang active và chỉ trả đúng input token đang chờ.
- Callback context dùng transient storage EIP-1153; Foundry build với Cancun. OP Stack bật
  EIP-1153 từ Ecotone: [OP Stack Ecotone specification](https://specs.optimism.io/protocol/ecotone/overview.html).
- Exact-input partial fill, output 0, min-out 0, deadline quá hạn đều revert.
- Main buy đo balance delta thật ở owner, nên transfer-tax không thể giả output.
- `--sell-probe` tùy chọn thực hiện mua một phần → bán lại → kiểm tra quote hồi về; tax/honeypot
  đơn giản làm cả transaction revert. Mặc định tắt để main path chỉ có một swap exact-input đủ amount.
- Probe quote hồi về được hoàn bằng USDC; pool không nhận approval. Executor chỉ `transferFrom`
  owner trong callback, và exact approval bị tiêu thụ hết khi snipe thành công.

Sell-probe chỉ là heuristic. Token có logic theo thời gian, allowlist hoặc nhận diện địa chỉ vẫn có
thể qua probe rồi khóa bán sau đó. Preconfirmation cũng có thể bị thay đổi/reorg; nếu transaction
đã vào block nhưng revert thì vẫn mất gas.

## 3. Fee: adaptive mặc định, fixed khi cần

Base transaction fee gồm L2 execution, L1 data và có thể có operator fee. Công thức và thành phần
được Base mô tả tại [Base network fees](https://docs.base.org/base-chain/network-information/network-fees).

### Adaptive (mặc định)

Mỗi giây runtime lấy:

- next base fee từ `eth_feeHistory` 20 block;
- max reward ở percentile 95 trong cửa sổ;
- `eth_maxPriorityFeePerGas`;
- priority floor.

Bid nền = `max(p95, oracle, floor) × 1.10`; bid snipe sau đó áp dụng leader/top-5 rule bên dưới.
`maxFeePerGas` mặc định = `2 × nextBaseFee + priorityFee`, cùng công thức troubleshooting của Base:
[Base transaction troubleshooting](https://docs.base.org/base-chain/network-information/troubleshooting-transactions).

Worst-case cap:

```text
gasLimit × maxFeePerGas
  + GasPriceOracle.getL1FeeUpperBound(512)
  + GasPriceOracle.getOperatorFee(gasLimit)
```

Operator fee API thuộc OP Stack Isthmus:
[Isthmus execution-engine specification](https://specs.optimism.io/protocol/isthmus/exec-engine.html).

Ngoài snapshot thị trường, runtime giữ 512 priority-fee hiệu dụng gần nhất từ atomic feed:

1. Thử bid cao hơn leader quan sát 10%.
2. Nếu bid đó vượt hard cap, dùng mức cao nhất còn được phép bởi cả
   `V3_PRIORITY_FEE_CAP_WEI`, `V3_MAX_FEE_PER_GAS_WEI` và `V3_MAX_TX_FEE_WEI`.
3. Đếm mọi sample có fee `>= bid`; rank = số đó + 1. Rank không vượt
   `--target-rank`/`V3_TARGET_RANK` thì giữ lệnh, rank lớn hơn mục tiêu thì reject.

### Replacement bidding sau submit

Adaptive mode tiếp tục theo dõi sau lần gửi đầu, thay vì chuyển thẳng sang poll receipt:

1. Mọi hash variant dùng **cùng nonce và cùng calldata**; chỉ hai trường EIP-1559 fee thay đổi.
2. Nếu atomic fee window có leader mới bằng/cao hơn effective priority hiện tại, bot tính lại bid để
   beat leader. Nếu chưa có preconfirmation sau 200 ms (một Flashblock), bot vẫn chủ động escalate.
3. Mỗi replacement tăng cả priority fee lẫn max fee tối thiểu 12,5%. Base yêu cầu ít nhất 10% cho
   replacement; khoảng 2,5% thêm tránh lỗi rounding/chính sách provider.
4. Trước mỗi lần ký lại, bot kiểm tra nonce, deadline block, ETH balance, priority cap, max-fee-per-gas
   cap và worst-case **total transaction fee**. Không variant nào được vượt `--max-fee-eth`.
5. Nếu cap không beat leader nhưng vẫn đạt `--target-rank`, bot dùng mức cap. Nếu cap không đủ mức
   replacement hoặc không giữ được target rank, bot giữ variant đã gửi và log `REPLACEMENT HOLD`.
6. Khi thấy bất kỳ variant nào trong atomic stream hoặc receipt, bot dừng bump ngay. Executor deadline
   ngăn USDC swap muộn nếu transaction không kịp cửa sổ.

`eth_sendRawTransaction` trả hash khi node chấp nhận transaction vào mempool; tài liệu Base cũng ghi
replacement dưới 10% bị `replacement transaction underpriced`:
[Base eth_sendRawTransaction](https://docs.base.org/base-chain/api-reference/ethereum-json-rpc-api/eth_sendRawTransaction).
Arrival time vẫn quan trọng: transaction đã commit vào Flashblock không bị builder reorder dù variant
fee cao hơn tới sau. Vì vậy replacement tăng cơ hội cho lần selection tiếp theo, không thể đảo ngược
một bot đã preconfirm trước:
[Base Flashblocks FAQ](https://docs.base.org/base-chain/flashblocks/faq).

Đây là xếp hạng ước tính bảo thủ trên transaction gần nhất, không phải lời hứa front-run. Base
ghi rõ arrival time quan trọng ngang fee trong cửa sổ 200 ms và builder không reorder transaction
đã commit: [Base Flashblocks FAQ](https://docs.base.org/base-chain/flashblocks/faq).

Live adaptive bắt buộc phải có trần tổng phí. Có thể truyền trực tiếp bằng
`--max-fee-eth`; priority cap là lớp giới hạn bổ sung tùy chọn:

```env
V3_FEE_MODE=adaptive
V3_PRIORITY_FEE_FLOOR_WEI=1000000
V3_PRIORITY_FEE_CAP_WEI=100000000
V3_MAX_TX_FEE_WEI=100000000000000
V3_TARGET_RANK=5
```

Các con số trên chỉ là ví dụ cấu hình, không phải đề xuất giá thị trường.

### Fixed override

```env
V3_FEE_MODE=fixed
V3_PRIORITY_FEE_PER_GAS_WEI=1000000
V3_MAX_TX_FEE_WEI=100000000000000
```

`V3_MAX_FEE_PER_GAS_WEI` là override tùy chọn, nhưng phải không thấp hơn
`2 × nextBaseFee + priorityFee`; cap tổng transaction vẫn được áp dụng.

## 4. Cấu hình

```env
PRIVATE_KEY=0x...
V3_EXECUTOR=0x3218081b3010a1F89DEdF81BCe002A539cA5a148

V3_FEED=wss://YOUR_PROVIDER_WITH_PENDING_LOGS
V3_SHADOW_FEED=wss://YOUR_PROVIDER_WITH_FLASHBLOCK_TRANSACTIONS
V3_RPC_URL=https://YOUR_FAST_BASE_RPC
V3_SUBMIT_RPC=https://mainnet-preconf.base.org
# V3_FALLBACK_RPC=https://YOUR_SECOND_SUBMIT_RPC

V3_USDC=0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913
V3_BUY_AMOUNT_USDC=100
V3_ALLOWED_FEES=100,500,3000,10000
# false mặc định: exact full amount, không reject self-impact
V3_STRICT_PRICE_PROTECTION=false
# chỉ dùng khi strict protection=true
V3_MAX_PRICE_PREMIUM_BPS=1000
V3_MAX_PRICE_IMPACT_BPS=1000
V3_SIMULATION_TOLERANCE_BPS=200
V3_MAX_TICKS_CROSSED=8
V3_ENABLE_SELL_PROBE=false
V3_SELL_PROBE_BPS=50
V3_MIN_SELL_PROBE_RETURN_BPS=9000

V3_MAX_GAS_LIMIT=500000
V3_MAX_BLOCK_DELAY=1
V3_MAX_FEED_LAG_BLOCKS=1
V3_LAUNCH_WINDOW_BLOCKS=2
V3_FEE_MODE=adaptive
V3_PRIORITY_FEE_FLOOR_WEI=1000000
V3_PRIORITY_FEE_CAP_WEI=100000000
V3_MAX_TX_FEE_WEI=100000000000000
V3_TARGET_RANK=5
# V3_WATCH_SECONDS=180
```

### Chia dRPC và Alchemy để tiết kiệm

dRPC đã thử không ACK Base atomic subscriptions, nên không được đặt làm `V3_SHADOW_FEED`.
Trong cửa sổ launch, cấu hình đúng là Alchemy WSS làm signal và Alchemy HTTP làm submit chính;
dRPC chỉ làm fallback. Phần tốn quota lớn là `newFlashblockTransactions(true)`, vì vậy chuyển vài
HTTP read sang dRPC không tiết kiệm đáng kể nhưng có thể làm snapshot chậm/stale.

Để vừa nhanh vừa tiết kiệm: hoàn tất deploy/approval trước, chỉ chạy lệnh snipe khoảng 30–180 giây
trước thời điểm dự kiến add liquidity, và luôn đặt `--watch-seconds`. Nếu không biết thời điểm
launch thì không thể đồng thời tắt atomic feed và vẫn bảo đảm bắt transaction đầu tiên.

Canonical defaults trong code:

| Contract | Address |
|---|---|
| Uniswap V3 Factory | `0x33128a8fC17869897dcE68Ed026d694621f6FDfD` |
| NonfungiblePositionManager | `0x03a520b32C04BF3bEEf7BEb72E919cf822Ed34f1` |
| Native USDC (Circle) | `0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913` |
| Pool init code hash | `0xe34f199b19b2b4f47f68442619d555527d244f78a3297ea89325f843f87b8b54` |

V3 core event ABI dùng làm nguồn state:
[IUniswapV3PoolEvents](https://github.com/Uniswap/v3-core/blob/main/contracts/interfaces/pool/IUniswapV3PoolEvents.sol).
Factory có thể enable fee/tick spacing mới:
[IUniswapV3Factory](https://github.com/Uniswap/uniswap-v3-core/blob/main/contracts/interfaces/IUniswapV3Factory.sol).

## 5. Deploy và chạy

Owner của executor phải là đúng ví từ `PRIVATE_KEY`:

```bash
cd contracts
forge script script/DeployV3Executor.s.sol:DeployV3Executor \
  --rpc-url https://mainnet.base.org \
  --broadcast \
  --private-key "$DEPLOYER_KEY"
```

Chạy dry-run trước:

```bash
cargo build --release
./target/release/open-sniper snipe 0xTOKEN --chain base --protocol v3 --dry-run
./target/release/open-sniper snipe 0xTOKEN --chain base --protocol v3 --buy-amount 100
```

Hai opt-in safety mode:

```bash
# Bật lại price/depth caps 10% cấu hình trong env
./target/release/open-sniper snipe 0xTOKEN --buy-amount 100 --strict-price-protection

# Bật atomic sellability probe; main buy sẽ nhỏ hơn gross amount và tốn thêm hai swap
./target/release/open-sniper snipe 0xTOKEN --buy-amount 100 --sell-probe
```

Target phải đã có bytecode lúc startup. Token được deploy và add liquidity trong cùng một
transaction hiện chưa được hỗ trợ.

## 6. Test và benchmark token giả lập

### Accuracy

```bash
cargo test --all-targets
cd contracts && forge test -vv
```

Bộ Rust có 256 vector deterministic × 2 hướng swap. Simulator production được so exact với một
công thức BigUint tham chiếu độc lập cho `sqrtPriceX96`, output và fee. Event tests kiểm tra exact
Mint liquidity, Burn, Swap, malformed ABI, custom fee/tick spacing, atomic reverted status và
one-sided Mint có `liquidity()==0` phải cross empty gap trước khi swap.

Foundry dùng `MockToken`, `MockFactory`, `MockV3Pool` để kiểm tra happy path, exact approval,
sell-probe, transfer tax, sell-block/honeypot, partial fill, callback giả, factory mismatch,
target binding, deadline, owner, min-out và price-limit. Rust có thêm test fee: beat leader, cap
vẫn top 5, cap chỉ đạt rank 6 phải reject, target rank cấu hình động, và cap tổng ETH siết priority
bid. Sáu replacement tests kiểm tra leader mới, timeout 200 ms, bump cả hai EIP-1559 caps, same
nonce/call, cap vẫn giữ target rank và cap không đủ thì hold. Full suite gần nhất: 107 Rust test và
33 Foundry test pass, 0 fail.

### Speed

```bash
cargo run --release --bin open-sniper-v3-bench -- 20000
```

Kết quả chạy lại ngày 2026-08-28 trên Intel i7-14700KF/WSL, Rust 1.97.1:

| Stage | p50 | p95 | p99 |
|---|---:|---:|---:|
| pendingLogs JSON decode | 1.04 µs | 1.08 µs | 1.18 µs |
| atomic tx JSON decode | 1.50 µs | 1.56 µs | 1.95 µs |
| atomic event detect | 0.568 µs | 0.591 µs | 0.666 µs |
| risk simulation + guards | 12.24 µs | 12.95 µs | 29.57 µs |
| EIP-1559 encode + sign | 25.88 µs | 30.69 µs | 40.80 µs |
| full atomic signal → signed | 41.82 µs | 49.06 µs | 62.15 µs |
| one-sided pending Mint → signed, 1.500 USDC | 42.55 µs | 49.14 µs | 67.20 µs |

Active-range và one-sided 1.500-USDC mỗi loại 20.000/20.000 vòng đều khớp golden result; one-sided
case xác minh `simulation.amount_in == 1_500_000_000` và không dùng probe. Benchmark chỉ đo CPU
local, loại trừ WebSocket RTT, HTTP submit RTT, sequencer ordering và inclusion.

Gas Foundry gần nhất của executor giả lập:

- Buy không probe: 93.218 gas.
- Buy có sell-probe: 127.004 gas.

Mock pool không phải Uniswap V3 core thật, nên số gas này chỉ dùng để so regression nội bộ.

### Base fork thật

```bash
BASE_RPC_URL=https://mainnet.base.org \
  forge test --match-contract OpenSnipeV3ExecutorForkTest -vvv
```

Ba fork test đều pass trên Base state thật:

- exact approval 10 USDC mua WETH qua canonical `USDC/WETH 0.05%` pool;
- tạo `ForkLaunchToken`, Factory thật tạo native USDC/token fee 0,3%, add active liquidity rồi snipe;
- tạo one-sided native USDC/token pool có `liquidity()==0`, exact-approve 1.500 USDC, cross empty
  tick gap và contract tiêu thụ đúng `1_500_000_000` raw USDC trong một swap. Allowance về 0 và
  executor không giữ lại USDC/token. Scenario này pass với 6.611.262 gas gồm toàn bộ deploy,
  create pool, mint liquidity và snipe trong test; không phải gas riêng của transaction production.

Full Foundry: 33/33 pass, gồm 3 Base fork test; fork state không broadcast mainnet.

### Regression từ launch bị miss ngày 2026-08-28

Target `0x07cf…fD80`, pool native USDC fee 0,3% `0xaF7E…e34f`, block `50.570.490` dùng
one-sided Mint: current tick `-283260`, position `[-283200, 887220]`, amount USDC bằng 0 và active
liquidity ngay sau Mint vẫn bằng 0. Bot đầu tiên vẫn mua được bằng cách đi qua empty gap 60 tick rồi
kích hoạt range. Detector cũ chỉ nhận candidate khi active liquidity khác 0 nên bỏ lỡ launch.

Regression mới replay đúng Mint transaction
`0x9ad353d6e79414b335ef57999ebb44793e715a5ec94efdc1af401f11df3f6f0d`: pending Mint phải phát
candidate, simulator phải cross tick, và fast path phải consume đủ 1.500 USDC. Bật
`--strict-price-protection` vẫn reject ca này theo policy 10% cũ; mặc định mới không bật policy đó.

### Probe provider ngày 2026-08-28

- Public `wss://mainnet-preconf.base.org`: WebSocket upgrade thực tế từ máy test trả HTTP 405 trong
  60 giây; 12 lần retry, không có ACK, dù tài liệu Base hiện liệt kê WSS này. HTTP
  `eth_getLogs pending` 30,218 giây: 32/32 thành công, 0 JSON-RPC rate-limit, nhưng chỉ khoảng
  1,06 request/s. Vì hành vi thực tế không đạt gate, production dùng provider WSS đã probe.
- Endpoint dRPC do operator cung cấp: HTTP pending hoạt động; 20 mẫu từ máy test có 19 HTTP 200,
  p50 455,57 ms, p95 2.683,67 ms, một timeout 5 giây. Cả `pendingLogs` và
  `newFlashblockTransactions(true)` trả `Unsupported subscription`.
- Endpoint Alchemy do operator cung cấp: cả hai subscription ACK hợp lệ. Trong 30 giây,
  `newFlashblockTransactions(true)` ACK 1.303 ms rồi giải mã 2.678 transaction/13.518 log;
  `pendingLogs` ACK 1.298 ms và nhận 6 swap log của pool USDC/WETH; cả hai có 0 disconnect/rate-limit.
  HTTP `pending` là Flashblocks-aware (`pending = latest + 1`); 20/20 mẫu thành công với p50
  163,37 ms, p95 215,25 ms. Probe submit bằng raw transaction cố ý sai xác nhận method hoạt động;
  10/10 phản hồi chuẩn, p50 226,04 ms, p95 249,83 ms. Các số này đo từ máy test hiện tại, không
  thay cho benchmark ở region production.
- Probe `newFlashblocks` riêng trong 15 giây ACK 1.280 ms, nhận 77 cập nhật qua 8 L2 block
  (block 50.567.280→50.567.287), 0 RPC error. Alchemy trả accumulated standard-block schema;
  tốc độ trung bình quan sát khoảng một update/195 ms. Probe atomic chạy lại 15 giây ACK 1.200 ms,
  giải mã 2.127 transaction/6.313 log và 0 disconnect/rate-limit.
- `newPendingTransactions` trên chính Alchemy Base WSS có ACK nhưng nhận 0 event trong 10 giây,
  nên không được dùng làm nguồn cạnh tranh bắt buộc. Tài liệu Alchemy cũng chỉ liệt kê enhanced
  `alchemy_pendingTransactions` cho Ethereum Mainnet/Sepolia và Polygon. Runtime vì vậy dùng atomic
  fee stream, theo dõi receipt/preconfirmation và tự bump sau mỗi 200 ms chưa được preconfirm.

### Deployment Base mainnet

- Contract: `0x3218081b3010a1F89DEdF81BCe002A539cA5a148`
- Transaction: `0xf36c9eddf0553567380c8d81b06d7d1f00e1d0839f3d59c4b3fb949521119537`
- Block: `50.567.087`, receipt status `0x1`, runtime code 6.444 byte.
- Owner: `0x4ccAF5E836A192a95B8c1f7EFE4D9d89C656F0A4`
- Factory: `0x33128a8fC17869897dcE68Ed026d694621f6FDfD`
- Quote: native Base USDC `0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913`
- Tổng phí receipt: khoảng `0,000007608930802877 ETH` gồm L2 execution và L1 fee.
- Getter on-chain của owner/factory/quote đã được đọc lại. Runtime on-chain và artifact local cùng
  6.444 byte; hash phần executable khớp hoàn toàn sau khi chỉ chuẩn hóa các slot immutable và
  Solidity metadata. Nâng cấp detector/simulator/replacement trong Rust không thay đổi Solidity nên
  không cần deploy lại.

Do đó phải dùng WSS provider/key có bật Flashblocks subscriptions. Endpoint HTTP pending vẫn dùng
được cho read/fallback, nhưng không thay thế atomic feed tốc độ cao. Base ghi public endpoint
HTTP bị rate-limit, còn ứng dụng WebSocket phải dùng provider:
[newFlashblockTransactions](https://docs.base.org/base-chain/api-reference/flashblocks-api/newFlashblockTransactions),
[Connecting to Base](https://docs.base.org/base-chain/quickstart/connecting-to-base).

Các lựa chọn đã có tài liệu chính thức xác nhận đúng extension cần dùng:

1. [QuickNode Base Flashblocks](https://www.quicknode.com/docs/base/flashblocks/overview): endpoint
   Base hiện hữu hỗ trợ `newFlashblockTransactions`, `pendingLogs` và `newFlashblocks` mà không cần
   add-on riêng.
2. [Alchemy Base Flashblocks](https://www.alchemy.com/docs/reference/base-flashblocks-api-quickstart):
   có đúng cú pháp full transaction `newFlashblockTransactions(true)` và `pendingLogs`. Lưu ý stream
   full transaction được tính 40 CU cho mỗi event theo bảng giá hiện hành.
3. [Chainstack Base Flashblocks](https://docs.chainstack.com/reference/base-subscribe-newflashblocktransactions):
   tài liệu có ví dụ chính xác `params: ["newFlashblockTransactions", true]`; phải chọn endpoint
   Flashblocks-enabled.

Không thể chọn provider nhanh nhất chỉ từ nhãn nhà cung cấp. Tạo trial của ít nhất hai provider,
đặt probe trên đúng máy/region production rồi so p50/p95/p99 của thời điểm nhận event và
`eth_sendRawTransaction`. Runtime chỉ chuyển sang `WAITING` sau khi nhận subscription ID hợp lệ và
fail-fast sau 10 giây nếu atomic feed không ACK, kèm lỗi provider gần nhất.

### Triển khai production độ trễ thấp

Độ trễ mạng quan trọng hơn CPU local trong ca sniper này. Base xây Flashblock khoảng mỗi 200 ms và
chỉ xếp fee tại thời điểm builder chọn transaction. Transaction fee cao tới sau một transaction đã
commit không thể đảo thứ tự, nên arrival time quan trọng ngang priority fee:
[Base Flashblocks FAQ](https://docs.base.org/base-chain/flashblocks/faq),
[Base transaction lifecycle](https://blog.base.dev/flashblocks-deep-dive).

Hot path hiện tại không chờ RPC đọc sau khi thấy Mint:

```text
pendingLogs/atomic event
  -> decode và cập nhật pool state
  -> exact-input simulation + minOut
  -> chọn fee từ snapshot trong RAM
  -> kiểm tra balance/allowance/nonce snapshot
  -> ký local
  -> đẩy raw transaction song song tới primary/fallback
```

Approval, pool preload, executor verification, balance, allowance, nonce và fee snapshot đều hoàn
thành trước khi mở watch. HTTP submit client bật `TCP_NODELAY`, giữ connection pool và keepalive mỗi
30 giây; telemetry dùng `try_send` nên không chờ ghi đĩa. Không thêm `eth_call`, `estimateGas` hay
HTTP round-trip vào đoạn signal→submit. Bỏ simulator/minOut/nonce guard chỉ tiết kiệm vài chục µs
nhưng làm tăng đáng kể xác suất revert hoặc dùng sai nonce, vì vậy không phải tối ưu hợp lý.

Số đo ngày 2026-08-28 từ máy test Hanoi/Viettel, dùng connection warm khi có thể:

| Đường đo | Kết quả quan sát |
|---|---:|
| Logic one-sided không sell-probe, signal→signed p50 | 42,55 µs |
| Logic one-sided có sell-probe, ước tính signal→signed p50 | khoảng 68 µs |
| Alchemy HTTP warm `eth_chainId` | khoảng 58–74 ms |
| Alchemy invalid raw-submit response p50 | 124,05 ms |
| dRPC invalid raw-submit response p50 | 355,47 ms |
| Public Base preconf HTTP warm | khoảng 237–243 ms |
| `mainnet-sequencer.base.org` invalid raw-submit response p50 | 239,24 ms |

Response time không phải thời điểm chính xác transaction tới sequencer: provider có thể forward
trước khi trả response. Dù vậy, nó vẫn là regression metric hữu ích và cho thấy mạng/provider lớn
hơn CPU local nhiều bậc. dRPC tiếp tục có thể làm read/fallback, nhưng phép đo này không đủ tốt để
coi nó là submit path nhanh nhất. Public Base endpoint có rate limit và Base không khuyến nghị dùng
cho production.

#### Region và máy chạy

Base không công bố region vật lý của sequencer. Từ Hanoi, Base public/direct endpoint có warm TTFB
xấp xỉ 240 ms; đây là bằng chứng đường hiện tại xa origin, không phải bằng chứng chính thức về vị trí
sequencer. Quy trình triển khai nên là:

1. Bắt đầu với native Linux trên AWS `us-east-1`, dòng compute-optimized x86 như `c7i.large` hoặc
   `c7i.xlarge`; không dùng WSL hay VPS noisy/shared cho process active.
2. Dựng thêm probe thụ động giống hệt ở `us-east-2`; nếu có ngân sách, thêm EU Central và AP
   Southeast. Đồng bộ clock bằng chrony.
3. Trong 12–24 giờ, so cùng transaction hash ở các máy: thời điểm nhận `pendingLogs`, atomic event,
   raw-submit p50/p95/p99, disconnect và rate-limit. Chọn region theo end-to-end signal→request-start,
   không chọn theo ping hoặc tên provider.
4. Chỉ một máy được active với private key. Máy còn lại chỉ probe/passive failover; hai process active
   cùng ví có thể ký variant fee khác nhau và tranh nonce.

`us-east-1` là điểm thử đầu tiên, không phải cam kết nhanh nhất. Alchemy dùng geo-DNS tới edge gần
client và định tuyến tiếp tới node khỏe; gói Dedicated Cluster còn có thể pin region:
[Alchemy routing](https://www.alchemy.com/blog/cortex-router-fastest-healthy-node). Với WebSocket,
giữ stream chỉ cho subscription; submit/read dùng HTTPS connection warm theo
[Alchemy best practices](https://www.alchemy.com/docs/best-practices-when-using-alchemy).

#### Cấu hình provider sau khi chuyển region

```env
# Alchemy Flashblocks WSS đã probe, có cả pendingLogs và atomic full transactions.
V3_FEED=wss://base-mainnet.g.alchemy.com/v2/NEW_KEY
V3_SHADOW_FEED=wss://base-mainnet.g.alchemy.com/v2/NEW_KEY

# Read và primary submit dùng HTTPS warm; fallback phải trả đúng chain/nonce pending.
V3_RPC_URL=https://base-mainnet.g.alchemy.com/v2/NEW_KEY
V3_SUBMIT_RPC=https://base-mainnet.g.alchemy.com/v2/NEW_KEY
V3_FALLBACK_RPC=https://SECOND_PROVIDER_ENDPOINT
V3_KEEPALIVE_MS=30000
```

Không tắt atomic full stream chỉ để tiết kiệm CU nếu vẫn cần adaptive fee/replacement: pendingLogs là
launch signal nhỏ và nhanh, còn atomic stream là fee oracle, preconfirmation monitor và correctness
fallback. `sell-probe` vẫn mặc định tắt cho cấu hình latency thấp nhất.

Endpoint `https://mainnet-sequencer.base.org` trong cấu hình node chính thức nhận method
`eth_sendRawTransaction` khi probe bằng raw transaction cố ý sai, nhưng chặn RPC thông thường như
`eth_chainId`. Nó không được Base tài liệu hóa như app production endpoint. Runtime hiện yêu cầu mọi
fallback xác minh chain ID và pending nonce, vì vậy **không** điền endpoint này vào
`V3_FALLBACK_RPC`. Muốn thử đường này phải triển khai riêng một `raw-submit-only` fanout, giữ Alchemy
làm state source và soak test trước khi cho phép gửi tiền thật.

Phương án đầu tư cao nhất là chạy Base Reth Flashblocks-aware node và bot cùng host/AZ, rồi để bot
đọc local RPC/WSS. Cách này bỏ provider hop ở phía ứng dụng và giảm CU, nhưng yêu cầu vận hành node,
NVMe lớn và tối thiểu 32 GB RAM (64 GB được khuyến nghị). Raw Flashblocks stream chỉ dành cho node
infrastructure; ứng dụng phải đọc qua node local:
[Run a Base node](https://docs.base.org/base-chain/node-operators/run-a-base-node),
[base/node](https://github.com/base/node).

## 7. Production gate còn lại

Trước khi dùng tiền thật:

1. Executor đã deploy và getter/bytecode on-chain đã xác minh. Public source verification còn chờ
   Basescan API key; lần submit Sourcify trả response không giải mã được và không làm thay đổi deploy.
2. Cả fork native USDC→WETH và fresh token→create pool→add liquidity→snipe đã pass.
3. Runtime đọc lại native Base USDC/ETH balance mỗi lần chạy, exact-approve buy amount và chờ receipt
   trước khi mở paid atomic feed; không dựa vào balance ghi trong tài liệu.
4. Provider production bắt buộc ACK cả `newFlashblockTransactions(true)` và `pendingLogs`.
   `pendingLogs` là signal Mint latency thấp nhất; atomic stream là fee oracle/fallback và điều kiện
   fail-closed. Probe cả hai ít nhất 5 phút từ đúng region chạy bot.
5. Chạy A/B probe region ít nhất 12 giờ, chọn theo signal→request-start và submit p95/p99; không chạy
   hai process active cùng ví.
6. Đo RTT feed và từng submit endpoint từ đúng máy/region production, xác nhận HTTP connection được
   keepalive trong toàn bộ cửa sổ watch.
7. Dry-run một launch, sau đó canary với buy amount rất nhỏ.
8. Chỉ tăng fee cap/buy amount sau khi đối chiếu receipt, token balance và telemetry
   `logs/open-sniper-v3.jsonl`.
