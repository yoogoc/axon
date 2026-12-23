# Axon

[English](README.md) · **简体中文**

Axon 是一个用 Rust 编写的能力（capability）微内核操作系统，目前主要在 QEMU 的 AArch64 虚拟机上开发和测试。内核负责进程隔离、内存管理、调度与进程间通信；设备管理、文件系统和网络等服务在用户态运行，按启动配置组合成不同的系统环境。

想验证内核和用户态能否正常启动，使用默认的 `boot` 配置。想进入交互式 Shell，使用 `minimal` 或 `server`。

## 运行截图

以下终端截图由 QEMU `server` 集成测试的串口日志渲染而成。

**服务发现。** `call net link_up {}` 查询网络链路状态。`slot ls` 列出服务名及其 AXI 接口版本，例如 `fs` 对应 `axon.fs.Filesystem@1`。

![ash 查询网络链路状态并列出服务及接口](docs/assets/slots.png)

**插件故障恢复。** 测试主动触发 `demo-counter` 异常。`realmd` 重启插件后，`restarts=1`；再调用一次 `fs statfs`，计数从 0 变为 1，说明新实例已开始处理调用。

![计数器插件异常、重启并重新统计文件系统调用](docs/assets/recovery.png)

## 快速开始

以 Ubuntu 24.04 为例，先安装 [rustup](https://rustup.rs/)，然后在仓库根目录执行：

```sh
sudo apt update
sudo apt install build-essential curl tar qemu-system-arm qemu-efi-aarch64 e2fsprogs
cargo xtask run --profile minimal
```

首次运行需要联网。rustup 会根据 [rust-toolchain.toml](rust-toolchain.toml) 安装指定的 Rust nightly 和编译目标。`xtask` 会构建内核和用户程序，下载并校验 Limine 引导程序，准备启动镜像，然后启动 QEMU。

进入 `ash` 后，试试以下命令：

```sh
help
slot ls
mount
cat /etc/motd
exit
```

`cat /etc/motd` 应输出 `Welcome to Axon`。`exit` 会请求关机。

## 启动配置

| 命令 | 用途 |
| --- | --- |
| `cargo xtask run` | 默认 `boot`：运行启动自检和用户态测试，成功时串口输出 `UTEST PASS:` 并关机。 |
| `cargo xtask run --profile minimal` | 加载基础和存储服务，挂载只读 ext4 根目录与可写的 `/tmp`。 |
| `cargo xtask run --profile server` | 在 `minimal` 的基础上增加网络服务。 |

配置文件位于 [profiles/](profiles/)，服务组合定义在 [bundles/](bundles/)。`minimal` 和 `server` 分别使用 `target/axon-minimal.journal` 和 `target/axon-server.journal`，重启时会复用各自的日志文件。

## 系统架构

下图展示 `server` 配置的逻辑分层，不代表每个服务都独占一个进程。**Slot** 是带名称和接口类型的服务入口。以 `call fs statfs {}` 为例，`ash` 通过 `fs` 找到文件系统服务，按 AXI 接口调用 `statfs`。

```mermaid
flowchart TB
    subgraph userland[用户态]
        shell[ash 与客户端] -->|AXI 调用| slots[服务入口 Slots]
        realm[realmd · 服务生命周期] -->|绑定与替换| slots
        slots --> fs[vfsd · 文件系统]
        slots --> net[netd · 网络]
        slots --> logs[journald · 日志]
        fs --> drivers[devmgr 与 VirtIO 驱动]
        net --> drivers
        logs --> drivers
    end
    drivers -->|系统调用| kernel[微内核 · 能力句柄、IPC、虚拟内存与调度]
    kernel --> machine[QEMU virt · AArch64]
```

## 开发与测试

| 命令 | 用途 |
| --- | --- |
| `cargo xtask build --release` | 仅构建 AArch64 内核，不启动 QEMU |
| `cargo xtask test` | 在 QEMU 中运行内核测试 |
| `cargo xtask test-server` | 运行服务器配置的集成测试 |
| `cargo xtask check-arch` | 检查架构边界 |
| `cargo xtask axi-check --validate-only` | 校验当前 AXI 接口定义 |
| `cargo xtask run --gdb` | 启动 QEMU，在 TCP 端口 `1234` 等待 GDB 连接 |

更多启动参数、调试步骤和测试说明见[开发指南](docs/development.md)。

## 常见问题（FAQ）

### 为什么启动后自动关机，没有出现 `ash>`？

默认的 `boot` 用于自检。看到 `UTEST PASS:` 后关机是正常行为。要进入 Shell，请运行 `cargo xtask run --profile minimal`。

### 为什么找不到 `net` 服务？

`minimal` 不加载网络服务。运行 `cargo xtask run --profile server`，然后在 `ash>` 下执行 `slot ls` 和 `call net link_up {}`。后者只检查链路状态，不验证外网连通性。

### 为什么根目录不可写？

`minimal` 和 `server` 默认将 ext4 根文件系统挂载为只读。用 `mount` 查看当前挂载状态。临时文件可写入 `/tmp`，其中的内容重启后不会保留。

### 找不到 QEMU 或 UEFI 固件怎么办？

在宿主机运行 `qemu-system-aarch64 --version`，确认程序在 `PATH` 中。如果提示 `UEFI firmware not found`，将 `AXON_EDK2` 设为 AArch64 固件文件的绝对路径，例如 Ubuntu 上的 `/usr/share/AAVMF/AAVMF_CODE.fd`。

### 创建磁盘镜像时提示 `mke2fs failed` 怎么办？

安装 `e2fsprogs`，或将 `AXON_MKE2FS` 设为 `mke2fs` 可执行文件的绝对路径。Windows 上若未设置该变量，`xtask` 默认通过 WSL 调用 `/usr/sbin/mke2fs`。

### 如何重新下载引导程序？

运行 `cargo xtask clean`，然后重新执行启动命令。该命令仅清理 `target/limine` 和 `target/esp`，不会重置服务日志或删除 Cargo 编译产物。

## 代码导览

- [kernel/](kernel/)：内核入口、硬件抽象层、内存管理、内核对象、进程和系统调用。
- [user/](user/)：用户态入口、`ash`、服务程序与示例插件。
- [libs/](libs/)：共享 ABI、用户态运行时、插件框架和系统服务库。
- [axi/](axi/)：原生服务接口定义。
- [xtask/](xtask/)：构建、镜像打包、QEMU 启动和测试工具。

了解能力模型与插件架构可从[设计文档](DESIGN.md)开始。Linux 用户态 ABI 兼容和更多硬件架构支持属于设计目标，具体进展见[路线图](docs/roadmap/)。
