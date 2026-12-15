# 固定导入会话的时区

不传 `--timezone` 时沿用 PostgreSQL 登录后的 `TimeZone`，包括数据库和角色的默认设置。不同角色导入相同的无偏移时间到 `timestamptz`，可能得到不同的时刻。迁移前用导入角色连接目标库执行 `SHOW TimeZone`，确认数据来源的时间约定。若文件记录 UTC，就传 `--timezone UTC`。若文件记录当地时间，应指定对应地区。请先在空测试表核对 epoch，切换选项不会修正旧行。

沿用 README 的连接设置，在测试库执行以下示例。

```sh
psql -X -v ON_ERROR_STOP=1 -c 'CREATE TABLE public.moments(instant timestamptz, wall timestamp)'
printf '%s\n' '2024-07-01 23:30:00.123456,2024-07-01 23:30:00.123456' |
  cargo run --locked -- --schema public --table moments --column instant --column wall \
    --timezone America/New_York
psql -X -c "SELECT instant AT TIME ZONE 'UTC', extract(epoch FROM instant), wall FROM public.moments"
```

第一列为次日 UTC 的 `03:30:00.123456`，最后一列仍是原日的 `23:30:00.123456`。查询客户端的时区可改变 `timestamptz` 的显示形式，比较绝对时刻时请核对 epoch。

## 允许的值

- 只传一次。支持 `UTC`，以及服务器 `pg_catalog.pg_timezone_names` 中大小写完全一致的分层 IANA 名称，例如 `Asia/Shanghai`、`America/New_York`。每段以 ASCII 字母开头，只含 ASCII 字母、数字、下划线、加减号，总长最多 255 字节。排除 `posix/` 和 `right/` 树。别名依赖服务器的时区库。推荐地区名，注意 `Etc/GMT+5` 按约定指 UTC−05。
- 不接受 `CST` 等缩写、裸偏移、POSIX 规则、空白或控制字符。控制文件仍用原有语法，时区只从命令行指定。Socket 和 TLS 连接均适用。`--dry-run` 离线只检查参数格式和 CSV，不检查服务器是否有该名称，也不解析时间值。
- 使用专用会话。连接后、COPY 前按服务器目录匹配名称，调用参数化的 `set_config` 并回读 `SHOW TimeZone`。失败即停止，不消耗坏行额度。不改数据库、角色或其他连接。请勿使用会切换后端的事务池，避免触发器或函数在导入期间修改设置。会话时区也会影响依赖它的默认表达式和函数。日期顺序仍默认 YMD，另见[日期说明](date-order.md)。

## 特殊时间

- `timestamptz` 输入带显式数字偏移时按该偏移确定时刻。无偏移时使用会话时区。纽约冬季通常为 UTC−05，夏季为 UTC−04。规则取决于服务器时区数据版本。
- 夏令时跳过或重复的当地时间遵循 PostgreSQL 的解析规则。例如纽约 `2024-03-10 02:30` 按跳转前的 −05 解释，`2024-11-03 01:30` 按回拨后的 −05 解释。要确定重复小时中的第一次，请写 `2024-11-03 01:30-04`。相对值如 `today`、`now` 仍由服务器求值，固定时区无法保证重跑得到相同结果。
- `timestamp without time zone` 保存日历日期和钟点，输入中的数字偏移会被忽略。客户端不重写 CSV，微秒精度服从目标类型。
