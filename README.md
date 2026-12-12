# pg-bulkload-rust

独立编写的 Rust 客户端，使用 PostgreSQL 驱动通过 `COPY FROM STDIN` 向已有表追加 UTF-8 CSV。参考 [ossc-db/pg_bulkload](https://github.com/ossc-db/pg_bulkload) 的[文件、stdin 与坏行处理场景](https://ossc-db.github.io/pg_bulkload/pg_bulkload.html)，CSV 语义参考 [PostgreSQL COPY](https://www.postgresql.org/docs/17/sql-copy.html)。不包含上游实现，不兼容其控制文件或全套命令行选项。无需扩展，不支持 DIRECT、绕过 WAL、直接操作数据库文件、自动建表或覆盖已有行。

## 快速开始

在 Unix 上安装 Rust 1.94.0，先离线检查示例。预期读到 4 条数据，提交 0 条。

```sh
cargo build --locked
bin=target/debug/pg-bulkload-rust
"$bin" --dry-run --schema public --table notes --column id --column note --header examples/data.csv
```

真实写入仅支持受信任的本地 Unix 套接字和无需密码的认证（推荐 peer）。PGHOST 必须是可信的绝对目录，PGUSER、PGDATABASE 必填，PGPORT 默认 5432。数据库必须为 UTF8。使用有必要权限的普通角色，客户端将 search_path 固定为 pg_catalog。无 TCP、连接串或密码参数，不读取 PGPASSWORD 或 .pgpass。以下示例假设测试库 demo 和对应角色已存在，按本机环境替换目录和用户名。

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

## CSV 约定

- 每个字段按顺序对应一个 `--column`，显式指定 schema 和表。每个名字独立加 SQL 双引号，保留大小写和点号，内部双引号加倍。限标准 PostgreSQL 标识符长度 1–63 字节，列名不能重复。未映射的表列使用数据库默认值。
- `--header` 检查首条逻辑记录的列数并跳过，不按名称重排。空文件无表头时是零行操作，没有有效行时不会发出 COPY 或验证目标表。dry-run 不联网、不写文件，只校验参数、CSV 结构和列数，不检查类型、权限或约束。
- 默认逗号分隔，双引号引用，连续双引号表示内部双引号。可设置 `--delimiter`、`--quote` 和 `--escape`，各为一个可打印 ASCII 字符或制表符。分隔符不能与另两者相同。转义符默认等于引号，在引用字段内仅转义引号和自身，其他位置保持原义。
- 默认仅未引用的空字段代表 NULL，`""` 是空串。自定义 `--null` 只匹配未引用的完整值，标记不能含分隔符、引号、CR、LF 或 NUL。保留空白。空行作为一个空字段处理，单独的 `\.` 按数据处理。发送前将非 NULL 值全部引用。
- 接受 LF、CRLF、末行无换行及引用字段内的换行。单条原始记录含行尾最多 4 MiB。拒绝文件开头的 UTF-8 BOM、无效 UTF-8、NUL、字段外的孤立 CR、未闭合或位置不合法的引号（包括闭引号后的空格）。这些错误及表头错误始终终止，不猜测恢复边界。

## 事务和拒绝文件

默认遇错整次回滚。每批累计到 4096 条或原文与编码结果合计达到 4 MiB 就发送 COPY，最后一条可使批大小超过该阈值。内存由批次、单条上限和编码缓冲区限制。所有批次使用一个事务。计数排除表头，成功时 read 等于 accepted 加 rejected。失败时返回非零，read 只统计已完整解析的数据记录。

只有同时指定正整数 `--max-errors N` 和新路径 `--rejects PATH` 才启用隔离，不能与 dry-run 合用。拒绝文件以 0600 权限独占创建，JSON Lines 中的 line 是从 1 开始的物理起始行，raw 保留原始换行，reason 记录列数或 SQLSTATE 和错误类别。文件含原始敏感数据，请放在受保护目录。第 N+1 条也会写入，随后整次失败，拒绝文件独立保留。

列数不符直接隔离。数据库批次失败时仅对[指定 SQLSTATE](https://www.postgresql.org/docs/17/errcodes-appendix.html) 回退保存点、按原顺序二分重试，定位到单条后才拒绝。允许的类型或范围错误为 22P02、22001、22003、22007、22008，约束错误为 23502、23505、23514。外键错误 23503 一律终止并回滚，即使仍有限错额度。自引用表的父行可能排在子行之后，二分或跨批时数据库会提前检查外键。请尽量将父行放在子行之前。

输入或拒绝文件 I/O 失败、COPY 返回行数不符等提交前错误会触发回滚。回滚无法确认时保留原错误并注明未发送 COMMIT。延迟约束在 COMMIT 时被拒绝会返回非零并报告 SQLSTATE 和 committed=0。提交时失联或结果不明确会返回非零并报告 outcome unknown，请独立核实目标数据后再决定是否重试。已确认提交后即使 stdout 管道关闭也返回成功，尽可能向 stderr 补发统计，请勿因缺少摘要重复导入。

日期字段沿用 PostgreSQL 会话的 DateStyle。可用同一角色和数据库执行 `SHOW DateStyle` 核对。建议使用 `2026-02-01` 等 ISO 日期，`01/02/2026` 在 MDY 与 DMY 下分别为 1 月 2 日和 2 月 1 日。

隔离适用于确定性的普通表。自定义函数或触发器若主动抛出上述错误码，客户端无法区分来源。重试可能多次执行默认值和触发器，序列递增及外部副作用无法回滚。请勿对有此类副作用的表启用隔离。

## 验证

```sh
cargo fmt --all -- --check
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
bash tests/postgres.sh
```

最后一条需要非 root 用户及 PATH 内同版本的 initdb、pg_ctl 和 postgres。本地使用 PostgreSQL 17.9，CI 使用 Ubuntu 24.04 的 PostgreSQL 16。脚本在私有临时目录初始化独立集群，禁用 TCP，仅对该目录下的套接字启用 trust。脚本单独执行默认跳过的 live 测试，退出时停库并删除集群。覆盖字段精确值、文件与 stdin、跨批次回滚、拒绝记录、超限、离线检查、触发器吞行和模拟系统错误。
