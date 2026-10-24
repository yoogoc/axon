# 进程容器与 Scope 生命周期

`axon-process` 位于对象层与 VM 层之上，保持 `no_std` 和 `forbid(unsafe_code)`。
Process 是可进入能力表的 `KernelObject`，拥有委派 Scope 中的根 VMAR 和独立
handle 表。代码不依赖架构寄存器或原生调度器，页表后端由调用方提供。

内核构造器 `Process::create(parent, quota, name, salt, memory_factory)` 从父 Scope
委派配额，用新的子 Scope 创建根表、handle 表和 Process 对象。它返回
`CreatedProcess { process, root_vmar, scope }`；三者中的对象与根表均记账到子 Scope，
表页存储工厂也必须使用传入的子 Scope 记账。名称最多 64 个 UTF-8 字节，拒绝 NUL；
盐由调用方提供。构造失败时关闭临时子 Scope，撤销已登记对象，归还委派配额。
创建与父 Scope 关闭竞争时，不会留下活动的新进程。

返回的 `scope` 是生命周期所有者，必须保留或转交监督者的 Scope 对象。只保留
Process/root 的 Arc 不延长 Scope 权限的存活；丢弃 Scope 所有者会关闭整个进程。
Process 仅保留 `ScopeControl` 的弱节点引用，能请求强制销毁或通过 `with_scope` 回调临时借用分配/登记权限，但不会形成
`Scope journal → Process → Scope journal` 的强引用环。失效后的控制引用可以
安全地重复调用。控制引用与对象弱引用仍可能保留分配收据，最终配额清空需要
这些元数据引用也被释放。

`resources()` 返回根 VMAR 与 handle 表的引用，同时检查 Scope 仍允许使用现有资源及进程
尚未终止。这个引用不是运行权限的永久凭证。显式 `terminate(code)` 的第一个
调用者在进程锁内记录退出码、转入 Terminating 并取走资源；它在锁外先销毁根
VMAR，再关闭 handle 表和强制关闭 Scope。资源清理及全部线程停止确认后发布 Terminated 与 TERMINATED
信号。重复或重入的终止请求保留第一个退出码，不能替正在清理的调用者提前发布
完成信号。此前取出的根 VMAR 与 handle 表会同步失效，数据/表页可先于对象元数据
的最后一个 Arc 被回收。Scope 自身的关闭钩子使用 CANCELED 作为退出码。

容器现有 Created / Running / Terminating / Terminated 四态。Thread 创建登记活动
计数，首次启动转入 Running；线程入口被撤销或执行端退出时各确认一次。进程终止
不能把仍有执行端的进程提前标为 Terminated。最后一个线程确认退出时，在同一进程锁
内关闭新线程登记，再于锁外销毁资源，避免新创建者插入退出与清理之间的空隙。
如果此时 Scope 已进入 Disposing，进程保留 Terminating 和第一个退出码，把资源
清理交给原有 Scope journal；线程停止确认不会重新发起强制销毁、跳过父子宽限期
或提前清理父层资源。子 Scope 逆序完成 effect 撤销后，进程的 Scope 回调取走剩余资源，
完成清理再发布 Terminated。此期间 `resources()` 拒绝新租约；显式 `terminate`
仍能取走尚未清理的资源并强制完成，保持第一个退出码。
详见[Thread 生命周期](thread.md)。thread_create/start/exit/kick 与整数/FP 状态
读写及 proc_create/proc_start 已接入用户调用。proc_start 将握手 handle 的消费
与初始任务发布组成事务，见[启动进程](syscalls.md#启动进程并交接握手-handle)。
异常监督绑定与恢复也已接入用户调用，Port 队列用户接口继续随 T1.11 实现。

宿主测试覆盖作用域归属、名称/配额拒绝、逐次分配失败回滚、创建途中关闭父 Scope、
Scope 所有者丢弃、禁用分配后的终止、并发终止和 handle 关闭回调重入。原生测试
建立真实用户代码映射，进入 EL0 并返回 SVC，然后终止含 1,000 个 Notification
对象及 handle 的进程，验证旧引用失效、退出码稳定以及 handle/物理页配额、委派
配额、页帧/slab/页表全部回收。

`ScopeControl::with_scope` 仅在调用期间升级弱节点，并传入不可带出的 `&Scope`。
临时视图的 Drop 不发起销毁；原生命周期所有者仍可随时关闭 Scope，后续分配与
登记继续检查 Active。回调持有零个 Scope/Process 锁，返回或展开时释放节点引用。
执行循环必须在阻塞前结束回调，避免将临时强引用跨调度等待保留。

进程状态还持有可替换的异常 Port 绑定。绑定拥有自己的撤销队列，替换/解除或进程
终止在锁外撤销它，使各线程退出旧 Port 等待；存储与登记按进程 Scope 记账。
报告、回复序号和恢复策略见[异常监督](exceptions.md)。

## Scope 控制对象

`ScopeObject::adopt_with(parent, child, publish)` 将直接子 Scope 的唯一生命周期
所有者转入可放入能力表的 Scope 对象。控制对象的 ObjectHeader、存储、能力树和
登记由父 Scope 记账；其 `scope_id()` 标识被管理的子 Scope，普通 ObjectInfo.scope
仍表示控制对象自身所属的父 Scope。持有控制 handle 不占用子 Scope 资源配额，
因此空的子 Scope 可以在 handle 仍有效时完成 Disposed，并继续接受状态查询。

对象先登记到父 Scope，再执行发布闭包；闭包须在最后一个不可失败步骤发布其
首个 handle，或撤销自己的部分发布。失败时幂等关闭子 Scope 并取消父登记。
父 Scope 并发销毁可能在登记返回前就回调控制对象；安装 token 时会核对关闭状态，
不会遗失登记或重新打开它。成功对象保留可取消的弱登记 token，最后一个逻辑
handle 关闭时取出子 Scope 所有者和登记，在锁外驱动销毁/撤销及释放全部父引用。
内部 Arc 不延长这项控制权限。父 Scope 销毁也走同一路径，深层链使用既有迭代
驱动，不等待外部保留的对象元数据先释放。

`bootstrap_with(root, publish)` 是仅供内核根 Scope 的非拥有视图，原始 root 所有者
仍由内核保留；关闭这个视图只移除控制对象，不替内核丢弃 root。它仍可经授权调用
显式处置接口。普通子 Scope 不接受 bootstrap，adopt 拒绝错误父节点。

控制对象通过弱 ScopeControl 提供临时活跃借用、查询、设置 disposer、请求/推进
deadline、ack 与完成检查。查询和处置允许在 Disposing 后继续，活跃分配借用则
拒绝。调用期间仅短暂升级节点，无控制对象锁跨资源回调或调度等待。生产期限驱动
已接通，用户处置及完成等待入口已由 Scope syscall 层接入；proc_create 已通过这个控制对象
管理新子 Scope，并原子返回 Process、根 VMAR 和控制 handle，见[进程创建调用](syscalls.md#创建进程)。

验证包括逐次分配/发布失败、保留控制 handle 时子配额归还、最后关闭撤销导出
handle、disposer ack/deadline、根视图语义及父销毁竞争；1,000 层拥有控制对象在
根所有者 Drop 后完全回收。原生重复创建/处置/关闭 64 次并检查页帧/slab/配额。

`scope_create` 已提供独立子 Scope 的用户入口，按四维完整配额委派并返回一个
控制 handle；无需先创建 Process。支持空配额和嵌套创建，父承担控制元数据，
调用者承担表项，失败回收整个临时子节点，见[Scope 创建调用](syscalls.md#创建-scope)。
`scope_info` 已提供 INSPECT 授权的固定快照，包含完整四维配额、子节点与收据计数、
销毁状态及截止时间；已完成的 Scope 在控制 handle 存活期间仍可查询。
`scope_set_disposer` 与 `scope_dispose_ack` 已接入 MANAGE/SIGNAL 授权，前者只允许
Active 期修改，后者确认已请求的销毁并推进清理；成功确认不等同于资源全部归还。
`scope_dispose` 已接通独立截止时间驱动并阻塞至最终配额归还，kick 仅取消等待，
不撤销处置请求；详见[请求 Scope 销毁](syscalls.md#请求-scope-销毁并等待完成)。

宽限期关闭新资源准入，但保留已有执行能力。`ScopeBudget::check_active` 仍用于
分配、发布、创建和启动线程；`check_live` 允许已发布的线程继续运行、停放/恢复、
接收 kick、访问寄存器及使用现有进程资源。账户的使用标志在确认、到期或强制
处置时单向关闭，先于 journal 回调，不能因另一个树遍历者忙碌而延迟停止检查。
`with_live_scope` 只提供短暂非拥有借用，原生 syscall dispatch 在宽限期使用它；
其中的新分配仍独立拒绝。VMAR 执行和已驻留缓冲区复制允许继续，缺页预检复用
现有 PTE 时仍核对映射权限、pin 和 VMO 一致性窗口。新页、新 pin、CoW 和需
分配的等待登记仍要求 Active；disposer 的代码、栈和清理缓冲区须事先驻留。
诊断读取不取得执行或创建权限。真实 EL0 用例覆盖自身处置期间的时钟、Scope
快照复制、关闭已有 handle、拒绝复制 handle，以及确认后不再执行下一条指令。

内核 `Scope::arm_disposal(observer, wake)` 返回 `Ready` 或可取消的 `DisposalWait`，
ScopeControl/ScopeObject 也提供相同接口。它只观察最终 `Disposed`，不请求销毁、
不推进期限；disposer 确认和 effect 清理结束都不足以唤醒，必须等待最后资源收据、
子账户委派归还。已完成时无需分配，登记与完成竞争时返回 Ready 或已通知的 guard，
没有检查到入队间的丢失唤醒。登记后即使最后 Scope 所有者和控制节点消失，最后一张
收据仍会触发通知。

每个 waiter 与链表节点均由观察者 Scope 记账，目标零额度、额度耗尽或 Disposing
均可登记；关闭首位观察者不会阻止其他观察者继续登记。guard 不持生命周期所有者，
源只保留 waiter 的弱引用。丢弃 guard 会取消精确节点并释放存储；已经脱离队列的
唤醒允许与取消竞争，至多通知一次。等待方停止时必须取消：若等待存储属于被销毁的
子树，它本身也是阻止物理完成的收据，不能等待自己的完成后才释放。

`ScopeControl/ScopeObject::dispose_and_wait` 在同一次短暂节点借用中先准备观察者，
再提交队列请求。已完成时跳过惰性唤醒器工厂；准备失败保持本次请求未应用，其他
队列拒绝也释放观察者。原生 syscall 退出该借用后才停放线程，在停止/kick/完成时
先释放 guard，再恢复寄存器或退出；等待中不持控制对象或 Scope 所有者。

`ScopeControl/ScopeObject::request_dispose_on(queue, deadline, now)` 将请求交给
`DisposalQueue`，再执行原状态机。每个 Scope 在创建时预备一个固定工作节点，
与其控制元数据一起由父 Scope 记账，引导根沿用固定元数据不计自身额度的规则；
队列只持该节点，节点只弱引用 Scope，既不
保留生命周期所有者，也不使用调用者的额度。已继承 Disposing 的零配额子 Scope
也能独立缩短期限。重复请求复用同一登记；仍需驱动的目标若已属于另一个队列，
拒绝且不改期限。
队列销毁会迭代解除关联，受信任的替代队列可以重新接管；内核生产队列常驻。

原生内核启动一个独立记账的常驻处置线程，当前优先级高于用户线程，避免持续
运行的用户代码饿死到期清理。队列有限批次扫描到期期限，在普通
线程上下文推进清理；服务自身预备一个记账的定时槽，设置/取消都不分配，定时
IRQ 仅唤醒该线程。确认、期限变更、逻辑清理结束和
最后 Scope 节点消失都会通知队列，促使旧定时等待取消并重排。扫描中的回调可
改变此前已扫描的状态，因此线程必须重查唤醒标志后才睡眠，不能直接采用一次
扫描返回的旧期限。已有树遍历者忙碌时，每个期限仅推进一次，交给 rerun/完成
通知继续交接，避免对过期期限忙循环。清理回调展开时归还未处理登记并允许重试。

工作登记在逻辑清理结束后移走，不等待外部资源收据；这些收据的最后释放仍由
账户直接完成并通知等待者。调用线程可以先退出且完全回收其 Scope，生产驱动
继续处理目标；强制销毁目标则及时取消其后续定时工作。原生验收覆盖实际期限、
缩短、确认、丢弃所有者和过去期限；即使调用方持续运行而不 sleep/yield，期限也
能推进。断言不在 IRQ/持锁环境清理及全部资源回收。
