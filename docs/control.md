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
DELIMITER = ";"
NULL = "N#A"
LIMIT = 2
```

```sh
printf '%s\n' '5;N#A' '6;"N#A"' |
  "$bin" --control notes.ctl --column id --column note --dry-run
```

首条 note 为 NULL，第二条为文本 N#A。`--dry-run` 离线检查参数、控制文件、所选范围的 CSV 结构和列数，不检查连接、权限、字段类型或服务端约束。真实追加前按 [README](../README.md) 配置连接并核对表结构，再去掉 `--dry-run`。必须在命令行重复指定 `--column`，顺序即字段顺序。

## 拒绝记录

控制文件指定输入和目标表，拒绝策略由命令行选择。用 `"$bin" --help` 确认当前版本支持的选项。`--rejects` 必须指向新文件，相对路径以当前工作目录为准。

- 使用 `--max-errors N --rejects PATH` 时，各类可隔离错误共用一个正整数限额。JSON Lines 的 `raw` 字段保留原始记录，可能含敏感数据，请将文件放在受保护的目录中。
- 使用 `--max-duplicate-errors N` 和 `--max-data-errors M` 分别限制重复键和数据错误时，拒绝记录只含记录序号、起始物理行号、类别、分类计数和脱敏原因，不含 `raw`。分类限额与共享限额互斥。

### 从 pg_bulkload 3.1.23 BUFFERED 迁移

先确认目标是追加写入。显式写 `WRITER=BUFFERED`。本客户端不支持 DIRECT、FILTER、TRUNCATE 或 `ON_DUPLICATE_KEEP`。自定义 QUOTE 时写明 ESCAPE。检查 NULL 标记中的单引号、双引号和反斜杠，避免按 CSV 规则转义控制值。SKIP 按物理行计数，须落在记录边界，跳过范围不能含孤立 CR。具体写法见下方对照表和文件语法。

- **有限 LIMIT 仅用于严格模式。** 上游容错时可按成功行数计数，例如 `1,a`、`bad,x`、`2,b` 配合整数 id 和 LIMIT=2，跳过类型错误后仍会加载 2。本客户端在连接前拒绝任何数字 LIMIT（含 0）与 `--rejects` 的组合。要容错请删除 LIMIT 或使用 INFINITE，处理全部剩余输入。要限定条数请去掉容错选项，遇错整次回滚。预览不检查数据库类型或唯一约束。
- **只追加。** 默认遇到重复键失败。允许隔离时，额度内保留已有行或先写入的行，拒绝后来的冲突行。上游默认 NEW 可能替换已有值，本客户端更接近 OLD，不支持替换。
- **退出码。** 本客户端成功返回 0，包含额度内的拒绝，请检查 `rejected`。控制文件错误、严格模式数据错误或超额返回 1，命令行参数解析错误返回 2。上游遇到类型错误或超出解析额度时可能返回 3 并提交此前已加载的行。本客户端在严格模式下遇到数据错误或在容错模式下任一类超额时，整次事务都会回滚，包括已完成的 COPY 批次。

不要把上游的 `PARSE_ERRORS` 和 `DUPLICATE_ERRORS` 写进控制文件。命令行分类限额覆盖的错误范围与上游不同，具体可隔离错误见 [README](../README.md)。

在已配置本地套接字连接的测试库中，使用空表 `public.notes(id integer PRIMARY KEY, note text)`。先将上面 notes.ctl 的 `LIMIT = 2` 改为 `LIMIT = INFINITE`，再运行以下示例。

```sh
printf '%s\n' '5;first' '5;duplicate' 'oops;invalid' |
  "$bin" --control notes.ctl --column id --column note \
    --max-duplicate-errors 1 --max-data-errors 1 --rejects notes.jsonl
# read=3 accepted=1 rejected=2 committed=1
psql -XAt -v ON_ERROR_STOP=1 -c 'SELECT id, note FROM public.notes ORDER BY id'
# 5|first
```

在空表上，将两项限额和拒绝路径一起替换为 `--dry-run` 时三条均通过，去掉这三个选项严格导入则返回 1 且表仍为空。按示例执行返回 0，只写入第一条。

**重试前请保留输入和批次标识。** 即使退出非零，也不能断定表内没有写入。

- 已确认提交时，按日志回查原始输入，只补导修正后的拒绝行。
- 确认回滚后，修正输入或限额，用新日志路径重放完整输入。若显示 `ROLLBACK unconfirmed`，先确认原事务已结束并核对目标。
- `COMMIT outcome unknown` 也可能是数据库已经提交、成功回包丢失。暂停自动重试，待原事务结束后用独立连接按批次核对目标键、值及出现次数。已写入的行不要重复导入，无法区分本批和原有行时先人工核对。

## 控制项对照

| 上游选项及别名 | 此客户端的约定 |
| --- | --- |
| WRITER / LOADER | 必填 BUFFERED。上游省略时默认 DIRECT，这里省略或选 DIRECT 均报错。BUFFERED 表示接受普通事务内的 COPY FROM STDIN，使用 PostgreSQL 的缓冲、WAL 策略、触发器和约束。没有扩展的写入器、恢复协议或性能保证。 |
| TYPE / ENCODING | 两个独立选项。只接受 CSV 和 UTF8，各自可省略。始终校验读到的 UTF-8，不转码。 |
| INPUT / INFILE | 必填 stdin 或客户端相对路径。相对控制文件所在目录，可含子目录、字母、数字、空格及 `._-+#`。含 # 时须引用。拒绝绝对路径、上级目录、符号链接、非常规文件、单独的 - 和控制文件自身。上游服务端文件须先另行迁移。 |
| OUTPUT / TABLE | 必填 schema.table，两段均匹配 `[a-z_][a-z0-9_]*`，每段最多 63 字节。无搜索路径推断、SQL 引用语法或列清单。复杂名称请用原 CLI。 |
| DELIMITER、QUOTE、ESCAPE、NULL | 默认逗号分隔，引用符和转义符均为双引号，未引用空字段为 NULL。自定义 QUOTE 必须显式指定 ESCAPE。自定义 NULL 后，空字段按空串处理，除非标记本身为空。 |
| SKIP / OFFSET | 默认 0。按物理行跳过，LF 和 CRLF 各算一行，末行可无换行。校验跳过的 CSV 结构，不检查列数。切入多行记录或跳过的字段中出现孤立 CR 时失败。超过文件长度得到零行。 |
| LIMIT / LOAD | 默认 INFINITE。跳过后最多处理的逻辑记录数。0 不读取输入，也不执行 SKIP。计数为无符号十进制 64 位整数。 |

例如第一条记录跨两行，后面依次是 id 2、3。`SKIP=2 LIMIT=1`（分两行设置）只加载 id 2。`SKIP=1` 切入第一条记录，读取时终止。上游跳过时也把孤立 CR 计作换行，例如首条记录内含孤立 CR 而末尾为 LF，跳过两行可能选错记录。本客户端遇到这种跳过范围时中止，不提交数据。未跳过的引用字段仍保留原始 CR。普通 CLI 的 `--header` 仍跳过一整条逻辑记录。

多行字段只占一条逻辑记录。read 不含跳过的记录，拒绝日志的 line 从文件第 1 行起算，记录开始位置。若日志含 record，则从跳过后的第 1 条逻辑记录起算，含拒绝行。达到上限即停止解析，不验证尾部，也不等待管道关闭。底层缓冲可能预读，生产者应允许管道提前关闭。实际 CSV 的编码和格式错误在流式读取时发现，写入事务将中止。

## 文件语法和拒绝范围

- 控制文件为不带 BOM 的 UTF-8 普通文件，最多 64 KiB，使用 LF 或 CRLF。每行一个 `键 = 值`，键、枚举和 stdin 不区分 ASCII 大小写。空行和双引号外 # 之后的注释忽略。
- 控制值可用一对双引号整体包围，含 #、等号或首尾空白时需要这样写。制表符请在双引号内写实际字符。控制文件不使用 CSV 的双写引号规则。所有选项均拒绝内嵌双引号，双引号包围的值还拒绝连续反斜杠和末尾反斜杠，避免不同解析方式改变值或路径。输入路径本身也不允许反斜杠。
- 反斜杠示例中每个字符按字面书写。`NULL="\N"` 可以匹配一个反斜杠后跟 N 的未引用字段。`NULL="\\N"` 在上游会合并反斜杠，这里拒绝。`NULL="a""b"` 也会被拒绝，若需要匹配上游该写法的实际标记 ab，请改用 `NULL=ab`。CSV 数据字段仍可用双写双引号表示一个双引号。
- 单引号属于值。`NULL='NA'` 只匹配带单引号的未引用字段 `'NA'`，裸 NA 仍是文本。要匹配裸 NA，请用 `NULL=NA` 或 `NULL="NA"`。CSV 中被引用的 `"NA"` 始终是文本。旧版示例中的 `NULL=''` 请改为 `NULL=""` 以匹配空字段。
- 上游自定义 QUOTE 后，默认 ESCAPE 仍是双引号。为避免错误解读 `|a||b|` 或 `|a""b|`，本客户端拒绝省略 ESCAPE 的自定义引号。若要把双写竖线读作单个竖线，请分两行写 `QUOTE=|` 和 `ESCAPE=|`。普通 CLI 的 `--escape` 仍默认等于 `--quote`。
- 同一选项重复出现（含别名）、未知项、非法值和不兼容组合均在连接前失败。不能同时指定位置输入、`--schema`、`--table`、`--header` 或 CLI 的 CSV 格式参数。既有拒绝文件也会在连接前拒绝。
- 不支持 DIRECT、PARALLEL、BINARY、FIXED、FUNCTION、FILTER、TRUNCATE、重复键替换、日志路径、连接信息、凭据、脚本或命令展开。控制文件不能提供 SQL 或要求服务器打开路径。正常 COPY 仍可能触发表上已有的逻辑。
