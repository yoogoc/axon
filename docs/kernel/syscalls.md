# 原生 syscall 描述与生成

`libs/axon-abi/syscalls.toml` 是调用号、参数、返回值、所需权限与错误集合的单一来源。
构建工具 `tools/syscall-gen` 严格解析它，为三个 crate 分别生成代码：

- `axon-abi::syscall`：调用号常量、可枚举的签名/权限/错误元数据、请求编码和结果解码。
- `axon-syscall`：架构无关的 `Handler` trait、参数验证和 `match` 分发。
- `axon-sys`：每个调用的 `unsafe fn` 原始封装；aarch64 裸机目标执行 `svc #0`。

生成内容写入 Cargo `OUT_DIR`，不提交派生源文件。三个构建脚本都追踪同一描述文件。
TOML/serde 只在宿主构建时运行，`axon-abi` 仍是无运行时依赖、禁止 unsafe 的 `no_std`
crate。`axon-syscall` 同样禁止 unsafe，纳入 `xtask check-arch`。

## 已接入的调用

| 编号 | 签名 | handle 所需权限 | 额外错误 |
|---|---|---|---|
| 0 | `clock_get() -> Instant` | 无 | 无 |
| 1 | `handle_close(handle) -> ()` | NONE | BAD_HANDLE |
| 2 | `handle_dup(handle) -> Handle` | DUP | BAD_HANDLE、ACCESS_DENIED、NO_MEMORY、NO_RESOURCES |
| 3 | `handle_revoke(handle) -> ()` | REVOKE | BAD_HANDLE、ACCESS_DENIED |
| 4 | `thread_exit()` | 无 | 无 |
| 5 | `thread_read_state(thread, flavor, buffer, size) -> ()` | INSPECT | BAD_HANDLE、ACCESS_DENIED、INVALID_ADDRESS、NO_MEMORY、NO_RESOURCES、SHOULD_WAIT、CANCELED、PEER_CLOSED |
| 6 | `thread_write_state(thread, flavor, buffer, size) -> ()` | MANAGE | 同上 |
| 7 | `thread_kick(thread) -> ()` | MANAGE | BAD_HANDLE、ACCESS_DENIED |
| 8 | `thread_start(thread, entry, sp, arg0, arg1) -> ()` | MANAGE | BAD_HANDLE、ACCESS_DENIED、CANCELED |
| 9 | `thread_create(process, name, name_len) -> Handle` | MANAGE | BAD_HANDLE、ACCESS_DENIED、INVALID_ADDRESS、NO_MEMORY、NO_RESOURCES、SHOULD_WAIT、CANCELED、PEER_CLOSED |
| 10 | `proc_create(parent_scope, kernel_bytes, objects, handles, phys_pages, name, name_len) -> (process, root_vmar, scope)` | MANAGE | 同上 |
| 11 | `proc_start(process, thread, entry, sp, arg0, bootstrap_handle) -> ()` | process/thread MANAGE，bootstrap_handle TRANSFER | BAD_HANDLE、ACCESS_DENIED、NO_MEMORY、NO_RESOURCES、CANCELED |
| 12 | `proc_bind_exception_port(process, port) -> ()` | process MANAGE，非 INVALID port SIGNAL | BAD_HANDLE、ACCESS_DENIED、NO_MEMORY、PEER_CLOSED |
| 13 | `thread_resume_exception(thread, sequence) -> ()` | MANAGE | BAD_HANDLE、ACCESS_DENIED |
| 14 | `scope_create(parent, kernel_bytes, objects, handles, phys_pages) -> Handle` | MANAGE | BAD_HANDLE、ACCESS_DENIED、NO_MEMORY、NO_RESOURCES |
| 15 | `scope_info(scope, buffer, size) -> ()` | INSPECT | BAD_HANDLE、ACCESS_DENIED、INVALID_ADDRESS、NO_MEMORY、NO_RESOURCES、SHOULD_WAIT、CANCELED、PEER_CLOSED |
| 16 | `scope_set_disposer(scope, notification) -> ()` | scope MANAGE，非 INVALID notification SIGNAL | BAD_HANDLE、ACCESS_DENIED、PEER_CLOSED |
| 17 | `scope_dispose_ack(scope) -> ()` | MANAGE | BAD_HANDLE、ACCESS_DENIED |
| 18 | `scope_dispose(scope, deadline) -> ()` | MANAGE | BAD_HANDLE、ACCESS_DENIED、NO_MEMORY、NO_RESOURCES、CANCELED |

`clock_get` 表示从启动单调时钟纪元起的纳秒数。所有调用还包含共同错误
`INVALID_ARGS`、`BAD_STATE`、`NOT_SUPPORTED`。数字显式指定，不依赖文件中的排序；
已发布编号不应更改或复用，新增调用随其功能实现追加。完整 M1 syscall 集仍待接入。

权限元数据不是授权令牌。具体 `Handler` 必须在操作当下，依据调用进程的存活
handle 表检查代数、撤销、到期时间及所需 rights；仅解码出 `Handle` 不能授予访问权。
关闭操作遵循 handle 表的清理语义：无需操作权限，允许关闭仍占槽位但已过期的 handle。
生成器要求每个 handle 参数都显式声明所需权限，允许空列表表示 NONE。
错误集合描述处理器契约；解码器保留未知负错误码，以支持后续内核增加错误。

对象专用处理器使用 `HandleTable::lookup_object<T>`：先复用完整 handle、到期/
撤销、Scope 及所需 rights 检查，再用 `Any` 核对实际 Rust 类型。ObjKind 是公开
元数据，不能作为指针转换的证明；两个实现即使报告同一 ObjKind 也不能互相转换。
成功只克隆原有 Scope 记账 Arc，无新分配或逻辑 handle。已获准操作可以保留稳定
存储跨越 close/revoke，但后续查找仍失败；对象自身的状态/Scope 检查继续适用。

## 线格式

一般调用使用 x8 中完整的 64 位调用号，x0–x7 中最多八个参数。单个标量占一个
64 位寄存器；`u32`、`Handle`、`Rights` 的高 32 位必须为零，Rights 未知位被拒绝。
数字不会先缩窄再分发，带高位的调用号不会误命中低编号。当前 schema 只支持整数、
handle、rights 和 instant。线程状态调用的地址/字节长度使用完整 u64，镜像布局及
验证规则见[线程状态](thread-state.md)，不把传入整数直接解引用。

返回 x0 是有符号 64 位 Status，x1–x7 最多七个附加值。成功清零未使用的返回
寄存器；错误清零全部附加寄存器。处理器错误地返回 `Err(OK)` 会变为 BAD_STATE；
用户端也拒绝正数 Status 和超过目标字段宽度的成功结果。未使用的输入寄存器被
忽略。一般调用保留 x8–x30、用户 SP/TLS/条件标志和 SIMD 状态；IPC 的额外寄存器
载荷协议随 T1.10 单独接入。SIMD 状态由当前 HAL 线程的[惰性拥有者机制](fpsimd.md)
维护，不属于整数 `State` 的复制内容。

用户库的 SVC 汇编将 x0–x7 声明为输入/输出，不声明 `nomem` 或 `readonly`，以免
编译器跨 syscall 错误重排用户内存操作。宿主平台的封装只返回 NOT_SUPPORTED，
不会向 macOS/Linux 发出 Axon 调用。x86_64 陷入后端等待 M4。

## 验证与接线边界

宿主测试覆盖十个调用的编码/分发、固定编号、权限元数据、错误清零、未知负错误、
畸形结果和 30,000 组高位 handle 拒绝。生成器拒绝重复编号/名称、未知字段/类型/
权限/错误、缺少权限声明、重复参数及超过 8 入/7 出的签名，并验证最大寄存器
签名生成的 Rust 语法和文件重排的确定性。宿主用户库另有不执行 SVC 的测试。

生成层的宿主往返测试使用测试处理器，单独验证线格式。真实能力操作的接线与
验证见下节；EL0 SVC 的寄存器接线见后文。线程状态调用已接入安全用户复制、
INVALID_ADDRESS 转换及可取消分页等待；生产执行循环见下节链接。

## 基础内核处理器

`axon-syscall::Basic` 借用调用者的 handle 表、所属 Scope 和内核单调时钟函数。
构造时核对表的 Scope ID，拒绝把新 handle 的记账转给其他 Scope。它不增加对象、
handle 或配额所有权，也不是进程可运行状态的证明；进程终止时仍须由执行循环停止
用户态运行。

clock_get 每次读取内核时钟；duplicate/revoke 在每次操作前采样时间，再调用现有
handle 表的权限、到期和撤销检查。时钟回调在表/能力锁之外执行。close 不读取时钟，
允许清理已过期的槽位。复制直接使用原表的发布事务和配额回滚；撤销沿能力树移除
其他进程表中的派生 handle。与 Scope 关闭并发时，沿用对象层已有的检查与失效流程。

宿主用例通过生成的分发器调用实际处理器，覆盖 READ 能力缺少 DUP/REVOKE、到期
边界、过期后的关闭、跨表撤销、Scope 销毁后旧 handle 失效、错误记账 Scope、配额
不足与底层分配失败。失败前后核对配额和 handle 数，最终核对全部页帧/slab 归还。
原生 ktest 使用真实内核时钟与 slab 分配器，执行 64 轮复制/关闭、旧代数拒绝和撤销，
并核对页帧/slab/页表数量恢复。它仍在内核调用分发器，真实 EL0 syscall 往返单独验收。

## EL0 SVC 寄存器接线

HAL 的 `State::native_syscall(event)` 识别 AArch64 SVC，返回借用该状态的
`SyscallContext` 视图。视图读取完整 x8 与 x0–x7，完成时只替换 x0–x7；硬件已经
把 PC 推进到 SVC 后一条指令，分发器不再增加 PC。SVC 的 16 位立即数被忽略，
不能选择调用号；IRQs、其他异常或畸形 SVC syndrome 不生成该视图。生产执行循环
还必须排除受限模式事件，不能仅凭 SVC 类别把 Linux 调用送入原生表。

`axon-syscall::dispatch_context` 只依赖这个架构无关视图，调用生成的参数验证/
分发器，再写回结果。它不接触架构寄存器名、用户 PC、栈、TLS、PSTATE 或页表。

原生诊断 `syscall_probe` 独占代码页、栈页和受管根表，实际执行 SVC → Rust 分发 →
ERET → 用户 STP → BRK。用户指令把八个结果写到用户栈，再从物理页读回核对，
同时验证 x8–x30、TLS、NZCV 和继续执行位置。进入处理器或转交 IRQ 前停用用户根，
返回后重新安装；所有正常/错误返回均先退休根表再释放 RAM，并检查内核状态恢复。
诊断只提供固定程序与结果寄存器视图，不能作为通用进程执行或 VMAR 所有权接口。

新增 ktest 从真实 EL0 触发四个调用，覆盖正确时钟/新 handle、权限拒绝、高位
调用号与 handle、错误清零、配额不足回滚、重复关闭和撤销后失效，并核对最终
Scope 配额、页帧、slab、页表回收。另以非零模式验证全部八个返回寄存器。
宿主验证全部 65,536 个 SVC 立即数始终读取 x8；既有 EL0 用例也检查实际
`svc #0x1234` 的视图。此处使用 HAL 中的固定用户程序，尚非 bootfs 加载的
Process/axon-sys 用户库；其启动、生命周期和完整 syscall 集继续按 M1 实现。

VMAR 的[安全用户运行入口](user-execution.md)现另外通过实际 VMO 代码/栈完成
clock_get 的 EL0 往返：运行返回后才构造寄存器视图并调用 Basic，写回后重入。
需求缺页与 CoW 通过 VMAR 修复；每次分发前均验证根已停用、抢占计数为零。

## 当前线程退出

`thread_exit()` 使用显式编号 4，无参数/数据返回；执行端成功处理后不会 ERET。
仅运行中的线程适配器可接受它，Basic 单独收到该调用返回 BAD_STATE，避免把普通
资源处理器的成功答复误认为线程已退出。生成的原始用户封装仍返回 `Result<(), Status>`，
以表达宿主 NOT_SUPPORTED 等失败；实际内核的成功路径不会返回该函数。

[持续执行循环](user-execution.md)把 SVC、缺页、IRQ 和 Runner 生命周期连在一起。
它借用调用进程的 Scope/handle 表，分发后检查退出请求，仅结束当前线程；最后一个
线程退出才销毁进程 Scope。[线程状态和 kick](thread-state.md)也由同一原生适配器
分发；线程与进程创建/启动、异常监督的绑定和恢复见后文。

## 启动已创建的线程

编号 8 的 `thread_start(thread, entry, sp, arg0, arg1)` 需要 MANAGE。原生适配器
以 HAL 构造器建立干净的初始整数状态，然后 `ThreadCalls` 查找并授权实际 Thread，
由既有 `Thread::start` 验证并发布预备任务。四个入口参数保留完整 u64；AArch64
将 arg0/arg1 放入 x0/x1，其余整数寄存器、TLS 和条件标志清零。FP 初始化仍由
创建时的独立 HAL 上下文负责。不继承调用者寄存器，不为启动额外分配存储。

权限检查先于入口校验。entry 必须位于用户区并对齐 4 字节，sp 必须为合法用户
栈边界并对齐 16 字节；sp 可以等于用户区上界。非法参数返回 INVALID_ARGS，
保留 Created 任务可供以后正确启动。启动不预取代码或触碰用户栈，缺失/无权限
映射在实际执行时进入既有缺页和监督路径。仅 Created 可发布，重复启动返回
BAD_STATE，不覆盖原状态。成功表示已入就绪队列，不保证目标在调用返回前执行。
Basic 没有原生后端时返回 BAD_STATE。

真实 EL0 验收从另一进程线程启动目标，核对权限拒绝、完整 handle/入口/栈检查、
失败后仍可启动、非零高位 arg1、初始寄存器清零及重复启动不改快照；退出后核对
所有 Scope 配额与页帧/slab/页表回收。携带握手 handle 的初始进程启动见后文。

## 创建线程

编号 9 的 `thread_create(process, name, name_len)` 要求目标进程 MANAGE。name 是
调用者地址空间中的完整 u64 字节地址，name_len 是 u64 字节长度；允许 0–64 字节
UTF-8，不含 NUL。零长度表示空名并忽略地址，其余情况先完整读取、验证 UTF-8/
NUL，再触碰目标 Scope。未知/错误类型 handle、权限、名称和地址分别按既有状态码
拒绝；返回 x1 中的调用者本地 Thread handle，其余附加返回寄存器清零。

Thread、预备任务、内核栈和能力树归目标进程 Scope；调用者表项与 handle 配额
归调用者。`Thread::create_with` 先登记预备对象，再创建目标 Scope 所有的根能力，
最后插入调用者表。新 handle 为 Rights::ALL、badge=0、无额外期限，目标 Scope
销毁仍会撤销它。发布失败通过对象事务移除登记、取消未启动上下文，并同步归还
进程线程登记；重复失败不能累积隐藏任务。允许复用的 journal/table 元数据容量
沿用容器既有规则，失败不保留对象、能力或逻辑 handle。

成功仅创建 Created 线程，必须另行 thread_start 或 proc_start。当前原生调度适配器使用默认
优先级 20，MCS 配额/配置随 T1.9 接入。关闭成功返回的 handle 不销毁 Scope 所有
的线程；正常生命周期仍由启动/退出及 Scope 终止管理。Basic 没有原生后端时拒绝。

名称分页沿用状态调用的可取消等待：等待前不创建目标线程，临时 Scope 借用不跨
阻塞；供页后重新核对进程 handle 并复制完整名称。kick 返回 CANCELED，等待中
关闭/撤销的进程 handle 不能在重试时发布新线程。原生测试覆盖跨页中文、空名、
64 字节边界、坏 UTF-8/NUL、权限和错误类型、调用者 handle/目标对象/物理页/字节
配额耗尽、重复失败回滚、供页/取消/关闭，以及创建后实际启动。最终核对全部资源。

## 创建进程

编号 10 的 `proc_create` 将父 Scope handle 放在 x0，四个配额维度（内核字节、
对象、handle、物理页）依次放在 x1–x4，名称地址/字节长度放在 x5/x6；配额维度
均保留完整 u64。名称使用与 thread_create 相同的 0–64 字节 UTF-8/NUL 规则。
类型化父 ScopeObject 的 MANAGE 检查先于名称复制，完整读取成功后才委派子配额。
不足或不能创建空进程基本资源的配额返回 NO_MEMORY，不留下子 Scope。

新 Process、根 VMAR、页表存储、独立空 handle 表及两棵对象能力树归子 Scope。
管理子生命周期的 ScopeObject 与其能力树归父 Scope；调用者的三条表项/逻辑
handle 则计入调用者，不从新进程的 handle 额度扣除。父 Scope 须在委派预算后
保留创建控制对象的资源。任何对象/能力/表项分配失败都会关闭临时子 Scope、
移除父控制记录并取消整组返回表项，委派额度全部归还；可复用元数据容量沿用
既有容器规则。构造器没有跨用户等待保留临时资源。

成功以 `insert_new_caps` 同时发布三个 handle，x1/x2/x3 依次返回 Process、根
VMAR、子 Scope 控制对象；x4–x7 清零。它们各为 Rights::ALL、badge=0、无额外
到期时间。Process 初始为 Created、无线程，根 VMAR 未映射用户程序，需后续装载
和启动。Scope handle 的最后关闭会销毁子 Scope 并撤销 Process/root/thread
导出能力；保留内部对象存储不延长子运行权限。普通 Process/root handle 关闭
遵循其对象语义，生命周期仍由 Scope 管理。

名称供页后重新检查父 handle 与被管理 Scope 的活跃状态；kick 返回 CANCELED，
等待中关闭父 handle 返回 BAD_HANDLE，父 handle 仍在但管理的 Scope 已关闭则
返回 BAD_STATE。Basic 未接原生进程后端时拒绝。宿主逐次注入构造与三句柄发布
的分配失败；真实 EL0 覆盖配额维度、仅余 0/1/2 个调用者 handle、跨页中文/空名/
64 字节、错误输入/权限/类型、供页/取消/关闭/父销毁，以及在新进程中创建线程后
通过 Scope 关闭回收。

## 启动进程并交接握手 handle

编号 11 的 `proc_start(process, thread, entry, sp, arg0, bootstrap_handle)` 要求
实际 Process 与 Thread 的 MANAGE，以及调用者本地 bootstrap handle 的 TRANSFER。
握手 handle 必须有效，INVALID 不表示空参数；不要求 DUP。先检查三个 handle 的
权限与类型，再核对线程属于该进程、双方为 Created，以及完整入口寄存器。所属
进程不符返回 INVALID_ARGS，重复初始启动返回 BAD_STATE。入口/栈沿用 thread_start
的地址与对齐规则；不读取用户缓冲区、不预取入口或栈，也不会进入供页等待。

调用先在目标进程表中准备隐藏表项，其分配及 handle 额度由目标 Scope 承担。
准备期间源 handle 仍有效；任何分配、状态或后端检查失败都会撤销隐藏目标，保留
未消费的源和 Created 任务供重试。并发 close/revoke/Scope 关闭仍正常生效，失败
不会复活这些已失效的资源。可复用表元数据容量沿用既有规则。

最终在初始启动事务内重查对象/后端及交接条件，移除源并开放目标后不可失败地
发布任务。交接保留同一对象、rights、badge 与 expiry，不扩大权限或复制逻辑
handle。外层 guard 在所有资源锁外释放源登记。AArch64 初始 x0 为完整 u64 arg0，
x1 为目标表中的新 handle，其余整数寄存器、TLS、条件标志清零；FP 使用线程
创建时的独立上下文。调用者成功回复八个寄存器均为零，源 handle 随后返回
BAD_HANDLE。成功表示已发布 Ready，不保证调用返回前目标已经执行。

宿主逐次分配和后端拒绝测试核对回滚、权限优先及实际 Runner 镜像。真实 EL0
验收覆盖错误类型/权限/到期/所属进程/入口、目标配额耗尽与重复失败、完整初始
寄存器、源消费、原 grant 保留、目标实际使用无 DUP 的握手 handle，以及重复
启动不消费备用 handle；最终核对 Scope、页帧、slab 和页表回收。Basic 无原生
后端时返回 BAD_STATE。

## 异常监督绑定与恢复

编号 12 的 `proc_bind_exception_port(process, port)` 先查找实际 Process 并核对
MANAGE。port 为 `Handle::INVALID` 时解除绑定；其他值必须通过实际 Port 的 SIGNAL
检查。线格式仍拒绝任一 handle 的非零高 32 位，非法值不会被截断成解除请求。
绑定不消费 Port handle，不要求 DUP 或 TRANSFER，也不增加逻辑 handle 数。
它保留对象存储；最后一个逻辑 handle 关闭或 Port 所属 Scope 销毁仍会关闭 Port。
权限按调用准入检查，已建立的绑定不随单个能力节点撤销自动解除。

绑定元数据及等待队列由目标进程 Scope 记账。新绑定先完整分配，成功后替换并
撤销旧绑定；任何查找、权限或分配失败都保留旧监督者。解除无需分配、可重复调用，
但仍要求活动进程的 MANAGE。Port 已关闭返回 PEER_CLOSED；目标停止后遵循对象
及 handle 的存活检查。更换绑定会唤醒挂起线程，保留已编辑寄存器并刷新报告序号；
旧报告不能批准新一轮异常。没有待处理异常时，解除不会主动终止健康进程。

编号 13 的 `thread_resume_exception(thread, sequence)` 要求实际 Thread 的 MANAGE，
sequence 保留完整 u64。仅 Blocked、已投递、未回复且序号匹配的异常可以恢复；
零、旧、重复或未投递序号返回 BAD_STATE，权限与类型检查先于这些状态检查。
恢复无需分配，不修改寄存器或自动跳过故障指令；监督者应先通过 thread_write_state
编辑快照或修复映射。成功只是记录确认并唤醒执行端，目标运行时仍检查停止、绑定
撤销和 Port 关闭。kick 不能代替恢复确认。两项成功回复的全部寄存器清零。

宿主测试覆盖逐次绑定分配失败、原绑定保留、无分配解除/恢复、权限及投递/序号
限制。真实 EL0 通过新调用更换监督者、读写故障快照、恢复并执行修复后的指令；
同时验证错误回复、重复报告拒绝、字节配额耗尽下解除及 Port 最后关闭，后两者均
使未完成监督的目标以 PEER_CLOSED 终止并回收资源。Port 队列的用户读取/等待
接口继续随 T1.11 接入；本项原生验收仍由内核测试读取报告队列。

## 创建 Scope

编号 14 的 `scope_create` 从实际父 ScopeObject 所管理的 Scope 委派子配额，需要
父 handle 的 MANAGE。四个配额维度以完整 u64 放在 x1–x4；超出任一可用维度返回
NO_MEMORY。空配额合法：新子 Scope 自身不创建进程、对象、页表或 handle 表，
全部委派额度保持可用。父 Scope 已关闭时返回 BAD_STATE；权限检查先于委派。

子 Scope 的固定控制块、ScopeObject、能力树及父登记均由父 Scope 记账，返回
handle 的表项与逻辑 handle 额度由调用者 Scope 承担。即使委派额度足够，父仍
必须保留构造这些元数据的字节/对象额度，调用者也需有可用的表项资源。所有准备
完成后插入一个控制 handle；任何失败都关闭新子 Scope、撤销父登记并归还委派
配额，不留下隐藏子节点。可复用 journal/table 元数据容量沿用既有规则。

成功在 x1 返回 Rights::ALL、badge=0、无额外期限的 Scope handle，x2–x7 清零。
该 handle 可以继续授权 scope_create/proc_create；最后一个逻辑 handle 关闭会
强制停止整个被管理子树，撤销嵌套 Scope 和导出能力。普通 duplicate 的非最后
关闭不触发停止。此调用无用户指针和供页等待，Basic 与原生适配器共享实现。

宿主遍历 40 个失败注入位置，核对权限、空子 Scope、独立记账与失败回收。真实
EL0 覆盖四维超额、父元数据/调用者表项配额不足及重复回滚、空配额、嵌套委派、
重复控制句柄的最后关闭和后代能力撤销，最终检查所有配额、页帧、slab 与页表。

## 查询 Scope

编号 15 的 `scope_info(scope, buffer, size)` 先检查实际 ScopeObject 的 INSPECT，
再要求 size 精确等于 200 字节。buffer/size 保留完整 u64；用户地址可以不对齐或
跨页，输出必须可写。接口返回被控制的 Scope 状态，而非控制对象所属父 Scope。
控制 handle 仍有效时，Disposing/Disposed 均可查询。成功回复八个寄存器全零。

`axon_abi::scope_info::ScopeInfo` 使用固定小端格式，所有字段显式编码，不复制
Rust 内存或 padding；`from_bytes` 检查精确长度、非零 Scope koid、状态与标志位。

| 字节偏移 | 字段 | 格式 |
|---|---|---|
| 0 / 8 | koid / parent | u64，根 parent 为 0 |
| 16 | state | u32，Active=1、Disposing=2、Disposed=3 |
| 20 | disposal_flags | u32，见下文 |
| 24 / 56 / 88 / 120 | limit / used / delegated / available | 每项四个 u64：kernel_bytes、objects、handles、phys_pages |
| 152 / 160 | pending_charges / effects | u64，未释放记账收据 / 本层 effect 数 |
| 168 / 176 | children / quota_children | u64，待完成逻辑清理的子节点 / 仍保留配额账本的子节点 |
| 184 | disposer | u64，未配置为 0，绑定释放后仍保留原身份 |
| 192 | deadline | u64，绝对单调时钟纳秒 |

disposal_flags 的 bit 0–4 分别为 HAS_DEADLINE、NOTIFIED、ACKNOWLEDGED、FORCED、
GRACE_COMPLETE，其余位必须为零。未设置 HAS_DEADLINE 时 deadline 必须为零；
设置后零和 u64::MAX 都是有效的有限时间，不能作为“无限等待”。NOTIFIED 表示
内核已尝试通知，通知对象关闭不能被解释为用户确认。Disposed 保留原 limit，
used/delegated/available 均为零，已归还父的额度不再可由此 Scope 使用。

查询不分配目标 Scope 资源、不推进销毁，也不保留配额。生命周期、journal、
子节点与账本各自加锁采样，返回值是观察快照，不保证整个子树在同一时刻静止。
复制前已释放控制对象租约和全部资源锁；输出供页等待结束后重新授权并重新采样。
kick 返回 CANCELED，等待中关闭 handle 返回 BAD_HANDLE，解除输出映射返回
INVALID_ADDRESS。Basic 没有用户内存后端时返回 BAD_STATE。

ABI 测试检查全字段偏移、非对齐往返、长度/状态/标志拒绝及有限截止时间边界。
宿主测试覆盖三态、完整配额/收据、禁用分配后的查询、权限优先和复制错误。真实
EL0 验证跨页输出及边界哨兵、字节配额耗尽、两页逐次供给后返回最新 Disposing
快照、取消/关闭/解除映射，以及确认销毁前后保留收据与最终归还的观察结果。

## disposer 绑定与确认

编号 16 的 `scope_set_disposer(scope, notification)` 先检查实际 ScopeObject 的
MANAGE，再检查实际 Notification 的 SIGNAL；INVALID 表示清除绑定。线格式
拒绝 handle 的非零高 32 位，不能将非法值截断成清除请求。仅 Active Scope
允许设置、替换或清除，宽限期开始后均返回 BAD_STATE。错误输入保留原绑定；
通知已经关闭时返回 PEER_CLOSED。调用不分配、不消费句柄、不要求 DUP/TRANSFER，
只保留现有通知存储，旧绑定在 Scope 锁外释放。新查询会显示当前 disposer koid。

编号 17 的 `scope_dispose_ack(scope)` 需要实际 ScopeObject 的 MANAGE，使用
内核单调时钟采样确认已经请求的销毁。Active 返回 BAD_STATE；Disposing 和
Disposed 中重复确认均成功。成功只表示已记录确认并推进清理，不保证所有资源
收据或子账本已归还；scope_info 可能仍报告 Disposing。调用不分配、不延长既有
截止时间，也不等待物理完成。两项成功回复八个寄存器均为零。

disposer 通知的最后 handle 关闭或其 Scope 消失不会替用户确认销毁：未收到确认
时仍须由截止时间或强制停止结束宽限期。能力在调用准入时检查，已安装绑定保留
对象引用，但不延长通知的运行权限。Basic 和原生适配器共享这两项分发实现。

宿主覆盖权限/类型/到期拒绝、无分配设置/替换/清除、通知关闭不确认、确认权限、
重复确认与资源收据延迟。真实 EL0 验收在目标字节额度耗尽时替换/清除绑定，
验证 DISPOSING 通知与关闭语义、宽限期内禁止更换及授权确认后的状态/回收。
绑定、确认与状态观察已由真实用户调用完成。Notification 用户等待接口随 T1.11。

## 请求 Scope 销毁并等待完成

编号 18 的 `scope_dispose(scope, deadline)` 需要实际 ScopeObject 的 MANAGE。
deadline 是完整 64 位单调时钟纳秒值，`u64::MAX` 也是有限时刻。它约束 disposer
的宽限期；过去期限立即结束宽限，重复请求只能缩短期限。期限不是资源回收等待的
超时：确认或到期后若还有对象、子账户元数据或最后弱引用的收据，调用仍等待。
只有账户达到 Disposed、配额全部归还父 Scope 后才成功，成功回复八个寄存器全零。

先验证调用者表归属、handle 代数/类型/撤销/到期与 MANAGE，再在调用者 Scope 中
准备唤醒器和完成订阅，最后提交给常驻处置队列。等待分配失败不应用本次请求，
不关闭目标准入或修改期限；目标额度已经耗尽也不妨碍操作。目标已完成时直接成功，
不创建等待存储。准备和提交之间只短暂保留控制节点，最后所有者在该窗口关闭也
不会遗失完成；返回的等待 guard 不保留 Scope 生命周期所有者或控制对象。

原生调度适配器在退出 Scope 借用后停放调用线程，在屏蔽 IRQ 的检查/阻塞交接中
等待。内部的待完成状态不作为 SHOULD_WAIT 暴露给用户。kick 取消当前订阅并返回
CANCELED，处置请求和独立截止时间驱动继续运行；再次调用可重新等待及缩短期限。
授权在请求准入时检查一次，随后关闭或撤销原 handle 不撤销已提交的操作，也不
要求等待者反复取得权限。调用线程或进程停止会先取消 guard，再释放执行资源。
处置自身或祖先时，宽限期结束会停止调用者，因此不会向该线程返回成功；取消自身
的等待存储避免以自己的资源收据阻止完成。无运行线程的 Basic 适配器返回 BAD_STATE。

宿主验证等待的每次分配回滚、授权优先、完整期限线格式、最后弱收据、已完成无
分配、取消/期限缩短、其他队列拒绝及准备期间最后所有者关闭。真实 EL0 覆盖空
目标、观察者额度耗尽且目标保持 Active、确认与真实到期、kick 后重新等待、关闭
准入 handle、调用者先完全回收及自身处置；所有等待存储和目标资源最终回收。
