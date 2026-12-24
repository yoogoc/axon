# 实施与验收记录

执行规则：按 M0 → M6 推进；阶段分支 `codex/mN-*`；提交引用任务编号，
每个小功能点独立提交；阶段全部验收通过后 `git merge --no-ff` 合并到 `main`。
尚未运行的验证不得记为通过，外部环境验收单独记录。

## M0（验收通过）

- 分支：`codex/m0-aarch64-boot`
- 合并：`cb8d886`（`--no-ff` merge commit，两个父提交保留）。
- T0.1：已提交 `df23190`。固定 nightly 构建、宿主机 workspace check 通过。
- T0.2：已提交 `7e6e67d`。ELF 入口 `0xffffffff80000000`；分段权限与 64 KiB 栈。
- T0.3：已提交 `a1924e8`。TCG/GDB 断在 `kmain`，确认切至内核栈并完整读取引导信息。
- T0.4：已提交 `e794c9f`。TCG/HVF 实际输出横幅和设备信息；设备树/锁测试通过。
- T0.5：已提交 `231b974`。主动 panic 输出寄存器与 5 层回溯；符号化还原源码行。
- T0.6：已提交 `0ce9da4`。TCG 的 `brk-test` 返回并保持寄存器；`fault-test` 报告 FAR=`0x400000000000`；`fp-test` 报告 FloatingPoint。
- T0.7：伙伴分配器已实现；TCG/HVF 均管理约 2010 MiB USABLE RAM，4 KiB/4 MiB 分配释放通过。
  宿主机覆盖耗尽、拆分、合并、保留空洞、非法参数、所有权、毒值与链表损坏、失败原子性、proptest 随机序列。
- T0.8：页表引擎已提交 `3575619`；自有 TTBR1、空 TTBR0/EPD0、WXN、PAN 检测、设备窗口与引导内存回收已实现。
  TCG/HVF 硬件验证：rodata 写入 ESR=`0x9600004f`；HHDM 执行 ESR=`0x8600000e`；
  `AT S1E1R/W` 验证软件 translate、protect 后写保护和 unmap 后失效；回收约 8173 页。
- T0.9：按需映射的 64 GiB 虚拟堆窗口已实现；TCG/HVF 的 Box/Vec/BTreeMap 与 10000 次分配释放通过，
  最终 `used=0 requested=0 live=0`，提交约 768 KiB 页面供复用；宿主机覆盖对齐、碎片与耗尽后扩展。
- T0.10：GICv3 Distributor、当前 CPU Redistributor、系统寄存器接口与 IRQ 分发表已实现。
  TCG/HVF 实际 SGI 验证分发、屏蔽、挂起后重新投递与 EOI；分别发现 288/1020 个中断 ID。
- T0.11：CNTV 虚拟定时器、固定点单调时钟、保留相位的 100 Hz tick 和可取消唤醒队列已实现。
  TCG/HVF 真实 500 ms 队列唤醒分别约 501.53/510.00 ms（均小于一个 tick 的误差）；
  第 100 个逻辑 tick 分别约在 1.007/1.003 秒。线程阻塞式 sleep 验收随 T0.12 完成。
  宿主机覆盖计时换算、极值饱和、同截止时间的多个等待者、取消和 Waker 所有权回收。
- T0.11 边界修正：复测发现纯周期中断在截止时间刚过 tick 边界时会出现约 510.013 ms 的唤醒；
  现保留周期 tick，同时按最近队列截止时间缩短 TVAL。TCG/HVF 修正后分别约 504.59/500.003 ms。
- T0.12 上下文基础：16 KiB 栈、未映射保护页、带代数的上下文句柄与安全退出回收已实现。
  TCG/HVF 通过 100 次实际栈切换和 x19–x29 保持测试；退出后验证硬件映射消失且物理页数恢复。
  回溯已跟随当前栈边界；panic 使用当前线程名。
- T0.12 调度：优先级队列、同级轮转、IRQ 返回抢占、spawn/yield/sleep/block/wake/exit 与空闲线程已实现。
  TCG/HVF 均通过三个不主动让出 CPU 的工作线程并行取得进展、持锁 30 ms 期间其他线程不执行、
  退出回收与阻塞唤醒测试；500 ms 线程睡眠分别约 503.74/509.48 ms。
- T0.12 栈溢出：异常入口先检查剩余栈空间，溢出时转到 64 KiB 应急栈。
  TCG/HVF 实际递减 SP 并写入保护页，报告 `kernel stack overflow: thread overflow-probe`；
  TCG 记录 Data Abort ESR=`0x96000047`、FAR/SP=`0xfffffc0000020f40` 和应急栈回溯。
- T0.13：`#[ktest]` 注册、独立测试线程、预期 panic 匹配、机器可读结果与 PSCI SYSTEM_OFF 已实现。
  TCG/HVF debug 与 TCG release 均为 11 passed / 0 failed，QEMU 正常退出；覆盖帧分配、页表、堆、
  IRQ、时钟、上下文、抢占、BRK、FP、非法访问与栈溢出。测试已移出普通启动路径。
- T0.13 宿主入口：`cargo xtask test` 默认 TCG，120 秒超时会杀死并回收 QEMU；严格校验 BEGIN/结果/
  SUMMARY 的顺序、名称与计数，空结果和截断日志不能成功。`--inject-failure` 实测为 12 passed /
  1 failed，失败后继续执行验证用例，退出码为 1；宿主测试覆盖错误结果协议与超时回收。
- T0.14 HAL：补齐 Once、Arch/ThreadContext，核心通过 Cpu 关联类型使用上下文、IRQ 与 Timer；
  IRQ 分发表按后端容量分配，IPI 类型通过后端映射到中断号，IrqState 禁止跨线程传递。
  [HAL 对照评审](../hal-contract.md) 已完成，宿主测试、架构边界检查及 TCG/HVF 11 项 ktest 通过。
  HAL 功能验收通过。
- T0.14 clean：清理 ESP 与 Limine 缓存，重复调用成功，保留内核 ELF、Cargo 缓存和日志；
  恢复已校验归档后重新生成 ESP，HVF 11 项 ktest 通过。宿主 GitHub 下载遇到 TLS 超时；
  Linux CI 从无缓存环境下载、校验、构建和运行已通过。
- T0.14 CI：GitHub Actions 工作流已在本地 act 的 Ubuntu 24.04 / Linux arm64 容器完整通过：
  fmt、workspace 单元测试与 doc test、宿主/内核 clippy、架构边界检查、TCG debug/release ktest
  各 11 passed，以及注入失败 12 passed / 1 failed 的退出码与后续执行检查。
  工作流日志 `target/act-m0.log`；无 Git remote，因此这是本地执行工作流的结果，未声称远程状态。
- T0.14 RustRover：三个共享配置与 GDB/QEMU 启动脚本已实现并实际运行。
  普通远程调试在 `kernel_main` 第 43 行暂停并显示 BootInfo，在第 115 行单步进入
  `sched::init` 第 51 行，调用栈与 ContextId 变量可见。组合配置先启动 GDB 再启动 QEMU，
  连接重试成功，自动断在 `kmain=0xffffffff80000000`；实际进程确认包含 `-nx`。
  IDE Stop All 后确认 QEMU、xtask 与 GDB 均已结束。复现步骤见 [开发说明](../development.md)。
- 阶段验收：2026-10-24 全部通过。8 项验收对应上述启动、设备、调度、诊断、测试、
  IDE 与 HAL 记录；架构边界检查覆盖 6 个核心文件，全部通过。按 `--no-ff` 合并到 main。

### 已确认的环境差异与实现边界

- Limine 固定为 12.9.4，归档 SHA-256 校验后使用；aarch64 要求 base revision 6。
  QEMU 显式 `virtualization=off`，内核检查 EL1；不接收 EL2/VHE 引导。
- QEMU 使用 `acpi=off` 才会经 UEFI 提供 DTB。edk2 会移除 DTB 内存节点，
  此时以 Limine 内存表为准；有 DTB 内存节点时交叉校验。两种 DTB 均有真实 fixture。
- 协议不保证 MMIO 存在于 HHDM。早期独立 TTBR0 Device-nGnRE 映射已在 T0.8
  切换到 `0xffff_fe00_0000_0000` 的 ioremap 窗口，低地址遍历关闭。
- T0.14 启动优化：QEMU 设置 `-boot menu=on,splash-time=0`，移除 edk2 默认 5 秒等待。
  相同 HVF 配置从 QEMU 进程启动到横幅由 5.351 秒降至 0.248 秒；
  缓存就绪时，三次完整 `cargo xtask run` 到横幅为 0.960 / 0.563 / 0.545 秒。
  编译、首次下载及宿主负载影响外层命令耗时；首次在并发下载/IDE 启动时为 1.235 秒。
  测量 JSON 与串口日志保存在 target，内核启动指标不包含首次下载/编译。
- RustRover GUI 断点、变量、源码单步与组合启动已验收。没有 Git remote，尚无远程 CI 结果；
  Linux act 工作流已完整通过。
- 伙伴分配器返回不可复制的 `FrameBlock` 令牌，释放消耗令牌；错误保留令牌。
  这是对 roadmap 裸物理地址 API 的安全细化，防止安全内核代码双重释放或跨分配器释放。
  BOOTLOADER_RECLAIMABLE 已在复制 DTB、内存表、模块元数据和命令行、替换页表后回收。
- M0 引导快照上限：256 个内存区域、64 个模块、2 MiB DTB、4096 字节命令行；超出明确报错。
  页表后端最多 128 个表页，耗尽返回 OutOfMemory；4 KiB 描述符限制 PA 至 48 位，未启用 LPA2。
- `PageTable::new_kernel` 接收拥有所有权的表页分配器并返回 Result，使无堆启动与 OOM 可测试；
  架构无关接口保留 ASID、CpuSet、map/unmap/protect/translate/activate/flush。
- GIC 的 M0 IPI 只接受本 CPU、逻辑 CPU0 和广播；其他逻辑 CPU 返回 UnsupportedCpu，
  M1 建立拓扑后再开放定向跨核 IPI。
- M0 异常入口暂用 TPIDR_EL1/TPIDRRO_EL0 保存两个临时寄存器完成无栈检查；
  M1 引入 EL0 与 per-CPU TLS 时须将它整合进 CPU-local 异常入口区，不能直接复用这两个寄存器。
- ktest 在 panic=abort 配置下终止独立测试线程以记录失败，不执行 Rust 栈展开和局部析构；
  panic 用例须避免持有待释放资源。持锁或 IRQ 处理内的 panic 不能安全隔离，会终止本次运行，
  由宿主测试入口按缺失结果/超时判失败。生产 panic 仍停止 CPU。
- 日志在 `target/m0-*.log`，属可重建本地产物，不提交。

## M1（已合并）

- 合并：`967e349`（父提交 `cb8d886`、`4c9c179`）。下文的“尚未合并”指相应提交时的状态。

- 分支：`codex/m1-kernel-core`，从已验收的 M0 merge commit `cb8d886` 创建。
- T1.1 slab 引擎：实现 32–4096 字节八级独立缓存、16 KiB slab、位图槽位管理，
  大对象使用伙伴块，元数据在块内保存；缓存命中不调用物理页后端，最后一个对象释放时归还整块。
  不可复制的所有权令牌防止跨缓存释放，原始接口支持按归属 CPU 路由释放。
  配额 charge 为小对象所在尺寸级或大对象整块大小，slab 页数另行统计共享元数据和空槽开销。
  宿主 debug/release 测试与 clippy 通过；7 项新增测试覆盖所有级别填满、对齐、耗尽、
  后端错误、重复复用、远端归属、48 组随机生命周期及物理页和统计完整恢复。
  分配引擎提交 `cea6754`。
- 测试入口修正：新增测试期间，TCG 普通时钟的 500 ms 睡眠出现 512.119 / 524.092 ms，
  部分复测通过，HVF 通过。TCG 正确性测试改用固定 icount 虚拟时钟，保留 10 ms 误差断言，
  debug/release 均通过；新增 `--wall-clock` 复现入口。普通运行、GDB 和 HVF 时钟不变。
  虚拟时间验证不等于真实硬件延迟或性能验收；多核 MTTCG 不使用该模式。
  CI 注入失败检查不再写死正常测试总数，仍要求恰好一个失败及失败后用例执行。
- T1.1 内核后端：每逻辑 CPU 独立缓存锁，分配前屏蔽本 CPU IRQ 以固定 CPU 归属，
  释放按分配头中的归属缓存路由；仅补充/归还整块时访问物理页锁，直接使用已有 HHDM。
  接入 Rust Allocator/AllocatorClone，Box、Arc 及最后一个弱引用的生命周期均实际运行。
  ktest 混合分配 1000 个对象，最终 slab 统计、空闲物理页数和页表数量恢复原值。
  TCG debug/release（固定虚拟时钟）及 HVF debug 全部 12 passed / 0 failed；注入失败
  13 passed / 1 failed、退出码 1，失败后用例继续执行。宿主测试、双方 clippy 和架构检查通过。
  目前只启用 CPU0；跨 CPU 分配/释放的并发验收随 T1.8 多核完成。
  该提交为底层 SlabAllocator；Scope 配额包装见后续记录，多核验收仍待 T1.8。
- T1.1/T1.4 配额基础：新增 `axon-object`，实现无堆分配的四维 QuotaLedger，
  资源预留返回不可复制的令牌；任一维不足则整个请求返回 NoMemory，释放检查原账户。
  子账户完整预算从父账户划拨，包含尚未使用的部分；仅无占用且所有后代已回收才可归还，
  零预算子账户也保留生命周期约束。宿主 debug/release 的 5 项测试通过，包含 96 组随机操作，
  验证整数极值不溢出、失败原子性、错误父账户、三层预算回收及四维守恒；clippy 通过。
  架构边界检查已纳入 `kernel/object/src`，当前共 8 个核心源文件。
  这是 Scope 生命周期和分配器包装的基础账本，尚未实现完整 Scope、effect 或 syscall。
- T1.1/T1.6 共用 Status：新增无依赖 `axon-abi`，固定 64 位有符号错误码，
  成功为 0、错误为负数，保留未知负值以兼容后续扩展；宿主测试验证布局和错误码往返。
  当前仅提供 Status，syscall 生成、分发与用户态封装随 T1.6/T1.15 实现。
- T1.1 记账分配器：每块内存前保存归还配额的凭据，其空间也计入尺寸级收费；
  分配/扩容失败自动退还临时收费，成功后先释放存储再归还配额。
  Box/Arc 可转为只负责释放的 allocator，避免对象与所属 Scope 之间形成强引用环；
  Arc 的凭据保留到最后一个弱引用释放。可增长容器使用携带 Scope 权限的 BudgetAllocator。
  3 项新增宿主 debug/release 测试验证扩容失败后旧数据/指针不变、trait object 与 slice
  释放、弱引用、元数据收费及 allocator 克隆；unsafe 封装限定在 kmem，核心仍是安全 Rust。
- T1.1 Scope 配额接入：`Scope::allocate_box/allocate_arc/allocator` 在分配前扣除
  kernel_bytes，含凭据、对齐与尺寸级开销，失败返回共享 `Status::NO_MEMORY` 并回滚。
  子账户完整预算划拨和账户元数据收费均受父 Scope 配额约束；只有根账户的固定引导元数据免收费。
  Active → Disposing 阻止新分配，资源凭据/子账户仍存活时返回 SHOULD_WAIT；全部归还父账户后
  才发布 Disposed。对象只保留账户，不持有 Scope/effect 容器，避免回收引用环。
  宿主 debug/release 的 7 项集成测试使用真实 buddy/slab 后端，覆盖配额与物理 OOM 回滚、
  弱引用、Scope 先销毁、对齐/大块、Vec 扩容、零尺寸值及零额度凭据、四宿主线程并发和销毁竞争。
  workspace 测试、clippy、aarch64/x86_64 裸机检查和 9 文件架构边界检查通过。
  本项提供分配与配额生命周期；T1.4 的 effect 逆序撤销、异步 disposer 和进程退出联动尚未实现。
- T1.1 内核配额验收：新增真实 ktest，创建父子 Scope，分配 1000 个 Arc、大块 Vec 和
  256 字节对齐 Box；验证停止分配、最后弱引用、元数据预算不足回滚、父账户预算归还，
  最终 slab 统计、空闲物理页数和页表数量与开始时一致。
  TCG debug/release（icount）及 HVF debug 各 13 passed / 0 failed；最终故障注入为
  14 passed / 1 failed，退出码 1，后续用例继续运行。
  T1.1 的单 CPU 分配、Scope 记账与回收路径已实现和验证；缓存跨 CPU 验收随 T1.8，
  内核对象创建统一走 Scope 的要求随 T1.2 对象框架落实。M1 整体尚未验收或合并。
- T1.2 对象 ABI：定义 64 位 Koid、13 种 ObjKind、基本信号位与 Basic 查询主题。
  ObjectInfo 使用固定宽度的 kind/koid/所属 Scope/signals/handle 数/状态字段，共 40 字节且无填充。
  宿主测试核对全部字段偏移、非法种类输入及保留的零 ID；未知种类通过显式解析拒绝。
- T1.2 身份与信号：Scope 和内核对象共用单调 Koid 分配器，耗尽返回 NO_RESOURCES，
  不回绕或复用；Scope 查询提供自身及父级 ID。SignalState 支持原子清除/设置与消费掩码，
  Acquire/Release 发布对象状态；宿主测试覆盖 ID 极限、掩码重叠和 8 线程独立信号更新。
  当前提供信号位原语，Port/wait 的登记与唤醒联动随 T1.11 实现。
- T1.2 对象框架：KernelObject、ObjectHeader 和 `Arc<dyn KernelObject, ...>` 动态引用已实现。
  `Scope::create_object` 先预留 objects，再通过 Scope 分配 Arc 存储；构造或内存失败均回滚。
  对象数量在最后强引用释放时归还，kernel_bytes 继续保留至最后弱引用释放。
  ObjectHandle 独立计数逻辑 handle，并向持有方 Scope 收取 handles；内部 Arc 不延迟最后
  handle 关闭通知。单次 CAS 同时完成最后计数移除与终态关闭，禁止借助残留 Arc 重新打开对象。
  关闭回调恰好一次；调用方须在离开 handle 表锁后释放租约，避免回调进入锁内。
  6 项宿主集成测试及计数极值单测通过 debug/release，覆盖元数据查询、失败回滚、跨 Scope
  handle 归属、旧身份复用拒绝、4 线程创建 512 个唯一 ID、64 轮关闭/新建竞争及完整回收。
  Basic 对象查询后端已提供；INSPECT/有效 handle 校验随 T1.3，用户态 syscall 接线随 T1.6。
- T1.2 内核验证：创建 1000 个实现 KernelObject 的测试对象，真实执行动态查询、handle
  复制/关闭、关闭信号、拒绝重开和弱引用回收；对象/handle 配额、slab、页帧及页表计数均恢复。
  TCG debug/release（icount）及 HVF debug 各 14 passed / 0 failed；故障注入为
  15 passed / 1 failed 且退出码 1，后续用例继续执行。workspace 测试、host/native clippy、
  x86_64 裸机核心检查、12 个核心文件的架构边界检查均通过。
  对象框架已验证，继续 T1.3 的编码 handle、能力派生树和进程 handle 表；M1 尚未合并。

- T1.3 handle/Rights ABI：共享 32 位 Handle 和 11 位封闭权限集合，未知权限位显式拒绝；
  u32 输入保留为未验证值，必须经过所属表的编码、条目与能力检查。
  宿主 debug/release 验证布局、权限位映射及全部 2048×2048 组父子权限组合。
  这一步只固定表示，syscall 权限检查随 handle 表与 T1.6 接线。

- T1.3 handle 编码：实现索引 20 位、代数 8 位、校验 4 位以及 1024×1024 分页定位。
  校验覆盖所有负载位并混入表的固定 4 位盐，只用于误用检测，不作为权限认证。
  代数使用 1–255，耗尽后永久停用该槽位，绝不回绕；零代数无效。
  3 项 debug/release 测试覆盖分页边界、随机往返、所有单比特错误、不同盐、每一代旧值
  不重复和耗尽后的反复拒绝；对应 ABI/object clippy 通过。实际表的槽位回收接线仍待完成。

- T1.3 无锁读取基础：HAL 新增带固定 allocator 的 `RcuCell`，prepare 在发布前完成分配，
  发布和摘除返回旧 Arc 供调用方在进程锁外释放。读路径不取表锁，以短暂原子 pin 保护原始
  指针，取得独立强引用后即退出；读取和指针交换使用 SeqCst 建立回收顺序。
  本 CPU pin 期间屏蔽 IRQ，且不执行分配、对象回调或 allocator Clone/Drop，防止同 CPU
  写方抢占读方后互相等待；原始 Arc 操作使用借用 allocator，避免泄漏其 Scope 账户引用。
  这是按 cell 保护的 RCU 风格原语：写方等待一次读侧空窗，持续重叠的读者可延迟写方；
  不用于 NMI/FIQ，也不替代进程表元数据的写锁。
  4 项 HAL 测试与 1 项 Scope 集成测试通过 debug/release：确定性暂停读者并验证写方等待、
  4 写者/4 读者共 4000 次发布及 40000 次读取、OOM/取消回滚、强弱引用和 allocator
  owner 完整释放；4 项 HAL 用例另经 Miri 执行通过（并发用例使用缩小循环）。
  Send/Sync 编译失败测试约束非线程安全负载；workspace 测试、host/native clippy、
  x86_64 裸机核心检查及 13 文件架构边界检查通过。四 CPU 硬件并发验收仍随 T1.8。

- T1.3 基础内核验证：实际执行 255 代编码与 RCU 快照替换，保留最早和最新的读方引用，
  核对 IRQ 屏蔽状态恢复、Scope 停止分配、最后弱引用收费及回收。所有销毁回调均在锁外执行，
  最终配额、slab 统计、空闲页帧与页表数量恢复原值。
  TCG debug/release（icount）及 HVF debug 各 15 passed / 0 failed；故障注入为
  16 passed / 1 failed、退出码 1，后续用例继续运行。
  本轮完成 handle/Rights 表示、代数退休策略和无锁读取原语；能力派生树、两级 handle 表、
  权限/到期检查及跨表撤销尚待实现，T1.3 与 M1 整体均未验收或合并。

- T1.3 共用时间类型：将内核定时队列的 Instant 提取到 axon-abi，固定为开机单调时钟的
  64 位纳秒值，能力到期与现有定时器使用同一时间域；有限期限在 now >= deadline 时失效。
  u64::MAX 保留为有限时间点，无期限另用 Option 表达。ABI 布局、极值比较及原定时队列
  单测通过；宿主构建统一引用共享定义，内核逻辑不依赖目标架构。

- T1.3 派生/登记索引：新增支持自定义 allocator 的稳定槽位注册表，以双向活链和空闲链
  实现 O(1) 登记、摘除及下一个活条目访问；复用槽位时核对单调 Koid，旧登记不能删除新值。
  这让撤销只访问存活子节点与登记条目，无需扫描历史空槽。定向单测及 96 组随机插入、
  乱序删除、槽位复用与头部摘除测试通过，结果与独立顺序模型一致。

- T1.3 Arc 释放修正：Miri 在派生树测试结束时发现 allocator 后端持有引用泄漏，虽然 slab
  与配额计数已归零。核对固定 nightly-2026-10-01 的 alloc 源码，Arc::into_inner 在非最后
  强引用分支中遗忘了自定义 allocator。kmem 新增 `arc_into_inner`，用借用 allocator 执行
  原子取出，再显式释放原拥有者，保留并发释放时恰好一个调用取得值的语义，避免退回可能
  递归销毁的 try_unwrap 模式。两项回归覆盖非最后/最后强引用、残留弱引用、8 线程竞争、
  配额及 allocator owner 归零，宿主与 Miri 均通过；能力树的迭代释放使用此封装。

- T1.3 能力树：实现按 Scope 记账的 CapTree/CapNode，保存对象强引用、不可变 rights/badge/
  expiry、父节点身份及子节点/handle 弱登记。派生要求 DUP，仅允许权限子集与不晚于父级
  的期限；到期或已撤销查询先返回 BAD_HANDLE，活节点缺少权限返回 ACCESS_DENIED。
  登记、派生与撤销入口共用树 gate；入口标记祖先后，后代不能再产生新能力。随后迭代
  深度优先标记并清理子树，回调均在树锁和登记锁外执行，撤销不分配且支持 OOM 后回收。
  子树在清理完成前保持关联，并发祖先撤销会帮助关闭未完成的条目；父链最终释放也采用
  迭代方式，避免深链占满内核栈。单次撤销访问的工作量与活节点及登记条目数成正比。
  7 项宿主 debug/release 集成测试覆盖权限/到期边界、跨 Scope 真实 ObjectHandle 回收、
  回调重入、部分构造 OOM 回滚、1000 次复用、1001 层深链、32 轮派生/重叠撤销竞争，
  并通过暂停子树回调的定向测试验证祖先协助。定向用例另经 Miri 通过，无泄漏；该用例
  解释执行时使用较小物理 arena，保留相同操作，buddy/slab 的 exposed-provenance 告警
  仍在，因此不声称严格指针来源证明。注册后端目前是测试实现，真实两级进程表尚待接入。

- T1.3 能力树内核验证：在 16 KiB 内核栈上创建 1003 个能力节点，包括 1001 节点子树；
  两个 Scope 分别持有真实 handle 租约，先撤销分支，再撤销根，逐项核对存活兄弟、权限与
  有限期限边界、最后 handle 回调重入、Scope 停止分配后清理，以及全部 quota/slab/页帧
  和页表计数恢复。回调和对象析构均验证 preempt_count 为 0。
  最终 TCG debug/release（icount）及 HVF debug 各 16 passed / 0 failed；故障注入为
  17 passed / 1 failed、退出码 1，失败后用例继续执行。workspace、host/native clippy、
  x86_64 裸机核心及 15 文件架构边界检查通过。
  下一步接入 1024×1024 进程 handle 表、RCU 查找及真实跨表撤销；T1.3/M1 尚未整体验收。

- T1.3 进程 handle 表：实现按 Scope 记账的 1024×1024 两级表，第二级按需创建，页、盐和
  槽位代数保持至表销毁。读路径通过 RCU 获取不可变条目，不取进程写锁；写锁串行处理空闲链、
  发布、关闭与永久退休。全部分配准备成功后才取得逻辑 handle 租约，首次插入失败不会把
  尚未发布的对象关闭；失败不消耗代数。撤销同时核对完整 handle 和条目身份，避免已回滚
  插入的延迟回调误删后来复用同一代数的新条目。登记与发布受同一写锁保护。
  duplicate 共享 CapNode，attenuate 创建受限子节点；lookup 检查代数、存活状态、权限与
  到期，obj_info 强制 INSPECT。过期条目仍可 close 释放资源。跨表子树撤销已接入真实条目，
  逻辑租约在锁外释放，旧 RCU/能力快照不延迟最后 handle 关闭。shutdown 先停止新权限，
  再由首次调用迭代清理；并发或回调重入立即返回，避免递归耗尽内核栈。
  12 项宿主测试覆盖跨页 1030 个 handle、255 代退休、跨 Scope/表撤销、权限及期限边界、
  每个分配步骤的 OOM/配额回滚、256 个对象的小栈关闭、4 写者 1600 次复制/关闭与并发读取，
  以及 32 轮复制/撤销/关闭竞争。定向暂停持锁写者验证读取继续完成；另一用例在登记与
  发布之间发起撤销，验证提交的条目会被清理。所有用例均核对完整配额及 allocator owner 回收。
  12 项用例全部通过 debug/release。登记/发布竞态用例另经 Miri 通过，无泄漏；解释执行使用
  512 KiB arena，保留相同操作与断言，底层 buddy/slab 的指针来源告警仍在，不声称形式证明。
  进程对象绑定随 T1.7，用户态 syscall 接线及权限文档随 T1.6，跨进程传输事务随 T1.10。

- T1.3 handle 表内核验证：在真实 16 KiB 内核栈上执行 255 代槽位复用/退休、两级分页、
  1025 次复制、权限/期限检查、两张表上的分支撤销，以及停止 Scope 分配后的整棵树清理。
  最后 handle 回调重入表查询和 shutdown，检查 preempt_count 为 0；保留内部能力快照时
  逻辑 handle 仍即时关闭，最后释放后 quota、slab、页帧与页表计数均恢复。
  最终 TCG debug/release（icount）与 HVF debug 各 17 passed / 0 failed；故障注入为
  18 passed / 1 failed、退出码 1，后续用例继续执行。workspace、host/native clippy、
  x86_64 裸机核心及 16 文件架构边界检查通过。T1.3 的核心实现与当前验收完成，接着推进
  T1.4 Scope effect 清理；四 CPU 并发验收和形式验证仍分别随 T1.8/T1.16，M1 尚未整体验收或合并。

- T1.4 本层 effect 清理：新增 Scope 自有 journal 与强持有目标的 EffectEntry，登记 token 只
  弱引用 journal，配额凭据不持有 journal，避免资源与 Scope 形成强引用环。记录按创建顺序
  登记、逆序撤销；正常关闭可取消登记，空表立即归还存储。根控制元数据属于 bootstrap，
  子控制元数据向父 Scope 收费，记录存储仍向自身收费；两次子构造分配的失败均完整回滚。
  begin_dispose 在同一登记锁内停止新登记并切换账户状态，再在锁外迭代撤销。重入或并发清理
  不递归执行回调，try_finish_dispose 等待当前清理和所有收费归零后才完成。
  handle 表已自动登记实际条目，Scope 清理会删除所属 handle，并保留其他 Scope 的有效副本。
  因 journal 强持有 provisional 条目，插入失败现在显式取消登记，防止未发布条目留在 Scope。
  Object effect 保留对象并触发单次 on_scope_dispose；原子终止位与 handle 计数共用状态字，
  禁止终止后取得新租约，能力查询返回 BAD_HANDLE。最后 handle 回调保持独立；DISPOSING /
  DISPOSED 信号分别标记清理钩子执行与完成，ObjectInfo 新增 OBJECT_SCOPE_CLOSED 位。
  Object 登记核对所属 Scope。Mapping/SlotPublish/Intercept/IrqBind 已提供类型化撤销记录，
  具体子系统后端随各自任务接入，未声称已经实现 VMAR 或 Slot。
  7 项 effect 宿主测试覆盖 1000 条混合记录逆序清理、取消复用、OOM、小栈重入、强弱引用、
  1000 个真实 handle 的跨 Scope 隔离、32 轮登记/销毁竞态和直接丢弃 Scope 后完整回收。
  debug/release、对象终止状态单测及 ABI 布局检查通过；直接丢弃用例另经 Miri 通过无泄漏，
  使用 256 KiB arena，底层指针来源告警仍在，不作为形式证明。
  本轮完成本层 journal 和 handle 自动登记；对象/能力根自动登记、子 Scope 逆序遍历、
  Notification disposer 的 ack/deadline 及进程/映射整体验收仍待实现，T1.4 尚未完成。

- T1.4 effect 内核验证：在 16 KiB 内核栈上创建 1000 个 KernelObject 测试对象和 1000 个 handle，
  对象显式登记、handle 自动登记，共 2000 条 effect。销毁 Scope 后验证严格逆序、先关闭
  handle 再执行对应对象的终止钩子；所有回调与析构的 preempt_count 都为 0。保留表元数据
  时完成状态正确等待；释放后 quota、slab、页帧及页表计数完全恢复。
  TCG debug/release（icount）与 HVF debug 各 18 passed / 0 failed，故障注入为
  19 passed / 1 failed、退出码 1，后续用例继续执行。workspace、host/native clippy、
  x86_64 裸机核心和 17 文件架构边界检查通过。该用例尚不包含 VMAR 映射或进程退出，
  不代替 T1.4 全部验收；继续实现子 Scope 与异步 disposer，M1 尚未合并。

- T1.4 深层账户释放：账户强引用改为先原子取出载荷、释放存储凭据，再迭代返还父级预算。
  子账户的存储也向父级收费，因此单纯迭代逻辑 Scope 树仍不足以避免最终弱引用引发的
  析构递归；新路径保留父级保护引用直到当前存储释放。1000 层账户链在 64 KiB 宿主栈上
  经最终资源弱引用释放后，slab、页帧、allocator owner 全部恢复；Scope debug/release
  测试与 clippy 通过。对应 Miri 用例使用 16 层、256 KiB arena，通过且无泄漏；底层
  指针来源告警仍保留。该改动为子 Scope 遍历提供安全回收基础，尚不代表整棵树销毁已接入。

- T1.4 子 Scope 树：父级以稳定弱登记记录子域，子域保留父控制节点；创建在所有分配准备后
  发布，并与父域开始销毁使用同一登记锁。子域控制节点及父登记表也纳入收费，首个子域
  的四次后端分配失败均完整回滚。销毁迭代执行后创建的子域，再逆序撤销本层记录，所有
  回调与节点释放都在锁外；最终强父链及记账链均迭代释放，不随树深度占用内核栈。
  逻辑清理完成与物理预算归还分开：父域可以继续撤销持有子域资源的 effect，避免等待
  子域配额归零造成相互依赖。最后收费凭据释放时自动检查并完成祖先账户，无需保留
  公共 Scope 或轮询。并发子域清理者会接手已经请求销毁的父域；SeqCst 释放/重查交接
  保证父、子双方不会同时错过完成通知。scope_info 区分未完成逻辑清理的 children 与
  quota.children 中尚未归还预算的账户。
  7 项新增宿主测试覆盖逆序子树、父 effect 释放子资源、父 owner 丢弃后的交接、暂停
  构造与发布的竞争、1000 层小栈释放及 64 轮父子并发销毁；全部 axon-object 用例通过
  debug/release，workspace 测试与宿主 clippy 通过。深树最终弱引用路径另经 Miri 通过
  无泄漏，解释执行使用 16 层和 256 KiB arena；底层指针来源告警仍保留。子域遍历已接入，
  对象/能力自动登记、异步 disposer 与实际进程/映射验收仍待后续完成。

- T1.4 子域内核验证：在真实 16 KiB 内核栈上创建 1000 层 Scope 与两个后创建的兄弟域，
  共 1003 条清理记录，验证严格逆序、子域先于父域及锁外回调/析构。所有 Scope 的剩余
  内核字节预算先被预留至零，清理仍成功；保留最深层资源的最终弱引用时不提前归还预算，
  释放后无需轮询子域即完成全部祖先账户，quota、slab、页帧和页表数量完全恢复。
  TCG debug/release（icount）与 HVF debug 各 19 passed / 0 failed；故障注入为
  20 passed / 1 failed、退出码 1，后续用例继续运行。host/native clippy、x86_64 裸机核心
  与 18 文件架构边界检查通过。此项验收覆盖子树与记账回收，T1.4 的异步 disposer、
  自动对象/能力登记及进程/VMAR 集成仍待完成，M1 尚未整体验收或合并。

- T1.4 对象自动登记：`Scope::create_object` 在构造、身份核对与 Arc 分配后，自动向自身
  journal 登记强引用，成功登记才返回对象。登记失败或并发销毁胜出时，未发布对象及其
  quota 全部回滚；Scope 持有的对象无需反向持有 journal 或人为遗忘登记 token。
  按 roadmap 的强持有语义，最后 handle 关闭仍即时通知，但对象及 objects 配额保留至
  Scope 销毁；外部 Arc/Weak 可继续延迟最终载荷/存储释放。原有对象、能力及 handle 表
  用例分别核对 handle 关闭、Scope 终止和实际释放，避免将这三个生命周期混为一谈。
  8 项对象测试覆盖首条对象/journal 分配失败、暂停分配与销毁竞争、512 个并发创建、
  最后 handle 竞争、Scope 独占强引用及直接丢弃 Scope 的完整回收；全部 axon-object
  debug/release 与 workspace 测试通过。直接丢弃用例另经 Miri 通过无泄漏，使用 256 KiB
  arena；底层指针来源告警仍在。1000 对象内核用例已移除显式 Object 登记，自动创建
  2000 条对象/handle effect，仍验证逆序、锁外回调及 quota/slab/页帧/页表完全恢复。
  TCG debug/release（icount）、HVF debug 各 19 passed / 0 failed；故障注入仍为
  20 passed / 1 failed、退出码 1，后续用例继续执行。host/native clippy、x86_64 裸机核心、
  格式和 18 文件架构边界检查通过。能力节点自动登记及跨 Scope 强制撤销是下一步，
  异步 disposer 和进程/映射整体验收仍待实现，T1.4 与 M1 尚未完成。

- T1.4 能力自动登记：根与派生节点在发布前自动向所属 Scope 登记，journal 保存弱引用，
  活句柄和子节点保留能力本身；正常最后引用释放会取消登记，不延长无使用者的能力寿命。
  能力根必须属于对象的原始 Scope，跨域使用通过派生/handle 传递实现，确保源对象销毁
  能找到全部权限根。Scope 清理强制撤销节点及子树，不依赖用户 REVOKE 权限或有效期；
  已经开始的撤销仍会被协助完成。完成后在锁外取消节点登记，避免远端 journal 留存旧记录。
  登记与 token 安装受能力树 gate 保护，Scope 回调等待其发布或回滚；失败路径自动移除
  已准备的父链接。Capability effect 同样核对所属 Scope，不能登记到无关域。
  8 项新增宿主测试覆盖多权限根、过期/无 REVOKE 的真实远端句柄、派生域销毁的兄弟隔离、
  1000 次弱登记复用、每次构造分配失败、根/派生发布前及持锁发布中的销毁、暂停远端
  句柄发布和 64 轮派生/销毁竞争。debug/release、workspace、host/native clippy、
  x86_64 裸机核心和架构边界检查通过。暂停远端发布用例另经 Miri 通过且无泄漏，使用
  512 KiB arena；底层指针来源告警仍保留。1000 对象原有内核用例现在自动登记 3000 条
  对象/能力根/handle effect。继续验收真实内核栈上的跨域深树，并实现异步 disposer；
  T1.4 的进程/VMAR 整体验收及 M1 其余任务仍未完成。

- T1.4 跨域能力内核验证：在真实 16 KiB 栈上构造 1000 层派生能力和 1025 个远端句柄，
  句柄覆盖两级表的两页。三个独立 Scope 的可分配内核字节预算全部耗尽后，销毁派生域
  仍能清除整个远端分支，兄弟能力和无关对象继续可用；销毁源域随后强制撤销另一权限根
  及剩余兄弟，过期或没有 REVOKE 均不妨碍清理。最后 handle 回调重入远端表，所有
  回调/析构检查 preempt_count 为 0；保留内部节点引用时预算正确等待，释放后各域的
  quota、slab、页帧、页表数量完全恢复。
  TCG debug/release（icount）与 HVF debug 各 20 passed / 0 failed；故障注入为
  21 passed / 1 failed、退出码 1，后续用例继续运行。格式、host/native clippy、x86_64
  裸机核心及架构边界检查通过。能力与 Scope 的自动清理已接通，继续 Notification disposer
  的通知/ack/deadline；进程与 VMAR 的综合回收验收仍依赖后续任务，M1 尚未合并。

- T1.4 disposer 前置 / T1.11 Notification 核心：新增通过 Scope 统一创建并自动登记的
  Notification 对象，保存独立的 64 位信号字；signal 原子或并合并重复位，try_take 按掩码
  消费且保留其他位。对象的 READABLE 表示仍有载荷信号，载荷中的 DISPOSING 不改变对象
  自身的生命周期信号。短锁串行维护信号字、READABLE 和终态关闭，锁内不执行等待。
  最后 handle 关闭及 Scope 终止均关闭 Notification；之后发送返回 PEER_CLOSED，已到达
  的匹配信号仍可消费，耗尽后返回 PEER_CLOSED。空掩码拒绝，开放对象发送零位是无操作。
  6 项宿主 debug/release 测试覆盖全部 64 位、部分消费、关闭与保留载荷、两次构造分配
  失败、8 线程并发发布/消费及 64 轮发送/Scope 销毁竞争；workspace、host/native clippy、
  x86_64 裸机核心、格式及 19 文件架构边界检查通过。Scope 销毁与最终弱引用用例另经
  Miri 通过无泄漏，使用 256 KiB arena；底层指针来源告警仍保留。
  本步提供 disposer 可使用的真实通知对象；Scope 的 request/ack/deadline 状态机尚未接入，
  Port 绑定、多路等待和唤醒仍随 T1.11 完成，不将信号快照视为等待登记。

- Notification 内核验证：真实跨 Scope handle 表执行复制与最后关闭，核对 64 位载荷、
  部分消费、READABLE/PEER_CLOSED 和对象生命周期信号；可分配预算耗尽后销毁源 Scope，
  远端句柄失效，已发送的 disposer 信号仍保留。最终弱引用持续记账，释放后 quota、
  slab、页帧和页表数量全部恢复。TCG debug/release（icount）及 HVF debug 各
  21 passed / 0 failed；故障注入为 22 passed / 1 failed、退出码 1，后续用例继续运行。
  本项验证 Notification 核心与对象/能力/Scope 生命周期的接线；异步 disposer 的等待、
  ack 和 deadline 仍待实现，T1.4 与 M1 尚未整体验收或合并。

- T1.4 disposer 状态机：Scope 可在 Active 时绑定 Notification；request 发出一次
  DISPOSING，拒绝新资源并等待本层 ack 或绝对期限。重复请求只能缩短期限，旧时钟样本
  不回退进度；子域继承父子期限的较小值，各自独立确认，父域的 ack 不跳过子域等待。
  关闭 Notification 不算确认；无 disposer、期限已到和强制 owner Drop 可立即清理。
  迭代驱动器暂停时释放整条路径，并核对各层重试标志；子域完成独立通知父域，即使 ack
  没有推进时钟，也不会在父域暂停交接窗口中丢失后续清理。绑定引用在 grace 完成后、
  effect 回收前于锁外释放，支持 Notification 由待销毁 Scope 自身持有。
  12 项宿主用例覆盖独立确认与逆序恢复、期限边界（含 u64::MAX）、关闭通知、强制销毁、
  最终弱引用、绑定/销毁竞争、ack/到期/强制竞争、同一时刻父子交接，以及 1000 层小栈
  和分配失败下清理。workspace 与 axon-object release 全部通过；自持 disposer 的最终
  弱引用路径经 Miri 通过且无泄漏（256 KiB arena，保留底层指针来源告警）。格式、
  host/native clippy、x86_64 裸机核心与 20 文件架构边界检查通过。
  request/ack/advance 是非阻塞核心接口；调用方负责安排 deadline 驱动。用户 syscall、
  Port 等待及进程/VMAR 综合验收分别随后续任务接入，不将此步记作 T1.4 或 M1 完成。

- T1.4 disposer 内核验证：真实工作线程在通知后延迟 ack，或使用内核定时器等待期限；
  第二次请求缩短期限后主动唤醒驱动，取消旧定时器并按新期限重新等待。核对不提前清理、
  不重复通知、回调不在 IRQ 或持锁区运行；所有剩余字节预算耗尽，最终弱引用释放前仍
  等待，释放后 quota、slab、页帧、页表完全恢复。另将 1000 层 Scope 树用例改为各层
  配置 disposer 并由期限驱动，继续验证逆序和真实 16 KiB 内核栈上的完整回收。
  TCG debug/release（icount）及 HVF debug 各 22 passed / 0 failed；故障注入为
  23 passed / 1 failed、退出码 1，后续用例继续执行。此处由测试工作线程负责调度 deadline，
  生产 syscall/Port 驱动仍待 T1.6/T1.11 接入；进程与映射综合验收等待 T1.5/T1.7。

- T1.5 用户页表引擎：HAL 新增用户根构造与架构提供的用户范围。ARM 用户根覆盖
  `[0x1000, 1 << 48)`，内核根继续限制高半区；map/protect/translate 拒绝跨域别名和
  空页，权限必须匹配根类型。用户描述符设置 nG、EL0 AP、PXN 与按权限配置的 UXN，
  强制 W^X，设备/非缓存内存不能执行。块拆分、局部降权、空表回收与 OOM 回滚复用
  原引擎。激活显式向后端传递根类型，bootstrap 后端仍只允许内核根，避免误装 TTBR1。
  10 项页表宿主测试通过 debug/release，检查原始描述符位、48 位上界与中点、别名、
  错误权限、每层分配失败和激活参数；workspace、host/native clippy、格式、架构边界
  检查通过。x86_64 裸机 HAL 检查通过，保留该目标下 limine/axon-kmem 未使用依赖告警。
  TCG/HVF debug 内核回归各 22 passed / 0 failed；用户根当前仅验证软件引擎，实际
  TTBR0、页表物理存储及 Scope 记账、VMO/VMAR、ASID 和 EL0 缺页尚待实现。

- T1.5 页表所有权回收：页表 owner 在所有 CPU 已停用后析构，先请求完整翻译失效，
  再按固定四层上限归还中间表与根表；保留 VMO 所有的数据页，不依赖新分配。
  新增混合 1 GiB/2 MiB/4 KiB 映射销毁、每个分配失败位置的准确回收，以及 1000 个
  稀疏映射在 64 KiB 宿主栈上销毁的测试，记录失效/分配/释放顺序，核对每张表仅归还
  一次且根最后释放。共 13 项页表测试通过 debug/release；workspace、host/native clippy、
  x86_64 裸机核心、格式与架构边界检查通过，TCG debug 回归 22 passed / 0 failed。
  这是存储后端上的所有权验证；真实用户页表页的 Scope 记账与多 CPU 停用协议仍待接入。

- T1.5 Scope 页表存储：新增安全核心 crate `axon-vm`。每张表先取得 `phys_pages`
  凭据，再分配物理页；可增长的有序元数据使用 Scope allocator，独立计入 `kernel_bytes`。
  物理页失败不增加元数据，元数据失败退还已准备的物理页及凭据；最后一页释放时一并
  归还元数据容量。查找按物理地址二分，不再受启动存储 128 张表的固定上限限制。
  Scope 提供只保留账户的 budget capability，资源不反向保留 Scope/journal；销毁后
  新物理页申请返回 Closed，已预留并在途的构造保留记账，等待实际资源归还后完成销毁。
  7 项宿主 debug/release 用例覆盖两类配额、各次物理/元数据分配失败、构造与销毁竞争、
  无 owner 环以及 1000 个稀疏映射的小栈释放。workspace、host/native clippy、x86_64
  裸机核心、格式和 22 文件架构边界检查通过；销毁与预算寿命路径经 Miri 通过且无泄漏
  （256 KiB arena，102.15 秒，仍有 11 项底层指针来源告警）。完整 AddressSpace/VMAR
  的操作门控和 effect 联动尚待接入，底层存储目前只拒绝新增页的配额申请。

- T1.5 物理页与 TTBR0 后端：HAL 的页令牌从真实伙伴分配器取得并清零 RAM，提供有界
  表项读写，析构先归还物理帧；用户上下文安装 TTBR0 并开启低地址翻译，保留 TTBR1。
  原始操作仅在 HAL 中，VM 记账核心保持 forbid(unsafe_code)。目前保守使用全 EL1
  广播失效，ASID 分配/按范围失效与多 CPU 激活停用仍待后续完成。
  新增内核测试构建 1000 个稀疏映射及 48 位用户区最高页，CPU AT S1E0R/W 验证读写、
  只读、空页与内核地址拒绝、降权、解映射和重映射；探测期间不进入 EL0，退出后核对
  TTBR0/TTBR1/TCR/SCTLR/PAR 和 IRQ 状态恢复。耗尽全部剩余配额后销毁表，quota、slab、
  物理帧和内核页表数量完全恢复。TCG debug/release 各 23 passed / 0 failed；故障注入
  24 passed / 1 failed、退出码 1，后续用例执行正常。
  HVF 新页表用例两次均通过，但完整套件为 22 passed / 1 failed：既有 500 ms 睡眠分别
  测得 511.080334 / 516.005708 ms，超过 510 ms 上限。第二次未并发运行 Miri/编译，
  失败日志保存为 target/scoped-user-tables-hvf[-isolated]-sleep-overrun.log；保留原验收
  阈值，继续检查期限编程与唤醒延迟，不能将此结果记作 HVF 全套通过。

- T0.11 回归修正 / T1.9 绝对期限前置：定时器初始化与重新装载改为直接写绝对 CVAL，
  消除“采样 counter → 算相对值 → 写 TVAL”之间的延迟对目标时刻的推后；保留现有
  100 Hz tick 相位及队列最早期限，尚不宣称 MCS 或完整 tickless 已实现。增加过期
  绝对期限的真实 IRQ 唤醒检查，500 ms / 510 ms 原阈值保持不变。
  修改后 HVF 两次全套通过：首次睡眠 501.196375 ms；加入过期期限用例后的最终运行
  503.010875 ms，队列唤醒 500.001166 ms。最终 TCG debug/release 与 HVF debug
  各 23 passed / 0 failed，原有两次 HVF 失败记录继续保留。比较器修正消除了期限
  编程窗口，但不将这些测量解释为宿主调度延迟的硬实时保证。
  最终故障注入为 24 passed / 1 failed、退出码 1，后续用例继续执行；native clippy、
  格式及 22 文件架构边界检查通过。

- T1.5 匿名 VMO：HAL 提供拥有物理帧的清零 RAM 页，按字节原子访问并在操作前检查
  整个范围；VMO 通过 Scope 自动登记，首次访问才分配页，物理页与元数据分别记账。
  64 路稀疏基数树的缺失路径先完整准备再发布，分配失败不改变原内容或预算；支持
  最大 52 位页索引，最多九层。重复缺页串行提交，同一页并发访问只消耗一页配额。
  Scope 关闭时于锁外释放页树；映射持有的页租约继续保留 RAM，最后弱引用释放后
  才退还 Arc 元数据。最后 handle 关闭不提前销毁仍被引用的 VMO。
  8 项宿主测试覆盖零页与边界、各层 OOM 回滚、并发重复提交、销毁竞争、弱引用寿命，
  以及 1000 连续页和 1000 稀疏页的小栈回收。workspace 与 axon-vm release、格式、
  host/native clippy、x86_64 裸机核心和 24 文件架构边界检查通过；弱引用回收用例经
  Miri 通过无泄漏（256 KiB arena，52.84 秒，保留 11 项底层指针来源告警）。
  CoW、Physical/Paged、VMAR 映射撤销及 EL0 缺页尚待后续接入，T1.5 尚未完成。

- 匿名 VMO 内核验收：真实 16 KiB 内核栈处理 1000 连续页、1000 稀疏页及最大页索引，
  将稀疏页映射到用户页表并用 AT S1E0R/W 验证地址与权限。耗尽可分配内核字节预算
  后，Scope 关闭、页表停用、外部页租约及最终弱引用依次释放，quota、slab、物理帧
  和内核页表数量全部恢复。TCG debug/release（icount）和 HVF debug 各
  24 passed / 0 failed；故障注入 25 passed / 1 failed、退出码 1，后续用例继续运行。
  此处测试显式停用页表和释放租约；自动解映射仍由后续 VMAR 接入，不算整阶段验收。

- T1.5 CoW 核心：克隆页对齐子范围时，原头层成为不可变 backing，父子各有新头层；
  克隆后首次写继承页才复制 RAM，原有页租约只读，所有写入统一通过 VMO 串行执行。
  最多一个可写头层和七层影子，达到上限后合并可见页引用，不复制 RAM；跳过范围外
  和被覆盖的页。新对象登记及全部分配完成后才更新父对象，OOM 保留内容、链深、
  复制计数和预算。空克隆不保留 backing。新增已提交页、继承共享页、复制次数和链深
  统计；共享资源继续计入原账户，私有复制计入写入者 Scope。
  新增 10 项宿主用例，合计 18 项匿名/CoW 测试通过 debug/release：检查父子隔离、
  切片边界、每次克隆/合并/复制分配失败、单页复制配额、并发写与克隆、销毁竞争，
  24 层嵌套切片与 1000 步独立数据模型，以及 1000 代克隆的小栈回收。workspace、
  host/native clippy、x86_64 裸机核心、格式与 25 文件架构边界检查通过。跨 Scope
  最终弱引用回收经 Miri 通过无泄漏（256 KiB arena，55.13 秒，保留 11 项指针来源告警）。
  原生测试验证共享只读 PTE、复制后的独立物理页、保留字节、权限切换，以及真实
  16 KiB 内核栈上的 1000 代克隆和完整 quota/slab/物理帧回收；TCG debug/release
  和 HVF debug 各 25 passed / 0 failed，故障注入 26 passed / 1 failed、退出码 1，
  后续用例继续运行。映射转换仍由测试显式执行，生产 VMAR 的降权/TLB 协同和 EL0
  写缺页尚待接入；接线约定记录在 docs/kernel/vm.md，不将此步视为用户态 fork 验收。

- T1.5 VMAR 区间存储前置：新增 Scope 记账的页对齐半开区间树，支持重叠拒绝、
  按地址查询、精确删除、有序弹出和预分配节点。固定工具链的 BTreeMap 节点使用
  不可失败返回的 Box 分配，因此采用 AVL 节点保证配额不足可返回错误、原 payload
  可取回，旋转/删除/已准备节点发布均不分配。发布重新检查源/目标 Scope 与区间。
  选址按各空隙实际容纳的对齐位置计数，拒绝抽样消除取模偏差；熵源错误传播，
  连续八次拒绝后返回 SHOULD_WAIT。内核熵源和 VMAR 对象生命周期接线尚待实现。
  8 项宿主 debug/release 测试通过，包含顺序/逆序/置换插删、5000 步独立模型、
  全部对齐空位穷举、最高地址算术、分配失败与 payload 所有权、Scope 关闭时的
  预分配记录，以及两棵各 1000 区间树的小栈回收。workspace、host/native clippy、
  x86_64 裸机核心、格式与 26 文件架构边界检查通过；跨 Scope 预分配记录用例经
  Miri 通过无泄漏（256 KiB arena，47.02 秒，保留 11 项底层指针来源告警）。
  真实 16 KiB 内核栈验证 2000 区间、对齐选址、预分配拆分及耗尽预算后的完整回收。
  TCG debug/release 和 HVF debug 各 26 passed / 0 failed；故障注入为
  27 passed / 1 failed、退出码 1，后续用例继续运行。此步提供 VMAR 的区间容器，
  嵌套 VMAR、自动 effect 撤销、W^X 映射和页表/CoW/TLB 协同仍未接入。

- T1.5 嵌套 VMAR / 延迟映射所有权：根拥有 HAL 用户页表并采用架构给出的范围，
  子 VMAR 在父容器中预留整个区间，支持固定相对偏移与对齐随机选址。映射检查 VMO
  子范围、页对齐、用户权限、正常 RAM 类型及 W^X；lookup 迭代经过嵌套区域。
  当前建立延迟映射记录，尚不提交数据页或安装 PTE；完整直接映射可显式移除。
  地址空间用平面基数树持有节点，区间树仅保存永不复用的 ID；删除剪空路径并缩短
  根层。全部图分配在最终 Scope 登记之前完成，失败恢复旧拓扑和账目。构造与关闭
  用 linked/closed 的 SeqCst 交接覆盖发布窗口，旧记录不能删除同址新映射。
  映射同时登记创建者 Scope effect 和源 VMO 弱观察者；任一方关闭均自动撤销。
  回调和登记 token/VMO 引用释放在地址空间/VMO 锁外；关闭 VMAR 时迭代清理后代，
  断开外域已关闭 VMAR 对空间的强引用，使仍存活的外域对象不保留原 Scope 的空间
  与页表账目。锁次序记录在 docs/kernel/locking.md；SMP ticket/lockdep 尚未实现。
  11 项宿主 debug/release 测试通过，覆盖逐次构造失败、两个索引扩容边界、全部
  64 位索引路径剪除、父域/源 VMO 关闭的确定性暂停窗口、三方并发关闭、兄弟隔离、
  外域对象与最终弱引用，以及 1000 层 VMAR 加 1000 映射的小栈零分配回收。
  workspace、host/native clippy、x86_64 裸机核心、格式与 28 文件架构边界检查通过；
  外域关闭对象不保留原地址空间的路径经 Miri 通过无泄漏（256 KiB arena，52.43 秒，
  保留 11 项底层指针来源告警）。缺页/PTE、部分解映射、CoW 降权和 ASID/TLB 协同
  仍待接入，不将逻辑映射记录视为已可运行的用户地址空间。

- 嵌套 VMAR 内核验收：使用真实 Scope/slab/RAM 用户根，在真实 16 KiB 内核栈上
  创建 1000 层外域 VMAR 与 1000 个远端延迟映射。耗尽四个 Scope 的可分配字节预算，
  关闭源 VMO 自动撤销全部对应映射，兄弟映射仍可查询；随后关闭根，1000 个外域对象
  仍由活跃 Scope 持有，但已关闭并释放对原地址空间的引用。各层最终弱引用释放后，
  quota、slab、物理帧和内核页表数量全部恢复。
  TCG debug/release 及 HVF debug 各 27 passed / 0 failed；故障注入为
  28 passed / 1 failed、退出码 1，后续用例继续运行。此项验证根表所有权和逻辑映射
  的自动撤销；真实已安装 PTE 的失效与 EL0 缺页处理仍是后续工作，M1 尚未整体验收。

- T1.5 缺页核心与 CoW/PTE 一致性：缺页先检查权限并在地址空间锁外准备 VMO 页，
  再按映射 ID 与页身份复核，固定页引用后安装 4 KiB 叶项；共享页只读，私有写缺页
  自动复制。克隆成功准备后撤销原 VMO 全部已安装 PTE，复制只撤销对应页的全部
  别名，逻辑映射保留。changing 窗口返回 SHOULD_WAIT，所有回调均在 VMO 锁外；
  撤销必须等硬件失效完成再释放页引用，已标脱离但仍在 unmap 的映射也参与屏障。
  Scope 关闭遇到转换由在途操作继续完成关闭，配额凭据保留实际资源寿命。
  新可执行 PTE 发布前执行 HAL 指令缓存同步；运行中修改代码的同步协议仍待接入。
  19 项 VMAR 宿主 debug/release 用例通过，新增并发重复缺页、偏移/权限、跨空间
  别名、克隆和内核 CoW 写失效、页引用/页表 OOM 回滚、同 VA 新身份、发布/脱离中
  克隆及失效中关闭；1000 层区域与 1000 个已安装映射在零预算、小栈下完整回收。
  workspace、host/native clippy、x86_64 裸机核心、格式和 28 文件架构边界检查通过；
  失效窗口与关闭用例经 Miri 通过无泄漏（62.33 秒，保留 11 项底层指针来源告警）。
  既有 TCG debug 的 27 项内核测试回归通过。真实页表的缺页/CoW 联合验证下一步
  补充；EL0 异常分发、部分 unmap/protect、ASID 与 SMP 激活协议仍未完成。

- 缺页关闭边界修正：新增确定性暂停 Scope 的 LIFO 关闭回调用例，复现从根 VMAR
  发起缺页时只检查根 Scope、漏掉路径中已进入 Disposing 的外域子区域的问题。
  页面准备前与 PTE 发布前现在均核对整条区域路径及映射创建者的 Scope；尚未执行
  对象关闭回调也会拒绝请求，且不提交新 VMO 页。回归用例修复前失败、修复后通过，
  VMAR 宿主测试增至 20 项并全部通过。

- T1.5 缺页与已安装映射原生验收：新增 HAL 受限硬件探针接口，通过 VMAR 锁内临时
  AT S1E0R/W 检查权限与物理身份，不暴露可变页表或持久激活。真实 RAM 根验证父
  VMO 克隆后 PTE 撤销、共享只读、私有写复制、跨空间别名失效、内核 CoW 写和源
  Scope 关闭；RX 缺页覆盖逻辑权限与指令缓存同步路径，尚未执行 EL0 指令。
  既有 1000 层外域 VMAR/1000 远端映射用例升级为实际安装 PTE，在 16 KiB 内核栈、
  四个 Scope 字节预算耗尽时完成撤销；兄弟 PTE 保持有效，最终配额、slab、物理帧
  和内核页表数量全部恢复。TCG debug/release、HVF debug 各 28 passed / 0 failed；
  故障注入 29 passed / 1 intentional failure，退出码 1，后续用例继续运行。
  宿主 workspace、20 项 VMAR debug/release、host/native clippy、x86_64 裸机核心、
  格式和 28 文件架构边界检查通过。探针安装时清理 TLB，持久激活、ASID 复用及
  跨 CPU 失效仍需后续独立验收；M1 尚未整体验收或合并。

- T1.5 Resource(MMIO) 创建权限：新增 Scope 拥有的页对齐物理区间对象；可信启动
  入口授予平台 MMIO 范围，缩窄/授权检查精确对象能力、MANAGE、到期/撤销、Scope
  活跃状态与完整边界，错误不会先创建对象。该权限授予独立对象创建；后续能力
  撤销阻止新创建，接收方 Scope 负责已创建对象及映射的整体撤销。MMIO 区间不被
  视为 RAM 所有权，不占用 phys_pages；元数据和最终弱引用按既有 Scope 机制记账。
  2 项宿主 debug/release 测试覆盖错误对象/权限/到期、缩窄和越界、极高物理地址、
  构造 OOM 回滚、关闭与最终弱引用；workspace 和 host/native clippy 通过。
  Physical VMO 的映射接线与原生验收在下一提交记录。

- T1.5 Physical VMO：经 Resource(MMIO) 精确能力与区间检查后，创建固定物理区间
  VMO；新增类型统计，活动设备页数不等同 RAM 分配量。Physical 不持有 FrameSource
  或 RAM 页树，不清零、不复制、不向伙伴分配器释放设备地址；RAM 提交租约、字节
  写入及 CoW 返回 NOT_SUPPORTED。VMAR 仅接收与 VMO 一致的内存属性，MMIO 固定
  Device/XN，禁止 Normal 别名和执行；缺页按子范围偏移发布 PTE，沿用身份复核、
  Scope/VMO 撤销与失效先于元数据释放的协议。数据区间不收 phys_pages，页表和
  映射元数据仍由各自 Scope 支付。资源创建能力的后续撤销不追溯撤销已完成的创建；
  接收方 Scope 负责已创建 Physical VMO 和其跨空间映射的生命周期。
  3 项新增宿主用例验证权限、偏移/属性、禁止 RAM 操作、跨空间别名、独立创建权限、
  源 Scope 撤销和构造/页引用/页表 OOM 回滚；VMAR debug/release 共 23 项通过。
  workspace、host/native clippy、x86_64 裸机、格式及 29 文件架构边界检查通过；跨域
  设备撤销用例经 Miri 通过无泄漏（62.77 秒，保留 12 项底层整数转指针来源告警）。
  原生用例从设备树选取 UART MMIO，在零数据页配额下创建 VMO，临时 AT 探测两根
  页表的 RW/RO Device 别名与关闭后的消失，不访问实际寄存器；耗尽字节预算后
  完整回收，quota/slab/页帧/内核表数量恢复。TCG debug/release 与 HVF debug 各
  29 passed / 0 failed；故障注入 30 passed / 1 intentional failure、退出码 1，
  后续用例继续运行。Paged、部分 unmap/protect、ASID/TLB 与 EL0/用户 syscall
  接线仍待完成；M1 尚未整体验收或合并。

- T1.5 Paged 的 T1.11 前置：实现固定容量、Scope 记账的 Port 队列及固定 56 字节
  packet ABI；构造后投递、接收和关闭不分配。相同 key/kind/data 的 Signal 合并信号
  位并保留 FIFO 位置，可靠协议包与 User 包不合并；队列满返回 SHOULD_WAIT，发送方
  保留原包并等待可写后重试，不能静默丢包。最后 handle 或 Scope 关闭终止新投递、
  唤醒等待者；已排队包仍可读，排空返回 PEER_CLOSED。
  新增一次性、可取消的 WaitQueue，源只持弱登记，token 持有等待者；就绪检查与
  登记受同一条件锁保护，分配后重新检查，唯一 ID 阻止旧 token 误删复用槽位。
  唤醒批次在全部外层锁释放后执行；Port 的延迟通知入口供后续 VMO 缺页发布使用。
  12 项宿主 debug/release 测试通过，覆盖 FIFO/溢出、来源区分、逐次分配失败回滚、
  读写/关闭唤醒、取消和析构重入、分配中投递/关闭的确定性竞态、并发投递、1000 个
  等待者在 64 KiB 栈与零预算下的回收。workspace、host/native clippy、x86_64 裸机
  核心库、格式和 31 文件架构边界检查通过；跨 Scope 关闭与最终弱引用回收经 Miri
  通过无泄漏（51.16 秒，保留底层整数转指针来源告警）。Paged 请求/供页、Port 绑定
  与 deadline syscall、线程 kick 和 SMP 等待交接仍待接入，T1.5/T1.11 尚未整体验收。

- Port 原生验收：真实内核线程分别阻塞等待空队列可读、满队列可写和最后 handle
  关闭，通过 IRQ 屏蔽的条件检查/阻塞交接与锁外调度回调唤醒。16 KiB 内核栈上
  登记 1000 个读等待者，耗尽源/等待方两个 Scope 的字节预算后投递、合并和关闭，
  同时唤醒可写与关闭等待者；全部回调确认 preempt_count 为零。排空已关闭队列、
  释放登记与最终弱引用后，quota、slab、物理帧和内核页表数量全部恢复。
  TCG debug/release 与 HVF debug 各 30 passed / 0 failed；故障注入为
  31 passed / 1 intentional failure、退出码 1，after_failure 用例继续通过。
  本项验证内核 Port 核心与单 CPU 阻塞接线，未将其视为 port_bind/deadline syscall
  或 SMP 等待验收；M1 尚未整体验收或合并。

- T1.5 Paged VMO 内核核心：新增 Port 绑定、原始页索引去重的 PageRequest
  `[vmo, offset, 4096, request_id]`、满队列回滚/可写重试，以及校验编号的单页供页。
  供页准备和索引发布失败保留请求、退还临时资源；过期/重复/错误范围响应不能覆盖
  数据。确定性暂停供页分配并关闭 Scope 的回归复现并修正错误分类，返回 BAD_STATE。
  共享 pager 基底只保存不可变供页内容，各 VMO 的私有写沿用 CoW/PTE 失效；未供页
  的切片克隆和 collapse 保留基底偏移，不预读整个范围，也不把空洞当作匿名零页。
  单个 Waiter 联合等待供页、VMO/源/Port 关闭、Port 可写或 CoW 转换；就绪重查、
  部分登记失败回滚和锁外回调覆盖并发交接。关闭克隆不关闭源，源关闭后后代仍可
  使用已供页和私有页，空洞返回 PEER_CLOSED；共享资源按实际寿命保留原 Scope 配额。
  新增 13 项 Paged 宿主用例和 2 项 VMAR 接线用例，覆盖请求/供页去重、队列背压、
  各分配阶段失败、克隆偏移/隔离、并发缺页/供页、等待分配窗口、关闭/转换唤醒及
  页表模型中的 RO 基底/CoW 别名撤销。debug/release 通过；VMAR 合计 25 项。
  跨 Scope 关闭、存活后代私有复制与最终弱引用路径经 Miri 通过无泄漏（57.98 秒，
  保留底层整数转指针来源告警）；供页分配中关闭的竞态也经 Miri 通过（54.66 秒）。
  workspace、host/native clippy、x86_64 裸机核心、格式与 32 文件架构边界检查通过。
  协议与锁约定见 docs/kernel/vm.md、locking.md。
  EL0 trap、用户 vmo_supply/syscall、映射撤销/kick 的阻塞接线和 M2 文件 pager
  仍待后续实现；部分 unmap/protect、ASID/TLB 也尚未完成，M1 尚未整体验收或合并。

- Paged VMO 原生验收：内核线程通过 Port 请求实际 RAM 页，IRQ 屏蔽下进入阻塞，
  另一个内核 pager 线程供页后唤醒并核对字节。真实页表与 AT 探针验证供页前无 PTE、
  供页后的共享 RO 底页、父/子独立写缺页复制和跨地址空间别名撤销；探针恢复全部
  临时寄存器，仍不替代 EL0 指令执行或持久 ASID 激活验收。
  在真实 16 KiB 内核栈构造 1000 代克隆和 1000 个复合等待者，耗尽服务/客户 Scope
  字节预算后关闭 pager；全部等待只通知一次，原始映射撤销，后代已有页仍可读、
  空洞报 PEER_CLOSED。随后关闭客户域并释放最终弱引用，quota/slab/物理帧/内核
  页表数量完全恢复。TCG debug/release、HVF debug 各 31 passed / 0 failed；故障
  注入 32 passed / 1 intentional failure、退出码 1，after_failure 继续通过。

- T1.5 VMAR 部分解映射与保护：新增绝对地址范围事务，迭代穿过嵌套 VMAR；解映射
  接受空洞并保留子 VMAR 预留区，保护要求范围全部映射且保持 W^X/用户/缓存约束。
  拆分节点、回收缓冲和全部参与者校验在提交前完成，失败保留片段、PTE 和配额。
  新片段使用不复用的缺页身份，原 Scope effect/VMO 观察者作为稳定映射组继续拥有
  所有剩余片段，确保旧缺页不能恢复权限、在途 CoW 不漏失效、关闭不会误删重用空洞。
  权限改变先撤销受影响 PTE，后续缺页重新执行 CoW 与缓存同步；未改变的 PTE 保留。
  回收页引用/整组映射在失效完成且地址空间解锁后释放；关闭和整组撤销仍零分配。
  新增 9 项宿主用例，覆盖逐次分配失败、跨子 VMAR 空洞、关闭/缺页/CoW 确定性
  竞争、500 次混合操作与独立模型对照、千层嵌套与千片段小栈回收。VMAR 共 34 项、
  区间容器 8 项 debug/release 全通过；后者新增有序后继与独立模型对照。
  准备阶段关闭外域映射的竞态经 Miri 通过无泄漏（54.08 秒，保留底层指针来源告警）。
  workspace、host/native clippy、x86_64 裸机核心、32 文件架构边界、格式检查通过。
  ASID/定向 TLB、EL0 trap 与用户权限/syscall 接线仍待后续完成，M1 尚未整体验收。

- VMAR 范围原生验收：真实 ARM 用户页表验证局部 RO 降权、无覆盖保护回滚、共享页
  升级 RW 后仍先只读/写时复制，以及重用空洞后原映射 Scope 关闭不误删新映射。
  在 16 KiB 内核栈构造 1000 层 VMAR、1000 张数据页与 1000 个片段，经跨层范围
  保护/解映射后保留子预留区；耗尽根域与映射域字节预算，再撤销剩余片段并销毁
  整棵树，quota、slab、物理帧和内核页表数量恢复到测试前。TCG debug/release、
  HVF debug 均 32 passed / 0 failed；故障注入 33 passed / 1 intentional failure，
  退出码 1，after_failure 继续通过。AT 探针仍不替代持久 ASID 或 EL0 执行验收。

- T1.5 ASID 代数策略：HAL 新增按位宽参数化的分配池，预分配位图与最多 64 CPU
  活跃记录，编号零保留；一个地址空间的 Context 不可克隆，独立池拒绝外来绑定。
  同代复用与旧代升代均经过安装回调；编号用尽先完成全局失效，再开启新代，仍在
  CPU 上运行的编号继续保留，避免远端重新填充 TLB 后与新地址空间冲突。跨多次
  回卷不切换的 CPU 仍保留记录，升代更新全部对应 CPU；停用先完成 stop，再忘记
  活跃记录，旧缓存编号直到回卷才可复用。代数耗尽返回错误，禁止绕回零。
  新增 6 项集成用例和 1 项代数耗尽单元用例，覆盖 2/8/12/16 位完整编号遍历、
  64 CPU 掩码、长期活跃和多 CPU 升代、缓存标签与停用次序、独立 TLB 模型的
  10,000 次切换/停用，以及两处构造分配失败的回收和运行期零分配。debug/release、
  workspace、host/native clippy、x86_64 裸机核心和 32 文件架构边界检查通过。
  该提交只提供分配策略；TTBR0、定向 TLB、CPU 固定/停用与页表所有者保留尚未接线，
  当前 UserContext 仍走原有保守失效，未宣称真实 ASID 复用或 SMP 验收完成。

- T1.5 定向 TLB 前置修正：块描述符替换原来只向后端报告触发操作的 4 KiB，现有
  全局刷新掩盖了范围不足。新增缓存子页模型先复现整块降权后仍命中可写翻译，
  再将失效范围修正为描述符的完整跨度，覆盖整块保护、删除与块拆分的 break/make。
  回归还验证父表保持存活时的块删除不会遗留其他子页；16 项页表 debug/release
  用例全部通过。此修正是启用按地址失效的前提。

- T1.5 ARM 用户定向失效：UserContext 跟踪安装历史，单一硬件 ASID 的小范围
  （最多 64 页）使用无 TTL 提示的 VAE1IS，包含遍历缓存；大范围/整树使用
  ASIDE1IS。曾通过原始接口安装多个标签的根保守使用 VMALLE1IS，不能只失效最后
  一个标签。描述符写入与失效以 DSB ISHST → TLBI → DSB ISH/ISB 完成交接。
  新增 4 项宿主用例验证范围边缘、完整 16 位编号编码、阈值和多标签历史；连同
  16 项页表回归、workspace、HAL release、host/native clippy、x86_64 裸机核心、
  32 文件架构边界与格式检查全部通过。
  零 ASID 诊断窗口改为全局串行并固定 CPU，独占根表直到恢复；HAL 原生用例在
  同一次安装内，用自有 RAM 的 LDTRB/STTRB 填充翻译，降权后捕获精确写权限异常，
  再解映射并改用另一物理页，读到新字节。维护计数确认窗口内没有全局刷新或重新
  安装，另外验证按页/整 ASID 路径。临时省略 VAE1IS 的反向实验确实捕获仍可写的
  旧翻译；验收失败先恢复根表和释放资源再报错，其余 32 项用例继续通过。
  正常实现恢复后，TCG debug/release 与 HVF debug 各 33 passed / 0 failed；框架
  故障注入为 34 passed / 1 intentional failure、退出码 1，after_failure 通过。
  真实页帧、slab 和内核页表数量完整恢复。这是单 CPU 定向失效验收；ASID 池与
  TTBR0 绑定、编号回卷硬件验收、运行中根表停用和跨 CPU 完成仍待后续接线。

- T1.5 ARM 受管 ASID 接线：启动后建立唯一硬件池，按 CPU 的 8/16 位能力分配；
  根表私有持有绑定。固定 CPU 并持同一运行时锁完成编号选择、TTBR0 安装和活跃
  记录发布，同代切换不全局失效；回卷先完成 VMALLE1IS，才复用旧编号。初始化后
  拒绝原始 activate 绕过池，零 ASID 探针仍可暂时挂起并恢复受管根。
  停用先禁用低地址遍历并切至永久空根/ASID 零，再清除活跃记录。页表 Drop 新增
  retire 交接，按停用 → 整 ASID 失效完成 → 归还物理页 → 退还配额的顺序回收。
  完整代数身份避免旧根销毁误停复用同编号的新根；非当前根更新同时覆盖受管编号
  和诊断历史。当前仅接线 BSP，VMAR/调度器安全激活、所有者保留及远端停用仍待实现。
  原生用例交替访问同一 VA 的不同 RAM，验证无全局刷新切换、非当前根降权、诊断
  恢复、当前根销毁、2 位测试池多次真实回卷、旧代销毁及高于 255 的硬件 ASID。
  HVF 反向实验省略回卷失效后确实读到旧根物理页；清理后报告失败，其余 33 项继续
  通过。恢复正常实现后 TCG debug/release 与 HVF debug 各 34 passed / 0 failed；
  框架注入为 35 passed / 1 intentional failure、退出码 1，after_failure 通过。
  页帧、slab 和内核页表数量完整恢复；宿主页表引擎覆盖 retire/失效/释放顺序，
  Scope 表页集成增至 8 项，debug/release 通过，新增回收顺序用例经 Miri 无泄漏
  （51.53 秒，保留底层整数转指针来源告警）。workspace、HAL release、host/native
  clippy、x86_64 裸机核心、32 文件架构边界及格式检查通过。M1 尚未整体验收或合并。

- T1.5 异常接线的 T1.6 前置：新增 UserPtr<T>/UserSlice<T> 整数描述符，不暴露
  引用或 Deref。检查完整字节范围、乘法/加法溢出和架构边界，明确空缓冲与零大小
  类型行为；不将边界检查当作映射、权限或地址空间所有权证明。4 项宿主用例覆盖
  39/47/48 位用户区、最后一字节、跨界、null/内核地址、极值和类型属性，debug/
  release、HAL clippy 及 ARM/x86_64 裸机检查通过。实际 LDTR/STTR 与修复表待接线。

- T1.6 用户复制与修复表：新增 LDTRB/STTRB 字节复制，在访问首字节前检查完整
  用户范围；内核缓冲区使用普通指令。链接器只读修复表只登记两条用户访问指令，
  异常入口核对 EL1h、PC、读写方向、FAR/操作数及普通地址/翻译/权限故障，只修改
  ELR 返回 InvalidAddress；不吞掉内核缓冲区故障、外部中止或其他异常。复制中途
  失败保留已复制前缀，读取的未复制尾部保持原值；不自动提交缺页或等待 pager。
  启动明确开启支持的 PAN 并关闭 UAO，避免 LDTR/STTR 权限语义受旧状态影响；
  HVF 确认 PAN/UAO 均支持，实际先置 UAO=1，再通过启动策略清零，完成复制后检查
  两者保持原状态。默认 TCG Cortex-A72 不支持这两个特性，分别覆盖有/无扩展路径。
  2 项宿主修复表用例覆盖两个方向、四类故障、19 类拒绝条件及其他寄存器不变；
  原生验收覆盖跨页/未对齐往返、RO 与未映射故障、反复恢复、部分成功、根内撤销和
  物理页替换、越界和空缓冲，最终寄存器、页帧、slab 和内核页表数量完整恢复。
  TCG debug/release 与 HVF debug 各 35 passed / 0 failed；框架注入为 36 passed /
  1 intentional failure、退出码 1，after_failure 通过。workspace、HAL release、
  host/native clippy、x86_64 裸机核心、32 文件架构边界及格式检查通过；ELF 检查
  确认真实 LDTRB/STTRB 指令与两个只读修复记录对应。当前为 unsafe HAL 边界，
  进程/调度器所有权封装、EL0 异常与 syscall 的 ABI 状态转换仍待接线。

- T1.6 EL0 入口前置：TPIDR_EL1 永久指向 BSP 的 CPU 入口区，保存当前内核栈
  边界、应急栈顶、逻辑 CPU ID 和入口暂存空间；异常入口不再覆盖该 CPU 指针。
  TPIDRRO_EL0 暂存 x0 后立即从内核影子恢复，再检查栈和保存完整帧，避免破坏
  用户只读 TLS。上下文切换保存两个用户 TLS 寄存器，恢复前维护影子，新上下文
  从零开始。两上下文 100 次往返与 200 次 BRK 验证 x0–x30、CPU 指针和独立 TLS，
  退出后恢复调用者 TLS 并归还栈；保护页溢出和抢占等既有路径继续通过。
  TCG debug/release 与 HVF debug 各 35 passed / 0 failed；框架注入 36 passed /
  1 intentional failure，退出码 1，after_failure 通过。workspace、host/native
  clippy、x86_64 裸机核心、32 文件架构边界及格式检查通过。当前仍只有 BSP，
  实际 EL0 运行、每 CPU 调度状态和从核初始化尚待接线。

- T1.6 EL0 整数运行：HAL 新增恢复 x0–x30、SP_EL0、PC、NZCV 和用户 TLS 的
  ERET 入口，任一 EL0 异常回到原内核调用点并返回状态/事件。PC/SP 范围与对齐
  先检查；不可信 flags 只能设置 NZCV，不能选择 EL1、屏蔽中断或开启 UAO。
  CPU 入口区登记当前内核栈上的返回记录，退出校验位置，保存用户状态后清除，
  恢复内核 callee-saved 寄存器、TLS、SP_EL0 和 IRQ 屏蔽状态。EL1 异常保持原路径；
  IRQ/FIQ 和非访存事件不暴露过期 ESR/FAR，SError 保留有效 syndrome。
  4 项宿主用例覆盖清零初态、边界/对齐、不可信 PSTATE 的每一位和陷入分类。
  原生 RX 代码实际执行三个 SVC、TLS 指令和栈读写；读缺页/RO 写故障经直接改表后
  重试同一指令成功，还覆盖 NX、未定义/特权指令、FP 陷入、SP=0 的安全陷入及
  用户循环 IRQ 返回。IRQ 分发前停用根，恢复执行前重新安装，退出后页帧/slab/
  内核页表数量恢复。TCG debug/release、HVF debug 各 36 passed / 0 failed；框架
  注入为 37 passed / 1 intentional failure、退出码 1，after_failure 通过。
  workspace、HAL release、host/native clippy、x86_64 裸机核心、32 文件架构边界
  和格式检查通过。此项为真实 EL0 的 HAL 验收；VMAR/Process 安全封装、syscall
  生成/分发、异常 Port 与惰性 FP/SIMD 保存仍待接线，M1 尚未整体验收或合并。

- T1.6 syscall 生成基础：新增 `axon-abi/syscalls.toml`，显式定义首批 clock_get /
  handle_close / handle_dup / handle_revoke 的编号、标量签名、handle 权限和错误
  集合；宿主构建工具从同一文件生成共享 ABI 编解码/元数据、`axon-syscall` 的
  Handler/match 分发与 `axon-sys` 原始封装。拒绝重复编号/名称、未知字段/类型/
  权限/错误、遗漏权限声明及超过 8 入/7 出的签名；重排文件不改变生成结果。
  分发不缩窄调用号，handle 高位非零返回 INVALID_ARGS；错误清零附加寄存器，
  成功清零未使用返回值，Err(OK)/正数 Status/超宽成功结果均按 BAD_STATE 处理。
  4 项分发测试含 30,000 组畸形 handle，3 项 schema 测试及 1 项宿主用户库测试
  通过。workspace、host/native clippy、aarch64 用户库 release 汇编检查、x86_64
  裸机编译和 33 文件架构检查通过；CI 已纳入新 crate 的 aarch64 lint。
  四个用户封装的最终产物均确认 SVC #0、正确 x8 编号及未使用输入寄存器清零；
  宿主封装返回 NOT_SUPPORTED，不向宿主内核发 Axon 调用。TCG 启动回归
  36 passed / 0 failed。描述中的 rights 由具体处理器在操作时检查，不能视为已
  授权；当前测试使用测试处理器，Process/handle 后端、真实 EL0 SVC 分发接线、
  用户复制错误映射及其余 M1 调用仍待后续实现。M1 尚未整体验收或合并。

- T1.6 基础 syscall 处理器：`axon-syscall::Basic` 借用调用者的 handle 表、所属
  Scope 与可信内核时钟，构造时拒绝错误的记账 Scope；clock_get 实时采样，dup /
  revoke 通过现有表执行权限/到期/撤销检查，close 不依赖权限或时钟，允许清理
  已过期的槽位。复用表的事务发布、跨表撤销和 Scope 关闭流程，不另持资源所有权。
  3 项宿主用例覆盖权限拒绝、到期边界、旧 handle、跨表撤销、Scope 销毁、错误
  Scope、配额不足及分配失败；核对失败前后账本/handle 数与最终页帧/slab 全部归还。
  原生用例经生成分发器调用实际处理器，使用真实内核时钟/slab，完成 64 轮复制/
  关闭、旧代数拒绝、权限拒绝与撤销后资源恢复。TCG debug/release、HVF debug
  各 37 passed / 0 failed；框架注入 38 passed / 1 intentional failure，退出码 1，
  after_failure 继续运行。workspace、host/native clippy、x86_64 裸机核心、34 文件
  架构检查和格式检查通过。此项为内核分发器到能力表的接线，尚未接真实 EL0 SVC；
  Basic 不替代 Process 可运行状态/地址空间所有权，M1 尚未整体验收或合并。

- T1.6 原生 SVC 寄存器接线：HAL 提供经 AArch64 SVC 分类得到的 SyscallContext
  借用视图，读取完整 x8 与 x0–x7，只写回 x0–x7，保留 PC/SP/TLS/NZCV 及其他
  寄存器。SVC 立即数不参与调用号选择；宿主遍历全部 65,536 个立即数，原生
  既有用例也检查 SVC #0x1234。核心 dispatch_context 保持无架构分支和 unsafe，
  将视图接到生成分发器及真实 Basic 处理器，硬件已推进 PC 后不再次递增。
  新增 HAL 固定程序诊断独占 RX 代码/RW 栈/受管根，实际 SVC→分发→ERET→STP→
  BRK，读取用户实际写入 RAM 的八个结果；处理器及 IRQ 分发前停用根，恢复时
  重装，退出校验内核状态与根表先于 RAM 释放。新的原生用例覆盖四个 syscall、
  全八寄存器回复、权限拒绝、高位调用号/handle、错误清零、配额失败回滚、重复
  关闭、撤销后失效及 Scope/页帧/slab/页表回收。TCG debug/release、HVF debug
  各 38 passed / 0 failed；框架注入 39 passed / 1 intentional failure、退出码 1，
  after_failure 通过。workspace、host/native clippy、x86_64 裸机核心、34 文件
  架构检查通过。真实 SVC 使用 HAL 固定用户程序，尚非 bootfs 加载的 Process /
  axon-sys 程序；生产执行循环、VMAR 所有权、用户内存 syscall 与惰性 FP/SIMD
  仍待实现，M1 尚未整体验收或合并。

- T1.6 惰性 FP/SIMD：每个代数化 HAL 线程上下文拥有固定、清零的 528 字节镜像，
  包含 q0–q31、FPCR/FPSR。切换/异常入口清零 CPACR；只恢复带有效 EL0 返回记录的
  FP 陷入。另一线程实际首次使用时才保存旧拥有者并加载新镜像，随后重试同一 PC；
  同拥有者返回与整数线程不传输状态。退休当前拥有者先清除身份再允许槽位复用，
  非拥有者退休不驱逐存活镜像。修正 roadmap 的 FPEN 位：01 仍拦截 EL0，11 才
  允许用户执行；有界内核保存/加载窗口使用 01，其他可选 FP 扩展控制保持关闭。
  3 项宿主用例覆盖布局、惰性拥有者与完整代数退休。原生用例在独立 HAL 栈上下文
  中交替 32 轮检查全部 Q 高低半部、FPCR/FPSR，覆盖整数线程零额外传输、实际
  1.0+2.0、拥有者销毁/槽位复用后的零态、非拥有者销毁与 CPACR 内核禁用；最终
  页帧/slab/页表归还。临时省略 q30/q31 保存的反向验证检测到状态损坏，38 passed /
  1 failed，后续用例继续；源码已恢复。最终 TCG debug/release、HVF debug 各
  39 passed / 0 failed；框架注入 40 passed / 1 intentional failure、退出码 1，
  after_failure 通过。workspace、host/native clippy、x86_64 裸机核心、34 文件
  架构边界和格式检查通过。FP 所有权当前绑定 BSP 的固定上下文 bank；Thread 的
  Scope 接线与 SMP 每 CPU 拥有者/迁移保存仍待 T1.7/T1.8，M1 尚未整体验收或合并。

- T1.5/T1.6 VMAR 安全用户运行：新增架构无关 PageTableRun 与根 VMAR 的单次运行
  接口，保留地址空间/映射帧至异常返回。HAL 封闭 UserFrame/ResidentTablePage
  证明真实 RAM 所有权，Scope 收据经 RetainedTablePage 透明保留证明；模拟地址
  后端不能借安全 API 执行用户指令。安装前校验完整页表及每个叶的保留帧，拒绝
  外来根/子表、循环、额外描述符位、设备/非缓存/块页和未拥有的物理叶。运行只
  保留地址空间锁，异常返回先停用受管根再释放锁，随后才执行缺页、SVC、IRQ/
  调度或关闭。原始 unsafe 入口仍拒绝持锁，内部专用入口仅允许一个锁。
  新增 3 项页表校验、2 项 VMAR 宿主测试及 2 项封闭类型编译失败用例；并发关闭
  Scope 等待当前运行片段，表页和数据页在返回前保持存活。5 项新增行为测试经
  Miri 通过；VMAR 测试仍有现有 buddy/slab 整数转指针的 provenance 警告，非
  strict-provenance 验证。原生实际 VMAR/VMO 代码完成 FP 首次使用、代码/数据/
  CoW 写/栈缺页、clock_get SVC→EL0 写回、用户循环 IRQ、代码 Scope 撤销与
  根关闭后拒绝运行，核对根停用、锁释放及页帧/slab/页表全回收。TCG debug/
  release、HVF debug 各 40 passed / 0 failed；框架注入 41 passed / 1 intentional
  failure，退出码 1，after_failure 通过。workspace、host/native clippy、x86_64
  裸机核心、34 文件架构检查与格式检查通过。当前 BSP 每次运行全表校验，地址
  空间内执行串行；Process/Thread、分页器阻塞循环、SMP 活动引用/远程停止和
  完整 syscall 集仍待后续实现。详见[用户运行](../kernel/user-execution.md)。
  M1 尚未整体验收或合并。

- T1.7 进程资源容器：新增安全的 axon-process 层，Process::create 从父 Scope
  委派配额，创建独立根 VMAR、handle 表与 Process KernelObject，返回进程、
  根 VMAR 及子 Scope 生命周期所有者。Process 只持 ScopeControl 弱引用，避免自身 journal
  所有权环；丢弃 Scope 所有者或关闭父 Scope 会终止仍被外部 Arc 保留的进程。
  名称限制 64 UTF-8 字节并拒绝 NUL，工厂和各次分配失败均回滚临时子 Scope。
  显式终止先在进程锁内转入 Terminating/移走资源，在锁外销毁根、关闭 handle
  表并强制关闭 Scope，最后发布 Terminated。首次退出码保留，回调重入/并发
  请求不能提前发布完成。此前取出的资源引用随之失效，物理页可先于元数据 Arc
  释放。6 项宿主测试覆盖配额与身份、逐次失败回滚、禁用分配后的终止、Scope
  所有者丢弃、父关闭/创建竞争和终止回调重入。并发终止/回调重入用例经 Miri
  通过；Miri 使用 512 KiB 测试堆，仍有现有 buddy/slab 整数转指针的 provenance
  警告，非 strict-provenance 验证。原生用例在实际进程资源中映射
  RX 用户代码、进入 EL0 返回 SVC，然后终止 1,000 个对象/handle，核对旧引用
  失效、退出码以及 Scope/委派配额、页帧/slab/页表全回收。TCG debug/release、
  HVF debug 各 41 passed / 0 failed；框架注入 42 passed / 1 intentional failure，
  退出码 1、after_failure 通过。workspace、host/native clippy、含 process 的
  x86_64 裸机核心、36 文件架构边界与格式检查通过。此项是进程创建/资源终止
  基础，Thread/调度器接线、proc_start、用户 syscall、异常 Port 与寄存器管理
  尚待继续，M1 尚未整体验收或合并。详见[进程容器](../kernel/process.md)。

- T1.7 调度任务准备与回滚：HAL 增加未发布 PreparedContext 和仅允许从未执行
  上下文的 cancel，拒绝当前/挂起/已退出/旧代数身份。创建和退休均在 META 锁内
  完成栈映射变化，避免先释放槽位再解除旧映射造成复用竞争；代数耗尽不回卷。
  调度器预留固定线程槽与退休队列，256 优先级 FIFO 使用固定节点及四字位图，
  入队/唤醒/轮转/退出不再分配。Scoped prepare 预留私有整数/TLS/FP 状态、
  调度元数据与 4 页栈配额，入口闭包单独按实际分配计费。PreparedTask 保持
  Created，start 复查 Scope 后才发布 Ready；取消、配额不足、容量耗尽和关闭
  后启动失败均回滚。上下文先在锁外销毁，再释放捕获/收据，旧调度代数不能唤醒
  复用槽位的新任务。新增宿主所有权回滚、位图边界/满队列测试及 20,000 次 FIFO
  模型对照；原生覆盖全部失败路径、取消/启动/阻塞/退休和回调重入，核对 Scope
  配额、页帧/slab/页表全回收。TCG debug/release、HVF debug 各 42 passed /
  0 failed；框架注入 43 passed / 1 intentional failure、退出码 1，after_failure
  通过。workspace、host/native clippy、x86_64 裸机核心、37 文件架构检查与格式
  检查通过。这是 Thread 创建/启动事务的基础；运行任务的 Scope 停止、Thread
  对象、用户执行循环与 kick 仍待接入，M1 尚未整体验收或合并。
  详见[任务准备与回滚](../kernel/scheduler.md)。

- T1.7 Thread 对象与调度接线：axon-process 新增 Scope 所有的 Thread、唯一
  ThreadRunner 与可信 ThreadRuntime 后端协议，sched::Task 适配上一项的准备/
  发布/撤销接口。对象与执行端共享头部/状态但不互持 Thread Arc，避免入口闭环；
  创建检查同进程 Scope/名称，所有分配及最终 journal 发布失败均归还活动登记。
  Created→Ready→Running/Blocked→Stopping→Terminated，停止请求保留首个退出码，
  只有执行端完成/取消才发布 TERMINATED。kick 锁存后唤醒，BSP 以 IRQ 屏蔽覆盖
  park、条件检查与阻塞。Blocked 整数寄存器可读写，HAL UserRegisters 验证 PC/SP，
  Copy 快照避免持锁调用 Clone/Drop。进程增加 Running 和活动线程计数，清理完成且
  全部线程确认后才终止；最后线程退出与拒绝新登记在同一锁内完成，锁外清理资源。
  7 项新增宿主测试覆盖生命周期/寄存器/kick、无分配退出、逐次分配失败、准备与
  发布期间 Scope 关闭、后端启动失败及最后退出/新创建竞争；发布前关闭 Scope
  用例经 Miri 通过，仍有既有分配器整数转指针警告，非 strict-provenance 验证。
  原生通过真实 Thread/调度上下文进入 EL0，完成 SVC 后阻塞、整数修改、kick 恢复、
  FP/TLS 保留、显式线程/进程终止、未启动取消，核对首个退出码、确认前无终止信号
  及配额/页帧/slab/页表回收。TCG debug/release、HVF debug 各 43 passed / 0 failed；
  框架注入 44 passed / 1 intentional failure、退出码 1，after_failure 通过。
  workspace、host/native clippy、x86_64 裸机核心、39 文件架构检查和格式检查通过。
  此项是内核 Thread 生命周期，诊断 SVC 尚非 thread_* 用户 ABI；生产执行循环、
  分页器等待、proc_start bootstrap handle、异常 Port 与 FP 状态读写仍待继续，
  M1 尚未整体验收或合并。详见[线程生命周期](../kernel/thread.md)。

- T1.5/T1.7 复合缺页等待：VMAR 新增 arm_fault/FaultWait，将映射组变化与 VMO
  供页/转换等待组合；先在地址空间锁内核对身份/权限并登记映射，再于锁外登记
  VMO，即使两次登记间发生解除映射，也保留已通知状态。部分 unmap/protect 在
  提交前预留通知批次，提交后锁外唤醒；完整解除、祖先销毁与映射 Scope 关闭在
  锁外释放节点时关闭队列。每个映射组及 RAM VMO 的队列由对应 Scope 记账，
  失败/取消退还全部登记。VMO 的通用 arm_fault 也覆盖匿名 CoW 失效窗口；转换
  完成或关闭后通知，物理 VMO 不登记 RAM 等待。已就绪的映射/VMO 无需分配即可
  返回重试提示，配额耗尽不会阻止这个路径。新增 5 项宿主测试覆盖供页与 Port
  背压、六种撤销、匿名 CoW、逐次分配失败、取消及两次登记间的解除映射；最后
  一项经 Miri 通过，仍有既有分配器整数转指针警告，非 strict-provenance 验证。
  原生任务实际阻塞至供页、部分解除、降权、根销毁或映射 Scope 关闭，核对重试
  结果及 Scope 配额/页帧/slab/页表全回收。TCG debug/release、HVF debug 各
  44 passed / 0 failed；框架注入 45 passed / 1 intentional failure、退出码 1，
  after_failure 通过。workspace、host/native clippy、x86_64 裸机核心、39 文件
  架构检查及格式检查通过。这补齐持续用户执行循环所需的阻塞协议；EL0 生产
  循环、thread_exit syscall 及异常 Port 接线仍待继续，M1 尚未整体验收或合并。

- T1.7 进程 Scope 临时权限：新增 ScopeControl/Process 的 `with_scope` 回调，
  通过弱节点短暂取得分配与登记权限，不增加生命周期所有者；原 owner 关闭后
  仍拒绝新分配。无锁跨回调，正常返回与 panic 展开均释放临时引用。宿主 Scope
  10 项、Process 13 项及相关 clippy 通过，包含借用期间关闭、记账恢复和展开测试。
  这是持续执行循环的分配入口，尚未新增用户 syscall 或完成 M1。

- T1.7 HAL 用户事件分类：新增架构无关 UserEvent/MemoryAccess；仅将当前受支持
  的 lower-EL translation/access-flag/permission fault 交给 VMAR，拒绝无效 FAR、
  S1PTW、未知 ISS2、current-EL 及非分页中止。SVC 判定与寄存器视图共用分类，
  IRQ 与平台致命异常分别保留。8 项 HAL user_context 测试通过，含 fault status
  穷举与畸形 syndrome；连续执行循环接线另行提交。

- T1.6/T1.7 持续原生用户循环与 thread_exit：新增 `kernel/src/user`，将真实
  ThreadRunner/调度上下文、VMAR.run、HAL 事件、生成的 SVC 分发和 IRQ 抢占连接。
  每次事件处理前停用用户根并释放地址空间锁；SHOULD_WAIT 保存整数快照，登记
  映射/VMO 复合等待，在同一 IRQ 屏蔽段检查停止、kick、通知并阻塞。借用 Scope
  的分配回调在阻塞前结束；唤醒先撤销登记再恢复快照。kick 对故障指令触发重试，
  未供页时重新等待。无异常监督者的同步异常/无效访问终止进程 Scope；FIQ/SError
  保留平台致命诊断。schema 追加编号 4 的 `thread_exit()`，运行适配器成功后
  正常释放 Runner 并返回调度 trampoline，不再 ERET；Basic 无执行端时返回
  BAD_STATE，宿主用户封装仍为 NOT_SUPPORTED。原生新增 9 种情形覆盖连续时钟/
  句柄 SVC、高位调用号拒绝、FP/TLS、匿名与 paged 缺页、供页、kick、解除映射、
  线程终止、Scope 关闭、未定义指令、只读保护、无限 EL0 的真实 IRQ 抢占，以及
  一个线程退出后保留阻塞同伴；核对退出后指令不执行与全部资源回收。TCG
  debug/release、HVF debug 各 45 passed / 0 failed；故障注入 46 passed /
  1 intentional failure，退出码 1，after_failure 继续通过。workspace、host/native
  clippy、x86_64 裸机核心、41 文件架构边界及格式检查通过。异常 Port、其余
  proc/thread syscall、启动 handle 事务、FP 状态读写及 M1 其他任务仍待继续，
  本阶段尚未整体验收或合并。详见[持续用户执行](../kernel/user-execution.md)。

- T1.7 异常报文与 HAL 元数据：新增 ExceptionKind/ExceptionReport，以既有 56 字节
  PortPacket 承载线程 koid、非零恢复序号、类别、syndrome、address、pc，拒绝错误
  包类型、零标识与未知类别。HAL 提取原始故障 PC，区分读/写/取指、对齐、断点、
  未定义指令与其他同步异常；FnV 和非访存事件不导出过期 FAR。ABI 报文往返与
  拒绝测试、9 项 HAL user_context 测试通过，监督状态机及执行循环另行提交。

- T1.7 异常监督状态机：Process 可原子更换/解除 Port 绑定，分配失败保留旧绑定；
  绑定在进程锁外撤销，等待组合绑定变化与 Port 可写/关闭。Thread 在投递前保存
  快照，满队列保留报告、重试不重复发送；delivered 与入队在 Thread 锁内共同
  发布，通知在全部源锁外完成，可同步编辑/回复。仅匹配、已投递、未回复的序号
  可恢复，普通 kick 不授权异常继续；更换绑定保留编辑快照、刷新序号并清除旧
  回复。5 项新增宿主测试覆盖可靠投递/立即重入回复、过期/重复拒绝、替换/解除、
  逐次分配失败及两处销毁竞争，Process 共 18 项通过。复合登记中途更换绑定经
  Miri 通过（108.82 秒），仍有既有分配器整数转指针警告，非 strict-provenance
  验证；真实 EL0 监督路径另行提交，用户权限检查与 syscall 仍待接线。

- T1.7 原生异常监督接线：持续用户循环将未修复缺页和同步异常交给异常 Port，
  在根已停用、资源锁已释放后挂起并可靠投递，明确回复后恢复监督者编辑的快照。
  更换绑定重新投递且刷新序号；无绑定、Port 关闭、监督者 Scope 消失或监督存储
  失败走终止回收，外部停止保留首个退出码。复合等待继续使用 BSP 的 IRQ 屏蔽
  检查/阻塞交接，普通 kick 不批准异常恢复。新增原生 ktest 的 14 种场景覆盖
  连续报告、缺失映射、只读写入、断点、取指、PC/数据对齐、满队列、更换/解除
  绑定、旧序号、重复回复及全部关闭路径，并核对页帧/slab/页表/Scope 回收。
  当前 HVF 对未对齐独占读取直接完成，诊断核对其实际数据；TCG 对该访问产生
  数据对齐报告，另一个 PC 未对齐场景在两者都必须实际报告并修复恢复。TCG
  debug/release、HVF debug 各 46 passed / 0 failed；故障注入 47 passed /
  1 intentional failure、退出码 1，after_failure 通过。workspace、host/native
  clippy、x86_64 裸机核心、43 文件架构边界及格式检查通过。内核监督链路已接通，
  绑定/Port/恢复用户 syscall、其余 proc/thread syscall、FP 状态读写与 M1 其余
  任务仍待继续，未作阶段整体合并。详见[异常监督](../kernel/exceptions.md)。

- T1.7 HAL FP 状态调试：新增可选 `UserFpContext`，在上下文元数据锁内拒绝
  running/dead/stale 身份，固定代数后同步惰性 owner 的硬件寄存器。写入只撤销
  目标 owner，替换全部 Q/FPCR/FPSR 并保持私有 padding 为零，恢复时按硬件的
  EL0 控制位规则装载。原生诊断覆盖首次使用前编辑、读取最新硬件值、owner/
  非 owner 编辑、无中间 FP 任务的重新装载、复用后的旧 ID 拒绝和零初始化；
  宿主 3 项 FP 策略测试、TCG debug 46 passed / 0 failed。Thread 对象及用户
  syscall 接线继续独立实现，M1 尚未整体验收或合并。

- T1.7 Thread FP 状态读写：新增可选 `ThreadFpRuntime` 与 Thread 的
  `read_fp_state`/`write_fp_state`，仅接受活跃 Scope 中的 Blocked 线程。
  复制期间按 Thread 状态 → 调度器 → HAL META → FP bank 固定状态和代数，
  已唤醒排入 Ready 的任务仍可编辑；运行、停止、退出和旧身份拒绝访问。
  该后端叶操作无分配/阻塞/回调，既有生命周期后端调用继续在 Thread 锁外。
  宿主 Process 共 19 项通过，新增覆盖状态限制、禁止分配时的复制及后端错误。
  原生两个 EL0 线程经异常 Port 挂起/恢复，核对全部 32 个 Q 与 FPCR/FPSR 的
  首次使用前编辑、最新 owner 快照、owner/非 owner 修改、跨线程装载不覆盖
  编辑、kick 后排队状态修改、无其他 FP 任务时重新装载及退出后拒绝；资源全回收。
  TCG debug/release、HVF debug 各 47 passed / 0 failed；故障注入 48 passed /
  1 intentional failure，退出码 1，after_failure 通过。workspace、host/native
  clippy、x86_64 裸机核心、43 文件架构边界和格式检查通过。内核 FP 读写链路
  已接通，用户状态 ABI/复制/权限检查及其余 proc/thread syscall 仍待继续，
  M1 尚未整体验收或合并。详见[FP 状态](../kernel/fpsimd.md)。

- T1.6/T1.7 VMAR 安全用户复制：新增可选 `PageTableCopy` 与根 VMAR 的
  `copy_from_user`/`copy_to_user`。地址空间锁固定层级与 mapping pins，HAL 核对
  所有叶项的 RAM/常驻表页所有权后短暂安装根，以 LDTRB/STTRB 和既有 fixup
  执行；成功或错误返回前停用根，再释放锁。复制无分配/缺页处理/调度回调，
  不绕过 CoW 或 RO，完整越界预检不写前缀，硬件中途失败保留已复制前缀。
  显式 fault/分页器等待须在复制外完成，根/子 VMAR/外层锁/关闭状态严格检查。
  宿主新增 2 项覆盖嵌套跨页、无分配、部分失败和销毁竞争；竞争经 Miri 通过
  （53.56 秒，仍有既有分配器整数转指针警告，非 strict-provenance 验证）。
  原生检查未保留物理叶项拒绝、未驻留页、CoW 隔离、保护后只读写失败、跨页
  前缀、越界/溢出/空缓冲及根停用/页帧/slab/页表回收。TCG debug/release、
  HVF debug 各 48 passed / 0 failed；注入 49 passed / 1 intentional failure、
  退出码 1，after_failure 通过。workspace、host/native clippy、x86_64 裸机核心、
  43 文件架构边界和格式检查通过。此项补齐指针类 syscall 的安全复制基础，
  线程状态 ABI、权限分发和其余 proc/thread 调用仍待继续，未合并 M1。
  详见[用户复制](../kernel/user-access.md)。

- T1.7 寄存器字节格式：固定 General=1 / FloatingPoint=2 选择器与 AArch64
  288 字节整数、528 字节 FP 镜像，显式小端编解码，不转换用户字节为 Rust 引用。
  新增 HAL `RegisterImage`，编码保留故障 PC/SP 并只输出 NZCV；解码拒绝非法
  PC/SP、额外 flags、长度不符或 FP 非零保留字节，完整校验后才返回新值。
  Q/FPCR/FPSR 全位保留，私有 padding 清零。ABI/HAL 各 2 项新测试覆盖全部
  字段、非对齐输入、长度穷举、标志位与故障快照；相关 clippy、workspace check、
  原生内核构建检查及 x86_64 裸机核心检查通过。尚未发布 thread_read_state /
  thread_write_state 调用号，类型/权限/复制接线继续实现，M1 未整体验收或合并。
  详见[线程状态格式](../kernel/thread-state.md)。

- T1.3/T1.7 类型化对象查找：`KernelObject` 提供实际类型身份，新增
  `HandleTable::lookup_object<T>`。先复用完整 handle/撤销/到期/Scope/rights
  检查，再通过安全 Arc downcast 核对具体类型；不根据 ObjKind 做指针转换。
  成功仅保留既有 Scope 记账 Arc，不新增逻辑 handle 或分配。宿主覆盖同 Kind
  不同实现拒绝、权限优先、到期/撤销/关闭、配额不变及稳定对象存储；该用例经
  Miri 通过（150.75 秒，既有整数转指针警告仍在，非 strict-provenance 验证）。
  原生 handle 表验收在双方字节配额耗尽后查找、拒绝错误类型，撤销后新查找
  失败而先前引用仍可安全释放；TCG debug/release、HVF debug 各 48 passed /
  0 failed。workspace、host/native clippy、x86_64 裸机核心及 43 文件架构边界
  通过。此接口供线程/进程等对象 syscall 的权限分发使用；M1 尚未整体验收。

- T1.6/T1.7 线程状态与 kick 用户调用：追加固定编号 5/6/7，生成原始用户封装、
  权限/错误元数据及分发桩；实际 Thread 类型查找先核对 INSPECT/MANAGE 权限。
  General/FP 镜像使用 HAL 固定栈缓冲，完整输入复制与校验成功后才编辑 Blocked
  目标。原生适配器逐页处理匿名/CoW/分页请求，等待前结束 Scope 临时借用，根表
  不活动且无资源锁跨阻塞；供页后重新核对权限并重试固定的原始 SVC 请求。
  kick 取消复制等待返回 CANCELED，不授权异常恢复。新增真实 EL0 验收覆盖跨页
  全字段往返、FP 修改实际装载、权限/格式/地址拒绝、输出供页、两页输入逐次
  到达、取消/非法输入不修改目标、返回寄存器编辑不改变请求，以及等待中关闭
  handle/解映射；最终 Scope/页帧/slab/页表全回收。TCG debug/release、HVF debug
  各 49 passed / 0 failed；故障注入 50 passed / 1 intentional failure、退出码 1，
  after_failure 通过。workspace、host/native clippy、x86_64 裸机核心、45 文件架构
  边界与格式检查通过。线程/进程创建启动及异常监督用户调用仍待接入，M1 未整体
  验收或合并。详见[线程状态调用](../kernel/thread-state.md)。

- T1.7 thread_start 用户调用：追加编号 8，要求 MANAGE；原生适配器构造干净
  入口状态，由类型化 Thread 查找授权后复用既有验证/启动事务，不新增分配。
  完整保留入口、栈和两个 u64 参数；AArch64 x0/x1 接收参数，其余整数寄存器、
  TLS/条件标志清零。非法 PC/SP 保留 Created 可重试，重复启动返回 BAD_STATE；
  映射权限在实际执行时经既有缺页/监督路径处理。扩展真实 EL0 验收，从另一个
  进程线程启动目标，核对权限优先、无效 handle、地址/对齐边界、失败后正确启动、
  高位参数、初始状态和重复启动不改快照，最终资源全回收。宿主新增线格式用例，
  Basic 与宿主用户封装拒绝缺失后端。TCG debug/release、HVF debug 各 49 passed /
  0 failed；workspace、host/native clippy、x86_64 裸机核心、45 文件架构边界和
  格式检查通过。线程创建、proc_create/proc_start 与异常监督用户调用继续实现，
  M1 尚未整体验收或合并。详见[启动调用](../kernel/syscalls.md)。

- T1.2/T1.7 对象发布事务：新增 `Scope::create_object_with`，先构造并临时登记
  Scope 所有权，再于锁外执行能力/返回 handle 发布。失败或展开先幂等停止对象，
  再移除精确登记；成功保留 Scope 记录并正常释放 token 弱引用，不泄漏账本。
  保留的失败对象 Arc 不能重新获得 handle；并发 Scope 销毁与回滚只停止一次。
  宿主 3 项新增用例覆盖逐次对象/能力/handle 分配失败、无分配提交/回滚、保留
  引用失效及销毁竞争；竞争用例经 Miri 通过（93.48 秒，仍有既有整数转指针警告，
  非 strict-provenance 验证）。原生扩展对象验收，64 次发布失败恢复完整 Scope
  记账，随后成功提交并核对页帧/slab 回收。TCG debug/release、HVF debug 各
  49 passed / 0 failed；workspace、host/native clippy、x86_64 裸机核心、45 文件
  架构边界和格式检查通过。此事务是 thread_create 创建后发布失败不遗留隐藏
  对象/任务的前提，实际 syscall 接线继续实现，M1 未整体验收或合并。

- T1.7 thread_create 用户调用：追加编号 9，验证实际 Process 的 MANAGE 权限，
  完整复制 0–64 字节 UTF-8 名称并拒绝 NUL；空名忽略地址。新增 Thread 的发布
  构造器，预备任务、栈、对象及能力树计入目标 Scope，返回 handle 表项/配额归
  调用者；最后插入表成功才提交 Scope 所有权。任何构造/能力/handle 发布失败
  取消预备上下文并归还进程登记，不留下隐藏线程。新句柄具有 ALL 权限、badge=0、
  无额外期限，目标 Scope 关闭仍撤销它。名称分页前不创建线程，供页后重查权限，
  kick 或关闭句柄不能在重试中发布线程。新增宿主 Thread 回滚用例经 Miri 通过
  （108.41 秒，既有整数转指针警告仍在，非 strict-provenance 验证）；新增真实
  EL0 ktest 覆盖跨页中文/空名/64 字节、坏名称/地址/类型/权限、调用者 handle
  与目标对象/物理页/字节配额耗尽、重复回滚、名称供页/取消/句柄关闭及创建后实际
  启动，最终所有资源回收。TCG debug/release、HVF debug 各 50 passed / 0 failed；
  注入 51 passed / 1 intentional failure、退出码 1，after_failure 通过。
  workspace、host/native clippy、x86_64 裸机核心、45 文件架构边界及格式检查通过。
  proc_create/proc_start、异常监督用户调用与 M1 其余任务继续实现，未整体验收或合并。

- T1.4/T1.7 Scope 能力对象：新增 `ScopeObject`，把直接子 Scope 的生命周期
  所有者转入父 Scope 记账的控制对象；保留控制 handle 不阻止子 Scope 完成配额
  回收。对象以可取消登记保留于父 journal，最后 handle 关闭、父销毁或发布失败
  都在锁外释放子所有者与登记，撤销导出能力且归还父引用；登记返回前已被销毁的
  竞争会拒绝安装 token。bootstrap 仅提供内核保留所有权的 root 非拥有视图。
  弱 ScopeControl 补齐关闭后的查询、disposer、请求/ack/deadline/完成检查，不跨
  回调持控制对象锁。7 项宿主用例覆盖配额独立、最后关闭、逐次失败、根/父约束、
  grace 与发布销毁竞争，1,000 层控制对象链在 root Drop 后完整回收。竞争用例
  经 Miri 通过（93.74 秒，既有整数转指针警告仍在，非 strict-provenance 验证）。
  原生循环创建/处置/关闭 64 次，TCG debug/release、HVF debug 各 50 passed /
  0 failed；workspace、host/native clippy、x86_64 裸机核心、46 文件架构边界及
  格式检查通过。多句柄发布和 proc_create/syscall 接线继续实现，未整体验收或合并。

- T1.3/T1.7 新对象多句柄发布：新增 `insert_new_caps`，先准备全部记账 lease、
  Scope/能力撤销登记和隐藏表项，最终在表写锁内复查存活及权限、消费代数，并以
  一个共享可见门同时开放所有句柄。失败在锁外逆序撤销精确 Entry，不消费未公开
  代数；迟到回滚不能删除复用同一数值的新句柄。接口仅供独占新对象的构造器，
  临时 lease 的最后关闭钩子要求调用者撤销整个构造过程，不代替既有句柄转移。
  5 项新增宿主用例覆盖逐次分配失败、260 次部分发布回滚、隐藏句柄查找/关闭拒绝、
  撤销/Scope 销毁/表关闭竞争及同值替换保护；并发用例经 Miri 通过（618.63 秒，
  11 项既有整数转指针警告仍在，非 strict-provenance 验证）。原生重复回滚 260
  次后首次成功句柄仍为代数 1，最终所有配额/页帧/slab 回收。TCG debug/release、
  HVF debug 各 50 passed / 0 failed；workspace、host/native clippy、x86_64 裸机
  核心、46 文件架构边界和格式检查通过。proc_create 的三句柄返回接线继续实施，
  M1 未整体验收或合并。

- T1.7 proc_create 用户调用：追加编号 10，父 Scope MANAGE 授权先于名称复制，
  四个完整 u64 配额维度以寄存器传入；完整名称验证后才构造独立子 Scope/进程。
  Process、根 VMAR/页表、空 handle 表与对象能力归子 Scope，控制对象/能力归父
  Scope，三个返回表项与 handle 配额归调用者。新对象批次最后原子发布 Process /
  root_vmar / Scope；失败关闭整个构造器并归还委派额度，不遗留部分能力。新增
  2 项宿主用例逐次注入 64 个分配位置并验证身份、初始状态、完整回收、权限与输入
  优先级；线格式覆盖全宽配额/地址、三返回值、非法高位与错误清零。新增真实 EL0
  ktest 覆盖跨页中文/空名/64 字节、错误名称/地址/类型/权限、四维配额不足、父委派
  后无控制对象额度、调用者仅余 0/1/2 个 handle 的重复回滚、分页供给/kick/关闭
  句柄/父 Scope 销毁重试，以及新进程创建线程后关闭 Scope 撤销整组资源。
  TCG debug/release、HVF debug 各 51 passed / 0 failed；故障注入 52 passed /
  1 intentional failure、退出码 1，after_failure 通过。workspace、host/native
  clippy、x86_64 裸机核心、47 文件架构边界和格式检查通过。proc_start 的启动
  handle 交接、异常监督用户调用及 M1 其余任务继续实现，M1 尚未整体验收或合并。

- T1.7/T1.10 跨表 handle 交接：新增 `prepare_transfer` / `HandleTransfer`，要求
  TRANSFER 且保留 grant/badge/expiry，无需 DUP。先准备目标记账与隐藏表项，源
  在提交前仍可使用；失败撤销精确目标，不恢复已被关闭/撤销的源。提交按唯一表
  ID 顺序锁住两表，重查权限/到期/存活及目标 Scope，再不可失败地移除源并开放
  目标；无锁读者可见短暂交接空隙，不产生双份新权限。源 lease/登记延后至外层
  guard Drop 释放，提交不分配、不运行对象回调，供启动事务在资源锁内使用。
  5 项宿主用例覆盖权限/归属/配额、逐次分配失败、260 次回滚不消费代数、关闭/
  撤销/销毁、竞争消费同一源及反向锁序；三表竞争经 Miri 通过（352.74 秒，1 MiB
  测试 arena，11 项既有整数转指针警告仍在，非 strict-provenance 验证）。原生
  260 次取消后在双方字节额度耗尽时提交、归还源配额并完整回收。TCG debug/
  release、HVF debug 各 51 passed / 0 failed；workspace、host/native clippy、
  x86_64 裸机核心、48 文件架构边界与格式检查通过。同表移动及 IPC 多句柄事务
  随 T1.10，proc_start 接线继续实施，M1 未整体验收或合并。

- T1.7 初始进程启动事务：新增可选 `ThreadStartRuntime::try_start_with` 与
  `Thread::start_initial`，核对真实所属进程、寄存器、活跃 Scope 及双方 Created。
  后端先完成全部失败检查，再调用无分配叶提交；成功后不可失败地发布 Ready，
  进程转入 Running 后才释放 Thread 锁供 Runner 执行。失败保留预备运行时和
  Created 状态，可重试且不消费外部启动 handle。锁序为 Thread 运行时/状态 →
  Process → 调度 → 有序 handle 表 → Scope；空后端及外层交接 guard 均在锁外
  析构，原有消耗式 ThreadRuntime::start 行为保留。3 项宿主用例覆盖错误输入、
  后端拒绝、交接失败重试、禁用分配后的实际 handle 移动及并发唯一初始启动。
  原生预备任务验收覆盖失败后保持 Created、额度耗尽后提交、重复提交拒绝、真实
  运行/退出、Scope 关闭后的保留与显式取消。TCG debug/release、HVF debug 各
  51 passed / 0 failed；workspace、host/native clippy、x86_64 裸机核心、48 文件
  架构边界与格式检查通过。proc_start 用户调用接线仍待完成，M1 未整体验收或合并。

- T1.7 proc_start 用户调用：追加编号 11，先授权 Process/Thread MANAGE 与启动
  handle TRANSFER，再核对所属进程、双方 Created 和入口状态。目标表项由目标
  Scope 记账，预备失败保留源及 Created 任务；最终将跨表消费与初始任务发布
  组成不可分割的启动提交，源登记在资源锁外释放。完整保留 grant/badge/expiry，
  无需 DUP；目标 x0 接收完整 arg0，x1 接收目标本地 handle，其余初始整数状态
  清零。新增 2 项宿主用例覆盖逐次分配/后端拒绝、权限优先、回滚及 Runner 镜像；
  线格式检查全部三个 handle 高位与完整参数。新增真实 EL0 ktest 覆盖权限/类型/
  到期/归属/入口拒绝、目标配额耗尽和重复回滚、完整初始寄存器、源失效、目标
  实际使用无 DUP 的握手能力、重复启动保留备用 handle，最终全部资源回收。
  TCG debug/release、HVF debug 各 52 passed / 0 failed；故障注入 53 passed /
  1 intentional failure、退出码 1，after_failure 通过。workspace、host/native
  clippy、x86_64 裸机核心、48 文件架构边界与格式检查通过。异常监督用户调用及
  M1 其余任务继续实现，M1 尚未整体验收或合并。

- T1.7 异常监督用户调用：追加编号 12/13 的 proc_bind_exception_port 与
  thread_resume_exception。绑定先检查实际 Process MANAGE，再检查非 INVALID
  Port SIGNAL；INVALID 明确解除，线格式拒绝高位截断。新绑定按目标 Scope
  分配后替换，失败保留原监督者；不消费或复制逻辑 handle，解除无需分配。
  恢复要求 Thread MANAGE 与完整 u64 的当前已投递、未回复序号，禁止零/旧/
  重复回复；成功只确认并唤醒，不改寄存器，执行端仍检查停止与监督者存活。
  新增 2 项宿主用例覆盖逐次分配回滚、权限优先、无分配解除/恢复及投递限制；
  线格式覆盖两类 handle、全宽序号和返回清零。新增真实 EL0 ktest 分别验收解除
  和最后关闭 Port，覆盖失败保留原绑定、更换监督者/旧回复拒绝、状态读写修复
  PC 后真实执行、kick 不恢复、重复回复拒绝及 PEER_CLOSED 终止，最终全部资源
  回收。TCG debug/release、HVF debug 各 53 passed / 0 failed；故障注入 54 passed /
  1 intentional failure、退出码 1，after_failure 通过。workspace、host/native
  clippy、x86_64 裸机核心、48 文件架构边界与格式检查通过。Port 用户队列接口
  继续随 T1.11，Scope 用户调用和 M1 其余任务继续实现；M1 未整体验收或合并。

- T1.4 scope_create 用户调用：追加编号 14，按实际父 ScopeObject 的 MANAGE
  授权委派四个完整 u64 配额维度，支持零配额和嵌套 Scope。子固定控制块、控制
  对象及能力树由父记账，返回表项/handle 配额由调用者承担；发布失败关闭整个
  新子节点、撤销父登记并归还委派额度。成功返回 ALL 权限、零 badge、无额外
  到期时间的控制 handle，其最后关闭强制回收子树；Basic 与原生适配器共享实现。
  新增 3 项宿主用例遍历 40 个分配位置、验证权限/到期/类型、空配额、已关闭父
  拒绝及独立记账；线格式覆盖全宽配额和返回清零。新增真实 EL0 ktest 覆盖四维
  超额、父字节/对象与调用者 handle 配额不足、重复回滚、零额度创建、嵌套委派、
  非最后关闭保留权限及最后关闭撤销孙 Scope/资源，最终全部配额/页帧/slab/页表
  回收。TCG debug/release、HVF debug 各 54 passed / 0 failed；故障注入 55 passed /
  1 intentional failure、退出码 1，after_failure 通过。workspace、host/native
  clippy、x86_64 裸机核心、49 文件架构边界和格式检查通过。Scope 查询与处置
  用户调用继续实现，M1 未整体验收或合并。

- T1.4 scope_info 用户调用：追加编号 15 与 200 字节固定小端快照，INSPECT
  授权后输出被管理 Scope 的身份/三态、四组四维配额、effect/子节点/收据计数及
  disposer/deadline/通知/确认/强制/宽限完成标志。显式字节编解码，无 Rust 引用
  转换或 padding 泄漏；截止时间存在位区分无期限与有限的零/MAX。Disposed
  保留 limit、其余额度归零，控制 handle 存活时仍可查询。查询不分配目标资源，
  各计数按现有锁独立采样；复制前释放对象租约，供页重试重新授权并重新采样。
  新增 2 项 ABI 用例覆盖全字段布局/非对齐/非法状态与标志/长度边界；2 项宿主
  用例覆盖三态与完整配额、禁用分配后的查询、权限优先和复制错误。新增真实
  EL0 ktest 覆盖跨页输出与哨兵、地址/尺寸拒绝、目标额度耗尽、两页逐次供给后
  返回最新 Disposing 快照、kick/关闭 handle/解除映射，以及收据延迟和最终
  Disposed 状态；全部资源回收。TCG debug/release、HVF debug 各 55 passed /
  0 failed；故障注入 56 passed / 1 intentional failure、退出码 1，after_failure
  通过。workspace、host/native clippy、x86_64 裸机核心、49 文件架构边界及格式
  检查通过。disposer 和处置/完成等待用户接口继续实现，M1 未整体验收或合并。

- T1.4 disposer 控制用户调用：追加编号 16/17 的 scope_set_disposer 与
  scope_dispose_ack。前者先授权实际 Scope MANAGE，再授权 Notification SIGNAL；
  INVALID 清除，其他非法/过期/错误类型保留原绑定，仅 Active 可修改。全程不
  分配，不消费 handle，也不要求 DUP/TRANSFER。后者用可信时钟确认已请求的
  销毁并推进清理，Active 拒绝，Disposing/Disposed 重复确认幂等；确认不等同于
  全部资源收据归还。2 项宿主用例覆盖权限/类型/到期、无分配替换与清除、通知
  最后关闭不确认、确认授权与收据延迟；修正了到期 fixture 从无 DUP 句柄派生的
  构造方式，改为独立到期能力。线格式核对每个 handle 高位与返回清零。扩展真实
  EL0 Scope 用例，在目标字节额度耗尽时替换/清除绑定，验证通知关闭仍保持宽限、
  宽限期禁止更换、错误确认不改状态、授权确认和最终资源回收。TCG debug/release、
  HVF debug 各 55 passed / 0 failed；故障注入 56 passed / 1 intentional failure、
  退出码 1，after_failure 通过。workspace、host/native clippy、x86_64 裸机核心、
  49 文件架构边界及格式检查通过。生产 scope_dispose 截止时间驱动与完成等待
  继续实现，Notification 用户等待随 T1.11，M1 未整体验收或合并。

- T1.4 Scope 物理完成通知：新增 Scope/ScopeControl/ScopeObject 的 arm_disposal，
  已完成返回 Ready，否则返回可取消的 DisposalWait。账户在最后收据和子委派归还、
  发布 Disposed 后在锁外一次性唤醒；disposer 确认、宽限结束不提前通知。waiter 和
  链表节点逐项由观察者记账，源只持 waiter 弱引用，guard 不延长 Scope 生命周期；
  源零额度、耗尽或已 Disposing 均可登记。取消精确移除并在锁外释放，批次迭代
  析构；自有等待必须随停止取消，避免自己的收据阻止完成。9 项宿主用例覆盖分配
  失败回滚、头/中/尾取消、不同观察者关闭、无分配 Ready、千个等待者、完成/停止
  与分配竞争、取消/登记与最后归还竞争、回调重入及 Scope 节点消失后最终唤醒。
  并发用例宿主运行 64 轮，Miri 运行 8 轮并通过；初次 64 轮 Miri 批次因解释
  开销在未完成时停止，不计通过。现有整数转指针警告仍在，非严格指针来源验证。
  原生既有销毁用例改为真实阻塞等待，确认和重设期限后仍等待弱引用收据，最后
  归还只唤醒有效登记一次，完整回收配额/页帧/slab/页表。TCG debug/release、HVF
  debug 各 55 passed / 0 failed；故障注入 56 passed / 1 intentional failure、
  退出码 1，after_failure 通过。workspace、host/native clippy、x86_64 裸机核心、
  50 文件架构边界及格式检查通过。生产截止时间驱动及 scope_dispose 用户接口
  继续实施，M1 未整体验收或合并。

- T1.4 生产 Scope 截止时间驱动：Scope 创建时在父记账的控制元数据旁预备工作
  节点，新增 DisposalQueue 与控制对象的 request_dispose_on。重复请求复用节点，
  已继承 Disposing 的零额度子 Scope 也可缩短期限；入队/扫描/取消不分配，不占用
  调用者额度，也不保留 Scope 生命周期所有者。有限批次在锁外推进到期清理，确认、
  重设期限、逻辑完成和节点消失通知重新扫描；每个过期期限只推进一次，忙碌树驱动
  由 rerun/完成交接，避免忙循环。回调展开恢复当前及未处理工作，队列解绑迭代完成。
  原生启动独立记账的常驻线程和一个固定定时槽，重排/取消不临时分配 Waker 或
  定时表节点，IRQ 只唤醒。服务优先级高于当前用户线程，防止持续运行者饿死到期
  清理；调用线程及其 Scope 可先完全退出回收。10 项宿主用例覆盖配额耗尽、千次
  重复请求、继承期限、队列接管、分配回滚、忙碌/重入/展开、并发销毁及千个节点
  清空；继承的零额度子期限交接经 Miri 通过，既有整数转指针警告仍在，非严格
  指针来源验证。验收纠正了有限扫描返回旧父期限的假设，必须消费唤醒标志重扫。
  新增原生用例覆盖真实期限、缩短、确认、最后所有者丢弃、过去期限、实际定时槽
  取消及调用方持续运行，最终配额/页帧/slab/页表全回收。TCG debug/release、HVF
  debug 各 56 passed / 0 failed；故障注入 57 passed / 1 intentional failure、退出
  码 1，after_failure 通过。workspace、host/native clippy、x86_64 裸机核心、
  51 文件架构边界与格式检查通过。scope_dispose 用户入口和完成等待接线继续
  实现，M1 未整体验收或合并。

- T1.4 宽限期现有资源执行：修正 Disposing 被执行层直接视为停止，导致 disposer
  无法运行清理代码的问题。账户独立保存单向关闭的使用标志，确认、截止或强制
  处置先关闭使用能力再推进回调；新分配/登记/线程启动仍要求 Active。ScopeControl
  与 Process 提供非拥有的短暂 with_live_scope，原生 syscall dispatch、已有线程
  停放/恢复/kick/寄存器操作和进程资源读取允许在宽限期继续。VMAR 明确区分诊断、
  现有使用与新发布，已驻留页复用仍复查 pin、权限与 VMO 一致性窗口，缺页/CoW/
  新 pin 拒绝。4 项宿主回归覆盖各结束路径、配额不增长及子完成不停止 Active 父
  Scope；VM 驻留页与父节点时间推进两项经 Miri 通过，保留既有整数转指针警告，
  非严格指针来源验证。验收纠正了初版驻留路径漏查一致性窗口、诊断被提前拒绝，
  以及子完成推进时间时误关活跃父节点的边界。新增真实 EL0 用例在自身宽限期执行
  时钟、Scope 快照复制与 handle 关闭，复制新 handle 被拒绝，确认后不再返回
  用户执行；最终账户、页帧、slab 和页表回收。TCG debug/release、HVF debug 各
  57 passed / 0 failed；故障注入 58 passed / 1 intentional failure、退出码 1，
  after_failure 通过。workspace、host/native clippy、x86_64 裸机核心、51 文件
  架构边界与格式检查通过。scope_dispose 用户完成等待继续实现，M1 未整体验收
  或合并。

- T1.4 用户销毁与完成等待：ABI 追加编号 18 scope_dispose，完整 u64 Instant
  期限和实际 ScopeObject MANAGE 验证。ScopeControl/ScopeObject 在短暂节点借用
  中先准备观察者，再提交常驻队列；失败不应用本次请求，已完成目标不创建等待
  存储。原生适配器退出借用后停放线程，账户最终 Disposed 才返回全零成功；期限
  结束宽限而非等待超时，最后弱引用/子元数据仍会延迟返回。kick 只取消当前订阅，
  已提交的处置和独立期限继续；关闭准入 handle 不撤销已提交操作。调用者停止时
  先丢弃 guard，避免自身处置等待自己的资源收据。7 项宿主用例覆盖权限优先、
  每次等待分配失败回滚、零剩余额度目标、收据延迟、取消/重设期限、其他队列
  拒绝和最后所有者在准备期间关闭；该关闭交接经 Miri 通过，保留既有整数转指针
  警告，非严格指针来源验证。另验收完整期限线格式、非法 handle 高位及零化结果。
  新增 EL0 用例覆盖空/已完成目标、调用者额度耗尽且目标仍 Active、确认、真实
  截止、kick 后重新等待、handle 关闭、调用者先完全回收及自身停止，最终配额/
  页帧/slab/页表恢复。TCG debug/release、HVF debug 各 58 passed / 0 failed；
  故障注入 59 passed / 1 intentional failure、退出码 1，after_failure 通过。
  workspace、host/native clippy、x86_64 裸机核心、51 文件架构边界与格式检查
  通过。继续实现 T1.4 千对象/映射的进程树整体验收及 M1 其余任务，阶段尚未
  验收或合并。

- T1.4/T1.7 最后线程退出保留已提交的 Scope 处置：千对象进程树验收发现，父层
  宽限结束后最后一个执行端确认停止，会再次强制关闭 Scope，跳过子层宽限并提前
  撤销子控制 handle。现在先转入 Terminating、关闭新线程和资源租约准入；若 Scope
  已在 Disposing，保留资源给原 journal 的逆序撤销。进程回调或后续显式强制终止
  可以取走这些资源，均保留第一个退出码；取走后并发/重入者不能提前发布完成。
  新增宿主回归在修复前稳定失败，覆盖父确认前/后退出、正常逐层确认/显式强制四种
  组合，禁用分配后验证资源、子通知顺序、完成信号和配额恢复。axon-process 25 项、
  workspace、host/native clippy、x86_64 裸机核心、51 文件架构边界与格式检查通过。
  四种组合经同一 Miri 用例通过（保留 11 条既有整数转指针警告，非严格指针来源验证）。
  千对象 EL0 集成验收单独提交并在下一条记录；M1 尚未整体验收或合并。

- T1.4 千对象进程树原生集成验收：内核构造父进程的 1000 个 VMO、驻留映射和
  handle，加上两个子进程各 128 组，共 1256 组；实际启动三个 EL0 工作线程，
  其中一个阻塞在外部 pager，另由 EL0 监督者调用 scope_dispose 和逐层确认。
  验证父宽限内继续执行、最后父线程退出仍保留父层资源、子层逆序宽限和撤销、
  所有工作线程停止、跨 Scope 导出 handle 与驻留 PTE 失效，以及无关监督者对象
  仍可使用。显式保留页引用和 VMO 最后弱引用，分别核对物理页/元数据收据阻止
  销毁返回；释放后 Scope 才 Disposed，四维配额、委派预算、子数、handle 计数、
  全局页帧/slab/页表计数完全恢复。所有已发布任务先清理，再由无 unwind 的外层
  ktest 断言。进度轮询使用 50 ms 间隔：固定指令 TCG 的千页校验调试测量约
  7.2 ms，原先 1 ms 轮询会由测试自己的定时器反复打断进入 EL0 前的准备。
  TCG debug/release 与 HVF debug 各 59 passed / 0 failed；故障注入为 60 passed /
  1 intentional failure，退出码 1，after_failure 继续通过。workspace、host/native
  clippy、x86_64 裸机核心、51 文件架构边界和格式检查通过。该用例由内核准备
  负载、EL0 执行处置；完全由用户调用创建负载的独立 utest-runner 仍待 VM syscall
  和 bootfs 接线。继续 M1 后续功能，未整体验收或合并。

- T1.5 vmo_create 用户调用：追加编号 19，先授权实际 ScopeObject 的 MANAGE，
  字节大小向上对齐到 4 KiB 页；新增 Vmo::anonymous_with 事务发布器，在 Scope
  登记后由外部闭包创建能力树和 handle 表项，失败停止临时 VMO 并移除 journal
  条目。对象与能力计入目标 Scope，调用者 handle 计入调用者自身 Scope；零大小
  创建合法的空 VMO，不分配物理页。Basic 因无帧源返回 BAD_STATE，原生适配器
  传入 RamFrames。宿主 4 项新增测试覆盖创建元数据/稀疏页、权限/到期/撤销/类型/
  Scope 销毁拒绝、逐次分配失败全回滚、目标对象/字节与调用者 handle 配额耗尽
  及零物理页配额下延迟提交；线格式覆盖全宽 size、高位 handle 拒绝、错误目录
  及稳定编号/权限。宿主用户库测试更新。新增匿名 VMO 发布失败宿主用例，核对
  停止后页租约与弱引用的配额保留与最终回收。
  新增真实 EL0 ktest 覆盖权限/类型/到期/撤销/高位 handle 拒绝、目标对象/字节与
  调用者 handle 配额不足的重复回滚、零物理配额下四种大小的稀疏创建、延迟提交
  与清零页验证、handle 关闭后 Scope 仍拥有对象、scope_dispose 被物理页租约阻塞，
  最终配额/slab/页帧/页表数量完全恢复。
  TCG debug/release 各 60 passed / 0 failed；workspace、host/native clippy、
  x86_64 裸机核心、52 文件架构边界及格式检查通过。继续实现 VMO/VMAR 其余用户
  调用，M1 尚未整体验收或合并。

- **vmo_read / vmo_write** (T1.5, commit `6f88078`, branch `codex/m1-kernel-core`)
  新增 syscall 20 `vmo_read` 和 syscall 21 `vmo_write`：ABI 定义带 READ/WRITE
  权限约束；handler 以页粒度循环，逐页 commit 后通过栈缓冲传输，每次用户拷贝
  前释放页租约，避免 VMO 锁跨越 wait/retry；native dispatch 通过 scope_memory
  接入 LDTR/STTR 用户拷贝；Basic 路径返回 BAD_STATE 桩。
  Handler 宿主测试（4 项）：单页/跨页/全 VMO 三页往返、READ-only 拒绝写 /
  WRITE-only 拒绝读、越界/溢出/空操作、短用户缓冲错误传播。
  线格式测试：hostile boundary 更新至 22、稳定目录 22 条、READ/WRITE 权限校验、
  offset/buffer/size 完整保留与 handle 高位拒绝。
  新增真实 EL0 ktest：通过 vmo_create 创建 VMO、vmo_write 128 字节已知模式、
  清空用户缓冲、vmo_read 读回并由内核侧比对验证往返数据一致；错误用例覆盖
  ACCESS_DENIED（衰减权限）、INVALID_ARGS（越界）、BAD_HANDLE、空操作成功。
  TCG 61 passed / 0 failed；workspace 测试通过、clippy 无警告、52 文件架构边界
  及格式检查通过。继续实现 VMO/VMAR 其余用户调用。

- **vmo_clone** (T1.5, commit `eb56fe3`, branch `codex/m1-kernel-core`)
  新增 syscall 22 `vmo_clone`：以 CoW 语义在目标 Scope 配额下克隆 VMO，共享未修改
  页面，任一侧写入触发私有拷贝；offset/len 选择源 VMO 的字节窗口（0/0 = 全范围）。
  ABI 定义带 DUP（源 VMO）和 MANAGE（目标 Scope）权限约束；handler 查找源 VMO
  和目标 Scope，调用 clone_cow 创建子对象后以 ALL 权限发布根能力并插入调用者表。
  native dispatch 接线；Basic 路径返回 BAD_STATE 桩。
  线格式测试：hostile boundary 更新至 23、稳定目录 23 条、DUP/MANAGE 权限校验、
  offset/len 完整保留与双 handle 高位拒绝、错误目录及 BAD_STATE 返回值校验。
  宿主用户库测试更新。
  TCG 61 passed / 0 failed；workspace 测试通过、clippy 无警告、52 文件架构边界
  及格式检查通过。继续实现 VMO/VMAR 其余用户调用。

- **vmo_supply** (T1.5, commit `0e58fa8`, branch `codex/m1-kernel-core`)
  新增 syscall 23 `vmo_supply`：向 pager VMO 供应单个 PAGE_SIZE 页面，调用者从用户
  缓冲区读取整页数据写入 VMO 的页对齐偏移处。request token 匹配未完成的 page-in
  请求，过期或重复 token 返回 `NOT_FOUND`，不覆盖数据；仅原始 pager VMO（非 clone）接受 supply。
  ABI 定义带 WRITE 权限约束；handler 查找 VMO 后从用户空间读取整页到栈缓冲，
  调用 supply_page 转发；native dispatch 接线；Basic 路径返回 BAD_STATE 桩。
  线格式测试：hostile boundary 更新至 24、稳定目录 24 条、WRITE 权限校验、
  offset/request/buffer 完整保留与 handle 高位拒绝、错误目录校验。
  宿主用户库测试更新。
  TCG 61 passed / 0 failed；workspace 测试通过、clippy 无警告、52 文件架构边界
  及格式检查通过。继续实现 VMAR 用户调用。

- **vmar_map / vmar_unmap / vmar_protect** (T1.5, commit `61708d3`, branch `codex/m1-kernel-core`)
  新增 syscall 24 `vmar_map`、25 `vmar_unmap`、26 `vmar_protect`，将内核 VMAR 操作
  暴露给用户空间。新增 `kernel/syscall/src/vmar.rs` 的 VmarCalls handler 模块，
  定义 5 位 flag 编码（writable / executable / memory type / fixed placement），
  含完整解码与保留位拒绝。
  vmar_map 创建惰性映射保留，FLAG_FIXED 选择固定地址或 ASLR 随机放置（offset
  作为最小对齐，0 = PAGE_SIZE）；native dispatch 使用定时器纳秒作为 ASLR 熵源。
  vmar_unmap 移除页对齐范围，接受空洞；vmar_protect 修改已映射范围权限，空洞拒绝。
  三者均要求 vmar:MAP 权限；vmar_map 额外要求 vmo:MAP。
  ABI 定义；Basic 路径返回 BAD_STATE 桩；native dispatch 接线。
  线格式测试：hostile boundary 更新至 27、稳定目录 27 条、MAP 权限校验、
  六参数/三参数/四参数完整保留与 handle 高位拒绝、错误目录校验。
  宿主用户库测试更新。
  TCG 61 passed / 0 failed；workspace 测试通过、clippy 无警告、53 文件架构边界
  及格式检查通过。T1.5 VMO/VMAR 用户调用全部实现完成。

### T1.6–T1.16 分支验收记录（尚未合并）

以下是 `codex/m1-kernel-core` 上不同提交的阶段性结果，不代表同一版本的完整验收。

- **T1.6–7**：生成原生 syscall ABI，支持 EL0 进程、线程、异常监督和退出回收。`3c48b13` 从内核启动 init，要求独立子进程回报测试结果；`da2442a` 修正 SMP 回收断言时序。
- **T1.8–9**：四核迁移掩码 `0xf`（`ef05c4e`）；预算测试一次实测 50,073,040 / 250,267,232 guest ns，约 20%。`1cc1ae2` 验证内核被动服务嵌套捐赠，`ccf3052` 实现预算拆分。仍使用全局就绪队列与周期时钟；托管地址空间限 BSP，未验证跨核用户态迁移和 Endpoint 捐赠。
- **T1.10**：`77ebd4b` 的 `AXON_IPC_BENCH=1 cargo xtask test --release` 同进程 EL0 寄存器 IPC 基线为 100,000 次往返，199,990 / 200,000 次定向交接，均值 3,734,272 guest ns/RTT。TCG 指令计时不是硬件延迟；交接次数不是跨地址空间汇编快速路径命中数。
- **T1.10 / T1.12 复测**：`1d61ce3` 上同一命令单核 72/72 通过。各 100,000 次往返，EL0 Endpoint 定向交接 199,979 / 200,000（99.9895%），均值 3,621,762 guest ns/RTT；EL0 Slot 为 199,986 / 200,000（99.993%），均值 3,620,245 guest ns/RTT。内核排队和定向路径均值分别为 119,144 和 115,662 guest ns/RTT。
- **T1.11–13**：`f85089a` 验证跨进程共享 VMO 的 futex 唤醒；`6ee943b`、`55152de`、`f68b946` 覆盖在途换绑、NEXT 改写、重放拒绝、短路和 Port 事件。`6c35fd0` 后四核 ktest 71/71，含 Channel 共享别名、门铃和关闭。10 万次 SPSC 往返仅在宿主测试验证。
- **T1.14–15**：`c89d366`、`fc030bc` 引入独立硬浮点目标和 VMO 堆。普通四核 release 启动观察到 `init stage=9 status=0 exit=0`、`UTEST PASS` 和 QEMU 正常退出。utest-runner 覆盖 handle、时钟、IPC 页和 futex，尚非全套；引导握手仍缺完整资源和调度授权。
- **T1.16**：`ec7876a` 的 Kani 0.68.0 检查通过权限衰减、旧代数隔离、配额守恒。撤销与 Scope 清理尚无通过记录。`87bf1c3` 的 18 秒 EL0 冒烟运行完成两个万次检查点，比较首批之后的 Scope 统计，不能排除首批泄漏。`0be85b9` 配置常规 600 秒、夜间 3600 秒检查。撤销与 Scope disposal 的生产路径 Kani harness 曾运行超过 15 小时仍无 verdict；缩小后的撤销 harness 也在 15 分钟和 5 分钟时限内无 verdict，随后删除，避免把超时误报为通过。五条有限生产不变式 harness（权限衰减、generation 隔离、配额守恒、撤销原子状态、Scope disposal 完成条件）已组合运行成功：Kani 0.68.0 / CBMC 6.11.0，`Complete - 5 successfully verified harnesses, 0 failures`。这仍不替代完整子树/journal drain 的并发集成证明，后者由 host 测试覆盖。
- **一小时实测**：前两次在检查点等待超时，第二次完成 66 批后等待 30,092 ms。`7a42ce0` 将 boot 线程退出轮询从 1 ms 调至 100 ms，保留 30 秒检查点超时。`cargo xtask run --release --accel tcg --cmdline 'log=debug fuzz-seconds=3600'`（种子 `4d595df4d0f33173`）完成 447 批 × 10,000 次分派，未报告 Scope 统计漂移或 panic，`init stage=10 status=0 exit=0`、`UTEST PASS`、QEMU 退出码 0。该结果仅覆盖此种子和首批之后的检查点，不证明所有授权路径无泄漏。
- **四核实测**：`81dfffe` 的 `cargo xtask test --smp 4` 通过 72/72，独立验证迁移掩码 `0xf` 和 4 个未绑核线程同时占满在线核。`f94822a` 四核 release 普通启动通过，包括共享启动记录、运行时初始化和定时 futex 等待前后的 SIMD 寄存器比对。
- 当前工作树 `cargo test --workspace`（nightly-2026-10-01）合计 459 通过；`cargo xtask check-arch` 通过 61 个核心源文件。

## M2（实施中，尚未合并）

- 分支：`codex/m2-plugin-framework`。以下是阶段性结果，不代表 M2 全部验收通过。
- **T2.7–10、T2.12–13**：Windows + WSL、QEMU AArch64 TCG 实测 `cargo xtask run --profile server`。EL0 经 virtio-mmio DMA 读取 RNG，挂载只读 ext4，校验 `/etc/motd`，DHCPv4 取得 `10.0.2.15`。通过 virtio-console 执行 `ls`、`mount`、`cd /etc`、`pwd`、`cat motd`，验证错误路径 `NotDirectory`、`NotFound` 和 `exit` 正常关机。另在 release 版间隔 22 秒两次执行 `help`，确认服务不受启动超时限制；`--profile boot` 仍完成 `UTEST PASS`。
- **可重复验证**：`13f29b9` 加入 `cargo xtask test-server`。实际启动 QEMU，检查挂载、DHCP、ash 文件读取和缺失文件，在两次独立的宿主 TCP 连接上各比对 5,888 字节，核对正常退出。需要 AAVMF、QEMU 和 `mke2fs`（Windows 默认经 WSL）；交互测试可用 `cargo xtask run --profile server --echo-port 17007`，仅转发主机回环端口到 guest TCP 7。
- **T2.4**：宿主 demo-kvd 4 个并发客户端、64 次 handoff，最终核对 8,324 个键，零错误、零丢失。此项使用 `Realm` 的宿主后端，不是 EL0 Scope / VMO / Slot 联合验收。
- **T2.2**：AXI 兼容性检查已接入 `.github/workflows/axi.yml`，本地检查与远端 CI 执行结果分开记录。尚未运行远端 Actions。
- **T2.1 / T2.6**：`c7c6cea` 接通 `ipc_call_async` / `ipc_take_reply`，取回权限属于原提交 Port 表项；缓冲区不足或写回失败可用原 token 重试。`4fe8255` 增加同步请求的附属能力转移，超时不向调用者归还所有权不确定的句柄。
- **T2.2 / T2.10 / T2.12**：`cargo xtask test-server --release` 核对 `slot describe fs` 与完整 AXI 文件一致，通过 Slot 和回复 Port 动态调用 `fs`、`net`、`dev.blk.0`、`dev.net.0`、`dev.console.0`。连续三次换绑 net，保留同一客户端句柄和 DHCP 租约，每次重建 TCP 连接比对 5,888 字节。未验证已有 TCP 连接不断；只有部分方法已实现，JSON 下标不直接授予资源能力。
- **T2.3 / T2.4**：独立 EL0 demo-counter 经 `NEXT` 转发 8 次 `fs.statfs` 和 1 次 `fs.sync`，不计入 `net.link_up`，插入前后、摘除后及重启后返回值一致。真实断点异常连续触发 3 次重启和第 4 次熔断。将调用回复 Port、每代异常 Port 从根 Scope 移入短期子 Scope 后，根 Scope 的子项、账户、effect、未结算计费、已用及委派配额前后完全一致。
- **T2.4 原生 handoff**：`a749110` 的 `realm kvd stress` 在 QEMU 单客户端循环中保留同一 Slot，连续 16 次启动独立 EL0 影子进程、排空最后一笔异步 PUT、通过两页 VMO 转移状态、换绑并回收旧代。每轮复查全部已写入键，最终 512 个键，零错误。额外破坏一次快照版本，确认导入失败、代号不变、原实例可读写。压力运行期间还验证 TCP 回显，结束后完整 Scope 统计不变。与上面的宿主多客户端并发测试互补。
- **T2.4 / T2.8 / T2.11**：`689bd8c` 起，自动测试以独立的可写 virtio-blk 镜像连续冷启动四次，核对 0、2、3、4 条记录与有效补丁层，最终过滤查询各返回两次应用和两次撤销。交互运行保留 `target/axon-<profile>.journal`。目前为 128 KiB 定长卷（最多 255 条，记录及提交头分别校验、FLUSH），异常写入后拒绝继续写，不自动修复损坏卷。AP1 仅覆盖 fs 计数截获与 net 替换，并非通用 AXI Patch 或分段日志。
- **内核回归**：`cfb8a4c` 只对 KTEST 协议行严格解码 UTF-8，避免 WSL 的 UTF-16 提示遮蔽失败。QEMU 6.2 未正确报告未对齐 PC；8.2.2 在未映射目标也先报告取指缺页。`49da973` 将 PC 对齐用例的目标放在已映射的代码页，仍严格要求 `Alignment` 和准确 PC，独立执行缺页用例不变。QEMU 8.2.2 TCG 上 `cargo xtask test`、`--release`、`--smp 4` 各 72/72；`--inject-failure` 仅 `framework::injected_failure` 失败，`framework::after_failure` 通过，73/1，退出码 1。`cargo xtask test-server --release` 四次启动全部通过。
- **T2.1 / T2.12 共享执行器**：无堆 IPC 保留在 `axon-sys`，由 `axon-rt` 重导出。`01e9f12`、`a3ea211`、`2b23623` 接入单线程唤醒调度、任务取消与 Join、定时器、超时和按分支顺序优先的 `select!`。每个 Runtime 使用一个私有 Port；每次异步调用独占一份 Port 表项，取消只关闭这一项。ash 动态请求和空闲计时复用该 Runtime；1 ms 设备轮询尚未换成 IRQ。
- **T2.1 等待和取消**：`25f50be` 增加 `port_unbind`（52）及 `notify_take`（53）。取消按源、Port、key 精确匹配，已入队包仍可读，Reactor 不复用旧 key。`056a70c` 在 `cargo xtask run --release --profile boot` 实测：超时不早于截止时间，保留同 Port 的另一笔回复，原 Endpoint 随即可复用，Join 返回 42；预热后 128 次取消不改变源 Scope 统计；验证掩码消费、Channel 门铃与关闭、Slot 变更和 Endpoint 可读，最终 `UTEST PASS`。此检查点 workspace 683 项通过，严格 Clippy、架构检查及本地 AXI 基线检查通过；QEMU 8.2.2 内核 debug、release、四核各 72/72，server release 四次冷启动通过。
- **T2.1 有界并发**：`a5ee464`、`0c1aeeb` 将异步回复移出 Endpoint 当前交换，`ipc_defer_reply`（54）和 `ipc_finish_reply`（55）使用执行线程私有的一次性 token。同步调用仍有背压。`0ef7dfb`、`e2b7466` 在 EL0 验证 `Endpoint::serve`：并发上限 2，第三条留在内核队列，回复顺序 2、3、1，停服取消第四条，隐式回复槽为空。此检查点仅支持字节回复，后续已加入附属能力（见下）。
- **T2.2 语法与反射**：`c4a8fbf`、`895434e`、`8cad101` 支持协议与类型交错、位置型枚举字段（`_0` 起）、多行协议/方法文档、带引号和转义的 `@deprecated`。`67ba7c3` 生成只读 `SCHEMA`，无需启动时解析，包含本包类型及 import 声明；4 个协议的 `SCHEMA.describe()` 与解析器反射逐字段相同。这不是从任意未知 Slot 发现 schema。
- **T2.2 JSON Schema**：`76cfe5a`、`4f9ca81` 根据动态 codec 的布局生成独立的 `inputSchema` / `outputSchema`。例如 `cargo xtask axi-check axi/axon.sysgraph.axi --baseline axi/axon.sysgraph.axi --protocol Graph --import axi/axon.realm.axi --json target/graph.json`。本地用 Python jsonschema 4.23.0 Draft 2020-12 校验 18 个协议的 122 份方法输入/输出 schema，并验证 `Socket.connect` 的 12 个正反例。消息总大小、值数量与嵌套预算仍由 codec 另行检查。
- **T2.2 类型化调用**：`fdaf221`、`4d22fd5`、`ea39f89` 实现 `no_std` 的 `Message`、请求结构、响应类型、异步 server trait、分发与客户端。宿主编译仓库全部 18 个协议，检查动态/类型化线格式一致、非法载荷和错误路由。`6da524d`、`7acb0f3` 在 QEMU boot 实测：同一 `ResolverClient` 经 Reactor 与同一内核 Slot，依次调用两个同进程 EL0 测试 provider；分别验证 `NotFound` 和带代号的 IPv4 记录。不是外部 DNS 解析。字节传输层拒绝需要 capability 附件的签名；跨版本 struct 尾字段默认值/跳过现由显式 revision 转码处理，不代表 IPC 已自动协商版本。
- **T2.6 四核回归**：首次四核 71/72，缺页测试把收到唤醒误当成服务线程已退出。`6634d92` 用 `prepare_wait` 避免跨 CPU 丢唤醒，并在检查结果及回收前单独等待线程退出，保留页数据、撤权和资源断言。修复后 QEMU 四核连续 5 次 72/72，单核 debug、release 各 72/72；故障注入仅预期项失败（73/1、退出码 1，后续用例通过），boot 和 server release 四次冷启动回归通过。此检查点 workspace 697 项通过，格式、严格 Clippy、架构（63 个核心文件）和本地 `axi-check --baseline main` 通过（9 个新增文件）。
- **T2.1 / T2.2 附件与背压**：`slot_protocol` 检查完整 64 位协议身份。`ResourceSlot` 和生成的客户端/分发器校验活动分支的附件下标；异步请求和延迟回复持有真实能力。单核、四核 EL0 启动均通过 128 次双附件取消、16 轮跨进程双 VMO 往返。`ebaf2b3` 让正数相对延时至少让出一次执行权；`71873e0` 验证忙 Slot 的 2 ms 超时、128 次取消、Scope 无漂移及单次投递。仅无附件请求可选择等待首次准入，已提交的调用不重发。
- **T2.3 / T2.4 宿主与监督**：`#[plugin]` 在编译期核对 `plugin.toml`；本地服务与截获链按调用快照执行。`host!` 支持异构插件，加载成功才发布，插件与 disposer 使用独立子 Scope。EL0 验证失败、取消和卸载回滚、异步清理先于 ACK、两个共址插件隔离、`Instance` 五个方法及 `main!` 四代独立进程。宿主测试另覆盖 Realm 父链查找、遮蔽、子树重启预算、handoff 和回滚。
- **T2.5 事件**：本地类型化事件和 `Ctx` 订阅随实例卸载。`237078c` 实测两个 EL0 进程以真实 Subscriber Slot 完成五种模式共 9 次回调，注销后不再投递。跨进程 waterfall 逐次替换载荷，不提供本地 continuation。`d41903f` 要求持久事件在数据和提交头两次 FLUSH 成功后才投递；冷恢复校验历史事件但不再发布。AXJNL001 的磁盘 Realm 是 AXI Realm 加一。
- **T2.9 路径解析**：`d092a3a`、`ee64f91` 共用挂载与符号链接遍历，ash 和 AP1 读取都先检查真实路径组件。`d64ff03` 原生验证 `missing/..`、`motd/../motd` 分别报 `NotFound`、`NotDirectory`，失败后 cwd 不变。
- **T2.11 / T2.12 日志查询**：`625bad2` 检查点，`cargo xtask test-server --release` 四次冷启动依次恢复 0、3、4、5 条。两个 AP1 应用之间的 `ash/checkpoint` 事件经 Bus 写入，Journal Slot 每次只读出一条 `seq=1`，按生成类型核对完整 AXI 载荷；跨 Realm 查询和伪造写入均被拒绝。查询先过滤再计数，页受 IPC 和动态 JSON 预算限制，从最后一条序号加一续读。文本 `journal tail` 不是 Channel follow。
- **`625bad2` 宿主回归**：workspace 781 项通过，格式、严格 Clippy、63 个核心源文件架构边界和本地 `axi-check --baseline main` 通过。上述实测分属不同检查点，不等于阶段验收。
- **T2.4 Realm 管理**：`6bc0037`、`bf5fc2e`、`76dfeed` 将 Manager 的 list、describe、create_child_realm、dispose_realm 接到实际树和内核 Scope。声明 ID 不随换代和兄弟节点移除变化；管理根隐藏祖先，递归销毁先撤销后代 Bus 会话。原生验证 team/job 两级委派、同名拒绝、禁止删除管理根和完整 Scope 回收。此检查点未授予 Manager 补丁权限。
- **T2.4 / T2.12 Sysgraph**：`b1eb293` 验证 8 次快照、继承 Slot、同一 fs 提供者的截获链 `[] → [2] → []`。ash 按版本解析内置 AXI import。首次大快照额外触及 3 个物理页，保留首次 Manager 回收检查，另在快照预热后重复三轮，Scope 所有计费字段一致。`memory_limit` 是内核字节额度，`dma` 标记引导映射，不是通用 DMA 授权。
- **T2.4 / T2.13 编译与启动**：`68ff049`、`30105a0` 编译进程 TOML，EL0 校验 bootfs 中的 demo-instance Manifest 后启动四代。`4dc2e5c` 至 `7289842` 把三个 profile 及 YAML bundle 编译为 AXI Add 层，guest 按内置清单逐字段复核，再按依赖顺序启动。release QEMU 单核、四核 boot 均 UTEST PASS；base 目前仅一次性 RNG 探测，长期服务为 0。minimal 实测 7 个服务、ext4 可读、无 net / dev.net.0；server 9 个服务，四次冷启动重放 0、3、4、5 条。此检查点 workspace 794 项通过，格式、严格 Clippy、架构（63 个核心源文件）及本地 AXI 基线检查通过。
- **T2.4 / T2.13 临时层**：`345c569`、`bf52c07`、`e90ed12`、`3132025` 支持 `--patch examples/patches/audit.yml`。构建端和 guest 复核内置 netd 替换、fs 计数器插入 / 摘除；临时层覆盖运行时层，不分配 journal ID。带 3 条记录启动只换绑一次，关机后整卷字节不变，去掉临时层恢复原状态。
- **T2.7 设备清单**：`85907e4`、`61de14f`、`d935be2` 从 DTB 校验 32 个 MMIO 窗口及 SPI，以单条 136 字节消息交付驱动映射与元数据。`d5ad1c7`、`b4d956d`、`49fdac2`、`c176805` 对真实 DeviceID 做一次预探测；QEMU minimal / server 分别列出 4 / 5 个设备。逐条比对 Manager list、describe、探测日志和 Sysgraph 实例 ID。SPI 是元数据，不授予 IRQ 权限。
- **T2.11 / T2.12 结构化日志**：`91c139f`、`7b634d8`、`ed4f3f4` 至 `78754cf` 接入 AXI Sink、16 条本地历史、控制台及共享卷。minimal / server 分别启动 9 / 11 个服务；五次 server 启动读到 0、3、3、4、6 条记录。非法 target 未入卷；冷启动后 `seq=5` 日志 AXI 内容逐字节相同，未重新输出。仍是同步写入固定卷，非分段文件或内核日志汇聚。
- **回归**：`78754cf` 工作区 809 项通过，格式、严格 Clippy、架构边界（63 个核心源文件）与本地 AXI 基线通过；内核 debug、release、SMP4 各 72/72，故障注入仅 `framework::injected_failure` 失败，后继测试通过，退出码 1。boot 单核和四核均曾在 `0x6ffefed8` 越过栈下界；`47420c8` 将嵌套 IPC 自测缓冲区移到堆，同一 init 镜像在两种配置均 `stage=9 status=0 exit=0`、UTEST PASS。
- **T2.4 / T2.12**：`418be32`、`aa43ce0`、`01390ab`、`b946de3`、`aff36fc` 统一 AP1 文件与一次性审批的 Manager Slot 调用。仅允许根 Realm 的可信 net 替换和 fs 截获操作。七次 server 冷启动记录数为 0、3（临时层）、3、4、6、7、8；未授权、错误层、错误实例或 Realm 不修改 journal；自动 ID 3 在 `seq=6` 提交，`seq=7` 撤销，重启恢复基线。`a99bd34`、`610fcfe` 验证 `realm ls /team/job` 的管理根隔离与递归删除后失效。
- **T2.7 / T2.9**：`a5d0b59`、`624ad90` 在构建期编译四个可信驱动的 TOML 匹配表，guest 仅领取匹配的 MMIO transport。`b464427`、`00e8fa4` 为只读 ext4 根引入每设备 LRU（含 scratch 最多 24 KiB），journal 仍直接读写。devmgr 11 项、vfsd 38 项宿主测试及 Linux 真实 1 / 2 / 4 KiB 块镜像测试通过。`f9a5588` 将单核、四核 boot 串口判定加入 CI；本地两种配置均正常退出，未触发远端 Actions。
- **T2.2 / T2.5**：`cb952ca`、`6b4c22f` 生成独立 AXI 载荷与依赖，八种系统事件均与动态 codec 逐字节一致。`0e9978d` 限制这些名称只能由持有对应 Broker 的宿主通过活跃会话发布，普通客户端即使提供合法载荷也不能伪造或持久化。
- **T2.8 / T2.10**：`6007733` 从实际 DMA 队列取得根盘序列号，ash 的 `call dev.blk.0 get_id {}` 返回 `"AXON-ROOT-01"`。`a2299a0`、`b7407cb` 使用协商后的 STATUS 及配置代数读取 MAC 和链路；断链时阻止帧 I/O，保留租约到期处理。virtio / netd 共 29 项宿主测试、minimal 和七次 server 原生启动通过。
- **T2.5 / T2.12**：`61bb099`、`86a96c0` 通过同进程私有 Subscriber Slot 接收八种系统通知，ash `events [domain/name]` 显示最近 32 条回调。冷启动只公告最终绑定与激活状态，换绑保持声明 ID；运行时补丁完成提交并回复后才通知，拒绝、撤销和重放不产生 `patch/applied`。退出时按逆依赖序移除。尚未覆盖任意插件异常和中间生命周期状态。
- **T2.5 / T2.10**：`321fc66` 仅在测试进程的 stdio 复用器启用 QEMU HMP。`set_link lan off/on` 后 `dev.net.0` 与 `net` 的 `link_up` 均依次返回 false、true，收到且仅收到初始 up、down、up，恢复后新连接完整回显 5888 字节。
- **T2.8 / T2.13**：`0395fbf` 将可信驱动握手升级为 method 3、144 字节、七个独立预留页，拒绝旧帧和地址别名；并非通用 DMA 授权。`e601f80`、`ea992c0`、`e9d7065`、`0c6fa99` 保留给 netd 提供种子的真实 RNG 队列，发布 `dev.rng.0`。boot 自测仍只探测一次。宿主验证短完成累积、异常长度、超时后禁止复用与 DMA 缓冲擦除。minimal（10 项）与 server（12 项）核对设备和 Sysgraph 声明 ID、跨环回绕读取、0/510 字节边界、511 和 `u32::MAX` 拒绝以及完整 Scope 不变。两种 profile 共 24 次调用，测试日志不输出样本。一次 minimal 和七次 server 均 `stage=11 status=0 exit=0`，移除通知数与 Slot 数一致，临时层未改变 journal 字节。
- **回归**：`0c6fa99` 工作区 835 项通过；格式、工作区与 AArch64 内核及用户态严格 Clippy、架构检查（63 个核心文件）、AXI 对 main 基线均通过。内核 debug、release、SMP4 各 72/72；故障注入 73 通过，仅 `framework::injected_failure` 失败，`after_failure` 通过且退出码 1。boot 单核和四核均有 9 次跨进程 Bus 回调、16 次双 VMO handoff、`stage=9 status=0 exit=0` 与 UTEST PASS。
- **T2.5**：`a921b50` 逆序退出时逐个核对 removal / Disposed 的声明 ID、名称与代数，不再依赖 32 条事件窗口能同时容纳全部退出通知。
- **T2.6**：`76f8f55`、`92b4573` 在一次 buddy 分配中拆分独占帧，归还未用尾部；`364568e`、`d3d393a` 实现受具体 DMA Resource 授权的连续 RAM VMO（按页计费、不可执行、不可 CoW）。`7ac87a3`、`131883e`、`a8a3f56`、`5ec5bd3` 接入 syscall 57–59：`vmo_create_contiguous(resource,size,align)`、`vmo_pin(resource,vmo,offset,len,output,capacity)`、`vmo_unpin(pin)`。pin 限同一签发者及调用 Scope，按页保留强引用；capacity 和返回 count 以小端 u64 地址为单位，失败时须丢弃全部输出。回归覆盖部分写入、分配/发布失败、撤销后释放及重复关闭。`7ea7353` 原生 EL0 在两个缺页间重试，确认完成前无 pin 句柄，返回的三个地址与 64 KiB 对齐的实际页映射一致，结束后 Scope、buddy、slab 和页表计数恢复。
- **T2.6 / T2.8**：`cb53bb3` 将七个实际 virtio 队列迁至内核授权、32 KiB 对齐的连续 DMA VMO。init 只获得固定映射和七个地址；内核将这一次引导分配保留至关机，避免异常退出时硬件仍访问已回收的帧。并非独立驱动持有 Resource 或已支持动态回收。
- **回归**：`cb53bb3` 工作区 856 项、格式、工作区与双端 AArch64 严格 Clippy、架构检查（66 个核心文件）、AXI 对 main 基线均通过。内核 debug、release、SMP4 各 73/73；故障注入 74 通过、仅预期 1 项失败，后继用例通过且退出码 1。boot 单核和四核 UTEST PASS；一次 minimal、七次 server 均验证连续页，移除 10 / 12 项，`stage=11 status=0 exit=0`，entropy、启动覆盖、链路和 TCP 恢复通过。
- **T2.6**：`02dbaeb`、`0417efb`、`8904650`、`29f2d41` 实现永久失败页、事务式 Pager 工厂和 syscall 60–62。`8734982` 原生 EL0 验证同一 Port 的双 VMO 路由：目标缺页返回 `SHOULD_WAIT`，供页输入缺页则挂起，另一线程供页后自动重试；失败、重复回复、Port 关闭及回收均有断言。`97cc2fc`、`6def97d` 以弱登记保留 Scope 撤销能力，最后一个用户源句柄关闭后，映射和子快照仍可读已供页，未解决的请求被唤醒；宿主 128 轮创建、供页、关闭无 Scope 漂移。`d6c205a` 的 `obj_koid`（63）要求 INSPECT，供用户态核对工厂和源 VMO 的真实身份。
- **T2.9 / T2.12**：`cc589c7`、`0d2bd2b` 将只读根的 motd、ash `cat` 和 AP1 读取接入 EL0 pager。路径解析后按该挂载的 inode 和文件偏移缓存两个 16 KiB 窗口；私有 Port 单请求、同步 ext4 读块、末页补零，错误走 `vmo_fail`。`ead3c9e`、`da55148` 以 `cat -o` 验证跨页及跨窗口读取、EOF、8192 字节截断、路径别名和连续淘汰。`8536ca5`、`c346d86`、`39077c0` 为整页未命中增加一次同窗口预读，`vmo_prefetch`（64）只填充未被请求的空页，不替换数据、待处理请求或失败状态。
- **回归**：`39077c0` 工作区 866 项、格式、工作区和双端 AArch64 严格 Clippy、架构检查（67 个核心文件）、AXI 对 main 基线通过。QEMU 内核 debug、release、SMP4 各 74/74；故障注入 75 通过、仅 1 项预期失败，后继用例通过且退出码 1。单核和四核 boot 均 UTEST PASS；一次 minimal、七次 server 均通过 PageRequest 校验和正常退出。minimal 与首次 server 各执行九轮窗口淘汰，预热后完整 Scope 一致，均为 `supplied=32 prefetched=1 hits=5`，补丁重放、启动覆盖、Entropy、链路和 TCP 恢复通过。
- **T2.6 映射权限**：`771870d`、`23c7751`、`df60c9e` 将单次受检授权保存在映射组中，关闭句柄、分片和跨组 protect 不会扩大权限；CoW 克隆保留原 grant。`502b622` 从 EL0 验证同一 VMO 的不同授权。`23e33d6`、`253bbb5` 以 syscall 65 导出有界只读基线视图，不能供页，关闭视图不关闭源。`658f8e0` 复用 BootFS 中不可写 ELF 完整页，保留原有配额。
- **T2.1 / T2.3 授权和截获**：`5af30f1`、`427e707`、`deeeadc` 用 syscall 66 派生同一撤销树下的权限子集，保留 badge 和到期时间。EL0 客户端的服务 Slot 只含 WRITE、INSPECT、TRANSFER，报告 Endpoint 只含 WRITE、TRANSFER。`36ef12a` 在 NEXT 返回后延迟上游回复，按原顺序转移回复附件。
- **T2.9 只读文件发现**：`df9f790`、`9e0c3fa` 的独立 EL0 读者最初直接领取 Node；`3f0020d`、`6256136` 改为只传入 Realm 的 fs Slot 和带偏移的路径，由客户端调用 Filesystem.mount → Directory.lookup → Node.getattr / mmap。mount 仅导出已有只读根，不重配设备。每个 mmap 命令临时服务一个根目录和一个普通文件，文件大小 1–65536 字节。`f760acb` 验证带 Slot 的回复经过计数器、摘除及连续三次重启。
- **T2.9 读取与枚举**：`cf20d32`、`328d996` 让 Node.read 复用映射源。客户端先关视图句柄，再通过 CPU 触页，取消映射后用短读重算校验值；非零偏移额外读取冷页两次，只增加一次供页。`36c25ab`、`f0f13e6`、`a13c229` 按目录记录边界续读，逐项对照批读至 EOF，拒绝记录内部的 cookie。`b4e498d` 在 WSL 直接用 rustc 编译无外部依赖的 vfsd 与 ext4_image，真实 1 / 2 / 4 KiB 块镜像逐一恢复 322 项 HTree 目录，结果一致。
- **回归**：`a13c229` 工作区 873 项、格式、工作区和双端 AArch64 严格 Clippy、架构边界 67 文件及 AXI 对 main 基线通过。QEMU 内核 debug、release、SMP4 各 75/75；故障注入 76 通过、仅预期 1 项失败，退出码 1，后继用例通过。单核与四核 boot 均 UTEST PASS，复用 209 页。一次 minimal、七次 server 均正常退出；两种服务 profile 的整文件、4096 和 16384 偏移分别触发 5、4、1 次 CPU 缺页，校验值与宿主一致，重复映射无 Scope 漂移，普通 pager 仍为 32/1/5。补丁重放、启动覆盖、KVD、Entropy、链路和 TCP 恢复通过。
- **T2.9 目录项缓存**：`74e029c`、`663a07b`、`8ae4513` 在每个启用缓存的只读 ext4 挂载内按父 inode 和原始文件名保留 8 个正负结果，共用 LRU。仅正常扫描到 EOF 才记录缺失，瞬时设备错误可重试。vfsd 37+5 项和 WSL 三种真实镜像通过；minimal、server 均从 ash 和 EL0 观察到 `dentries` 的命中/负命中/淘汰依次为 47/0/0、48/0/0、48/0/8、48/1/8、48/1/9，Scope 不变。
- **T2.6 / T2.1 / T2.2 Channel**：`9249b61` 限制共享映射不可执行。QEMU release KTEST 75/75，关闭两端后 RO → RX 仍被拒绝，恢复 RW、取消映射后 VMAR 统计复原。`eee1d25` 让 MappedChannel 持有映射并提供有界原子环，消费请求前可检查完成队列容量。`bee77ff` 为 Channel 资源生成两个方向的 AXI 消息类型，资源本身仍为附件索引。
- **T2.9 只读 Stream**：`b69b80c`、`ef4c592`、`b45085a` 在临时单文件会话中开放一个 `Node.open_stream(Read)`，与 mmap 和 Node.read 共用 pager。每向 4 项，每项 32 字节消息区和 448 字节数据区，偏移限于本项数据区。每代独立子 Scope 持有一页；命令共 256 页，客户端委派 255 页。minimal 和 server 实测受限 Channel、双向满队列、FIFO、越界、EOF、关闭重开，累计字节和映射校验值一致，无额外供页。
- **T2.3 双向附件**：`9b7c205`、`5bae658` 让独立计数器按原顺序将请求附件转交 NEXT。单核、四核 boot 均核对 43 次 Instance 调用，含 16 轮双 VMO 导入导出；三个 EL0 进程间验证乱序索引、旧句柄失效、原对象别名和受限 Slot 不可复制或改绑。CI 要求两个串口标记。这是生命周期协议测试，不代表任意插件热升级已完成。
- **T2.2 动态附件**：`33c368b`、`f814b46` 实现动态编解码的附件一一核对和 `MethodCodec::invoke`。`6556918` 保留 16 轮类型化 handoff，再增加 1 轮 JSON 双 VMO 往返，因此 boot 计数改为 45；重复索引在 IPC 前被拒绝，两项均关闭。
- **T2.12 ash 文件调用**：`df6964d`、`ee96de9`、`81c586e`、`408c6fb`。无附件路径拒绝 JSON 伪造索引；`call fs mount {"device":null,"read_only":true} | lookup {"name":"pages.txt"} | read {"offset":4094,"len":4}` 经独立 EL0 客户端返回 `{"Ok":[65,65,66,66]}`。每步检查实际 Slot 的完整协议号，只将上一步唯一的 Slot 用作下一步目标；末步若返回附件，输出 `result` 和 `closed`，不保留跨命令句柄。仅限 fs 文件会话，不能给任意服务传附件。管理审批不变。
- **回归 `408c6fb`**：工作区 883 项、格式、工作区及 AArch64 两端严格 Clippy、架构 67 文件、AXI 对 main 检查通过。QEMU 内核 debug、release、SMP4 各 75/75；注入仅预期 1 项失败，76 通过，退出码 1，后继用例通过。单核与四核 boot 均 45 次拦截、UTEST PASS。minimal 和七次 server 均正常退出，两个服务 profile 均 FILE CALL PASS；跨页、EOF、写拒绝、JSON 大小上限、命令前后 Scope 一致。经截获的 mount → lookup → read 仅增加一次根 fs 调用。
- **T2.9 可写 `/tmp`**：`89a0183`、`19a24f7`、`df025b2`、`eb93b60`。init 持有 16 个文件、合计 16 KiB 数据的扁平 tmpfs。ash 的 `mount`、`cd`、`ls`、`cat` 使用实际挂载视图；pager、启动校验和文件审批仅接受解析到只读根盘的文件。宿主覆盖同号 inode、符号链接和只读别名。`call fs mount {"device":"tmpfs","read_only":false} | create {"name":"note","kind":"File","mode":384} | write {"offset":0,"data":[65,120,111,110]}` 后另一次命令 `cat /tmp/note` 得到 `Axon`。Directory 视图与 Node ID 在单次会话内固定；`1d2b663` 预检完整管道的协议、权限注解、参数和附件，实际 RPC 失败不回滚此前已成功的调用。
- **T2.9 启动切根 / T2.5 通知**：`f111263`、`380501d`、`ef11b74`。init 在接收驱动资源前从 BootFS 填充私有 tmpfs `/profile` 并经路径解析读取。minimal、server 在磁盘挂载成功后切到只读 ext4，另建空的公共 `/tmp`，恢复后从实际挂载表发布两条 `fs/mounted`。boot 自测未变成长驻插件组合。
- **T2.9 截断与元数据**：`df3f1f1`、`cf3d029`、`bb94ae4`。tmpfs 的 `Node.setattr` 在旧权限允许时修改长度、权限位和显式时间戳；失败不改变元数据，截断释放配额，重新扩展填零。时间戳尚不自动更新。minimal、server 均逐字节核对 16,368 字节的稀疏文件，另 16 字节为有效 AP1 副本，拒绝从 `/tmp` 审批。验证跨文件归还和复用配额、只读拒绝、目录游标及重启清空。首次大扩容只允许有界的堆页与对应记账增长，其后逐条核对完整 Scope，ext4 pager 计数不变。
- **回归 `bb94ae4`**：工作区 887 项通过、0 忽略；格式、严格 Clippy、架构 67 文件、AXI 对 main 检查通过。QEMU 内核 debug、release、SMP4 各 75/75，故障注入 76 通过、仅预期一项失败、退出码 1 且后继用例通过。单核、四核 boot 均通过早期 tmpfs、45 次拦截及 UTEST；minimal 和七次 server 正常退出，两个服务 profile 均 TMPFS PASS。
- **T2.9 / T2.12 双向 Stream**：`fdfcf46`、`ab02ab2`、`7f0ca9b`。单会话单文件支持一个活动 Channel；tmpfs 绑定 Read、Write 或 ReadWrite，每项再检查文件模式，ext4 仍只读。ash 先预检整条命令，再经返回的 Channel 一次提交最多四项，每项至多 448 字节，另受 JSON 报告预算限制。minimal 和 server 均验证跨页写后读、方向拒绝和扩容失败后读回原尾字节 42；填满 ash 的 16 条历史记录后逐条比较完整 Scope。八次服务启动正常退出。
- **T2.6 / T2.9 共享写映射**：`d7b28d1`、`d532469`、`50656d3`。系统调用 67–70 单独创建共享源、导出有界写视图、开始及确认回写。宿主覆盖跨地址空间切片、页表失效并发等待、Port 满、失败重试和旧完成不清新写。原 CoW 源不能升级为共享源。
- **T2.9 / T2.12 tmpfs 实测**：`31bc8fa`、`1eb2471`、`84d53d1`。`call fs mount {"device":"tmpfs","read_only":false} | lookup {"name":"note"} | mmap {"offset":0,"length":16368,"writable":true} | write {"offset":4094,"data":[77,65,80,33]} | read {"offset":4093,"len":6}` 跨页写入 `MAP!`，单独只读视图、Node 和后续命令均能读回；另验非零窗口、EOF、只读拒绝和截断重扩展。回写由会话定时轮询、sync 和命令结束驱动，并非独立线程；首次导出后会话内固定文件大小及模式，不能跨命令保留映射。
- **回归 `84d53d1`**：工作区 891 通过、0 忽略；严格 Clippy、格式、架构 68 文件和 AXI 对 main 检查通过。QEMU 内核 debug、release、SMP4 各 75/75，注入 76/1 仅预期失败，退出码 1 且后继通过；boot 单核和四核 UTEST 通过。minimal 和七次 server 均正常退出，两个服务 profile 均 SHARED MAP PASS，供页缓冲区首触后重复相同请求并逐条验证完整 Scope。
- **T2.10 DNS**：`8060767`、`f4aa71c`、`9fb8f74`、`0378966`、`1edeb4c`。Server 的 `net.resolver` 通过 DHCP option 6 获取服务器，使用独立 UDP socket 查询 IN A，按 CNAME 链和地址集最短 TTL 缓存。隔离 QEMU 以太网对端核对查询次数：大小写及末尾点命中，过期后地址从 192.0.2.1 变为 .2，零 TTL 每次查询，NXDOMAIN 返回 NotFound，无响应重试一次。DNS TCP 回退仍未覆盖。
- **T2.10 DNS AAAA**：`9060144` 在不改变 AXI Resolver 方法的前提下增加有界 IN AAAA 查询；DNS wire、CNAME 链、重复地址抑制、最短 TTL 和缓存均按 A/AAAA 类型隔离，Resolver 顺序查询 A 与 AAAA 并合并成功结果，单一类型失败不丢弃另一类型。该项不增加 IPv6 应用套接字、全局 IPv6 路由、DNS TCP 回退、内核 syscall 或 IRQ plumbing。新增 host 解析、AAAA alias/cache 独立性测试；workspace tests、workspace strict Clippy、AArch64 userspace check、格式和 diff 检查通过。QEMU 隔离 DNS peer 返回 `v6.test`，实际核对 AAAA 请求一次、IPv6 记录和最终 Scope；`IPv6 PASS`、`DNS PASS`、`SERVER PASS` 均通过。
- **T2.10 DNS TCP 回退**：`62b5d26` 实现合法 `TC=1` UDP 响应触发 TCP/53 fallback、两字节大端长度帧、512 字节消息上限、最终 wire 语义校验、超时及 DHCP/link invalidation 清理；host `axon-netd` fallback 测试和 `xtask` 单元测试通过。QEMU 实际完成 `tcp.test` 的 UDP 截断、TCP SYN、length-prefixed request/response 和期望地址返回；`IPv6 PASS`、`TCP STREAM PASS`、`DNS PASS`（含 UDP/TCP fallback）和 `SERVER PASS` 均通过。workspace tests、strict Clippy、AArch64 userspace check、格式检查和 diff 检查均通过。
- **T2.3 manifest-driven 进程拦截器**：`1770de2` 为 `demo-counter` 增加独立 `plugin.toml`，编译并打包 `demo-counter.manifest`；guest 在启动时校验插件名、二进制名、无隐式 provide/inject、`OnFailure` 策略以及唯一精确的 `fs -> axon.fs.Filesystem@1` 拦截声明，之后才允许创建进程拦截器。manifest 编译、workspace tests、strict Clippy、AArch64 userspace check、格式和 diff 检查通过；QEMU 实际验证拦截、NEXT 转发、detach、三次重启、熔断和八次 server boot 均通过。该切片仍限定为现有 demo-counter/fs/fixed-position，不宣称通用插件发现、provide 或 injection 已完成。
- **T2.10 UDP**：`3340382`、`24a4a17`、`2d96eb2`。root ash 在 `net.socket` 保留一个应用绑定。QEMU 对端仅收到一次四字节报文；五字节超限被拒。二进制回复跨 DNS 查询保留，短接收不消费报文，半关闭后可读，完全关闭后可重绑。此处不含通用 TCP Stream。
- **回归 `2d96eb2`**：工作区 897 通过、0 忽略，格式、严格 Clippy、架构 68 文件和本地 AXI 对 main 通过。minimal 10 个服务、server 14 个服务；minimal 一次和 server 八次均正常退出，包括独立网段的 DNS PASS 和 UDP PASS。
- **T2.10 TCP**：`6001701`、`b2a0603`、`d235a91`、`4ef2146`。独立于固定 echo 的应用 TCP 支持 connect、listen、accept、短写、背压、半关闭和 FIN。最多四个活动或关闭中的流，backlog 1–2，单向缓冲最多 8192 字节。root ash 当前持有一个 TCP Channel，每方向 4 × 480 字节，单次数据最多 448 字节，客户端仅有 MAP、WAIT、SIGNAL、TRANSFER。
- **T2.10 策略与 IPC**：`9908a3b`、`2b62482`、`1e4fbf4`、`a25e0de`、`7cb1226`。公开 Bus 不能控制 `net/pre-connect`，可信会话按 Realm 顺序改写地址，回调断开后拒绝连接。首次 QEMU 返回 Channel 时同表 IPC 报 `Status(-1)`；修复为单写锁下整批移动至新代数，不要求 DUP。隔离对端验证 TCP 出站交换三次、入站一次，19003/19004/19005 分别收到 3/1/1 个 SYN，临时 deny 或 redirect 的原端口 19009 收到零个，重复开关 Channel 后 Scope 一致。
- **T2.10 IPv6**：`7fbf66d`、`0375d1c`、`800f4e9`。Interface 通过生成的 AXI 服务返回双栈地址及直连路由。宿主验证 IPv4 租约过期仍保留链路本地地址；QEMU 对端校验邻居通告、ICMPv6 校验和及二进制回显。未覆盖全局 IPv6、IPv6 应用套接字或 AAAA。
- **T2.10 替换**：`b3bcff7`、`7b24899`、`31d5ab5`。单线程暂停接收请求期间一起替换 `net`、`net.socket`、`net.resolver`，包括补丁、回滚和启动重放。宿主注入 apply、末项 rebind 和持久化失败，旧路由及代数保持。QEMU 用 sysgraph 验证仅三个端点 Scope 更换，声明不变，已持有的受限 Slot 可立即新建 TCP 连接和查询未缓存域名。沿用同一 NIC 和协议栈，不是跨进程存量 TCP 状态迁移。
- **回归 `31d5ab5`**：工作区 908 通过、0 忽略；格式、严格 Clippy、架构 68 文件、AXI 对 main 本地检查通过。QEMU minimal 一次、server 八次正常退出。内核 debug、release、SMP4 各 75/75；故障注入仅 `framework::injected_failure` 失败，后继通过，76/1、退出码 1。boot 单核及四核均 UTEST PASS，跨进程双 VMO 交付正常。
- **T2.11 / T2.12 订阅**：`dc843e9`、`44cb4a3`、`8635420`、`93e823e`、`ff4f86f`。`call journal tail` 通过受限 Slot 返回真实 Channel；root ash 同时保留一条订阅，每方向 2 × 576 B，接收一次 `journal range`。`next` 只读同 Realm 已提交记录；快照固定打开时边界，跟随空闲返回 pending，关闭先排空再 EOF。TCP 和 Journal 共用 AXI 帧校验。QEMU 比对实时记录、打开后回滚的冻结快照、两项队列读七条与 query 完全一致，重复关闭后 Scope 稳定。
- **T2.11 写入**：`b27a5a2`、`10566b7`、`6247e26`。外层 Bus 延迟回复，Broker 通过私有 JournalClient 调用绑定 root 的 EventWriter，双 flush 成功才允许分发，不重试丢失的确认。公开 Slot 拒绝相同的合法 DurableEvent；私有写端不能指定序号、时间、Scope，不能跨 Realm 或写入补丁、日志和保留事件。仍为同进程端点和 256 扇区独立启动卷，不是 vfsd 分段文件。
- **回归 `2fc4cb8`**：工作区 912 通过、0 忽略；格式、工作区和 AArch64 用户态严格 Clippy、架构 68 文件、AXI 对 main 本地检查通过。QEMU minimal 写入 255 条后两次发布均返回 Disconnected，follow 仍 pending；关机后宿主只读重开测试盘，逐序号校验全部事件。八次 server 启动保留原有网络、文件、启动临时层逐字节不变及混合 journal 重放验收。九次 init 均正常退出。
- **T2.11 启动回填**：`f52fdbc`、`ee8ceff`、`4a7924f`、`118c4c6`。启动环持有动态 AXI 载荷和原始时间，统计淘汰；挂载并验证、重放后一次双 flush 回填早期 tmpfs 读取与 Realm 规划两条日志。临时覆盖仅在内存保留启动日志。QEMU 将序号、载荷、Scope 和时间与挂载前输出比对，临时覆盖前后 7 条历史整卷不变。
- **T2.11 定时写回**：`62c0407`、`2d89e47`、`f2adc54`。普通日志最多缓冲 8 扇区，最早一条起 100 ms 后在协作循环轮询写回，满页、卷末及正常关机强制提交；补丁或 durable 发布先后有序共用双 flush。宿主注入各步失败，歧义提交禁止重试。QEMU 跟随者在无额外写入或查询时收到日志；Minimal 2 条早期日志加 253 条事件写满，重启仍可读、拒绝写、整卷未改。Server 最后一次快照通过两项队列逐条比对 21 条混合记录，共三轮。工作区 919 通过、0 忽略；格式、工作区及 AArch64 内核和用户态严格 Clippy、架构、AXI 对 main 通过。Minimal 两次、Server 八次正常退出；Boot 单核和四核均 UTEST PASS。仍使用独立启动卷，非后台独立写回服务。
- **T2.11 分段卷**：`7ab6522`、`62014d8`、`fa2f223`。新 profile 在独立盘创建两个预分配 64 MiB FAT16 文件，vfsd 校验固定几何、双 FAT、目录和文件边界。AXJNL002 两段头均带 CRC，首段维护全局提交位置；跨文件批次仍仅一次双 flush。旧 AXJNL001 原格式打开，不迁移、不覆盖损坏盘。实际 Server 首次写入后的镜像副本经 `fsck.fat -n -v` 独立只读检查，2 files、32768/32768 clusters，退出 0。不是通用 ESP FAT 或动态段回收。
- **T2.8 / T2.11 大卷恢复**：`0210862`、`a4a3e71`、`7f447a7`、`1e6f2db`、`59b132a`、`6b4668b`、`a15a9df`。逐扇区双扫描在半卷触发 20 秒启动看门狗；改用单遍 CRC、顺序、填充和业务校验，完整通过后才发布补丁层。单页队列仍在满卷超时；启动消息 method 4 为受信任驱动分配 10 个连续 DMA 页，Journal 独占 4 页，其余队列各一页，不向插件授予 DMA 管理权。堆上最多 31 扇区，段尾拆分；未更改看门狗、栈、堆和 Scope 限额。
- **回归 `b30a694`、`19322c1`**：`cargo xtask test-rollover --release` 以正式 AXI 日志填至 131070 条；QEMU Minimal 启动回填跨 seq 131070→131071，随后 Bus 写入二进制事件。关机后宿主核对物理扇区和载荷，冷启动原查询不变，Channel 逐条比对 5 条。另一个满卷 262142 条，末条可读，拒绝 durable 追加，关机后整卷相同。一次本地 TCG 实测从 EL0 init 到 replayed 约 4.7、4.3、8.0 秒。工作区 926 通过、0 忽略；格式、工作区和 AArch64 内核/用户态严格 Clippy、架构 68 文件、AXI 对 main 本地通过。完整 test-server：Minimal 5 次、Server 8 次正常退出；Boot 单核/四核 UTEST 通过；KTEST debug/release/四核各 75/0，注入 76/1 仅预期失败且后继测试通过。
- **T2.11 内核日志**：`180bd54`、`97ac965`、`88d53f8`、`10c4f70`、`9121b6e`、`7ab6df9`、`dde3e8a`。仅显式 `kernel.logd` 诊断进入 32 项非消费环，216 字节快照按 UTF-8 边界截断。syscall 71 解锁后复制；method 5 单独交付只读句柄，原控制台仍仅 WRITE。受信任 init 内的 logd 保留原时间、seq、缺口和截断标记；挂载前最多拉取 6 项，每 10 ms 最多 4 项，关机最多 32 项。普通 Sink 不可声明 kernel 来源。
- **QEMU `df98210`**：本机原 WSL 包装器在单进程 180 秒时中断首次回归；独立 360 秒启动器重跑通过，未改内核 20 秒看门狗和命令时限。Minimal 5 次、Server 8 次正常退出。启动 2 条内核和 2 条服务日志逐项对照；旧卷再写入 251 条事件满盘。4 次真实 Breakpoint 运行时与冷恢复一致，临时覆盖触发异常后 15 条历史整卷不变。拒绝冒充 kernel；最终 40 条，三轮 Channel 比对 seq 1–39，follow 40 等待，Scope 稳定。
- **T2.11 读取与故障**：`413a07c` 跨文件批次 5 个写入/同步故障及 3 个部分写入；`df0c684` 恢复、query、tail 拒绝保留名及零 Scope 的 durable 事件。`dfbddae`、`22b5703` 首项单读，后续最多 31 扇区，受快照和文件边界限制。独立 rollover 三次通过，冷启动 131077 条从 seq 0 按类型检索，唯一结果 seq 131072 与重启前一致（本机 TCG 6.19 秒），跨段 Channel 核对 9 条，满卷 262142 条拒写且磁盘不变。工作区 933 通过、0 忽略；格式、严格 Clippy（工作区及双目标）、架构 68 文件、AXI 对 main 通过。Boot 单核/四核验证句柄权限、失败复制重读并 UTEST PASS；KTEST debug/release/四核各 75/0，注入 76/1 仅预期失败，后继测试通过。
- **T2.11 私有补丁提交**：`f236db3`、`2e8ebdc`、`7ba30f5`、`a674da2`、`db9d122`。Manager 暂存外层回复，在原替换事务内经独立 Journal Slot 提交一次已批准的 AP1 变更。服务端校验完整请求、填充可信元数据，双 flush 成功后留下本地提交序号；丢失回复不重复追加，磁盘歧义仍拒绝使用。宿主覆盖回复丢弃、两次 flush 失败、缓冲日志顺序和篡改回滚。此提交判定依赖同进程，不是跨进程恢复协议。
- **回归**：QEMU 首次循环发现每对补丁泄漏 4 个 effect 和 6 个对象；改用事务子 Scope，4 轮应用/回滚均为 62 个 effect、45 个对象，8 条 AP1 逐项匹配。满卷 3 次拒绝均撤销截获者，文件调用正常，follow 无新项，Scope 稳定，整盘不变。完整 test-server 13 次正常退出，无回复丢失，含网络替换、临时层、冷恢复和动态审批。Boot 单核/四核 UTEST 通过，工作区 936 通过、0 忽略，格式及严格 Clippy 通过。
- **T2.5 截获者状态**：`000938c`、`b530ac2`。通过私有 Subscriber 核对 `demo-counter` 的 11 条 `instance/state`：手动启停第 1 代，第 2–5 代各一次 Active、一次真实 Breakpoint 后 Failed，自动重启 3 次，熔断后手动停用第 5 代得到 Disposed。冷启动和临时覆盖仅公告最终活跃实例，不伪造独立服务绑定。4 轮补丁核对 8 条状态，满卷 3 次拒绝无状态或 `patch/applied`。独立 rollover 3 次及完整 test-server 13 次正常退出，无投递或回复错误，最终 Journal 仍为 40 条；工作区 936 通过、0 忽略。这是 Bus 通知，不是持久化的 InstanceState 记录。
- **T2.4 事务激活**：`fc38dc1`、`8f7bb95`、`14b15f2`、`1beb190`。原先满卷拒绝 3 次后，首次手动启用截获者实际已是第 4 代。现在关闭请求入口后暂存绑定，持久化成功才发布；失败先恢复网络再摘除候选，不改变 generation、继承路由和依赖通知，也不能绕过重试等待或熔断。独立 rollover 3 次启动核对首次启用仍为第 1 代，真实 `fs sync` 计数从 0 到 1，停用后 Scope 恢复，满卷字节不变。
- **T2.4 / T2.5 / T2.12 删除审批**：`d7d5655`、`3ea1459`、`1246725`、`fea106c`。生成的 Manager dispatcher 原先允许未批准的 `dispose_realm`。现在 ash 从提交的 AXI 请求绑定一次性目标 ID，补丁与删除授权互斥，误用也消耗授权。管理根不可删；批准后先撤销后代订阅，进行中的回调完成后释放，兄弟 Realm 不受影响。QEMU 核对拒绝后子树与 Scope 不变、批准后递归删除、再次批准旧 ID 返回 NotFound。完整 `test-server --release` 471.8 秒，13 次正常退出，无回复或投递错误。工作区 940 通过、0 忽略，架构边界及 AXI 对 main 检查通过。
- **T2.9 / T2.13 声明式挂载与 Realm 视图**：`3d166f5`、`cedc94f`、`135472b`、`2a70be4`、`7be7de2`、`0c671b9`、`5fe6f2d`、`21adc29`。AXI `MountConfig` 只允许只读 ext4 根和可选 tmpfs，profile 构建端编码到 fs Manifest.config，guest 重新解码并逐字段验证；真实切根继续使用 PageRequest 校验 `/etc/motd`。根 Realm 安装实际 `Arc<Namespace>`，子 Realm 创建时继承快照，只读重挂使用 copy-on-write，旧后代、父级和兄弟不变，新后代继承收窄视图；`call --realm` 只能选择受信路径解析出的 fs 会话，禁止借此进入管理调用。真实 `test-mounts --release` 3 次启动均正常退出，逐项验证读写、setattr、ReadWrite Stream、可写 mmap 的拒绝，跨 Realm 共享数据、精确路径和递归删除；第一次文件客户端登记成本仍是已证明的一次性 `+1 pending/+256 kernel_bytes`，每轮稳定高水位没有额外 children/accounts/effects/objects/handles，销毁后重复稳定。完整 `test-server --release` 在此改造后 16 次启动全部正常退出，无 reply/delivery 错误；workspace 944 通过、0 失败、0 忽略，严格 Clippy、架构边界及 AXI 对 main 检查通过。
- **T2.3 进程截获生命周期封装**：`7c40623` 抽取 `ProcessInterceptor`，集中持有每代进程的精确 binding ID，拒绝同代重复 attach，detach 成功后才清除 ID，并在释放子进程 Scope 前先摘除目标 Slot；`demo-counter` 改用该封装，保留 `NEXT`、故障监督、重启、熔断、事务补丁和 Scope 语义。`cargo check -p axon-userspace -Zjson-target-spec --target targets/aarch64-unknown-axon.json`、workspace 测试（全部通过）、host strict Clippy、格式检查和真实 `cargo xtask test-server --release` 均通过；QEMU 核对截获链 `[] → [一个 binding] → []`、响应不变、三次重启和第四次熔断后无 stale interceptor、Scope 稳定。userspace strict Clippy 仍受本机 custom target 缺少 `core` 限制，未将其记为代码通过。
- **T2.3 声明式截获能力元数据**：`ae257f6` 为 `#[plugin]` 和 `plugin.toml` 增加 `intercept` 声明，交叉校验 key、协议、optional 语义，并将其编码为 `axon.realm.Manifest@1` 末尾的 `intercepts: vec<Service>` 字段；builtin manifest 显式使用空声明。该提交仅建立 authority ceiling，不自动授予 Slot、执行 `slot_intercept` 或实现通用 process injection。plugin macro / xtask / realmd 测试、AXI dynamic/evolution 测试、workspace 测试、格式检查、`git diff --check`、触及 crate 的 strict Clippy 及 `cargo xtask axi-check --baseline HEAD` 均通过；测试明确验证旧 Manifest body 必须经显式 `Transcoder` 补齐新字段后才能按新 typed schema 解码。
- **仍待交付**：驱动、日志服务与 ash 同进程，设备轮询。通用插件注入、Realm 补丁与内置事件、通用资源型动态调用、独立驱动 DMA 授权与停机回收、长期多文件服务与多路并发 Stream、独立回写线程、其余文件系统和网络数据面、日志动态扩段与回收、profile 组合等尚不完整。

## T2.2 远端 AXI 兼容性验收

2026-12-24 复核 GitHub Actions 的 `AXI compatibility` 工作流。`main` 的设备事件合并 `460046f` 触发的[运行 51526131737](https://github.com/yoogoc/axon/actions/runs/51526131737/job/159241191712)中，事件基线检查、AXI 测试和 Git fixture 测试均成功。针对该次合并的上一版 `56560a7`，本地 `cargo xtask axi-check --baseline 56560a7` 也将 `axi/axon.events.axi` 判为兼容变更。

驱动授权合并 `a4a0ec7` 的[运行 51543088102](https://github.com/yoogoc/axon/actions/runs/51543088102/job/159296518624)同样成功。本地 `cargo test --locked -p axon-axi` 通过 79 项，`cargo test --locked -p xtask axi::` 通过 4 项。这些结果仅覆盖 AXI 工作流，不代表独立的 Kernel 工作流通过。

## 后续阶段

M3–M6 尚未开始。具体范围和验收标准以各阶段 roadmap 为准。
