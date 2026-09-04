# Hướng dẫn Open Sniper — Robinhood Chain / Uniswap V4

## 1. Mục tiêu và phạm vi

Lệnh production:

```bash
./target/release/open-sniper 0xTOKEN_ADDRESS
```

Tool chờ token được tạo pool/add liquidity, dựng trạng thái pool sau transaction launch, kiểm tra
depth/giá, ký local và gửi thẳng sequencer. V1 chỉ làm một lệnh mua exact-input ETH/WETH ↔ token,
một ví, một token và một pool trên Robinhood Chain Mainnet.

Từ v0.3.0 có thêm nhánh OpenSea SeaDrop public mint hoàn toàn on-chain trên Robinhood, Base và Shape:
[MINT_OPENSEA_VI.md](MINT_OPENSEA_VI.md). Nhánh mint tách feed/fee/submit theo từng chain và không dùng
executor V4.

Muốn cho OpenClaw hoặc agent vận hành an toàn, dùng skill tại `skills/open-sniper` và xem
[AGENT_SKILL_VI.md](AGENT_SKILL_VI.md). Skill không chứa key và yêu cầu live authorization rõ ràng.

Đường mặc định hiện nhận:

- `PositionManager.multicall(initializePool, modifyLiquidities)`;
- initialize và add-liquidity tách thành hai transaction;
- calldata PositionManager nằm trong `execute(...)` của smart account/wrapper;
- Pons V2 bonding-curve graduation bằng adapter riêng;
- zero hook;
- nonzero hook không có quyền callback swap;
- hook swap tĩnh đã cấu hình codehash/hookData;
- hook return-delta Pons V2 đã có simulator riêng.

Không cần token nằm trong codehash allowlist và không bắt buộc biết factory/LP locker. Chủ trương mới
là nhận pool direct nếu trạng thái giao dịch đo được đủ thanh khoản và không vượt giá. Những launcher
tự dựng lời gọi PositionManager hoàn toàn bên trong bytecode vẫn cần adapter; generic Universal Router,
multi-hop, dynamic fee và return-delta hook chưa biết vẫn bị bỏ qua vì không thể mô phỏng chính xác.

## 2. Cài đặt và cấu hình tối thiểu

Cách khuyến nghị cho máy vận hành là cài binary đã đóng gói từ GitHub Release; không cần Rust,
Cargo hoặc Foundry. README có lệnh riêng cho Linux x86_64/ARM64, macOS Intel/Apple Silicon và Windows
x64, cùng cơ chế kiểm SHA-256, upgrade và uninstall:

- [Cài đặt từ Release và các lệnh cơ bản](../README.md#cài-đặt-từ-github-release)

Phần `git clone` dưới đây chỉ dành cho developer muốn tự build/audit source:

```bash
git clone <repo-url>
cd open-sniper
cp .env.example .env
```

Chỉ điền:

```env
PRIVATE_KEY=
BUY_AMOUNT_ETH=0.10
EXECUTOR_ADDRESS=0x723065f4303afE81eb8Ae9F5A87EF262a2fd7585
```

- `PRIVATE_KEY`: khóa ví owner; không log, không gửi RPC, chỉ ký trong process.
- `BUY_AMOUNT_ETH`: mức ETH tối đa cho một lệnh.
- `EXECUTOR_ADDRESS`: OpenSnipeExecutor production đã triển khai trên Robinhood Mainnet.

Thông tin đã kiểm tra trực tiếp on-chain:

| Thuộc tính | Giá trị |
|---|---|
| Chain ID | `4663` |
| Executor | `0x723065f4303afE81eb8Ae9F5A87EF262a2fd7585` |
| Owner duy nhất | `0x73563C80EC239815bCFe5903AB062d604fad759B` |
| V4 PoolManager | `0x8366a39CC670B4001A1121B8F6A443A643e40951` |
| Wrapped native | `0x0Bd7D308f8E1639FAb988df18A8011f41EAcAD73` |

Contract là owner-only. `PRIVATE_KEY` phải sinh ra đúng địa chỉ owner trong bảng. Ví khác không thể gọi
executor này; phải deploy executor riêng rồi thay `EXECUTOR_ADDRESS`. Lệnh `setup` kiểm tra bytecode,
owner và PoolManager trước khi bắt đầu lắng nghe, nên sai ví/sai contract sẽ dừng ngay và không gửi tiền.

Có thể không để ba giá trị này trong `.env`. Với server/agent, nên cấp key qua secret file quyền
`0600`, còn amount và executor truyền trực tiếp:

```bash
./target/release/open-sniper \
  --private-key-file /run/secrets/open-sniper.key \
  --buy-amount 0.10 \
  --executor 0x723065f4303afE81eb8Ae9F5A87EF262a2fd7585 \
  0xTOKEN
```

Thứ tự ưu tiên là argument rồi đến biến môi trường/`.env`. Vì vậy có thể dùng xen kẽ, ví dụ key trong
`PRIVATE_KEY` nhưng amount truyền bằng `--buy-amount`. Tool cố ý không nhận `--private-key 0x...`:
chuỗi đó sẽ hiện trong shell history, process list và dễ lọt vào log của agent. Chỉ đường dẫn file
hiện ra; nội dung key vẫn chỉ được đọc trong process. File phải là regular file, không phải symlink,
không lớn hơn 1 KiB và trên Linux không được có quyền group/other (`chmod 600`). Nên dùng `/run/secrets`
hoặc systemd credential để file nằm trên tmpfs.

`KNOWN_TOKEN_CODEHASHES` không cần cho policy V4 hiện tại. Tool đánh giá trạng thái pool, độ sâu, giá,
hook và mô phỏng swap; không hard-reject chỉ vì token codehash chưa từng thấy.

Endpoint Robinhood, chain ID `4663`, PoolManager, PositionManager, Universal Router, WETH, gas và
risk defaults đã có trong binary. `setup` kiểm tra live chain/code trước khi chạy. Chỉ copy field từ
`.env.advanced.example` sang `.env` khi thực sự muốn override.

Nếu `.env` cũ có `RPC_URL` và setup báo `eth_getCode does not exist/is not available`, xóa dòng đó
hoặc đổi sang `https://rpc.mainnet.chain.robinhood.com`. Public RPC mặc định đã được test với executor
`0x723065f4303afE81eb8Ae9F5A87EF262a2fd7585`. Owner, PoolManager và wrapped native của deployment
này đã được đọc lại trực tiếp trên Robinhood Mainnet ngày 2026-08-14.

Build:

```bash
make build
```

`make build` chỉ compile Rust và Solidity, không chạy sniper và không broadcast.

## 3. Executor production và khi nào cần deploy

Với owner wallet `0x73563C80EC239815bCFe5903AB062d604fad759B`, dùng luôn:

```env
EXECUTOR_ADDRESS=0x723065f4303afE81eb8Ae9F5A87EF262a2fd7585
```

Không deploy lại mỗi lần snip. Chỉ chạy phần deploy dưới đây nếu đổi owner wallet hoặc chủ động nâng
cấp source contract:

```bash
cd contracts
CHECK_ONLY=1 bash deploy-mainnet.sh
bash deploy-mainnet.sh
```

Foundry sẽ in:

```text
Deployer: 0x...
Deployed to: 0x...
Transaction hash: 0x...
```

Giá trị cần đưa vào `.env` là `Deployed to:`. `Deployer:` là ví owner, còn transaction hash chỉ là
mã giao dịch deployment.

ABI `snipe` hiện giữ tương thích executor trước đó. Bản contract mới có thêm khả năng bỏ pin codehash
cho hook address không mang bất kỳ permission swap/return-delta nào. Zero hook và hook Pons đã pin vẫn
dùng được với executor cũ; muốn dùng đường non-swap-hook tự động nên deploy source hiện tại.

## 4. Các lệnh vận hành

Kiểm tra tất cả trước khi chạy:

```bash
./target/release/open-sniper setup
```

Chờ launch và mua thật:

```bash
./target/release/open-sniper 0xTOKEN
```

Lệnh không cần `.env` (nếu các endpoint/default khác được giữ nguyên):

```bash
./target/release/open-sniper --private-key-file /run/secrets/open-sniper.key \
  --buy-amount 0.10 \
  --executor 0x723065f4303afE81eb8Ae9F5A87EF262a2fd7585 \
  0xTOKEN
```

Chạy đầy đủ nhưng không broadcast:

```bash
./target/release/open-sniper 0xTOKEN --dry-run
```

Replay feed fixture, luôn không broadcast:

```bash
./target/release/open-sniper replay fixtures/feed/normal_launch.json
```

Debug chi tiết:

```bash
./target/release/open-sniper 0xTOKEN --verbose
```

Không nên bật `--verbose` khi tranh FCFS vì log console đồng bộ tạo jitter. Telemetry file vẫn hoạt
động ở normal mode mà không chặn hot path.

## 5. Chỉ có CA thì lấy đúng pool và hook thế nào?

CA tự nó không xác định duy nhất một pool. V4 tính PoolId từ:

```text
PoolKey = (currency0, currency1, fee, tickSpacing, hooks)
PoolId  = keccak256(abi.encode(PoolKey))
```

Cùng một CA có thể có nhiều PoolKey. Tool không chọn pool “thanh khoản lớn nhất” bằng RPC. Nó theo dõi
transaction launch trên sequencer feed và lấy đúng năm field PoolKey trực tiếp từ:

```text
initializePool(PoolKey, sqrtPriceX96)
modifyLiquidities(actions, deadline)
  └─ MINT_POSITION(PoolKey, tickLower, tickUpper, liquidity, ...)
```

Sau đó tool:

1. yêu cầu token là một currency và currency còn lại là ETH/WETH allowlist;
2. đối chiếu PoolId của initialize với mọi position mint;
3. kiểm tra `SETTLE_PAIR`/`SWEEP` không trỏ ra ngoài PoolKey;
4. cộng `liquidityNet` theo range, tìm active liquidity tại tick khởi tạo;
5. tự suy ra `zeroForOne`;
6. gửi nguyên PoolKey/PoolId cho executor kiểm tra lại.

Với smart account/wrapper, engine scan calldata đã chứa destination PositionManager và khôi phục các
inner call giống hệt. Việc scan chỉ chạy sau khi raw transaction chứa cả CA và PositionManager, nên
không làm nặng mọi transaction không liên quan. Nếu launcher chỉ gọi PositionManager nội bộ bằng code
và outer calldata không chứa inner call thì phải có adapter như Pons.

## 6. Hook address và `hookData`

`PoolKey.hooks` là địa chỉ hook và được lấy tự động từ launch calldata. `hookData` là bytes riêng của
mỗi call; nó không nằm trong PoolId. Data dùng khi add liquidity không mặc nhiên dùng được khi swap.

Policy hiện tại:

| Trường hợp | Cần cấu hình |
|---|---|
| zero hook | không |
| hook nonzero nhưng không có permission swap | không |
| Pons V2 return-delta | không; adapter tự biết codehash/fee, data rỗng |
| hook swap tĩnh đã biết | `HOOK_CODEHASH`; BUY/SELL data nếu hook yêu cầu |
| muốn pin đúng một hook | thêm `HOOK_ADDRESS` |
| dynamic fee/unknown return-delta | reject |

Ví dụ advanced:

```env
HOOK_ADDRESS=0x...
HOOK_CODEHASH=0x...
BUY_HOOK_DATA=0x...
SELL_HOOK_DATA=0x...
```

Tự “tìm” semantics của arbitrary hookData sau khi phát hiện launch không chỉ tốn thời gian mà còn có
thể sai: bytes có thể chứa proof, chữ ký, deadline, referrer hoặc ràng buộc sender. Vì vậy bytes đã
biết được decode/hash lúc startup. Khi ký chỉ còn thao tác copy bytes vào calldata; benchmark tách
riêng kích thước 0/32/128/512 B trong báo cáo benchmark.

## 7. Cơ chế chống pool mỏng và giá bị đẩy

Direct pool không còn bị reject chỉ vì thiếu factory/LP-lock provenance. Nó phải vượt các guard cơ bản
sau:

1. **Active liquidity:** position phải active tại giá khởi tạo, không chỉ có `liquidityGross` ở xa.
2. **Depth stress 2×:** với buy 0,10 ETH, engine phải mô phỏng tiêu hết 0,20 ETH trước hard price limit.
3. **Tick traversal:** tối đa 8 initialized ticks theo default.
4. **Giá trung bình:** không cao hơn reference quá 10%.
5. **Giá cuối:** price impact không quá 10%.
6. **Simulation tolerance:** output thật phải đạt ít nhất 98% output local dự đoán.
7. **Atomic sell probe:** mặc định dùng 0,5% lệnh để buy rồi sell trong cùng transaction; return dưới
   90% thì revert toàn bộ.

Từ mô phỏng, Rust tính:

```text
minOutAbsolute   = amountIn / hardMaxPrice
minOutSimulation = simulatedOut × 98%
minAmountOut     = max(minOutAbsolute, minOutSimulation)
```

Đồng thời `sqrtPriceLimitX96` chặn trực tiếp giới hạn giá trong PoolManager. Nếu người khác mua trước,
thanh khoản thay đổi hoặc lệnh không tiêu hết exact input, executor revert thay vì nhận partial fill ở
giá xấu.

Reference `P0` khác nhau:

- direct V4: giá `sqrtPriceX96` trong initialize; bảo vệ được độ sâu và mức tăng so với seed;
- Pons: giá cuối bonding curve độc lập, nên còn kiểm tra seed pool lệch tối đa 2%.

Giới hạn quan trọng: với một direct pool tùy ý, chỉ nhìn CA + liquidity không thể biết seed price ban
đầu có “giá trị thật” hay đã bị creator đặt cao. Muốn chặn theo valuation tuyệt đối cần thêm dữ liệu
như supply/FDV cap hoặc adapter bonding curve. Default không thêm RPC/metadata vào hot path và không
giả vờ giải được bài toán đó.

Sell probe cũng chỉ chứng minh bán được ở đúng execution state hiện tại; admin token vẫn có thể đổi
tax/blacklist/pause sau này. Bỏ gate proxy/codehash giúp coverage cao hơn nhưng tăng rủi ro quản trị ở
mức có chủ ý.

## 8. Executor kiểm tra gì, có làm chậm FCFS không?

Trước và trong swap executor kiểm tra:

- caller là owner và callback chỉ đến từ PoolManager;
- deadline theo L2 block;
- PoolKey/PoolId, quote asset, direction, amount và max spend;
- hook codehash/data khi hook có swap permission;
- hard `sqrtPriceLimitX96` và exact input phải được tiêu hết;
- số token thực nhận bằng chênh lệch balance owner;
- `actualReceived >= minAmountOut`;
- optional buy→sell probe.

Sai một điều kiện thì **toàn bộ transaction revert**: probe buy, probe sell và main buy đều không để lại
state. Những check này chạy sau khi raw transaction đã tới sequencer, nên không làm chậm
`signal → send`; chúng tăng execution gas. Phần provenance factory `staticcall` trước đây đã bị bỏ vì
không trực tiếp bảo vệ giá/depth và làm contract/calldata rườm rà.

## 9. Pipeline và độ trễ

```text
signed sequencer frame
  → verify feed signer + sequence/gap
  → decode Nitro L2 transaction
  → filter CA + V4 destination
  → derive PoolKey + post-launch liquidity locally
  → depth/price/sell-probe simulation
  → patch prebuilt executor calldata
  → local EIP-1559 signing
  → start direct sequencer submission
  → telemetry/receipt ở background
```

Sau detection không gọi balance, nonce, code, decimals, quoter, estimate gas hay database. Nonce,
balance, gas/head và Pons snapshot được preload/background. Trạng thái bắt buộc thiếu thì reject thay
vì chờ RPC.

Telemetry mặc định:

```text
logs/open-sniper.jsonl
```

Hot task dùng bounded `try_send`; queue đầy thì bỏ log chứ không chờ. File writer/serialize/flush/rotate
chạy riêng. Không ghi private key hoặc signed raw transaction. Các field chính gồm sequence, launch tx,
PoolId, hook, source, reject reason, output dự đoán, `feed_decode_us`, `detect_us`, `risk_us`,
`encode_sign_us`, `signal_to_send_us`, submission RTT và receipt.

Nhánh scheduled OpenSea từ v0.3.1 còn ghi `reference_kind`, `deadline_lateness_us`, thời gian warm-up
và deadline→HTTP-request. Connection được keepalive nền, warm ở T−5 giây và warm-up chậm không được
phép chặn deadline. Do đó có thể phân biệt rõ CPU chậm, scheduler thức dậy trễ và network response
chậm thay vì nhìn một số `signal->send: 0 us` gây hiểu nhầm.

## 10. Benchmark và fork test

```bash
cargo run --release --bin open-sniper-bench -- 20000
cargo run --release --bin open-sniper-feed-bench -- 20

cd contracts
forge script script/SimulateYard.s.sol:SimulateYard \
  --fork-url https://rpc.mainnet.chain.robinhood.com -vvvv
forge script script/SimulatePons.s.sol:SimulatePons \
  --fork-url https://rpc.mainnet.chain.robinhood.com -vvvv
```

Bảng min/p50/p95/p99/mean, machine, số vòng, network RTT và kết luận vận hành nằm tại
[BENCHMARK_2026-08-12.md](BENCHMARK_2026-08-12.md). Fork không broadcast và không phải khuyến nghị mua.

YARD `0xe3fa12da7fa026b21817f16622e8ae48fa785166` có nhiều PoolId thật. Lịch sử xác nhận phần lớn pool YARD
dùng zero hook; pool nonzero hook quan sát được có return-delta permission và không có active liquidity
tại snapshot. Điều đó minh họa đúng lý do phải lấy PoolKey từ transaction launch thay vì đoán từ CA.

## 11. Checklist production

```bash
make check
make test
make build
./target/release/open-sniper setup
./target/release/open-sniper 0xTOKEN --dry-run
```

Sau khi dry-run đúng mới dùng normal mode. Chạy VPS gần sequencer, tắt `--verbose`, tránh noisy
neighbor và bắt đầu bằng số ETH nhỏ.
