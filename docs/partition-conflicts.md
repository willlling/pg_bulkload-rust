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
- 23514 只接受由 `ExecConstraints` 报告的具名 CHECK。无匹配分区、直接写错叶分区、外键、可延迟唯一冲突、提交失败、无法核验的冲突和目录权限不足均终止。目录核验需要读取 pg_catalog 的 pg_class、pg_namespace、pg_inherits、pg_index 和 pg_trigger。
- 触发器内写入目标叶表也可能返回完全相同的唯一冲突诊断。因此，目标树中任一表有未禁用的用户 INSERT 触发器时，需分类的 COPY 错误一律终止，包括可能来自普通行的错误。仅客户端判定的列数错误不查询目录。
- 依赖可信服务端的结构化诊断和稳定的表结构。导入期间避免并发 DDL、具有写入副作用的函数和自定义错误来源。外部分区、扩展索引方法和其他 PostgreSQL 版本不在验证范围。每次需要分类的失败批次（包括二分重试）增加一次目录查询，大分区树或高拒绝率会增加成本。

## 回归验证

将对应版本的 PostgreSQL 工具放在 PATH 首位，安装 Python 3 和项目要求的 Rust 工具链，分别执行 `bash tests/postgres.sh`。脚本启动仅监听私有 Unix 套接字的一次性实例，并在独立测试库运行 `tests/partition_conflicts.py`。该测试会调整测试库的目录权限，不要直接对已有实例运行。测试通过 psql 独立查询每个叶表，核对完整值、跨批回滚和分类日志。
