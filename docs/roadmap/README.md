# Axon 路线图

总体设计见 [DESIGN.md](../../DESIGN.md)，当前进度见 [实施与验收记录](PROGRESS.md)，
M2 剩余项见 [M2 未完成项](M2-remaining.md)，构建和调试见 [开发说明](../development.md)。
每个阶段的详细计划：

| 阶段 | 文档 | 架构 | 周期 | 一句话目标 |
|---|---|---|---|---|
| M0 | [aarch64 引导与内核基础](M0-aarch64-boot.md) | aarch64 | 6–8 周 | QEMU 上启动，内核线程抢占式轮转，RustRover 可调试 |
| M1 | [内核核心](M1-kernel-core.md) | aarch64 | 8–10 周 | 能力、Scope、VMO、IPC、Slot、多核；第一个用户进程 |
| M2 | [插件框架与基础服务](M2-plugin-framework.md) | aarch64 | 10–12 周 | realmd 按 profile 组合插件；驱动、文件系统、网络、日志 |
| M3 | [Linux 兼容层](M3-linux-compat.md) | aarch64 | 12–16 周 | aarch64 Linux 程序零修改运行；LTP ≥ 85% |
| M4 | [x86_64 移植](M4-x86_64-port.md) | x86_64 | 8–10 周 | 核心代码零改动移植；x86_64 Linux ABI 达到 L3 |
| M5 | [Agent 层](M5-agent-layer.md) | 双架构 | 8–10 周 | MCP 接入、受限会话、审批、事务回滚、重放 |
| M6 | [riscv64、真机与成熟度](M6-riscv-hardware-maturity.md) | 三架构 | 持续 | riscv64、真机驱动、容器、ptrace、性能、安全发布 |

**阅读约定**

- 每个文档包含：范围（做 / 不做）、交付物、任务分解（带估算）、测试计划、验收标准、风险、移交内容。
- 任务编号 `T<阶段>.<序号>`（M6 为 `<轨道字母><序号>`），提交信息与 issue 中引用这些编号。
- 估算按一人全职计；阶段内任务可以部分并行。
- 新增的 syscall 都在对应阶段文档中说明，并汇总到 DESIGN.md §2.9。
