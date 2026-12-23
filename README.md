# Axon

**English** · [简体中文](README.zh-CN.md)

Axon is a capability-based microkernel operating system written in Rust. Its primary development and test platform is AArch64 on QEMU. The kernel handles process isolation, memory management, scheduling, and interprocess communication (IPC). Device management, filesystems, and networking run in user space. A boot profile selects which services to load.

Use the default `boot` profile to run self-tests, `minimal` for an interactive shell, or `server` to explore networking.

## Screenshots

These terminal screenshots are rendered from the serial output of a QEMU `server` integration test.

**Service discovery.** `call net link_up {}` checks the network link. `slot ls` lists service names and their versioned AXI interfaces. For example, `fs` exposes `axon.fs.Filesystem@1`.

![The ash shell checking link status and listing service interfaces](docs/assets/slots.png)

**Plugin recovery.** The test deliberately crashes `demo-counter`. After `realmd` restarts the plugin, `restarts=1`. A single `fs statfs` call takes the count from 0 to 1, showing that the new instance is handling calls again.

![The counter plugin restarting after a fault and counting a filesystem call](docs/assets/recovery.png)

## Quick start

On Ubuntu 24.04, install [rustup](https://rustup.rs/) and run these commands from the repository root:

```sh
sudo apt update
sudo apt install build-essential curl tar qemu-system-arm qemu-efi-aarch64 e2fsprogs
cargo xtask run --profile minimal
```

The first run needs internet access. Rustup installs the nightly toolchain and targets pinned in [rust-toolchain.toml](rust-toolchain.toml). `xtask` builds the kernel and user programs, downloads and verifies the Limine bootloader, prepares the boot image, and starts QEMU.

At the `ash>` prompt, try:

```sh
help
slot ls
mount
cat /etc/motd
exit
```

`cat /etc/motd` should print `Welcome to Axon`. `exit` requests shutdown.

## Boot profiles

| Command | What to expect |
| --- | --- |
| `cargo xtask run` | The default `boot` profile runs startup checks and user-space tests, prints `UTEST PASS:` on success, then shuts down. |
| `cargo xtask run --profile minimal` | Starts the base and storage services with a read-only ext4 root and writable `/tmp`. |
| `cargo xtask run --profile server` | Adds network services to `minimal`. |

See [profiles/](profiles/) for mount settings and [bundles/](bundles/) for service definitions. The interactive profiles reuse separate journals across boots: `target/axon-minimal.journal` and `target/axon-server.journal`.

## Architecture

This diagram shows the logical layers of the `server` profile, not individual process boundaries. A **slot** is a named, typed entry point to a service. For example, `call fs statfs {}` tells `ash` to look up the `fs` slot and invoke `statfs` through its AXI interface.

```mermaid
flowchart TB
    subgraph userland[User space]
        shell[ash and clients] -->|AXI calls| slots[Service slots]
        realm[realmd · Service lifecycle] -->|Bind and replace| slots
        slots --> fs[vfsd · Filesystems]
        slots --> net[netd · Networking]
        slots --> logs[journald · Journal]
        fs --> drivers[devmgr and VirtIO drivers]
        net --> drivers
        logs --> drivers
    end
    drivers -->|System calls| kernel[Microkernel · Capability handles, IPC, virtual memory, scheduling]
    kernel --> machine[QEMU virt · AArch64]
```

## Development and testing

| Command | Purpose |
| --- | --- |
| `cargo xtask build --release` | Build only the AArch64 kernel without starting QEMU |
| `cargo xtask test` | Run kernel tests in QEMU |
| `cargo xtask test-server` | Run integration tests for the server profile |
| `cargo xtask check-arch` | Check architectural boundaries |
| `cargo xtask axi-check --validate-only` | Validate the current AXI schemas |
| `cargo xtask run --gdb` | Start QEMU and wait for GDB on TCP port `1234` |

See the [development guide](docs/development.md) (Chinese) for boot options, debugging, and test details.

## FAQ

### Why does the VM shut down instead of showing `ash>`?

The default `boot` profile is a self-test. Shutdown after `UTEST PASS:` is expected. Run `cargo xtask run --profile minimal` for an interactive shell.

### Why is the `net` service missing?

`minimal` does not load networking. Run `cargo xtask run --profile server`, then enter `slot ls` and `call net link_up {}` at the `ash>` prompt. The latter checks link status, not internet connectivity.

### Why is the root filesystem read-only?

Both interactive profiles mount the ext4 root read-only by default. Run `mount` to inspect the active mounts. Use `/tmp` for temporary files; its contents do not survive a reboot.

### What if QEMU or UEFI firmware is missing?

Run `qemu-system-aarch64 --version` on the host to check that QEMU is on `PATH`. For `UEFI firmware not found`, set `AXON_EDK2` to the absolute path of an AArch64 firmware file, such as `/usr/share/AAVMF/AAVMF_CODE.fd` on Ubuntu.

### How do I fix `mke2fs failed` during image creation?

Install `e2fsprogs` or point `AXON_MKE2FS` to the absolute path of the `mke2fs` executable. On Windows, `xtask` uses `/usr/sbin/mke2fs` through WSL unless you override it.

### How do I download a fresh copy of the bootloader?

Run `cargo xtask clean` and repeat the launch command. This removes only `target/limine` and `target/esp`, leaving service journals and Cargo build artifacts intact.

## Repository guide

- [kernel/](kernel/) — Kernel entry point, hardware abstraction, memory, objects, processes, and system calls.
- [user/](user/) — User-space entry point, `ash`, service programs, and example plugins.
- [libs/](libs/) — Shared ABI, runtime, plugin framework, and system service libraries.
- [axi/](axi/) — Native service interface definitions.
- [xtask/](xtask/) — Builds, image packaging, QEMU launch, and test tooling.

The [design document](DESIGN.md) explains the capability model and plugin architecture. Linux user-space ABI compatibility and additional hardware architectures are design goals; see the [roadmap](docs/roadmap/) for details. Both resources are in Chinese.
