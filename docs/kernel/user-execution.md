# VMAR 用户运行与内存所有权

`Vmar::run` 是安全核心进入用户态的单次运行接口。只接受根 VMAR；调用方先屏蔽
IRQ，并且不能持有其他自旋锁。接口检查 Scope 状态，保留地址空间强引用，在其锁内
调用 HAL 的 `PageTableRun`。HAL 返回下一次异常前停用受管根，随后 VMAR 释放锁。
因此缺页处理、SVC 分发、IRQ 确认与调度、Scope 关闭均在根已停用且锁已释放后进行。
IRQ 事件仍由调用者分发，不能直接解除屏蔽并丢弃它。

这条入口没有把通用 `Frame` / `TablePage` 的物理地址声明当成硬件所有权证明：
它们可以由宿主测试实现，也可以返回模拟地址。原生执行仅接受 HAL 封闭的
`UserFrame` 与 `ResidentTablePage`，分别由真实 RAM 数据页与表页实现。
`RetainedTablePage` 保留内层页的存储和访问实现，只附加生命周期收据，先释放 RAM
再释放收据；Scope 记账据此包装真实页。普通安全代码无法为模拟页补上这两个证明。

每次安装前遍历完整页表，检查根和所有中间表都由当前存储持有，描述符规范化，
叶为用户 Normal RAM 的 4 KiB 页且没有 W+X。包括入口 PC 之外的分支；外来子表、
循环、额外描述符位、空页映射都被拒绝，遍历深度固定不超过四层。
每个叶的物理地址还须匹配 VMAR 原始映射组中保留的数据页。该借用覆盖整个运行
片段，用户内存无法别名普通 Rust 引用。未安装的保留区不要求预先提交，实际访问
仍产生缺页，由返回后的 `Vmar::fault` 处理匿名页、CoW 或分页器请求。

在单次 EL0 运行期间只保留一个地址空间锁。HAL 异常路径先记录事件并返回原内核
续体，不调用核心处理器；惰性 FP 首次使用仅访问独立的 HAL 上下文/FP 叶锁。
已有的原始 unsafe 入口仍要求抢占计数为零；允许一个锁的入口仅在经过所有权校验
的 HAL 内部使用。停止守卫保证正常返回和可恢复错误均先停用根。并发取消/关闭
等待地址空间锁，不能在用户指令仍使用该页时回收它。

当前接口适用于 BSP。完整扫描成本与已分配表页数相关，不是 syscall 快路径；
同进程多个线程也不能同时运行这一地址空间。设备/非缓存映射及块页暂不接受。
T1.8 的每 CPU 状态、远程停止确认和 shootdown 完成后，才能替换为并发运行的
活动引用协议。Process 已有[Scope 资源容器与终止](process.md)，Thread 与持续
执行循环见下节。完整 syscall 集与 bootfs 装载仍待接入；每个用户线程绑定独立
HAL 上下文以隔离 FP 状态。

验证包括宿主页表畸形输入、类型封闭的编译失败用例、嵌套映射解析，以及在运行
暂停点并发关闭 Scope 的生命周期检查。原生验收使用实际 VMAR/VMO，按需执行
用户代码、处理 CoW 写保护和栈缺页，调用真实 clock_get 后由 EL0 写回结果；还
检查用户循环的 IRQ 返回、代码 Scope 撤销、闭合根拒绝再次执行及页帧/slab/页表
全部归还。伪造物理叶在安装前被拒绝。

## HAL 用户事件分类

`Trap::event` 提供架构无关的 Syscall、PageFault、Irq、Exception、Fatal 分类，
核心无需读取 syndrome 位。当前 HAL 仅将 lower-EL 的 translation/access-flag/
permission fault（4 KiB、48 位地址空间的 0–3 级）交给 VMAR；无效 FAR、S1PTW、
未知 ISS2、地址宽度、对齐和外部中止均拒绝重试。读写取自数据中止的 WnR，
指令中止一律是 Execute。分类参考 [Linux arm64 ESR 定义](https://kernel.googlesource.com/pub/scm/linux/kernel/git/arm64/linux/+/f7a5d72edc522b9210521d9b3969eac221eb6ecb/arch/arm64/include/asm/esr.h)。
SVC 继续严格核对类别与指令长度；FIQ/SError 保留平台致命诊断策略。宿主测试
遍历 64 个 fault status、两种读写方向和 lower/current EL，并拒绝无效 FAR 等组合。

## 持续执行循环

`kernel/src/user::create` 在进程 Scope 内准备 `sched::Task<State>`，入口仅捕获唯一
ThreadRunner。显式 `Thread::start` 发布后，循环以 `Vmar::run` 执行任意次数的 EL0
片段。每次返回都先停用根、释放地址空间锁，再做 syscall、IRQ 分发/抢占或缺页
处理；核心目录纳入 `check-arch`，无 unsafe 或架构条件。内核片段保持 IRQ 屏蔽，
EL0 的返回策略恢复用户 IRQ；这仍依赖当前 BSP 调度协议。

SVC 通过 HAL 寄存器视图进入生成的分发器。进程临时借用 Scope，使用 Basic 执行
时钟和 handle 操作，返回前结束借用。编号 4 的 `thread_exit()` 只请求结束当前
执行端，成功后不再返回 EL0，退出码为 0。Runner 正常释放以确认退出；同进程仍有
线程时继续运行，最后一个线程退出才关闭进程 Scope。内核入口随后正常返回，由
调度 trampoline 切出并回收上下文/栈。

可重试缺页交给 VMAR。SHOULD_WAIT 时先 park 整数快照，再借用 Scope 分配当前
调度线程的唤醒目标、登记映射/VMO 复合等待；临时借用在阻塞前结束。IRQ 屏蔽覆盖
登记、检查 stopping/kick/notified 与 block，防止丢失提前唤醒。普通唤醒重查条件，
kick 取消登记并恢复快照、重新执行故障指令；缺页不是能返回 CANCELED 的 syscall，
尚未供页时会再次等待。退出等待时先撤销登记再读取监督者修改的快照。

资源失效、权限拒绝或不可重试同步异常进入[异常监督](exceptions.md)：有绑定时
挂起、投递报告并等待明确恢复；无监督者或监督失败时终止进程 Scope。FIQ/SError
保留平台致命诊断。整数/FP 状态和 kick 已接入[用户 syscall](thread-state.md)；
进程创建及携带握手 handle 的初始启动也已接入[用户调用](syscalls.md)。
监督绑定/恢复 syscall 已接入；Port 用户队列接口随 T1.11、ELF 装载器随 T1.14 接入。

端到端 ktest 使用真实 Thread/VMAR 执行固定 EL0 指令，覆盖连续时钟/句柄调用、
64 位调用号拒绝、FP/TLS 保留、匿名读写缺页、分页器等待/供页、kick 后重试、映射
撤销、线程终止、Scope 关闭、未定义指令、写只读页和无限循环的定时器抢占。
另一线程退出时保留仍在缺页等待的同进程线程，之后供页成功完成。退出后指令不能
执行，最终核对线程/进程状态、页帧、slab、页表与 Scope 配额全部回收。
