# 构建、测试与调试

工具链固定在 `rust-toolchain.toml`：`nightly-2026-10-01`。内核目标为
`aarch64-unknown-none-softfloat`。开发机需要 rustup、QEMU、curl、tar；
源码调试需要支持 aarch64 的 GDB。Mac 上本阶段实测 QEMU 11.1.2、
RustRover 2026.2.3，固件使用 QEMU 自带的 edk2。

## 常用命令

在仓库根目录运行：

```sh
cargo +nightly-2026-10-01 xtask build
cargo +nightly-2026-10-01 xtask run
cargo +nightly-2026-10-01 xtask run --accel tcg
cargo +nightly-2026-10-01 xtask test
cargo +nightly-2026-10-01 xtask test --release
cargo +nightly-2026-10-01 xtask test-devices --release
cargo +nightly-2026-10-01 xtask test --accel hvf
cargo +nightly-2026-10-01 xtask check-arch
```

`test-devices` 在独立测试卷上运行 Minimal 和 Server，包含驱动故障注入。进入 ash 后可用
`realm driver scope dev.rng.0` 查看驱动域的实际用量（`used`）与委派给进程的配额（`delegated`）。
在测试机执行 `realm driver crash dev.rng.0` 后再次查询：前三次重启后记账应与最初一致，
第四次会触发熔断，RNG 在本次启动中不再可用，域内已用和委派配额均应归零。
`realm scope` 显示根域记账。正常运行时驱动域的 `used.objects` 为 4（IRQ、队列 VMO、pin、进程控制器），
`used.phys_pages` 是 DMA 队列页数：根盘、日志盘、RNG 各一页，控制台和网卡各两页。
`delegated.phys_pages` 是驱动进程的页数上限（分别为 20 和 24），不是队列占用。

在可信 ash 控制台用 `realm ls` 查询当前代号，再执行 `realm driver replace --approve dev.rng.0 1 next`。
命令只接受引导包内与该设备对应的 `original` 或 `next`，不接受路径。普通镜像提供 `virtio-rng.next`，
每次最多向设备请求 128 字节；用 `call dev.rng.0 read {"len":510}` 可验证分批读取。
成功后代号加一，`restarts` 不变。若没有其他重启，可用 `realm driver replace --approve dev.rng.0 2 original` 切回。
`--approve` 仅表示本次本地操作的明确确认，不提供远程身份认证。

切换期间服务循环暂停接收新命令。新旧进程不能同时拥有同一硬件队列；旧进程退出并重置设备后才启动候选。
候选启动失败时，监督进程重新加载上次成功的镜像，保留原 Slot、代号和驱动域，不保留旧进程内存或在途 I/O。
仅 `test-devices` 的测试镜像包含故意返回错误启动应答的 `virtio-blk.next`，用于验证日志盘回滚后可继续写入。

`events device/added` 显示启动时按槽位顺序枚举的设备，Minimal 为 4 个，Server 为 5 个。
`device/added` 和 `device/removed` 是受保护的系统通知，载荷见 `axi/axon.events.axi`，包含路径、兼容类型和可选 IRQ。
驱动重启、替换或熔断不改变设备清单。关机时先解绑驱动并撤销槽授权，再逆序移除设备，逐条核对订阅回调。
ash 的 `events` 保留最近 64 条通知；普通 Bus 客户端不能发布或持久化这些系统事件。

Apple Silicon 的普通启动默认 HVF，其他宿主默认 TCG；测试默认 TCG。
TCG 测试使用固定指令时钟 `-icount shift=3,align=off,sleep=off`，验证虚拟计时与
唤醒逻辑，避免宿主暂停 vCPU 导致偶发超过一个 tick。该模式不能用于硬件性能结论；
QEMU 也不模拟真实每指令周期（见 [icount 说明](https://www.qemu.org/docs/master/devel/tcg-icount.html)）。
`xtask test --wall-clock` 可复测普通 TCG 时钟，日志增加 `-wall-clock` 后缀。
HVF 测试、普通 `run` 和 GDB 的时钟不变；多核并发与性能验收另行使用正常时钟。
`run --gdb` 强制 TCG，并在 TCP 1234 等待调试器；`--release`、`--smp N`、
`--mem 2G`、`--cmdline 'log=debug'` 可以组合使用。M0 只调度启动 CPU。
运行结束可在 IDE 停止任务或向终端发送 Ctrl-C。

Limine 12.9.4 下载到 `target/limine`，每次使用前校验固定 SHA-256。
ESP 在 `target/esp`。`xtask clean` 删除这两个目录，保留 Cargo 产物与日志。
首次启动的下载与编译需要额外时间；固件的启动倒计时已关闭。

## 进程插件组合

```sh
cargo xtask run --profile minimal --composition examples/process-profile.yml --release
```

`--profile` 选择虚拟设备，`--composition` 指定完整 YAML，基础 `bundles` 顺序必须与设备配置一致。
`drivers` 按服务键声明 `plugin`、`slot`、`irq` 和 `dma_pages`。自定义组合省略该字段时继承所选 profile；
显式列表必须完整匹配当前 QEMU 设备布局，不能交换两块盘、重复服务或扩大授权。Boot 只有 RNG，
Minimal 有 RNG、根盘、控制台和日志盘，Server 再加网卡。打包器按固定顺序编码 `drivers.bin`，
内核与 init 用同一校验器复核，内核还比对设备 ID 和 DTB IRQ。普通进程包不能请求平台 IRQ 或 DMA 签发句柄。
每个驱动域只能认领一个槽，申请对应中断和一组指定页数的 DMA 队列。旧队列物理页未释放时不能再次申请。
自定义组合按配置文件内容摘要使用独立日志盘，不会重放默认 `minimal` 的补丁。
`examples/process-profile.yml` 通过 `process_bundles: [probe]` 引入
`bundles/probe/processes.yml`。其中 `packages` 选择要打包的 `user/<名称>/plugin.toml`，
`launch` 指定启动项和按 8 字节对齐的 AXI 配置字节。两项也可直接写在组合文件中；
重复包名、重复启动和未打包的启动项会导致构建失败。`binary` 必须是用户态构建产生的扁平文件名。

示例先声明消费者，运行时先启动提供方。消费者通过 `Ctx::remote_slot` 调用 `telemetry`，
检查 `41` 的结果为 `42`。在 `ash>` 下可继续验证：

```text
slot ls
slot describe hello
call hello greet {"name":"Axon"}
slot describe telemetry
call telemetry increment {"value":41}
events service/added
exit
```

`realm remove telemetry-provider` 从当前运行组撤下该进程，按依赖逆序停用必选消费者并使其进入 `pending`，
可选消费者继续运行。`realm add telemetry-provider` 用原配置重新加入，按依赖顺序恢复消费者和保留的 Slot。
这两个命令只改变当前启动会话，不能引入 profile 未启动的包，也不用于 `logd` 或持有硬件资源的进程。
`realm replace telemetry-provider` 用原包和原配置启动新进程，健康检查通过后换绑已有 Slot，再释放旧实例。
用 `realm ls` 查看代数和重启次数，用 `events service/rebound` 查看换绑事件。此命令不写入补丁层，
默认不迁移状态，不支持声明硬件资源的进程。`realm replace net` 仍走网络服务专用路径。
同一进程提供多个服务时，`slot_rebind_batch` 一次提交所有绑定；任一校验失败都不发布候选端点。
可用 `call telemetry.stats total {}` 从独立的只读统计接口核对 `telemetry` 的调用计数。
在 `plugin.toml` 的 `[lifecycle]` 中声明 `handoff = true` 可让普通替换自动迁移状态，`telemetry-provider` 已启用。
打包时策略写入 BootFS 的 `<name>.handoff`，不改变 `Manifest@1`；单独导出该格式无法携带策略，会报错。
也可用 `realm replace --handoff <name>` 显式要求迁移。替换时用 `slot_quiesce(slot, 1)` 暂停新路由，
保留旧绑定，等待已接收的调用和延迟回复排空。迁移通过生命周期 RPC 将旧实例的 VMO 快照交给候选实例，
导入和健康检查成功后再发布。用 `call telemetry calls {}` 比较替换前后的计数。暂停期间新调用返回
`SHOULD_WAIT`；无附件的 AXI 调用可在超时保护下用 `wait_for_admission()` 等待，不重发已提交请求。
若排空超时或迁移失败，`slot_quiesce(slot, 0)` 恢复原绑定，不改变代数。该操作需要 Slot 的 `MANAGE` 权限。
`events instance/state` 显示进程实例 ID。使用该 ID 提交单个 `Set` 操作，配置是 8 字节对齐的 AXI 字节串。例如：

```text
call --approve realm apply_patch {"realm":0,"patch":{"layer":"runtime","operations":[{"Set":{"instance":9223372036854775808,"config":[1,0,0,0,0,0,0,0]}}]}}
call hello greet {"name":"Axon"}
patch ls
patch revert 1
```

示例假设 `hello-service` 的 ID 如上、补丁返回 ID 1；实际以本次启动和提交结果为准。配置 1 将 `Hello` 改为 `Welcome`。
AP2 日志按包名保存配置，撤销恢复上一层或 profile 默认值。重启只应用最终配置，不重放历史进程启动。

`hello-service` 在 `[lifecycle]` 中声明 `hot_config = true`。打包器将此开关写入 BootFS 的
`<name>.hot_config`，不改变 `Manifest@1`。realmd 排空服务调用后通过 `Instance.reconfigure`
更新配置，持久化成功才恢复调用。若写盘失败，先传回旧配置；若无法恢复，则撤下该代，由监督器按已提交配置重新启动。
正常更新和撤销不换进程、不改变代数。插件须在 `Plugin::reconfigure` 中先校验再更新，拒绝时保持原状态，
并支持重新应用旧值；`Ctx::config` 仍是启动时的快照。未声明此开关时，`Set` 继续使用替换重启。
该开关不适用于声明硬件资源或拦截器的包。

与临时 `realm remove/add` 不同，审批后的单操作 `Remove` 和 `Add` 用 AP3 按包名保存成员状态。
`Remove` 使用本次启动的实例 ID；`Add` 只接受与 BootFS 原始清单完全相同的已撤下成员，配置仍由 profile 和 AP2 决定。
例如在上述组合中（先用 `events instance/state` 核对 ID）：

```text
call --approve realm apply_patch {"realm":0,"patch":{"layer":"runtime","operations":[{"Remove":{"instance":9223372036854775808}}]}}
call --approve realm apply_patch {"realm":0,"patch":{"layer":"runtime","operations":[{"Add":{"manifest":{"name":"hello-service","plugin":"hello-service","provides":[{"key":"hello","protocol":"example.Hello@1"}],"injects":[],"restart":"Never","config":[],"intercepts":[],"resources":[]}}}]}}
```

用 `patch revert <补丁 ID>` 撤销一层。启动时只应用最终成员状态；未启动的成员代数为 0，必选消费者等待依赖恢复。
`Replace` 以 `instance` 指定原实例，以 `manifest` 指定 BootFS 中的目标包和新配置。不同于临时的 `realm replace`，
审批后会记录到 AP4。示例组合额外打包了 `bonjour-service`，但默认不启动它：

```text
call --approve realm apply_patch {"realm":0,"patch":{"layer":"runtime","operations":[{"Replace":{"instance":9223372036854775808,"manifest":{"name":"bonjour-service","plugin":"bonjour-service","provides":[{"key":"hello","protocol":"example.Hello@1"}],"injects":[],"restart":"Never","config":[0,0,0,0,0,0,0,0],"intercepts":[],"resources":[]}}}]}}
call hello greet {"name":"Axon"}
```

原实例名、ID 和服务 Slot 不变，回复变成 `Bonjour, Axon!`。启动时按最终包和配置加载，不重放历史迁移。
目标包必须保持相同的服务、依赖、重启和 handoff 策略，不能引入硬件权限或拦截器，不支持替换 logd。
声明 handoff 的进程在线替换时通过 VMO 迁移状态；日志只保存包选择和配置，不保存易失状态。

把针对不同包的 `Set`、`Remove`、`Add`、`Replace`、`Intercept`、`Unintercept` 放入同一个 `operations` 数组即可申请进程批量补丁。
整批只审批一次，写入一条 AP4 记录（含头和校验最多 468 字节），返回一个 ID，按该 ID 整批撤销。
除同一拦截器包操作不同服务键外，同一包重复出现、目标不受支持或记录过大时整批拒绝。已授权的 `fs`、`devmgr`、`net` 和
`net.resolver` 内建 Slot 也可作为拦截目标，并与进程操作共用排空、持久化和回滚路径。先准备候选进程，再按依赖逆序暂停服务；
写盘失败会恢复原配置并丢弃候选进程。写盘成功后按已提交状态恢复运行，依赖未就绪的消费者进入 `pending`。
事务保证日志整批重放，不保证插件在 `apply` 中自行触发的外部副作用可撤销。
`examples/process-profile.yml` 还声明了 `hello-counter`。拦截器包可在 `[intercept]` 中声明一个或多个目标，
不能同时声明依赖、服务导出、硬件资源或配置。目标必须是同组的进程 Slot，协议必须一致。
启动时默认不挂载。用 `events instance/state` 查找 `hello-counter` 的 ID，替换以下示例中的数字：

```text
call --approve realm apply_patch {"realm":0,"patch":{"layer":"runtime","operations":[{"Intercept":{"key":"hello","instance":13835058055282163712}}]}}
call hello greet {"name":"Axon"}
realm count hello-counter
call --approve realm apply_patch {"realm":0,"patch":{"layer":"runtime","operations":[{"Unintercept":{"key":"hello","instance":13835058055282163712}}]}}
```

单操作 AP5 和批量 AP4 按提交顺序解析同一包名和服务键的挂载意图，支持 `patch revert <ID>`，不保存进程内计数。
例如将 `hello-counter` 的 `Intercept` 和 `hello-service` 的 `Set` 放入同一补丁，写盘失败会同时恢复原配置和路由，
重启时两者也会一起重放。可在 profile 或 bundle 的 `launch` 中写 `{package: hello-counter, intercept_position: 0}`。
位置按目标服务分别从 0 开始，0 最先收到请求；未指定位置的拦截器按声明顺序填补空位。每条链最多 8 项，
重复、超出链长度或在普通服务上指定位置会导致打包失败。挂载先后不改变顺序，重启时重新分配绑定 ID。
`realm ls` 显示状态和重启次数；`realm count` 只适用于 `demo-counter` 二进制。
多目标示例见 `user/hello-audit/plugin.toml`。每个目标独立启动进程、分配实例 ID、监督和计数。
用 `events instance/state` 查找 `hello-audit:hello` 和 `hello-audit:telemetry.stats`，补丁中的 `instance`
必须与 `key` 配对；`realm count hello-audit:hello` 只查看第一条路由。多目标包用
`{package: hello-audit, intercept_positions: {hello: 0, telemetry.stats: 0}}` 分别设置位置，不能同时使用 `intercept_position`。
打包器将排序结果写入启动清单的配置字节，每个目标一字节；这些字节由 realmd 校验，不传给拦截进程。
`cargo xtask test-plugins --release` 用同一日志盘启动八次，验证交互、跨包替换、配置和成员重放、批量撤销、拦截器混合事务及正常退出。

`cargo xtask test-file-owners --release` 在 Server 中验证跨命令文件句柄、独立 EL0 客户端和故障回收。完整的 `cargo xtask test-mounts --release` 还会验证 FAT16 根卷和挂载配置。手动复现时，在新启动的 ash 中依次运行：

```text
file create /tmp/note
file open /tmp/note
file exchange 1 2 write 0 4141 write 2 4242
file exchange 1 2 fault-read 0 2 write 2 4344
file read 1 0 4
```

`fault-read` 在对应的隔离客户端成功读取后触发断点。另一端应返回 `wrote 2`，原句柄应读到 `[65, 65, 67, 68]`。这两次写入不是原子事务。

可写 `/tmp` 挂载时，init 用 `mmap-client` 镜像启动独立的 `tmpfsd`，启动日志为 `tmpfsd: storage process online slots=17`。init 管理命名空间、配额和每个非空普通文件的子 Scope，只向服务进程传递具有 READ、WRITE 和 TRANSFER 权限的匿名 VMO。`tmpfsd` 持有数据句柄，通过私有 Endpoint 按文件代号执行读写和释放。普通 I/O、pager 填页和写回线程都使用该接口，单次最多传输 4088 字节。

`file fault-storage` 在存储进程中触发断点。init 保留每个存活 VMO 的恢复句柄，收到异常后销毁旧进程及端点所在的 Scope，启动新进程，重新授权全部存活文件并更新远端代号。成功时显示 `storage recovered files=N`，其中 N 是登记的存储数量，不是打开的句柄数。恢复不复制文件数据，也不自动重放未确认的写入。`cargo xtask test-shared-writers --release` 的 `TMP STORAGE RECOVERY PASS` 覆盖双客户端、共享映射和两个不同文件在扩容后的恢复。

`file fault-storage-write <id> before|after <offset> <hex>` 仅用于没有活动映射时的单次、文件范围内覆写。`before` 在写 VMO 前中断，`after` 在写入后、回复前中断。两者均报告 `storage write uncertain`，恢复后用 `file read` 核实数据。普通未映射 Node 写入无法确认时返回 `FsError::Io { code: 0x54530001 }`，不再误报空间不足。`cargo xtask test-tmp-storage --release` 的 `TMP STORAGE WRITE PASS` 检查跨页数据、另一文件隔离及 Scope 回收；不保证多次 IPC 组成的写入是原子的。

每次 `tmpfsd` 崩溃最多尝试三次重启。全部 VMO 登记完成后才发布新进程和文件代号；耗尽预算后不再轮询重试，保留原 VMO。`file storage-status` 显示当前状态和最近一轮尝试次数；离线时未映射文件的后端读写返回 `FsError::Io { code: 0x54530002 }`。`file resume-storage` 仅在离线时启动新一轮恢复。测试命令 `file fault-storage-restart 2` 和 `file fault-storage-restart 3` 分别在前两次、前三次重启登记首个文件后模拟失败；需要至少一个非空文件。`cargo xtask test-tmp-storage --release` 验证重试成功、熔断、手动恢复及资源计费。

`TMP OFFLINE WRITEBACK PASS` 在两个已驻留页面上跨页写入。后端离线时，`file map-write` 返回 `Status(-9)` 表示尚未写回，映射内容可能已改变；新的冷页访问会被拒绝。`file munmap`、`file close` 和 `exit` 不会丢弃未写回的数据。关闭客户端后映射由文件句柄保留，执行 `file resume-storage` 后可重试 `file detach` 或 `file close`，成功后才释放映射。

`file fault-writeback <id> before|after <offset> <hex>` 要求先挂接、映射并读入目标页。它在写回最后一段 IPC 时让 tmpfsd 在写入前或回复前崩溃。重启后按段读回，`verified` 统计已匹配的段，`repaired` 统计补写的段。完整页分为 4088 和 8 字节两段，短尾页可能只有一段。`cargo xtask test-tmp-storage --release` 检查两种崩溃时机及解除映射后的后端内容。

`file fault-writeback <id> retry 4095 6667` 在首次写回和补写批次各中断一次。先将两个页面读入，确保偏移 4095 的原字节不是 `66`（十六进制），否则无需补写，第二次故障不会按预期触发。`TMP BATCH RETRY PASS` 分别检查补写回复丢失和最终恢复的读回计数，以及解除映射后的跨页内容。

公开 `/tmp` 最多有 16 个目录项，共享 16 KiB 逻辑容量。硬链接共享存储；扩缩容时第 17 个槽位允许新旧 VMO 短暂共存，失败时保留原数据和配额。空文件、符号链接和启动时的私有根不申请文件 VMO。`cargo xtask test-shared-writers --release` 的 `TMP STORAGE PASS` 检查稀疏扩容、重新打开、删除并关闭后的 Scope 回收。

`file attach 1` 和 `file attach 2` 分别为两个 tmpfs 句柄启动常驻 EL0 客户端，每个句柄预留 320 页（客户端和独立流服务进程各 160 页）。`file read`、`file write` 复用各自的 Node Slot，同步返回结果。首次提交时启动 `tmp-stream`，由它创建 Channel、解析请求、通过仅允许读写的 Node 路由访问文件并发送完成结果。`file fault-stream 1` 在流服务进程内触发断点，回收该句柄的客户端和服务进程；用 `file attach 1` 重新挂接。

仅在测试文件上使用 `file fault-before-write 1 0 4142` 和 `file fault-after-write 1 0 4142`。前者在取出请求、尚未调用 Node 时中断；后者会实际写入 `AB`，在返回完成结果前中断。两者均可能返回 `Status(-14)`，不能据此认定写入失败。主机不会自动重放，请重新挂接并读取目标范围确认结果。

要异步提交读写，可在挂接后运行：

```text
file submit-write 1 0 5152
file submit 1 0 2
file submit 2 2 2
file next 2
file next 1
file next 1
```

`file submit-write <id> <offset> <hex>` 和 `file submit <id> <offset> <len>` 只确认入队，返回 `queued pending=N`。`file next <id>` 按该客户端的 FIFO 顺序领取结果。上例两个队列互不阻塞，三次领取依次得到 `[67, 68]`、`wrote 2`、`[81, 82]`。每个客户端读写合计最多 4 条未领取请求，满队列再提交返回 `SHOULD_WAIT`（`Status(-8)`），空队列领取返回 `BAD_STATE`（`Status(-6)`）。

`file detach 1` 丢弃该客户端的未领取结果，释放进程及路由 Scope，保留句柄并恢复原来的读写路径；另一端仍可继续领取和提交。`file close 2` 连同第二个客户端一起关闭。资源不足时先 detach 再执行另需创建进程的 `file exchange`。

对同一非空可读写文件执行 `file mmap 1`、`file mmap 2`，再用 `file map-write 1 0 4142` 和 `file map-read 2 0 2` 验证 `[65, 66]`。视图跨命令保留，与普通 Node 读写共享数据。`file munmap 1` 仅解除第一份映射，detach、close 和客户端故障也释放对应视图。最后一个视图释放前不能扩展文件、改变权限、unlink 或对同一文件执行 `file exchange`。

在上面的两个句柄关闭前，执行 `file exchange 1 2 map-write 0 5859 map-write 2 5a57`。两个 EL0 进程各自取得同一 tmpfs inode 的可写映射，写完后通过 IPC 只交换偏移和长度，再从各自的映射读取对方写入的内容，并与 Node 读取结果比对。预期输出 `parallel 1/2: mapped 2 peer [90, 87]; mapped 2 peer [88, 89]`。写入范围必须位于已有文件内且互不重叠。映射只在本次命令中共享，结束时排空写回。`cargo xtask test-shared-writers --release` 覆盖跨页、尾页、重新映射、参数拒绝、关闭隔离和 Scope 回收。

`call fs mount` 的 `open_stream` 或 `mmap` 读写批次可追加 `| fault {}`。该测试指令在客户端完成批次、通道或映射仍存活时触发断点。服务端应报告 `call: Status(-14)`，而不是把异常当作成功返回。`test-file-owners` 检查异常后的重新打开、写回计数、尾页边界和 Scope 配额；tmpfs 内容仅在本次启动期间保留。
`cargo xtask run --release` 在启动自测中重复验证跨进程调用、逆序释放、失败回滚和 Scope 统计。
新增接口时在 `axi/` 中提供 AXI 声明，由用户态构建生成绑定和发现索引；新增进程在
`user/Cargo.toml` 中注册二进制，使用 `#[axon_plugin::plugin]`、`axon_plugin::main!` 和
`Ctx::provide_remote`。进程组按清单监督进程，失败重启示例见 `user/telemetry-provider/plugin.toml`。内建 fs 计数器仍走原有专用路径。
进程服务的 `ash` 调用只支持无附件、不需要审批的方法。向内建服务授予 Slot 不意味着
所有同进程服务已具备常驻请求循环；示例使用的是独立提供方。

固件依次从 Homebrew QEMU、`/usr/share/AAVMF/AAVMF_CODE.fd`、
`/usr/share/qemu-efi-aarch64/QEMU_EFI.fd` 查找，也可通过 `AXON_EDK2` 指定。
Linux CI 使用 Ubuntu 24.04 的 `qemu-system-arm` 与 `qemu-efi-aarch64` 包。

## RustRover

1. 打开根目录 `Cargo.toml`，先执行一次 `cargo +nightly-2026-10-01 xtask build`，
   确保 Remote Debug 的符号文件存在。
2. 在运行配置中选择 **Debug Axon aarch64**，执行 Debug。
   它同时启动 **QEMU aarch64 (gdb)** 和 **Kernel Remote Debug**。
3. 调试器自动断在汇编入口 `kmain`。在 `kernel/src/main.rs` 的 `kernel_main`
   与 `sched::init(boot_context)` 调用处设置源码断点，恢复运行，再单步进入
   `kernel/src/sched/mod.rs`。Variables 可查看 `boot` 等局部变量。
4. 结束时在 Stop 菜单选择 **Stop All**，同时结束 QEMU 与 GDB。

三个配置保存在 `.run/`。Shell Script 通过 `scripts/qemu-gdb.sh` 调用固定工具链，
优先使用 rustup 的 Cargo，避免开发机的 shell 包装器影响构建。
Remote Debug 使用 `scripts/aarch64-gdb`，它启动
`/opt/homebrew/bin/aarch64-elf-gdb -nx`，不加载用户的 dashboard 初始化脚本。
需要其他 GDB 路径时，可设置 `AXON_GDB` 环境变量。
连接目标为 `localhost:1234`；GDB 最多重试 120 秒，允许 QEMU 的构建和启动稍后完成。

调试配置采用 debug ELF。调试会话运行时应保持 ELF 与 QEMU 镜像一致；修改代码后停止
两个任务，再重新 Debug。IDE 的代码分析目标可选择 `aarch64-unknown-none-softfloat`，
避免使用宿主目标时将 `target_os = "none"` 的代码显示为未启用。

命令行调试也可在一个终端运行 `xtask run --gdb`，另一个终端运行：

```sh
scripts/aarch64-gdb target/aarch64-unknown-none-softfloat/debug/axon-kernel \
  -ex 'target remote localhost:1234' -ex continue
```

## 验证与日志

```sh
cargo +nightly-2026-10-01 fmt --all --check
cargo +nightly-2026-10-01 test --workspace
cargo +nightly-2026-10-01 clippy --workspace --all-targets -- -D warnings
cargo +nightly-2026-10-01 clippy -p axon-kernel -p axon-syscall -p axon-sys \
  --target aarch64-unknown-none-softfloat -- -D warnings
```

`xtask test` 将串口保存到 `target/ktest-<accel>-<profile>.log`，
要求每个 BEGIN 都有结果、SUMMARY 计数一致、QEMU 正常退出且零失败；
超过 120 秒会终止并回收 QEMU。`--inject-failure` 用于检查失败传播，预期返回 1，
仍会执行失败用例之后的检查。正常启动不执行这些测试。
panic 日志可通过 `cargo +nightly-2026-10-01 xtask symbolize < serial.log`
还原源码位置；release 日志需加 `--release`。

`.github/workflows/kernel.yml` 在 push / pull_request 执行宿主检查、架构边界检查、
TCG debug/release ktest 和故障注入检查，并上传串口日志。
本仓库当前没有 Git remote；M0 使用 act 在 Linux arm64 容器完整执行该工作流，
这不代表已有远程 GitHub Actions 状态。详细验收证据见
[实施记录](roadmap/PROGRESS.md)。
