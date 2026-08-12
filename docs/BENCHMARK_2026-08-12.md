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
| feed JSON + base64 + Nitro/RLP | 3,12 µs | 3,25 µs | 4,44 µs | 5,07 µs | 3,45 µs |
| raw transaction RLP decode | 2,09 µs | 2,11 µs | 3,00 µs | 3,15 µs | 2,22 µs |
| atomic multicall launch detection | 14,10 µs | 14,54 µs | 18,09 µs | 39,88 µs | 15,80 µs |
| split initialize → add detection | 15,54 µs | 15,91 µs | 19,66 µs | 41,62 µs | 17,12 µs |
| replay launch YARD thật + reject | 21,71 µs | 22,55 µs | 27,72 µs | 38,12 µs | 23,66 µs |
| V4 exact-input math | 11,13 µs | 11,51 µs | 13,18 µs | 19,61 µs | 12,18 µs |
| full risk, không sell probe | 23,69 µs | 24,18 µs | 28,64 µs | 55,70 µs | 25,93 µs |
| full risk, có sell probe | 45,87 µs | 47,37 µs | 58,85 µs | 100,89 µs | 50,63 µs |
| telemetry bounded `try_send` | 47 ns | 50 ns | 67 ns | 140 ns | 53 ns |
| executor encode + sign, data rỗng | 27,00 µs | 27,45 µs | 32,53 µs | 57,55 µs | 28,67 µs |
| encode + sign, BUY/SELL data 32 B | 27,46 µs | 27,86 µs | 33,01 µs | 48,67 µs | 28,91 µs |
| encode + sign, BUY/SELL data 128 B | 28,18 µs | 28,61 µs | 35,01 µs | 58,15 µs | 30,23 µs |
| encode + sign, BUY/SELL data 512 B | 30,53 µs | 30,92 µs | 36,50 µs | 58,38 µs | 32,11 µs |
| full risk + sign, không probe | 53,16 µs | 54,96 µs | 67,52 µs | 103,90 µs | 58,08 µs |
| full risk + sign, có probe | 78,26 µs | 80,45 µs | 100,54 µs | 156,70 µs | 85,22 µs |
| raw decode → detect → simulate → sign | 58,60 µs | 60,30 µs | 71,47 µs | 103,63 µs | 63,15 µs |

Parse hex `hookData` 128 B được đo riêng: p50 `0,295 µs`, p99 `0,343 µs`; thao tác này chỉ chạy lúc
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
| signed feed: verify signer + JSON/base64/Nitro/RLP, 425 tx | 111,11 µs | 169,65 µs | 279,16 µs | 279,16 µs | 182,10 µs |
| public RPC warm `eth_blockNumber` RTT | 230,63 ms | 237,82 ms | 239,59 ms | 239,59 ms | 237,11 ms |
| sequencer warm submission-probe RTT | 258,17 ms | 260,77 ms | 261,30 ms | 261,30 ms | 260,70 ms |

Feed decode tính từ lúc WebSocket frame đã tới process, không gồm thời gian truyền trước đó. RPC
dùng lại một reqwest connection; request warm-up đầu tiên bị loại. Submission probe gọi
`eth_sendRawTransaction` với bytes rỗng và yêu cầu endpoint reject, vì vậy không thể broadcast; nó
đo error-response RTT chứ không chứng minh latency accept transaction hợp lệ.

## 3. Kết luận có ích cho vận hành

- Nút thắt trên máy này là vị trí mạng: khoảng `260,77 ms` p50 tới public sequencer endpoint, lớn
  hơn toàn bộ CPU decision+probe+sign (`80,45 µs`) khoảng 3.200 lần. Production nên đặt host gần
  sequencer/endpoint chuyên dụng và đo lại chính region đó.
- Telemetry bounded `try_send` chỉ tốn `50 ns` p50/`140 ns` p99 ở caller. Serialize, file I/O,
  flush và rotation chạy trên OS thread riêng; queue đầy sẽ drop thay vì chờ. Live code spawn
  submission trước cả telemetry enqueue lẫn console output.
- Không cần tự tìm `hookData` trong hot path. Preload 128 B chỉ tốn `0,295 µs`; mang 128 B qua ký
  tăng khoảng `1,16 µs` p50 so với rỗng. Correctness của data/hook simulator mới là vấn đề.
- Sell probe tăng khoảng `25,49 µs` p50 ở full risk+sign. Mức này rất nhỏ so với RTT và đổi lại kiểm
  tra buy→sell nguyên tử; strict default tiếp tục bật.
- p99 detection/risk cao hơn p50 cho thấy scheduling/cache jitter có thật. Khi chạy production cần
  pin CPU/giảm noisy neighbor và benchmark lại trên đúng binary/host.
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
