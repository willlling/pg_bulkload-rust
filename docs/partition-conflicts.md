# 分区表的分类限额

PostgreSQL 16、17 的声明式 RANGE、LIST、HASH 表可直接作为 COPY 目标，包括多级父表、中间分区和普通叶表。仍只使用原连接、原事务和原来的分类参数。例如在测试库建表并预置一行：

```sql
CREATE TABLE public.events (id int PRIMARY KEY, note text) PARTITION BY RANGE(id);
CREATE TABLE public.events_low PARTITION OF public.events FOR VALUES FROM (0) TO (100);
INSERT INTO public.events VALUES (1, 'old');
```

设置连接环境变量后，指定一个尚不存在的拒绝文件：

```sh
printf '1,new\n2,first\n2,again\nx,bad\n' |
  cargo run --locked -- --schema public --table events --column id --column note \
    --max-duplicate-errors 2 --max-data-errors 1 --rejects events.jsonl
```

最终叶表保留 `(1,old)` 和 `(2,first)`。记录 1、3 计重复，记录 4 计数据错误。超过任一额度会记录超限行，回滚整个导入。分类日志不写原始行、服务端消息或诊断中的对象名。共享限额模式行为不变。

## 识别边界

- 失败的 COPY 回退到保存点后，在二分或记录拒绝前查询系统目录。使用参数绑定的目标 schema、表名匹配 OID，只从分区父表沿未进入分离阶段的声明式分区关系向下走。直接指定子表时不向上扩大范围。普通继承子表不参与路由。
- 23505 必须来自 B-tree 的 `_bt_check_unique`。按诊断中的 schema、表名和约束名定位普通叶表及其实际索引，核对索引归属、有效性和立即唯一性。支持父表主键或唯一约束生成的叶索引和叶表独立唯一索引，不要求名称与父索引一致。唯一性范围由数据库定义，工具不跨分区查重。
- 23514 只接受由 `ExecConstraints` 报告的具名 CHECK。无匹配分区、直接写错叶分区、外键、可延迟唯一冲突、提交失败、无法核验的冲突和目录权限不足均终止。目录核验需要读取 pg_catalog 的 pg_class、pg_namespace、pg_inherits、pg_index、pg_trigger、pg_proc 和 pg_language。
- 依赖可信服务端的结构化诊断和稳定的表结构。导入期间避免并发 DDL、具有写入副作用的函数和自定义错误来源。外部分区、扩展索引方法和其他 PostgreSQL 版本不在验证范围。

## 普通表与触发器

普通表不遍历分区树。普通表上没有启用的用户 INSERT 触发器时，仍按行隔离输入错误。23502、具名 CHECK 和唯一冲突需匹配目标 schema 与表名，定位到单行的重复键按表 OID 核验索引。

在普通表上，若所有未禁用的用户 INSERT 触发器均为不带 WHEN 的 PL/pgSQL 行级 BEFORE 触发器，单行上下文的直接 COPY 诊断也可以隔离。PG16/17 在执行这类触发器时保留 COPY 错误上下文，PL/pgSQL 出错会追加自己的上下文，服务端用换行分隔。客户端只检查上下文是否存在及有无换行，不匹配翻译后的文字，也不输出上下文。输入值自身含换行时，诊断可能同样跨行，此时保守终止。

例如，触发器向同表再插入一条已存在的主键，错误例程、表和索引都与正常重复相同，嵌套上下文能拦截这类误判。语句级 BEFORE 或 AFTER 触发器可在 COPY 行上下文之外报错，例如 AFTER 内部类型转换失败也可能只有一行上下文。遇到这些触发器、带 WHEN 的触发器或其他语言的触发器时，需要分类的数据库错误会终止。分区树（包括直接指定的叶表）仍拒绝对任何未禁用的用户 INSERT 触发器下的数据库错误分类。

成功导入及客户端列数错误无需目录查询。首次成功 COPY 持有的表锁持续到事务结束，从此可复用之后查询到的目标类型及触发器信息。在此之前，保存点回退可能释放表锁，每次失败都需重新查询。普通表每个单行重复冲突另查一次索引。分区目标在每次失败时另查分区树，包括二分重试。大分区树和大量开头坏行会增加成本。

## 回归验证

将对应版本的 PostgreSQL 工具放在 PATH 首位，安装 Python 3 和项目要求的 Rust 工具链，分别执行 `bash tests/postgres.sh`。脚本启动仅监听私有 Unix 套接字的一次性实例，并在独立测试库运行 `tests/partition_conflicts.py`。该测试会调整测试库的目录权限，不要直接对已有实例运行。测试通过 psql 独立查询每个叶表，核对完整值、跨批回滚和分类日志。
