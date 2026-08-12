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
| feed JSON + base64 + Nitro/RLP | 3,10 µs | 3,16 µs | 4,13 µs | 5,38 µs | 3,45 µs |
| raw transaction RLP decode | 2,07 µs | 2,10 µs | 2,20 µs | 2,79 µs | 2,23 µs |
| atomic multicall launch detection | 14,24 µs | 14,51 µs | 16,80 µs | 39,02 µs | 15,47 µs |
| split initialize → add detection | 15,48 µs | 15,85 µs | 20,01 µs | 39,94 µs | 16,90 µs |
| replay launch YARD thật + reject | 21,72 µs | 22,10 µs | 25,32 µs | 40,52 µs | 23,20 µs |
| V4 exact-input math | 11,19 µs | 11,47 µs | 13,10 µs | 31,64 µs | 12,40 µs |
| full risk, không sell probe | 23,34 µs | 24,14 µs | 30,82 µs | 55,94 µs | 25,74 µs |
| full risk, có sell probe | 46,41 µs | 47,24 µs | 58,98 µs | 107,61 µs | 50,83 µs |
| executor encode + sign, data rỗng | 26,51 µs | 26,91 µs | 31,60 µs | 47,40 µs | 27,97 µs |
| encode + sign, BUY/SELL data 32 B | 26,52 µs | 27,27 µs | 32,41 µs | 49,32 µs | 28,43 µs |
| encode + sign, BUY/SELL data 128 B | 27,16 µs | 27,95 µs | 33,67 µs | 54,35 µs | 29,35 µs |
| encode + sign, BUY/SELL data 512 B | 29,88 µs | 30,41 µs | 36,60 µs | 61,33 µs | 32,15 µs |
| full risk + sign, không probe | 51,73 µs | 52,51 µs | 64,28 µs | 99,56 µs | 55,52 µs |
| full risk + sign, có probe | 74,27 µs | 76,46 µs | 94,45 µs | 141,19 µs | 80,65 µs |
| raw decode → detect → simulate → sign | 57,44 µs | 58,32 µs | 72,32 µs | 110,67 µs | 61,60 µs |

Parse hex `hookData` 128 B được đo riêng: p50 `0,293 µs`, p99 `0,312 µs`; thao tác này chỉ chạy lúc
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
  hơn toàn bộ CPU decision+probe+sign (`76,46 µs`) khoảng 3.400 lần. Production nên đặt host gần
  sequencer/endpoint chuyên dụng và đo lại chính region đó.
- Không cần tự tìm `hookData` trong hot path. Preload 128 B chỉ tốn `0,293 µs`; mang 128 B qua ký
  tăng khoảng `1,04 µs` p50 so với rỗng. Correctness của data/hook simulator mới là vấn đề.
- Sell probe tăng khoảng `23,95 µs` p50 ở full risk+sign. Mức này rất nhỏ so với RTT và đổi lại kiểm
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
