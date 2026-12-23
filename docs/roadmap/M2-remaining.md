# M2 未完成项（按路线图顺序）

> 本文只盘点，不实现功能。
>
> 当前基线：本地 `main` 已包含已验收的 M2 子功能 merge commit
> `9f95f9d`，以及其后的 DNS TCP 和 manifest-driven interceptor 证据提交。
> M2 阶段整体仍未完成，M3 尚未开始。

## 判定口径

- **已完成**：已有代码、测试和真实验收证据，不在下面作为待办重复列出。
- **剩余**：路线图目标仍未达到，或当前实现仍是硬编码/同进程的受限切片。
- **延伸/非 M2 阻塞项**：路线图明确标为延伸目标，或文档明确推迟到后续阶段；记录在文末，不把它们伪装成 M2 已完成。

## 按 T2.x 顺序的剩余项

### T2.1 异步执行器

1. 用完整的 IRQ/Port 等待路径替代 ash 和设备服务中的固定 1 ms 协作轮询。
2. 对所有需要等待的对象统一完成 IRQ、Notification、Channel、Endpoint、Timer 和关闭事件的生命周期绑定；当前异步执行器本身已具备主要能力，但设备侧仍不是完整的 IRQ 驱动模型。

### T2.2 AXI IDL

1. 运行并记录远端 GitHub Actions 的 AXI compatibility workflow；当前只有本地检查证据，`PROGRESS.md` 明确记录远端 Actions 尚未实际运行。
2. 将后续通用插件/资源协议接入同一套编译、反射、动态 codec 和 compatibility baseline，而不是只在现有协议集合上验证。

### T2.3 `axon-plugin`

1. **通用 manifest-driven process launch**：当前只有 `demo-counter` 的 manifest 被加载、校验并用于启动；尚未能根据任意已编译 Manifest 选择和启动任意 process plugin。
2. **process-side `Ctx::get` / dependency injection**：Manifest 的 `injects` 仍未转化为跨进程的真实依赖客户端和授权；远程 `Ctx::get` 尚未完成。
3. **通用 `provide`**：Manifest 的 `provides` 尚未驱动跨进程服务 Slot 创建、发布和撤销；当前没有通用 process plugin 服务导出路径。
4. **通用 interceptor capability**：当前只验证 `demo-counter -> fs`、固定 target 和固定 position。尚未将声明驱动的 key、protocol、position、实例身份和生命周期推广到任意 plugin。
5. **完整 process lifecycle protocol**：`apply`、`dispose`、`export_state`、`import_state`、`health` 尚未作为通用 process plugin 与 realmd 的标准生命周期协议接通。
6. **通用 effect 清理**：`provide`、`intercept`、`on`、`spawn` 和自定义 `effect` 的注册、逆序撤销、取消和 `scope_dispose_ack` 仍需在通用 process/colocated plugin 路径中闭合。

### T2.4 realmd

1. **realmd 独立进程边界**：当前 realmd、服务 host、vfsd、netd、journald、logd 和驱动仍主要在 init 的服务 host 内运行；realmd 尚未成为独立、可监督的系统进程。
2. **通用清单装载**：当前 build-time 预编译和 guest revalidation 主要覆盖 builtin profile 以及少量 demo manifest；尚未支持通用插件包、插件二进制和 Manifest 的 profile-driven launch。
3. **通用依赖/权限注入**：Realm 的依赖 DAG 和生命周期已有实现，但 process plugin 的 `inject`、`provide` 权限尚未进入通用 realmd 实例模型。
4. **通用 patch operation**：当前运行时/AP1 路径主要支持 net replacement 和 fs counter interception。以下操作尚未完成通用实现和真实验收：
   - `Add`
   - `Remove`
   - `Replace`（任意服务，而非仅 net）
   - `Set`
   - `Intercept`
   - `Unintercept`
5. **`Set` / hot config / reconfigure**：`hot_config = true` 的原地 `reconfigure` 尚未完成；不支持 hot config 时的通用替换重启策略也尚未接入清单和 patch 差分。
6. **通用 handoff**：`demo-kvd` 已有 handoff 验收，但尚未抽象为任意声明 `handoff = true` 的插件都能使用的 process lifecycle 能力。
7. **通用崩溃监督**：demo-counter 的异常 Port、三次重启和熔断已验收；尚未覆盖任意进程 plugin、任意资源 provider 和其依赖树的统一崩溃回收与重启。
8. **完整 patch-layer 差分**：profile、bundle、host、runtime journal、startup 层目前仍由 builtin/AP1 特例驱动；尚未形成对通用组合树的统一差分、动作排序、失败回滚和逆操作生成。

### T2.5 `axon-events`

1. 补齐任意插件异常、加载中间状态、失败、Disposing、Disposed 和重启过程的跨进程事件覆盖。
2. 将事件订阅/取消与通用 plugin effect、独立 process 生命周期统一；当前已有事件总线和 durable 事件能力，但验证重点仍集中在 builtin/host 路径。

### T2.6 新增内核接口

1. **独立 driver DMA Resource**：当前 virtio 队列使用 init 预留的固定连续 DMA 映射；尚未按独立驱动 Realm 签发、限制和撤销 `Resource(DMA)`。
2. **DMA 关闭回收**：驱动停止、崩溃、替换或 Scope disposal 后的 DMA VMO、pin、queue 和物理页回收尚未形成独立驱动生命周期验收。
3. **设备 IRQ 内核接口的完整使用路径**：已有基础 syscall/对象能力的部分工作，但尚未把 IRQ 授权、绑定、转移、屏蔽和撤销接到独立驱动运行模型。

### T2.7 devmgr

1. 为每个匹配设备真正创建独立 driver child Realm/process，而不是由 init 直接持有所有驱动实现。
2. 将 DTB 的 MMIO、IRQ 和必要的 DMA Resource 按最小权限交付给对应驱动，并在驱动结束或失败时回收。
3. 完成 devmgr 对驱动实例的启动、异常监督、替换、解绑和资源撤销。
4. 实现路线图预留的 `device/added`、`device/removed` 热插拔事件接口；virtio-mmio 当前不需要它，但能力尚未完成。

### T2.8 virtio 驱动

1. 将 virtio-blk、virtio-net、virtio-console、virtio-rng 从 init/service host 内实现拆为独立、可监督的驱动进程。
2. 将 virtqueue 的 DMA buffer、MMIO、IRQ 和配置空间访问绑定到每个驱动自己的 Resource/Scope，而不是复用 init 的引导期固定映射。
3. 用 IRQ 驱动队列处理替代固定轮询，并验证驱动重启、关闭和异常退出后的队列及 DMA 回收。
4. 维持现有 virtio-mmio 功能的同时，补齐独立驱动的启动 profile、sysgraph 资源显示和生命周期通知。

### T2.9 vfsd 与文件系统

1. **独立 vfsd 边界**：当前文件服务和 pager 仍在 init 的服务 host 内；尚未拆为独立 vfsd process/Realm。
2. **长生命周期文件 owner**：当前 ash 文件会话以单命令、临时 attachment 为主；尚未完成跨命令的多文件 owner 生命周期。
3. **多文件/多 stream 并发**：当前已覆盖有界单文件 stream、mmap 和若干双向操作，但尚未提供完整的长驻多文件、多 stream 并发 owner 模型及其回收证明。
4. **独立 writeback thread**：当前写回由协作循环、sync 或命令结束驱动，不是独立后台写回线程；需要补齐线程生命周期、失败重试和 shutdown drain。
5. **FAT 文件系统**：当前已验收的主要是 tmpfs 和只读 ext4；`fs-fat` 的通用挂载、读写、目录和 ESP 使用路径尚未完成 M2 级验收。
6. **更完整的文件协议面**：`unlink`、`rename`、`link`、`symlink` 及其跨挂载点、权限、循环和并发语义尚未形成完整通用验收；现有实现集中在已覆盖的 mount、lookup、read/write、stream、mmap、目录枚举和 tmpfs 操作。
7. **通用文件系统插件边界**：ext4/tmpfs 的实现仍不是由独立 fs plugin process 通过 generic `axon.fs.Filesystem` provider 机制组合出来的通用路径。

### T2.10 netd

1. **独立 netd 边界**：当前 net、net.socket、net.resolver 和网络轮询主要仍在 init/service host 内；尚未拆为独立 netd process/Realm。
2. **独立网卡驱动接缝**：netd 与 virtio-net 之间尚未通过独立 driver 的通用 Resource、IRQ 和 Channel 生命周期连接。
3. **网络替换的通用 process handoff**：当前已验证 Slot 层替换后已有受限 Slot 可建立新连接；尚未实现通用 process-level netd handoff/状态迁移。

### T2.11 journald 与 logd

1. **独立 journald/logd 进程边界**：当前 journald、logd 仍由服务 host 承载，尚未分别成为 realmd 可监督的独立服务进程。
2. **动态 retention**：当前分段卷和写回已有实现，但尚未完成按保留策略动态淘汰旧记录、更新索引并保持查询边界一致。
3. **segment reclamation**：尚未完成安全的段回收/重用、崩溃恢复、并发 reader/follower 处理和完整 Scope/磁盘记账。
4. **日志与内核 debuglog 的独立汇聚路径**：现有路径仍受同进程和固定卷实现约束，尚未完成独立 logd 的完整拉取、合并、分段写回和生命周期验收。

### T2.12 ash v0

1. **通用资源调用**：当前 `call` 和带附件路径对 fs 做了较多专门限制；尚未允许在相同安全边界下对任意资源、Slot、Channel 和 handle 进行通用、有界、类型检查的动态调用。
2. **通用 typed pipeline**：完整类型化管道明确推迟到 M5；M2 只完成 ash v0 的受限动态调用和文件管道，不能将其标成已完成的完整 ash。
3. **IRQ 驱动的空闲等待**：ash 当前仍依赖协作式定时等待，需等待 T2.1/T2.7 的 IRQ/Port 路径完成后再收敛。

### T2.13 profiles 与 bundles

1. **完整 profile composition**：当前 boot/minimal/server 的 builtin bundles 已能编译、校验和启动，但组合对象仍是 builtin catalog/AP1 特例；尚未支持通用 plugin manifest、依赖、资源和权限的 profile composition。
2. **boot profile 的长期服务集合**：boot 目前主要承担一次性探测/自测路径；路线图期望的 base bundle 中 realmd、logd、devmgr、驱动和 vfsd 的长期独立服务组合尚未实现。
3. **bundle 到独立 process 的启动链**：bundle 中声明的 plugin 尚未统一变成可监督的 process/Realm 实例，尚未完成从编译产物、Manifest、资源分配到启动回报的通用链路。
4. **profile 资源与权限组合**：profile/bundle 还不能声明并验证每个插件的 MMIO、IRQ、DMA、文件和网络权限上限，并在 guest 启动时按同一 authority ceiling 复核。

## 不计为 M2 剩余阻塞项的内容

以下内容在路线图中已明确推迟、标为延伸目标，或不属于当前 M2 验收的必要条件：

- wasm 插件形态：M5。
- axfs CoW 文件系统：M5。
- virtio-pci 与 PCI 枚举：M4。
- 完整 ash 类型化管道：M5。
- 内核 tracepoint：M5。
- 已有 TCP 连接在 netd handoff 后不断连：T2.10 明确是延伸目标；M2 只要求 Slot 层替换后新连接可用。
- 完整 IPv6 application sockets 和 global IPv6 routing：当前已完成 link-local、邻居发现、ICMPv6、AAAA 和 DNS TCP fallback；完整 IPv6 应用网络能力不应被当前 M2 子项的验收输出冒充为已完成。
- ext4 完整写支持：M2 风险项中允许先以只读 ext4 + 可写 tmpfs 交付，写支持排到 M3 前半。

## 当前阶段结论

```text
M2：多个 T2 子项和验收切片已完成，并已在本地 main 保留 merge commit
M2：上述通用化、独立进程边界、IRQ/DMA 生命周期和剩余文件/日志能力仍未完成
M3：尚未开始
```
