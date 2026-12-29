# M2 未完成项（按路线图顺序）

> 本文只盘点，不实现功能。
>
> 初始盘点基线：`50df3d9`。T2.6–T2.8 的驱动进展更新至 `37daeca`。进程插件的复现命令见[开发说明](../development.md#进程插件组合)。
> M2 阶段整体仍未完成，M3 尚未开始。

## 判定口径

- **已完成**：已有代码、测试和真实验收证据，不在下面作为待办重复列出。
- **剩余**：路线图目标仍未达到，或当前实现仍是硬编码/同进程的受限切片。
- **延伸/非 M2 阻塞项**：路线图明确标为延伸目标，或文档明确推迟到后续阶段；记录在文末，不把它们伪装成 M2 已完成。

## 按 T2.x 顺序的剩余项

### T2.1 异步执行器

1. ash 已支持控制台 IRQ 空闲等待（`4b24441`），仍需覆盖其他设备和并发服务的等待路径。
2. 对所有需要等待的对象统一完成 IRQ、Notification、Channel、Endpoint、Timer 和关闭事件的生命周期绑定；当前异步执行器本身已具备主要能力，但设备侧仍不是完整的 IRQ 驱动模型。

### T2.2 AXI IDL

远端 AXI compatibility 工作流已通过，见[验收记录](PROGRESS.md#t22-远端-axi-兼容性验收)。仍需将后续通用插件/资源协议接入同一套编译、反射、动态 codec 和 compatibility baseline。

### T2.3 `axon-plugin`

1. **装载**：已能按 profile 启动打包进 BootFS 的进程；尚不支持会话中引入未启动的包。
2. **依赖注入**：已验证跨进程必选、可选依赖和原 Slot 恢复；还需覆盖外部资源提供者的撤销和恢复。
3. **服务导出**：已支持多服务 Slot 批量换绑（`f7af893`）；仍需将持有硬件资源的提供者纳入同一路径。
4. **通用 interceptor capability**：已支持同组进程 Slot 的多目标拦截器，按目标独立校验 key 和 protocol、分配进程与监督，支持 profile 和 bundle 分别指定各条链的位置；已将授权的 `fs`、`devmgr`、`net`、`net.resolver` 内建 Slot 接入启动、运行时事务、排空恢复和 sysgraph。其他内建服务仍需逐项授权与验收。
5. **进程生命周期**：已有启动、健康检查、状态导入导出、原地配置更新和释放；资源进程与拦截器尚未接入原地配置更新。
6. **通用 effect 清理**：`provide`、`intercept`、`on`、`spawn` 和自定义 `effect` 的注册、逆序撤销、取消和 `scope_dispose_ack` 仍需在通用 process/colocated plugin 路径中闭合。

### T2.4 realmd

1. **独立进程边界**：realmd 尚未成为独立、可监督的系统进程。服务 host 与进程组的权限、实例管理仍需统一。
2. **成员变更**：`realm remove/add` 仅限当前会话。已审批的 `Remove`、`Add` 支持单操作 AP3 和多包 AP4 重放、撤销和持久化失败回滚。仍限于 profile 已启动的包，排除 logd 和硬件资源进程；尚缺新增包的授权。
3. **其他补丁操作**：已审批的 `Replace` 支持兼容 BootFS 包的在线替换、迁移、重放和撤销。进程 `Intercept`、`Unintercept` 支持 AP5 单操作和 AP4 混合提交；设备资源替换仍需实现。
4. **配置**：已审批的 `Set` 支持替换重启或 `hot_config = true` 的原地 `reconfigure`。AP4 支持不同进程包的 `Set`、`Add`、`Remove` 共用一次提交和撤销；内建拦截器目标可与进程拦截操作共用事务。仍不支持同包多操作、一般内建服务操作混合或跨日志扇区的事务。
5. **迁移与监督**：已验证在途调用排空、VMO 迁移、失败恢复、重启熔断与必选依赖恢复。资源提供者仍需验证资源回收、重新授权和依赖树恢复。
6. **跨层差分**：profile、bundle、host、runtime journal、startup 层尚未形成对通用组合树的统一差分、动作排序、失败回滚和逆操作生成。

### T2.5 `axon-events`

1. 补齐任意插件异常、加载中间状态、失败、Disposing、Disposed 和重启过程的跨进程事件覆盖。
2. 将事件订阅/取消与通用 plugin effect、独立 process 生命周期统一；当前已有事件总线和 durable 事件能力，但验证重点仍集中在 builtin/host 路径。

### T2.6 新增内核接口

1. **独立 driver DMA Resource**：监督者为每代驱动调用 `dma_queue_create_in`（81），内核仅向已认领设备的域签发一次性授权，原子发布 VMO 和 pin。签发器拒绝通用连续内存分配、再次派生和错误页数，并在该域仍有物理页时拒绝重复分配。驱动进程仅映射队列。监督者销毁旧进程 Scope、检查 IRQ 撤销并在设备 reset 后释放 pin。受限签发器和 pin 仍由 init 管理。
2. **异常回收**：补充设备 reset 失败、重新授权失败和正常替换时的逐设备页与 pin 记账验证。进程异常恢复后的 Scope 总量检查不能替代这些测试。

### T2.7 devmgr

1. 每个驱动已有受保护的 `driver-<服务名>` 子 Realm。其父 Scope 上限为 320 KiB、16 个对象、8 个句柄和 21 或 26 页（队列 1 或 2 页，进程 20 或 24 页）；每代驱动进程在其下重建，服务声明与 Slot 仍在根域。驱动域不继承挂载或根 Slot，管理客户端不能在其中建子域或删除它。
2. `irq_create_in`（系统调用 80）校验目标域和平台 IRQ 授权，按代将指定 IRQ 记入驱动域；进程仅获得绑定所需的受限句柄。旧进程退出后检查解绑，关闭最后的 IRQ 句柄时屏蔽并注销该线。
   内核不再向 init 映射整段 MMIO。引导记录（方法 9，212 字节）按槽交付不可转移的句柄，空槽和不支持的设备不授权。`virtio_read` / `virtio_write`（82 / 83）限制寄存器和写入值；认领前只允许读设备标识。监督进程在特性协商前用 `virtio_claim`（85）将槽一次性绑定到引导根域的直属驱动子域。`virtio_queue_bind`（84）检查设备 IRQ、槽与 IRQ、pin 的同域关系和队列页数，从活跃 pin 获取环地址。句柄仍由监督进程持有，跨进程重启保留，域停止后失效。关机先停止进程、注销 IRQ、重置设备并释放 DMA，再销毁驱动域，验证旧句柄读写均被拒绝。
   profile 固定服务、插件、槽、IRQ 和 DMA 页数，内核按设备 ID 和 DTB 复核，仅允许一个直属子域认领一个槽。服务名与子域关联仍由可信 init 执行。驱动仍使用物理地址填写 DMA 描述符，不能视为 IOMMU 隔离。
3. 已支持异常重启、原 Slot 换绑和熔断解绑。可信 ash 控制台可显式批准指定代号的驱动替换，候选启动失败时恢复原镜像与 Slot；当前候选限于引导包中同名的 `.next`，不支持任意来源或跨重启持久化选择。
4. 已预留 `device/added`、`device/removed` 类型化事件接口。当前 virtio-mmio 在启动枚举和关机撤权后发布，不包含运行时硬件热插拔探测。

### T2.8 virtio 驱动

`cargo xtask test-devices --release` 已通过 Minimal 三次启动与 Server 一次启动。控制台、RNG、根盘、日志盘和网卡均在进程故障后保留声明、替换 Scope，并发送 Failed → Rebound → Active。验收逐一比对五种驱动恢复前后的 `realm scope` 记账，并覆盖 RNG 第四次故障熔断、根盘五页映射、日志盘恢复后写入及重启回读、网卡恢复后 TCP 回显。

1. 继续收敛宿主保留的设备操作，尤其是 reset 失败时的安全回收。
2. 将宿主仍需周期检查的完成事件和异常通知接入统一等待路径，验证并发和空闲时行为。

### T2.9 vfsd 与文件系统

Resident tmpfs stream writes now route storage write faults through the existing recovery path and preserve `WriteUncertain` completion semantics; the end-to-end QEMU scenario remains an acceptance follow-up.

Server 的 `ls` 在根卷按每页 12 项读取，整次枚举共用一个期限，每页请求前后检查 vfsd 代次，连接失败不转到本地卷。游标是非零、不重复的续读标记；FAT16 使用物理槽号，不能假定数值递增。`test-vfsd-recovery` 在首次启动及每次恢复后从头检查 22 项目录；这不等同于在 `readdir` 等待回复时注入崩溃。

Server 的 vfsd 通过 `vfs.volume` 导出 `axon.fs.Filesystem@1` 的只读 `mount`、`statfs` 和 `sync`。`call vfs.volume mount {"device":null,"read_only":true} | readdir {"cookie":0,"limit":12}` 让 EL0 客户端直接获取该代的只读根目录 Slot。`fs mount` 的根目录枚举由 init 按会话取得并复用此 Slot；无 `vfs.root` 监督时才使用本地根卷。直连目录拒绝修改和 `lookup`；Realm 命名空间解析、Node 导出和 tmpfs 目录仍在 init。`test-mounts`、`test-file-owners` 和 `test-vfsd-recovery` 对比直连与代理枚举、拒绝写挂载，并对比三个接口的卷统计。

可写 `/tmp` 的非空普通文件由独立 `tmpfsd` 进程读写匿名 VMO。扩缩容先注册并填充新后端，成功后再替换同一 inode 的存储。init 管理元数据、Scope、Node 和 pager，写回线程通过 IPC 写入 `tmpfsd`。`file fault-storage` 验证请求间崩溃恢复；`file fault-storage-write` 验证单次覆写前崩溃与写后回复丢失。`file fault-storage-restart` 覆盖部分登记失败后的三次重试上限、离线隔离和手动恢复。`TMP OFFLINE WRITEBACK PASS` 验证离线后驻留跨页写入、关闭时保留脏页及恢复后排空。`TMP WRITEBACK RECONCILE PASS` 验证单页分段写入中断后的读回核对和补写。`TMP BATCH RETRY PASS` 验证跨页写入在首次写回和补写批次连续中断后的排空。

`cargo xtask test-tmp-storage --release` 区分两种资源限制。`file storage-pressure` 填满 17 个登记槽，检查额外 VMO 授权被拒、槽位复用、子进程句柄计费和原文件数据。`file storage-handle-pressure` 要求已有非空文件且登记槽尚有余量；临时子 Scope 占用 tmpfsd 的全部剩余句柄配额，内核取消无法投递的授权。释放配额后，原进程重新登记并释放 VMO，检查 Scope 标识、句柄用量、委派额度和子账户数。接收端最多容忍连续 17 次 `NO_MEMORY`，成功接收后重置计数。

`file attach` 为每个 tmpfs 句柄启动常驻 EL0 客户端，连同按需启动的独立流服务进程共预留 320 页。两个客户端可跨命令保留各自的 Node Slot、异步读写流和 `file mmap` 可写视图。`cargo xtask test-shared-writers --release` 覆盖双向跨页写入、Node 与映射一致性、独立解除映射及 Scope 回收。`STREAM FAULT PASS` 和 `STREAM SERVER PASS` 分别验证客户端和流服务进程在有未领取结果时崩溃，另一端仍能领取结果，重新挂接后可读取已完成的写入。`INFLIGHT WRITE PASS` 覆盖流服务进程取出跨页请求后、Node 调用前的取消，以及 Node 写入成功但尚未发布完成结果时的崩溃。映射期间拒绝 unlink 和短作业 exchange。`tmp-stream` 拥有通道和请求处理逻辑，init 仍负责逐条调度、Node 存储和 pager；尚未验证存储进程独立崩溃和写入过程中断的恢复。

1. **独立 vfsd 边界**：Server 的受监督 vfsd 进程通过 `dev.blk.0` Slot 和只读队列挂载 ext4 或 FAT16，提供 `vfs.root` 文件读取、目录分页、文件流和 `statfs`。`open_pager` 由 vfsd 按页对齐范围导出两个同源只读视图，分别用于客户端映射和 Node 读取。每次最多 16 页，同时最多 4 个会话；init 通过事件通道核对供页顺序，关闭通道后 vfsd 回收会话。`cargo xtask test-file-owners --release` 覆盖 ext4 跨页、非零偏移、冷首页和连续重开。`cargo xtask test-vfsd-recovery --release` 验证持有映射时块驱动崩溃和 vfsd 自身崩溃两条路径：旧流及旧 pager lease 失效、新流和映射恢复、Scope 回收。`realm vfsd crash-mapped /pages.txt` 仅触发 vfsd 异常，块驱动代次保持不变。通用 `fs` 服务、未映射区间的读缓存和无 `vfs.root` 时的 pager 仍在 init 内。
2. **长生命周期文件 owner**：Server 的 ash 可用 `file open /etc/motd`、`file read 1 0 16`、`file close 1` 跨命令使用只读根卷。`file create /tmp/note`、`file write 2 0 4142` 和 `file open /tmp/note` 通过当前挂载的 tmpfs Node 创建、按十六进制写入和重新打开。每个文件有独立子 Scope，本地会话最多同时打开两个，每次读写最多 448 字节。`file exchange 1 2 write 0 4141 write 2 4242` 启动两个短生命周期的 EL0 客户端，各自只取得对应文件的 Node Slot。`file unlink 1 --approve` 删除时核对原始文件 ID 和名字。已验证关闭隔离、同名重建后旧句柄不能再删除或写入，以及旧句柄失败时新句柄仍可完成写入。可写 Node 服务端仍由 init 托管。
3. **多文件/多 stream 并发**：只读根卷和已挂接的 tmpfs 句柄均可用 `file submit <id> <offset> <len>` 提交读取，再用 `file next <id>` 按流领取 FIFO 结果。只读根卷还支持 `file batch 1 0 3,2 4094 4`，每流最多 2 条未领取请求。常驻 tmpfs 客户端可用 `file submit-write <id> <offset> <hex>` 提交写入，每流读写合计最多 4 条未领取请求。满队列返回 `SHOULD_WAIT`，空队列领取返回 `BAD_STATE`。`cargo xtask test-shared-writers --release` 覆盖双客户端独立 FIFO、跨页写入、队列满时的背压、单侧带未领取结果 detach 后另一端继续工作，以及短作业 `file exchange` 中同一 inode 的双向映射可见性。`cargo xtask test-file-owners --release` 已验证双进程 tmpfs 读写、单侧断点异常、原句柄复用、流和映射重开及 Scope 回收。仍需验证可写服务端异常时未完成请求的回收；块设备读取仍同步执行。
4. **独立 writeback thread**：tmpfs 的协作式 pager 对临时错误按页最多重试三次，`sync` 和命令结束时重新收集脏页并有界排空，持续写脏或永久失败返回错误。`WritebackWorker` 已提供明确的 pending/running 状态、单步调度契约，并由 `TmpPager` 的 tick/sync/shutdown 共用。boot 自测覆盖独立 EL0 线程启动失败、等待超时禁止复用栈、空批次通知导致的受控退出、旧队列拒绝提交及确认 `TERMINATED` 后重启。受控退出不是 CPU 异常；未处理的 EL0 异常会终止整个进程，仍需进程级回收和跨服务边界验证。
5. **FAT 文件系统**：`axon-vfsd` 的只读 provider 支持内存 FAT、FAT16、tmpfs 和 ext4。系统启动时探测块设备并与 `MountPlan` 校验。`cargo xtask test-mounts --release` 已在本地 QEMU 验证真实 FAT16 根卷启动、`fs mount`、目录枚举、跨页读取、pager、独立流及拒绝可写挂载。Windows 使用 WSL 中的 `dosfstools` 和 `mtools` 制作测试卷。FAT16 写入仅有库和 ESP 测试覆盖，系统 provider 仍是只读的。
6. **更完整的文件协议面**：tmpfs 的 `unlink`、`rename`、`link` 和 `symlink` 已有实现、单元测试及 Kernel/AXI 验收；通用跨挂载点权限、循环和并发语义仍未形成完整验收。现有实现集中在 mount、lookup、read/write、stream、mmap、目录枚举和 tmpfs 操作。
7. **通用文件系统插件边界**：后端无关的 provider 数据类型和只读接口已落在 `axon-vfsd`，但 ext4/tmpfs/FAT 仍不是由独立 fs plugin process 通过 generic `axon.fs.Filesystem` provider 机制组合出来的通用路径；进程边界与服务接入仍未完成。

### T2.10 netd

1. **独立 netd 边界**：当前 net、net.socket、net.resolver 和网络轮询主要仍在 init/service host 内；尚未拆为独立 netd process/Realm。
2. **独立网卡驱动接缝**：netd 与 virtio-net 之间尚未通过独立 driver 的通用 Resource、IRQ 和 Channel 生命周期连接。
3. **网络替换的通用 process handoff**：当前已验证 Slot 层替换后已有受限 Slot 可建立新连接；尚未实现通用 process-level netd handoff/状态迁移。

### T2.11 journald 与 logd

1. **独立进程边界**：server 已引入受监督的 logd 进程；journald 仍需独立部署和监督。
2. **动态 retention**：已支持逻辑保留边界和元数据持久化（`fc11f4f`），不等于物理空间回收。
3. **segment reclamation**：尚未完成安全的段回收/重用、崩溃恢复、并发 reader/follower 处理和完整 Scope/磁盘记账。
4. **日志与内核 debuglog 的独立汇聚路径**：现有路径仍受同进程和固定卷实现约束，尚未完成独立 logd 的完整拉取、合并、分段写回和生命周期验收。

### T2.12 ash v0

1. **通用资源调用**：当前 `call` 和带附件路径对 fs 做了较多专门限制；尚未允许在相同安全边界下对任意资源、Slot、Channel 和 handle 进行通用、有界、类型检查的动态调用。
2. **通用 typed pipeline**：完整类型化管道明确推迟到 M5；M2 只完成 ash v0 的受限动态调用和文件管道，不能将其标成已完成的完整 ash。

### T2.13 profiles 与 bundles

1. **完整 profile composition**：已有 `packages`、`launch` 和 `process_bundles`，尚需统一内建服务和进程包的组合与授权模型。
2. **boot profile 的长期服务集合**：boot 目前主要承担一次性探测/自测路径；路线图期望的 base bundle 中 realmd、logd、devmgr、驱动和 vfsd 的长期独立服务组合尚未实现。
3. **bundle 到独立 process 的启动链**：bundle 中声明的 plugin 尚未统一变成可监督的 process/Realm 实例，尚未完成从编译产物、Manifest、资源分配到启动回报的通用链路。
4. **profile 资源与权限组合**：已校验内建 virtio 驱动的硬件授权，普通进程包默认拒绝平台资源。尚需按插件组合文件与网络权限，并支持 bundle 层的细粒度授权。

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
