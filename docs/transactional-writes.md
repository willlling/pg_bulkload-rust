# 单事务替换与按键更新

默认仍用普通 COPY 追加。以下两个选项只能单独使用，要求显式指定 schema、表和列。只接受无表头的 CSV，不猜测第一条记录是否为标题。不能与控制文件、表头选项、离线检查、错误额度、拒绝文件、分批提交、续传或并行解析组合。空输入报错。只含标题的文件请勿作为数据传入，纯文本列可能接受标题本身。

在自己的临时测试库建表，使用 README 中的连接设置。

```sql
CREATE TABLE public.notes (
    id integer PRIMARY KEY,
    note text,
    owner_name text DEFAULT 'guest'
);
INSERT INTO public.notes VALUES (1, 'old', 'alice');
```

```sh
notes() {
    target/debug/pg-bulkload-rust --schema public --table notes \
        --column id --column note "$@"
}
printf '1,a\n2,b\n1,c\n' | notes --upsert notes_pkey
# read=3 accepted=3 rejected=0 committed=2
psql -X -c 'TABLE public.notes'
printf '3,new\n' | notes --truncate
# read=1 accepted=1 rejected=0 committed=1
```

第一次导入后 1 的 note 为 c，owner_name 仍是 alice。2 的 owner_name 使用默认值 guest。第二次导入后仅保留 3。

## 写入规则

- 事务开始后锁定目标并检查目录，使用临时表接收 COPY。整个文件的 CSV、列数与类型转换检查通过，且至少有一行，才开始写目标。需要为暂存、排序和事务预留空间。
- `--truncate` 使用 `TRUNCATE TABLE ONLY … CONTINUE IDENTITY RESTRICT`，再按输入顺序插入全部记录。重复键会导致失败。持有 ACCESS EXCLUSIVE 锁，包括等待读取 stdin 期间，会阻塞普通查询。注意 PostgreSQL 的 TRUNCATE 对早先取得快照但尚未访问该表的事务不具备 MVCC 安全性。
- `--upsert 约束名` 使用 SHARE ROW EXCLUSIVE 锁，阻塞并发写入。按目标表内的精确约束名执行 ON CONFLICT DO UPDATE。只支持不可延迟的主键或 UNIQUE 约束，可为复合键。所有键列都要提供，输入键不能为 NULL。键类型限 smallint、integer、bigint、text、varchar、uuid，使用内置默认操作符类与列本身的排序规则。不推断独立唯一索引，不接收 SQL 表达式。
- 暂存表为每条记录生成递增序号。相同键跨 COPY 批次也只取原文件最后一条。只更新明确提供的非键列，至少提供一个。显式 NULL 会写入 NULL。插入时缺省列使用目标默认值。目标 CHECK、NOT NULL、外键及其他唯一约束等只检查最终写入的记录，冲突导致整次失败。更新也需要候选插入行满足 PostgreSQL 插入要求。
- 成功时 read 和 accepted 为输入记录数，committed 为已确认的插入或更新行数，包含值未变化的更新。失败按 README 的事务结局报告。COMMIT 确认丢失时结果未知，程序不自动重试，须独立核实数据。

## 使用边界

只支持 UTF8 库中的独立普通表，包括 UNLOGGED 表。排除系统和临时 schema、分区与继承关系、视图、规则、用户触发器、行级安全及被外键引用的表（包括自引用）。不可指定身份列、生成列或保留列名 `__bulkload_ordinal`。使用可信的 schema 和默认值、函数、类型及约束，导入期间避免并发 DDL。需要数据库 TEMP、schema USAGE、表级 SELECT 和 INSERT，以及对应的 TRUNCATE 或 UPDATE 权限。序列等附加权限由服务器执行时检查。

沿用导入锁等待上限，锁持有至事务结束。回滚恢复表数据，不重置序列。即使更新已有行或写入失败，默认值和身份序列仍可能消耗序号。数据库函数的外部副作用无法靠事务撤销。

运行 `bash tests/postgres.sh` 在自动创建的私有库中复验，包括模拟服务端提交成功后丢失确认。
