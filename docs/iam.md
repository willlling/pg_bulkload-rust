# 外部 IAM 短期令牌

仅用于受信任、以 PostgreSQL 密码消息接收短期令牌的服务。先确认服务端支持这种认证流程，已为目标角色启用 IAM，并核实数据库端点、端口、角色、签发区域及 CA。客户端无法从密码挑战判断服务是否真的在验证 IAM，也无法区分静态密码和令牌。只向有权接收完整令牌的端点连接。

## 准备与导入

由调用方用受信任的签发工具在导入前取得新令牌，直接写入私有目录中的专用文件。使用 0700 目录、077 umask，检查 ACL，不要经由命令行参数、环境变量、终端输出或调试日志传递令牌。示例假设文件已就绪。

```sh
unset PGPASSFILE PGPASSWORD PGBULK_PASSWORD
PGHOST=db.example.org PGPORT=5432 PGDATABASE=demo PGUSER=importer \
  target/debug/pg-bulkload-rust --tcp --ca-file /secure/db-ca.pem \
  --iam-token-file /secure/iam.token \
  --schema public --table notes --column id --column note --header examples/data.csv
```

- 文件必须是当前有效用户所有的普通文件，权限 0400 或 0600，拒绝末级符号链接。令牌为 1 到 65536 字节的可打印 ASCII，不含空白，可另带一个结尾 LF 或 CRLF。超长、多行、空值、NUL 均失败，不截断。服务端可能有更小的长度上限。
- 该选项要求在线 TCP，禁止同时指定普通密码来源、PGPASSFILE、PGPASSWORD、PGBULK_PASSWORD（包括空值）、`--pool-scram`、客户端证书或 `--dry-run`。参数只接收文件路径。程序不执行命令，不签发、不缓存到磁盘、不刷新或删除令牌。调用方负责及时清理文件。轮换时用新文件原子替换，再启动新进程。已建立的连接不会重读文件。
- rustls 验证证书链、有效期及 PGHOST 身份后，首帧必须恰为 PostgreSQL v3 的 AuthenticationCleartextPassword（R，长度 8，认证码 3）。这会在 TLS 内发送完整令牌，没有 SCRAM 通道绑定。拒绝 trust、MD5、所有 SASL、前置通知及畸形帧，不回退到普通密码或未加密连接。普通 TCP 仍要求 SCRAM-SHA-256-PLUS，会话池模式仍仅接受标准 SCRAM。
- 登录失败时检查端点、证书、签名、权限和有效期。28P01 只表示凭据被拒，不能据此判定过期。重新导入前按原有事务或检查点回执核对进度。令牌不参与检查点绑定。

[AWS RDS 的 IAM 连接说明](https://docs.aws.amazon.com/AmazonRDS/latest/UserGuide/UsingWithRDS.IAMDBAuth.Connecting.html)给出的令牌有效期为 15 分钟，过期后新连接会被拒绝。[PostgreSQL 示例](https://docs.aws.amazon.com/AmazonRDS/latest/UserGuide/UsingWithRDS.IAMDBAuth.Connecting.AWSCLI.PostgreSQL.html)使用签发时的实例端点和 verify-full。本工具只读取外部签发结果，签名、时效、撤销及权限判定由服务端负责。

## 验证范围

按 README 准备临时 PostgreSQL 16 或 17，运行 `bash tests/tls.sh`。脚本自动执行 `tests/iam.py`，以本地 hostssl password 规则和随机长字符串模拟令牌。核验加密导入、轮换后拒绝旧值、新值登录、互斥及文件限制、拒绝日志和分批回执脱敏。回环协议夹具检查错误 CA、名称不符、拒绝 TLS、错误认证挑战及反射令牌的登录错误。未连接云端，未验证真实签发、云端认证协议、过期或撤销。
