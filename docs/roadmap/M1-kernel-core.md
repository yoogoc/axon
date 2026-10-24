# M1：内核核心（能力、Scope、内存对象、IPC、Slot、多核）

> 周期：8–10 周 ｜ 架构：aarch64 ｜ 前置：M0
> 一句话目标：**内核具备全部核心原语：第一个 EL0 用户进程启动，用户态进程之间通过 IPC 与 Slot 通信，`scope_dispose` 能把一个进程树占用的资源全部回收，4 核运行。**

---

## 1. 范围

**做**

- slab 分配器 + 按 Scope 的内核内存记账
- 内核对象框架、handle 表、能力派生树与级联撤销
- Scope（effect 登记、逆序销毁、异步 disposer、配额）
- VMO / VMAR、用户地址空间（TTBR0 + ASID）、缺页处理、CoW 克隆
- EL0 进入 / 陷入、系统调用分发、安全的用户内存访问
- Process / Thread 对象、异常上报
- 多核：PSCI CPU_ON、每 CPU 数据、IPI、负载均衡
- MCS 调度：SchedContext、预算捐赠、无 tick 定时器
- IPC：Endpoint（同步 call/reply，含寄存器快速路径）、Notification、Port、futex
- Slot：创建、绑定、换绑、截获链
- Channel（共享内存环 + 门铃）
- bootfs 打包与 ELF 加载，`init` 进程及启动握手
- 用户态 `axon-sys`、最小 `axon-rt`、自定义目标 `aarch64-unknown-axon`
- Kani 有界模型检查核心不变式；系统调用 fuzz

**不做**

| 内容 | 推迟到 |
|---|---|
| 异步执行器、AXI 代码生成 | M2 |
| `Paged` VMO 的用户态 pager 协议（只做接口） | M2 |
| DMA / 连续物理内存 syscall | M2 |
| 受限模式 `restricted_enter` | M3 |
| 用户态 PAC/BTI 强制 | M6 |

---

## 2. 交付物

```
kernel/
├── object/          # axon-object：KernelObject、Handle、HandleTable、CapTree、Scope、Quota、Rights
│                    #   纯逻辑 crate，可在宿主机单测与 Kani 验证
├── vm/              # axon-vm：Vmo、Vmar、AddressSpace、缺页、CoW、ASID 分配器
├── ipc/             # axon-ipc：Endpoint、Reply、消息拷贝、快速路径
├── slot/            # axon-slot：Slot、截获链、在途调用跟踪
├── sched/           # 从 kernel/src/sched 拆出：SchedContext、每 CPU 运行队列
├── syscall/         # 分发表、参数校验、Status
├── src/
│   ├── smp.rs  percpu.rs  user.rs(copy_from/to_user)  bootfs.rs  elf.rs  process.rs
│   └── futex.rs  port.rs  notification.rs  channel.rs
libs/
├── axon-sys/        # 用户态原始 syscall 桩、Handle/Status/Rights 类型（与内核共享 axon-abi）
├── axon-abi/        # 内核与用户态共享的 #[repr(C)] 定义、syscall 编号、Status 码
└── axon-rt/         # _start、panic、全局分配器、debuglog 输出、启动握手解析
userspace/
├── init/            # 第一个用户进程（M2 被 realmd 取代）
└── tests/           # utest-runner、ping、pong、stress、fuzz
targets/
└── aarch64-unknown-axon.json
```

---

## 3. 任务分解

### T1.1 slab 分配器与内核内存记账（5 天）

- 按对象大小分级（32、64、128 … 4096 字节）的 slab 缓存，每 CPU 一个本地空闲队列，减少锁竞争。
- 大对象（> 4 KiB）直接走伙伴分配器。
- 每次内核对象分配都带 `&Scope`，从 `Scope.quota.kernel_bytes` 扣除；配额不足返回 `Status::NO_MEMORY`。
- 保留 M0 的通用堆用于少量无归属的内核内部结构（启动期数据、全局表）。

### T1.2 内核对象框架（4 天）

```rust
pub trait KernelObject: Send + Sync + 'static {
    fn kind(&self) -> ObjKind;
    fn koid(&self) -> Koid;                       // 全局唯一对象 ID（单调递增 u64）
    fn signals(&self) -> &SignalState;            // 供 Port / wait 使用
    fn on_last_handle_closed(&self) {}            // 如 Endpoint 通知对端 PEER_CLOSED
}

pub enum ObjKind {
    Scope, Process, Thread, Vmo, Vmar, Endpoint, Slot, Channel,
    Notification, Port, Irq, Resource, SchedContext,
}
```

- 对象以 `Arc<dyn KernelObject>` 持有；`obj_info(handle, topic)` 返回结构化信息（kind、koid、所属 Scope、统计）。

### T1.3 handle 表与能力派生树（6 天）

1. **handle 值编码**：`u32 = [索引 20 位][代数 8 位][校验 4 位]`。代数在槽位复用时递增，防止使用已关闭的旧 handle（ABA）。
2. **每进程 handle 表**：两级数组（每级 1024 项），读多写少，用 RCU 风格的读路径（读取不加锁，修改加进程锁）。
3. **能力派生树（CapTree）**：
   ```rust
   pub struct CapNode {
       obj:      Arc<dyn KernelObject>,
       rights:   Rights,
       badge:    u64,
       expiry:   Option<Instant>,
       parent:   Option<CapNodeId>,
       children: SmallVec<[CapNodeId; 4]>,
       revoked:  AtomicBool,
       scope:    ScopeId,
   }
   ```
   - `handle_dup`：同一 CapNode 的新 handle（共享节点）。
   - `handle_attenuate(h, rights, expiry, badge)`：创建子节点，`rights ⊆ parent.rights`，到期时间不晚于父节点。
   - `handle_revoke(h)`：深度优先标记子树 `revoked = true`，并从各进程 handle 表中摘除；O(子树大小)。
   - handle 查找时检查 `revoked` 与 `expiry`，失效即返回 `Status::BAD_HANDLE`。
4. **Rights 位**：`READ WRITE EXEC MAP DUP TRANSFER SIGNAL WAIT REVOKE INSPECT MANAGE`。每个 syscall 在文档中注明所需权限。

### T1.4 Scope（7 天）

1. 数据结构与 DESIGN.md §2.3 一致；`EffectEntry` 是一个枚举：
   ```rust
   pub enum EffectEntry {
       Object(Arc<dyn KernelObject>),   // 由该 Scope 创建的对象（强引用）
       Handle(ProcessId, HandleValue),  // 分配到某进程的 handle
       Mapping(VmarId, VRange),
       SlotPublish(SlotId),
       Intercept(SlotId, InterceptorId),
       IrqBind(IrqId),
       Child(ScopeId),
   }
   ```
2. **销毁流程**（`scope_dispose(scope, deadline)`）：
   1. 状态 `Active → Disposing`，拒绝新的 effect 登记（返回 `Status::BAD_STATE`）。
   2. 若设置了 disposer，向其 Notification 发 `DISPOSING` 信号，等待对方 `scope_dispose_ack` 或 deadline 到期。
   3. 子 Scope 逆序递归销毁。
   4. 本层 effect 逆序撤销；撤销对象时终止其中的线程、关闭端点、解除映射。
   5. 配额（未使用 + 已释放）归还父 Scope；状态 `Disposed`。
3. **配额**：
   ```rust
   pub struct Quota { kernel_bytes: Limit, objects: Limit, handles: Limit, phys_pages: Limit }
   ```
   子 Scope 创建时从父 Scope 划拨（`scope_create(parent, quota)`），不可超额。
4. **进程退出 = 销毁其 Scope**：`proc_create` 总是创建新 Scope；进程的所有线程、VMAR、handle 都登记在该 Scope 中。
5. **记账可观测**：`scope_info` 返回各类配额的已用 / 上限、effect 数、子 Scope 数。

**ktest / utest**：创建进程 → 进程内分配 1000 个对象与映射 → 销毁 → 断言页帧分配器空闲页数、slab 统计、handle 计数与创建前完全一致。

### T1.5 VMO 与 VMAR（8 天）

1. **VMO**：
   - 页存储：基数树（按页索引），值为 `Frame` 或“未提交”。
   - `Anonymous`：首次访问时分配清零页。
   - `Physical`：包装一段物理区间，只能由持有 `Resource(MMIO)` 的进程创建。
   - `Paged`：M1 只实现“缺页 → 向绑定的 Port 投递 `PagerRequest{vmo, offset, len}` → 等待 `vmo_supply`”的内核侧，M2 由 vfsd 实现 pager。
   - **CoW 克隆**：`vmo_clone(vmo, offset, len, COW)` 创建子 VMO，父子共享页面；写缺页时复制。采用影子对象链（父链），链深超过阈值时合并（collapse），避免查找变慢。
   - 统计：已提交页、共享页、CoW 复制次数。
2. **VMAR**：
   - 每个地址空间的根 VMAR 覆盖用户区，范围由 HAL 给出：aarch64 为 `[0x1000, 1 << 48)`（TTBR0 全部 256 TiB），x86_64 为 `[0x1000, 1 << 47)`（低半区 128 TiB）。
   - 子 VMAR 可嵌套；`vmar_map(vmar, offset|ANY, vmo, vmo_off, len, flags)`；`ANY` 时随机选择位置（用户态 ASLR）。
   - 强制 W^X：`WRITE | EXEC` 同时请求返回 `Status::INVALID_ARGS`。
   - 映射以区间树（`BTreeMap<VAddr, Mapping>`）管理。
3. **用户页表**：TTBR0 指向每进程页表；页表页从该进程 Scope 的 `phys_pages` 配额扣除。
4. **ASID 分配器**：16 位 ASID + 代数（generation），用尽时代数加一并全局 `TLBI VMALLE1IS`（参考 Linux 的 ASID 回收算法）；HAL 层按宽度参数化，供 x86_64 PCID 复用。
5. **缺页处理**：EL0 数据 / 指令中止 → 查 VMAR → 检查权限 → VMO 提交页（或 CoW 复制 / 投递 pager）→ 填 PTE → 返回。无映射或权限不符时向进程的异常 Port 报告。
6. **TLB 维护**：解映射与降权使用 `TLBI VAE1IS`（广播），范围大时用 `ASIDE1IS`。

### T1.6 EL0 与系统调用（6 天）

1. **进入用户态**：设置 `SPSR_EL1 = EL0t`、`ELR_EL1 = 入口`、`SP_EL0 = 用户栈`，`eret`。
2. **陷入**：EL0 同步异常 `EC = 0x15` → syscall；`x8` 为调用号、`x0–x7` 为参数；返回值 `x0` 为 `Status`（0 成功、负数错误），额外返回值放 `x1…`。
3. **分发表**：`axon-abi` 中生成调用号常量，内核用 `match` 分发；每个 syscall 的签名、所需 rights、错误码集合写在 `axon-abi/syscalls.toml`，由构建脚本生成内核分发桩与用户态封装，保证两侧一致。
4. **安全访问用户内存**：
   - 使用 `LDTR/STTR`（以 EL0 权限访问）实现 `copy_from_user` / `copy_to_user`，PAN 保持开启。
   - 访问出错通过异常修复表（fixup table）返回 `Status::INVALID_ADDRESS`，而不是 panic。
   - 用户指针类型 `UserPtr<T>` / `UserSlice<T>`，不能直接解引用。
5. **FP/SIMD**：EL0 启用 FP（`CPACR_EL1.FPEN = 0b11`；`0b01` 只允许 EL1、仍拦截 EL0）。惰性保存：切换到另一线程时把 `CPACR` 设为陷入，首次使用时再保存 / 恢复 `q0–q31`、`FPCR`、`FPSR`。
6. **Status 码**：`OK, INVALID_ARGS, BAD_HANDLE, ACCESS_DENIED, NO_MEMORY, NO_RESOURCES, BAD_STATE, TIMED_OUT, SHOULD_WAIT, PEER_CLOSED, NOT_FOUND, ALREADY_EXISTS, INVALID_ADDRESS, NOT_SUPPORTED, CANCELED, PROTOCOL_MISMATCH`。

### T1.7 进程与线程（5 天）

- `proc_create(parent_scope, quota, name) -> (process, root_vmar, scope)`
- `proc_start(process, thread, entry, sp, arg0, bootstrap_handle)`：把启动握手 handle 放进 `x1`。
- `thread_create(process, name)` / `thread_start(thread, entry, sp, arg0, arg1)` / `thread_exit()`
- `thread_kick(thread)`：本阶段只用于打断阻塞等待（M3 扩展到受限模式）。
- **异常上报**：每个进程可绑定一个异常 Port；未处理异常（非法访问、未定义指令、对齐错误）挂起线程并投递 `ExceptionReport{thread, kind, esr, far, elr}`，由监督者（M2 的 realmd）决定恢复或销毁；无监督者时销毁进程 Scope。
- **线程寄存器读写**：`thread_read_state` / `thread_write_state`（需要 `INSPECT`/`MANAGE` 权限），供调试器与 linuxd 使用。

### T1.8 多核（6 天）

1. **启动从核**：按 DTB `cpus` 节点的 MPIDR，调用 PSCI `CPU_ON(mpidr, entry_pa, context)`；从核入口设置栈、`VBAR_EL1`、MMU（复用内核 TTBR1）、GIC Redistributor、定时器。
2. **每 CPU 数据**：`TPIDR_EL1` 指向 `PerCpu { id, current, runqueue, idle, slab_cache, preempt_count, ... }`。
3. **IPI**：GIC SGI 实现 `Reschedule`、`Kick`（打断受限模式 / 等待）、`Halt`（panic 时停止其他核）。
4. **负载均衡**：空闲核从最忙的核窃取就绪线程；线程可设置 CPU 亲和掩码。
5. **锁规范**：引入 ticket 锁；在 `docs/kernel/locking.md` 记录锁层级（Scope → Process → AddressSpace → VMO → 页表），调试构建下用锁顺序检测（lockdep 简化版）。
6. **panic**：一个核 panic 时向其他核发送 `Halt` IPI，统一输出后停机。

### T1.9 MCS 调度（6 天）

1. **SchedContext**：
   ```rust
   pub struct SchedContext {
       period:      Duration,
       budget:      Duration,
       remaining:   Duration,
       next_refill: Instant,
       priority:    u8,      // 0–255
       bound:       Option<ThreadId>,
   }
   ```
2. 线程必须绑定 SchedContext 才能被调度；没有 SchedContext 的线程是**被动线程**（服务端），只在被调用时借用调用方的 SchedContext 运行。
3. 预算耗尽：线程转为 `Throttled`，在 `next_refill` 恢复；记录节流次数供可观测。
4. **预算捐赠**：`ipc_call` 时调用方的 SchedContext 随调用转移给被动服务端，`reply` 时归还；服务端再向下调用时继续转移（链式捐赠）。
5. **无 tick 定时器**：每核只设置最近的截止时间（时间片到期、预算到期、睡眠到期中最早者）到 `CNTV_CVAL_EL0`。
6. `sched_configure(thread|sc, params)` 需要 `MANAGE` 权限；子 SchedContext 的预算从父 SchedContext 划分（不能凭空创造 CPU 时间）。

### T1.10 Endpoint 同步 IPC（8 天）

1. **系统调用**：
   - `ipc_call(ep_or_slot, msg, handles, timeout) -> (reply_msg, reply_handles)`
   - `ipc_reply_recv(ep, reply_msg, reply_handles) -> (badge, msg, handles)`
   - `ipc_send(ep, msg, handles)`（单向，不等待回复）
2. **消息布局**：`MsgHeader`（DESIGN.md §2.5）+ 数据。≤ 64 字节放寄存器 `x2–x9`，否则放每线程 IPC 缓冲区（4 KiB，创建线程时映射到用户空间固定位置）。
3. **Reply 对象**：每次 call 隐式创建一次性 reply 能力，服务端只能回复一次；调用方超时 / 被打断时 reply 失效，服务端回复返回 `Status::CANCELED`。
4. **handle 传递**：消息中的 handle 从发送方表中移除，插入接收方表；要求 `TRANSFER` 权限；接收方表满时整条消息失败且回滚。
5. **快速路径**（条件全部满足时走汇编优化路径）：
   - 消息 ≤ 64 字节、无 handle
   - 接收方已在 `reply_recv` 中等待，且位于同一 CPU
   - 目标未设置截获链（或直接 Endpoint）
   - 满足时直接切换寄存器上下文与地址空间，不进入调度器
6. **对端关闭**：Endpoint 最后一个服务端 handle 关闭时，等待中的调用方收到 `PEER_CLOSED`。
7. **基准**：`ping/pong` 测 10 万次往返，用 `CNTVCT_EL0` 计时，记录快速路径与慢速路径的基线（目标 < 500 ns，M1 先记录、M6 优化）。

### T1.11 Notification、Port、futex（5 天）

- **Notification**：64 位信号字；`notify_signal(n, bits)` 原子或；`port_bind` 后有信号时投递包。
- **Port**：
  ```rust
  pub struct PortPacket { key: u64, kind: PacketKind, signals: u64, data: [u64; 4] }
  // PacketKind: Signal | Irq | PeerClosed | PageRequest | Exception | Timer | User
  ```
  - `port_bind(port, obj, signals, key, ONCE|PERSISTENT)`；`port_wait(port, deadline) -> PortPacket`。
  - 队列长度受 Scope 配额限制，溢出时对同一 key 合并信号而不是丢弃。
- **futex**：以 `(VMO koid, offset)` 为键（共享内存上的 futex 跨进程有效），哈希桶 + 等待队列；`futex_wait(addr, expected, deadline)`、`futex_wake(addr, count)`；支持 `requeue`（M3 的 glibc 需要）。

### T1.12 Slot（7 天）

1. **系统调用**：
   - `slot_create(scope, key, protocol_id) -> slot`
   - `slot_rebind(slot, provider_endpoint)`：提供方首次绑定或替换
   - `slot_intercept(slot, interceptor_endpoint, position) -> interceptor_id`
   - `slot_detach(slot, interceptor_id)`
2. **调用路由**：客户端对 Slot 执行 `ipc_call`，内核选择链头（第一个截获者或提供方）。截获者收到的消息附带一个一次性的 **next 能力**（指向链中下一跳）；截获者对 next 执行 `ipc_call` 即转发，执行 `ipc_reply` 即短路。
3. **在途调用跟踪**：每次调用记录 `(slot generation, 链位置)`；换绑后在途调用继续使用旧链，新调用使用新链；旧提供方完成全部在途调用后才真正解除。
4. **PeerChanged**：换绑时 Slot 置 `PEER_CHANGED` 信号，客户端可通过 Port 观察（也可忽略）。
5. **协议校验**：`slot_rebind` / `slot_intercept` 时对 Endpoint 的协议标记（`endpoint_create` 时声明 `protocol_id`）与 Slot 比较，不匹配返回 `PROTOCOL_MISMATCH`。
6. **快速路径**：链为空时，Slot 调用复用 Endpoint 快速路径，额外开销仅一次指针解引用。
7. **Scope 集成**：Slot 发布与截获都登记为 effect；截获者所在 Scope 被销毁时自动从链上摘除。

**utest**：客户端循环调用 Slot；运行中换绑到新提供方，客户端无错误；插入“计数截获者”验证所有调用经过；插入“短路截获者”验证提供方未收到调用；销毁截获者进程后链自动恢复。

### T1.13 Channel（4 天）

- `chan_create(scope, entries, entry_size) -> (chan_a, chan_b)`：内核分配一个 VMO，布局为
  ```
  [Header: sq_head | sq_tail | cq_head | cq_tail（各独占一个 cache line）][SQ 条目…][CQ 条目…]
  ```
  双方各自映射；另配两个 Notification 作门铃。
- 环操作完全在用户态（`axon-rt::channel` 提供 SPSC 无锁实现，使用 acquire/release 原子）；内核只负责创建、映射、门铃与对端关闭通知。
- 条目内可引用共享缓冲区（另一个 VMO）的偏移，实现零拷贝。

### T1.14 bootfs、ELF 加载与 init（5 天）

1. **bootfs 格式**（xtask 打包，作为 Limine 模块加载）：
   ```
   Header { magic: "AXBOOTFS", version, entry_count, dir_offset }
   Dir    [ { name_off, name_len, data_off, data_len, sha256 } ... ]
   Data   （每个文件 4 KiB 对齐，可直接映射为 VMO）
   ```
2. **ELF 加载器**（内核内，仅用于 init）：静态 ELF64、`PT_LOAD` 段按权限映射、零填充 `.bss`、拒绝 `PT_INTERP`。M2 起其他进程由用户态加载器负责（`axon-rt::loader`），内核只加载 init。
3. **启动握手**：内核创建 init 进程与一个 bootstrap Endpoint，向其中写入启动消息：
   | handle | 说明 |
   |---|---|
   | 根 Scope | 剩余全部配额 |
   | 根 Resource | MMIO / IRQ / DMA 的根权限 |
   | bootfs VMO | 只读 |
   | debuglog | 内核日志写入能力 |
   | 根 SchedContext | 全部 CPU 时间 |
   | 自身 Process / root VMAR / Thread | |
   以及参数：内核命令行、CPU 数、内存总量。
4. M1 的 init：解析握手 → 从 bootfs 加载 `utest-runner` → 运行全部用户态测试 → 输出结果 → PSCI 关机。

### T1.15 用户态库（5 天）

- **自定义目标** `targets/aarch64-unknown-axon.json`：基于 `aarch64-unknown-none`，`os = "axon"`，启用 FP/SIMD，静态链接，`panic-strategy = abort`；使用 `-Z build-std=core,alloc`。
- **axon-abi**：内核与用户态共享的类型（`MsgHeader`、`PortPacket`、`Status`、`Rights`、syscall 编号），`#![no_std]`，无依赖。
- **axon-sys**：每个 syscall 一个 `unsafe fn` 原始封装（内联汇编 `svc #0`），外加安全的 `Handle` 新类型（`Drop` 时关闭）。
- **axon-rt**：`_start`（读取握手 → 初始化堆 → 调用 `main`）、全局分配器（基于 `vmar_map` 匿名 VMO 的简单分配器）、`println!`（写 debuglog）、panic handler、`Channel` SPSC 实现、用户态 ELF 加载器。

### T1.16 验证与 fuzz（贯穿，约 5 天）

- **Kani**（在 `axon-object` 上，宿主机运行）证明：
  1. `attenuate` 得到的 rights 永远是父节点的子集；
  2. `revoke` 之后子树中任何节点都不可再被查找成功；
  3. `scope_dispose` 后，任何 effect 都不再引用该 Scope；配额守恒（父 = 子已用 + 子剩余 + 父自身）；
  4. handle 代数机制下，关闭后的旧 handle 值不会命中新对象。
- **syscall fuzz**：用户态 `fuzz` 进程使用确定性随机数生成合法 / 非法参数组合，持续调用全部 syscall；要求内核不 panic、不泄漏（每 1 万次检查 Scope 统计）。CI 跑 10 分钟，夜间跑 1 小时。

---

## 4. 测试计划

| 类型 | 内容 |
|---|---|
| 宿主机单元 + Kani | `axon-object`（handle、CapTree、Scope、Quota）、`axon-vm` 的纯逻辑部分（区间树、CoW 链） |
| ktest | ASID 回收、TLB 维护、IPI、SchedContext 节流、futex |
| utest（用户态） | 进程生命周期、VMO/VMAR、CoW、IPC（快 / 慢路径、handle 传递、超时、对端关闭）、Slot（换绑、截获、短路、自动摘除）、Channel 吞吐、Scope 回收 |
| 基准 | IPC 往返、Slot 调用额外开销、缺页延迟、上下文切换 |
| fuzz | syscall fuzz（CI 10 分钟 / 夜间 1 小时） |

---

## 5. 验收标准

- [ ] init 作为第一个 EL0 进程启动，并加载、运行 `utest-runner`
- [ ] ping-pong IPC 正确；快速路径命中率在基准中 > 95%，往返延迟有基线数据
- [ ] Slot 换绑期间客户端零错误；截获链透传、改写、短路均可用
- [ ] 创建 → 大量分配 → `scope_dispose` 后，页帧、slab、handle 统计与创建前一致
- [ ] 4 核启动，线程在多核间迁移，负载均衡生效
- [ ] SchedContext 预算限制生效（限 20% 的死循环线程实测 CPU 占用 20% ± 2%）；预算捐赠生效
- [ ] Kani 四条不变式通过；syscall fuzz 1 小时无 panic、无泄漏
- [ ] 内核核心 crate（`object`、`vm`、`ipc`、`slot`、`sched`）不含 `cfg(target_arch)`

---

## 6. 风险

| 风险 | 对策 |
|---|---|
| 能力撤销与并发查找的竞态 | `revoked` 原子标记 + 查找时检查；从 handle 表摘除在进程锁下进行；Kani 建模 |
| CoW 影子链过深导致缺页变慢 | 链深阈值触发合并；基准监控 |
| 多核锁顺序死锁 | 锁层级文档 + 调试构建锁顺序检测 |
| 快速路径汇编错误难以排查 | 快速路径可通过内核参数关闭；utest 在“强制慢速路径”模式下各跑一遍，结果必须一致 |
| syscall ABI 两侧不一致 | `syscalls.toml` 单一来源生成两侧代码 |

---

## 7. 移交给 M2 的内容

- 完整的 syscall 集（DESIGN.md §2.9，除 `restricted_enter`）
- `axon-abi` / `axon-sys` / `axon-rt` 基础库，用户态 ELF 加载器
- init 与启动握手协议
- 待办：pager 协议（vfsd 实现）、DMA 内存 syscall、异步执行器、AXI
