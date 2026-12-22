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

## 用户调用

`thread_read_state(thread, flavor, buffer, size)` 为编号 5，需要 INSPECT；
`thread_write_state` 同签名、编号 6，需要 MANAGE。buffer 与 size 是完整 u64，
flavor 是 u32。size 必须等于所选本机镜像长度，不提供零长度查询或截断读取。
成功返回空结果，未使用的结果寄存器清零。编号 7 的 `thread_kick(thread)`
需要 MANAGE，用于取消阻塞中的可取消等待；不能代替异常监督的恢复批准。

生成分发器先拒绝 handle/flavor 的非零高位；`ThreadCalls` 再以可信内核时间
核对 handle 代数、到期、撤销、Scope、权限及实际 Thread 类型，然后解析选择器
和长度。实际读写仅接受活跃 Scope 中的 Blocked 目标。错误分别保留 BAD_HANDLE、
ACCESS_DENIED、INVALID_ARGS 和 BAD_STATE，不将权限错误伪装成用户复制错误。
Basic 未绑定原生线程后端，单独接收这三个调用时返回 BAD_STATE。

HAL 提供固定大小、零初始化的栈上 Buffer，无临时堆分配。写入先完整取得用户
字节并校验，最后在 Thread 内重新检查状态/生命周期后替换镜像；不发布部分输入。
读取先保存目标镜像，再复制到调用者缓冲区；硬件复制中途出错可以留下输出前缀。
用户地址不转换成内核指针，完整范围、VMAR 权限和实际 EL0 访问均经过
[用户复制入口](user-access.md)；未映射/只读输出/越界返回 INVALID_ADDRESS。

原生适配器在复制外逐页 fault，处理匿名页和 CoW。需要分页器时先结束 Scope
临时借用，park 调用者并登记映射/VMO 复合等待；根表不活动，未持有资源锁。
供页后重试整个调用，重新核对权限、目标状态并重新读入/生成全部字节。原始调用号
和参数在 SVC 后只捕获一次，监督者对调用者返回快照的编辑不能改变已提交的请求。
完成时只写回结果寄存器，其余合法编辑继续保留。kick 取消等待返回 CANCELED；
目标不会因不完整、非法或取消的写输入而改变。普通用户缺页仍重试故障指令。

原生验收从真实 EL0 发起这些调用，覆盖跨页的整数/FP 全字段往返、FP 编辑实际
装载、权限优先、选择器/长度/地址拒绝、输出供页、两页输入逐次供页、取消和非法
输入不修改目标、返回快照编辑不改请求、等待中关闭 handle 或解映射。最终检查
线程退出以及 Scope 配额、页帧、slab 和页表全回收。
