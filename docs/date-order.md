# COPY 日期顺序与升级

旧版本沿用连接的 DateStyle。同一份 CSV 中的 `01/02/2025` 在 MDY 角色下会导入 1 月 2 日，在 DMY 角色下会导入 2 月 1 日。新版本默认固定 YMD，让这种月日难辨、四位年份在末尾的输入报错。建议源文件使用四位年份开头的 `YYYY-MM-DD`，升级前尤其要核查两位年份。

| 命令行参数 | `01/02/2025` 写入 date | `01/02/03` 写入 date |
| --- | --- | --- |
| 省略或 `--date-order ymd` | 22008，日期超出范围 | 2001-02-03 |
| `--date-order mdy` | 2025-01-02 | 2003-01-02 |
| `--date-order dmy` | 2025-02-01 | 2003-02-01 |
| `--date-order server` | 取决于连接 | 取决于连接 |

如果已知来源采用月/日/年或日/月/年，分别指定 `mdy` 或 `dmy`。需要沿用旧行为时指定 `server`，此时不同角色仍可能得到不同结果。参数只接受表中的小写值，重复或未知选项值在连接前报错。

固定顺序使用 [SET LOCAL](https://www.postgresql.org/docs/17/sql-set.html) 在导入事务内、首个批次保存点之前仅设置 DateStyle 的顺序部分，保留 ISO、SQL 等输出样式。设置适用于后续各批和保存点重试，提交或回滚后失效。严格模式下日期错误会回滚整次导入，启用隔离时仍按原有错误码与限额处理。

- [PostgreSQL 日期解析器](https://www.postgresql.org/docs/17/datatype-datetime.html)仍接受多种格式，包括部分有歧义的短年份。客户端不猜测每行的格式，也不强制 ISO。
- CSV 里的普通文本、日期和时间戳字符串都不经客户端日期改写。写入 text 时保留字段值。写入 timestamp 或 timestamptz 时，服务端解析其中的日期也可能受顺序影响。未固定 TimeZone，缺少时区的时间戳写入 timestamptz 时仍可能因服务器设置而不同。
- 默认表达式、函数和触发器仍按 PostgreSQL 规则执行，可观察事务内的 DateStyle，也可能自行更改设置。依赖日期转文本的逻辑也应在升级前验证。
- `--dry-run` 仅离线校验参数、CSV 结构和列数，不执行服务端类型转换，不能证明日期有效。

运行 `bash tests/postgres.sh` 时请将同版本的 psql 和服务器工具放入 PATH。CI 在 PostgreSQL 16 和 17 上通过独立 psql 连接核对两种角色、各选项、回滚和重试结果。
