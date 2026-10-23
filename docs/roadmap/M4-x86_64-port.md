# M4：x86_64 移植

> 周期：8–10 周 ｜ 架构：x86_64（aarch64 保持全绿） ｜ 前置：M3
> 一句话目标：**同一套内核核心代码与用户态服务在 x86_64 上通过全部测试；x86_64 Linux ABI 达到 L3 标准。核心 crate 不为移植做任何修改。**

---

## 1. 范围

**做**

- 移植前的 HAL 审计与“架构代码隔离”CI 检查
- x86_64 HAL：CPU 初始化、GDT/IDT/TSS、SYSCALL、分页与 PCID、x2APIC/IOAPIC、TSC 定时器、SMP、XSAVE
- x86_64 的受限模式
- ACPI 表解析（内核最小集合）
- PCI 枚举（ECAM）、MSI-X、virtio-pci 传输（同时用于 aarch64）
- `axon-sys`、`axon-rt`、vDSO、`linux.abi.x86_64`
- 双架构 CI 矩阵、x86_64 rootfs 与 LTP

**不做**

| 内容 | 推迟到 |
|---|---|
| 5 级页表（LA57） | 不计划 |
| AML 解释器、ACPI 电源管理 | M6 |
| 真机 PC 驱动（NVMe 之外） | M6 |
| VT-d IOMMU | M6 |
| 32 位兼容模式（ia32 ABI） | 不支持 |

---

## 2. 开发环境说明

- **Apple Silicon 上 x86_64 只能用 TCG 纯模拟**（HVF 不能跨架构），功能测试可行但速度约为原生的 1/10–1/30。
- 建议准备一台 x86_64 Linux 机器（或云主机）运行 QEMU + KVM，用于性能测试与夜间 CI；`cargo xtask run --arch x86_64 --accel kvm`。
- 调试：`x86_64-elf-gdb`（Homebrew），RustRover 新增 x86_64 的 Remote Debug 配置。
- 固件：`/opt/homebrew/share/qemu/edk2-x86_64-code.fd`；机器类型 `q35`。

---

## 3. 交付物

```
kernel/hal/src/x86_64/
├── mod.rs  boot.rs  cpu.rs(CPUID 特性探测)  gdt.rs  idt.rs  tss.rs  exception.rs  entry.S
├── syscall.rs  mmu.rs  pcid.rs  tlb.rs(IPI 击落)  context.rs  context.S  xsave.rs
├── apic.rs(x2APIC/xAPIC)  ioapic.rs  tsc.rs  hpet.rs  smp.rs  acpi.rs  uart16550.rs  restricted.rs
kernel/linker/x86_64.ld
targets/x86_64-unknown-axon.json
libs/axon-sys/src/arch/x86_64.rs
vdso/x86_64/
services/linuxd/abi-x86_64/
drivers/pci-core/  drivers/virtio-pci/      # virtio-core 增加 PCI 传输
services/devmgr/src/{acpi.rs, pci.rs}
.run/QEMU x86_64 (gdb).run.xml  .run/Kernel Remote Debug x86_64.run.xml
```

---

## 4. 任务分解

### T4.1 移植前审计（3 天）

1. CI 脚本 `xtask lint-arch`：扫描源码，`cfg(target_arch)` 只允许出现在以下位置，其余位置出现即失败：
   - `kernel/hal/**`
   - `libs/axon-sys/src/arch/**`
   - `services/linuxd/abi-*/**`
   - `vdso/**`
   - 驱动中明确与架构相关的部分（如 PL011、16550）
2. 列出核心代码中所有隐含的 aarch64 假设并逐一消除：页大小常量（统一 4 KiB，但从 HAL 读取）、用户地址空间上限（HAL 常量）、缓存行大小（HAL 常量，aarch64 64 / x86_64 64）、原子操作的内存序、`IrqNum` 的取值范围。
3. 在 aarch64 上先引入一个“假架构”编译检查：`cargo check --target x86_64-unknown-none -p axon-kernel`，HAL x86_64 全部为 `todo!()`，确保核心代码能针对 x86_64 编译通过。

### T4.2 工具链与引导（3 天）

- 内核目标 `x86_64-unknown-none`（默认软浮点、禁用红区、`code-model=kernel`）；链接到 `0xffff_ffff_8000_0000`。
- 用户态目标 `targets/x86_64-unknown-axon.json`（启用 SSE/AVX 特性由 CPUID 运行时决定，编译基线 x86-64-v2）。
- Limine：`BOOTX64.EFI`（UEFI）；可选 BIOS 引导（`limine-bios.sys`）用于老机器。
- Limine 请求与 aarch64 相同，另加 `RsdpRequest`、`MpRequest`。
- `cargo xtask run --arch x86_64`：`qemu-system-x86_64 -machine q35 -cpu max -smp 4 -m 2G -bios edk2-x86_64-code.fd …`；`--gdb` 同 aarch64。
- 测试退出：QEMU `isa-debug-exit` 设备（`-device isa-debug-exit,iobase=0xf4,iosize=0x04`），向端口写入结果码即可退出并带返回值。

### T4.3 CPU 基础（8 天）

1. **CPUID 特性探测**：`NX`、`SMEP`、`SMAP`、`UMIP`、`PCID`、`INVPCID`、`FSGSBASE`、`XSAVE`/`XSAVEOPT`/`XSAVES`、`x2APIC`、`TSC-deadline`、不变 TSC、`RDRAND`/`RDSEED`、`PKU`（记录）；缺少硬性要求（NX、PCID 除外）时拒绝启动并打印原因。
2. **GDT**：内核代码 / 数据、用户代码 / 数据（顺序满足 `SYSRET` 的要求）、每 CPU 一个 TSS 描述符。
3. **TSS 与 IST**：为 `#DF`、`NMI`、`#MC`、`#DB` 配置独立栈（IST1–IST4），每个 16 KiB，带保护页。
4. **IDT**：256 项；0–31 异常（`#PF` 读 `CR2` 与错误码，`#GP`、`#UD`、`#NM`、`#XM`、`#AC` 等）、32–47 预留、IPI 向量、设备向量从 48 开始动态分配、`0xFF` 伪中断。
5. **入口汇编**：统一的陷入帧（与 aarch64 的 `TrapFrame` 不同，但由 HAL 封装为相同的 `TrapReason`）；正确处理 `swapgs`（来自用户态时交换，来自内核态时不交换），防御 `swapgs` 推测执行问题（入口处加 `lfence`）。
6. **控制寄存器**：`CR0.WP`、`CR4.{PAE, PGE, OSFXSR, OSXMMEXCPT, SMEP, SMAP, UMIP, PCIDE, FSGSBASE, OSXSAVE}`、`EFER.{NXE, SCE}`；`XCR0` 启用 x87、SSE、AVX（以及支持时的 AVX-512 状态）。
7. **每 CPU 数据**：`GS` 基址（内核态）指向 `PerCpu`；与 aarch64 的 `TPIDR_EL1` 方案在 HAL 层统一为 `percpu()`。

### T4.4 系统调用入口（4 天）

1. MSR：`STAR`（内核 / 用户段选择子）、`LSTAR`（入口地址）、`FMASK`（屏蔽 `IF`、`DF`、`TF`、`AC`）。
2. 入口：`swapgs` → 切到内核栈（从 `PerCpu` 读取）→ 保存用户寄存器 → 分发 → 返回。
3. **返回路径**：默认 `SYSRET`；若返回地址 `RCX` 非规范地址（canonical）则改用 `IRETQ`（规避 Intel 上 `SYSRET` 在 Ring 0 触发 `#GP` 的漏洞）。
4. **调用约定**：`rax` 调用号，`rdi rsi rdx r10 r8 r9` 参数（`rcx`、`r11` 被 `SYSCALL` 破坏）；返回 `rax`（`Status`），额外返回值 `rdx`。
5. **IPC 寄存器快速路径**：64 字节载荷使用 `rdx r10 r8 r9 r12 r13 r14 r15`（`rdi` 为目标 handle、`rsi` 为消息头）。`axon-abi` 中按架构定义寄存器映射，`axon-sys` 生成对应内联汇编。

### T4.5 分页、PCID 与 TLB（8 天）

1. **4 级页表**：内核占用 PML4 第 256–511 项，所有进程的 PML4 共享这些项（创建地址空间时复制指针）；用户使用 0–255 项（128 TiB）。
2. **PAT**：PA0 = WB、PA1 = WT、PA2 = UC-、PA3 = UC、PA4 = WC（帧缓冲使用）；映射标志 `MapFlags::{Normal, Device, WriteCombine}` 在 HAL 中映射到 PAT 索引（aarch64 映射到 MAIR 索引）。
3. **大页**：HHDM 使用 1 GiB 页（支持时）或 2 MiB 页。
4. **PCID**：12 位，复用 M1 的 ASID 分配器（宽度参数 12）；切换 CR3 时置 bit 63 跳过刷新。
5. **TLB 击落**：x86_64 没有广播 TLB 失效指令（AMD `INVLPGB` 作为可选优化），`PageTable::flush(range, cpus)` 实现为：
   - 本核：`INVLPG`（小范围）或 `INVPCID`（整个 PCID）
   - 其他核：向 `cpus` 中正在运行该地址空间的核发送 `TlbShootdown` IPI，等待确认
   - 每个地址空间维护“曾在哪些核上运行”的 CPU 掩码，减少无谓的 IPI
6. **SMAP**：`copy_from_user` / `copy_to_user` 期间用 `STAC` / `CLAC` 打开窗口，异常修复表机制与 aarch64 共用（HAL 提供 `user_access_begin/end`）。

### T4.6 中断与定时器（7 天）

1. 屏蔽 8259 PIC；启用 x2APIC（不支持时回退 xAPIC MMIO）；本地 APIC 的伪中断向量、错误向量、`TPR`。
2. **IOAPIC**：从 ACPI MADT 读取地址与 GSI 基址，处理中断源覆盖（ISO，例如 IRQ0 → GSI2、极性 / 触发方式）；把 legacy 中断（如 16550 的 IRQ4）路由到指定向量。
3. **IPI**：`Reschedule`、`Kick`、`TlbShootdown`、`Halt`，通过 x2APIC `ICR` MSR 发送。
4. **TSC**：
   - 频率：优先 CPUID 0x15 / 0x16；否则用 HPET 或 PIT 校准
   - 要求不变 TSC（invariant TSC），否则警告并回退 HPET 计时
   - vDSO 数据页提供 TSC → 纳秒的 mult / shift
5. **定时器中断**：本地 APIC TSC-deadline 模式（`IA32_TSC_DEADLINE` MSR），完美匹配 HAL 的“截止时间”模型；不支持时回退到 APIC 单次计数模式。

### T4.7 SMP（4 天）

- 使用 Limine `MpRequest`：Limine 已把从核带到长模式，只需写 `goto_address` 与参数。
- 从核初始化：GDT / IDT / TSS、`GS` 基址、本地 APIC、`XCR0`、`PerCpu`，进入调度器。
- 拓扑：从 MADT 与 CPUID 0x0B / 0x1F 读取（核 / 线程），负载均衡优先同核的超线程。

### T4.8 ACPI（内核最小集合，4 天）

- 内核只解析：RSDP → XSDT → MADT（CPU、IOAPIC、ISO、NMI）、MCFG（PCIe ECAM 基址）、HPET；使用 `acpi` crate（no_std）。
- 其余表（DSDT/SSDT 等）作为只读 VMO 交给 devmgr，M6 由用户态 `acpid`（AML 解释）处理电源与设备发现。

### T4.9 FPU / XSAVE（3 天）

- 用户态扩展状态用 `XSAVEOPT`/`XSAVES` 保存，区域大小来自 CPUID 0x0D；惰性切换（`CR0.TS` 方案在现代 CPU 上不再推荐），改为“切换时若该线程用过 FPU 则保存”的急切 + 标记策略。
- 内核本身不使用 SSE（软浮点目标），无需在内核入口保存 FPU 状态。

### T4.10 受限模式（x86_64，6 天）

1. **地址空间划分**（规则与 aarch64 相同：最高的一个顶级页表项留给 linuxd）：
   | 区域 | PML4 项 | 地址范围 |
   |---|---|---|
   | Linux 区 | 0–254 | `0x0000_0000_0000` – `0x7F7F_FFFF_FFFF` |
   | linuxd 区 | 255 | `0x7F80_0000_0000` – `0x7FFF_FFFF_FFFF`（512 GiB） |
   | 内核 | 256–511 | 高半区 |
2. 两个 PML4（完整根 / 受限根），Linux 区与内核区的下级表共享，使用不同 PCID。
3. `RestrictedState` 额外保存 `FS` / `GS` 基址（Linux 程序用 `FS` 作 TLS，通过 `arch_prctl` 或 `WRFSBASE` 修改；启用 `FSGSBASE` 后用户态可直接写，因此切换时必须保存 / 恢复）。
4. 受限态 `SYSCALL` 的入口与原生入口相同，由 `PerCpu` 中的“当前处于受限态”标志区分去向。
5. 复用 M3 的全部安全测试。

### T4.11 PCI 与 virtio-pci（8 天）

1. **pci-core**（用户态，devmgr 使用）：ECAM 配置空间访问（MCFG 给出基址；aarch64 从 DTB 的 `pci-host-ecam-generic` 节点获取）、总线扫描、BAR 探测与分配（固件已分配时沿用）、能力链解析（MSI、MSI-X、PCIe、virtio 厂商能力）。
2. **MSI-X**：新增内核 syscall `irq_create_msi(resource, count) -> (irqs, [MsiMessage])`，devmgr 把 `MsiMessage`（地址 / 数据）写入设备的 MSI-X 表。
   - x86_64：地址 `0xFEE0_0000 | APIC ID`，数据为向量
   - aarch64：GICv3 ITS（LPI）；aarch64 的 ITS 支持一并在本阶段完成，使 aarch64 也能使用 virtio-pci
3. **virtio-pci**（现代传输，virtio 1.x）：common / notify / ISR / device 配置能力；`virtio-core` 的传输 trait 增加 PCI 实现；blk / net / console / rng 驱动无需修改。
4. **驱动匹配**：清单增加 `[match] pci = [{ vendor = 0x1af4, device = 0x1042 }]`。
5. aarch64 profile 增加可选的 virtio-pci 配置，两种传输都在 CI 中测试。

### T4.12 用户态与 vDSO（4 天）

- `axon-sys` x86_64 陷入桩；`axon-rt` 启动代码（栈对齐 16 字节、`FS` 基址设置 TLS）。
- vDSO（x86_64）：导出 `__vdso_clock_gettime`、`__vdso_gettimeofday`、`__vdso_time`、`__vdso_getcpu`、`__vdso_clock_getres`；`getcpu` 使用 `RDPID` 或 `RDTSCP`（内核在 `TSC_AUX` 中写入 CPU 号）。
- 用户态测试（utest）在 x86_64 上全部通过。

### T4.13 `linux.abi.x86_64`（12 天）

1. **调用号表**：x86_64 专用表（`arch/x86/entry/syscalls/syscall_64.tbl`），生成 Rust 常量。
2. **遗留调用映射**（x86_64 有、asm-generic 没有的调用，转换后复用现有实现）：
   | 遗留调用 | 映射到 |
   |---|---|
   | `open` `creat` | `openat(AT_FDCWD, …)` |
   | `stat` `lstat` | `newfstatat` |
   | `access` | `faccessat` |
   | `mkdir` `rmdir` `unlink` `rename` `link` `symlink` `readlink` `chmod` `chown` `lchown` `mknod` | 对应的 `*at` 调用 |
   | `fork` `vfork` | `clone` |
   | `pipe` `dup2` | `pipe2` `dup3` |
   | `select` `poll` | `pselect6` `ppoll` |
   | `epoll_create` `epoll_wait` | `epoll_create1` `epoll_pwait` |
   | `eventfd` `signalfd` `inotify_init` | 对应的 `*2` / `*1` 版本 |
   | `getdents` | `getdents64`（转换结构体） |
   | `alarm` `pause` `time` `getpgrp` `utime` `utimes` `futimesat` | 对应现代调用 |
3. **arch_prctl**：`ARCH_SET_FS ARCH_GET_FS ARCH_SET_GS ARCH_GET_GS ARCH_GET_CPUID ARCH_SET_CPUID`。
4. **信号帧**：x86_64 `rt_sigframe`（`pretcode` 指向用户提供的 `SA_RESTORER`——x86_64 上 `SA_RESTORER` 是必需的；`ucontext` 中 `mcontext` 为 `rax…r15, rip, eflags, cs/gs/fs, err, trapno, oldmask, cr2, fpstate 指针`；`fpstate` 按 XSAVE 格式放置并带 `FP_XSTATE_MAGIC1/2`）；`rt_sigreturn` 校验 `eflags` 与段选择子，防止提权。
5. **auxv**：`AT_HWCAP`（CPUID 1 的 EDX）、`AT_HWCAP2`（`FSGSBASE` 位）、`AT_PLATFORM = "x86_64"`、`AT_SYSINFO_EHDR`、`AT_MINSIGSTKSZ`（按 XSAVE 大小计算）。
6. **vsyscall 页**：不映射（现代 glibc 与 musl 不需要）；访问 `0xffffffffff600000` 时发 `SIGSEGV`。
7. `/proc/cpuinfo` 采用 x86 格式（`vendor_id`、`model name`、`flags` 等，从 CPUID 生成）。
8. **uname**：`machine = "x86_64"`。

### T4.14 双架构 CI 与测试（5 天）

- CI 矩阵：`arch = [aarch64, x86_64]` × `{ktest, utest, integration, linux-compat}`；LTP 在夜间任务中运行（x86_64 在 KVM 机器上）。
- `cargo xtask image alpine --arch x86_64`、`cargo xtask image debian --arch x86_64`（宿主机 amd64 容器中 debootstrap；Apple Silicon 上可用 Docker 的 amd64 模拟，或在 x86 机器上生成）。
- 性能对比表：同一测试在 aarch64（HVF）与 x86_64（KVM）上的结果并列记录。

---

## 5. 验收标准

- [ ] M4 期间核心 crate（`object`、`vm`、`ipc`、`slot`、`sched`、`syscall`）的修改只有缺陷修复，无架构相关改动；`xtask lint-arch` 在 CI 中强制执行
- [ ] x86_64 上 ktest、utest、集成测试全部通过；aarch64 保持全绿
- [ ] `profile server` 在 x86_64 上启动：ext4 根、DHCP、ash 可用
- [ ] virtio-pci 在两种架构上可用；aarch64 的 GICv3 ITS 可用
- [ ] x86_64 达到 L3-x64：Debian amd64 镜像中 bash、python3、gcc、git 可用；LTP ≥ 85%
- [ ] x86_64（KVM）IPC 往返 < 500 ns；`getpid` 受限态往返 < 300 ns
- [ ] 受限模式安全测试在 x86_64 上全部通过（含 `FS`/`GS` 基址隔离、`SYSRET` 非规范地址处理）

---

## 6. 风险

| 风险 | 对策 |
|---|---|
| Apple Silicon 上 x86_64 TCG 太慢 | 功能开发用 TCG + 小规模测试；LTP 与性能放在 KVM 机器 |
| HAL 抽象不足导致必须改核心代码 | T4.1 提前用“假架构”编译检查暴露问题；确需修改时作为 HAL 设计缺陷单独评审 |
| x86 历史包袱（SYSRET 漏洞、swapgs 推测执行、IST 嵌套） | 照搬成熟内核的入口实现模式；专门的入口安全测试 |
| TLB 击落 IPI 成为性能瓶颈 | CPU 掩码精确追踪；批量击落；可选 `INVLPGB` |
| x86_64 Linux ABI 遗留调用多 | 统一映射到 `*at` 实现，按 ENOSYS 统计补齐 |

---

## 7. 移交给 M5 的内容

- 双架构稳定的内核、用户态服务与 Linux 兼容层
- virtio-pci 与 MSI-X / ITS，PCI 基础设施（M6 真机驱动使用）
- 双架构 CI 矩阵
