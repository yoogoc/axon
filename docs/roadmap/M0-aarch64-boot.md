# M0：aarch64 引导与内核基础

> 周期：6–8 周 ｜ 架构：aarch64 ｜ 前置：无
> 一句话目标：**在 QEMU `virt`（HVF 加速）上启动 Axon 内核，多个内核线程在定时器抢占下轮转运行，并能在 RustRover 中源码级调试。**

---

## 1. 范围

**做**

- Cargo workspace、固定工具链、`xtask` 构建 / 运行 / 测试命令
- Limine 引导（UEFI），解析内存表、HHDM、设备树
- PL011 早期串口、日志、panic 与回溯
- EL1 异常向量表与异常诊断
- 物理页帧分配器（伙伴系统）、内核自有页表（TTBR1）、内核堆
- GICv3 中断控制器、ARM Generic Timer
- 内核线程、上下文切换、单核抢占式轮转调度、睡眠
- 内核测试框架（ktest）与 RustRover 调试配置
- **`Arch` HAL trait 定型**（对照 x86_64 语义评审）

**不做（推迟）**

| 内容 | 推迟到 |
|---|---|
| 用户态（EL0）、系统调用、进程 | M1 |
| 多核（PSCI CPU_ON） | M1 |
| slab 分配器、Scope 配额 | M1 |
| MCS 调度（SchedContext） | M1 |
| KASLR | M6 |
| GICv2 回退 | M6 |
| ACPI（aarch64） | M6 |

---

## 2. 交付物

```
axon/
├── rust-toolchain.toml
├── .cargo/config.toml
├── Cargo.toml                    # workspace
├── kernel/
│   ├── Cargo.toml                # axon-kernel（bin）
│   ├── src/
│   │   ├── main.rs               # kmain、启动序列
│   │   ├── console.rs            # kprint!/kprintln!、log 后端
│   │   ├── panic.rs              # panic handler、帧指针回溯
│   │   ├── irq.rs                # 架构无关的 IRQ 分发表
│   │   ├── time.rs               # 单调时钟、定时器队列
│   │   ├── sched/                # Thread、RunQueue、调度器
│   │   ├── sync/                 # SpinLock（关中断）、Once
│   │   └── ktest.rs              # 内核测试框架
│   └── linker/aarch64.ld
├── kernel/hal/
│   ├── Cargo.toml                # axon-hal
│   └── src/
│       ├── lib.rs                # Arch / PageTable / IrqController / ArchTimer trait
│       └── aarch64/
│           ├── mod.rs  boot.rs  exception.rs  vectors.S
│           ├── mmu.rs  context.rs  context.S
│           ├── gicv3.rs  timer.rs  pl011.rs  sysreg.rs  psci.rs
├── kernel/kmem/
│   ├── Cargo.toml                # axon-kmem（可在宿主机测试）
│   └── src/{lib.rs, buddy.rs, heap.rs}
├── xtask/
│   └── src/{main.rs, build.rs, image.rs, qemu.rs, test.rs, symbolize.rs, limine.rs}
└── .run/                         # RustRover 共享运行配置
    ├── QEMU aarch64 (gdb).run.xml
    └── Kernel Remote Debug.run.xml
```

---

## 3. 任务分解

### T0.1 Workspace 与工具链（3 天）

**工作内容**

1. 把现有单 crate 骨架改造为 workspace：
   ```toml
   [workspace]
   resolver = "3"
   members  = ["kernel", "kernel/hal", "kernel/kmem", "xtask"]

   [profile.dev]
   panic = "abort"
   opt-level = 1            # 内核 O0 太慢，O1 仍便于调试

   [profile.release]
   panic = "abort"
   debug = true             # 发布版也保留调试信息，便于符号化
   ```
2. `rust-toolchain.toml` 固定日期版 nightly：
   ```toml
   [toolchain]
   channel    = "nightly-2026-10-01"
   components = ["rust-src", "llvm-tools", "clippy", "rustfmt"]
   targets    = ["aarch64-unknown-none-softfloat", "x86_64-unknown-none"]
   ```
   `aarch64-unknown-none-softfloat` 是 Tier 2 目标，有预编译的 `core`/`alloc`，不需要 `build-std`。
3. `.cargo/config.toml`：
   ```toml
   [alias]
   xtask = "run --package xtask --"

   [target.aarch64-unknown-none-softfloat]
   rustflags = [
     "-C", "link-arg=-Tkernel/linker/aarch64.ld",
     "-C", "force-frame-pointers=yes",
     "-C", "relocation-model=static",
   ]
   ```
4. 内核 crate 不能参与宿主机的 `cargo build`：`xtask` 用 `cargo build -p axon-kernel --target aarch64-unknown-none-softfloat` 单独构建；`axon-hal` 中架构代码用 `#[cfg(target_arch = "aarch64")]` 隔离，保证 `cargo check --workspace` 在宿主机可通过。

**完成标准**：`cargo xtask build` 产出 `target/aarch64-unknown-none-softfloat/debug/axon-kernel`（ELF，入口在高半区）。

### T0.2 链接脚本（1 天）

- 内核链接到 `0xffff_ffff_8000_0000`（Limine 协议要求内核位于地址空间最高 2 GiB）。
- 段按 4 KiB 对齐，便于分别设置权限：

```ld
ENTRY(kmain)
SECTIONS {
    . = 0xffffffff80000000;
    __kernel_start = .;
    .text   : ALIGN(4K) { *(.text.boot) *(.text .text.*) }
    .rodata : ALIGN(4K) { *(.rodata .rodata.*) }
    .requests : ALIGN(8) {
        KEEP(*(.requests_start_marker)) KEEP(*(.requests)) KEEP(*(.requests_end_marker))
    }
    .ktests : ALIGN(8) { __ktests_start = .; KEEP(*(.ktests)) __ktests_end = .; }
    .data   : ALIGN(4K) { *(.data .data.*) }
    .bss    : ALIGN(4K) { __bss_start = .; *(.bss .bss.*) *(COMMON) __bss_end = .; }
    __kernel_end = .;
    /DISCARD/ : { *(.eh_frame*) *(.note*) }
}
```

### T0.3 Limine 引导（4 天）

1. 依赖 `limine` crate（Rust 版 Limine 协议绑定），声明请求：
   | 请求 | 用途 |
   |---|---|
   | `BaseRevision` | 协议版本校验 |
   | `HhdmRequest` | 物理内存直接映射偏移 |
   | `MemoryMapRequest` | 物理内存表 |
   | `ExecutableAddressRequest` | 内核物理 / 虚拟基址（建页表用） |
   | `DeviceTreeBlobRequest` | DTB 指针 |
   | `StackSizeRequest` | 要求 64 KiB 启动栈 |
   | `ModuleRequest` | 预留，M1 用于加载 bootfs |
2. `xtask/limine.rs`：下载固定版本的 Limine 二进制发布（`BOOTAA64.EFI`），校验 SHA-256，缓存到 `target/limine/`。
3. ESP 目录布局（`target/esp/`）：
   ```
   EFI/BOOT/BOOTAA64.EFI
   boot/limine/limine.conf
   boot/axon-kernel
   ```
   ```
   timeout: 0
   /Axon
       protocol: limine
       kaslr: no
       path: boot():/boot/axon-kernel
       cmdline: log=debug
   ```
4. 先不制作磁盘镜像：QEMU 用 `-drive if=none,id=esp,format=raw,file=fat:target/esp -device virtio-blk-pci,drive=esp` 把目录直接当 FAT 分区。
5. `kmain` 第一件事：切到内核自己的启动栈（`.bss` 中 64 KiB），清理 `.bss`（Limine 已清零，但显式验证），检查 `BaseRevision`。

**完成标准**：edk2 → Limine → `kmain` 执行到死循环，用 GDB 能断在 `kmain`。

### T0.4 设备树与 PL011 早期串口（3 天）

1. 用 `fdt` crate（no_std）解析 DTB，提取：
   - `memory` 节点（与 Limine 内存表交叉校验）
   - `arm,pl011` 串口 MMIO 基址（QEMU `virt` 为 `0x0900_0000`）
   - `arm,gic-v3` 的 GICD / GICR 区域
   - `arm,armv8-timer` 的中断号
   - `psci` 节点的调用方式（`hvc` / `smc`）
   - `/chosen` 的 `bootargs`
2. PL011 驱动：初始化（波特率在 QEMU 中可忽略）、轮询发送；MMIO 通过 HHDM 访问（T0.6 之后改为 Device 属性映射）。
3. `kprint!` / `kprintln!` 宏，接入 `log` crate 门面，支持 `log=trace|debug|info|warn` 内核参数。
4. 输出锁用关中断自旋锁（`SpinLock<T>` + `IrqSave` 守卫），panic 路径使用强制解锁的“紧急输出”。

**完成标准**：串口打印启动横幅、内存总量、DTB 中发现的设备列表。

### T0.5 panic 与回溯（2 天）

- panic handler 输出：消息、位置、当前 CPU、当前线程、关键系统寄存器（`ESR_EL1`/`FAR_EL1`/`ELR_EL1`/`SPSR_EL1`）。
- 沿帧指针链（`x29` → `[x29]`、`[x29+8]` 为返回地址）回溯最多 32 帧，打印原始地址。
- `cargo xtask symbolize < serial.log`：用 `addr2line` crate 把日志中的地址转换为 `函数 文件:行号`。
- 双重 panic 检测：第二次 panic 直接打印并 `wfi` 死循环。

### T0.6 异常向量表（4 天）

1. `vectors.S`：16 项、每项 0x80 字节、整体 2 KiB 对齐，`VBAR_EL1` 指向它。
2. 陷入帧：
   ```rust
   #[repr(C)]
   pub struct TrapFrame {
       pub x:      [u64; 31],   // x0–x30
       pub sp_el0: u64,
       pub elr:    u64,
       pub spsr:   u64,
       pub esr:    u64,
       pub far:    u64,
   }
   ```
3. 按（来源 EL、类型）分发到 Rust：`handle_sync`、`handle_irq`、`handle_fiq`、`handle_serror`。
4. `ESR_EL1.EC` 解码：`0x15` SVC64、`0x20/0x21` 指令中止、`0x24/0x25` 数据中止、`0x3C` BRK、`0x07` FP 访问陷入、`0x00` 未知指令，打印可读信息。
5. 设置 `CPACR_EL1.FPEN = 0b00`：内核禁止使用 FP/SIMD，任何意外的 FP 指令立即陷入并报错（软浮点目标的双保险）。

**ktest**：`brk #0` 被捕获后跳过并返回；访问未映射地址触发数据中止并打印 `FAR`。

### T0.7 物理页帧分配器（5 天）

1. `axon-kmem::buddy`：阶 0–10（4 KiB – 4 MiB），空闲链表侵入式存放在空闲页本身（经 HHDM 访问）。
2. 初始化：把 Limine 内存表中 `USABLE` 区域加入；`BOOTLOADER_RECLAIMABLE` 在切换页表、不再使用 Limine 数据后再回收；内核镜像、DTB、模块区域标记为保留。
3. API：
   ```rust
   pub fn alloc_frames(order: u8) -> Option<PhysAddr>;
   pub fn free_frames(addr: PhysAddr, order: u8);
   pub fn stats() -> FrameStats;   // total / free / 各阶空闲块数
   ```
4. 调试模式下：释放时填充毒值 `0xDEAD_BEEF`，分配时检查，捕获释放后使用。
5. **宿主机单元测试**：`kmem` 用 `#[cfg(test)]` 引入 std，以 `Vec` 模拟物理内存，覆盖拆分、合并、碎片、耗尽、随机压力（proptest）。

### T0.8 内核页表（5 天）

1. 寄存器配置：
   - `MAIR_EL1`：Attr0 = Normal WB（0xFF）、Attr1 = Device-nGnRE（0x04）、Attr2 = Normal NC（0x44）
   - `TCR_EL1`：`T1SZ = 16`（48 位）、`TG1 = 4K`、内部 / 外部 WB 缓存、Inner Shareable、`IPS` 取自 `ID_AA64MMFR0_EL1.PARange`
2. 构建新的 TTBR1 页表：
   | 区域 | 属性 |
   |---|---|
   | `.text` | RX（`PXN=0, UXN=1, AP=RO`） |
   | `.rodata`、`.requests`、`.ktests` | R、XN |
   | `.data`、`.bss`、启动栈 | RW、XN |
   | HHDM（全部物理内存） | RW、XN，Normal WB；尽量用 1 GiB / 2 MiB 块映射 |
   | MMIO 区（`ioremap` 窗口） | RW、XN，Device-nGnRE |
3. 切换：写 `TTBR1_EL1` → `TLBI VMALLE1` → `DSB ISH` → `ISB`。切换前已位于自己的启动栈，且新页表对当前代码 / 栈的映射与旧页表一致。
4. `TTBR0_EL1` 指向空表，并设 `TCR_EL1.EPD0 = 1`（M1 启用用户空间时再打开）。
5. 安全位：`SCTLR_EL1.WXN = 1`；若 `ID_AA64MMFR1_EL1.PAN` 支持则启用 PAN；记录 BTI / PAC 支持情况（M1 启用）。
6. 实现 HAL `PageTable` trait 的 aarch64 版本（见 §4）。

**ktest**：写 `.rodata` 触发权限错误；执行 HHDM 中的数据触发指令中止；`translate()` 与实际映射一致。

### T0.9 内核堆（2 天）

- 在专用虚拟区间（如 `0xffff_ff00_0000_0000` 起 64 GiB）按需映射页面。
- M0 使用 `talc` 或 `linked_list_allocator` 作为 `#[global_allocator]`；M1 换成 slab + 按 Scope 记账。
- 堆统计接入 `kprintln!("{}", heap::stats())`。

**完成标准**：`Box`、`Vec`、`BTreeMap` 可用；1 万次随机分配 / 释放无泄漏。

### T0.10 GICv3（4 天）

1. Distributor（GICD）：`GICD_CTLR.ARE_NS = 1`、`EnableGrp1NS = 1`；SPI 默认组 1、优先级 0xA0、路由到 CPU0。
2. Redistributor（GICR）：清 `GICR_WAKER.ProcessorSleep`，轮询 `ChildrenAsleep == 0`；配置 SGI / PPI 组与优先级。
3. CPU 接口（系统寄存器）：`ICC_SRE_EL1.SRE = 1`、`ICC_PMR_EL1 = 0xFF`、`ICC_BPR1_EL1 = 0`、`ICC_IGRPEN1_EL1 = 1`。
4. IRQ 处理：`ICC_IAR1_EL1` 取 INTID → 分发表 → `ICC_EOIR1_EL1`；1020–1023 为伪中断直接返回。
5. 架构无关的分发表：`irq::register(intid, handler)`、`enable / disable`。

### T0.11 Generic Timer（2 天）

- 使用虚拟定时器 `CNTV`（PPI，INTID 27）；频率读 `CNTFRQ_EL0`。
- 单调时钟：`CNTVCT_EL0` 换算纳秒（预计算 mult / shift，避免除法）。
- M0 用 100 Hz 周期 tick（写 `CNTV_TVAL_EL0`）；M1 改为基于 `CNTV_CVAL_EL0` 的无 tick（tickless）截止时间模式。
- 定时器队列：按截止时间排序（`BTreeMap<Instant, Waker>`），支撑 `sleep`。

**完成标准**：`log=debug` 下每秒打印一次 `tick=100`；`sleep(Duration::from_millis(500))` 误差 < 1 tick。

### T0.12 内核线程与调度（6 天）

1. 数据结构：
   ```rust
   pub struct Thread {
       id:       ThreadId,
       name:     &'static str,
       state:    ThreadState,            // Ready | Running | Blocked | Sleeping | Dead
       priority: u8,                     // M0 仅用于排序，M1 接 MCS
       kstack:   KernelStack,            // 16 KiB + 下方未映射保护页
       ctx:      <Cpu as Arch>::Context, // 被调用者保存寄存器
   }
   ```
2. 上下文切换（`context.S`）：保存 / 恢复 `x19–x29`、`x30(lr)`、`sp`；新线程从 `thread_trampoline` 进入，调用闭包后 `exit()`。
3. 调度器：单运行队列（按优先级的多级队列 + 同级轮转），时间片 10 ms。
4. 抢占：定时器中断置 `need_resched`；在 IRQ 返回 EL1 前检查，`preempt_count == 0` 时切换。自旋锁持有期间 `preempt_count > 0`。
5. 空闲线程：`wfi`。
6. API：`spawn(name, prio, f)`、`yield_now()`、`sleep(d)`、`exit()`、`current()`。
7. 栈溢出检测：保护页触发数据中止，异常处理识别 `FAR` 落在保护页时打印“kernel stack overflow: thread X”。

**完成标准**：3 个线程交替打印，任一线程死循环不影响其他线程（抢占生效）；`sleep` 唤醒正确。

### T0.13 ktest 内核测试框架（3 天）

1. 测试注册：`#[ktest]` 属性宏把测试函数指针放进 `.ktests` 段：
   ```rust
   #[ktest]
   fn buddy_split_merge() { ... }
   ```
2. 内核参数含 `ktest` 时，`kmain` 初始化完成后依次运行全部测试，每个测试在独立内核线程中执行（panic 被捕获为失败）。
3. 输出机器可解析的结果：`KTEST BEGIN <name>` / `KTEST PASS <name>` / `KTEST FAIL <name>: <msg>` / `KTEST SUMMARY passed=N failed=M`。
4. 结束后通过 PSCI `SYSTEM_OFF`（DTB 中的 `hvc`/`smc`）关机。
5. `cargo xtask test`：构建 → 启动 QEMU（TCG，保证 CI 可复现）→ 解析串口 → 以失败数作为退出码；超时 120 秒判失败。

### T0.14 xtask 与调试配置（3 天）

| 命令 | 作用 |
|---|---|
| `cargo xtask build [--release]` | 构建内核 |
| `cargo xtask run [--accel hvf\|tcg] [--smp N] [--mem 2G] [--gdb]` | 准备 ESP、启动 QEMU；`--gdb` 追加 `-s -S` 并强制 TCG |
| `cargo xtask test` | 运行 ktest |
| `cargo xtask symbolize` | 符号化串口日志 |
| `cargo xtask clean` | 清理 ESP 与缓存 |

- 固件路径默认 `/opt/homebrew/share/qemu/edk2-aarch64-code.fd`，可用环境变量 `AXON_EDK2` 覆盖。
- `.run/` 中两个 RustRover 配置：
  - **QEMU aarch64 (gdb)**：Shell Script，执行 `cargo xtask run --gdb`
  - **Kernel Remote Debug**：Remote Debug，调试器 `/opt/homebrew/bin/aarch64-elf-gdb`（参数加 `-nx` 避开 `~/.gdbinit` 中的 dashboard），目标 `localhost:1234`，符号文件为内核 ELF
  - 一个 Compound 配置把两者串起来
- CI（GitHub Actions，Linux runner）：`apt install qemu-system-arm` + edk2，运行 `cargo xtask test`、`cargo test -p axon-kmem`、`cargo clippy`、`cargo fmt --check`。

---

## 4. HAL 接口定型（贯穿 M0，第 6 周评审）

M0 的 HAL 只实现 aarch64，但接口必须能装得下 x86_64。评审清单：

```rust
pub trait Arch {
    type Context: ThreadContext;
    type PageTable: PageTable;
    type IrqChip: IrqController;
    type Timer: ArchTimer;

    fn early_init(boot: &BootInfo);
    fn cpu_id() -> CpuId;
    fn interrupts_enabled() -> bool;
    fn disable_interrupts() -> IrqState;
    fn restore_interrupts(s: IrqState);
    fn idle();
    fn halt() -> !;
}

pub trait PageTable {
    fn new_kernel() -> Self;
    fn map(&mut self, va: VAddr, pa: PAddr, size: usize, flags: MapFlags) -> Result<(), MapError>;
    fn unmap(&mut self, va: VAddr, size: usize) -> Result<(), MapError>;
    fn protect(&mut self, va: VAddr, size: usize, flags: MapFlags) -> Result<(), MapError>;
    fn translate(&self, va: VAddr) -> Option<(PAddr, MapFlags)>;
    unsafe fn activate(&self, asid: Asid);
    /// aarch64 用 TLBI ...IS 广播即可；x86_64 需要 IPI 击落——接口必须带 CPU 集合
    fn flush(&self, range: VRange, cpus: CpuSet);
}

pub trait IrqController {
    fn enable(&self, irq: IrqNum);
    fn disable(&self, irq: IrqNum);
    fn ack(&self) -> Option<IrqNum>;
    fn eoi(&self, irq: IrqNum);
    fn send_ipi(&self, target: IpiTarget, kind: IpiKind);   // M1 使用
}

pub trait ArchTimer {
    fn now_ticks() -> u64;
    fn ticks_per_sec() -> u64;
    fn set_deadline(ticks: u64);
}
```

**评审要点**（对照 x86_64）：

| 问题 | 结论 |
|---|---|
| TLB 失效是否需要 IPI | 接口带 `CpuSet`，aarch64 实现可忽略 |
| 地址空间是否“内核 / 用户分表” | 抽象为“内核页表 + 用户页表”，aarch64 映射到 TTBR1/TTBR0，x86_64 映射到共享内核 PML4 项 |
| ASID 宽度 | aarch64 16 位、x86_64 PCID 12 位，由通用 ASID 分配器按宽度参数化 |
| 中断号空间 | `IrqNum(u32)` 不假设 GIC 的 SGI/PPI/SPI 分段 |
| 定时器 | 统一为“截止时间”模型；x86_64 TSC-deadline 天然匹配 |

---

## 5. 测试计划

| 类型 | 内容 |
|---|---|
| 宿主机单元测试 | `axon-kmem`（伙伴分配器、堆）、DTB 解析封装、时间换算 |
| ktest | 异常（brk、数据中止）、页表权限、堆压力、定时器精度、调度公平性、栈溢出检测 |
| 手工 | HVF 与 TCG 两种加速下各启动一次；RustRover 断点、单步、查看变量 |
| CI | 每次推送跑 ktest（TCG）+ clippy + fmt + 单元测试 |

---

## 6. 验收标准

- [x] `cargo xtask run`（HVF）启动后 1 秒内串口出现启动横幅
- [x] 打印内存总量、设备列表、GIC 与定时器信息
- [x] 3 个以上内核线程在抢占下交替运行，`sleep` 正确
- [x] 内核 FP 使用、栈溢出、非法访问均有可读诊断
- [x] `cargo xtask test` 全部通过，CI 绿
- [x] RustRover 中可断在 `kmain` 并单步进入调度器代码
- [x] HAL trait 评审完成，x86_64 对照表无未决项
- [x] 内核核心代码（`sched`、`time`、`irq`）不含任何 `cfg(target_arch)`


2026-10-24 验收通过。测试环境、启动测量口径、HAL 评审、IDE 操作与 Linux act 工作流结果见
[实施与验收记录](PROGRESS.md#m0验收通过)。当前没有 Git remote，未声称已有远程 CI 状态。

---

## 7. 风险

| 风险 | 对策 |
|---|---|
| Limine aarch64 交接状态与预期不符（缓存、EL） | 启动时断言 `CurrentEL == 1`、MMU 已开；打印 `SCTLR_EL1` 便于排查 |
| QEMU `fat:` 虚拟 FAT 偶发问题 | 只读使用；备选用 `mtools` 生成真实 FAT 镜像 |
| HVF 下 gdbstub 不稳定 | 调试一律 TCG（`--gdb` 强制） |
| 替换 TTBR1 时自身映射丢失 | 先切换到内核自有栈；新页表对内核镜像映射与旧表完全一致；该步骤单独写 ktest |
| 意外的 FP/SIMD 代码生成 | softfloat 目标 + `CPACR_EL1` 陷入双保险 |

---

## 8. 移交给 M1 的内容

- 稳定的 HAL trait 与 aarch64 实现
- 可用的伙伴分配器、内核页表、堆、IRQ、定时器、调度器
- ktest 框架、xtask、CI、调试配置
- 待办：slab、SchedContext、多核、无 tick 定时器、EL0
