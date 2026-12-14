# 按 CSV 表头匹配列名

在已配置 PGHOST、PGDATABASE 和 PGUSER 的一次性 UTF8 测试库中运行。每次导入只使用文件或标准输入中的第一条逻辑记录作为表头。无表头数据请继续逐个指定 `--column`，客户端无法区分恰好全是合法列名的数据行和真正的表头。

```sh
cargo build --locked
bin=target/debug/pg-bulkload-rust
psql -X -v ON_ERROR_STOP=1 -c 'CREATE TABLE public.map_demo (
    "Id" integer PRIMARY KEY, "说,明" text, extra text,
    source text NOT NULL DEFAULT current_user,
    doubled integer GENERATED ALWAYS AS ("Id"*2) STORED)'
printf '"说,明",Id\n"你好,世界",7\n第二条,8\n' |
  "$bin" --schema public --table map_demo --map-header
psql -X -c 'SELECT "Id", "说,明", extra IS NULL, source = current_user, doubled
            FROM public.map_demo ORDER BY "Id"'
```

应提交两行。编号 7 和 8 分别对应「你好,世界」和「第二条」，两项布尔值均为真，计算列为 14 和 16。把表头中的 `Id` 换成 `id` 会在读取数据行前失败。也可以在命令末尾提供文件路径。

- 表头沿用 CSV 分隔符、引用符、转义、换行和 4 MiB 记录限制。`--null` 仅用于数据。按解码后的 UTF-8 名称精确匹配，保留空格、大小写和 Unicode 原貌。每列 1–63 字节，最多 1600 列。空输入、空名、重复名、超长名均失败。列名独立引用，COPY 按输入顺序接收数据。
- 在线模式在同一事务中对目标取得 ROW EXCLUSIVE 锁（建议授予表级 INSERT，只有列权限可能不足），核对普通表或分区表的列。未知列、缺少无默认值的 NOT NULL 列、显式提供生成列或任意 identity 列均失败。请省略生成列和 identity，由数据库计算。序列取值不会随事务回滚，批次失败或重试可能造成编号间隙。省略的普通列取默认值，无默认值时取 NULL。为避免猜测域约束，不支持省略无列级默认值的域列。默认表达式、约束、触发器及实际写入权限仍由 PostgreSQL 在执行时检查。
- `--dry-run` 仅离线检查参数、表头语法与名称长度和唯一性、CSV 结构及宽度。不会查询表、检查名称是否存在或验证缺省列、类型和约束。仅有合法表头时数据计数为零。
- 不可与 `--column`、仅跳过表头的 `--header`、`--control` 或记录原始行的 `--max-errors` 共用。可使用 `--max-data-errors` 或 `--max-duplicate-errors` 配合 `--rejects`，表头错误始终终止。拒绝日志的 record 从首条数据计 1，line 从文件第一行计 1，包含表头和字段内换行。仅支持整次事务，不支持分批提交或检查点续传。
