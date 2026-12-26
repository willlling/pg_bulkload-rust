# pg-bulkload-rust

**简体中文** | [English](./README.en.md)

独立编写的 Rust 客户端，使用 PostgreSQL 驱动通过 `COPY FROM STDIN` 向已有表追加 UTF-8 CSV。参考 [ossc-db/pg_bulkload](https://github.com/ossc-db/pg_bulkload) 的[文件、stdin 与坏行处理场景](https://ossc-db.github.io/pg_bulkload/pg_bulkload.html)，CSV 语义参考 [PostgreSQL COPY](https://www.postgresql.org/docs/17/sql-copy.html)。不包含上游实现，通过 `--control` 支持[有限的 CSV 控制文件子集](docs/control.md)，要求显式选择 `WRITER=BUFFERED`，不兼容全套上游选项。无需扩展，不支持 DIRECT、绕过 WAL、直接操作数据库文件、自动创建目标表。默认只追加，显式 `--truncate` 或 `--upsert 约束名` 可在[单事务内替换或按键更新](docs/transactional-writes.md)。

## 快速开始

在 Unix 上安装 Rust 1.94.0 和 C 构建工具（aws-lc-sys 在部分平台还需要 CMake），先离线检查示例。预期读到 4 条数据，提交 0 条。

```sh
cargo build --locked
bin=target/debug/pg-bulkload-rust
"$bin" --dry-run --schema public --table notes --column id --column note --header examples/data.csv
```

默认写入使用受信任的本地 Unix 套接字和无需密码的认证（推荐 peer）。PGHOST 必须是可信的绝对目录，PGUSER、PGDATABASE 必填，PGPORT 默认 5432。数据库必须为 UTF8。使用有必要权限的普通角色，客户端将 search_path 固定为 pg_catalog。不接受连接串或明文密码参数，忽略 PGPASSWORD，不自动查找 .pgpass。以下示例假设测试库 demo 和对应角色已存在，按本机环境替换目录和用户名。

```sh
export PGHOST=/var/run/postgresql PGDATABASE=demo PGUSER="$(id -un)"
psql -X -v ON_ERROR_STOP=1 -c 'CREATE TABLE public.notes (id integer PRIMARY KEY, note text)'
"$bin" --schema public --table notes --column id --column note --header examples/data.csv
psql -X -c 'SELECT id, note, note IS NULL AS is_null FROM public.notes ORDER BY id'

printf '%s\n' '5;NULL' 'bad;无效编号' '6;"NULL"' |
  "$bin" --schema public --table notes --column id --column note \
    --delimiter ';' --null NULL --max-errors 1 --rejects rejects.jsonl
```

第二次导入应显示 `read=3 accepted=2 rejected=1 committed=2`。编号 5 的 note 为 NULL，编号 6 的 note 为文本 NULL。文件参数省略或为 `-` 时读取 stdin。

普通大文件可加 `--threads 4` 并行解析 CSV（2 到 8 个工作线程，默认串行）。单连接按输入顺序 COPY，默认一笔事务，也可配合 `--commit-rows` 和 `--resume`。详见[适用条件、内存和实测](docs/parallel.md)。

## TCP、证书与密码

默认直连模式显式传入 `--tcp`，将 PGHOST 设为一个与服务证书 SAN 匹配的 DNS 名称或 IP 地址（IP 必须有对应的 IP SAN）。以下示例假设已由管理员配置好服务器、可信 CA 文件、私有密码文件和目标表。普通登录角色只需连接数据库、使用 schema 和插入指定列的权限。默认值使用序列等对象时可能还需相应权限。

```sh
PGHOST=db.example.org PGPORT=5432 PGDATABASE=demo PGUSER=importer \
  "$bin" --tcp --ca-file /secure/db-ca.pem --password-file /secure/importer.pass \
  --schema public --table notes --column id --column note --header examples/data.csv
```

- TCP 强制 TLS。必须在 `--ca-file` 和 `--system-roots` 中选一项。rustls 按 verify-full 校验证书链、有效期和主机名，不回退到明文，不检查吊销列表。可另行配对指定 [`--cert-file` 和 `--key-file` 启用客户端证书](docs/mtls.md)。请保护 CA 文件及其父目录。PGSSLMODE 不改变行为。
- `--ca-file` 仅信任指定的 PEM 根证书。若希望信任系统中的更多签发机构，可将示例中的 `--ca-file /secure/db-ca.pem` 整段替换为 `--system-roots`。两种来源不合并、不相互回退。Unix 套接字不接受这两个选项，`--dry-run` 只检查参数组合。
- `--system-roots` 通过 rustls-native-certs 从 Linux 的 OpenSSL 证书路径或 macOS 的用户、管理员和系统信任设置加载根证书，验证仍由 rustls 执行。请确保进程环境可信，尤其是 `SSL_CERT_FILE` 和 `SSL_CERT_DIR`，它们可覆盖平台发现。要使用平台默认根库，请取消设置这两个变量。加载器报错或没有可用根证书时连接失败，rustls 会跳过无法解析的旧证书。
- 服务端应配置 `hostssl`、`scram-sha-256` 和 SCRAM 密码验证器。驱动强制通道绑定（SCRAM-SHA-256-PLUS），拒绝 trust、明文口令、MD5 和无通道绑定的认证。需要驱动支持的证书签名算法（如 RSA SHA-256），不适用于中途终止 TLS 且不支持相同通道绑定的代理。
- 普通 TCP 密码登录必须且只能选择一种密码来源。可显式设置 [PGPASSFILE](docs/pgpass.md) 按连接匹配，或使用以下两种单密码方式之一。优先用私有目录中的普通文件（0600 或 0400，拒绝末级符号链接和组或其他用户权限），最多 4096 字节，允许一个末尾 LF 或 CRLF。也可将示例的 `--password-file /secure/importer.pass` 换为 `--password-env`，由密钥管理工具预先注入 `PGBULK_PASSWORD`。环境变量可能被同权限进程读取。密码为非空 UTF-8 单行，保留空格，禁止 NUL。不要把密码写在命令里或启用 shell 跟踪。
- TCP 从解析主机到认证完成总计限时 10 秒，包含所有地址尝试。文件读取、认证后的查询、COPY 和提交不受此期限约束。连接失败时先检查主机与端口、TLS、CA 与证书名称，28P01 表示凭据无效。不会输出服务端认证错误详情。
- `--dry-run` 仍检查选项组合，但不读取连接环境、证书或密码文件，不解析主机或连接数据库。

### 外部 IAM 短期令牌

服务要求以短期令牌登录时，可用 [`--iam-token-file`](docs/iam.md) 替换整个普通密码选项。令牌由调用方在外部取得，仅在验证服务端 TLS 身份并收到指定的密码挑战后发送。不与会话池、客户端证书或其他凭据混用。测试只用本地 TLS 服务和合成令牌，未验证真实云端签发、认证、过期或撤销。

### 受信任的会话连接池

仅当受信任的代理终止 TLS 且只提供标准 SCRAM-SHA-256 时，在上述 TCP 命令中加上 `--pool-scram`，并将 PGHOST、PGPORT 和 CA 指向代理。例如使用 PgBouncer 的 `pool_mode=session` 和 `auth_type=scram-sha-256`。该选项不能与 `--dry-run` 同用。

此时仍按 verify-full 验证代理证书并核验 SCRAM 服务端签名，但认证不再绑定到当前 TLS 通道，失去对凭据中继的额外防护。客户端无法验证代理到数据库的链路，管理员应单独配置后端 TLS（`server_tls_sslmode=verify-full` 和可信 CA）。连接后先设置会话 search_path 为 pg_catalog。事务池和语句池未验证，不在支持范围内。

首个认证消息必须只列出 SCRAM-SHA-256。含 PLUS 的列表、认证前通知、trust、明文密码和 MD5 均拒绝，不自动重试其他模式。已支持 PLUS 的直连服务请保留原来的 `--tcp`。Linux CI 在 PostgreSQL 16 和 17 上均运行双端 TLS 会话池回归。在 PATH 中提供 PgBouncer 后运行 `TEST_POOL=1 bash tests/tls.sh` 可在本地复验。

## CSV 约定

- 有列名的 CSV 可显式使用 [`--map-header` 按首条逻辑记录精确匹配列名](docs/map-header.md)，在线导入即使只有表头也会核对目标表。
- 默认每个字段按顺序对应一个 `--column`，显式指定 schema 和表。每个名字独立加 SQL 双引号，保留大小写和点号，内部双引号加倍。限标准 PostgreSQL 标识符长度 1–63 字节，列名不能重复。未映射的表列使用数据库默认值。
- `--header` 检查首条逻辑记录的列数并跳过，不按名称重排。空文件无表头时是零行操作，手动指定列且没有有效行时不会发出 COPY 或验证目标表。dry-run 不联网、不写文件，只校验参数、CSV 结构和列数，不检查类型、权限或约束。
- 默认逗号分隔，双引号引用，连续双引号表示内部双引号。可设置 `--delimiter`、`--quote` 和 `--escape`，各为一个可打印 ASCII 字符或制表符。分隔符不能与另两者相同。转义符默认等于引号，在引用字段内仅转义引号和自身，其他位置保持原义。
- 默认仅未引用的空字段代表 NULL，`""` 是空串。自定义 `--null` 只匹配未引用的完整值，标记不能含分隔符、引号、CR、LF 或 NUL。保留空白。空行作为一个空字段处理，单独的 `\.` 按数据处理。发送前将非 NULL 值全部引用。
- 接受 LF、CRLF、末行无换行及引用字段内的换行。单条原始记录含行尾最多 4 MiB。拒绝文件开头的 UTF-8 BOM、无效 UTF-8、NUL、字段外的孤立 CR、未闭合或位置不合法的引号（包括闭引号后的空格）。这些错误及表头错误始终终止，不猜测恢复边界。
- 无偏移时间写入 `timestamptz` 时，默认沿用登录会话的时区。可用 [`--timezone UTC` 或具名时区](docs/timezone.md) 固定解释方式。
- **升级注意**：日期输入顺序默认固定为 YMD。旧数据可显式指定 `--date-order mdy`、`dmy` 或 `server`。请先核对[短年份、时间戳与兼容行为](docs/date-order.md)。

## 锁等待和中断

导入事务内，每次获取锁最多等待 **5 秒**（[lock_timeout](https://www.postgresql.org/docs/16/runtime-config-client.html#GUC-LOCK-TIMEOUT)）。已有更短的非零值时沿用它。多次等待分别计时，命令和整次导入没有统一的 5 秒期限。超时终止导入，不消耗坏行额度。不会修改服务器默认值或已有的 statement_timeout。

在提供 [client_connection_check_interval](https://www.postgresql.org/docs/17/runtime-config-connection.html#GUC-CLIENT-CONNECTION-CHECK-INTERVAL) 的版本上，事务内同时启用每秒一次的断连检查，保留已有的更短间隔。PostgreSQL 16/17 需要 Linux、macOS、illumos 或 BSD 等系统的内核事件支持。客户端被中断后，服务端发现断连的时间取决于系统和网络，不能保证一秒内退出。即使未发现断连，锁等待仍受上述超时限制。

COPY 期间退出且未发送 COMMIT 时，连接关闭后数据库会丢弃未提交的事务。客户端退出不能证明回滚已经完成。如果 COMMIT 已发送但未收到结果，先核对目标数据再决定是否重试。

## 事务和拒绝文件

显式传入 [`--commit-rows N`](docs/checkpoints.md) 时，每 N 条逻辑数据记录与进度一起提交，已提交批次不会因后续错误回滚。需要预装进度表、稳定的未压缩 UTF-8 普通文件和独占空表。检查点不支持导入时解压或转码。若中断或未收到提交确认，确认旧会话结束后，用原参数（包括批大小）加 `--resume UUID`，按数据库进度恢复。旧版串行检查点仍可用，恢复时可增减线程或省略 `--threads`。下文描述默认的单事务模式。

默认遇错整次回滚。每批累计到 4096 条或原文与编码结果合计达到 4 MiB 就发送 COPY，最后一条可使批大小超过该阈值。内存由批次、单条上限和编码缓冲区限制。批次处理完毕后，客户端最多复用一批短行的缓冲区，要求原文和编码缓冲区的容量各不超过 128 字节。此条件仅影响内存复用。所有批次使用一个事务。计数排除表头，成功时 read 等于 accepted 加 rejected。失败时返回非零，read 只统计已完整解析的数据记录。

共用额度模式下，同时指定正整数 `--max-errors N` 和新路径 `--rejects PATH` 才启用隔离，不能与 dry-run 合用。拒绝文件以 0600 权限独占创建，JSON Lines 中的 line 是从 1 开始的物理起始行，raw 保留原始换行，reason 记录列数或 SQLSTATE 和错误类别。文件含原始敏感数据，请放在受保护目录。第 N+1 条也会写入，随后整次失败，拒绝文件独立保留。

列数不符直接隔离。数据库批次失败时仅对[指定 SQLSTATE](https://www.postgresql.org/docs/17/errcodes-appendix.html) 回退保存点、按原顺序二分重试，定位到单条后才拒绝。允许的类型或范围错误为 22P02、22001、22003、22007、22008，约束错误为 23502、23505、23514。外键错误 23503 一律终止并回滚，即使仍有限错额度。自引用表的父行可能排在子行之后，二分或跨批时数据库会提前检查外键。请尽量将父行放在子行之前。

输入或拒绝文件 I/O 失败、COPY 返回行数不符等提交前错误会触发回滚。回滚无法确认时保留原错误并注明未发送 COMMIT。延迟约束在 COMMIT 时被拒绝会返回非零并报告 SQLSTATE 和 committed=0。提交时失联或结果不明确会返回非零并报告 outcome unknown，请独立核实目标数据后再决定是否重试。已确认提交后即使 stdout 管道关闭也返回成功，尽可能向 stderr 补发统计，请勿因缺少摘要重复导入。

建议使用 `YYYY-MM-DD` 格式的日期（如 `2026-02-01`），避免 `01/02/2026` 这类写法产生月、日顺序歧义。`--dry-run` 离线检查不会调用 PostgreSQL 验证日期值。

隔离适用于确定性的普通表。自定义函数或触发器若主动抛出上述错误码，客户端无法区分来源。重试可能多次执行默认值和触发器，序列递增及外部副作用无法回滚。请勿对有此类副作用的表启用隔离。

### 显式保留完整批次

仅当显式指定 [`--on-error-limit commit-prefix`](docs/error-limit.md) 时，列数或可核实的 NOT NULL 错误超过分类额度可保留此前完整批次。命令仍返回非零，按摘要中的逻辑记录边界处理剩余输入。

### 分开限制重复键和数据错误（默认超限回滚）

以下说明适用于未指定 `--on-error-limit` 的分类限额模式。

用以下选项替代 `--max-errors`，至少指定一项，另一项默认为 0。两项均接受非负整数，必须提供新的 `--rejects` 路径，不能与 `--dry-run` 或 `--max-errors` 合用。以下示例接着快速开始中的表执行。

```sh
# 允许一条重复键，遇到数据错误整次回滚
printf '%s\n' '1,重复' '7,新增' |
  "$bin" --schema public --table notes --column id --column note \
    --max-duplicate-errors 1 --rejects duplicates.jsonl

# 允许一条类型错误，遇到重复键整次回滚
printf '%s\n' 'bad,编号错误' '8,新增' |
  "$bin" --schema public --table notes --column id --column note \
    --max-data-errors 1 --rejects data.jsonl
```

- `--max-duplicate-errors N` 只计 COPY 时目标普通表或[声明式分区树](docs/partition-conflicts.md)的立即唯一冲突 23505。保留已有行和输入中先成功的行，后续冲突行跳过，不删除、不更新。按 PostgreSQL 16/17 的 B-tree 诊断及系统目录核验。分区树存在未禁用的用户 INSERT 触发器时，需要分类的 COPY 错误一律终止。普通表可在限定的 PL/pgSQL 行级 BEFORE 触发器下隔离直接 COPY 错误，详见[触发器边界](docs/partition-conflicts.md#普通表与触发器)。
- `--max-data-errors M` 计列数错误、上述五种类型或范围错误、23502、具名 CHECK 违反 23514（无匹配分区或写错叶分区均终止）。结构损坏和外键 23503 始终终止，避免二分重试时父行尚未插入导致误拒。系统、连接、事务、取消和提交阶段的错误均不能抵扣额度。
- 两类分别允许恰好 N 或 M 条。任一类多一条，记录该条后整次回滚，包括已完成的 COPY 批次。成功时 stdout 仍显示总计。新模式的 0600 JSON Lines 按输入顺序记录 `record`（从 1 开始的数据记录序号，不含表头）、`line`（物理起始行）、`category`（duplicate 或 data）、`count`（本类累计数）和 `reason`（客户端生成）。不写 raw 或数据库错误原文。回滚后文件仍保留。

[上游 pg_bulkload 文档](https://ossc-db.github.io/pg_bulkload/pg_bulkload.html)将 `PARSE_ERRORS` 与 `DUPLICATE_ERRORS` 默认设为 0，支持 -1 或 INFINITE。按文档，达到正阈值时前者停止读取并提交已载入数据，后者回滚整次导入。上游解析错误还涵盖编码转换、FILTER 等情形。`ON_DUPLICATE_KEEP` 默认 NEW，可删除旧行、保留输入中较晚的行，OLD 保留已有行。本工具的坏行隔离通过 COPY 追加，保留策略接近 OLD。独立的 `--upsert` 只更新指定非键列。隔离模式不支持 NEW、无限额度或超限后部分提交。

## 验证

```sh
cargo fmt --all -- --check
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
bash tests/postgres.sh
bash tests/tls.sh
```

请以非 root 用户运行两个脚本，并在 PATH 中提供同一版本的 initdb、pg_ctl、postgres 和 psql。postgres.sh 还需 Python 3，调用 date-order.sh 时用 psql 设置角色并核对日期，tls.sh 用它建表并核对导入结果。Rust 客户端运行时无需 psql。TLS 脚本另需支持 SSL 的 PostgreSQL、Python 3 和 OpenSSL（支持 -addext）。CI 覆盖 PostgreSQL 16 和 17。脚本在私有临时目录创建独立集群，退出时停库并清理。

- `postgres.sh` 禁用 TCP，仅在私有套接字上启用 trust，执行默认跳过的 live 测试，包括跨批回滚、隔离、超限、触发器吞行及模拟系统错误。
- `tls.sh` 只监听回环地址，生成临时 CA、服务证书和一次性 SCRAM 用户，通过 pg_stat_ssl 记录导入会话的加密状态。先用实际平台根库拒绝临时 CA，再用进程内的 `SSL_CERT_FILE` 指定临时根，验证直连、PGPASSFILE、mTLS 和可选会话池。测试不安装任何证书。Linux 和 macOS 构建另用 `bash tests/platform-roots.sh` 检查实际根库非空。脚本验证字段精确值、三种密码来源、隔离和严格回滚，检查错误 CA、名称不匹配、错误密码与无 TLS 服务均失败且无写入。还会通过控制文件从 stdin 导入跨批数据，验证两类错误分别超限后的回滚、重试、默认日期顺序及拒绝日志脱敏，并扫描输出、拒绝文件和服务日志中的测试密码。

## 流式解压与源编码

文件和 stdin 均可显式指定 `--compression gzip|zstd`、`--source-encoding utf-8|gbk|gb18030|latin1`，也可组合使用。默认仍读未压缩的 UTF-8。以下命令按表头离线检查压缩的 GB18030 数据。

```sh
target/debug/pg-bulkload-rust --dry-run --schema public --table notes --map-header \
  --compression gzip --source-encoding gb18030 notes.csv.gz
```

详见[流式输入、事务限制与资源对照](docs/stream-input.md)。
