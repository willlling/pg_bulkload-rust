# 用客户端证书和 SCRAM 登录

如果数据库要求双向 TLS，在原有 TCP 命令中同时指定客户端证书链和私钥。保留用于验证服务器的 CA 和一个密码来源。

```sh
PGHOST=db.example.org PGPORT=5432 PGDATABASE=demo PGUSER=importer \
  "$bin" --tcp --ca-file /secure/db-ca.pem --password-file /secure/importer.pass \
  --cert-file /secure/importer-chain.pem --key-file /secure/importer.key \
  --schema public --table notes --column id --column note --header examples/data.csv
```

- `--cert-file` 为 PEM 普通文件，首张是登录角色的客户端证书，接着按签发顺序附上必要的中间证书。服务端须通过 `ssl_ca_file` 信任签发客户端证书的根 CA。
- `--key-file` 只放一把与首张证书匹配的未加密 PEM 私钥（例如 PKCS#8）。使用私有目录和 0600 或 0400 权限，拒绝末级符号链接、非普通文件和任何组或其他用户权限。命令行只传路径，关闭 shell 跟踪。
- 这两个选项只在 `--tcp` 下成对使用。`--dry-run` 仅检查参数组合。省略两项时沿用原有 TCP 或套接字行为。

## 让服务端强制核验身份

客户端仅在服务器请求时发送证书。仅指定文件不能证明服务端要求或核验了客户端身份。管理员可在启用 TLS 的 PostgreSQL 上为对应来源配置匹配的首条 `pg_hba.conf` 规则，例如本机回环测试使用

```text
hostssl demo importer 127.0.0.1/32 scram-sha-256 clientcert=verify-full
```

此例要求受信任的证书链、与角色 importer 相同的证书 CN，以及 SCRAM 密码。遇到 28P01 时检查密码和证书身份。客户端仍校验服务器证书链和 PGHOST，强制 SCRAM-SHA-256-PLUS，不支持仅用证书登录或 IAM 令牌获取。可用 `--system-roots` 替换 `--ca-file /secure/db-ca.pem` 来选择服务端信任根，不影响客户端证书链。

运行 `bash tests/tls.sh` 可在临时集群复现。脚本在原有 TLS 测试后启用上述认证方式，核对写入时的 `pg_stat_ssl.client_dn` 和 `issuer_dn`，测试缺失或错误的证书、私钥、密码以及回滚，并检查进程参数、日志和拒绝文件是否泄露测试凭据。
