# 分批提交与断点续传

默认导入仍用一个事务。显式指定 `--commit-rows N` 后，每 N 条逻辑数据记录独立提交，读者可能看到部分结果。标题不计数，最后不足 N 条也会提交。每批单独一次 COPY，因此跨批前向外键引用可能失败。严格模式遇错停止，不跳过坏行。

可加 [`--threads 2` 到 `--threads 8`](parallel.md) 并行解析。校验标题后，按原顺序消费解析结果，先跳过已提交前缀，再通过同一连接写入。工作线程可能提前解析下一批，但不会提前计入进度，后续记录的语法错误也不会阻止之前的完整批次提交。解析队列与文件摘要分别占用内存。

仍使用原有 `checkpoint-v1` 绑定和进度表，无需迁移。线程数只影响解析调度，旧串行任务可并行恢复，反之亦可。恢复必须重复原来的 `--commit-rows N` 和其他绑定选项。

## 准备与示例

使用专用数据库和受信任的独占空表。沿用 README 的 Unix socket 或验证过的 TLS 连接设置。以下示例由可信所有者在测试库执行一次。若由另一角色导入，请按下方权限说明授权。

```sh
psql -X -v ON_ERROR_STOP=1 -f examples/checkpoints.sql
psql -X -v ON_ERROR_STOP=1 -c 'CREATE TABLE public.notes(id integer PRIMARY KEY, note text)'
cargo build --locked
load() {
    target/debug/pg-bulkload-rust --schema public --table notes \
        --column id --column note --header --commit-rows 2 "$@" examples/data.csv
}
load --threads 4
```

客户端先注册零行任务，提交后把数据库生成的 UUID 写到 stderr，再开始 COPY。进程退出或登记时断线，可用以下查询找回任务。每张目标表只允许一个任务，完成后仍保留。确认原会话退出，使用相同参数并追加 `--resume UUID`。如果登记未成功、查不到任务且确认原表仍为空，才可重新启动。

```sh
psql -X -c "SELECT job,committed,complete FROM bulkload.jobs WHERE target='public.notes'::regclass"
job=$(psql -XAt -v ON_ERROR_STOP=1 -c "SELECT job FROM bulkload.jobs WHERE target='public.notes'::regclass")
load --threads 2 --resume "$job"
psql -X -c 'SELECT * FROM public.notes ORDER BY id'
```

示例最终为 4 行，完成后重试会重新校验并返回成功，不再 COPY。没有进度行、UUID 不匹配或绑定变化时，恢复失败，不创建任务。不要删除进度、修改计数或改用普通导入重试。数据本身有错时，保留原任务供审计，核对并单独处置已提交数据，修正后用新的独占空表重新导入。

## 如何判断结果

- 失败返回非零。登记前校验失败显示 `job=unverified` 和未知计数，不能推断旧任务没有提交。登记提交结果未知时按目标查询进度。
- `confirmed_rows` 为已确认的累计行数，首批失败时为 0。`current batch rolled back` 包括数据库明确拒绝提交的情况，之前的批次保留。`ROLLBACK unconfirmed` 表示无法确认回滚结束，该批未发送 COMMIT。
- `COMMIT outcome unknown` 时计数只是下界。即使服务器已经提交，也可能丢失响应。用同一个 UUID 恢复，程序拿到会话锁后读取数据库实际进度。遇到锁冲突时先查明原连接状态。
- `complete` 表示全部提交。恰好整批时，最后用零行事务确认 EOF。stdout 丢失也可以查询进度。回执仅输出任务、计数与固定状态，不输出源路径、字段、摘要、密码或数据库报错正文。数据库自身的 COPY 错误日志可能包含数据，请限制访问并单独配置。

## 校验、成本和边界

- 要求稳定、可定位、不可变的普通 UTF-8 文件，末级路径不能是符号链接。需要解压或转码时，先在外部完成转换，之后始终使用同一份转换结果。沿用原 CSV 解析器、4 MiB 单记录上限、标题宽度校验、跨行字段和转义规则。拒绝 stdin、管道、控制文件、离线模式、拒绝日志和错误额度组合。批大小为正整数。未开启此模式时原有参数保持不变。
- 每次先扫描整个文件计算 SHA-256，并在内存保存每 4 MiB 的摘要（约 8 MiB/TiB，另有缓冲区与分配开销）。第二遍逐块验后再解析，从头按逻辑记录跳过数据库确认的前缀，流式写入剩余部分。成功约读文件两遍，恢复还要对目标执行一次 count(*)。不依赖本地字节偏移或主键。每次提交前检查路径、设备、inode、大小和时间戳。文件系统与数据库无法原子联锁，仍须使用不可变快照，避免最后一次检查后发生修改。
- 任务绑定文件内容、格式、列顺序、批大小、日期设置、角色、时区、集群标识、数据库、服务器版本、目标与进度表的 OID、物理文件标识、列、索引、默认值及约束。重建、TRUNCATE、VACUUM FULL、升级或修改表结构可能导致拒绝恢复。禁止在任务期间变更类型、函数、排序规则或会话语义。计数无法检测等量替换，不能抵御恶意写入或一起回退的旧快照。禁止跨克隆库、异步落后副本和不一致备份恢复。
- 仅支持普通持久表，排除分区、继承、RLS、用户触发器及规则，保留 bulkload 模式。使用直连或专用会话，按目标持有会话级 advisory lock，每批锁表并复核绑定，条件更新进度必须恰好命中一行。业务数据和进度共享 PostgreSQL 事务。不要使用事务池，禁止其他写入者、DDL、账本改写及有外部副作用的表达式。序列取值不会回滚。
- 保持 fsync 开启和可靠 WAL 存储，每次事务设置 synchronous_commit=on。需要目标及账本模式的 USAGE，两表 SELECT、INSERT、UPDATE（目标 UPDATE 用于 SHARE ROW EXCLUSIVE 锁），以及 pg_catalog.pg_control_system() 的 EXECUTE 和普通目录读取权限。仅授予可信角色，保护进度表和备份。无法授予权限时保留默认导入模式。

## 验证

在 PATH 选择 PostgreSQL 16 或 17 后执行 `bash tests/postgres.sh`。它建立临时私有 socket 实例并运行 Python 3 标准库测试，通过代理中断 COPY、截断实际成功的 COMMIT 回包、修改输入并尝试并发恢复。独立 psql 查询核对带键和无键重复数据、进度回滚与完成重试。另执行 `bash tests/tls.sh` 验证原有 TLS 行为。
