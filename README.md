# Open Sniper

Open Sniper là CLI viết bằng Rust để:

- phát hiện launch và mua token Uniswap V4 với độ trễ thấp trên Robinhood Chain;
- snip launch Uniswap V3 trên Base (Flashblocks + preconf; thiết kế & căn cứ: `docs/BASE_V3_SNIPE_VI.md`);
- mint OpenSea SeaDrop public mint hoàn toàn on-chain trên Robinhood, Base và Shape.

Công cụ ký giao dịch ngay trên máy, không gửi private key cho RPC và không dùng API giá trong hot
path. Đây là phần mềm có thể sử dụng tiền thật: luôn chạy `setup`, thử `--dry-run` và bắt đầu với số
tiền nhỏ trước khi broadcast.

## Bản phát hành hỗ trợ

**Trạng thái phát hành:** `v0.4.0` (Base V3 + installer đa nền tảng). Release trước đó `v0.3.0`
chỉ có `linux-x86_64` tar.gz.

GitHub Release `v0.4.0` cung cấp binary:

| Hệ điều hành | Kiến trúc | Release asset | Đặc điểm |
|---|---:|---|---|
| Linux | x86_64 | `open-sniper-x86_64-unknown-linux-musl` | Binary musl static |
| Linux | ARM64 | `open-sniper-aarch64-unknown-linux-musl` | Binary musl static |
| macOS | Intel | `open-sniper-x86_64-apple-darwin` | Dùng system libraries của macOS |
| macOS | Apple Silicon | `open-sniper-aarch64-apple-darwin` | Dùng system libraries của macOS |
| Windows | x64 | `open-sniper-x86_64-pc-windows-msvc.exe` | MSVC CRT được liên kết static |

Người dùng bản Release không cần cài Rust, Cargo, Foundry, Node.js hay OpenSSL riêng. Binary macOS
không phải binary static hoàn toàn; nó vẫn sử dụng các thư viện hệ thống có sẵn trong macOS. Windows
ARM64 hiện chưa được đóng gói.

Release được bảo vệ bằng HTTPS và SHA-256 theo từng asset, nhưng chưa dùng Apple notarization
hoặc Windows Authenticode. Vì vậy không bỏ qua cảnh báo hệ điều hành đối với binary tải từ nguồn khác;
chỉ dùng asset thuộc repository chính thức `0xsyncroot/open-sniper`.

## Cài đặt từ GitHub Release

Installer tự nhận diện hệ điều hành/CPU, tải đúng asset, xác minh SHA-256 và kiểm tra version của
binary trước khi cài. Nên tải script thành file và đọc lại trước khi chạy; không pipe trực tiếp nội
dung từ `curl` vào shell.

### Linux

```bash
curl -fLO https://github.com/0xsyncroot/open-sniper/releases/latest/download/install.sh
less install.sh
chmod +x install.sh
sudo ./install.sh

open-sniper --version
```

Binary được cài mặc định vào `/usr/local/bin/open-sniper`. Nếu không dùng `sudo`:

```bash
./install.sh --install-dir "$HOME/.local/bin"
export PATH="$HOME/.local/bin:$PATH"

open-sniper --version
```

Hãy thêm dòng `export PATH=...` tương ứng vào cấu hình shell nếu muốn giữ PATH sau khi đăng nhập lại.

### macOS

```bash
curl -fLO https://github.com/0xsyncroot/open-sniper/releases/latest/download/install.sh
less install.sh
chmod +x install.sh
sudo ./install.sh

open-sniper --version
```

Installer tự chọn bản Intel hoặc Apple Silicon. Có thể dùng thư mục user giống hướng dẫn Linux nếu
không muốn cài vào `/usr/local/bin`.

### Windows x64

Mở PowerShell:

```powershell
Invoke-WebRequest `
  https://github.com/0xsyncroot/open-sniper/releases/latest/download/install.ps1 `
  -OutFile .\install.ps1

Get-Content .\install.ps1
powershell -ExecutionPolicy Bypass -File .\install.ps1
```

Installer cài vào `%LOCALAPPDATA%\Programs\OpenSniper`, kiểm tra SHA-256 và thêm thư mục này vào user
`PATH`. Mở PowerShell mới rồi kiểm tra:

```powershell
open-sniper --version
```

## Cấu hình tối thiểu

Open Sniper đọc `.env` từ thư mục hiện tại. Tạo một thư mục vận hành riêng để `.env` và telemetry
không bị lẫn với các ứng dụng khác:

```bash
mkdir -p "$HOME/open-sniper-run"
cd "$HOME/open-sniper-run"

cat > .env <<'EOF'
PRIVATE_KEY=0x_DIEN_PRIVATE_KEY_TAI_DAY
BUY_AMOUNT_ETH=0.10
EXECUTOR_ADDRESS=0x723065f4303afE81eb8Ae9F5A87EF262a2fd7585
EOF

chmod 600 .env
```

Trên Windows, tạo file `.env` trong thư mục sẽ dùng để chạy lệnh với cùng ba dòng trên.

Executor production đã xác minh trên Robinhood Mainnet:

| Thành phần | Giá trị |
|---|---|
| Chain ID | `4663` |
| OpenSnipeExecutor | `0x723065f4303afE81eb8Ae9F5A87EF262a2fd7585` |
| Owner | `0x73563C80EC239815bCFe5903AB062d604fad759B` |
| V4 PoolManager | `0x8366a39CC670B4001A1121B8F6A443A643e40951` |
| Wrapped native token | `0x0Bd7D308f8E1639FAb988df18A8011f41EAcAD73` |

`OpenSnipeExecutor` là contract **owner-only**. Địa chỉ production trên chỉ sử dụng được khi
`PRIVATE_KEY` sinh ra đúng owner `0x7356...759B`. Lệnh `open-sniper setup` kiểm tra điều này trước khi
chờ launch. Ví khác phải deploy executor riêng và đặt địa chỉ mới vào `EXECUTOR_ADDRESS`.

Các endpoint Robinhood, địa chỉ V4/WETH, gas, deadline và risk guard thông dụng đã có default. Không
cần nhập pool, hook, `hookData`, token codehash hoặc factory cho flow được hỗ trợ. Cấu hình nâng cao
chỉ nên dùng khi hiểu rõ tác động: [.env.advanced.example](.env.advanced.example).

Không đưa private key vào command line hoặc shell history. Khi chạy automation/agent, nên lưu key
trong secret file quyền `0600` và chỉ truyền đường dẫn:

```bash
open-sniper \
  --private-key-file /run/secrets/open-sniper.key \
  --buy-amount 0.10 \
  --executor 0x723065f4303afE81eb8Ae9F5A87EF262a2fd7585 \
  0xTOKEN_ADDRESS
```

Tham số CLI ghi đè giá trị tương ứng trong `.env`. Private key chỉ tồn tại trong memory của process,
được zeroize khi giải phóng và không được ghi vào telemetry.

## Các lệnh cơ bản

Chạy các lệnh sau trong thư mục đang chứa `.env`.

### 1. Kiểm tra trước khi vận hành

```bash
open-sniper setup
```

`setup` xác minh private key, wallet, balance, chain ID, RPC, sequencer feed/submission endpoint,
executor owner và các địa chỉ V4. Chỉ chuyển sang giao dịch thật khi kết quả là `READY`.

### 2. Snip token Uniswap V4

```bash
open-sniper 0xTOKEN_ADDRESS
```

Công cụ tự chờ giao dịch launch có liên quan đến token, suy ra `PoolKey`, hook, hướng swap và trạng
thái post-launch, sau đó mới đánh giá và gửi lệnh mua.

Chạy toàn bộ pipeline nhưng không broadcast:

```bash
open-sniper 0xTOKEN_ADDRESS --dry-run
```

Bật chẩn đoán chi tiết mà không in private key:

```bash
open-sniper 0xTOKEN_ADDRESS --verbose
```

### 3. Mint OpenSea SeaDrop

Robinhood Chain là chain mặc định:

```bash
open-sniper mint 0xCOLLECTION
```

Đặt trần giá mỗi NFT và số lượng:

```bash
open-sniper mint 0xCOLLECTION --quantity 1 --max-price 0.01
```

Base hoặc Shape:

```bash
open-sniper mint 0xCOLLECTION --chain base --max-price 0.01
open-sniper mint 0xCOLLECTION --chain shape --max-price 0.01
```

Kiểm tra và ký nhưng không broadcast:

```bash
open-sniper mint 0xCOLLECTION --max-price 0.01 --dry-run
```

Nếu public drop đã cấu hình on-chain, công cụ tự đọc mint price, thời gian, giới hạn mỗi ví, supply
và fee recipient. `--max-price` là trần bảo vệ do người dùng đặt; có thể cấu hình một lần bằng
`MINT_MAX_UNIT_PRICE_ETH`.

### 4. Snip launch Uniswap V3 trên Base

Path này dùng `pendingLogs` + Flashblocks atomic feed, mua exact-input bằng native USDC qua
`OpenSnipeV3Executor`. Chi tiết vận hành/audit: [docs/BASE_V3_SNIPE_VI.md](docs/BASE_V3_SNIPE_VI.md).

Trong `.env` (xem `.env.example`), tối thiểu cần:

```env
V3_EXECUTOR=0x3218081b3010a1F89DEdF81BCe002A539cA5a148
V3_FEED=wss://YOUR_PROVIDER_WITH_PENDING_LOGS
V3_SHADOW_FEED=wss://YOUR_PROVIDER_WITH_FLASHBLOCK_TRANSACTIONS
V3_BUY_AMOUNT_USDC=100
```

Dry-run rồi chạy live:

```bash
open-sniper snipe 0xTOKEN --chain base --protocol v3 --dry-run
open-sniper snipe 0xTOKEN \
  --buy-amount 100 \
  --max-fee-eth 0.0001 \
  --target-rank 5 \
  --watch-seconds 180
```

`--max-fee-eth` là trần **tổng phí transaction bằng ETH**. `--target-rank N` reject nếu hard cap chỉ
đạt rank kém hơn N. Không truyền `--watch-seconds` nghĩa là chờ đến khi snipe, lỗi hoặc dừng tay.
`--strict-price-protection` và `--sell-probe` là opt-in; mặc định tắt để ưu tiên tốc độ và mua đủ amount.

| Thành phần Base V3 | Giá trị |
|---|---|
| Chain ID | `8453` |
| OpenSnipeV3Executor | `0x3218081b3010a1F89DEdF81BCe002A539cA5a148` |
| Uniswap V3 Factory | `0x33128a8fC17869897dcE68Ed026d694621f6FDfD` |
| Native USDC | `0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913` |

## Nâng cấp và gỡ cài đặt

### Lệnh upgrade tích hợp

Kiểm tra có bản mới hay không, không thay đổi binary:

```bash
open-sniper upgrade --check
```

Tải bản mới nhất, kiểm tra checksum và thay binary hiện tại:

```bash
sudo open-sniper upgrade
```

Buộc tải và cài lại ngay cả khi đang ở version mới nhất:

```bash
sudo open-sniper upgrade --force
```

Không cần `sudo` nếu binary nằm trong thư mục mà user có quyền ghi. Trên Windows, chạy các lệnh trên
trong PowerShell thường; cơ chế upgrade dùng helper riêng để thay file executable an toàn.

### Nâng cấp bằng installer

Installer là idempotent: nếu đường dẫn đích đã có bản cũ, nó xác minh bản mới rồi thay thế atomically;
không cần gỡ bản cũ trước. Đây cũng là cách nâng cấp các bản `v0.3.x` chưa có lệnh self-upgrade.

Linux/macOS:

```bash
sudo ./install.sh --upgrade
```

Windows:

```powershell
powershell -ExecutionPolicy Bypass -File .\install.ps1 -Upgrade
```

Nếu bản cũ chỉ nằm trong repository tại `./target/release/open-sniper`, installer không xóa source
hoặc build artifact đó. Nó cài bản quản lý được vào `PATH`; từ đó dùng lệnh `open-sniper` thay cho
đường dẫn `./target/release/...`.

Có thể cài một version cụ thể bằng `--version 0.4.0` trên Unix hoặc `-Version 0.4.0` trên Windows.

### Gỡ cài đặt

Linux/macOS:

```bash
sudo ./install.sh --uninstall
```

Windows:

```powershell
powershell -ExecutionPolicy Bypass -File .\install.ps1 -Uninstall
```

Install, upgrade và uninstall chỉ thay đổi binary `open-sniper`. Chúng giữ nguyên `.env`, secret
files và thư mục `logs/`, vì vậy cấu hình vận hành và telemetry không mất khi nâng cấp hoặc gỡ cài
đặt. Muốn xóa các dữ liệu đó, người vận hành phải chủ động xóa đúng thư mục đã tạo.

## Cơ chế hoạt động

### V4 token sniper

1. Preload nonce, balance, executor, V4 state và transaction template trước khi có tín hiệu.
2. Đọc Robinhood Nitro sequencer feed, lọc transaction theo token và giải mã launch/add-liquidity.
3. Tự suy ra `PoolKey`, hook, hướng swap và trạng thái pool sau transaction launch nguyên tử.
4. Mô phỏng exact-input swap bằng V4 math local; không gọi quoter/RPC trong hot path.
5. Kiểm tra active liquidity, depth, ticks crossed, giá trung bình, final price impact và hook policy.
6. Ký cục bộ rồi gửi raw transaction qua kết nối sequencer đã được keepalive/warm sẵn.
7. Executor kiểm tra lại điều kiện on-chain; trạng thái thay đổi vượt guard sẽ làm toàn bộ giao dịch
   revert thay vì mua ở giá xấu.

Flow hiện tập trung vào native/WETH ↔ target, một pool, exact-input, một ví và một giao dịch. Engine
hỗ trợ zero-hook, hook không có swap permissions, hook tĩnh đã cấu hình và adapter Pons V2. Unknown
swap-enabled hooks, dynamic fee/return-delta không dự đoán được và routing không hỗ trợ sẽ bị reject.

### Base V3 launch sniper

1. Subscribe `pendingLogs` đã lọc theo pool CREATE2 USDC/target (signal Mint latency thấp nhất).
2. Giữ `newFlashblockTransactions(true)` làm fee oracle, preconfirmation monitor và fallback fail-closed.
3. Detector riêng áp dụng Initialize/Mint; mô phỏng exact-input local, kể cả one-sided range.
4. Bid adaptive theo target-rank / hard fee cap; ký EIP-1559 local rồi fan-out HTTP đã warm.
5. Executor swap trực tiếp pool V3, kiểm tra `minAmountOut`/identity on-chain; state xấu hơn thì revert.

Telemetry V3 mặc định: `logs/open-sniper-v3.jsonl`.

### Các lớp bảo vệ chính

- mô phỏng đầy đủ lượng mua và depth probe trước khi ký;
- hard maximum price qua `minAmountOut` và `sqrtPriceLimitX96`;
- giới hạn price impact, tick crossing, max spend và L2 deadline;
- kiểm tra PoolKey/PoolId, hook policy và lượng token thực nhận tại executor;
- atomic buy/sell probe tùy cấu hình; probe thất bại làm toàn bộ transaction revert;
- fail-closed khi thiếu state quan trọng, thay vì chờ RPC trong hot path.

Các guard bảo vệ khỏi pool quá mỏng, giá dịch chuyển trước execution, partial fill và nhiều dạng token
tax/sell restriction trong trạng thái hiện tại. Chúng không chứng minh giá seed của mọi direct pool là
giá thị trường hợp lý và không thể ngăn admin token thay đổi quyền sau khi giao dịch đã hoàn tất.

### Độ trễ và telemetry

Sau detection, hot path không gọi balance, nonce, bytecode, token metadata, quoter, estimate-gas hay
database. Decode, mô phỏng, risk check, encode và ký diễn ra local; receipt được theo dõi nền.

Telemetry JSONL mặc định nằm tại `logs/open-sniper.jsonl` và mint tại
`logs/open-sniper-mint.jsonl`. Hot task dùng bounded `try_send`: khi queue đầy, telemetry bị bỏ qua
thay vì làm chậm giao dịch. Scheduled mint tự keepalive HTTP/TLS và warm endpoint trước deadline mà
không chặn thời điểm gửi.

## Build từ source

Phần này dành cho developer hoặc người cần tự kiểm tra source. Cần Rust stable; Foundry chỉ cần khi
build/test/deploy contract.

```bash
git clone https://github.com/0xsyncroot/open-sniper.git
cd open-sniper

cargo build --locked --release --bin open-sniper
./target/release/open-sniper --version
```

Build cả Rust CLI và Solidity executor:

```bash
make build
```

Validation trước khi phát hành:

```bash
cargo fmt --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --locked
cargo build --locked --release

cd contracts
forge fmt --check
forge test
forge build --sizes
```

## Tài liệu chi tiết

- [Base Uniswap V3 sniper — audit & vận hành](docs/BASE_V3_SNIPE_VI.md)
- [Hướng dẫn vận hành và thuật toán V4](docs/HUONG_DAN_VI.md)
- [OpenSea SeaDrop public mint](docs/MINT_OPENSEA_VI.md)
- [Triển khai production trên AWS](docs/AWS_DEPLOY_VI.md)
- [Benchmark và phương pháp đo](docs/BENCHMARK_2026-08-12.md)
- [Tích hợp agent/OpenClaw skill](docs/AGENT_SKILL_VI.md)
- [Cấu hình nâng cao](.env.advanced.example)
- [Lịch sử thay đổi](CHANGELOG.md)
