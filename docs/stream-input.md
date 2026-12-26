# 流式输入

[English](#streaming-input) · [资源对照 / Measurements](#measurements)

默认读取未压缩的 UTF-8 文件或 stdin。以下命令离线检查同一份示例数据，分别从 gzip 文件与 zstd 管道读取。实际导入时先按 README 配置连接，确认表头与目标列匹配，再去掉 `--dry-run`。客户端内置解压器，示例用外部工具生成样本。

```sh
cargo build --locked
bin=target/debug/pg-bulkload-rust
python3 -c 'import gzip, pathlib; pathlib.Path("notes.csv.gz").open("xb").write(gzip.compress("id,note\n1,订单😀\n".encode("gb18030")))'
"$bin" --dry-run --schema public --table notes --map-header \
  --compression gzip --source-encoding gb18030 notes.csv.gz
printf 'id,note\n1,中文\n' | iconv -f UTF-8 -t GBK | zstd -q -c | \
  "$bin" --dry-run --schema public --table notes --map-header \
  --compression zstd --source-encoding gbk
```

两次都应输出 `read=1 accepted=1 rejected=0 committed=0`。离线模式不验证目标表、约束和 PostgreSQL 类型。

- `--compression gzip` 连续解码所有 gzip 成员并检查 CRC 和长度。`--compression zstd` 接受连续的标准帧，窗口最多 128 MiB，检查帧中已有的校验和。不支持外部字典和可跳过帧。必须至少有一个完整成员或帧，可解出空 CSV。拒绝格式不符、截断和额外垃圾字节（包括零填充）。无校验和的 zstd 无法保证发现所有内容损坏，完整帧边界之后丢失整个后续帧也无法从流本身判断。
- `--source-encoding` 接受 `utf-8`、`gbk`、`gb18030`、`latin1`，忽略编码名大小写。先解压再连续解码，不按扩展名或内容猜测。GB 系列采用 encoding_rs 的 WHATWG 映射（单字节 0x80 为欧元符号），GBK 拒绝四字节序列。Latin1 是 ISO-8859-1，0x80–0x9F 映射为相应控制字符。编码错误和末尾残缺字符均终止导入，不替换。选错编码仍可能得到有效但错误的文本。
- 不自动剥离 BOM。原有 CSV 规则作用于转码后的 UTF-8，包括拒绝起始 UTF-8 BOM 和 NUL，每条逻辑记录最多 4 MiB（含行尾）。成员或帧之间不补换行，可跨边界切分字符、引号和 CRLF。报错与拒绝日志沿用逻辑记录起始的物理行号。共享额度拒绝日志中的 `raw` 是转码后的明文，按敏感数据保护。
- 任一新选项都与 `--threads`、`--commit-rows`、`--resume`、`--control`、`--on-error-limit` 互斥。写入使用单事务，读到完整流结尾才提交。解压、转码或读取失败不能按坏行跳过，已写批次整次回滚。拒绝日志独立于数据库事务。适配器使用固定大小的转码缓冲和受限的解压窗口，不落地解压文件。输入总量、运行时间和数据库事务大小没有因此受限。

## Streaming input

By default the client reads uncompressed UTF-8 from a file or stdin. The examples above create a gzip file and a zstd pipe for offline validation. Both should print `read=1 accepted=1 rejected=0 committed=0`. The external compressors only generate samples. To import, configure the connection as described in the README, check the target columns and remove `--dry-run`. Offline checks exclude target metadata, constraints and server type conversion.

- `--compression gzip` checks CRC and size for every concatenated member. `--compression zstd` accepts consecutive standard frames with windows up to 128 MiB and verifies checksums when present. External dictionaries and skippable frames are unsupported. At least one complete member or frame is required, even for empty CSV. Wrong formats, truncation within a frame and trailing junk including zero padding fail. Unchecksummed zstd cannot detect all corruption. A whole missing frame after a complete frame boundary is indistinguishable from EOF.
- `--source-encoding` accepts `utf-8`, `gbk`, `gb18030` and `latin1`, case-insensitively. Decoding follows decompression without guessing from names or content. The Chinese encodings use encoding_rs WHATWG mappings including 0x80 for the euro sign, with four-byte sequences rejected for GBK. Latin1 means ISO-8859-1, preserving 0x80–0x9F as controls. Invalid or incomplete sequences fail without replacement. An incorrect encoding choice may still yield valid but unintended text.
- Existing CSV rules apply after conversion, including rejection of an initial UTF-8 BOM and NUL and a 4 MiB limit per UTF-8 record including its terminator. No newline is inserted between members or frames. Characters, quoted fields and CRLF can span boundaries. Diagnostics and rejects use the physical start line of the record. Protect the shared-budget reject log as sensitive plaintext because `raw` contains converted text.
- Either flag conflicts with `--threads`, `--commit-rows`, `--resume`, `--control` and `--on-error-limit`. A single transaction commits only after full stream validation. Read, compression and encoding failures abort all batches regardless of reject limits. Reject logs are outside the transaction. Fixed conversion buffers and bounded decompression windows avoid a temporary decompressed file. Total output, runtime and transaction size remain unbounded.

## Measurements

以非 root 用户运行。PATH 需包含同一版本的 PostgreSQL 工具、Python 3.9+ 和 zstd CLI。脚本仅用私有临时 Unix 套接字集群。去掉 `--bench` 可只跑功能测试。

Run as a non-root user with matching PostgreSQL tools, Python 3.9+ and zstd CLI on PATH. The script uses a private temporary socket-only cluster. Omit `--bench` for functional tests alone.

```sh
cargo build --release --locked
python3 tests/stream_input.py --bench
```

Apple M1 Pro, macOS 27.2.1, Rust 1.94.0 release, local PostgreSQL 16.10 / 17.6. 300,000 rows, integer primary key and identical text (`订单` + 24 × `abcd`), compression level 3. Each cell reports median rows/s and maximum client RSS in MiB across three imports. Time includes client startup through commit and excludes sample generation and independent SQL verification. Highly repetitive data, filesystem cache and concurrent host load limit comparisons.

同一组 30 万行，以主键和重复文本测试。各版本栏为三次导入的行/秒中位数和客户端峰值 RSS（MiB）最大值。计时从进程启动到提交退出，不含样本生成与独立 SQL 校验。样本重复度高，受缓存与主机并发负载影响，不能据此推断生产加速比。

| Source | Compression | Bytes | PG 16.10 rows/s · MiB | PG 17.6 rows/s · MiB |
| --- | --- | ---: | ---: | ---: |
| UTF-8 | plain | 32,888,890 | 240,577 · 14.2 | 228,927 · 14.2 |
| UTF-8 | gzip | 860,949 | 308,795 · 13.9 | 217,078 · 14.2 |
| UTF-8 | zstd | 278,605 | 312,919 · 16.2 | 300,498 · 16.8 |
| GB18030 | plain | 32,288,890 | 303,181 · 13.5 | 316,048 · 13.5 |
| GB18030 | gzip | 860,203 | 244,520 · 14.0 | 323,914 · 13.0 |
| GB18030 | zstd | 280,738 | 327,521 · 15.8 | 323,212 · 16.8 |
