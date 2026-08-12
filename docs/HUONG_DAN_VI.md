# Hướng dẫn vận hành Robinhood Chain V4 Sniper

Tài liệu này mô tả đúng phạm vi code hiện tại. Đây không phải cam kết lợi nhuận và không bảo đảm
token sẽ an toàn trong tương lai. Hãy dùng ví riêng, số vốn nhỏ và triển khai executor thử nghiệm
trước khi dùng mainnet.

## 1. Phạm vi V1

V1 nhận hai mẫu launch chuẩn:

```text
A. PositionManager.multicall(initializePool, modifyLiquidities)

B. PoolManager.initialize hoặc PositionManager.initializePool
   → một giao dịch sau gọi PositionManager.modifyLiquidities
```

Ở mẫu B, detector giữ state khởi tạo trong memory rồi ghép giao dịch add-liquidity bằng đúng
`keccak256(abi.encode(PoolKey))`. Không scan pool và không gọi RPC trong lúc ghép.

Điều kiện bắt buộc:

- Robinhood Chain mainnet, chain ID `4663`;
- một token, một ví, một giao dịch mua exact-input;
- cặp trực tiếp native ETH/WETH với token mục tiêu;
- PoolKey và position phải giải mã đầy đủ từ cùng multicall hoặc từ chuỗi initialize → add-liquidity
  đã được feed quan sát liên tục từ lúc tool chạy;
- zero hook, hoặc nonzero hook đã khóa `extcodehash`, dùng fee tĩnh, không có quyền
  `beforeSwapReturnsDelta`/`afterSwapReturnsDelta`; BUY/SELL `hookData` mặc định rỗng hoặc được
  preload nếu hook yêu cầu;
- bytecode token đã có trước lúc chờ launch, codehash nằm trong allowlist;
- token không có opcode `DELEGATECALL`/minimal proxy;
- thanh khoản đang active tại tick khởi tạo và swap không vượt giới hạn giá/tick.

V1 chưa bootstrap pool đã initialize trước lúc tool chạy, chưa hỗ trợ Universal Router launch,
multi-hop, hook dynamic-fee/returns-delta,
creator swap nằm trong launch transaction, proxy mutable hay launchpad calldata tùy biến. Các
trường hợp đó bị từ chối thay vì đoán.

## 2. Cài đặt

Yêu cầu Rust 1.85+ và Foundry:

```bash
cp .env.example .env
$EDITOR .env

make check
make test
make build
```

Bốn địa chỉ V4/WETH mặc định trong binary đã được đối chiếu với trang deployment chính thức và
runtime bytecode ngày 2026-08-12. Lệnh `setup` vẫn kiểm tra lại bytecode trước khi chạy.

### Cấu hình tối thiểu

Token vẫn chỉ truyền ở command line. `.env` tối thiểu gồm:

```env
PRIVATE_KEY=
BUY_AMOUNT_ETH=0.10
EXECUTOR_ADDRESS=
KNOWN_TOKEN_CODEHASHES=
```

- `PRIVATE_KEY`: khóa ví owner, chỉ ở memory và ký local; không log, không gửi RPC.
- `BUY_AMOUNT_ETH`: số ETH tối đa cho một lần snipe.
- `EXECUTOR_ADDRESS`: hợp đồng guard do ví owner triển khai một lần. Không thể tự đoán an toàn và
  tool không tự ý deploy/mainnet-spend ở startup.
- `KNOWN_TOKEN_CODEHASHES`: quyết định tin cậy bytecode token trong strict mode. Tool có thể tự đọc
  và tính codehash ở startup, nhưng **không thể tự biến bytecode lạ thành an toàn**; tự thêm nó vào
  allowlist sẽ làm mất ý nghĩa của guard.

Endpoint Robinhood, địa chỉ V4/WETH, gas ceiling, hard-price, price-impact, deadline, liquidity và
sell probe đã có strict default. Việc đọc nonce, balance, code, decimals, gas và executor diễn ra
song song lúc preload; không thêm RPC sau khi detect launch. Override đầy đủ nằm trong
`.env.advanced.example`.

Makefile chỉ bao lệnh phát triển, không chạy sniper và không broadcast:

```bash
make build      # Rust release + Solidity build
make check      # rustfmt/clippy + forge fmt check
make test       # Rust tests + Solidity tests
make fmt        # format source
```

Tính codehash token:

```bash
cast code 0xTOKEN --rpc-url "$RPC_URL" | cast keccak
```

Chỉ allowlist khi đã kiểm tra source/bytecode và quyền quản trị. Codehash giống nhau không chứng
minh phân phối token hay người tạo là an toàn.

## 3. Triển khai executor

```bash
bash contracts/deploy-mainnet.sh
```

Muốn chỉ preflight, tuyệt đối không mở prompt và không broadcast:

```bash
CHECK_ONLY=1 bash contracts/deploy-mainnet.sh
```

Không cần thêm `V4_POOL_MANAGER` hoặc `WRAPPED_NATIVE_TOKEN` vào `.env`: script dùng đúng default
Robinhood mainnet bên dưới, kiểm tra chain ID, runtime bytecode và codehash trước khi cho deploy:

```env
V4_POOL_MANAGER=0x8366a39cc670b4001a1121b8f6a443a643e40951
WRAPPED_NATIVE_TOKEN=0x0Bd7D308f8E1639FAb988df18A8011f41EAcAD73
```

Nếu chủ động override hai biến này trong shell, script vẫn chỉ chấp nhận runtime codehash production
đã pin; truyền nhầm testnet/contract khác sẽ fail trước broadcast. Script tự chạy `forge fmt`, test,
build-size rồi dùng `--interactive`, tránh đặt private key trên command line/history. Ghi địa chỉ vừa
triển khai vào `EXECUTOR_ADDRESS`, sau đó chạy:

```bash
./target/release/open-sniper setup
```

Chỉ khi toàn bộ mục `[OK]`, đặc biệt owner, chain ID, PoolManager/WETH và executor, mới chạy sniper.
Solidity dùng optimizer 10.000 runs và via-IR; so trên 11 test case, via-IR giảm runtime bytecode từ
9.092 xuống 7.807 byte, gas `snipe` trung bình từ 132.585 xuống 130.678. Đây là tối ưu compiler đo
được, không phải cam kết audit bảo mật độc lập.

Executor kiểm tra owner, PoolKey/PoolId, hook codehash, hướng swap, số tiền, L2 deadline,
`sqrtPriceLimitX96`, `minAmountOut`, số token thực nhận và optional sell probe. Bất kỳ guard nào sai
sẽ revert toàn bộ.

## 4. Các lệnh

### Kiểm tra cấu hình

```bash
./target/release/open-sniper setup
```

Lệnh này kiểm tra private key, wallet, chain ID, RPC, WebSocket feed, sequencer RPC, balance,
executor owner/PoolManager, bytecode các địa chỉ V4 và khả năng mở telemetry JSONL permission
`0600`. Nó không gửi giao dịch.

### Chờ launch và mua thật

```bash
./target/release/open-sniper 0xTOKEN
```

Lệnh có thể broadcast. Chỉ dùng sau khi `setup` báo `READY`, executor đã triển khai và codehash
token đã được kiểm tra.

### Dry-run

```bash
./target/release/open-sniper 0xTOKEN --dry-run
```

Dry-run vẫn kết nối feed, dùng nonce/state đã preload, giải mã launch thật, mô phỏng, dựng calldata
và ký local nhưng không broadcast. Vì đây là chế độ thử đúng pipeline production nên vẫn cần `.env`,
private key hợp lệ và executor đúng owner.

Token/pool đã launch trước khi chương trình bắt đầu sẽ không phát lại trên feed; lệnh sẽ tiếp tục
chờ một launch mới. Đó không phải là chế độ quét pool lịch sử.

### Replay feed

```bash
./target/release/open-sniper replay fixtures/feed/standard_position_manager_launch.json
```

Replay giải mã frame đã lưu và chạy detector nhưng không broadcast. File capture do người vận hành
lưu riêng, mỗi WebSocket frame trên một dòng JSON; telemetry mặc định không ghi raw frame để tránh
I/O và dung lượng lớn. Fixture synthetic có thể bỏ chữ ký; capture thật có `signatureV2` sẽ được
xác minh.

### Telemetry không chặn hot path

Mặc định không cần cấu hình thêm:

```env
TELEMETRY_FILE=logs/open-sniper.jsonl
TELEMETRY_CAPACITY=4096
TELEMETRY_FLUSH_MS=250
TELEMETRY_MAX_BYTES=67108864
```

Sau khi ký, code gọi `submit_async` trước mọi console/file output. Event sau đó được đưa vào bounded
queue bằng `try_send`; queue đầy hoặc writer lỗi thì bỏ event và tăng `dropped_events_total`, tuyệt
đối không chờ. Một OS thread riêng serialize JSONL, dùng buffer 64 KiB, flush mỗi 250 ms, permission
`0600` và rotate ở 64 MiB sang `open-sniper.jsonl.1`. Không log private key hoặc signed raw
transaction.

Các field dùng để audit/cải tiến gồm sequence, launch tx, PoolId, hook, reject reason, predicted
output, `feed_decode_us`, `detect_us`, `risk_us`, `encode_sign_us`, `signal_to_send_us`, latency
từng submission endpoint, receipt/gas/spent/received và tổng event bị drop.

```bash
tail -f logs/open-sniper.jsonl
jq 'select(.event == "opportunity" or .event == "submission")' logs/open-sniper.jsonl
```

Console live chỉ báo cáo sau khi endpoint đã phản hồi. `--verbose` bật tracing đồng bộ để chẩn đoán,
không dùng khi chạy production cần latency thấp.

### Benchmark

```bash
cargo run --release --bin open-sniper-bench -- 20000
```

`20000` là số vòng đo. Benchmark warm-up trước, dùng fixture và private key synthetic, không đọc
`.env`, không gọi mạng và không broadcast. Kết quả min/p50/p95/p99/mean bao gồm:

- JSON + base64 + Nitro/RLP feed decode;
- raw transaction RLP decode;
- launch detection;
- V4 exact-input math;
- encode + secp256k1 signing;
- non-blocking telemetry `try_send`;
- pipeline decision→signed và decode→detect→signed.

WebSocket/network arrival, xác minh chữ ký feed, TLS và thời gian sequencer nhận giao dịch không nằm
trong benchmark này; phải đo riêng trên máy/region production.

Đo feed và network thật, read-only:

```bash
cargo run --release --bin open-sniper-feed-bench -- 20
```

Case này nhận 20 signed feed blocks, xác minh chữ ký và decode thật; sau đó đo persistent HTTP/TLS
RTT tới public RPC và sequencer submission endpoint. Probe sequencer chỉ gửi raw bytes rỗng để nhận
lỗi, vì vậy không thể trở thành transaction và không broadcast.

Báo cáo lần chạy đã thực hiện: [BENCHMARK_2026-08-12.md](BENCHMARK_2026-08-12.md).

### Kiểm thử toàn bộ

```bash
cargo fmt --check
cargo clippy --all-targets --all-features
cargo test
cargo build --release

cd contracts
forge fmt --check
forge test
forge build
```

## 5. Chỉ có CA thì xác định pool thế nào?

Không thể suy ra duy nhất một PoolKey từ CA. Trong V4, PoolId là hash của toàn bộ:

```text
(currency0, currency1, fee, tickSpacing, hooks)
```

Cùng một token có thể có nhiều quote asset, fee, tick spacing và hook, vì vậy có nhiều PoolId hợp
lệ. Thanh khoản lớn nhất hoặc pool tạo sớm nhất cũng không tự động là pool launch đúng.

Code hiện tại không “tìm pool từ CA”. Nó làm cách chặt hơn cho launch tương lai:

1. Lọc sớm giao dịch gửi tới `V4_POSITION_MANAGER`/`V4_POOL_MANAGER` có ABI word chứa CA.
2. Giải mã `PoolManager.initialize`/`initializePool` để lấy chính xác năm trường PoolKey và giá
   khởi tạo; cache theo PoolId nếu add-liquidity nằm ở giao dịch sau.
3. Giải mã `modifyLiquidities` và yêu cầu mọi `MINT_POSITION` chứa đúng PoolId vừa khởi tạo.
4. Yêu cầu đúng một quote được allowlist và tự suy ra `zeroForOne`.
5. Dựng post-launch state từ position/tick/liquidity của add-liquidity; giao dịch mua chỉ được gửi
   sau khi toàn bộ add-liquidity đã được sequencer sắp thứ tự.
6. Đưa đúng PoolKey/PoolId vào transaction và để executor kiểm tra lại on-chain.

Với pool đã tồn tại, một triển khai đầy đủ phải index các event `Initialize` của PoolManager, liệt kê
tất cả PoolKey có CA, đọc StateView/ticks ở background, xác minh nguồn launch và chọn theo policy rõ
ràng. Nếu còn hơn một ứng viên không phân biệt được thì strict mode phải reject. V1 chưa có indexer
này.

## 6. Hook và `hookData`

`PoolKey.hooks` chỉ là địa chỉ hook. Địa chỉ này có thể bằng zero dù tham số `hookData` vẫn tồn tại
trong ABI. `hookData` là bytes tùy ý do caller truyền riêng cho từng lần
initialize/liquidity/swap; nó không nằm trong PoolId và không thể suy ra tổng quát từ CA hay chỉ từ
địa chỉ hook. `hookData` lúc mint liquidity cũng không mặc nhiên là `hookData` đúng cho BUY/SELL.
Detector chấp nhận và kiểm tra bounds của liquidity `hookData` lấy trực tiếp từ launch calldata,
nhưng không copy nó sang swap.

### Xác định tự động có làm chậm snipe không?

Có hai phần hoàn toàn khác nhau:

1. Tìm **đúng semantics/giá trị**: generic inference là không đáng tin, không phải bài toán CPU.
   Bytes có thể là chữ ký, proof, referrer, deadline hoặc gắn với `msg.sender`. Đọc storage/RPC hay
   reverse-engineer sau khi launch vừa chậm vừa vẫn có thể sai, nên strict hot path không làm việc đó.
2. Encode bytes **đã biết**: rất rẻ. Tool decode hex và hash lúc startup, giữ bytes trong memory,
   rồi chỉ copy vào calldata khi ký. Benchmark mới nhất 128 B: parse p50 `0,293 µs` startup-only;
   encode+ký tăng từ `26,91` lên `27,95 µs` p50. Đây không phải nút thắt so với network.

### Cách dùng nonzero hook hiện tại

```env
HOOK_CODEHASH=0x...
# HOOK_ADDRESS=0x...     # tùy chọn: khóa thêm đúng một địa chỉ
# BUY_HOOK_DATA=0x...    # chỉ điền nếu BUY callback yêu cầu nonempty bytes
# SELL_HOOK_DATA=0x...   # chỉ điền nếu SELL callback yêu cầu nonempty bytes
```

BUY và SELL data tách riêng. Rust preload bytes/hash trước khi chờ feed; executor xác minh đúng
`extcodehash`, `keccak256(BUY_HOOK_DATA)` và `keccak256(SELL_HOOK_DATA)` rồi mới swap. Không có RPC
hook nào trong hot path.

`HOOK_ADDRESS` đã được hỗ trợ. Khi có giá trị, startup đọc bytecode tại đúng địa chỉ và yêu cầu
`keccak256(runtime code) == HOOK_CODEHASH`. Khi bỏ trống `HOOK_ADDRESS`, hot path vẫn so địa chỉ hook
từ PoolKey theo permission flags và executor vẫn khóa codehash on-chain; cấu hình địa chỉ cụ thể
được khuyến nghị nếu biết trước.

Strict mode vẫn reject:

- nonzero hook không có codehash cấu hình trước;
- dynamic fee;
- hook có `beforeSwapReturnsDelta` hoặc `afterSwapReturnsDelta`;
- pool hook khác policy đã preload.

Lý do: hook returns-delta có thể tự thay đổi input/output nên V4 core math thuần không còn dự đoán
đủ. Muốn hỗ trợ nó phải viết adapter/simulator theo chính codehash đó; chỉ truyền data ngoài không
giải quyết được an toàn giá.

Mức cấu hình hook tối thiểu theo từng trường hợp:

| Pool quan sát từ launch | Cấu hình hook cần trước khi chờ |
|---|---|
| zero hook | không cần field hook nào |
| nonzero hook, codehash đã biết, dùng empty data | chỉ `HOOK_CODEHASH` |
| nonzero hook cần bytes riêng | `HOOK_CODEHASH` + BUY/SELL data |
| muốn khóa đúng một địa chỉ đã biết | thêm optional `HOOK_ADDRESS` |
| dynamic fee hoặc returns-delta | strict reject |

PoolKey—including hook address, fee và tick spacing—luôn được detector lấy tự động từ
`PoolManager.initialize`/`initializePool` rồi đối chiếu lại với `MINT_POSITION`; người dùng không
nhập lại các giá trị đó. `HOOK_ADDRESS` vì vậy chỉ là optional pin, không phải input cần thiết để
phát hiện pool.

## 7. Thuật toán hot path hiện tại

```text
feed frame đã ký
  → xác minh signer + sequence/gap
  → base64 + Nitro L2 + signed transaction RLP
  → lọc CA và contract đích
  → cache initialize theo PoolId nếu add-liquidity chưa xuất hiện
  → derive PoolKey + position + post-launch state
  → token/hook/liquidity guards
  → V4 exact-input simulation, tick crossing và fee
  → hard Pmax + minOutAbsolute + minOutSimulation + sqrtPriceLimitX96
  → patch executor calldata
  → ký EIP-1559 local
  → gửi raw transaction qua kết nối sequencer đã warm
```

Sau khi detect, hot path không gọi balance/nonce/code/metadata/quoter/estimateGas RPC. Thiếu state là
reject. Nonce, gas, balance, chain head và health được cập nhật ở background.

## 8. Kiểm tra thật token YARD ngày 2026-08-12

Token: `0xe3fa12da7fa026b21817f16622e8ae48fa785166`

Kết quả read-only từ Robinhood RPC/Blockscout:

- name `Yardkeeper`, symbol `YARD`, 18 decimals;
- source verified: fixed-supply OpenZeppelin ERC20Burnable/ERC20Permit, không owner/admin, không mint
  sau constructor, không tax/blacklist/pause theo source;
- không phải proxy; runtime codehash
  `0x27c1cf4dcd5b7f2908619302833bea50332fd0ced6279af7185f2d6d883daa9c`;
- truy lại toàn bộ lịch sử PoolManager thấy 66 event `Initialize` có YARD ở `currency1`: 65 PoolKey
  dùng hook zero, chỉ một PoolKey dùng nonzero hook tại snapshot 2026-08-12;
- pool direct native/YARD dùng để fork có PoolId
  `0xda74fb75acc35f8b4b37d82163a618b840f14063579a1499878c1cff83557f73`. Tx initialize + add
  liquidity đầu tiên là
  [`0x8d4339...17df3`](https://robinhoodchain.blockscout.com/tx/0x8d4339a1e89b11afeddc0f41b78cd49ae334f83c5faab6669975cae270817df3):
  event `Initialize` ghi hook zero, `MINT_POSITION` cũng có liquidity `hookData` rỗng;
- replay raw transaction tạo native/YARD pool đầu tiên qua detector thật đã giải mã được action
  `MINT_POSITION + SETTLE_PAIR + SWEEP`, sau đó strict mode reject đúng với lý do position chưa active
  tại giá khởi tạo;
- giao dịch swap quan sát gần nhất route `ETH → USDG → YARD`; pool YARD ở hop cuối là
  `0x370bce3718e5dfd1fc511869fd0f39e65dbc456acad5b54d0cbe76a6605898b4`,
  PoolKey USDG/YARD, fee 2500, tick spacing 25, zero hook;
- có nhiều pool native/YARD. Pool fee 2500/tick spacing 25 không đủ hoàn thành quote 0.10 ETH tại
  trạng thái kiểm tra. Pool native/YARD
  `0xda74fb75acc35f8b4b37d82163a618b840f14063579a1499878c1cff83557f73`
  fee 20000/tick spacing 200/zero hook quote được khoảng
  `42,213.768681422911355406 YARD` cho 0.10 ETH qua V4 Quoter tại block kiểm tra.
- pool YARD duy nhất trong 66 pool dùng nonzero hook có PoolId
  `0x77a0c845a3beb95d9a2ab6660dd317367d307dacfac280ba1639561213353b64`, initialize ở
  [`0x9a08ae...6d1ce`](https://robinhoodchain.blockscout.com/tx/0x9a08aedf33d4a1ac08ec15df6a33f9c0cffc3d6b231a6445b5864933b996d1ce),
  dùng hook `0x4eb4ce14c049dee33402d75e908ff5327c9e0088`, codehash
  `0x1203e5d4dd633d74b156ce03cebb017eb8e46d215501fe1d53055689273f1efd`. Địa chỉ mang cờ
  `beforeSwap` + `beforeSwapReturnsDelta`, source chưa verified. Tx add liquidity
  [`0x392fac...b00c2`](https://robinhoodchain.blockscout.com/tx/0x392facde14dd6798de20ca9db3218ce3096d162dff8fea56892be6aa895b00c2)
  vẫn truyền liquidity `hookData` rỗng; pool có một position nhưng active liquidity tại current tick
  bằng 0 ở snapshot. Strict mode reject đúng; tự truyền swap hookData cũng chưa đủ để mô phỏng
  returns-delta an toàn.

Vì vậy fork-snip zero-hook không phải chọn nhầm hook: nó cố ý test pool direct có thanh khoản dùng
được ở snapshot. Cũng không được nhầm fork hiện tại với quyết định tại launch: replay tx đầu tiên
vẫn reject vì range vừa mint chưa active tại giá initialize; thanh khoản usable xuất hiện về sau.

Kết luận: token contract nhìn tương đối đơn giản, nhưng cơ hội **không đạt scope live-launch V1** vì token đã
launch, có nhiều PoolId và route đang dùng là multi-hop qua USDG. Chạy binary hiện tại với CA này sẽ
không tái hiện launch lịch sử và không có cơ sở chọn duy nhất một pool. Kết quả an toàn là
`REJECT/unsupported`, không broadcast. Quote trên chỉ là snapshot read-only, không phải khuyến nghị
mua và có thể thay đổi ngay block sau.

Fork simulation read-only của direct native pool được lưu tại
`contracts/script/SimulateYard.s.sol`:

```bash
cd contracts
forge script script/SimulateYard.s.sol:SimulateYard \
  --fork-url https://rpc.mainnet.chain.robinhood.com -vv
```

Để test đúng executor đã deploy (Foundry chỉ impersonate owner trong fork, không dùng private key và
không broadcast):

```bash
cd contracts
FORK_EXECUTOR_ADDRESS=0xYOUR_EXECUTOR \
  forge script script/SimulateYard.s.sol:SimulateYard \
  --fork-url https://rpc.mainnet.chain.robinhood.com -vvvv
```

Không thêm `--broadcast`. Nếu bỏ `FORK_EXECUTOR_ADDRESS`, script triển khai executor tạm trong fork;
nếu có, script kiểm tra immutable PoolManager/WETH rồi gọi trực tiếp runtime contract đó. Cả hai
trường hợp đều mua 0.10 ETH với PoolKey cố định, L2 deadline, 30% sqrt-price circuit breaker, floor
40.000 YARD và atomic sell probe 0,5%.
Lần chạy cuối ngày 2026-08-12 thành công: net spend `0.099520759781486807 ETH`, main buy nhận
`47,232.363116590110994215 YARD`; probe buy→sell cũng hoàn tất trong cùng transaction fork. Con số
thay đổi giữa các lần chạy vì script fork block `latest`, đúng với bản chất snapshot thị trường. Foundry
không thực thi native ArbSys precompile khi fork nên script mock duy nhất lời gọi `arbBlockNumber()`
bằng L2 block header của fork; executor bytecode production vẫn fail-closed nếu precompile thật lỗi.
Script cố ý revert nếu state đã thay đổi làm guard không còn đúng.

## 9. Nguồn kỹ thuật chính

- Uniswap V4 `IHooks` (định nghĩa `hookData` là arbitrary data do swapper truyền):
  <https://github.com/Uniswap/v4-core/blob/main/src/interfaces/IHooks.sol>
- Uniswap V4 `Hooks` (permission bits và returns-delta flags):
  <https://github.com/Uniswap/v4-core/blob/main/src/libraries/Hooks.sol>
- Uniswap V4 `IPoolManager.swap`:
  <https://github.com/Uniswap/v4-core/blob/main/src/interfaces/IPoolManager.sol>
- Robinhood Chain endpoints:
  <https://docs.robinhood.com/chain/connecting/>
- Robinhood Chain contract addresses:
  <https://docs.robinhood.com/chain/contracts/>
- Uniswap V4 deployments:
  <https://developers.uniswap.org/docs/protocols/v4/deployments>

## 10. AWS

Kết quả đo region, loại EC2 và cách publish binary an toàn nằm tại
[AWS_DEPLOY_VI.md](AWS_DEPLOY_VI.md). Tóm tắt: sequencer hiện ở AWS `us-east-2` và TCP RTT đo từ
Ohio khoảng 1,13 ms; ưu tiên EC2 `us-east-2`, source private GitHub, artifact private S3 cùng region.
