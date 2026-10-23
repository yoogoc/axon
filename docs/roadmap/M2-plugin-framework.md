# M2：插件框架与基础服务

> 周期：10–12 周 ｜ 架构：aarch64 ｜ 前置：M1
> 一句话目标：**系统以 profile 启动：realmd 按依赖自动组合所有插件；有驱动、文件系统、网络、日志；插件可以热替换、截获，状态可通过 handoff 迁移。**

---

## 1. 范围

**做**

- `axon-rt` 异步执行器（基于 Port）
- AXI IDL：语法、编译器、线格式、Rust 代码生成、运行时 schema、兼容性检查
- `axon-plugin`：Plugin / Ctx / effect API，`process` 与 `colocated` 两种形态
- realmd：Realm 树、服务表、依赖解析、生命周期、重启策略、handoff、补丁层
- `axon-events`：五种分发模式、跨进程事件总线
- devmgr：设备树枚举、驱动匹配、资源分发
- 驱动：virtio 公共库、virtio-blk / net / console / rng（virtio-mmio 传输）
- vfsd：命名空间、路径解析、挂载、页缓存（兼任文件 pager）；tmpfs、ext4、fat
- netd：smoltcp、TCP/UDP、DHCP、DNS
- journald、logd
- ash v0、sysgraph v0
- 需要新增的内核接口：DMA 内存、`Paged` VMO 的完整 pager 协议

**不做**

| 内容 | 推迟到 |
|---|---|
| `wasm` 插件形态 | M5 |
| axfs（CoW 文件系统） | M5 |
| virtio-pci、PCI 枚举 | M4 |
| 完整 ash（类型化管道） | M5 |
| 内核 tracepoint | M5 |

---

## 2. 交付物

```
libs/
├── axon-rt/src/executor/      # 单线程执行器、Reactor（Port）、定时器、async IPC
├── axi/                       # 运行时：线格式编解码、Schema 类型、反射 API
├── axi-gen/                   # 编译器：解析 → 语义检查 → 生成 Rust / JSON Schema / Markdown
├── axon-plugin/               # Plugin trait、Ctx、#[plugin] 宏、宿主运行时
├── axon-plugin-macros/
└── axon-events/
axi/                           # 协议定义
├── axon.lifecycle.axi  axon.realm.axi  axon.events.axi  axon.dev.axi
├── axon.fs.axi  axon.net.axi  axon.log.axi  axon.journal.axi  axon.sysgraph.axi
services/
├── realmd/  devmgr/  vfsd/  netd/  journald/  logd/  ash/
plugins/
├── fs-tmpfs/  fs-ext4/  fs-fat/  demo-kvd/  demo-counter-interceptor/
drivers/
├── virtio-core/  virtio-blk/  virtio-net/  virtio-console/  virtio-rng/
profiles/
├── boot/  minimal/  server/
bundles/
├── base/  storage/  net/
```

---

## 3. 任务分解

### T2.1 异步执行器（6 天）

1. **Reactor**：每个服务线程拥有一个 Port；所有可等待对象（Endpoint 收消息、Notification、Channel 门铃、定时器、对端关闭）都 `port_bind` 到它，`key` 映射到 `Waker`。
2. **执行器**：单线程、协作式；`block_on`、`spawn`、`spawn_local`、`JoinHandle`；多线程服务可以每线程一个执行器。
3. **异步原语**：
   - `Endpoint::serve(handler)`：循环 `ipc_reply_recv`，每条请求派生一个任务（可配置并发上限）
   - `Client::call(msg).await`：发起调用并等待回复（底层使用独立线程或异步调用通知，见下）
   - `Timer::sleep`、`timeout(fut, d)`、`select!`
4. **异步 call 的实现**：`ipc_call` 是阻塞调用。为了不阻塞执行器，增加内核 syscall `ipc_call_async(slot, msg, port, key)`：调用立即返回，回复到达时向 Port 投递 `PacketKind::Reply`，执行器取回回复内容。这是对 DESIGN.md §2.9 的补充，需同步更新 syscall 表。

### T2.2 AXI IDL（12 天）

1. **语法**（手写递归下降解析器，错误信息带行列号）：
   ```idl
   package axon.net @1;

   import axon.common @1;

   /// TCP/UDP 套接字
   protocol Socket {
       @effect(write)
       connect(addr: SocketAddr, timeout_ms: u32) -> Result<Stream, NetError>;

       @effect(read) @idempotent
       local_addr() -> Result<SocketAddr, NetError>;
   }

   struct SocketAddr { ip: IpAddr, port: u16 }
   enum IpAddr { V4([u8; 4]), V6([u8; 16]) }
   resource Stream : channel<IoOp, IoDone>;
   ```
2. **类型系统**：`bool u8..u64 i8..i64 f32 f64 string bytes [T; N] vec<T> option<T> map<K,V>`、`struct`、带数据的 `enum`、`handle<Kind>`、`channel<A,B>`、`slot<Protocol>`、`Result<T, E>`。
3. **线格式**（小端、8 字节对齐）：
   - 定长部分按字段顺序排列；变长数据（`string`、`bytes`、`vec`）在定长部分放 `(offset: u32, len: u32)`，内容放在消息尾部的数据区
   - `enum` = `tag: u32` + 载荷
   - handle 不在字节流中，字节流里放 handle 表下标
   - 新版本只能在 `struct` 末尾追加字段；解码时忽略未知的尾部字段，缺失字段取默认值
4. **ProtocolId**：`xxh3_64("axon.net.Socket@1")`，低 32 位放入 `MsgHeader.protocol`。
5. **代码生成**：
   - Rust：每个协议一个 `trait SocketServer`（`async fn`）+ `SocketClient`（持有 Slot）+ 消息结构与编解码
   - 运行时 schema：`pub static SCHEMA: axi::ProtocolSchema`，含方法、类型、注解、文档注释
   - JSON Schema：每个方法的参数与返回值（M5 生成 MCP 工具描述）
   - Markdown 文档
6. **注解**：`@effect(read|write|destructive)`、`@idempotent`、`@requires_approval`、`@cost(cpu=…, io=…)`、`@deprecated("…")`、`@since(minor)`。
7. **兼容性检查**：`axi-gen check --baseline <git-ref>`：同一主版本内出现删除方法、修改字段类型、重排字段等破坏性变更时报错；接入 CI。
8. **反射 API**：`axi::describe(&slot) -> ProtocolSchema`；`axi::dynamic::{encode, decode}` 支持 JSON ↔ 线格式互转（ash 与 M5 的 MCP 需要）。

### T2.3 axon-plugin（8 天）

1. **API**（与 DESIGN.md §5.4 一致）：
   ```rust
   pub trait Plugin: Sized + 'static {
       type Config: axi::Message + Default;
       fn apply(ctx: &Ctx, cfg: Self::Config) -> impl Future<Output = Result<()>>;
   }

   impl Ctx {
       pub fn get<P: ?Sized + Protocol>(&self, key: &str) -> Result<Client<P>>;
       pub fn try_get<P: ?Sized + Protocol>(&self, key: &str) -> Option<Client<P>>;
       pub fn provide<P: ?Sized + Protocol>(&self, key: &str, server: impl Server<P>) -> Result<()>;
       pub fn intercept<P: ?Sized + Protocol>(&self, key: &str, i: impl Interceptor<P>, pos: Position) -> Result<()>;
       pub fn on<E: Event>(&self, mode: Mode, handler: impl Handler<E>) -> Result<()>;
       pub fn emit<E: Event>(&self, ev: E) -> impl Future<Output = Result<E::Output>>;
       pub fn effect<F: Future<Output = ()>>(&self, disposer: impl FnOnce() -> F + 'static) -> Result<()>;
       pub fn spawn(&self, fut: impl Future<Output = ()> + 'static);   // 任务也是 effect，卸载时取消
       pub fn config(&self) -> &Self::Config;
   }
   ```
2. **effect 落地**：`provide` / `intercept` 对应内核 Slot effect；`on` / `spawn` / `effect` 记在插件宿主的用户态 effect 栈中，卸载时宿主先逆序执行用户态 effect，再 `scope_dispose_ack`，最后内核逆序撤销内核 effect。
3. **形态**：
   - `process`：`axon_plugin::main!(NetPlugin)` 生成进程入口；宿主与 realmd 之间走 `axon.lifecycle.Instance@1` 协议（`apply`、`dispose`、`export_state`、`import_state`、`health`）
   - `colocated`：多个插件静态链接进同一宿主进程，各自拥有独立子 Scope 与 effect 栈；宿主通过 `axon_plugin::host!(A, B, C)` 声明
4. **`#[plugin]` 宏**：从属性生成清单片段（`inject`、`provide`），构建时与 `plugin.toml` 交叉校验，不一致则编译失败。

### T2.4 realmd（15 天）

1. **启动**：接管 init 的角色——内核直接启动 realmd（init 退役或只保留为测试入口），解析启动握手，从 bootfs 加载编译好的 profile。
2. **清单与补丁的预编译**：`plugin.toml`、`realm.patch.yml` 在构建期由 xtask 转换为 AXI 二进制（`axon.realm.Manifest@1`、`axon.realm.Patch@1`）放入 bootfs / 包中。运行时不解析 TOML/YAML（避免在 no_std 中引入解析器），运行时补丁一律通过 AXI 接口提交。
3. **Realm 树与服务表**：
   ```rust
   struct Realm {
       id: RealmId,
       parent: Option<RealmId>,
       scope: Handle<Scope>,
       services: BTreeMap<ServiceKey, SlotEntry>,  // 本层服务；查找时沿父链向上
       instances: BTreeMap<InstanceId, Instance>,
       patch_layers: Vec<PatchLayer>,
   }
   ```
   服务查找规则：先本 Realm，再父 Realm；子 Realm 可以用同名键遮蔽父 Realm 的服务（Agent 会话的受限视图就靠它）。
4. **依赖解析**：根据全部实例的 `inject` 建 DAG；拓扑序加载；检测到环时报告完整环路；可选依赖不参与排序，到位后触发 `service/added`。
5. **生命周期状态机**：`Pending → Loading → Active → Disposing → Disposed`，失败进入 `Failed`，按 `restart` 策略（`never | on-failure | always`，指数退避，带最大重试次数与熔断）。
6. **换绑与移除**：
   - `replace` 补丁 → 新实例启动并 `Active` → `slot_rebind` → 旧实例 dispose；依赖方不动
   - `remove` 补丁 → 依赖方级联进入 `Pending`（必选依赖）或收到 `service/removed`（可选依赖）
7. **handoff**：清单中 `handoff = true` 的插件，替换时：
   1. 新实例在影子 Scope 中 `apply`，但不发布服务
   2. 旧实例 `export_state() -> Vmo`（暂停接收新请求，排空在途请求）
   3. 新实例 `import_state(vmo)`
   4. `slot_rebind` 切换；旧实例 dispose
   5. 任一步失败则回滚：销毁新实例，旧实例恢复服务
8. **崩溃处理**：realmd 是所有插件进程异常 Port 的监督者；收到异常报告后销毁该实例 Scope 并按重启策略处理；内核 debuglog 记录崩溃现场。
9. **补丁层**：
   - 层次：profile → bundles → 主机层 → 运行时层（journal）→ 启动参数
   - `apply_patch(layer, ops)`：计算新组合树 → 与当前树求差 → 生成动作序列（启动、替换、移除、改配置、插入 / 摘除截获者）→ 按依赖顺序执行
   - `set` 改配置：插件可声明 `hot_config = true`，此时调用实例的 `reconfigure`，否则替换重启
   - 每次应用写入 journal，`revert_patch(id)` 生成逆操作
10. **对外接口**：`axon.realm.Manager@1`（list、describe、apply_patch、revert_patch、create_child_realm、dispose_realm）、`axon.sysgraph.Graph@1`（v0：Realm 树、实例状态、Slot 与截获链、Scope 配额）。

### T2.5 axon-events（5 天）

- 事件以 AXI 定义（`event LinkUp { iface: string }`），名字为 `领域/名称`。
- 进程内：五种模式（emit / waterfall / parallel / serial / bail）；`waterfall` 处理函数签名为 `async fn(ev, next) -> Output`。
- 跨进程：realmd 内置事件代理 `axon.events.Bus@1`，按 Realm 作用域路由；订阅登记为 effect。
- `durable` 事件同时写入 journald。
- 内置事件：`service/added`、`service/removed`、`service/rebound`、`instance/state`、`patch/applied`、`fs/mounted`、`net/link-up`、`net/link-down`。

### T2.6 新增内核接口（4 天）

| syscall | 作用 |
|---|---|
| `vmo_create_contiguous(resource, size, align)` | 分配物理连续内存（DMA 缓冲区），需要 `Resource(DMA)` |
| `vmo_pin(vmo, offset, len) -> [PhysAddr]` | 锁定页面并返回物理地址供设备使用，需要 `Resource(DMA)`；`vmo_unpin` 释放 |
| `ipc_call_async(slot, msg, port, key)` | 见 T2.1 |
| `pager_create(port)` / `vmo_create_paged(pager, size)` / `vmo_supply` / `vmo_fail` | 完整 pager 协议：缺页请求、预读、写回通知（脏页） |
| `endpoint_create(scope, protocol_id)` | 创建带协议标记的 Endpoint（M1 已有，确认语义） |

没有 IOMMU 时，DMA 能力等价于任意物理内存访问，因此 `Resource(DMA)` 只发给驱动，并在 sysgraph 中高亮显示。

### T2.7 devmgr（6 天）

1. 解析 DTB，构建设备树（节点：路径、`compatible`、MMIO 区域、中断）。
2. 驱动清单匹配：
   ```toml
   [match]
   compatible = ["virtio,mmio"]
   virtio_device_id = [2]       # 2 = 块设备
   ```
   virtio-mmio 需要先读设备的 `DeviceID` 寄存器，devmgr 做一层预探测。
3. 为每个匹配的设备：创建子 Realm 实例、划拨 Scope 配额、交付 `Physical VMO(MMIO)`、`Irq`、需要时 `Resource(DMA)`；驱动提供 `dev.<class>.<n>` 服务（如 `dev.blk.0`）。
4. 热插拔接口预留（`device/added`、`device/removed` 事件），virtio-mmio 不需要。
5. `axon.dev.Manager@1`：列出设备、绑定状态、驱动实例。

### T2.8 virtio 驱动（10 天）

1. **virtio-core**：virtio-mmio v2 传输层、特性协商、split virtqueue（描述符表 / 可用环 / 已用环，DMA 内存来自 `vmo_create_contiguous`）、中断处理、配置空间读取。传输层做成 trait，M4 增加 virtio-pci。
2. **virtio-blk**：读、写、flush、`get_id`；多请求并发；提供 `axon.dev.Block@1`（控制面）+ Channel（数据面，`IoOp{Read|Write|Flush, lba, len, buf_off}`）。
3. **virtio-net**：收发队列、MAC、链路状态；提供 `axon.dev.NetDevice@1` + 收 / 发两个 Channel。
4. **virtio-console**：提供 `axon.dev.Console@1`（ash 与日志输出使用）。
5. **virtio-rng**：提供 `axon.dev.Entropy@1`，供 netd、TLS、ASLR 使用。
6. QEMU 启动参数在 xtask 中同步加入 `virtio-*-device`。

### T2.9 vfsd 与文件系统（15 天）

1. **协议**：`axon.fs.Node@1`（read、write、getattr、setattr、open_stream、mmap → 返回 VMO）、`axon.fs.Directory@1`（lookup、readdir、create、unlink、rename、link、symlink）、`axon.fs.Filesystem@1`（文件系统插件实现：mount、statfs、sync）。
2. **命名空间**：每个 Realm 一个挂载表（树）；子 Realm 继承父表的视图，可以覆盖挂载点或只读重挂（Plan 9 风格的 bind）。
3. **路径解析**：在 vfsd 中统一实现；处理 `.`、`..`、符号链接（循环上限 40）、挂载点穿越；节点缓存（dentry 缓存）。
4. **页缓存与 pager**：vfsd 为每个打开的文件创建 `Paged VMO`，自己作为 pager；缺页时调用文件系统插件读块；脏页由写回线程定期刷新；`mmap` 直接返回该 VMO（M3 的 Linux `mmap` 依赖这一点）。
5. **块缓存**：按设备 + 块号的 LRU 缓存，统一服务于各文件系统插件。
6. **文件系统插件**：
   - `fs-tmpfs`：内存文件系统，作为启动早期根与 `/tmp`
   - `fs-ext4`：优先评估复用现有 no_std crate（如 `ext4_rs`、`another_ext4`）；评估不通过则先自研只读版，再加写支持（extent、目录哈希树、journal 恢复）
   - `fs-fat`：基于 `fatfs` crate（支持 no_std），用于读写 ESP
7. **挂载流程**：profile 声明 `mount: { "/": { fs: ext4, dev: "dev.blk.0" } }`；vfsd 启动后先挂载 tmpfs 为 `/`，块设备就绪后切换根。
8. **测试镜像**：xtask 用 `mke2fs -d <dir>`（Homebrew `e2fsprogs`）生成 ext4 测试镜像，内含已知内容与校验和。

### T2.10 netd（8 天）

1. 协议栈：smoltcp（no_std），一个网卡一个 `Interface`；DHCPv4 客户端；静态配置可选；IPv6 基础支持。
2. 协议：`axon.net.Socket@1`（TCP connect/listen/accept、UDP bind/send/recv、shutdown、选项）、`axon.net.Interface@1`（地址、路由、链路状态）、`axon.net.Resolver@1`（DNS 查询，带缓存）。
3. 数据面：每个 TCP 流一个 Channel；收发缓冲区大小可配置。
4. 出站策略钩子：`net/pre-connect` waterfall 事件（M5 的 egress 截获者使用）。
5. handoff（**延伸目标**）：导出 smoltcp 套接字状态（序号、窗口、缓冲区）以支持热替换不断连；M2 只要求 Slot 层面不需要客户端重连，新连接立即可用。

### T2.11 journald 与 logd（6 天）

1. **journald**：
   - 记录格式：`Entry { seq: u64, time: u64, realm: RealmId, scope: Koid, kind: EventKind, payload: axi bytes }`
   - 分段文件（64 MiB 一段），段头带校验；写入先进内存缓冲，每 100 ms 或缓冲满时追加写入 vfsd
   - 根文件系统就绪前写入内存环，挂载后回填
   - `axon.journal.Journal@1`：`append`（仅 realmd 与 durable 事件）、`query(filter, range)`、`tail(follow)`
   - 补丁重放：启动时 realmd 从 journal 读取运行时补丁层，按顺序重放
2. **logd**：结构化日志 `axon.log.Sink@1`（level、target、字段、消息）；输出到 virtio-console / 串口与 journal；内核 debuglog 由 logd 拉取并合并。

### T2.12 ash v0（5 天）

- 运行在 virtio-console 上的 REPL：行编辑、历史记录。
- 命令：
  | 命令 | 作用 |
  |---|---|
  | `realm ls [path]` | 列出 Realm 树与实例状态 |
  | `slot ls` / `slot describe <key>` | 列出服务；打印 AXI schema |
  | `call <key> <method> <json>` | 动态调用任意 Slot，结果以 JSON 打印 |
  | `patch apply <file>` / `patch revert <id>` / `patch ls` | 补丁管理 |
  | `journal tail` / `journal query <filter>` | 查看日志 |
  | `ls` / `cat` / `cd` / `mount` | 基础文件操作 |
- 输出为带类型的表格（为 M5 的类型化管道打基础）。

### T2.13 profiles 与 bundles（3 天）

```
profiles/boot     → bundles: [base]                      # realmd、logd、devmgr、驱动、vfsd(tmpfs)
profiles/minimal  → bundles: [base, storage]             # + ext4 根、journald、ash
profiles/server   → bundles: [base, storage, net]        # + netd
```

`cargo xtask run --profile server` 选择 profile；`--patch file.yml` 追加临时层。

---

## 4. 测试计划

| 类型 | 内容 |
|---|---|
| 宿主机单元 | AXI 解析、语义检查、线格式往返（proptest）、兼容性检查；realmd 的 DAG 与补丁差分算法（纯逻辑，可在宿主机运行） |
| 集成（QEMU） | 各 profile 启动；文件读写校验和；TCP 回显（QEMU 用户网络 + 宿主机 `nc`）；DNS 查询 |
| 生命周期 | 依赖环检测；可选依赖到位 / 撤走；崩溃重启与熔断；`replace` 不触发依赖方重载；`remove` 级联；补丁应用与回滚 |
| handoff | `demo-kvd` 在持续读写压力下热升级，键值无丢失、客户端无错误 |
| 截获 | `demo-counter-interceptor` 插入 `fs` 链，计数与实际调用一致；摘除后恢复 |
| 性能 | 块设备顺序 / 随机读写吞吐；TCP 吞吐（与宿主机 iperf 对比）；空截获链 Slot 调用开销 |

---

## 5. 验收标准

- [ ] `cargo xtask run --profile server`：启动后自动挂载 ext4 根、获取 DHCP 地址、ash 可用
- [ ] `slot describe fs` 打印完整 schema；`call` 可动态调用任意服务
- [ ] 热替换 netd：客户端无需重新获取 Slot，新连接立即可用；（延伸）已有 TCP 连接不断
- [ ] `demo-kvd` 带 handoff 热升级，压力测试下零错误、零数据丢失
- [ ] 截获者插入 / 摘除不影响服务正确性
- [ ] 插件崩溃后按策略重启，资源无泄漏（Scope 统计）
- [ ] 补丁应用、回滚、重启后从 journal 重放，组合树一致
- [ ] AXI 兼容性检查接入 CI

---

## 6. 风险

| 风险 | 对策 |
|---|---|
| ext4 写支持工作量大 | 优先复用 crate；不行则先只读 + tmpfs 可写，写支持排到 M3 前半 |
| realmd 变成单点故障 | realmd 自身保持精简、无插件代码；关键状态写 journal；崩溃时内核把根 Scope 交给备份 realmd（M6） |
| AXI 设计反复修改 | 早期允许破坏性修改，但每次都跑兼容性检查并记录；M2 结束时冻结 `@1` |
| TCP 状态 handoff 复杂 | 列为延伸目标，验收以 Slot 层不中断为准 |
| 依赖级联导致重载风暴 | 换绑不级联；重启退避与熔断；sysgraph 显示重载次数 |

---

## 7. 移交给 M3 的内容

- 稳定的 `fs`、`net.socket`、`net.resolver`、`dev.*` 接缝
- vfsd 的 `Paged VMO` 文件映射
- realmd 的 colocated 宿主（linuxd 使用）
- journald、logd、ash v0
