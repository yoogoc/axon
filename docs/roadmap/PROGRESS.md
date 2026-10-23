# 实施与验收记录

执行规则：按 M0 → M6 推进；阶段分支 `codex/mN-*`；提交引用任务编号，
每个小功能点独立提交；阶段全部验收通过后 `git merge --no-ff` 合并到 `main`。
尚未运行的验证不得记为通过，外部环境验收单独记录。

## M0（进行中）

- 分支：`codex/m0-aarch64-boot`
- T0.1：已提交 `df23190`。固定 nightly 构建、宿主机 workspace check 通过。
- T0.2：已提交 `7e6e67d`。ELF 入口 `0xffffffff80000000`；分段权限与 64 KiB 栈。
- T0.3：已提交 `a1924e8`。TCG/GDB 断在 `kmain`，确认切至内核栈并完整读取引导信息。
- T0.4：已提交 `e794c9f`。TCG/HVF 实际输出横幅和设备信息；设备树/锁测试通过。
- T0.5：已提交 `231b974`。主动 panic 输出寄存器与 5 层回溯；符号化还原源码行。
- T0.6：已提交 `0ce9da4`。TCG 的 `brk-test` 返回并保持寄存器；`fault-test` 报告 FAR=`0x400000000000`；`fp-test` 报告 FloatingPoint。
- T0.7：伙伴分配器已实现；TCG/HVF 均管理约 2010 MiB USABLE RAM，4 KiB/4 MiB 分配释放通过。
  宿主机覆盖耗尽、拆分、合并、保留空洞、非法参数、所有权、毒值与链表损坏、失败原子性、proptest 随机序列。
- T0.8–T0.14：待实现（xtask 的 build/run/symbolize 已随前置任务落地）。
- 阶段验收：未通过，未合并。

### 已确认的环境差异和未完成验收

- Limine 固定为 12.9.4，归档 SHA-256 校验后使用；aarch64 要求 base revision 6。
  QEMU 显式 `virtualization=off`，内核检查 EL1；不接收 EL2/VHE 引导。
- QEMU 使用 `acpi=off` 才会经 UEFI 提供 DTB。edk2 会移除 DTB 内存节点，
  此时以 Limine 内存表为准；有 DTB 内存节点时交叉校验。两种 DTB 均有真实 fixture。
- 协议不保证 MMIO 存在于 HHDM。当前临时使用独立 TTBR0 Device-nGnRE 映射；
  T0.8 必须迁移到内核 ioremap 窗口并关闭低地址映射。
- HVF 本次从 `xtask run` 到设备信息约 6 秒（含构建/镜像准备/UEFI），
  **尚不能验收“启动后 1 秒内横幅”**；T0.14 需分段测量和优化。
- RustRover GUI 尚未验收；当前仅验证命令行 GDB。没有 Git remote，尚无远程 CI 结果。
- 当前回溯只允许读取启动栈；T0.12 切换线程时必须更新边界和线程标识。
- 伙伴分配器返回不可复制的 `FrameBlock` 令牌，释放消耗令牌；错误保留令牌。
  这是对 roadmap 裸物理地址 API 的安全细化，防止安全内核代码双重释放或跨分配器释放。
  BOOTLOADER_RECLAIMABLE 尚未回收，必须等待 T0.8 页表替换和引导数据复制完成。
- 日志在 `target/m0-*.log`，属可重建本地产物，不提交。

## 后续阶段

M1–M6 尚未开始。具体范围和验收标准以各阶段 roadmap 为准。
