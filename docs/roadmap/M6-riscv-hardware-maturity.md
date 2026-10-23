# M6：riscv64、真机、高级兼容与成熟度

> 周期：持续进行（按轨道并行，每个轨道独立排期） ｜ 架构：aarch64 + x86_64 + riscv64 ｜ 前置：M5
> 一句话目标：**从“在 QEMU 中可用”走向“在真实硬件上可用、可运行容器、性能与安全达到可发布水平”。**

M6 不是单一阶段，而是 7 条可以并行推进的轨道。每条轨道有自己的任务、验收和优先级，可以按人力与兴趣挑选。

| 轨道 | 内容 | 优先级 | 估算 |
|---|---|---|---|
| A | riscv64 移植 | 中 | 8–10 周 |
| B | 真机支持与驱动 | 高 | 持续 |
| C | Linux L4：namespace、cgroup、OCI 容器 | 高 | 10–12 周 |
| D | Linux L5：ptrace、io_uring | 中 | 6–8 周 |
| E | 性能 | 高 | 持续 |
| F | 安全加固与发布 | 高 | 持续 |
| G | 驱动虚拟机（EL2 / VMX） | 低 | 12 周以上 |

---

## 轨道 A：riscv64 移植

### 目标
第三个架构在 QEMU `virt` 上通过全部测试；`linux.abi.riscv64` 达到 L3。这也是对 HAL 抽象的第二次检验：再次要求核心 crate 零架构改动。

### 任务

| # | 任务 | 要点 |
|---|---|---|
| A1 | 工具链与引导 | 内核目标 `riscv64gc-unknown-none-elf`（内核禁用 F/D 扩展使用）；Limine riscv64（UEFI）或 OpenSBI + U-Boot；QEMU `-machine virt` |
| A2 | 特权级与异常 | S-mode 内核；`stvec` 向量；`scause` / `stval` 解码；`ecall` 作为 syscall；`sscratch` 存每 CPU 指针 |
| A3 | 分页 | Sv48（4 级）；`satp` 切换 + ASID（宽度运行时探测）；`sfence.vma`；TLB 击落经 SBI `remote_sfence_vma` 或 IPI |
| A4 | 中断控制器 | PLIC（基础），AIA（APLIC + IMSIC，支持 MSI）作为优选 |
| A5 | 定时器 | `Sstc` 扩展（`stimecmp`）优先，否则 SBI `set_timer`；`time` CSR 作单调时钟，vDSO 直接读 `rdtime` |
| A6 | SMP | SBI HSM `hart_start`；hart ID 来自设备树 |
| A7 | 用户态 | `axon-sys` 的 `ecall` 桩；`riscv64gc-unknown-axon` 目标；FP 状态（`sstatus.FS`）惰性保存 |
| A8 | 受限模式 | 规则不变：用户地址空间最高的一个顶级页表项留给 linuxd；双根 + 不同 ASID；`tp` 寄存器（TLS）在受限状态中保存 |
| A9 | `linux.abi.riscv64` | asm-generic 调用号（与 aarch64 几乎相同，大量共享）；`riscv_hwprobe`；信号帧（`sigcontext` + `__riscv_fp_state`）；auxv `AT_HWCAP`（ISA 字母位） |
| A10 | 测试 | CI 矩阵增加 riscv64；Debian riscv64 镜像；LTP |

### 验收
- [ ] riscv64 上 ktest / utest / 集成 / Linux 兼容测试全部通过
- [ ] `xtask lint-arch` 继续通过，核心 crate 无架构改动
- [ ] Debian riscv64 镜像中 bash、python3、gcc 可用；LTP ≥ 85%

---

## 轨道 B：真机支持与驱动

### 目标平台（按优先级）

| 平台 | 架构 | 理由 | 主要难点 |
|---|---|---|---|
| 普通 x86 PC / 迷你主机（UEFI） | x86_64 | 最容易获得，硬件标准化程度高 | NVMe、xHCI、网卡种类多 |
| 树莓派 4 | aarch64 | 资料丰富、社区大 | GIC-400（GICv2）、EMMC2、GENET 网卡、VL805 USB（经 PCIe） |
| 树莓派 5 | aarch64 | 性能更好 | RP1 南桥（外设都在 PCIe 之后），驱动工作量大 |
| VisionFive 2 / 其他 RISC-V 板 | riscv64 | 轨道 A 之后 | 厂商外设 |

Apple Silicon 真机不在计划内（无公开文档，依赖 Asahi 的逆向成果，工作量过大）。

### 任务

| # | 任务 | 要点 |
|---|---|---|
| B1 | GICv2 回退 | GIC-400：内存映射的 CPU 接口、8 核限制、无 ITS；HAL `IrqController` 第二实现 |
| B2 | ACPI on aarch64 | 服务器类 ARM 机器使用 ACPI（MADT 的 GICC/GICD/GICR 项、SPCR 串口、MCFG） |
| B3 | 用户态 acpid | AML 解释（`aml` crate）：电源按钮、关机（S5）、设备发现（`_HID`、`_CRS`）、热区 |
| B4 | 帧缓冲控制台 | Limine 提供的 GOP 帧缓冲；文字控制台（PSF 字体）；作为 `dev.console` 的另一个提供方 |
| B5 | NVMe 驱动 | 管理队列、I/O 队列（每 CPU 一对）、MSI-X、PRP；提供 `dev.blk` |
| B6 | xHCI + USB | xHCI 主机控制器、USB 设备枚举、HID（键盘）、大容量存储（BOT / UAS）；USB 栈作为插件集合（每类设备驱动一个插件） |
| B7 | 网卡 | Intel e1000e / igc、Realtek r8169（x86 PC 常见）；树莓派 GENET |
| B8 | SD / eMMC | SDHCI 通用驱动；树莓派 EMMC2 |
| B9 | IOMMU | ARM SMMUv3、Intel VT-d：设备隔离、DMA 重映射；有 IOMMU 时 `Resource(DMA)` 只授予设备自己的 DMA 域 |
| B10 | 真机启动流程 | USB 启动盘镜像（`cargo xtask image usb`）：ESP（Limine + 内核 + bootfs）+ 根分区（axfs / ext4） |
| B11 | 硬件兼容性列表 | `docs/hardware.md`：已测平台、设备、已知问题 |

### 验收
- [ ] 至少一台 x86 PC 与树莓派 4 从 USB / SD 启动到 ash，并联网
- [ ] NVMe、xHCI（键盘 + U 盘）、至少一种有线网卡可用
- [ ] 有 IOMMU 的平台上 DMA 隔离生效（测试：驱动越界 DMA 被拦截）

---

## 轨道 C：Linux L4——namespace、cgroup、OCI 容器

### 目标
直接运行 OCI 镜像（Docker Hub 上的常见镜像），隔离与资源限制由 Axon 原生机制保证。

### 任务

| # | 任务 | 要点 |
|---|---|---|
| C1 | namespace 完整实现 | mount（Realm 命名空间）、pid（linuxd 内的 PID 映射）、net（独立 netd Slot 或 netd 中的隔离接口 + 虚拟网卡对）、uts、ipc（SysV IPC 与 POSIX mq 按 namespace 隔离）、user（uid 映射，纯模拟）、cgroup；`clone` / `unshare` / `setns` / `/proc/<pid>/ns/*` |
| C2 | SysV IPC 与 POSIX mq | `shmget/shmat`（共享 VMO）、`semget/semop`、`msgget`；`mq_open`（postgres 等需要） |
| C3 | cgroup v2 子集 | `cpu.max` → SchedContext、`memory.max` / `memory.current` → Scope 配额、`pids.max`、`io.max`（经 vfsd 限流截获者）；以 cgroupfs 暴露在 `/sys/fs/cgroup` |
| C4 | 镜像拉取 | `axon-oci pull`：Registry HTTP API v2（经 netd + TLS）、manifest / index 解析（多架构选择）、层下载与校验（sha256） |
| C5 | 镜像存储 | 层解压到内容寻址存储；容器根文件系统用 axfs 快照叠加（或 txnfs 叠加层）实现 |
| C6 | 运行时 | 解析 OCI runtime spec（`config.json`）：进程、环境、挂载、namespace、资源限制、capabilities（模拟）、seccomp（映射为 `linux/syscall` 截获者）；每个容器 = 一个 Realm + 一个 linuxd 实例 |
| C7 | 网络 | 每容器独立接口；NAT 与端口映射（netd 插件）；容器间网络 |
| C8 | CLI | `axon-oci run -it alpine sh`、`ps`、`stop`、`logs`、`exec`；也可作为 AXI 服务供 Agent 调用 |

### 验收
- [ ] 能运行：`alpine`、`debian`、`python`、`node`、`nginx`（端口映射后宿主机可访问）、`redis`、`postgres`
- [ ] `memory.max` / `cpu.max` 限制生效
- [ ] 容器内无法看到其他容器的进程、文件、网络
- [ ] 双架构（多架构镜像自动选择）

---

## 轨道 D：Linux L5——ptrace、io_uring

### 任务

| # | 任务 | 要点 |
|---|---|---|
| D1 | 内核调试支持 | 新增 `thread_debug(thread, op)`：单步（aarch64 `MDSCR_EL1.SS` + `SPSR.SS`；x86_64 `RFLAGS.TF`；riscv64 用软件断点模拟）、硬件断点 / 观察点（aarch64 `DBGBVR/DBGWVR`；x86_64 `DR0–DR7`）；调试事件投递到 Port |
| D2 | ptrace | `PTRACE_TRACEME ATTACH SEIZE INTERRUPT DETACH CONT SYSCALL SINGLESTEP PEEKDATA POKEDATA GETREGSET SETREGSET GETSIGINFO SETOPTIONS GETEVENTMSG`、`PTRACE_O_TRACE{FORK,VFORK,CLONE,EXEC,EXIT,SYSGOOD}`；`/proc/<pid>/mem`；进程停止状态与 `waitpid` 交互 |
| D3 | 调试器验证 | Linux 版 gdb（在 guest 内调试 Linux 程序）、strace、ltrace 可用 |
| D4 | io_uring | `io_uring_setup/enter/register`；SQ / CQ 映射给用户；操作：read、write、readv、writev、fsync、openat、close、statx、accept、connect、send、recv、poll_add、timeout、cancel；内部映射到 vfsd / netd 的 Channel 操作，天然异步 |
| D5 | 测试 | liburing 测试集；gdb 测试集子集 |

### 验收
- [ ] guest 内 `gdb ./prog` 可设断点、单步、查看变量；`strace ls` 输出正确
- [ ] liburing 测试集通过率 ≥ 80%；基于 io_uring 的程序（如新版 `cp`、fio 的 io_uring 引擎）可运行

---

## 轨道 E：性能

### 任务

| # | 任务 | 要点 |
|---|---|---|
| E1 | 基准体系 | `cargo xtask bench`：IPC、Slot、缺页、上下文切换、受限态往返、文件 I/O、网络；lmbench、fio、iperf3、redis-benchmark、sqlite 速度测试；结果存档并在 CI 中检测回退（预算：回退 > 5% 失败） |
| E2 | IPC 快速路径 | 汇编级优化；减少锁；跨核调用的唤醒延迟优化 |
| E3 | 调度 | 无 tick 完善；唤醒抢占；NUMA 感知（服务器平台）；EDF 实时类 |
| E4 | 内存 | 用户态大页（2 MiB 块映射，透明大页策略）；页面预清零；每 CPU 页缓存调优；VMO 克隆链合并 |
| E5 | 锁与扩展性 | 热点锁拆分；RCU 化读路径（handle 表、Slot 链、Realm 服务表） |
| E6 | I/O 路径 | vfsd 预读与写回调优；块层合并；网络 GSO / GRO（virtio-net 特性）、多队列 |
| E7 | Linux 兼容层 | epoll、pipe、futex 热路径；常用 syscall 在 linuxd 内的快速分发 |
| E8 | 对比报告 | 与同硬件上的 Linux 对比，定期发布 `docs/perf.md` |

### 目标

| 指标 | 目标 |
|---|---|
| IPC 往返（同核） | < 300 ns（M1 目标 500 ns 的进一步优化） |
| 受限态 `getpid` | < 200 ns |
| fio 顺序读（NVMe） | ≥ Linux 的 85% |
| iperf3（virtio-net / 真实网卡） | ≥ Linux 的 80% |
| redis-benchmark（Linux 兼容层） | ≥ Linux 的 70% |

---

## 轨道 F：安全加固与发布

### 任务

| # | 任务 | 要点 |
|---|---|---|
| F1 | KASLR | 内核以 PIE 链接；Limine 随机化加载（`kaslr: yes`）；调试构建可关闭；符号化工具支持偏移 |
| F2 | 用户态硬件防护 | aarch64：用户态 PAC（返回地址签名）与 BTI（`axon-rt` 与编译选项启用）、MTE（可选，堆标记）；x86_64：CET 影子栈（支持的 CPU 上） |
| F3 | 软件包签名 | `/pkg/<hash>` 内容寻址存储；ed25519 签名；信任根在 bootfs；清单中声明的能力（尤其 `Resource`）需要更高级别的签名者 |
| F4 | 安全启动链 | UEFI 安全启动（签名的 Limine 与内核）；度量启动（TPM，可选） |
| F5 | 形式化验证扩展 | Kani 覆盖范围扩大到 Slot 路由、IPC 状态机；评估用 Verus 证明 Scope 与 CapTree 的完整性质 |
| F6 | 模糊测试 | syscall fuzz（覆盖率引导，参考 syzkaller 的语法描述，从 `syscalls.toml` 生成）；AXI 消息 fuzz（每个协议）；Linux 兼容层 fuzz（可直接复用 syzkaller 的 Linux 描述） |
| F7 | 漏洞响应流程 | `SECURITY.md`、私密报告渠道、修复与公告流程 |
| F8 | 发布工程 | 版本号与变更日志；可复现构建；镜像发布（QEMU 镜像、USB 镜像、OCI 形式的开发镜像）；文档站点 |
| F9 | 外部审计 | 核心发布前邀请第三方审计内核与能力系统 |

### 验收
- [ ] KASLR、PAC/BTI 默认开启
- [ ] 签名校验生效，未签名包无法加载
- [ ] fuzz 持续运行 30 天无未修复的崩溃
- [ ] 发布 0.1 版本：文档、镜像、变更日志齐全

---

## 轨道 G：驱动虚拟机（可选，长期）

### 目标
在硬件驱动覆盖不足时，把一个精简的 Linux 作为“驱动域”运行在虚拟机里，通过 virtio 把它驱动的设备导出给 Axon，从而复用 Linux 的大量驱动。

### 任务

| # | 任务 | 要点 |
|---|---|---|
| G1 | 内核虚拟化原语 | aarch64：内核运行在 EL2（VHE）或 EL1 + EL2 桩；Stage-2 页表；虚拟 GIC。x86_64：VMX / SVM、EPT / NPT。内核对象 `Vcpu`、`GuestAddressSpace` |
| G2 | 用户态 VMM | 设备模型（virtio 后端、中断注入）作为插件 |
| G3 | 设备直通 | 借助 IOMMU 把物理设备交给驱动 VM |
| G4 | 反向 virtio | 驱动 VM 内运行 virtio 设备端（vhost-user 风格），向 Axon 导出块设备与网卡 |
| G5 | 通用虚拟机 | 同一基础设施也可运行普通 Linux 虚拟机（M3 之外的另一种兼容路径） |

### 验收
- [ ] 在一台 Axon 原生不支持其网卡的机器上，经驱动 VM 获得网络

---

## M6 期间新增的内核接口汇总

| syscall | 轨道 | 用途 |
|---|---|---|
| `thread_debug` | D | 单步、硬件断点 / 观察点 |
| `iommu_domain_create` / `iommu_map` | B | 设备 DMA 隔离 |
| `vcpu_create` / `vcpu_run` / `guest_map` | G | 虚拟化 |

新增接口都先写入 `axon-abi/syscalls.toml`，同步更新 DESIGN.md §2.9。
