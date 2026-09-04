# Benchmark hot path — 2026-08-12

Lệnh:

```bash
./target/release/open-sniper-bench 20000
```

Môi trường đo: Rust 1.95.0, release profile (`lto=thin`, `codegen-units=1`), Linux WSL2 x86_64,
Intel Core i7-14700KF. Mỗi case warm-up 2.000 vòng và đo 20.000 vòng. Thời gian gọi `Instant` nằm
trong sample.

## 1. CPU hot path — 20.000 vòng

| Case | min | p50 | p95 | p99 | mean |
|---|---:|---:|---:|---:|---:|
| feed JSON + base64 + Nitro/RLP | 3,21 µs | 3,28 µs | 3,38 µs | 4,29 µs | 3,50 µs |
| raw transaction RLP decode | 2,11 µs | 2,14 µs | 2,24 µs | 2,92 µs | 2,20 µs |
| atomic multicall launch detection | 14,37 µs | 14,71 µs | 17,27 µs | 39,88 µs | 15,84 µs |
| split initialize → add detection | 15,72 µs | 16,10 µs | 24,10 µs | 45,98 µs | 17,64 µs |
| PositionManager trong wrapper | 14,99 µs | 15,41 µs | 18,40 µs | 41,09 µs | 16,92 µs |
| replay launch YARD thật + reject | 22,23 µs | 22,65 µs | 25,68 µs | 40,89 µs | 23,69 µs |
| Pons graduation reconstruction | 21,18 µs | 21,61 µs | 28,26 µs | 48,66 µs | 22,98 µs |
| V4 exact-input math | 11,43 µs | 11,67 µs | 12,32 µs | 22,37 µs | 12,49 µs |
| full risk, không sell probe | 23,87 µs | 24,61 µs | 29,16 µs | 50,57 µs | 26,24 µs |
| full risk, có sell probe | 46,46 µs | 48,08 µs | 58,13 µs | 97,61 µs | 50,85 µs |
| Pons risk + hook fee | 82,02 µs | 83,67 µs | 104,02 µs | 273,45 µs | 89,74 µs |
| non-swap hook accept | 47,15 µs | 48,03 µs | 57,26 µs | 83,97 µs | 50,34 µs |
| unknown swap hook reject | 21 ns | 23 ns | 24 ns | 24 ns | 22 ns |
| thin liquidity reject | 1,32 µs | 1,37 µs | 1,43 µs | 1,76 µs | 1,46 µs |
| telemetry bounded `try_send` | 48 ns | 51 ns | 151 ns | 246 ns | 73 ns |
| executor encode + sign, data rỗng | 26,97 µs | 27,40 µs | 32,43 µs | 46,23 µs | 28,31 µs |
| encode + sign, BUY/SELL data 32 B | 27,26 µs | 27,69 µs | 32,36 µs | 44,24 µs | 28,48 µs |
| encode + sign, BUY/SELL data 128 B | 28,08 µs | 28,56 µs | 33,63 µs | 47,38 µs | 29,59 µs |
| encode + sign, BUY/SELL data 512 B | 30,37 µs | 30,82 µs | 36,12 µs | 49,19 µs | 31,80 µs |
| full risk + sign, không probe | 53,97 µs | 54,86 µs | 67,58 µs | 112,06 µs | 58,36 µs |
| full risk + sign, có probe | 77,16 µs | 80,21 µs | 98,82 µs | 147,87 µs | 85,29 µs |
| Pons risk + sign | 114,77 µs | 120,86 µs | 150,99 µs | 210,59 µs | 127,26 µs |
| Pons reconstruct + risk + sign | 137,57 µs | 144,31 µs | 182,62 µs | 257,46 µs | 152,32 µs |
| raw decode → detect → simulate → sign | 58,80 µs | 60,46 µs | 77,29 µs | 124,28 µs | 64,40 µs |

Parse hex `hookData` 128 B được đo riêng: p50 `0,274 µs`, p99 `0,309 µs`; thao tác này chỉ chạy lúc
startup. Fixture chính là EIP-1559 `PositionManager.multicall` synthetic, một position; benchmark
cũng replay raw launch YARD lịch sử. Signing key synthetic, không có private key thật và không
broadcast. Case split chạy đủ cả hai lần inspect: cache initialize rồi lookup/remove PoolId khi add
liquidity. Nó chỉ hơn atomic multicall `1,34 µs` p50; initialize xảy ra trước add-liquidity nên phần
chi phí này không nằm toàn bộ trong signal→send sau khi liquidity được phát hiện.

## 2. Feed ký thật và network RTT — 20 mẫu

Lệnh:

```bash
./target/release/open-sniper-feed-bench 20
```

| Case thật | min | p50 | p95 | p99 | mean |
|---|---:|---:|---:|---:|---:|
| signed feed: verify signer + JSON/base64/Nitro/RLP, 1.299 tx | 161,66 µs | 232,77 µs | 420,97 µs | 420,97 µs | 254,13 µs |
| public RPC warm `eth_blockNumber` RTT | 236,86 ms | 239,78 ms | 255,78 ms | 255,78 ms | 242,86 ms |
| sequencer warm submission-probe RTT | 240,84 ms | 241,74 ms | 251,07 ms | 251,07 ms | 243,24 ms |

Feed decode tính từ lúc WebSocket frame đã tới process, không gồm thời gian truyền trước đó. RPC
dùng lại một reqwest connection; request warm-up đầu tiên bị loại. Submission probe gọi
`eth_sendRawTransaction` với bytes rỗng và yêu cầu endpoint reject, vì vậy không thể broadcast; nó
đo error-response RTT chứ không chứng minh latency accept transaction hợp lệ.

## 3. Kết luận có ích cho vận hành

- Nút thắt trên máy này là vị trí mạng: khoảng `241,74 ms` p50 tới public sequencer endpoint, lớn
  hơn toàn bộ Pons reconstruct+risk+probe+sign (`144,31 µs`) khoảng 1.675 lần. Production nên đặt host gần
  sequencer/endpoint chuyên dụng và đo lại chính region đó.
- Telemetry bounded `try_send` chỉ tốn `51 ns` p50/`246 ns` p99 ở caller. Serialize, file I/O,
  flush và rotation chạy trên OS thread riêng; queue đầy sẽ drop thay vì chờ. Live code spawn
  submission trước cả telemetry enqueue lẫn console output.
- Không cần tự tìm `hookData` trong hot path. Preload 128 B chỉ tốn `0,274 µs`; mang 128 B qua ký
  tăng khoảng `1,16 µs` p50 so với rỗng. Correctness của data/hook simulator mới là vấn đề.
- Sell probe tăng khoảng `25,35 µs` p50 ở full risk+sign. Mức này rất nhỏ so với RTT và đổi lại kiểm
  tra buy→sell nguyên tử; default tiếp tục bật.
- p99 detection/risk cao hơn p50 cho thấy scheduling/cache jitter có thật. Khi chạy production cần
  pin CPU/giảm noisy neighbor và benchmark lại trên đúng binary/host.
- Case Pons dùng số thật của một graduation native 4,2 ETH, `BUY_AMOUNT=0,10 ETH`, stress depth 2×,
  hook output fee 1% và sell probe 0,5%. Vì vậy `144,31 µs` p50 là case production hữu ích hơn
  microbenchmark pool synthetic. p99 vẫn dưới `0,3 ms` trên host này.
- Wrapper scan chỉ thêm khoảng `0,70 µs` p50 so với top-level multicall, trong khi mở rộng được các
  smart-account `execute(...)` có mang nguyên calldata PositionManager.
- Unknown swap hook reject ở `23 ns` p50 và thin-liquidity reject ở `1,37 µs`: fail-fast không làm
  nghẽn pipeline. Non-swap hook accept có chi phí gần như zero-hook vì chạy cùng V4 simulator.
- Stress depth 5× đã được thử nhưng reject chính graduation 4,2 ETH hợp lệ do 0,5 ETH đẩy giá quá
  hard limit 10%. Default 2× là cân bằng coverage/rủi ro; direct pool vẫn không chứng minh seed price
  ban đầu là fair.
- Số này không phải cam kết signal→sequencer. Chưa có broadcast thật nên không đo được
  `send_started_at → sequencer accepted`; không được cộng/trừ các case chồng lặp để giả thành con số
  end-to-end.

## 4. Fork YARD thực tế

`SimulateYard.s.sol` chạy thành công ở latest Robinhood fork, không broadcast: buy 0,10 ETH, probe
0,5%, hard sqrt-price limit và min 40.000 YARD. Snapshot lần này net spend
`0,099520759781486807 ETH`, nhận `47.232,363116590110994215 YARD`. Đây là kết quả EVM execution
thực trên fork của direct native/YARD zero-hook pool, không phải CPU microbenchmark và không phải
khuyến nghị mua.

YARD có `999.999.990` token supply. Tại đúng snapshot trace:

- spot trước giao dịch tương đương FDV khoảng `2.056,78 ETH`;
- spot sau main buy tương đương FDV khoảng `2.068,06 ETH`;
- all-in average acquisition price (`netSpend / actualReceived`) tương đương FDV khoảng
  `2.107,05 ETH`, cao hơn spot vì gồm fee và loss của atomic sell probe.

Nếu quy đổi tham khảo với ETH/USD `1.624,95 USD` tại lúc kiểm tra thì ba mức xấp xỉ lần lượt
`3,342 triệu`, `3,360 triệu` và `3,424 triệu USD`. Đây không phải market cap lịch sử tại launch;
fork chạy trên state `latest`, sau khi pool đã có thêm liquidity/activity.

## 5. Fork Pons V2 thực tế

`SimulatePons.s.sol` chạy thành công trên latest Robinhood fork với token Pons native
`0xc8af2c...c00d`, pool fee 0, tick spacing 200 và verified nonzero return-delta hook
`0xE5e702...e044`. Không broadcast; executor được deploy tạm trong fork.

```bash
cd contracts
forge script script/SimulatePons.s.sol:SimulatePons \
  --fork-url https://rpc.mainnet.chain.robinhood.com -vvvv
```

Case mua 0,01 ETH, probe 0,5%, empty BUY/SELL hookData và hook codehash. Trace trước lần tinh gọn dùng
`300.341 gas` cho `snipe`, net
spend `0,009950994976082114 ETH`, main nhận
`7.968.559,718026296350774104 token`. Output này chỉ chứng minh callback/return-delta fee,
sell-probe và settlement chạy được trên state fork; `minAmountOut=1` và hard
limit rộng được dùng riêng cho integration test, không phải policy mua production.

## 6. OpenSea SeaDrop public mint — bổ sung 2026-08-14

Lệnh:

```bash
./target/release/open-sniper-mint-bench
```

Fixture là calldata `multiConfigure` thật 1.796 B trên Robinhood Mainnet, transaction
`0xa3eb73e2489a45e11cca0e2ef36119cd10bd756ad05ed6ee7242daaed80dc814`. Nó chứa public price,
start/end, restricted fee-recipient policy và OpenSea fee recipient trong cùng transaction.

| Case, 20.000 vòng | min | p50 | p95 | p99 | mean |
|---|---:|---:|---:|---:|---:|
| detect `multiConfigure` thật | 0,887 µs | 0,895 µs | 0,934 µs | 0,966 µs | 0,953 µs |
| hard-price + wallet/supply guards | 0,014 µs | 0,016 µs | 0,017 µs | 0,017 µs | 0,016 µs |
| encode `mintPublic` 132 B | 0,229 µs | 0,232 µs | 0,234 µs | 0,245 µs | 0,233 µs |
| local EIP-1559 signing | 24,74 µs | 25,14 µs | 27,91 µs | 35,94 µs | 25,63 µs |
| full activation signal → signed | 25,87 µs | 26,31 µs | 29,05 µs | 37,08 µs | 26,83 µs |

Kết luận: decode SeaDrop + guard chỉ khoảng `1,1 µs`; ký chiếm phần lớn CPU, nhưng full local path
vẫn `26,31 µs` p50. Robinhood network RTT cũ khoảng `241,74 ms` p50 nên vị trí host/đường mạng vẫn
quan trọng hơn CPU khoảng 9.200 lần. Không có RPC trong path activation→sign→submit.

Binary cũng đã dry-run state thật trên Robinhood, Base và Shape. Không broadcast. Base public
Flashblocks WSS documented endpoint trả HTTP 405 từ host này; vì vậy activation feed benchmark yêu
cầu `BASE_FLASHBLOCKS_WSS` của provider tương thích, còn scheduled `startTime` và preconf HTTP submit
vẫn hoạt động với default.

### Scheduled mint: bằng chứng từ hai giao dịch thật

| Giao dịch Robinhood | encode+sign | trễ so với startTime | request→response | kết quả |
|---|---:|---:|---:|---|
| `0x5aa268…4850` paid | 158 µs | 664 ms | 359,664 ms | ID 1, tx index 11 |
| `0xc8a944…bd67` free | 129 µs | 325 ms | 368,741 ms | ID 328, chậm 5 L2 block |

Free mint có 109 bot transaction cùng collection trong block đầu, mỗi transaction mint 3 NFT, tạo
ID 1–327. Phân tích telemetry + network chỉ ra scheduler v0.3.0 await cold warm-up ở T−750 ms; cold
DNS/TCP/TLS lâu hơn cửa sổ này nên làm request thật đi muộn. v0.3.1 chuyển warm-up sang T−5 giây,
keepalive 30 giây và không bao giờ await warm-up tại deadline. Test paused-clock chứng minh warm-up
10 giây vẫn không làm deadline 5 giây trượt. Test này xác nhận invariant scheduler, không thay thế
live inclusion benchmark.

Đo connection trên đúng server production bằng:

```bash
cargo run --release --bin open-sniper-submit-bench -- 20
```

Benchmark dùng invalid raw payload, không broadcast transaction hợp lệ, và báo riêng cold handshake
với warm response distribution.

### Rerun v0.3.1 sau cải tiến

Trên cùng host phát triển ngày 2026-08-14:

| Case | p50 | p95 | p99 |
|---|---:|---:|---:|
| SeaDrop full activation→signed, 20.000 vòng | 26,28 µs | 30,88 µs | 44,54 µs |
| V4 decode→detect→signed, 20.000 vòng | 61,02 µs | 72,86 µs | 116,80 µs |
| signed Nitro feed decode, 20 live blocks/152 tx | 141,91 µs | 187,36 µs | 187,36 µs |
| warm sequencer invalid-submit response, feed bench | 247,91 ms | 251,17 ms | 251,17 ms |
| warm sequencer response, 20-request connection bench | 246,15 ms | 249,05 ms | 249,05 ms |

Cold connection đầu tiên của connection benchmark là `3.877,59 ms`; điều này trực tiếp xác nhận
T−750 ms không đủ trên host này và T−5 giây là default hợp lý hơn. Hai benchmark warm độc lập hội tụ
quanh 246–248 ms, còn toàn bộ local SeaDrop path chỉ 26,28 µs p50. Nút thắt hiện tại là placement và
network, không phải decode/guard/sign.
