# M0 HAL 接口评审

对应 [M0 §4](roadmap/M0-aarch64-boot.md#4-hal-接口定型贯穿-m0第-6-周评审)。
本评审固定 M0 的架构边界，并给出 M4 x86_64 后端的对应实现职责；不表示 x86_64 后端已实现。

## 接口与语义

`Arch` 关联引导元数据、线程上下文、页表、IRQ 控制器和定时器，提供 early_init、逻辑 CPU ID、
ASID 宽度、IRQ 保存/恢复及 idle/halt。内核的 sched、time、irq 通过 `Cpu` 的关联类型访问后端，
不导入 aarch64 模块，不使用 unsafe 或 target_arch 条件编译。

| 接口 | aarch64 实现 | x86_64 对应职责 | 结论 |
|---|---|---|---|
| BootInfo / early_init | Limine 快照、DTB、PL011 | Limine 快照、ACPI、串口 | BootInfo 为关联类型，不要求 x86 提供 DTB/GIC 数据 |
| ThreadContext | 不透明代数句柄，后端持有栈与 x19–x29/LR/SP | 后端持有栈与 SysV callee-saved GPR、RSP、返回 PC | 核心仅操作句柄；代数和运行状态校验阻止恢复已释放/正在运行的上下文 |
| PageTable | TTBR1 内核根；M1 增加 TTBR0 用户根 | 进程根共享内核 PML4 项 | map/unmap/protect/translate 不暴露 ARM 描述符或双 TTBR 布局 |
| 构造页表 | new_kernel 接受拥有所有权的表页存储，失败返回 MapError | 提供相同所有权语义的表页存储 | 可在堆初始化前构造，OOM 不产生半完成映射 |
| 权限与缓存 | AP/PXN/UXN、MAIR | PTE U/S、R/W、NX、PAT | MapFlags 描述权限和 Normal/Device/Uncached 意图；两端都拒绝 W+X |
| 地址空间标签 | 运行时检测 8/16 位 ASID | 12 位 PCID（不支持时报告 0） | Arch::asid_bits() 参数化后续标签分配器，标签复用前必须失效 |
| TLB 失效 | 保守全 EL1 广播 TLBI，覆盖请求的 CpuSet | 逐页/上下文失效，向 CpuSet 发 IPI 并等待完成 | flush 保留范围和 CPU 集合，允许更宽的失效，不允许漏掉目标 CPU |
| IRQ 空间 | GIC 返回 INTID，当前实现最多 1020 个 | APIC/IOAPIC 的逻辑中断号到向量映射 | IrqNum 为 u32；分发表按 irq_count 创建，不假设 SGI/PPI/SPI 分段 |
| IPI | ipi_irq 将逻辑类型映射到 SGI，send_ipi 写 SGI1R | 将同一逻辑类型映射到保留向量并写 ICR | 核心不把 IpiKind 强转为硬件中断号 |
| 中断屏蔽/EOI | GIC enable/disable、IAR1、EOIR1 | IOAPIC/LVT/软件屏蔽及 LAPIC EOI | ack 只返回需要由核心完成 EOI 的真实中断；伪中断返回 None。后端负责无法逐向量硬件屏蔽的 IPI 延后投递 |
| Timer | CNTVCT/CNTFRQ，TVAL 周期与 CVAL 截止时间 | TSC 频率、TSC-deadline，必要时 APIC 计时器 | 统一使用计数器单位的绝对截止时间；set_timeout 是相对辅助接口 |
| IRQ 状态 | 保存 DAIF.I | 保存 RFLAGS.IF | IrqState 不可 Send；必须在原 CPU 恢复；持锁时禁止线程切换 |
| 空闲与终止 | WFI，fatal 路径先屏蔽 IRQ | HLT，fatal 路径 CLI 后 HLT | idle 返回，halt 不返回；调用者决定是否允许 IRQ |

## M0 内的确定性约束

- 单 CPU、128 个上下文槽；ContextId 不是裸栈指针。切换要求 IRQ 已屏蔽且 preempt_count 为 0。
  create 失败不发布上下文；destroy 只回收已退出且非当前的上下文。
- PageTable::activate 是唯一明确要求调用方保证活动地址空间连续性的 unsafe 接口。
  核心仍 `forbid(unsafe_code)`；原始地址解引用、汇编、MMIO 和分配器内存操作留在 HAL/kmem。
- SpinLock 保存和恢复 IRQ 状态；Once 单次发布后只读，不在发布期间执行用户回调。
- M0 的 IPI 目标支持本 CPU、CPU0、其他 CPU 广播；其他逻辑 CPU 返回 UnsupportedCpu。
  CPU ID 是逻辑编号，不能将 MPIDR affinity 直接用于通用调度数组索引。

## 后续阶段的实现边界

以下是 roadmap 明确推迟的实现，不是 M0 接口中的未决选项：

- M1 加入 CPU 拓扑、每 CPU 的抢占计数/上下文/异常栈，替换单核运行状态。
  M0 异常入口临时占用 TPIDR_EL1/TPIDRRO_EL0；M1 的入口区增量见下文。
- M1 增加用户地址空间、ASID 分配及 tickless 策略；现在的接口已保留标签、CPU 集合和绝对截止时间。
- M4 实现上述 x86_64 映射，包括 IPI 完成确认和共享内核页表项；不能把 ARM 广播失效的实现直接复用。

验证入口：`cargo test -p axon-hal`、`cargo xtask test`；`cargo xtask check-arch` 检查核心边界。

## M1 用户页表接口增量

- `PageTable::new_user` 与 `user_range` 由具体页表实现提供，VM 核心无需写死地址宽度。
  ARM 引擎的用户范围为 `[0x1000, 1 << 48)`，拒绝空页、内核别名和跨边界区间。
- 内核根仅接受内核权限，用户根仅接受用户权限；用户叶描述符设置 nG、EL0 AP 和 PXN，
  根据权限设置 UXN，继续拒绝 W+X 及可执行设备/非缓存映射。
- 激活后端收到 `TableKind`，须将用户根安装到正确的翻译域并保留内核映射。调用方必须
  保证页表及其存储活到所有 CPU 停用之后。当前 bootstrap 后端明确拒绝用户根激活；
  Scope 记账的用户存储、TTBR0 切换及 ASID 生命周期仍在 T1.5 后续接入。
- ARM 页表 owner 析构先请求完整失效，再按最多四层的深度归还全部中间表与根页。
  不分配新表，也不释放叶映射的数据页。此时所有 CPU 必须已经停用该根，禁止边析构
  边产生新的硬件页表遍历；实际地址空间管理器负责满足 activate 的生命周期约束。
- M1 的用户后端现使用独立的 RAM 页令牌与可增长存储，TTBR0 安装保留 TTBR1 和其他
  TCR 配置。ASID 位与 A1/EPD0 的含义按
  [Arm TTBR0_EL1 定义](https://support.arm.com/documentation/101433/0102/Register-descriptions/AArch64-system-registers/TTBR0-EL1--Translation-Table-Base-Register-0--EL1)
  和 [Arm Cortex-A53 寄存器手册](https://documentation-service.arm.com/static/5e9075f9c8052b1608761519)
  实现；目前采用保守的全 EL1 广播失效，按 ASID/范围优化仍待 T1.5 后续接入。
  诊断探测使用保留的 ASID 0，IRQ 屏蔽期间借用页表，AT S1E0R/W 仅检查翻译和权限，
  随后还原 TTBR0/TCR/PAR 并失效临时翻译；不执行 EL0 代码，不代替进程激活与多核停用协议。

## M1 异常入口增量

TPIDR_EL1 现永久指向 BSP 的 CPU 入口区，栈边界和应急栈顶通过它读取。临时借用
TPIDRRO_EL0 后，在检查栈及调用 Rust 处理器前从影子恢复，避免泄露/破坏用户可读
TLS。上下文切换另保存两个用户 TLS 寄存器，并维护影子。原生验证覆盖两上下文
100 次往返、全部通用寄存器的异常恢复和既有保护页溢出路径。
详细窗口约束见 [异常与 TLS 接线](kernel/exceptions.md)；每 CPU 调度/抢占状态与
从核启动仍待 T1.8，当前入口区不代表已经完成多核接线。

## M1 用户 FP/SIMD 增量

FP 镜像绑定完整代数的 HAL 线程上下文，而非整数用户 `State`。每个用户线程需
独立的 HAL 上下文。所有异常入口（含栈溢出旁路）和线程切换禁用内核 FP；只有
带有效 EL0 返回记录的首次 FP 使用才恢复/重试。新上下文镜像清零，销毁时先撤销
拥有者再复用槽位；同拥有者返回与整数线程不触发无谓的保存/加载。
实现、控制位依据和单 CPU 验收边界见 [FP/SIMD](kernel/fpsimd.md)。

## M1 上下文准备与配额增量

`ThreadContext` 提供容量、私有栈字节和私有状态字节，供核心在 Scope 中预留资源，
不让核心依赖寄存器布局。`PreparedContext` 在 publish 前负责失败/丢弃时自动撤销；
cancel 只接受从未执行过的上下文，其他状态和旧代数返回 InvalidState。已退出上下文
仍使用 destroy。退休保持元数据锁直到栈解除映射并归还，之后才允许新代数复用该槽。
调度端的两阶段发布、记账范围和回收顺序见[任务准备与回滚](kernel/scheduler.md)。

`UserRegisters` 约束整数快照为无析构/回调的 Copy 数据，并提供后端验证入口。
Thread 对象可在状态锁内保存/读取快照，在锁外完成状态验证；核心不识别 PC/SP
布局。当前 ARM 状态验证沿用 EL0 的 PC 对齐、用户范围与 SP 对齐规则，返回时
仍由 HAL 限制 NZCV 和特权标志。FP/SIMD 镜像不属于这个整数快照接口。

## M1 用户运行所有权增量

`PageTableRun` 通过关联状态和事件类型连接 VMAR 与硬件执行，不把架构寄存器或
unsafe 引入 VM 核心。原生实现只接受封闭的真实 RAM 页证明，校验全部已安装叶与
保留帧一致；Scope 包装通过 `RetainedTablePage` 保留证明，不自行声称硬件安全。
单次运行从持锁 VMAR 借用页表/数据页，异常返回时先停用受管根再释放地址空间锁；
之后核心才处理 IRQ、SVC、缺页和调度。入口与 BSP/4 KiB Normal RAM 限制见
[用户运行](kernel/user-execution.md)。原始 unsafe 激活接口继续保留其调用者责任。
