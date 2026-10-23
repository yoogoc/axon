# M3：Linux 兼容层（aarch64 ABI）

> 周期：12–16 周 ｜ 架构：aarch64 ｜ 前置：M2
> 一句话目标：**不修改即可运行 aarch64 Linux 程序：从静态 busybox 到 glibc 动态链接的 bash、python、gcc；LTP syscalls 通过率 ≥ 85%。**

---

## 1. 范围

**做**

- 内核受限模式（`restricted_enter`、双页表根、`thread_kick` 扩展）
- linuxd 框架与全部子插件（colocated 形态）
- `linux.abi.aarch64`：调用号表、信号帧、auxv、vDSO
- 进程、内存、文件、同步、信号、网络、伪文件系统、基础 namespace
- tty / pty（交互式 shell 必需）
- rootfs 镜像（Alpine、Debian arm64）、LTP 与真实程序测试流水线
- `axon-std`（原生 Rust 程序可用 std）

**不做**

| 内容 | 推迟到 |
|---|---|
| x86_64 ABI | M4 |
| 完整 namespace、cgroup、OCI | M6（L4） |
| ptrace、io_uring | M6（L5） |
| 32 位 ABI | 不支持 |

**分级目标**（与 DESIGN.md §7.4 一致）

| 级别 | 周次 | 验收 |
|---|---|---|
| L1 | 第 1–5 周 | 静态 busybox 起 shell，常用 applet 可用 |
| L2 | 第 6–10 周 | musl 静态程序；LTP syscalls ≥ 60% |
| L3 | 第 11–16 周 | glibc 动态链接；bash / python / gcc 可用；LTP ≥ 85% |

---

## 2. 交付物

```
kernel/src/restricted.rs           # 受限模式
services/linuxd/
├── src/main.rs                    # colocated 宿主、线程驱动循环
├── abi-aarch64/                   # 调用号表、信号帧、ucontext、auxv、vDSO 构建
├── core/                          # Task、ThreadGroup、进程树、clone、execve、wait、凭据、rlimit
├── mm/                            # mmap、brk、mprotect、mremap、madvise
├── fs/                            # fd 表、FileDescription、路径、文件操作、pipe、inotify
├── tty/                           # 行规程、pty、控制终端、作业控制
├── sync/                          # futex、epoll、poll/select、eventfd、timerfd、时钟
├── signal/                        # 信号状态、投递、sigaltstack
├── net/                           # socket、unix socket、netlink 子集
├── procfs/  sysfs/  devfs/
└── ns/                            # chroot、mount ns 映射（基础）
vdso/aarch64/                      # vDSO 源码（no_std Rust + 链接脚本），构建为 ELF 共享对象
images/                            # xtask 生成 rootfs 的配方
tests/linux/                       # 自有兼容测试（C 程序）、LTP 运行器、真实程序脚本
libs/axon-std/                     # 或独立仓库 axon-rust（见 T3.15）
```

---

## 3. 任务分解

### T3.1 内核受限模式（10 天）

1. **地址空间划分**（aarch64 TTBR0 覆盖 48 位 / 256 TiB，L0 表 512 项，每项 512 GiB）：
   | 区域 | L0 表项 | 地址范围 | 可见性 |
   |---|---|---|---|
   | Linux 区 | 0–510 | `0x0000_0000_0000_0000` – `0x0000_FF7F_FFFF_FFFF` | 普通态 + 受限态 |
   | linuxd 区 | 511 | `0x0000_FF80_0000_0000` – `0x0000_FFFF_FFFF_FFFF`（512 GiB） | 仅普通态 |

   规则与架构无关：**用户地址空间最高的一个顶级页表项留给 linuxd**（x86_64 上是 PML4 第 255 项，见 M4）。
2. **双页表根**：每个 Linux 地址空间有两个 L0 表：
   - 完整根：0–511 全部有效
   - 受限根：0–510 与完整根指向**同一批 L1 表**，511 为空
   修改 Linux 区映射只需改共享的下级表，两个根自动同步。
3. **ASID**：两个根使用不同 ASID，避免受限态命中 linuxd 区的 TLB 项（安全要求）。
4. **线程状态**：
   ```rust
   pub struct RestrictedState {
       regs:     [u64; 31],
       sp:       u64,
       pc:       u64,
       pstate:   u64,
       tpidr:    u64,          // TPIDR_EL0：Linux 程序在 EL0 可直接写，切换时必须保存 / 恢复
       fpsimd:   FpSimdState,  // 惰性保存
   }
   ```
   线程额外持有一个映射在 linuxd 区的 `RestrictedState` 页，linuxd 直接读写其中的寄存器。
5. **`restricted_enter(options) -> RestrictedExit`**：
   - 保存普通态的被调用者保存寄存器 → 切换到受限根（`TTBR0` + ASID）→ 从 `RestrictedState` 恢复寄存器 → `eret`
   - 受限态发生 `svc`、缺页（未能由 VMAR 自动处理的）、未定义指令、对齐错误、`thread_kick`、或待处理的 IRQ 抢占时：保存寄存器到 `RestrictedState` → 切回完整根 → 返回 linuxd，携带原因：
     ```rust
     pub enum RestrictedExit { Syscall, Fault { addr: u64, esr: u64 }, Exception { esr: u64 }, Kicked }
     ```
6. **缺页的快速处理**：Linux 区由 linuxd 用普通 VMAR 映射建立，绝大多数缺页（按需分配、CoW、文件页）由内核直接处理，**不返回 linuxd**；只有真正的非法访问才以 `Fault` 返回（linuxd 转为 `SIGSEGV`/`SIGBUS`）。
7. **`thread_kick`**：若目标线程正处于受限态，发送 `Kick` IPI 使其退出受限态并返回 `Kicked`；若正在内核中阻塞，则打断阻塞。
8. **原生 syscall 隔离**：受限态执行 `svc` 永远不会进入原生 syscall 表，避免 Linux 程序伪造 Axon 调用。
9. **基准**：受限态往返（`svc` → linuxd → 返回）目标 < 300 ns。

### T3.2 linuxd 框架（6 天）

1. **线程模型**：每个 Linux 线程 = 一个 Axon 线程，运行 linuxd 的驱动循环：
   ```rust
   fn task_loop(task: &Task) -> ! {
       loop {
           signal::deliver_pending(task);                  // 返回用户态前投递信号
           match restricted_enter(&task.state) {
               RestrictedExit::Syscall           => abi::dispatch(task),
               RestrictedExit::Fault { addr, .. } => mm::user_fault(task, addr),
               RestrictedExit::Exception { esr }  => signal::from_exception(task, esr),
               RestrictedExit::Kicked            => {}     // 下一轮投递信号
           }
       }
   }
   ```
2. **阻塞 syscall**：linuxd 线程自己阻塞（例如在 vfsd 的调用上），信号到达时由 `thread_kick` 打断，syscall 返回 `EINTR` 或按 `SA_RESTART` 重启。
3. **子插件宿主**：linuxd 是一个 colocated 宿主进程，`linux.*` 子插件各有独立 Scope；`/proc` 等条目由子插件以 effect 形式注册。
4. **syscall 钩子**：分发前触发 `linux/syscall` waterfall 事件（参数：调用号、参数、task 信息）；无订阅者时只是一次分支判断。
5. **错误映射**：Axon `Status` → Linux `errno` 的统一映射表（如 `NOT_FOUND → ENOENT`、`ACCESS_DENIED → EACCES`、`NO_MEMORY → ENOMEM`、`PEER_CLOSED → EPIPE`）。
6. **多个 linuxd 实例**：每个 Linux“机器”（M6 中每个容器）一个 linuxd 实例，互不共享状态。

### T3.3 `linux.abi.aarch64`（8 天）

1. **调用号表**（asm-generic，部分）：
   | 编号 | 调用 | 编号 | 调用 |
   |---|---|---|---|
   | 56 | openat | 63 / 64 | read / write |
   | 57 | close | 79 / 80 | newfstatat / fstat |
   | 93 / 94 | exit / exit_group | 98 | futex |
   | 96 | set_tid_address | 99 | set_robust_list |
   | 113 | clock_gettime | 129 / 131 | kill / tgkill |
   | 134 / 135 | rt_sigaction / rt_sigprocmask | 139 | rt_sigreturn |
   | 160 | uname | 172 / 178 | getpid / gettid |
   | 214 | brk | 215 / 216 | munmap / mremap |
   | 220 / 435 | clone / clone3 | 221 | execve |
   | 222 / 226 | mmap / mprotect | 260 | wait4 |
   | 261 | prlimit64 | 278 | getrandom |

   完整表以 Linux 源码 `include/uapi/asm-generic/unistd.h` 为准，生成为 Rust 常量；未实现的调用返回 `ENOSYS` 并记录（按调用号统计次数，指导优先级）。
2. **调用约定**：`x8` 调用号，`x0–x5` 参数，`x0` 返回（负数为 `-errno`）。
3. **信号帧**（`rt_sigframe`）：`siginfo_t` + `ucontext_t`；`uc_mcontext`（`fault_address`、`regs[31]`、`sp`、`pc`、`pstate`、4096 字节 `__reserved`）中依次放入 `fpsimd_context`（magic `0x46508001`）、`esr_context`（magic `0x45535201`）、结束标记；帧顶部放帧记录（`x29`/`x30`）以便回溯。
4. **sigreturn**：从 vDSO 的 `__kernel_rt_sigreturn` 进入；严格校验帧内容（`pstate` 只允许 EL0 合法位，防止提权）。
5. **auxv**：`AT_PHDR AT_PHENT AT_PHNUM AT_PAGESZ AT_BASE AT_FLAGS AT_ENTRY AT_UID AT_EUID AT_GID AT_EGID AT_SECURE AT_RANDOM AT_HWCAP AT_HWCAP2 AT_CLKTCK AT_PLATFORM("aarch64") AT_EXECFN AT_SYSINFO_EHDR AT_MINSIGSTKSZ`。`AT_HWCAP` 由 `ID_AA64*` 寄存器计算，只上报内核确实支持保存 / 恢复的特性（SVE/SME 先不上报）。
6. **vDSO**：用 no_std Rust 编写的共享对象，导出 `__kernel_clock_gettime`、`__kernel_gettimeofday`、`__kernel_clock_getres`、`__kernel_rt_sigreturn`；时间数据页由 linuxd 只读映射，内含 `CNTVCT` 到纳秒的换算参数与墙上时钟偏移；`CNTVCT_EL0` 在 EL0 可读（内核设置 `CNTKCTL_EL1.EL0VCTEN = 1`）。
7. **uname**：`sysname = "Linux"`、`release = "6.6.0-axon"`、`machine = "aarch64"`。

### T3.4 `linux.core`：进程与执行（12 天）

1. **模型**：
   ```rust
   struct Task        { tid, thread: Handle<Thread>, state, sigmask, pending, robust_list, clear_child_tid, ... }
   struct ThreadGroup { tgid, tasks, mm: Arc<Mm>, files: Arc<FdTable>, fs: Arc<FsContext>,
                        sighand: Arc<SigHandlers>, creds, rlimits, parent, children, pgid, sid, exit_status }
   ```
2. **clone / clone3**：支持 `CLONE_VM CLONE_FS CLONE_FILES CLONE_SIGHAND CLONE_THREAD CLONE_SYSVSEM CLONE_SETTLS CLONE_PARENT_SETTID CLONE_CHILD_SETTID CLONE_CHILD_CLEARTID CLONE_VFORK CLONE_PARENT CLONE_PIDFD`。
   - 不带 `CLONE_VM`（fork）：新建地址空间；对 Linux 区所有映射执行 `vmo_clone(COW)` 并以相同地址重新映射
   - `CLONE_VFORK`：父进程阻塞到子进程 `execve` 或退出
3. **execve**：
   - 读取 ELF（经 vfsd）；`#!` 脚本解释器（最多 4 层）
   - 静态 ELF 与动态 ELF（`PT_INTERP` → 加载 `ld-musl-aarch64.so.1` / `ld-linux-aarch64.so.1`）；`ET_DYN` 随机基址
   - 构建初始栈：argc、argv、envp、auxv、`AT_RANDOM` 16 字节、平台字符串
   - 销毁旧地址空间的 Linux 区，关闭 `O_CLOEXEC` fd，重置已捕获的信号处理函数，处理 setuid 位（模拟）
4. **退出与等待**：`exit` / `exit_group`、僵尸状态、`wait4` / `waitid`（`WNOHANG WUNTRACED WCONTINUED __WALL`）、孤儿进程重新挂到 init（tgid 1）、`SIGCHLD`、`CLONE_CHILD_CLEARTID` 的 futex 唤醒、robust futex 列表处理。
5. **凭据与限制**：uid / gid / 附加组 / capabilities 只做模拟（满足程序检查）；`prlimit64`（`RLIMIT_NOFILE`、`RLIMIT_STACK`、`RLIMIT_AS` 等），`RLIMIT_AS` 映射到 Scope 配额。
6. **其他**：`getpid gettid getppid getpgid setpgid getsid setsid`、`prctl` 子集（`PR_SET_NAME`、`PR_GET_NAME`、`PR_SET_PDEATHSIG`、`PR_SET_NO_NEW_PRIVS`）、`sched_yield`、`sched_getaffinity`、`getcpu`、`sysinfo`、`times`、`getrusage`。
7. **PID 1**：linuxd 启动时为该 Linux 机器创建 PID 1（默认运行 `/sbin/init` 或 profile 配置的命令）。

### T3.5 `linux.mm`（8 天）

1. `mmap`：匿名私有、匿名共享（共享匿名 VMO）、文件私有（文件 VMO 的 CoW 克隆）、文件共享（直接映射 vfsd 返回的文件 VMO）；`MAP_FIXED`、`MAP_FIXED_NOREPLACE`、`MAP_STACK`、`MAP_POPULATE`、`MAP_NORESERVE`、`MAP_GROWSDOWN`（栈向下增长）。
2. `munmap`、`mprotect`（W^X 冲突时：Linux 允许 RWX，为兼容需要支持——在 Linux 区放宽 W^X，由 linuxd 以 `vmar_protect` 实现，内核为 Linux 人格进程提供可配置的放宽开关，并记录到 sysgraph）、`mremap`（`MREMAP_MAYMOVE`、`MREMAP_FIXED`）、`brk`、`madvise`（`MADV_DONTNEED` 归零、`MADV_FREE`、其余忽略）、`msync`、`mlock`（记账即可）。
3. 映射记录：linuxd 维护 Linux 视角的 VMA 列表（用于 `/proc/self/maps` 与 `mremap`），与内核 VMAR 映射一一对应。
4. 栈：主线程栈 8 MiB（`RLIMIT_STACK`）向下增长区；线程栈由 libc 通过 `mmap` 自行分配。

### T3.6 `linux.fs`（14 天）

1. **fd 模型**：`FdTable`（fd → `Arc<FileDescription>` + `FD_CLOEXEC`）；`FileDescription` 持有偏移、状态标志（`O_APPEND O_NONBLOCK O_DIRECT…`），`dup` 后共享。
2. **文件类型**：普通文件 / 目录（vfsd `Node`）、pipe、socket、eventfd、epoll、timerfd、signalfd（L3 后）、tty / pty、`/dev` 字符设备、`/proc` / `/sys` 合成文件。
3. **路径**：`AT_FDCWD`、每线程组 cwd 与 root（`chroot`）、`AT_SYMLINK_NOFOLLOW`、`AT_EMPTY_PATH`、`O_PATH`、`openat2` 的 `RESOLVE_*` 子集；路径解析在 vfsd 中完成，linuxd 传递起点 Node 与相对路径。
4. **调用**：`openat close read write pread64 pwrite64 readv writev preadv2 pwritev2 lseek fstat newfstatat statx getdents64 fcntl(F_DUPFD F_GETFD F_SETFD F_GETFL F_SETFL F_GETLK F_SETLK F_SETLKW) ioctl flock dup dup3 pipe2 mkdirat mknodat unlinkat renameat2 linkat symlinkat readlinkat faccessat faccessat2 fchmod fchmodat fchown fchownat utimensat truncate ftruncate fallocate fsync fdatasync sync sendfile copy_file_range splice(基础) statfs fstatfs chdir fchdir getcwd chroot umask mount umount2(仅 tmpfs/bind)`。
5. **权限模拟**：文件的 mode / uid / gid 存在文件系统里（ext4 原生支持）；linuxd 依据模拟凭据做 Unix 权限检查，但真正能否访问取决于 linuxd 持有的 `fs` Slot 视图。
6. **inotify**：映射到 vfsd 的变更事件（`fs/changed`），支持常用事件掩码。
7. **pipe**：在 linuxd 内实现（环形缓冲 64 KiB，`F_SETPIPE_SZ`），支持阻塞 / 非阻塞、`SIGPIPE`。

### T3.7 `linux.tty`（6 天）

- `/dev/console` 绑定 virtio-console；`/dev/ptmx` + `/dev/pts/N`（devpts）。
- 行规程：规范模式（行缓冲、退格、`^U`）、回显、`ISIG`（`^C` → `SIGINT`、`^Z` → `SIGTSTP`、`^\` → `SIGQUIT`）、`ICRNL` / `ONLCR` 转换、原始模式（`cfmakeraw`）。
- ioctl：`TCGETS TCSETS TCSETSW TCSETSF TIOCGWINSZ TIOCSWINSZ TIOCSCTTY TIOCNOTTY TIOCGPGRP TIOCSPGRP TIOCGPTN TIOCSPTLCK FIONREAD`。
- 作业控制：会话、前台进程组、后台读写触发 `SIGTTIN` / `SIGTTOU`。

### T3.8 `linux.sync`（8 天）

1. **futex**：`FUTEX_WAIT FUTEX_WAKE FUTEX_WAIT_BITSET FUTEX_WAKE_BITSET FUTEX_REQUEUE FUTEX_CMP_REQUEUE FUTEX_WAKE_OP`、`FUTEX_PRIVATE_FLAG`、`FUTEX_CLOCK_REALTIME`；直接使用内核 futex（键为 VMO + 偏移，因此跨进程共享内存也正确）；PI futex 推迟。
2. **epoll**：`epoll_create1 epoll_ctl epoll_pwait epoll_pwait2`；`EPOLLIN OUT ERR HUP RDHUP ET ONESHOT EXCLUSIVE`；每个可等待 fd 类型实现 `poll_state()` 与就绪通知，epoll 实例维护就绪列表。
3. **poll / select**：`ppoll`、`pselect6` 基于同一套就绪机制。
4. **eventfd2**（含 `EFD_SEMAPHORE`）、**timerfd**（`timerfd_create/settime/gettime`）。
5. **时间**：`clock_gettime clock_getres clock_nanosleep nanosleep gettimeofday`（`CLOCK_REALTIME MONOTONIC BOOTTIME PROCESS_CPUTIME_ID THREAD_CPUTIME_ID`；CPU 时间来自内核线程统计）、`setitimer` / `getitimer` / `alarm`（`ITIMER_REAL`）。
6. **getrandom**：来自 `dev.entropy` 播种的 CSPRNG（ChaCha20）。

### T3.9 `linux.signal`（8 天）

- 每线程：屏蔽字、待处理队列（标准信号合并、实时信号排队）、`sigaltstack`；每线程组：处理函数表、共享待处理队列。
- `rt_sigaction`（`SA_SIGINFO SA_RESTART SA_NODEFER SA_RESETHAND SA_ONSTACK SA_RESTORER`）、`rt_sigprocmask`、`rt_sigpending`、`rt_sigsuspend`、`rt_sigtimedwait`、`rt_sigqueueinfo`、`kill`、`tkill`、`tgkill`、`pidfd_send_signal`。
- 投递点：每次 `restricted_enter` 前；目标线程正在运行时用 `thread_kick`。
- 默认动作：终止、终止并转储（写一份简化的 core 信息到 journal）、停止、继续、忽略。
- 同步信号：缺页 → `SIGSEGV`（`SEGV_MAPERR` / `SEGV_ACCERR`）、对齐 → `SIGBUS`、未定义指令 → `SIGILL`、`brk` → `SIGTRAP`，`si_addr` 正确填写。
- syscall 重启：`ERESTARTSYS` 语义 + `SA_RESTART`，`nanosleep` 的剩余时间。

### T3.10 `linux.net`（10 天）

- `socket(AF_INET|AF_INET6, SOCK_STREAM|SOCK_DGRAM, …)` → netd `Socket`；`SOCK_NONBLOCK` / `SOCK_CLOEXEC`。
- `bind listen accept4 connect getsockname getpeername sendto recvfrom sendmsg recvmsg shutdown setsockopt getsockopt`（`SO_REUSEADDR SO_REUSEPORT SO_KEEPALIVE SO_RCVBUF SO_SNDBUF SO_ERROR SO_LINGER TCP_NODELAY IPV6_V6ONLY`）。
- **AF_UNIX**：在 linuxd 内实现 stream / dgram / seqpacket、抽象命名空间、文件系统路径绑定（在 vfsd 中创建 socket 节点）、`SCM_RIGHTS` 传递 fd、`SCM_CREDENTIALS`、`socketpair`。
- **AF_NETLINK**（`NETLINK_ROUTE` 子集）：`RTM_GETLINK`、`RTM_GETADDR`、`RTM_GETROUTE`，数据来自 netd `Interface`，满足 `ip addr`、glibc `getifaddrs`。
- `/etc/resolv.conf`、`/etc/hosts` 由 linuxd 根据 netd 配置合成（可被 rootfs 中的真实文件覆盖）。

### T3.11 procfs / sysfs / devfs（8 天）

| 路径 | 内容 |
|---|---|
| `/proc/self` → `/proc/<pid>` | 符号链接 |
| `/proc/<pid>/` | `stat status statm cmdline environ comm exe cwd root fd/ fdinfo/ maps smaps(简化) auxv mountinfo mounts limits task/<tid>/` |
| `/proc/` | `cpuinfo meminfo stat uptime loadavg version filesystems mounts self thread-self sys/kernel/{hostname,osrelease,pid_max,random/uuid} sys/vm/overcommit_memory sys/fs/{file-max,nr_open}` |
| `/sys/devices/system/cpu/` | `online possible present cpuN/` |
| `/sys/fs/cgroup` | 占位（M6） |
| `/dev` | `null zero full random urandom tty console ptmx pts/ shm/(tmpfs) fd → /proc/self/fd stdin stdout stderr` |

每个条目由负责的子插件注册（effect）；`/proc/cpuinfo` 内容按 aarch64 格式（`processor`、`BogoMIPS`、`Features`、`CPU implementer` 等）从 `MIDR_EL1` 与 HWCAP 生成。

### T3.12 `linux.ns`（基础，4 天）

- `chroot`：线程组 root 变更。
- 每个 linuxd 实例对应一个 Realm，挂载表即该 Realm 的 vfsd 命名空间。
- `unshare` / `setns` / `clone` 的 namespace 标志：M3 返回 `EINVAL`（或在可安全忽略时忽略），完整实现推迟到 M6。
- `sethostname` / `uname` 的主机名按 linuxd 实例隔离。

### T3.13 rootfs 镜像（4 天）

- `cargo xtask image alpine`：下载 Alpine aarch64 minirootfs（固定版本 + 校验和）→ 加入 `busybox-static` → `mke2fs -d` 生成 ext4 镜像。
- `cargo xtask image debian`：Debian bookworm arm64 rootfs（在宿主机用 arm64 容器执行 `debootstrap`，Apple Silicon 上原生运行），包含 bash、coreutils、python3、gcc、git、curl、sqlite3。
- profile `linux`：`bundles: [base, storage, net, linux]`，根为 rootfs 镜像，PID 1 为 `/bin/sh` 或 `/sbin/init`（可配置）。

### T3.14 测试流水线（贯穿，约 8 天）

1. **自有兼容测试**：`tests/linux/` 中按子系统编写的小型 C 程序（静态链接 musl），每个打印 `PASS`/`FAIL`，xtask 汇总；新增功能先写测试。
2. **LTP**：在 arm64 容器中交叉编译 LTP（固定版本），打包进测试镜像；运行 `runltp -f syscalls`（按需排除会挂起系统的用例）；结果解析为 JSON，按调用分类统计通过率并与上次比较，CI 中通过率下降即失败。
3. **真实程序清单**：
   | 程序 | 检查点 |
   |---|---|
   | busybox | sh、ls、cat、grep、sed、awk、find、tar、ps、top、vi |
   | bash | 交互、管道、作业控制（`^Z`、`fg`、`bg`）、子 shell |
   | coreutils | `ls -la`、`cp -a`、`sort`、`dd` |
   | python3 | `-c`、标准库（threading、subprocess、socket、sqlite3）、`pip install`（需要网络） |
   | gcc | 编译并运行 hello world、编译多文件项目 |
   | git | clone（网络）、commit、log |
   | curl | HTTPS 请求 |
4. **性能**：`getpid` 往返、`fork+exec+wait` 延迟、`read` 小块吞吐、pipe 吞吐、lmbench 子集；与 QEMU 中运行的真实 Linux 内核对比。

### T3.15 axon-std（并行任务，10 天）

- 方案 A（首选）：维护 Rust 分支 `axon-rust`，新增 `library/std/src/sys/pal/axon`（内存分配、线程、TLS、时间、stdio、环境变量与参数、fs → vfsd、net → netd、进程 → realmd），目标三元组 `aarch64-unknown-axon` 获得 std。
- 方案 B（备选）：原生服务继续使用 `no_std + axon-rt`；需要 std 的工具直接以 Linux 程序身份通过 linuxd 运行。
- M3 结束时至少有方案 B 可用；方案 A 达到“hello world + 文件读写 + TCP 客户端”即可。

---

## 4. 测试计划汇总

| 类型 | 内容 |
|---|---|
| 内核 ktest / utest | 受限模式：寄存器保存恢复（含 FP 与 TPIDR）、ASID 隔离（受限态访问 linuxd 区必须失败）、kick、缺页快速路径 |
| 自有兼容测试 | 每个子插件的 C 测试集 |
| LTP | syscalls 测试集，CI 跟踪通过率 |
| 真实程序 | 清单中的程序脚本化测试 |
| 安全 | sigreturn 伪造 pstate、受限态执行原生 syscall、越界访问 linuxd 区 |
| 性能 | 见 T3.14 |

---

## 5. 验收标准

- [ ] L1：静态 busybox shell 交互可用，常用 applet 正常
- [ ] L2：musl 静态程序；LTP syscalls ≥ 60%
- [ ] L3：Debian 镜像中 bash（含作业控制）、python3（含 pip 联网安装）、gcc 编译运行、git clone 均可用；LTP ≥ 85%
- [ ] 受限态往返 `getpid` < 300 ns（HVF）；`clock_gettime` 走 vDSO
- [ ] 所有安全用例通过（受限态无法访问 linuxd 区、无法调用原生 syscall、sigreturn 无法提权）
- [ ] `linux/syscall` 钩子可用：示例插件能记录指定进程的全部 syscall
- [ ] axon-std 方案 B 可用；方案 A 达到最低目标或有明确进度

---

## 6. 风险

| 风险 | 对策 |
|---|---|
| Linux 语义边角众多（signal 与 syscall 重启、vfork、robust futex） | 测试驱动；参考 gVisor、Starnix 的实现与测试；按 ENOSYS 统计排序优先级 |
| glibc 依赖未实现的特性（`rseq`、`clone3`、`statx`） | `rseq` 返回 `ENOSYS`（glibc 会回退）；`clone3` 与 `statx` 优先实现 |
| W^X 放宽带来的安全折中 | 仅 Linux 人格进程可放宽，sysgraph 标记；可按 Realm 策略禁止 |
| LTP 用例挂起整机 | 每个用例单独超时；挂起时 xtask 重启 QEMU 并继续 |
| 性能低于预期 | 先保证正确性；受限态往返、epoll、pipe 列为重点优化项（M6） |

---

## 7. 移交给 M4 的内容

- 架构无关的 linuxd 子插件（M4 只需增加 `linux.abi.x86_64`）
- 受限模式的内核架构无关部分与 HAL 接口（`enter_restricted`、`RestrictedState`）
- LTP 与真实程序测试流水线（M4 直接复用到 x86_64）
