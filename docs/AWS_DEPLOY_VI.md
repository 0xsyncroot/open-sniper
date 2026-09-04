# Triển khai Open Sniper trên AWS

## Region

Endpoint `sequencer.mainnet.chain.robinhood.com` hiện resolve tới các IP EC2 thuộc
`us-east-2` (Ohio), ví dụ `3.136.74.196`, `3.141.111.43`, `3.142.9.34`. CNAME cũng chứa
`ue2v1`. AWS công bố `us-east-2` là region Ohio.

Đo TCP/443 ngày 2026-08-12 bằng Globalping từ probe chạy trên AWS:

| Region | Vị trí probe | TCP RTT trung bình | min–max |
|---|---|---:|---:|
| `us-east-2` | Columbus, Ohio | 1,13 ms | 0,97–1,32 ms |
| `us-east-1` | Ashburn, Virginia | 13,77 ms | 11,67–15,42 ms |
| `us-west-2` | Boardman, Oregon | 46,81 ms | 46,58–47,08 ms |
| `eu-central-1` | Frankfurt | 94,21 ms | 93,39–96,37 ms |
| `ap-southeast-1` | Singapore | 222,70 ms | 219,20–226,00 ms |

Cold HTTPS GET tới endpoint lần lượt mất khoảng 15 ms tại Ohio, 53 ms tại Virginia và 160 ms tại
Oregon. Đây không phải latency `eth_sendRawTransaction` hợp lệ; TCP RTT là chỉ báo phù hợp hơn cho
kết nối HTTP/TLS đã warm của Open Sniper.

Chọn `us-east-2`. Không chọn Availability Zone chỉ theo tên `2a/2b/2c`, vì mapping AZ khác nhau theo
AWS account và endpoint có nhiều IP. Nên tạo một instance thử trong từng AZ ID, chạy
`open-sniper-feed-bench 100` vài lần rồi giữ instance có p50/p99 tốt nhất.

## EC2

Khởi đầu hợp lý:

- Ubuntu 24.04 x86_64;
- `c7i.large` hoặc `c7a.large`, không dùng T-series burstable;
- public IPv4 trực tiếp để tránh thêm NAT Gateway hop/jitter;
- ENA mặc định, outbound TCP 443;
- quản trị bằng AWS Systems Manager, không cần mở SSH public;
- chạy binary local bằng systemd, không chạy trực tiếp từ S3/EFS;
- nếu benchmark production, pin hot process/task vào CPU và tránh chạy build trên cùng instance.

Cho service user quyền ghi telemetry trên local EBS, không ghi hot log lên EFS/S3:

```bash
sudo install -d -o open-sniper -g open-sniper -m 0700 /var/log/open-sniper
```

Và đặt một lần trong `.env`:

```env
TELEMETRY_FILE=/var/log/open-sniper/open-sniper.jsonl
```

Writer nền tự đặt file `0600`, buffer/rotate local; việc ship file sang CloudWatch/S3 nếu cần phải
chạy ở agent/process khác để không chen vào hot task.

Sau khi launch instance, phải chạy benchmark lại tại chính host đó. Kết quả từ probe bên ngoài chỉ
dùng để chọn region ban đầu.

```bash
cargo run --release --bin open-sniper-submit-bench -- 20
```

Scheduled mint tự keepalive mỗi 30 giây và warm endpoint ở T−5 giây. Điều này loại cold connection
khỏi deadline trong điều kiện bình thường, nhưng không thay thế việc đặt host ở `us-east-2`: keepalive
không giảm propagation/FCFS latency giữa host và sequencer.

## Lưu source và build ở đâu

Khuyến nghị:

1. Source ở private GitHub repository.
2. CI build trên Ubuntu x86_64 tương thích với EC2 production.
3. Binary release + SHA-256 được upload vào private S3 bucket có versioning tại `us-east-2`.
4. EC2 dùng instance role chỉ có `s3:GetObject` để pull artifact; không đặt AWS access key trên máy.

S3 phù hợp hơn ECR cho bản CLI này vì đây là một binary nhỏ, không cần container orchestration. Docker/ECR
chỉ nên dùng nếu hệ thống vận hành của bạn đã chuẩn hóa container. Không đóng `.env`, private key
hoặc executor owner secret vào binary/tar/image.

Ví dụ publish thủ công:

```bash
make build
sha256sum target/release/open-sniper > open-sniper.sha256

aws s3 cp target/release/open-sniper \
  s3://YOUR_PRIVATE_BUCKET/releases/VERSION/open-sniper \
  --region us-east-2
aws s3 cp open-sniper.sha256 \
  s3://YOUR_PRIVATE_BUCKET/releases/VERSION/open-sniper.sha256 \
  --region us-east-2
```

Trên EC2:

```bash
sudo install -d -m 0755 /opt/open-sniper/bin
aws s3 cp s3://YOUR_PRIVATE_BUCKET/releases/VERSION/open-sniper /tmp/open-sniper \
  --region us-east-2
aws s3 cp s3://YOUR_PRIVATE_BUCKET/releases/VERSION/open-sniper.sha256 /tmp/open-sniper.sha256 \
  --region us-east-2

cd /tmp
sha256sum --check open-sniper.sha256
sudo install -m 0755 open-sniper /opt/open-sniper/bin/open-sniper
```

Private key nên được lấy từ Secrets Manager hoặc một file root-only trên encrypted EBS tại lúc
service startup. Việc lấy secret xảy ra trước khi chờ feed nên không ảnh hưởng hot path. Không đưa
private key vào GitHub, S3 artifact, AMI, user-data hoặc systemd journal.

## Nguồn đo

- Globalping measurement: <https://globalping.io?measurement=2VtDqMlyhHbzLr5r900020vsX>
- Globalping cold HTTPS measurement: <https://globalping.io?measurement=2hcuHZpIjnwcf0aL300020vsY>
- AWS region endpoints: <https://docs.aws.amazon.com/ec2/latest/devguide/ec2-endpoints.html>
- AWS S3 upload: <https://docs.aws.amazon.com/cli/latest/reference/s3/cp.html>
