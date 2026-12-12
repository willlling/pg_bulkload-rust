# Release 与 COPY 基准

在仓库根目录以非 root 用户运行。需要 Rust 1.94.0、Python 3.9+、PATH 内同版本的
initdb、postgres、pg_ctl、psql，Linux 还需 GNU /usr/bin/time。

```sh
bash benchmarks/release.sh
python3 benchmarks/benchmark.py
python3 benchmarks/benchmark.py --rows 1000000
```

独立的 Release checks 工作流仅在以 main 为目标的 PR 和推送到 main 时运行。
在 Ubuntu 24.04 x86_64 和 macOS 15 arm64 执行
`cargo build --release --locked` 并用产物离线读取 examples/data.csv，断言读取和接受
4 行、拒绝和提交 0 行。仅 Linux 在 CI 跑默认规模的数据库基准（PostgreSQL 16）。
两个平台各编译一次 release，Linux 基准复用该产物。环境、目标和数据见 Actions 步骤日志，速度和内存均无通过阈值。

脚本清除继承的数据库连接设置，在 /tmp 私有目录初始化独立 UTF8 集群，仅允许私有
Unix 套接字 trust，关闭 TCP。保留默认持久性设置，抑制预期类型错误的服务端日志。
正常或异常退出时停库并删除目录，强制杀进程或断电可能留下临时文件。

每组从种子 1729 生成递增整数和含中文、逗号、随机十六进制串的文本。
依次向 psql COPY FROM STDIN 和 Rust stdin 提供同一文件，每次先清空同一张
`public.notes(id integer PRIMARY KEY, note text)`。各用一个事务，psql 以单条
COPY 隐式提交，Rust 显式提交多个批次。分别核对客户端输出、表行数和按 id 排序
导出的 CSV 全部字节。混合组每千行将一个 id 换为 bad，全坏组固定 256 行，
两组都检查 Rust 拒绝文件的行号、原文和 SQLSTATE 22P02。原生 COPY 在首个
错误处中止，断言错误码与空表，不能以文件行数计算失败吞吐。

## 本地单次样例

macOS 27.0.1，aarch64-apple-darwin，Rust 1.94.0，PostgreSQL 17.9。

|组|客户端|输入|提交|拒绝|秒|输入行/秒|客户端峰值 KiB|
|---|---|---:|---:|---:|---:|---:|---:|
|干净|psql|100000|100000|0|0.132913|752374|2160|
|干净|Rust|100000|100000|0|0.245344|407590|8896|
|对照|Rust|10000|10000|0|0.033489|298609|8128|
|混合|Rust|10000|9990|10|0.094142|106223|8960|
|混合|psql|10000|0|中止|0.009699|—|2176|
|小对照|Rust|256|256|0|0.010992|23290|6880|
|全坏|Rust|256|0|256|0.091298|2804|7280|
|全坏|psql|256|0|中止|0.006255|—|2144|

在这次运行中，混合和全坏的 Rust 耗时分别约为同规模干净输入的 2.8 和 8.3 倍，
包含保存点、二分重试和拒绝文件写入。另一次只放大干净组至百万行，两者均完整提交，
psql 1.260755 秒（793175 行/秒、2176 KiB），Rust 2.782233 秒（359424 行/秒、9424 KiB）。

墙钟从启动客户端到进程退出，含连接、提交或回滚，排除生成、建表和结果校验。
Linux 包含 GNU time 启动开销，以 %M 读取客户端峰值 RSS，macOS 用 wait4 的
ru_maxrss 字节数除以 1024。均不计 PostgreSQL 服务端和 Python 驱动内存。
固定顺序、缓存、并发负载及小样本启动开销会影响数字，不能据此估算生产容量。
