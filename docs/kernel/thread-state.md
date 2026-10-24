# 线程状态字节镜像

`axon-abi::thread_state` 定义本机状态类型选择器与镜像。General=1，
FloatingPoint=2；其他选择器无效。选择器本身与架构无关，镜像布局由目标内核
的本机架构决定。M1 实现 AArch64，后续架构须提供自己的布局与 HAL codec。
所有字段以小端编码，缓冲区无需对齐；禁止把用户字节直接转换成 Rust 引用。

## AArch64

General 固定 288 字节，无隐含 padding：

| 偏移 | 字节数 | 内容 |
|---|---|---|
| 0 | 248 | x0–x30，每项 u64 |
| 248 | 8 | sp |
| 256 | 8 | pc |
| 264 | 8 | flags，仅 NZCV（31–28 位） |
| 272 | 8 | tpidr_el0 |
| 280 | 8 | tpidrro_el0 |

FloatingPoint 固定 528 字节：

| 偏移 | 字节数 | 内容 |
|---|---|---|
| 0 | 512 | Q0–Q31，每项低 u64 后高 u64 |
| 512 | 4 | FPCR |
| 516 | 4 | FPSR |
| 520 | 8 | 保留，必须为零 |

ABI 的 `to_bytes/from_bytes` 只处理线格式与固定长度，FP 解析另拒绝非零保留
字节。HAL 的 `RegisterImage` 为核心提供不含架构字段名的编解码接口；不分配、
无回调。长度不符时不写输出，decode 必须完整校验后才构造新的寄存器值。

读取 General 可保留导致异常的无效 PC/SP；否则调试器无法查看或修复这类异常。
输出 flags 始终只保留 NZCV。写入 General 拒绝 flags 中其他位，以及非用户区/
未对齐 PC/SP；SP 可等于用户区末端，TLS 与通用寄存器作为普通用户数据保存。
完整解码成功后，Thread 的写入仍需核对 Blocked 状态和 Scope 生命周期。

FP 接受全部 Q/FPCR/FPSR 数据位，私有尾部 padding 始终为零；实际装载沿用
[FP 硬件规则](fpsimd.md)。不要用固定旧硬件掩码丢弃新 CPU 的可选控制位。

本次只固定字节格式与 HAL 编解码。thread_read_state/thread_write_state 的生成
syscall、INSPECT/MANAGE handle 检查及[用户缓冲区复制](user-access.md)接线继续实现；
当前尚未发布这两个调用号。
