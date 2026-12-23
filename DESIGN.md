# Axon 设计文档 v0.1

> Rust 编写的能力（capability）微内核：一切皆插件、Agent 友好、兼容 Linux 用户态 ABI。
> 插件化思想参考 dsh（Cordis），接口与实现完全自有。
> **体系结构优先级：aarch64 → x86_64 → riscv64。**

---

## 0. 目标与非目标

**目标**

1. **微内核**：内核只做隔离与通信；驱动、文件系统、网络、Linux 兼容全部在用户态。
2. **一切皆插件**：所有系统能力都是可热加载、热替换、可截获的插件，依赖声明式组合，卸载自动逆序清理。
3. **Agent 友好**：全系统可内省、接口自描述、权限最小化、配额精确、操作可审批 / 回滚 / 重放。
4. **兼容 Linux**：零修改运行 Linux ELF（先 aarch64 ABI，后 x86_64 ABI；先静态、后动态、最终 OCI 镜像）。

**非目标**

- 不兼容 Linux 内核模块与驱动；硬件以 virtio 为主，真机驱动逐步补齐。
- 不追求 POSIX 原生化：原生接口是 AXI 协议，POSIX 语义只在 Linux 兼容层。
- 早期不做实时性与全面形式化验证，只对核心数据结构做局部验证。

---

## 1. 总体架构

```
┌───────────────────────────────────── 用户态 ─────────────────────────────────────┐
│  Linux 程序 (ELF)          原生程序 / 插件 (Rust, WASM)          Agent 会话 (MCP)     │
│        │ syscall                     │ AXI 调用                         │          │
│  ┌─────▼──────┐  ┌────────┐  ┌──────────┐  ┌────────┐  ┌──────────┐  ┌─────────┐   │
│  │  linuxd    │  │  vfsd  │  │   netd   │  │ devmgr │  │  agentd  │  │ policyd │   │
│  │ (Linux人格) │  │ + fs插件│  │          │  │ + 驱动  │  │ (MCP网关) │  │(审批/策略)│   │
│  └─────┬──────┘  └───┬────┘  └────┬─────┘  └───┬────┘  └────┬─────┘  └────┬────┘   │
│        └─────────────┴──── Slot / 截获链 ─────────┴────────────┴─────────────┘        │
│   realmd（插件编排：Realm 树 / 依赖 / 生命周期 / 补丁层）   journald   traced   pager     │
└────────────────────────────────────────┬─────────────────────────────────────────┘
                     handle / IPC / Channel / VMO / Notification / Irq
┌────────────────────────────────────────▼─────────────────────────────────────────┐
│ 内核：Scope·能力 │ Slot 路由 │ 线程·MCS 调度 │ VMAR/VMO │ IPC │ futex │ IRQ │ 时钟      │
├──────────────────────────── HAL（unsafe 集中于此）─────────────────────────────────┤
│      aarch64（首要）       │       x86_64（第二）       │      riscv64（后续）        │
└──────────────────────────────────────────────────────────────────────────────────┘
```

**设计原则**

- **机制在内核，策略在用户态**。内核不认识“文件”“套接字”“用户”。
- **无环境权限**（no ambient authority）：进程能做什么完全取决于它持有的 handle。
- **一切注册可逆**：每个 handle、映射、服务发布、截获都归属某个 Scope，销毁即逆序清理。
- **一切接口自描述**：所有服务接口用 AXI 描述，运行时可反射。
- **体系结构无关**：内核核心逻辑不含任何架构代码，全部经由 HAL trait（§3）。

---

## 2. 内核

### 2.1 内核对象

| 对象 | 说明 |
|---|---|
| `Scope` | 副作用域与资源记账单元；其下创建的对象 / handle / 映射都登记为 effect，带配额 |
| `Process` | 地址空间 + handle 表，带 ABI 人格（`Native` / `Linux`） |
| `Thread` | 执行实体，可进入受限模式（restricted mode） |
| `Vmar` | 地址空间区域（可嵌套，带权限） |
| `Vmo` | 内存对象：匿名 / 物理（MMIO）/ pager 提供；支持 CoW 克隆 |
| `Endpoint` | 同步 IPC 端点（call / reply） |
| `Slot` | 可热换绑的服务引用，带截获链 |
| `Channel` | 共享内存环形队列（异步、大吞吐） |
| `Notification` | 64 位信号集，事件与门铃 |
| `Port` | 多路事件等待（绑定 Notification、Irq、对端关闭、缺页） |
| `Irq` | 硬件中断，交给用户态驱动 |
| `Resource` | MMIO 区间 / I/O 端口 / DMA 根权限 |
| `SchedContext` | CPU 预算（周期 + 配额），参考 seL4 MCS |

### 2.2 能力（handle）

```rust
pub struct Handle {
    obj:    Arc<dyn KernelObject>,
    rights: Rights,            // READ WRITE EXEC MAP DUP TRANSFER SIGNAL REVOKE ...
    badge:  u64,               // 服务端识别调用者
    expiry: Option<Instant>,   // 到期自动失效
    origin: CapId,             // 派生树父节点，用于级联撤销
    scope:  ScopeId,           // 所属 effect 域
}
```

- `handle_attenuate`：只能削减 rights、追加到期时间、改 badge，永远不能放大。
- `handle_revoke`：撤销整棵派生子树，O(子树大小)；对象在最后引用消失时异步回收。
- 传递：IPC 消息中以 move 语义转移；需要共享则先 `dup`。

### 2.3 Scope：内核级可逆副作用（核心原语）

```rust
pub struct Scope {
    parent:   Option<ScopeId>,
    children: Vec<ScopeId>,
    effects:  Vec<EffectEntry>,     // 按创建顺序登记
    quota:    Quota,                // 内核内存 / 对象数 / handle 数 / 物理页
    disposer: Option<Notification>, // 用户态异步清理钩子
    state:    ScopeState,           // Active | Disposing | Disposed
}
```

- **所有资源必须挂在 Scope 上**：创建对象 / handle 时指定 Scope（默认调用线程的当前 Scope），内核内存从其配额扣除，防止通过大量创建内核对象拖垮系统。
- **`scope_dispose(scope, deadline)`**：
  1. 通过 Notification 通知用户态 disposer，在 deadline 内完成异步清理（如刷盘）；
  2. 子 Scope 逆序、深度优先销毁；
  3. 本层 effect 逆序撤销：截获登记 → Slot 发布 → 映射 → handle → 对象；
  4. 配额归还父 Scope。
- **统一语义**：进程退出、插件卸载、Agent 会话结束、Linux `exit_group` 都是同一条路径。

### 2.4 Slot：服务接缝的内核载体（核心原语）

```rust
pub struct Slot {
    key:        ServiceKey,         // "fs"、"net.socket"、"dev.blk.0" ……
    protocol:   ProtocolId,         // AXI 协议名 + 主版本哈希
    chain:      Vec<Cap<Endpoint>>, // [截获者0, 截获者1, ..., 提供方]
    generation: u64,                // 每次换绑 +1
}
```

- **客户端持有 Slot 而不是提供方 Endpoint**，因此提供方可以在客户端不知情的情况下替换。
- **`slot_rebind`**：原子替换提供方；在途调用在旧提供方完成，新调用走新提供方；客户端收到 `PeerChanged` 事件。
- **截获链**：调用从链头开始；每个截获者收到 `(msg, next)`，可透传、改写后转发、直接回复（短路）、在 `next` 返回后做后处理。
- **快速路径**：链为空时 Slot 只是一次指针解引用。
- **类型检查**：绑定或插入截获者时内核校验 `ProtocolId`。

### 2.5 IPC

**同步 IPC（控制面）**

```rust
#[repr(C)]
pub struct MsgHeader {
    protocol: u32,   // 协议 ID 低 32 位，快速校验
    method:   u16,
    flags:    u16,   // ONEWAY | HAS_HANDLES | ...
    len:      u32,   // 数据字节数
    handles:  u8,    // 附带 handle 数（≤ 64）
}
```

- **寄存器快速路径**：≤ 64 字节的载荷直接经寄存器传递（aarch64：`x2`–`x9`；x86_64：8 个通用寄存器），更大的消息走每线程 4 KiB IPC 缓冲区。
- 原语：`ipc_call`（发送并等待回复）、`ipc_reply_recv`（回复上一条并接收下一条，服务端循环只需一个 syscall）。
- **直接切换**：调用方阻塞、服务端就绪时，在同一核上直接切换，不经过调度器。
- **预算捐赠**：被动服务端没有自己的 SchedContext，执行时消耗调用方预算——服务端为 Agent 干的活也算在 Agent 账上。

**Channel（数据面）**

- 一个 VMO 内放 SQ / CQ 两个 SPSC 环 + Notification 门铃，语义类似 io_uring。
- 批量提交、批量完成；块设备、网络、大文件读写都走这里，不经过截获链。

### 2.6 内存管理

- **物理内存**：伙伴分配器 + 每 CPU 页缓存；内核对象用 slab。
- **VMO 类型**：
  - `Anonymous`：按需清零；
  - `Physical`：MMIO / DMA，需要 `Resource` 能力；
  - `Paged`：缺页时内核投递到 pager 的 Port，用户态 pager 用 `vmo_supply` 填页（文件 mmap 的基础）。
- **`vmo_clone(CoW)`**：fork、进程快照、事务的基础。
- **地址空间布局**（48 位 VA，4 KiB 页）：
  - aarch64：内核在 `TTBR1_EL1`（高半区），用户在 `TTBR0_EL1`（低半区），16 位 ASID；
  - x86_64：内核在高半区，PML4 共享内核项，PCID 标记。
- **加固**：W^X、KASLR、内核栈保护页；aarch64 启用 PAN、PXN/UXN、BTI、PAC（MTE 可选）；x86_64 启用 SMEP/SMAP、NX。

### 2.7 调度

- 每 CPU 运行队列、256 级优先级、空闲窃取。
- 线程必须绑定 `SchedContext{period, budget}` 才能运行；预算耗尽即被节流到下个周期。
- 同优先级时间片轮转；后续增加 EDF 类用于实时场景。

### 2.8 中断、时钟、futex

- **中断**：`Irq` 绑定到 Port，驱动处理后 `irq_ack`。aarch64 用 GICv3（GICv2 作兼容回退，用于树莓派等），MSI 走 ITS；x86_64 用 x2APIC / IOAPIC，MSI/MSI-X 由 devmgr 分配。
- **时钟**：单调时钟 + 墙上时钟；定时器以事件形式投递到 Port。aarch64 用 ARM Generic Timer（`CNTV`），vDSO 直接读 `CNTVCT_EL0`；x86_64 用 TSC-deadline / HPET，vDSO 读 TSC。
- **futex**：以 (VMO, offset) 为键的内核等待队列，原生程序与 Linux 兼容层共用。

### 2.9 系统调用表（约 36 个）

| 类别 | 调用 |
|---|---|
| handle | `handle_dup` `handle_attenuate` `handle_close` `handle_revoke` `handle_info` |
| Scope | `scope_create` `scope_dispose` `scope_info` `scope_set_disposer` |
| 内存 | `vmo_create` `vmo_read` `vmo_write` `vmo_clone` `vmo_supply` `vmar_map` `vmar_unmap` `vmar_protect` |
| 进程 / 线程 | `proc_create` `proc_start` `thread_create` `thread_start` `thread_exit` `thread_kick` `restricted_enter` |
| IPC | `ipc_call` `ipc_reply_recv` `ipc_send` `chan_create` |
| Slot | `slot_create` `slot_rebind` `slot_intercept` `slot_detach` |
| 事件 | `notify_signal` `port_wait` `port_bind` `futex_wait` `futex_wake` |
| 硬件 | `irq_bind` `irq_ack` |
| 调度 / 其他 | `sched_configure` `clock_get` `obj_info` `debug_log` |

**各阶段补充的 syscall**（细节见对应路线图文档）

| 阶段 | syscall |
|---|---|
| M1 | `endpoint_create`（带协议标记）、`scope_dispose_ack`、`thread_read_state` / `thread_write_state` |
| M2 | `ipc_call_async` / `ipc_take_reply`、`ipc_defer_reply` / `ipc_finish_reply`、`port_unbind`、`notify_take`、`slot_protocol`（INSPECT 查询 Slot 创建时的完整 64 位协议 ID，IPC 头仍使用低 32 位）、`vmo_create_contiguous`、`vmo_pin` / `vmo_unpin`、`pager_create`、`vmo_create_paged`、`vmo_fail` |
| M4 | `irq_create_msi` |
| M5 | `trace_enable` / `trace_disable` |
| M6 | `thread_debug`、`iommu_domain_create` / `iommu_map`、`vcpu_create` / `vcpu_run` / `guest_map` |

**调用约定**

| 架构 | 陷入指令 | 调用号 | 参数 | 返回 |
|---|---|---|---|---|
| aarch64 | `svc #0` | `x8` | `x0`–`x7`（IPC 载荷 `x2`–`x9`） | `x0`（状态）、`x1`… |
| x86_64 | `syscall` | `rax` | `rdi rsi rdx r10 r8 r9` + 扩展寄存器 | `rax` |

原生进程与 Linux 进程使用同一条陷入指令；内核依据线程当前是否处于受限模式（§7.1）决定分发给原生 syscall 表还是返回 linuxd。

### 2.10 内核代码安全规约

- 只有 `hal`（体系结构相关）和 `kmem`（页表、分配器）允许 `unsafe`，其余 crate 一律 `#![forbid(unsafe_code)]`。
- Scope、能力派生树、Slot 路由用 Kani 做有界模型检查。
- 内核规模目标 ≤ 2 万行 Rust（不含 HAL）。

---

## 3. HAL：体系结构抽象

内核核心（`object`、`ipc`、`slot`、`sched`、`vm`）只依赖以下 trait，各架构在 `kernel/hal/<arch>/` 中实现。第二个架构（x86_64）移植时只新增 HAL 实现，不改核心代码——这是 HAL 设计的验收标准。

```rust
pub trait Arch {
    type Context: ThreadContext;      // 寄存器上下文（含 FP/SIMD，惰性保存）
    type PageTable: PageTable;        // 页表操作、ASID/PCID
    type IrqChip: IrqController;      // GIC / APIC
    type Timer: ArchTimer;            // Generic Timer / TSC-deadline

    fn early_init(boot: &BootInfo);   // 异常向量、MMU、串口
    fn cpu_id() -> CpuId;
    fn start_secondary(cpu: CpuId, entry: fn() -> !); // PSCI CPU_ON / INIT-SIPI
    fn enter_user(ctx: &mut Self::Context) -> TrapReason; // 进入 EL0 / Ring3，陷入时返回原因
    fn idle();                        // WFI / HLT
}

pub enum TrapReason {
    Syscall,
    PageFault { addr: VAddr, access: Access },
    Irq(IrqNum),
    Exception(ArchException),
}
```

| 能力 | aarch64（首要） | x86_64（第二） | riscv64（后续） |
|---|---|---|---|
| 内核特权级 | EL1（EL2 预留给将来的驱动虚拟机） | Ring 0 | S-mode |
| 引导 | Limine（UEFI）；QEMU `virt` + edk2 | Limine（UEFI / BIOS） | Limine / OpenSBI |
| 异常入口 | `VBAR_EL1` 向量表 | IDT + `SYSCALL/SYSRET` | `stvec` |
| 页表 | TTBR0/TTBR1 分离，4 KiB granule，ASID | 4 级页表，PCID | Sv48，ASID |
| 中断控制器 | GICv3（ITS）/ GICv2 回退 | x2APIC + IOAPIC | PLIC / AIA |
| 定时器 | Generic Timer（CNTV） | TSC-deadline / HPET | SBI timer / Sstc |
| SMP 启动 | PSCI `CPU_ON` | INIT-SIPI（Limine MP） | SBI HSM |
| 设备发现 | 设备树（ACPI 后续） | ACPI | 设备树 |
| 串口 | PL011 | 16550 | ns16550a |
| virtio 传输 | virtio-mmio，再 virtio-pci（ECAM） | virtio-pci | virtio-mmio |
| 加固 | PAN、PXN/UXN、BTI、PAC、MTE（可选） | SMEP、SMAP、NX、UMIP | — |

**为什么先做 aarch64**

- 开发机（Apple Silicon）上 QEMU 可用 `-accel hvf` 近原生速度运行，调试迭代快。
- ARM 的 TTBR0/TTBR1 分离 + ASID 让地址空间切换和受限模式实现更简单。
- Linux aarch64 ABI 基于 asm-generic 调用表，没有 `open`/`fork`/`select` 等遗留调用，兼容层起步更轻。

---

## 4. 启动流程

```
UEFI ─► Limine ─► kernel_main（EL1 / Ring 0）
  1. HAL 早期初始化：异常向量、MMU、串口（PL011 / 16550）
  2. 物理内存与堆；解析设备树（aarch64）/ ACPI（x86_64）
  3. 中断控制器与定时器；唤醒其他核（PSCI / INIT-SIPI）
  4. 解析 bootfs（initrd 中的内容寻址包）
  5. 创建根 Scope 与根 Realm，将全部物理内存、IRQ、MMIO 的 Resource 交给 realmd
  6. 启动 realmd ──► 加载 bootfs 中 profile "boot"
        devmgr → 驱动 → vfsd（挂载根文件系统）→ journald
  7. realmd 切换到完整 profile（如 "desktop" / "server"），回放 journal 中的补丁
```

开发运行命令（aarch64）：

```bash
qemu-system-aarch64 -machine virt,gic-version=3 -cpu host -accel hvf \
  -smp 4 -m 2G -bios edk2-aarch64-code.fd \
  -drive if=none,id=disk,file=axon.img,format=raw -device virtio-blk-device,drive=disk \
  -netdev user,id=net -device virtio-net-device,netdev=net \
  -serial mon:stdio -nographic
```

---

## 5. 插件框架（系统的骨架）

### 5.1 核心概念

| 概念 | 含义 |
|---|---|
| **Realm** | 插件运行的上下文树；每个 Realm 有自己的服务表（键 → Slot）和 Scope |
| **插件（Plugin）** | 功能单元：声明 inject（依赖）、provide（提供）、intercept（截获）、配置 schema |
| **实例（Instance）** | 插件在某个 Realm 中的一次加载，对应一个子 Scope |
| **接缝（Seam）** | AXI 协议 + Slot + 可替换的提供方 / 使用方 |
| **Profile / Bundle** | 分层组合（§5.6） |

### 5.2 插件清单

```toml
[plugin]
name    = "netd"
version = "0.3.0"
form    = "process"                 # process | wasm | colocated
binary  = "bin/netd"

[inject]
"dev.net"   = "axon.dev.NetDevice@1"
"telemetry" = { protocol = "axon.telemetry.Sink@1", optional = true }

[provide]
"net.socket"    = "axon.net.Socket@1"
"net.interface" = "axon.net.Interface@1"

[intercept]                         # 声明可以插入哪些接缝的截获链（是否插入由补丁层决定）
"fs" = { protocol = "axon.fs.Node@1" }

[resources]
memory  = "64MiB"
cpu     = { period_ms = 10, budget_ms = 3 }
handles = 4096

[config]
schema = "axi/netd.axi#Config"

[lifecycle]
restart = { policy = "on-failure", backoff = "exp(100ms, 30s)" }
handoff = true                      # 支持热升级时迁移状态
```

### 5.3 插件三种形态

| 形态 | 隔离 | 开销 | 适用 |
|---|---|---|---|
| `process` | 独立地址空间 | 每次调用一次 IPC | 驱动、文件系统、网络等主力服务（默认） |
| `wasm` | WASM 沙箱，运行在宿主进程内 | 函数调用级 | 截获者、策略、过滤规则等轻量逻辑 |
| `colocated` | 与宿主同一地址空间 | 零开销 | 仅限受信任的内部模块（如 linuxd 子插件） |

三种形态使用同一套 Rust API，只是部署方式不同。

### 5.4 Rust 插件 API

```rust
#[plugin(name = "netd", inject = ["dev.net", "?telemetry"])]
pub struct NetPlugin;

impl Plugin for NetPlugin {
    type Config = NetConfig;                       // 由 AXI 生成，带 schema

    async fn apply(ctx: &Ctx, cfg: NetConfig) -> Result<()> {
        let dev   = ctx.get::<dyn NetDevice>("dev.net")?;
        let stack = Stack::new(dev, &cfg);

        ctx.provide::<dyn Socket>("net.socket", stack.clone())?;        // effect：发布 Slot
        ctx.on("net/link-up", Mode::Emit, on_link)?;                    // effect：订阅事件
        ctx.effect(move || async move { stack.shutdown().await })?;     // effect：自定义清理
        Ok(())
    }
}
// 卸载时以上三项按逆序自动撤销，插件无需编写清理代码。
```

### 5.5 realmd：生命周期与依赖

```
            inject 满足                 apply 成功
Pending ─────────────► Loading ─────────────► Active
   ▲                      │ 失败                  │ 依赖被移除 / 卸载 / 配置变更
   │                      ▼                      ▼
   └── 按退避策略重试 ── Failed           Disposing ──► Disposed
```

- **依赖解析**：实例依赖构成 DAG，按拓扑序加载，环直接报错。可选依赖（`?key`）缺失时照常加载，出现后触发 `ctx.on("service/added")`。
- **换绑 ≠ 移除（防级联重载风暴）**：
  - 提供方**换绑**（升级 / 替换）时 Slot 不变，依赖方**不重载**；
  - 只有服务被**移除**时，依赖方才级联卸载。
- **热升级**：在影子 Scope 启动新实例 → `Handoff.export()` 导出旧状态到 VMO → 新实例 `import` → `slot_rebind` → 销毁旧 Scope。
- **崩溃**：内核销毁崩溃实例的 Scope 回收全部资源，realmd 按重启策略决定是否拉起。

### 5.6 分层组合与补丁

```
profile（如 "server"）
  └─ bundles: [base, storage, net, linux, agent]   ← 每个 bundle 自带 realm.patch.yml
       → /etc/axon/realm.patch.yml                 ← 主机层
       → journal 中累积的运行时补丁                 ← 运行时层
       → 启动参数 --patch                          ← 临时层
```

补丁操作只有五种：`add`、`remove`、`replace`、`intercept`、`set`。

```yaml
- add:       { key: net, plugin: "@axon/netd", config: { mtu: 1500 } }
- replace:   { key: net, plugin: "@axon/netd-quic" }
- intercept: { key: fs,  plugin: "@axon/fs-audit", position: first }
- set:       { key: net, config: { mtu: 9000 } }
- remove:    { key: telemetry }
```

应用补丁：计算新旧组合树差异得到最小变更集，只对受影响子树执行“销毁 → 重新 apply”；每次应用都写入 journal，可回滚。

### 5.7 事件系统（`axon-events`）

截获链管**对接缝的调用路径**；事件管**广播的事实与钩子**。

| 模式 | 语义 |
|---|---|
| `emit` | 发出即走，不等待 |
| `waterfall` | 中间件链，可改写 / 短路 |
| `parallel` | 并发分发，等待全部完成 |
| `serial` | 按订阅顺序依次执行 |
| `bail` | 遇到第一个非空返回即停止 |

事件命名 `领域/名称`，如 `proc/spawn`、`fs/mounted`、`net/link-up`、`linux/syscall`、`agent/tool-call`。标记为 `durable` 的事件写入 journal。

---

## 6. AXI：接口定义语言

```idl
package axon.fs @1;

/// 文件系统节点
protocol Node {
    /// 读取内容
    @effect(read) @idempotent
    read(offset: u64, len: u32) -> Result<bytes, FsError>;

    @effect(write)
    write(offset: u64, data: bytes) -> Result<u32, FsError>;

    @effect(destructive) @requires_approval
    unlink(name: string) -> Result<(), FsError>;

    /// 大块数据走 Channel
    open_stream(mode: StreamMode) -> Result<channel<IoOp, IoDone>, FsError>;
}

enum FsError { NotFound, PermissionDenied, NoSpace, Io { code: u32 } }
```

- **类型**：基本类型、`struct`、带数据的 `enum`、`bytes`、`string`、`vec`、`option`、`handle<T>`、`channel<A,B>`、`slot<Protocol>`。
- **版本**：`@主版本`；同一主版本内只允许追加字段与方法，破坏兼容必须升主版本。
- **注解**：`@effect(read|write|destructive)`、`@idempotent`、`@requires_approval`、`@cost(...)`、`@deprecated`——同时供系统与 Agent 使用。
- **`axi-gen` 生成物**：Rust 客户端 / 服务端桩、运行时 schema（可反射）、JSON Schema、MCP 工具描述、文档。
- **运行时反射**：对任意 Slot 调用 `describe()` 得到完整 schema。

---

## 7. Linux 兼容层（linuxd）

### 7.1 受限模式（restricted mode）

```
一个用户态地址空间的布局：
┌──────────────────────────────┐ 用户空间顶部
│  linuxd 区（512 GiB）          │ ← 受限模式下不可见；占用户空间最高的一个顶级页表项
├──────────────────────────────┤
│  Linux 进程区                 │ ← Linux 程序只看得到这一段
└──────────────────────────────┘ 0
```

- 每个 Linux 线程 = 一个 Axon 线程，持有两套寄存器上下文：普通态（linuxd）与受限态（Linux 程序）。
- `restricted_enter` 切换到受限态，同时切换到**只映射 Linux 区**的页表根：
  - aarch64：切换 `TTBR0_EL1` 到受限页表，使用独立 ASID，不需要刷 TLB；
  - x86_64：切换 CR3，使用独立 PCID。
- Linux 程序执行 `svc #0` / `syscall`、缺页或异常时，内核保存受限态寄存器并**直接返回 linuxd 的处理函数**——一次模式切换，不是进程切换。
- 信号投递与线程打断用 `thread_kick`：强制受限态线程退回 linuxd。

### 7.2 Linux ABI 支持顺序

| 顺序 | ABI | 说明 |
|---|---|---|
| 1 | **aarch64 Linux** | asm-generic 调用表（`openat`、`clone`，无 `open`/`fork`），TLS 用 `TPIDR_EL0`，vDSO 提供 `clock_gettime` 等 |
| 2 | **x86_64 Linux** | 额外实现遗留调用（`open`、`fork`、`select`、`arch_prctl` 等），TLS 用 FS base |
| — | 32 位 ABI | 不支持（arm32 / i386） |

两个 ABI 共用全部子插件，只是 `linux.abi.<arch>` 提供各自的调用号表、信号帧布局、`ucontext` 与 auxv。

### 7.3 linuxd 子插件（colocated 形态）

| 子插件 | 内容 |
|---|---|
| `linux.abi.aarch64` / `linux.abi.x86_64` | 调用号分发表、信号帧、`ucontext`、auxv、vDSO 镜像 |
| `linux.core` | 进程树、线程、fd 表、`clone`/`fork`（CoW VMO 克隆）、`execve`（ELF 加载器 + vDSO） |
| `linux.mm` | `mmap`/`mprotect`/`brk`，直接映射为 VMAR / VMO 操作 |
| `linux.fs` | inject `fs` 接缝；路径解析、权限模拟、pipe、inotify |
| `linux.net` | inject `net.socket` 接缝；socket、unix socket、netlink 子集 |
| `linux.sync` | futex（复用内核 futex）、eventfd、epoll、poll / select、timerfd |
| `linux.signal` | 信号屏蔽、处理函数、`sigaltstack`、实时信号 |
| `linux.procfs` / `linux.sysfs` | 动态合成；条目由各子插件以 effect 形式贡献 |
| `linux.ns` | mount ns → Realm 命名空间；net ns → 独立 `net` Slot；pid ns 由 linuxd 管理 |
| `linux.ptrace` | 可选，后期 |

- **syscall 钩子**：每次 syscall 触发 `linux/syscall` waterfall 事件（无订阅者时走快速路径），可对任意 Linux 程序做审计、改写、沙箱——效果类似 seccomp，写法是普通插件。
- **uid / gid**：只在 linuxd 内模拟以维持兼容；真实权限永远来自能力。

### 7.4 兼容性分级

| 级别 | 验收标准 |
|---|---|
| L1 | aarch64 静态 busybox 起 shell，常用命令可用 |
| L2 | musl 静态程序；LTP syscalls 通过率 ≥ 60%（aarch64） |
| L3 | glibc 动态链接；bash、python、gcc 可用；LTP ≥ 85%（aarch64） |
| L3-x64 | x86_64 ABI 达到 L3 同等标准 |
| L4 | OCI 镜像直接运行（rootfs + namespace + cgroup 子集），两种架构 |
| L5 | ptrace（gdb / strace）、io_uring |

---

## 8. 核心用户态服务

| 服务 | 职责 |
|---|---|
| **realmd** | 插件编排：Realm 树、依赖解析、生命周期、补丁层 |
| **devmgr** | 设备发现（设备树 / ACPI / PCI ECAM），按驱动清单 `[match]` 匹配，分发 Irq、MMIO、DMA 能力；有 IOMMU（ARM SMMUv3 / Intel VT-d）时强制使用 |
| **驱动** | virtio-mmio / virtio-pci 传输层，virtio-blk / net / gpu / console，PL011、16550、nvme；每个驱动是提供 `dev.*` 接缝的插件 |
| **vfsd** | 每 Realm 命名空间（类似 Plan 9）、块缓存、经 pager 支持 mmap |
| **文件系统插件** | tmpfs、ext4（读写）、fat、**axfs**（CoW + 快照 + 事务，系统盘默认） |
| **netd** | TCP/IP 栈（初期 smoltcp），提供 `net.socket`；出站策略由截获者实现 |
| **pager** | 缺页处理：文件映射，后续支持换出 |
| **journald** | 只追加的分段日志，AXI 类型化，支持快照 + 重放 |
| **traced** | 结构化追踪（兼容 OpenTelemetry），可按 Scope / Slot 开启 IPC span |
| **policyd** | 策略与审批截获者（§9.4） |
| **agentd** | Agent 网关（§9） |
| **ash** | 结构化 shell：管道传递类型化记录，可直接调用任意 Slot |

---

## 9. Agent 层

### 9.1 Agent 会话 = 子 Realm

```
realm:/
└── realm:/agent/7f3a                 ← 会话作用域（同时是一个 Scope）
    ├── Slot fs   = [policyd] → [ro-guard(/work/**)] → vfsd
    ├── Slot net  = [egress-allow(api.example.com:443)] → netd
    ├── Slot proc = linuxd（受限视图）
    ├── SchedContext 20% CPU；内存 512 MiB；TTL 30 分钟；调用速率上限
    └── 会话期间临时注册的工具与截获者
```

- **结束会话 = `scope_dispose`**，Agent 留下的一切按逆序清理。
- **预算捐赠**保证服务端替 Agent 做的工作也计入 Agent 配额。

### 9.2 工具自动导出

- agentd 扫描会话 Realm **实际持有**的 Slot，把 AXI schema 自动转换为 MCP 工具描述——Agent 只看得到它有权限用的东西。
- 传输：stdio / HTTP / WebSocket；后续支持 ACP。
- 工具调用本质是一次 Slot 调用，天然经过截获链。

### 9.3 内省与可观测

| 接口 | 内容 |
|---|---|
| `sysgraph` | Realm 树、实例、Slot、截获链、Scope 配额使用（结构化） |
| `describe(slot)` | 完整 AXI schema，含注解 |
| `journal.query` | 类型化历史事件查询 |
| `trace.session(id)` | 某个会话的完整 IPC span 树 |
| 结构化错误 | 每个错误带 `code`、`hint`、`retryable` |

### 9.4 策略与审批（policyd）

- 以截获者身份插在会话 Slot 链头，依据 AXI 注解自动分级：
  - `read`：放行；
  - `write`：按策略；
  - `destructive` / `@requires_approval`：挂起，等待人工批准。
- 审批请求经 `approval` 接缝推送给人（终端 / Web / 手机），批准与拒绝都写入 journal。
- 策略本身是 WASM 插件，可热替换。

### 9.5 事务与回滚

```
txn begin   → axfs 快照 + 新的 Realm 补丁层 + journal 标记
（Agent 操作）
txn diff    → 文件改动、组合树改动、新起进程
txn commit  → 合并
txn abort   → 回到快照，补丁层出栈，销毁期间创建的 Scope
```

### 9.6 重放

journal + 会话 IPC 追踪可在测试 Realm 中**确定性重放**一次 Agent 会话，用于调试与评估。

---

## 10. 安全模型

| 层面 | 措施 |
|---|---|
| 权限 | 只有能力；无 root、无环境权限；能力只能缩减、可到期、可级联撤销 |
| 资源 | Scope 配额（内核内存 / 对象 / 物理页）+ SchedContext（CPU） |
| 内核 | `unsafe` 隔离到少数 crate；W^X、KASLR；aarch64 PAN/PXN/BTI/PAC，x86_64 SMEP/SMAP；Kani 局部验证 |
| 驱动 | 用户态；有 IOMMU（SMMUv3 / VT-d）时强制 DMA 隔离 |
| 软件包 | 内容寻址 `/pkg/<hash>`，签名校验，清单声明的能力需审核 |
| Agent | 会话 Realm、缩减后的 Slot、高风险操作审批、全程审计 |

---

## 11. 工程结构与工具链

当前仓库是单 crate 骨架，M0 开始时转换为 Cargo workspace：

```
axon/
├── kernel/
│   ├── hal/
│   │   ├── src/lib.rs        # Arch trait 定义
│   │   ├── aarch64/          # 首要实现；允许 unsafe
│   │   └── x86_64/           # 第二实现；允许 unsafe
│   ├── kmem/                 # 伙伴分配器、slab、页表通用逻辑；允许 unsafe
│   ├── object/               # 内核对象、handle 表、Scope、派生树
│   ├── ipc/  slot/  sched/  vm/  irq/  futex/  syscall/
│   └── main.rs
├── libs/
│   ├── axon-sys/             # 原始 syscall 封装（按架构的陷入桩）
│   ├── axon-rt/              # 运行时、基于 Port 的异步执行器
│   ├── axon-plugin/          # Plugin / Ctx / effect API（三种形态共用）
│   ├── axon-events/          # 事件分发
│   ├── axi/  axi-gen/        # IDL 编译器、运行时反射
│   └── axon-std/             # Rust std 移植（M3 之后）
├── services/
│   ├── realmd  devmgr  vfsd  netd  pager  journald  traced  policyd  agentd  ash
│   └── linuxd/               # abi-aarch64 abi-x86_64 core mm fs net sync signal procfs sysfs ns
├── plugins/                  # fs-tmpfs fs-ext4 fs-axfs fs-audit egress-allow ro-guard ...
├── drivers/                  # virtio-* pl011 uart16550 nvme
├── axi/                      # 所有协议定义
├── profiles/  bundles/       # 系统组合
├── xtask/                    # cargo xtask build / image / run / test / ltp
└── tests/
```

**工具链**

- 固定版本 nightly Rust。
- 内核目标：`aarch64-unknown-none-softfloat`（内核不使用 FP/SIMD，避免惰性保存的复杂度），其次 `x86_64-unknown-none`。
- 用户态目标：自定义 `aarch64-unknown-axon`，其次 `x86_64-unknown-axon`。
- `cargo xtask run --arch aarch64`（默认）/ `--arch x86_64`：构建镜像并启动 QEMU。

**测试分层**

| 层次 | 方法 |
|---|---|
| 单元 | 内核逻辑在宿主机运行（`object`/`slot`/`sched` 不依赖硬件） |
| 内核 | QEMU 内 ktest，串口输出结果；CI 中 aarch64 与 x86_64 各跑一遍 |
| 集成 | 按 profile 启动，脚本化 ash 用例 |
| 兼容 | LTP、真实程序（busybox / bash / python） |
| 模糊 | 原生 syscall 与 AXI 消息 fuzz |
| 验证 | Kani 检查 Scope、派生树不变式 |

**调试**：QEMU gdbstub（`gdb-multiarch` / `lldb`）、内核环形追踪缓冲、`debug_log`。

---

## 12. 性能目标（参考值）

参考平台：aarch64 为 Apple M 系列（QEMU + HVF）或 Cortex-A76；x86_64 为近代桌面 CPU。

| 指标 | 目标 |
|---|---|
| 同步 IPC 往返（寄存器快速路径，同核） | < 500 ns |
| Slot 调用（空截获链）相对直接 IPC | 额外开销 < 5% |
| Linux `getpid`（受限模式往返） | < 300 ns |
| Linux `clock_gettime` | vDSO，< 30 ns |
| Channel 吞吐（virtio-net） | ≥ Linux 的 80% |
| 插件热换绑停顿 | < 1 ms（不含状态迁移） |

---

## 13. 路线图

每个阶段的详细计划（任务分解、测试、验收、风险）见 [docs/roadmap/](docs/roadmap/README.md)。

| 阶段 | 架构 | 内容 | 验收 |
|---|---|---|---|
| **M0**（1–2 月） | aarch64 | HAL trait 定型；Limine 引导、PL011、MMU、异常向量、堆、Generic Timer、GICv3、线程、单核调度 | QEMU `virt`（HVF）中多个内核线程轮转 |
| **M1**（2 月） | aarch64 | handle、Scope、VMO/VMAR、IPC、Slot、ELF 加载、首个 EL0 进程；PSCI 多核 | 用户态 ping-pong IPC；`scope_dispose` 资源全部回收；4 核运行 |
| **M2**（2–3 月） | aarch64 | `axon-plugin`、realmd、axi-gen、devmgr（设备树）、virtio-mmio 驱动、vfsd + tmpfs/ext4、netd、journald | 按 profile 启动；热替换 netd 客户端无需重连；带 handoff 的服务热升级零数据丢失 |
| **M3**（3–4 月） | aarch64 | linuxd L1→L3（aarch64 ABI）、`axon-std` | bash / python 可用；LTP ≥ 85% |
| **M4**（2 月） | **x86_64** | HAL x86_64 实现（APIC、SYSCALL、PCID、ACPI）、virtio-pci、`linux.abi.x86_64` | 同一套核心代码双架构通过 ktest 与集成测试；x86_64 达到 L3-x64 |
| **M5**（2 月） | 双架构 | 截获链生态、policyd、agentd（MCP）、axfs 事务、traced、ash | Agent 在受限会话完成任务，可审批、回滚、重放 |
| **M6**（持续） | + riscv64 | riscv64 HAL；真机（树莓派 4/5、x86 PC）；L4/L5；性能 | OCI 镜像运行；真机启动 |

---

## 14. 风险与对策

| 风险 | 对策 |
|---|---|
| Linux 语义无底洞 | LTP 通过率驱动，L1–L5 分级推进 |
| IPC 性能 | 寄存器快速路径、直接切换；数据面走 Channel 绕开截获链 |
| HAL 抽象被 aarch64 “带偏” | M0 即定型 `Arch` trait，并对照 x86_64 语义评审；M4 以“核心代码零改动”为验收 |
| 树莓派等真机 GICv2 / 非标准外设 | GICv2 回退实现；真机支持放到 M6 |
| 插件级联重载风暴 | 换绑与移除区分、可选依赖、重启退避 |
| 有状态服务热升级 | 显式 handoff 协议；不支持迁移的插件冷重启 |
| 截获链滥用导致延迟 | 截获只用于控制面；`sysgraph` 暴露链长与耗时 |
| 范围失控 | 先打通 aarch64 + virtio 一条路，再做 x86_64，其余放到 M6 |

---

## 15. 参考

- **seL4**：能力系统、MCS 调度、预算捐赠
- **Zircon / Fuchsia**：内核对象、VMO/VMAR、组件框架、Starnix 受限模式
- **dsh / Cordis**：插件组合、可逆副作用、能力接缝、分层补丁（设计参考）
- **Redox**：Rust 微内核生态
- **Asterinas**：Rust 实现 Linux ABI
- **Hubris**：静态配置的 Rust 内核
- **gVisor**：Linux syscall 兼容细节
- **Plan 9**：每进程命名空间
