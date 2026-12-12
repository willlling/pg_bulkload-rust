# 迁移 CSV 控制文件

本客户端只识别下表中的[上游控制项](https://ossc-db.github.io/pg_bulkload/pg_bulkload.html)。先在专用目录中核对目标表和输入数据，再离线预览。控制文件能选择客户端文件和有权写入的表，请勿把密钥等无关文件放在该目录中，并使用最小权限的数据库角色。

```sh
cargo build --locked
bin=target/debug/pg-bulkload-rust
"$bin" --control examples/data.ctl --column id --column note --dry-run
# read=4 accepted=4 rejected=0 committed=0
```

[文件示例](../examples/data.ctl)从同目录读取 data.csv。改用管道时，可将下面的内容保存为 notes.ctl。

```ini
WRITER = BUFFERED   # 明确选择 COPY
INPUT = stdin
TABLE = public.notes
DELIMITER = ';'
NULL = 'N#A'
LIMIT = 2
```

```sh
printf '%s\n' '5;N#A' '6;"N#A"' |
  "$bin" --control notes.ctl --column id --column note --dry-run
```

首条 note 为 NULL，第二条为文本 N#A。预览只检查所选范围的 CSV 结构和列数，不连接数据库。真实追加前按 [README](../README.md) 配置连接并核对表结构，再去掉 `--dry-run`。必须在命令行重复指定 `--column`，顺序即字段顺序。

## 拒绝记录

控制文件指定输入和目标表，拒绝策略由命令行选择。用 `"$bin" --help` 确认当前版本支持的选项。`--rejects` 必须指向新文件，相对路径以当前工作目录为准。

- 使用 `--max-errors N --rejects PATH` 时，各类可隔离错误共用一个正整数限额。JSON Lines 的 `raw` 字段保留原始记录，可能含敏感数据，请将文件放在受保护的目录中。
- 如果当前版本提供按重复键和数据错误分别计数的选项，选择分类限额时，拒绝记录只含记录序号、起始物理行号、类别、分类计数和脱敏原因，不含 `raw`。分类限额与共享限额互斥。

## 控制项对照

| 上游选项及别名 | 此客户端的约定 |
| --- | --- |
| WRITER / LOADER | 必填 BUFFERED。上游省略时默认 DIRECT，这里省略或选 DIRECT 均报错。BUFFERED 表示接受普通事务内的 COPY FROM STDIN，使用 PostgreSQL 的缓冲、WAL 策略、触发器和约束。没有扩展的写入器、恢复协议或性能保证。 |
| TYPE / ENCODING | 两个独立选项。只接受 CSV 和 UTF8，各自可省略。始终校验读到的 UTF-8，不转码。 |
| INPUT / INFILE | 必填 stdin 或客户端相对路径。相对控制文件所在目录，可含子目录、字母、数字、空格及 `._-+#`。含 # 时须引用。拒绝绝对路径、上级目录、符号链接、非常规文件、单独的 - 和控制文件自身。上游服务端文件须先另行迁移。 |
| OUTPUT / TABLE | 必填 schema.table，两段均匹配 `[a-z_][a-z0-9_]*`，每段最多 63 字节。无搜索路径推断、SQL 引用语法或列清单。复杂名称请用原 CLI。 |
| DELIMITER、QUOTE、ESCAPE、NULL | 沿用原 CLI 的 CSV 规则，默认逗号、双引号、与 QUOTE 相同的转义符、未引用空字段。自定义 NULL 后，空字段按空串处理，除非标记本身为空。 |
| SKIP / OFFSET | 默认 0。按逻辑记录跳过，校验 CSV 结构但不检查跳过行的列数。超过文件长度得到零行。 |
| LIMIT / LOAD | 默认 INFINITE。跳过后最多处理的逻辑记录数，含拒绝行，0 不读取任何记录。计数为无符号十进制 64 位整数。 |

多行字段只占一条记录。read 不含跳过的记录，拒绝日志保留起始物理行号。达到上限即停止解析，不验证尾部，也不等待管道关闭。底层缓冲可能预读，生产者应允许管道提前关闭。实际 CSV 的编码和格式错误在流式读取时发现，写入事务将中止。

## 文件语法和拒绝范围

- 控制文件为不带 BOM 的 UTF-8 普通文件，最多 64 KiB，使用 LF 或 CRLF。每行一个 `键 = 值`，键、枚举和 stdin 不区分 ASCII 大小写。空行和引号外 # 之后的注释忽略。
- 值可用单引号或双引号整体包围，内部同种引号写两次。反斜杠是普通字符。包含引号、等号或首尾空白时须引用。制表符请在引号内写实际字符。
- 同一选项重复出现（含别名）、未知项、非法值和不兼容组合均在连接前失败。不能同时指定位置输入、`--schema`、`--table`、`--header` 或 CLI 的 CSV 格式参数。既有拒绝文件也会在连接前拒绝。
- 不支持 DIRECT、PARALLEL、BINARY、FIXED、FUNCTION、FILTER、TRUNCATE、重复键替换、日志路径、连接信息、凭据、脚本或命令展开。控制文件不能提供 SQL 或要求服务器打开路径。正常 COPY 仍可能触发表上已有的逻辑。
