# Thread 对象与执行端确认

`Thread::create(owner, process, name, prepare)` 在所属进程的同一 Scope 中创建
KernelObject。外部提供可信调度后端，核心保持架构无关；名称最多 64 个 UTF-8 字节，
拒绝 NUL 和其他 Scope。创建先登记进程活动线程，再准备共享状态与唯一 ThreadRunner，
最后登记 Scope 对象所有权。分配、后端准备或最终登记失败都会撤销任务并归还活动
计数，失败的对象不会留在 journal 中。

对象持有未启动后端，后端入口持有 Runner；Runner 只持共享状态与 Process 引用，
不持 Thread 对象或 Scope 生命周期所有者。这个方向避免了对象与自身入口的强引用
环。共享头部、寄存器快照及所有调度资源均由 Scope 计费。只关闭句柄不终止线程，
其生命周期仍由进程 Scope 和显式停止控制。

状态流转如下：

- Created：任务已准备但尚未发布，wake 无法启动；丢弃后端即可取消。
- Ready：start 检查 HAL 整数状态与 Scope，消费后端并发布一次。
- Running：唯一 Runner 取走寄存器，执行端独占；此时不能读写寄存器快照。
- Blocked：Runner 在内核停用用户根后保存整数快照，允许监督者读写。
- Stopping：停止请求保留第一个退出码，唤醒已发布任务，但尚未发出 TERMINATED。
- Terminated：Runner 退出或取消完成，发布信号并归还进程活动登记。

`kick` 锁存一个待消费标志并发出 wake 提示，不终止线程。执行端必须将 park、
检查 stopping/kick 和调度阻塞放在同一原子交接内；当前 BSP 使用 IRQ 屏蔽。
提前到达的 kick 在下一次检查中被消费，多个 kick 可以合并。中断等待后由实际
等待操作向调用者返回 CANCELED，其他普通唤醒仍需重查资源条件。

`read_state` / `write_state` 处理 Blocked 状态下的整数快照，写入经过 HAL 验证；
输入无效时不修改原快照。实现可选 `ThreadFpRuntime` 的后端另提供
`read_fp_state` / `write_fp_state`，同样只接受活跃 Scope 中的 Blocked 线程。
它们是可信内核接口，用户调用由 syscall 层先检查 INSPECT/MANAGE 权限。

FP/SIMD 镜像绑定 HAL 上下文；读取先同步仍在 CPU 中的目标 owner，写入则撤销
该 owner 后替换完整镜像，下次 FP 使用必须重新装载。读取/写入其他线程的镜像
不会影响当前 owner。AArch64 镜像包括全部 32 个 Q 寄存器及 FPCR/FPSR，私有
padding 保持零。控制寄存器保留输入的 32 位值，实际装载按硬件自身的 EL0 可写/
RAZ 语义处理；这不是额外的权限控制寄存器。数据复制期间固定 Thread 状态、
调度代数与 HAL 代数，避免恢复/退休覆盖监督者修改，锁序见[锁规则](locking.md)。
用户镜像的固定布局、保留字节和 HAL 解码校验见[状态字节格式](thread-state.md)。

进程记录尚未完成的 Runner 数，包括准备中的线程。首次启动转入 Running；最后
一个 Runner 退出会关闭进程 Scope。显式进程终止先使地址空间和 handle 表失效，
再请求全部线程停止；只有资源清理和所有 Runner 确认都完成后才发布进程终止信号。
Runner 确认表示不会再执行用户代码。调度 trampoline 随后切出并回收内核栈，栈的
配额收据会继续阻止 Scope 完成，因此进程终止信号不等同于全部内核存储已经释放。
执行循环必须正常返回或先消费 Runner；不能持有它直接调用不返回的 sched::exit，
否则跳过 Rust 析构会遗失完成确认和资源所有权。

宿主测试覆盖创建的每次分配失败、后端失败、其他 Scope/名称拒绝、状态/寄存器
操作、kick、停止确认、禁止分配的退出、两处创建/启动发布窗口与 Scope 关闭竞争，
以及最后线程退出与新线程登记竞争。原生测试通过真实 sched::Task 和 VMAR 进入
EL0，检查 SVC 后阻塞、整数状态修改、kick 恢复、FP/TLS 保留、显式线程/进程终止
及取消未启动任务，最后核对配额、物理页、slab 和页表回收。额外的两个真实 EL0
线程通过异常监督轮流挂起，检查首次 FP 前的编辑、最新硬件快照、owner/非 owner
编辑、已经排入 Ready 队列的修改，以及再次执行后的全部 Q/FPCR/FPSR 值。

早期原生验收的固定 SVC 诊断仍保留。现在 `kernel/src/user` 提供持续执行循环，
通过生成的 syscall 分发处理 clock/handle 操作与 thread_exit，连接 VMAR 缺页、
复合等待和 IRQ 调度。详见[用户执行循环](user-execution.md)与[异常监督](exceptions.md)。
整数/FP 状态读写、kick、启动和创建已接入[用户调用](syscalls.md)。线程创建使用
`Thread::create_with` 将对象登记、预备任务与返回 handle 纳入可回滚的发布事务；
发布失败移除 Scope 所有权并确认线程登记退出。proc_start 已连接初始启动与握手
handle 的交接事务。SMP 的
远程唤醒/停止与活动地址空间协议随 T1.8 实现。

异常挂起仍使用 Blocked，ThreadInfo.exception 给出待处理序号。报告入队前就保存
完整快照；只有对应的已投递异常经 `resume_exception(sequence)` 确认，Runner
才可恢复。kick 不代替异常恢复授权，重复或旧序号返回 BAD_STATE。更换监督 Port
时保持已编辑快照，但刷新报告序号并清除旧回复；停止或完成时清除异常状态。
用户 `thread_resume_exception` 先检查实际 Thread 的 MANAGE，再进入此接口，
不修改快照、不分配存储；成功仅记录恢复确认，执行端仍检查停止和监督者存活。

## 初始进程启动事务

`Thread::start_initial(process, registers, commit)` 是 proc_start 的内核事务入口，
调用者须先授权 Process 与 Thread 的 MANAGE。它核对实际所属进程、完整寄存器、
活跃 Scope、Created 线程和 Created 进程；将运行时/线程/进程状态锁持有至后端
完成发布。可选 `ThreadStartRuntime` 后端先做全部失败检查，再调用不分配的叶
提交函数；成功后不可失败地入队，失败则保留预备运行时、线程和进程 Created，
可用同一线程重试。与原有消耗式 thread_start 后端失败取消语义分别保留。

句柄交接的全部分配应在调用前完成，提交函数只调用已准备转移的 commit。外层
必须保留转移 guard，等方法退出所有锁后再释放源 lease/登记。线程镜像与 Ready
在提交函数成功后写入，进程在后端入队成功后转入 Running；Runner 被线程锁挡住，
不会在进程状态提交之前执行。成功后的空运行时同样在锁外析构。多个初始线程
竞争时仅一个提交，失败者保持 Created；已运行进程拒绝再次初始启动。

宿主覆盖错误进程/寄存器、交接失败重试、后端拒绝且不触碰提交函数、禁用分配后
实际搬移 handle 与 Runner 镜像、并发初始启动唯一成功。原生预备任务测试验证
失败后仍 Created、字节额度耗尽后提交、重复发布拒绝、真实运行/退出，以及 Scope
关闭时后端保持预备直至外层取消。proc_start 的权限分发和真实 EL0 握手验收见
[用户调用](syscalls.md#启动进程并交接握手-handle)。
