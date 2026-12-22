# 异常入口与用户上下文

## CPU 入口区和 TLS

安装异常向量前，HAL 初始化永久映射的 BSP 入口区，并让 TPIDR_EL1 固定指向它。
入口区保存两个暂存寄存器、当前内核栈边界、应急栈顶、只读用户 TLS 的影子值和
逻辑 CPU ID。诊断和栈切换通过当前 CPU 的入口区访问栈边界，不再使用全局栈边界。
当前仍只初始化 BSP；从核入口、每 CPU 调度状态和应急栈分配随 T1.8 实现。

异常入口暂借 TPIDRRO_EL0 保存 x0，经 TPIDR_EL1 找到入口区后保存 x1/x0，立即
从内核影子恢复 TPIDRRO_EL0。随后检查内核栈余量，再保存完整 TrapFrame；检查前
不写栈，溢出转到入口区记录的应急栈。暂存窗口保持异常屏蔽且只访问永久映射入口
存储，不能插入可能缺页的操作、回调或中断开放。影子值必须与内核写入的只读 TLS
保持一致；EL0 不能独立修改 TPIDRRO_EL0。

`context::set_user_tls` 在 IRQ 屏蔽期间更新影子和两个用户 TLS 寄存器，仅操作整数，
不解引用 TLS 地址。上下文切换保存/恢复 TPIDR_EL0 与 TPIDRRO_EL0，先更新目标
影子再恢复目标寄存器。新上下文从零 TLS 开始，销毁与槽位复用不会继承旧值。
TPIDR_EL0 将允许用户代码直接修改，因此保存读取实际寄存器而非只保存启动值。
用户 TLS 属于线程上下文的约定也可对照 [Linux ARM64 线程切换](https://github.com/torvalds/linux/blob/master/arch/arm64/kernel/process.c)。

原生上下文测试在两个栈之间切换 100 次，为各自设置不同 TLS，并各触发 100 次
BRK，验证 x0–x30、CPU 入口指针和 TLS 完整恢复。既有栈溢出、抢占、用户复制
修复表和页表用例继续通过；此项尚不表示已经执行 EL0 指令或完成 SMP 验收。

## EL0 整数上下文

`hal::user_context::run` 恢复 x0–x30、SP_EL0、PC、NZCV 与用户 TLS，通过 ERET
进入 AArch64 EL0t。任一 EL0 异常将整数状态和分类后的事件带回同一个内核调用点。
这样上层可在自己的内核栈中处理 SVC、缺页或 IRQ，再决定恢复执行、等待或退出，
不需要把进程调度/资源策略放入异常汇编。

状态先校验 PC 的用户范围与四字节对齐、SP 的用户范围与十六字节对齐。初始状态
只设置指定的两个启动参数，其余寄存器清零；调用方提供的 flags 只保留 NZCV。
EL0t、IRQ/FIQ/SError 不屏蔽、PAN 按 CPU 能力开启、UAO 清零均由 HAL 固定，不能
通过寄存器写入接口选择 EL1 或关闭抢占。输入无效时不进入用户态、不修改状态。

进入前要求 IRQ 已屏蔽、未持有自旋锁、已有受管用户根且没有正在运行的 EL0 返回
记录。汇编在当前内核栈保存内核 callee-saved 寄存器、TLS、原 SP_EL0、状态输出
指针和内核返回状态，再把该记录发布到 CPU 入口区。用户态使用自己的 SP_EL0，
异常始终在保留的 SP_EL1 上建帧，因此用户 SP 置零也不会导致内核写用户栈。

退出只接收 EL0 AArch64 的向量，核对 TrapFrame 紧邻保留的内核返回记录且位于
当前内核栈范围内；保存用户状态、清除 CPU 返回记录，再经固定 EL1h 恢复点返回。
内核 callee-saved 寄存器、TLS、SP_EL0 和中断屏蔽状态恢复，用户修改的 TPIDR_EL0
另保存在用户状态中。IRQ/FIQ 不携带过期 ESR，SVC 等非访存异常不携带过期 FAR；
SError 保留有效 ESR。普通 EL1 异常继续原处理路径，用户复制修复表也保持独立。

该入口目前是 unsafe HAL 边界：调用方拥有已激活根表及其全部存储，保证与 Rust
引用的内存不别名。返回 IRQ 时尚未确认/EOI，调用方必须分发；在可能调度/阻塞前
先停用用户根，恢复该线程后再安装它。原生验收遵守此协议，经现有内核 IRQ 处理器
完成确认和调度。[syscall 分发器](syscalls.md)已通过寄存器视图接通并完成固定程序的
真实 EL0 往返验收；VMAR 已提供[安全所有权入口](user-execution.md)，其内部只允许
单次异常返回前保留地址空间锁，先停用根再释放锁。生产循环与异常 Port
监督协议现已接通，见下节。FP/SIMD 首次使用由 HAL [惰性恢复](fpsimd.md)并重试；
内核入口仍禁用 FP，EL1 的意外浮点指令继续报告异常。

原生 RX 程序验证全部初始 GPR、三个连续 SVC 的状态往返、TLS 指令和真实用户栈
访问；分别触发读缺页、RO 写入并在映射修复后重试同一指令，还覆盖 NX、未定义/
特权指令、FP 陷入、无效用户 SP 和用户循环的 IRQ 返回。此项证明实际 EL0 执行，
不是 AT 诊断；缺页修复仍由 HAL 测试直接改表，不代替 VMAR fault 或用户 syscall 验收。

## 异常 Port 与恢复

Process 可通过可信内核接口 `bind_exception_port(Some(port))` 绑定一个 Port，
`None` 解除绑定。用户调用 `proc_bind_exception_port` 检查进程 MANAGE 与非空
Port 的 SIGNAL 权限，INVALID 表示解除；内部 Arc 不是用户权限凭证。
绑定元数据与等待队列记账到被监督进程 Scope，Port 本身
可属于另一监督者 Scope。新绑定在进程锁外分配，失败保留原绑定；发布后在锁外
撤销旧绑定并唤醒等待者。普通 ProcessResources 租约不额外持有异常绑定。

无法修复的缺页与未处理同步异常先保存 Thread 整数快照并进入 Blocked，再投递
`ExceptionReport { thread, sequence, kind, syndrome, address, pc }`。序号在线程内
递增且不回绕，报告保持在 Thread 状态中，Port 满时不会丢弃。HAL 单独提取报告
元数据，分类未定义指令、读/写/取指错误、对齐、断点与其他异常；FnV 或非访存
异常的地址置零，PC 保留实际故障位置。对齐类别参考 [Linux arm64 ESR 定义](https://kernel.googlesource.com/pub/scm/linux/kernel/git/torvalds/linux/+/3424d8c18a7da1010d03391a22e728b857d0d5c5/arch/arm64/include/asm/esr.h)。

报告装入既有 56 字节 PortPacket，不增加队列元素尺寸：

| 字段 | Exception 包含义 |
|---|---|
| key | Thread koid |
| kind | PacketKind::Exception |
| signals | 非零恢复序号，此包不使用 Signal 位掩码 |
| data[0] | ExceptionKind 数值 |
| data[1..=3] | syndrome、address、pc |

`ExceptionReport::from_packet` 拒绝错误包类型、零 koid/序号和未知类别。序号用于
匹配一次恢复，不授予权限。监督者可以读取/修改 Blocked 快照、修复映射，然后
调用 `thread_resume_exception(thread, sequence)`，经 MANAGE 检查后进入可信
`Thread::resume_exception(sequence)`。
仅已投递、尚未回复且序号匹配的异常接受恢复，普通 kick 不授权继续执行。投递时
Thread 锁串行化入队与 delivered 标志，释放 Thread/binding/Port 锁后才通知读者，
因此读者同步回复时已能读取完整快照并恢复，不会看见半发布的报告。

循环先停用用户根，再以 IRQ 屏蔽覆盖条件检查与 BSP block。投递前等待 Port
Writable；投递后等待 Port Closed；两者同时订阅绑定撤销，任一来源改变都能唤醒。
复合登记间更换绑定保留通知状态，不会滞留在旧 Port。更换后保留寄存器编辑，
分配新恢复序号并向新 Port 重新报告；旧队列中的包可被读取，但旧回复不会批准
新一轮异常。每轮最多入队一次，普通唤醒不产生重复报告。

解除绑定、Port 最后 handle 关闭或其 Scope 销毁时，未完成监督的进程以 PEER_CLOSED
终止。未绑定监督者的原始异常保留原回退退出原因；明确线程/进程/Scope 停止保留
已有首个退出码。存储分配失败也走终止/回收路径，不留下无人唤醒的任务。报告与
等待登记随恢复或停止释放，线程终止信号仍由 Runner 确认发布。

宿主测试覆盖背压、立即回复的重入、重复/过期恢复拒绝、更换/解除绑定、逐次
分配失败与配额回滚，以及绑定分配/复合登记中途的销毁竞争。原生测试覆盖两次
连续异常的整数修复、非法指令、缺失映射、只读写入、断点、取指与 PC 对齐错误、满队列、kick、
Port 更换/关闭、监督者 Scope 消失及外部停止，核对数据结果与全部资源回收。
绑定与恢复已接入[用户 syscall](syscalls.md#异常监督绑定与恢复)。新增真实 EL0
用例覆盖权限、配额失败保留原绑定、更换后旧序号拒绝、状态读写和恢复执行，以及
解除/最后关闭 Port 后终止；Port 队列的用户读写/等待接口继续随 T1.11 接入。

原生未对齐独占读取诊断在 TCG 上触发数据对齐中止，当前 HVF 主机则直接完成读取。
后者校验实际读取结果与无额外报告；另一个 PC 未对齐场景在两种后端均必须产生
真实对齐报告，并通过监督者修复 PC 后恢复，不能把硬件未报告的事件当成内核故障。
