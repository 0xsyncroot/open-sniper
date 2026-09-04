# Mint public OpenSea hoàn toàn on-chain

## 1. Lệnh dùng

Robinhood Chain là mặc định:

```bash
./target/release/open-sniper mint 0xCOLLECTION --max-price 0.01
```

Base và Shape:

```bash
./target/release/open-sniper mint 0xCOLLECTION --chain base --max-price 0.01
./target/release/open-sniper mint 0xCOLLECTION --chain shape --max-price 0.01
```

Mint nhiều NFT hoặc dry-run:

```bash
./target/release/open-sniper mint 0xCOLLECTION --quantity 2 --max-price 0.01
./target/release/open-sniper mint 0xCOLLECTION --max-price 0.01 --dry-run
```

`--max-price` là giá tối đa **mỗi NFT**, đơn vị ETH. Có thể cấu hình một lần trong `.env`:

```env
PRIVATE_KEY=0x...
MINT_MAX_UNIT_PRICE_ETH=0.01
```

Không cần `EXECUTOR_ADDRESS` cho lệnh mint. Executor chỉ phục vụ nhánh swap V4.

Với server/agent, không cần đặt key trong `.env`; truyền đường dẫn secret file quyền `0600`:

```bash
./target/release/open-sniper --private-key-file /run/secrets/open-sniper.key \
  mint 0xCOLLECTION --chain robinhood --max-price 0.01
```

Nếu không có `--private-key-file`, tool vẫn dùng `PRIVATE_KEY` từ environment/`.env`. Không truyền key
thô trên command line vì nó sẽ lộ qua shell history/process list. `--max-price`, `--quantity` và
`--chain` vốn là dữ liệu công khai nên tiếp tục truyền bằng argument hoặc cấu hình qua env.

## 2. Tool tự lấy gì chỉ từ collection CA?

Tool gọi đúng SeaDrop canonical tại:

```text
0x00005EA00Ac477B1030CE78506496e8C2dE24bf5
```

Trong preload, tool đọc hoàn toàn on-chain:

- `getPublicDrop(collection)`: giá, `startTime`, `endTime`, giới hạn mỗi ví, fee và policy fee recipient;
- `collection.getMintStats(wallet)`: số ví đã mint, total supply và max supply;
- `getAllowedFeeRecipients(collection)` nếu collection khóa fee recipient;
- pending nonce, balance, gas và bytecode thực của collection/SeaDrop.

Không gọi OpenSea API, metadata API hoặc HTTP price API. Hàm được ký là:

```solidity
mintPublic(
    address nftContract,
    address feeRecipient,
    address minterIfNotPayer,
    uint256 quantity
)
```

`minterIfNotPayer = address(0)`, vì vậy ví ký cũng là payer/minter. Cách này tránh yêu cầu whitelist
payer và không cần contract trung gian.

## 3. Hai kiểu launch

### Public drop đã có lịch

Nếu `startTime` đã nằm on-chain, tool chuẩn bị calldata/signing state trước. Gần giờ mở mint, nó warm
đúng HTTP/TLS connection; đến deadline local thì gửi raw transaction đã ký. Trường hợp này chạy trên
Robinhood, Base và Shape, không cần feed phát hiện transaction.

Từ v0.3.1 scheduler làm việc như sau:

1. giữ pool HTTP/TLS sống bằng probe nền mỗi 30 giây trong lúc chờ;
2. tăng idle lifetime của pool lên 10 phút;
3. warm chính endpoint submit tại T−5 giây, đồng thời warm fallback nếu có;
4. đến deadline luôn spawn `eth_sendRawTransaction` ngay, **không await warm-up** nếu DNS/TCP/TLS còn
   chậm;
5. chỉ sau khi request đã được spawn mới in console và enqueue telemetry.

Các giá trị này đã có default production. Bình thường chỉ cần collection CA và key; không cần thêm
`MINT_WARMUP_LEAD_MS` hoặc `MINT_KEEPALIVE_MS`. `MINT_TRIGGER_OFFSET_MS` là độ trễ chủ động sau
`startTime`, mặc định `0`; tăng nó sẽ làm gửi muộn hơn và không có lợi cho FCFS.

### Creator bật public drop bằng transaction

Tool nhận hai ABI chuẩn:

```text
updatePublicDrop(address seaDrop, PublicDrop)
multiConfigure(MultiConfigureStruct)
```

Nó decode `PublicDrop` và danh sách `allowedFeeRecipients` ngay từ raw calldata. Nếu
`restrictFeeRecipients=true` và OpenSea fee recipient được thêm trong cùng `multiConfigure`, tool dùng
ngay dữ liệu đó; không chờ receipt/log và không gọi RPC trong hot path.

- Robinhood: raw transaction đến từ signed Nitro sequencer feed; sau detect gửi thẳng Robinhood
  sequencer.
- Base: adapter nhận raw RLP từ `newFlashblocks`. Endpoint submit mặc định là Base preconf HTTP. Chế
  độ activation cần `MINT_FEED=wss://...` của provider thực sự hỗ trợ Flashblocks. Public WSS được tài
  liệu Base nêu đã trả HTTP 405 từ host benchmark ngày 2026-08-14, nên code không dùng nó làm default
  production.
- Shape: không có default feed tương đương. Hiện hỗ trợ đường `startTime` đã cấu hình; không polling
  block/log rồi gọi đó là low latency.

Nếu cần activation-tx mode trên Base:

```env
MINT_CHAIN=base
MINT_FEED=wss://YOUR_FLASHBLOCKS_AWARE_PROVIDER
MINT_RPC_URL=https://YOUR_BASE_RPC
MINT_SUBMIT_RPC=https://mainnet-preconf.base.org
```

## 4. Guard an toàn

Trước khi ký:

1. chain ID phải đúng `4663`, `8453` hoặc `360`;
2. runtime codehash SeaDrop phải khớp bản canonical đã pin riêng theo chain;
3. collection mặc định phải là proxy OpenSea đã pin và implementation codehash phải đúng;
4. `mintPrice <= --max-price` nếu có hard cap;
5. `walletMinted + quantity <= maxTotalMintableByWallet`;
6. `totalSupply + quantity <= maxSupply`;
7. balance phải đủ `quantity × guardedPrice + gas ceiling` khi broadcast thật;
8. fee recipient phải nằm trong allowlist nếu drop hạn chế.

Transaction gửi `msg.value = quantity × mintPrice` đúng tuyệt đối. SeaDrop kiểm tra equality, thời
gian, wallet limit, supply và fee recipient lại lúc EVM execution. Nếu creator đổi giá, drop hết hạn,
sold out hoặc policy thay đổi trước execution thì transaction revert toàn bộ; nó không mint ở giá mới.

Giới hạn bảo vệ: mint thành công không chứng minh hình ảnh/metadata sẽ có giá trị, creator uy tín hay
NFT có thanh khoản thứ cấp. Tool bảo vệ execution và mức ETH chi ra, không đánh giá nghệ thuật hoặc
lợi nhuận.

Collection tự viết nhưng tương thích SeaDrop mặc định bị reject vì SeaDrop tin callback
`collection.mintSeaDrop(...)` và không tự kiểm ERC-721 balance. Sau khi tự audit code, có thể chủ động
mở đường medium-risk:

```env
MINT_ALLOW_UNKNOWN_COLLECTION=true
```

Override này không bỏ hard price/supply/time/fee guards, nhưng không còn đảm bảo collection dùng
implementation OpenSea đã pin.

## 5. Tối ưu latency theo chain

| Chain | Signal tốt nhất hiện có | Submit | Ordering cần ưu tiên |
|---|---|---|---|
| Robinhood | signed Nitro sequencer feed | direct sequencer | arrival/FCFS |
| Base | Flashblocks provider, khoảng 200 ms batch | preconf HTTP | priority fee + arrival |
| Shape | on-chain `startTime`; provider WSS tùy chọn sau | RPC provider | OP Stack priority fee |

Không ép ba chain vào một flow giả giống nhau. Phần dùng chung chỉ gồm SeaDrop decode, guard, calldata,
nonce template và local secp256k1 signing. Feed, gas policy và endpoint submit tách theo chain.

## 6. Telemetry và benchmark

Mint telemetry mặc định:

```text
logs/open-sniper-mint.jsonl
```

Writer chạy thread riêng; hot path chỉ gọi bounded `try_send`, queue đầy thì bỏ log. Không ghi private
key hoặc signed raw transaction.

Với scheduled mint, v3 telemetry phân biệt rõ:

- `scheduled_deadline->submit-spawn`: CPU/scheduler handoff sau deadline;
- `deadline_lateness_us`: process thực tế thức dậy muộn bao nhiêu so với unix `startTime`;
- `scheduled_deadline->request`: lúc task HTTP thực sự bắt đầu;
- `request_us`: thời gian request → response, không phải inclusion;
- `warmup_us` và health của primary/fallback.

Vì vậy output cũ `signal->send: 0 us` không còn che mất việc process đã trễ hàng trăm mili-giây trước
khi tạo `signal_at`.

Benchmark local:

```bash
cargo run --release --bin open-sniper-mint-bench
```

Fixture là transaction `multiConfigure` thật trên Robinhood Mainnet:

```text
0xa3eb73e2489a45e11cca0e2ef36119cd10bd756ad05ed6ee7242daaed80dc814
```

Kết quả 20.000 vòng trên host phát triển ngày 2026-08-14:

| Case | p50 | p95 | p99 |
|---|---:|---:|---:|
| detect `multiConfigure` thật 1.796 B | 0,895 µs | 0,934 µs | 0,966 µs |
| price + supply guards | 0,016 µs | 0,017 µs | 0,017 µs |
| encode calldata mint 132 B | 0,232 µs | 0,234 µs | 0,245 µs |
| ký EIP-1559 SeaDrop | 25,14 µs | 27,91 µs | 35,94 µs |
| toàn bộ signal → signed | 26,31 µs | 29,05 µs | 37,08 µs |

Như vậy decode/guard không phải nút thắt; network và sequencer ordering lớn hơn nhiều. Số này không
bao gồm transit mạng và không phải cam kết inclusion.

Benchmark trực tiếp connection submit (chỉ gửi raw payload rỗng để endpoint trả lỗi; không broadcast
transaction hợp lệ):

```bash
cargo run --release --bin open-sniper-submit-bench -- 20
```

Nó tách `cold DNS+TCP+TLS+HTTP` khỏi phân phối response của connection đã warm. Kết quả phụ thuộc đúng
host/region đang chạy, nên phải chạy lại trên EC2 production.

Lần chạy v0.3.1 trên host phát triển hiện tại, 20 warm probes:

| Case | min | p50 | p95 | p99 | mean |
|---|---:|---:|---:|---:|---:|
| cold DNS+TCP+TLS+HTTP | 3.877,59 ms | — | — | — | — |
| warm response | 245,71 ms | 246,15 ms | 249,05 ms | 249,05 ms | 247,26 ms |

Cold 3,88 giây giải thích vì sao warm ở T−750 ms trước đây không đủ. Default T−5 giây có khoảng đệm
lớn hơn lần đo này, còn keepalive giúp các lần chạy bình thường không phải cold. Đây vẫn là latency
host hiện tại; không dùng nó để dự đoán RTT của EC2 `us-east-2`.

## 7. Hai mint Robinhood thật và lỗi scheduler đã tìm thấy

Hai giao dịch ngày 2026-08-14 xác nhận ABI, exact on-chain price, signing, direct submission và receipt
đều đúng, nhưng cũng chỉ ra v0.3.0 warm quá sát deadline:

| Collection/tx | Deadline trễ | Request → response | Inclusion |
|---|---:|---:|---|
| paid `0x5aa268…4850` | 664 ms | 359,664 ms | block `0x227ab5b`, tx index 11, token ID 1 |
| free `0xc8a944…bd67` | 325 ms | 368,741 ms | block `0x227800c`, token ID 328 |

Ở free mint, block đầu tiên có 109 giao dịch cùng collection, tất cả mint quantity 3, tạo ID 1–327;
giao dịch của tool vào sau 5 L2 block. CPU encode/sign chỉ 129 µs, nên ID 328 không do Rust math/sign
chậm. Log thời gian và đo mạng xác nhận v0.3.0 sleep tới T−750 ms rồi await một cold connection mất
khoảng 1,075 giây; chính nó làm lỡ deadline 325 ms.

v0.3.1 loại bỏ await này khỏi deadline, thêm keepalive/T−5 warm và test deterministic
`slow_warmup_never_blocks_submission_deadline`. Đây là sửa đúng nguyên nhân đã quan sát; cần một public
mint cạnh tranh mới để đo inclusion end-to-end sau sửa, vì unit test/invalid probe không thể giả làm
sequencer ordering thật.

Live feed benchmark Base chỉ chạy khi có WSS provider tương thích:

```bash
BASE_FLASHBLOCKS_WSS=wss://... \
  cargo run --release --bin open-sniper-mint-feed-bench -- 20
```

## 8. Ba dry-run mainnet đã xác nhận

Ngày 2026-08-14, cùng binary đã preload/decode/sign nhưng không broadcast thành công:

- Robinhood: `0x06687c1766e7d636343b164de77d48b7bb407b3c`, restricted fee recipient, giá
  `0,000025 ETH`, supply `10/500`;
- Base: `0xc22c36c6bb11a2dd311ca0ae9d84d9930749c46a`, free mint, supply `877/2222`;
- Shape: `0x13d73f887a00867725f8524fc4d514a75a142b2e`, giá `0,006 ETH`, supply `39/333`.

Đây là kiểm tra encoding/state thực, không phải mint thành công và không broadcast tiền thật.
