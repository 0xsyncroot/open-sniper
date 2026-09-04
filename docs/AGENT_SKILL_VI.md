# Tích hợp Open Sniper cho OpenClaw và agent

Repository có skill tại:

```text
skills/open-sniper/SKILL.md
```

Skill hướng dẫn agent vận hành binary đã build. Skill không chứa private key, không thay thế binary và
không tự cung cấp quyền chạy shell/network cho agent.

## 1. Cài vào OpenClaw

Nếu repository chính là OpenClaw workspace, OpenClaw tự nhận `<workspace>/skills/open-sniper` ở session
mới. Nếu workspace nằm nơi khác, chạy từ root repository:

```bash
openclaw skills install ./skills/open-sniper
openclaw skills list
```

Muốn dùng chung cho mọi agent trên máy:

```bash
openclaw skills install ./skills/open-sniper --global
```

OpenClaw ưu tiên skill theo thứ tự workspace, project-agent, personal-agent, managed/global, bundled,
rồi extra directories. Nếu có một skill khác cùng tên, kiểm tra `openclaw skills list` để bảo đảm bản
`open-sniper` mong muốn đang được nạp.

## 2. Chuẩn bị binary

Máy production nên cài binary portable từ GitHub Release theo [README](../README.md), sau đó agent
dùng `open-sniper` trong `PATH`. Không build trong cửa sổ launch/mint cần bắt.

Nếu developer chủ động chạy từ source, build trước:

```bash
make build
```

Agent tìm binary theo thứ tự:

1. `OPEN_SNIPER_BIN`;
2. `open-sniper` trong `PATH`;
3. `./target/release/open-sniper` khi agent đang ở root repository.

Kiểm tra/cập nhật bản cài không cần private key:

```bash
open-sniper upgrade --check
open-sniper upgrade
```

Agent chỉ được thực hiện upgrade khi operator yêu cầu rõ và không có phiên snip/mint đang chạy.

Nên cấu hình đường dẫn tuyệt đối trên server:

```text
OPEN_SNIPER_BIN=/opt/open-sniper/open-sniper
```

Đây là biến dành cho skill/agent chọn binary; nó không phải secret.

## 3. Cấp key mà không đưa key cho agent

Không gửi private key trong prompt và không dùng `--private-key 0x...`. Operator hoặc secret manager
phải tạo file key ngoài phiên chat, tốt nhất trong tmpfs như `/run/secrets` hoặc systemd credential.

Yêu cầu của binary:

- regular file;
- không phải symlink;
- không lớn hơn 1 KiB;
- quyền `0600` trên Linux.

Chỉ cấp cho agent đường dẫn không bí mật:

```text
OPEN_SNIPER_KEY_FILE=/run/secrets/open-sniper.key
```

Skill sẽ chuyển nó thành:

```text
--private-key-file /run/secrets/open-sniper.key
```

Nếu không có key-file, binary vẫn hỗ trợ `PRIVATE_KEY` đã được inject sẵn từ environment hoặc `.env`.
Không nên để agent tự tạo biến này từ nội dung chat.

Key-file giúp tránh key xuất hiện trong prompt, argv, process list và log. Nó không chống được một
agent độc hại có quyền đọc filesystem dưới cùng OS user. Muốn cách ly mạnh hơn, chạy Open Sniper bằng
service account/systemd service riêng và chỉ cho agent quyền kích hoạt/quan sát service.

## 4. Giá trị agent được phép biết

Các giá trị sau là public và có thể truyền qua prompt/config:

```text
BUY_AMOUNT_ETH=0.10
EXECUTOR_ADDRESS=0x723065f4303afE81eb8Ae9F5A87EF262a2fd7585
OPEN_SNIPER_BIN=/opt/open-sniper/open-sniper
OPEN_SNIPER_KEY_FILE=/run/secrets/open-sniper.key
```

`KNOWN_TOKEN_CODEHASHES` không cần cấu hình. Nhánh V4 tự derive PoolKey, hook, fee, tick spacing và
swap direction từ transaction launch/add liquidity. Nhánh OpenSea không dùng executor.

## 5. Prompt mẫu cho agent

Chỉ kiểm tra cấu hình, không giao dịch:

```text
Dùng $open-sniper kiểm tra setup Robinhood V4 với buy amount 0.10 ETH,
executor `0x723065f4303afE81eb8Ae9F5A87EF262a2fd7585`, key đã provision tại
OPEN_SNIPER_KEY_FILE. Không broadcast.
```

Chờ V4 launch nhưng không broadcast:

```text
Dùng $open-sniper dry-run token 0x... trên Robinhood, buy amount 0.10 ETH,
executor `0x723065f4303afE81eb8Ae9F5A87EF262a2fd7585`. Báo pool, hook, kết quả risk và
timing; không broadcast.
```

Cho phép mua thật phải nói rõ `LIVE`:

```text
Dùng $open-sniper chạy LIVE V4 snipe token 0x... trên Robinhood,
maximum spend 0.10 ETH, executor `0x723065f4303afE81eb8Ae9F5A87EF262a2fd7585`. Theo dõi đến
receipt và không tự retry.
```

OpenSea dry-run:

```text
Dùng $open-sniper dry-run mint collection 0x... trên Base, quantity 1,
hard max price 0.01 ETH mỗi NFT. Không broadcast.
```

OpenSea live:

```text
Dùng $open-sniper chạy LIVE mint collection 0x... trên Robinhood,
quantity 1, hard max price 0.01 ETH mỗi NFT. Theo dõi đến receipt và không tự retry.
```

Nếu prompt chỉ nói “kiểm tra”, “test”, “giả lập” hoặc không ghi rõ live, skill bắt buộc chọn setup hoặc
dry-run. Trước live, agent phải tóm tắt action, chain, target, maximum spend/price, quantity và executor
nhưng không được in key hay signed raw transaction.

## 6. Cách agent xử lý kết quả

- `WAITING`: process đang lắng nghe; giữ đúng process đó, không mở bản thứ hai.
- `REJECTED`: báo nguyên nhân ngắn gọn, không tự hạ safety policy.
- `SUBMITTED`: báo tx hash là pending, chưa gọi là thành công.
- `CONFIRMED`: báo receipt/block/gas và kết quả nhận được.
- `REVERTED`: báo revert; không tự đổi nonce hoặc gửi lại.
- `ERROR`: báo command đã redacted, lỗi và có/không có transaction được submit.

Với scheduled mint, agent phải báo riêng `deadline lateness`, `deadline->request` và
`request->response`; không gọi toàn bộ `request->response` là “thời gian gửi” hoặc “thời gian
inclusion”. Keepalive và T−5 warm-up là tự động, agent không tự đổi các advanced env này nếu người dùng
không yêu cầu benchmark/tuning.

Telemetry nằm ở `logs/open-sniper.jsonl` và có thể dùng để chẩn đoán/tối ưu. Không suy ra giao dịch đã
fill chỉ từ telemetry nếu chưa có receipt xác nhận.

## 7. Cập nhật skill

Source chuẩn của skill là thư mục `skills/open-sniper` trong repository. Khi binary thay đổi CLI hoặc
safety policy, cập nhật `SKILL.md` cùng lượt và chạy validator trước khi phát hành. OpenClaw local/Git
installs không tự theo dõi thay đổi như package registry; cần cài lại hoặc dùng trực tiếp workspace
skill từ repository.

Tài liệu OpenClaw chính thức:

- https://docs.openclaw.ai/tools/skills
- https://docs.openclaw.ai/cli/skills
