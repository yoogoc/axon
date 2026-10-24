# 原生 syscall 描述与生成

`libs/axon-abi/syscalls.toml` 是调用号、参数、返回值、所需权限与错误集合的单一来源。
构建工具 `tools/syscall-gen` 严格解析它，为三个 crate 分别生成代码：

- `axon-abi::syscall`：调用号常量、可枚举的签名/权限/错误元数据、请求编码和结果解码。
- `axon-syscall`：架构无关的 `Handler` trait、参数验证和 `match` 分发。
- `axon-sys`：每个调用的 `unsafe fn` 原始封装；aarch64 裸机目标执行 `svc #0`。

生成内容写入 Cargo `OUT_DIR`，不提交派生源文件。三个构建脚本都追踪同一描述文件。
TOML/serde 只在宿主构建时运行，`axon-abi` 仍是无运行时依赖、禁止 unsafe 的 `no_std`
crate。`axon-syscall` 同样禁止 unsafe，纳入 `xtask check-arch`。

## 第一组调用

| 编号 | 签名 | handle 所需权限 | 额外错误 |
|---|---|---|---|
| 0 | `clock_get() -> Instant` | 无 | 无 |
| 1 | `handle_close(handle) -> ()` | NONE | BAD_HANDLE |
| 2 | `handle_dup(handle) -> Handle` | DUP | BAD_HANDLE、ACCESS_DENIED、NO_MEMORY、NO_RESOURCES |
| 3 | `handle_revoke(handle) -> ()` | REVOKE | BAD_HANDLE、ACCESS_DENIED |

`clock_get` 表示从启动单调时钟纪元起的纳秒数。所有调用还包含共同错误
`INVALID_ARGS`、`BAD_STATE`、`NOT_SUPPORTED`。数字显式指定，不依赖文件中的排序；
已发布编号不应更改或复用，新增调用随其功能实现追加。完整 M1 syscall 集仍待接入。

权限元数据不是授权令牌。具体 `Handler` 必须在操作当下，依据调用进程的存活
handle 表检查代数、撤销、到期时间及所需 rights；仅解码出 `Handle` 不能授予访问权。
关闭操作遵循 handle 表的清理语义：无需操作权限，允许关闭仍占槽位但已过期的 handle。
生成器要求每个 handle 参数都显式声明所需权限，允许空列表表示 NONE。
错误集合描述处理器契约；解码器保留未知负错误码，以支持后续内核增加错误。

## 线格式

一般调用使用 x8 中完整的 64 位调用号，x0–x7 中最多八个参数。单个标量占一个
64 位寄存器；`u32`、`Handle`、`Rights` 的高 32 位必须为零，Rights 未知位被拒绝。
数字不会先缩窄再分发，带高位的调用号不会误命中低编号。当前 schema 只支持整数、
handle、rights 和 instant；新增用户地址或结构体必须先定义其线格式及验证规则。

返回 x0 是有符号 64 位 Status，x1–x7 最多七个附加值。成功清零未使用的返回
寄存器；错误清零全部附加寄存器。处理器错误地返回 `Err(OK)` 会变为 BAD_STATE；
用户端也拒绝正数 Status 和超过目标字段宽度的成功结果。未使用的输入寄存器被
忽略。一般调用保留 x8–x30、用户 SP/TLS/条件标志和 SIMD 状态；IPC 的额外寄存器
载荷协议随 T1.10 单独接入。

用户库的 SVC 汇编将 x0–x7 声明为输入/输出，不声明 `nomem` 或 `readonly`，以免
编译器跨 syscall 错误重排用户内存操作。宿主平台的封装只返回 NOT_SUPPORTED，
不会向 macOS/Linux 发出 Axon 调用。x86_64 陷入后端等待 M4。

## 验证与接线边界

宿主测试覆盖四个调用的双向编码、固定编号、权限元数据、错误清零、未知负错误、
畸形结果和 30,000 组高位 handle 拒绝。生成器拒绝重复编号/名称、未知字段/类型/
权限/错误、缺少权限声明、重复参数及超过 8 入/7 出的签名，并验证最大寄存器
签名生成的 Rust 语法和文件重排的确定性。宿主用户库另有不执行 SVC 的测试。

当前交付生成与分发基础；生产 Process 处理器、EL0 SVC 到该分发器的接线，以及
用户指针到 INVALID_ADDRESS 的转换仍待后续功能点实现。这里的宿主往返测试使用
测试处理器，不能替代进程能力检查或真实用户 syscall 的验收。
