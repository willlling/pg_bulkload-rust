# 用 PGPASSFILE 为 TCP 导入选择密码

在可信私有目录中准备密码文件（建议权限 0600 或 0400）。只把文件路径传给命令，密码由密钥管理工具写入文件。示例假设目标表和角色已配置好。

~~~sh
PGHOST=db.example.org PGPORT=5432 PGDATABASE=demo PGUSER=importer \
PGPASSFILE=/secure/import.pgpass \
  target/release/pg-bulkload-rust --tcp --ca-file /secure/db-ca.pem \
  --schema public --table notes --column id --column note --header examples/data.csv
~~~

- TCP 只选一种来源。设置 PGPASSFILE 后不要再给 --password-file 或 --password-env，冲突或空路径都会报错。原有 --password-file 仍只读单个密码，PGBULK_PASSWORD 仍需 --password-env 才生效。
- 不查找主目录中的 .pgpass，忽略 PGPASSWORD。Unix socket 忽略 PGPASSFILE。--dry-run 仅检查选项和来源选择，不打开凭据文件。
- 仍须用 `--ca-file` 或 `--system-roots` 选择信任根，校验证书链和主机名，默认要求 SCRAM 通道绑定。文件在发起网络连接前读取，凭据只用于验证过的 TLS 连接。

## 匹配顺序

按 [PostgreSQL 16](https://www.postgresql.org/docs/16/libpq-pgpass.html) 和 [17](https://www.postgresql.org/docs/17/libpq-pgpass.html) 的密码文件格式，每行依次为 `主机:端口:数据库:角色:密码`。

1. 前四项与 PGHOST、PGPORT（缺省 5432）、PGDATABASE、PGUSER 按原始文本逐项区分大小写匹配，不做 DNS 解析替换或空白修剪。数据库和角色须非空。
2. 前四项中整项为 `*` 才是通配符。先写具体条目，再写宽泛的条目。只用首条匹配，密码为空、认证失败或没有匹配均报错，不继续尝试。
3. `\:` 表示冒号，`\\` 表示反斜杠，`\*` 匹配字面星号。与 libpq 一样，反斜杠转义下一个字符，密码到首个未转义的冒号或行尾为止。例如 IPv6 回环地址写作 `\:\:1`。
4. 跳过行首为 `#` 的注释、空行及字段不足的行。支持 LF、CRLF 和没有末尾换行的最后一行。

## 安全边界与验证

本工具额外要求扫描到的行是无 NUL 的 UTF-8，每个物理行最多 8192 字节（含换行符和注释行），密码须非空且不含 CR 或 LF。拒绝打开失败、末级符号链接、非普通文件、组或其他用户有任何权限的文件。请保护父目录并只使用可信本地路径。原单密码文件的 4096 字节限制不变。

把对应版本的 PostgreSQL 工具放在 PATH 首位，用普通用户运行 `bash tests/tls.sh`。脚本会在随机回环端口创建临时集群，用合成角色和 `psql -Xw` 对照登录结果，检查错误首条、文件保护、TLS、拒绝记录和事务回滚，退出时清理。
