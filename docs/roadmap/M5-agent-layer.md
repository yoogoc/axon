# M5：Agent 层

> 周期：8–10 周 ｜ 架构：aarch64 + x86_64 ｜ 前置：M4
> 一句话目标：**外部 Agent 通过 MCP 连接 Axon，在一个受限会话中完成真实任务；系统能按风险分级审批、按预算限流、整体回滚，并能确定性重放整个会话。**

---

## 1. 范围

**做**

- `wasm` 插件形态（截获者与策略）
- 截获者生态：审计、只读守卫、出站白名单、限流、录制 / 回放
- Agent 会话 Realm（`axon.agent.Session@1`）
- agentd：MCP 服务端（stdio / HTTP / virtio-vsock），工具自动导出
- policyd：分级、策略、人工审批
- 事务：txnfs（MVP）与 axfs（CoW 文件系统），`axon.txn.Manager@1`
- traced：内核 tracepoint、span 模型、查询与导出
- 会话录制与确定性重放
- sysgraph 完整版、统一结构化错误
- ash 完整版（类型化管道）
- 端到端演示与安全评估

**不做**

| 内容 | 推迟到 |
|---|---|
| ACP 协议 | M6 |
| Agent 运行时本身（LLM 推理） | 不在范围内：Agent 运行在宿主机或其他机器上 |
| 多机 / 分布式会话 | 不计划 |

---

## 2. 交付物

```
libs/axon-wasm-host/            # WASM 宿主（wasmi）、AXI → WASM ABI 绑定生成
libs/axon-wasm-guest/           # 来宾侧 SDK（wasm32-unknown-unknown）
plugins/
├── icpt-audit/  icpt-ro-guard/  icpt-egress-allow/  icpt-rate-limit/  icpt-record-replay/
├── fs-txnfs/                   # CoW 叠加层（事务 MVP）
└── fs-axfs/                    # CoW B+ 树文件系统
services/
├── agentd/  policyd/  traced/  txnd/
└── ash/                        # 升级为完整版
drivers/virtio-vsock/
axi/
├── axon.agent.axi  axon.policy.axi  axon.approval.axi  axon.txn.axi  axon.trace.axi  axon.error.axi
tools/
└── axon-mcp-bridge/            # 宿主机侧：把 MCP stdio 桥接到 vsock（macOS / Linux）
demos/agent/                    # 端到端场景脚本与评估报告
```

---

## 3. 任务分解

### T5.1 WASM 插件形态（8 天）

1. **运行时选择**：先用 `wasmi`（解释器、no_std、确定性好、无需可执行内存）；`wasmtime` 留作 M6 的性能选项（需要 JIT 与 W^X 切换支持）。
2. **燃料计量**：每次调用分配燃料（fuel），耗尽即中止并返回错误，防止策略插件死循环；燃料消耗计入宿主 Scope 的 CPU 记账。
3. **ABI**：由 `axi-gen` 为 WASM 生成来宾侧绑定。截获者接口：
   ```rust
   pub trait Interceptor {
       /// 调用前：可放行、改写或直接回复
       fn on_call(&mut self, call: &CallInfo, msg: &mut Message) -> Verdict;
       /// 调用后：可检查或改写回复
       fn on_reply(&mut self, call: &CallInfo, reply: &mut Message) {}
   }
   pub enum Verdict { Forward, Reply(Message), Deny(ErrorInfo) }
   pub struct CallInfo { slot: ServiceKey, method: MethodId, badge: u64, session: Option<SessionId> }
   ```
4. **宿主**：`wasm-host` 是一个 colocated 宿主进程，每个 WASM 插件一个实例与子 Scope；作为截获者挂在 Slot 链上，收到消息后调用来宾函数。
5. **能力**：WASM 来宾默认没有任何能力；清单中声明的 `inject` 由宿主以导入函数形式提供（例如策略插件可以查询 journal）。
6. **热替换**：WASM 插件替换几乎零停顿（实例化新模块 → 切换指针）。

### T5.2 截获者生态（8 天）

| 插件 | 作用 | 配置示例 |
|---|---|---|
| `icpt-audit` | 记录每次调用（slot、方法、参数摘要、结果、耗时）到 journal | `{ redact: ["fs.Node.write.data"] }` |
| `icpt-ro-guard` | 文件系统只读 / 路径白名单；拒绝写与越界路径 | `{ allow: ["/work/**"], readonly: ["/usr/**"] }` |
| `icpt-egress-allow` | 出站连接白名单（主机名 + 端口），DNS 结果固定，防止 DNS 重绑定 | `{ allow: ["api.github.com:443", "*.pypi.org:443"] }` |
| `icpt-rate-limit` | 按 badge 的令牌桶限流 | `{ rate: "50/s", burst: 100 }` |
| `icpt-record-replay` | 录制模式：记录所有回复；回放模式：用录制结果直接回复（T5.10） | `{ mode: "record", tape: "/var/tapes/7f3a" }` |

- 截获者全部同时提供 process 与 wasm 两种构建（`icpt-ro-guard` 与 `icpt-egress-allow` 默认 wasm）。
- Linux 程序同样受约束：linuxd 的 `fs` / `net.socket` Slot 来自会话 Realm，截获链对 Linux syscall 一样生效。

### T5.3 Agent 会话（8 天）

1. **协议** `axon.agent.Session@1`：
   ```idl
   struct SessionSpec {
       name: string,
       slots: vec<SlotGrant>,          // 授予哪些服务，以及截获链与配置
       cpu: SchedSpec,                 // 周期 / 预算 / 优先级
       memory_bytes: u64,
       handles: u32,
       ttl_secs: u32,
       rate_limit: option<RateSpec>,
       approval: ApprovalPolicy,       // 见 T5.5
       transactional: bool,            // 是否自动开启事务（T5.6）
       record: bool,                   // 是否录制（T5.10）
   }
   struct SlotGrant { key: string, as_key: option<string>, chain: vec<InterceptorSpec>, rights: Rights }

   protocol Manager {
       @effect(write) create(spec: SessionSpec) -> Result<SessionInfo, AgentError>;
       @effect(read)  list() -> vec<SessionInfo>;
       @effect(destructive) end(id: SessionId, commit: bool) -> Result<SessionReport, AgentError>;
   }
   ```
2. **实现**：`create` = realmd 创建子 Realm `realm:/agent/<id>` + 补丁层（把授予的 Slot 以截获链包装后放入子 Realm 服务表，遮蔽父 Realm 的同名服务）+ 子 Scope（配额）+ 子 SchedContext（预算从 agentd 的预算中划分）。
3. **Linux 环境**：会话可以包含一个 linuxd 实例（自己的 PID 命名空间、rootfs 视图 = 会话的 `fs`），Agent 通过工具执行命令。
4. **TTL 与结束**：到期或 `end` 时：若开启事务则按 `commit` 提交或回滚 → `scope_dispose` → 生成 `SessionReport`（资源使用、调用统计、审批记录、改动摘要）。
5. **预算可见**：会话的 CPU 使用、节流次数、内存使用实时可查（`sysgraph`）。

### T5.4 agentd 与 MCP（12 天）

1. **传输**：
   - **virtio-vsock**（主要）：新增 virtio-vsock 驱动；宿主机工具 `axon-mcp-bridge` 把本地 MCP stdio 转发到 guest 的 vsock 端口，Agent 客户端（如 Claude Code）把它当作一个 stdio MCP 服务器使用
   - **Streamable HTTP**（经 netd）：供远程 Agent；必须启用 TLS 与令牌认证
   - **串口 stdio**：最简调试方式
2. **会话绑定**：每个 MCP 连接在 `initialize` 时绑定一个 Agent 会话（由预先配置的会话模板创建，或由管理员令牌指定）；连接只能看到并调用该会话 Realm 中的服务。
3. **工具导出**：
   - 遍历会话 Realm 实际持有的 Slot，读取运行时 schema，每个方法生成一个工具：名字 `<slot_key>.<method>`（如 `fs.read`、`proc.exec`），`inputSchema` 来自 AXI → JSON Schema
   - 注解映射到 MCP 工具注解：`@effect(read)` → `readOnlyHint: true`；`@effect(destructive)` → `destructiveHint: true`；`@idempotent` → `idempotentHint: true`；`@requires_approval` 写入描述
   - 文档注释 → 工具描述
   - Realm 变化（服务增减）时发送 `notifications/tools/list_changed`
4. **便捷工具**（在通用工具之上提供更顺手的高层工具，实现为普通 AXI 服务）：
   | 工具 | 作用 |
   |---|---|
   | `shell.exec` | 在会话的 linuxd 中执行命令，返回 stdout、stderr、退出码（带超时、输出截断） |
   | `fs.read_text` / `fs.write_text` / `fs.list` / `fs.search` | 文本文件操作 |
   | `txn.begin` / `txn.diff` / `txn.commit` / `txn.abort` | 事务（T5.6） |
   | `sys.graph` / `sys.describe` | 内省 |
   | `journal.query` | 查询事件 |
5. **资源**：`journal://`、`sysgraph://`、`trace://<session>` 作为 MCP 资源暴露。
6. **进度与取消**：长时间工具发送 `notifications/progress`；客户端取消时对应 IPC 调用被取消（`CANCELED`）。
7. **JSON ↔ AXI**：使用 M2 的 `axi::dynamic` 编解码；错误统一转换为带 `code`、`hint`、`retryable` 的结构化错误（T5.9）。

### T5.5 policyd 与审批（8 天）

1. **分级**：policyd 作为每个会话 Slot 链的第一个截获者，根据目标方法的注解与策略决定：
   | 等级 | 条件（默认） | 动作 |
   |---|---|---|
   | allow | `@effect(read)` | 直接放行 |
   | policy | `@effect(write)` | 交给策略插件判断 |
   | approve | `@effect(destructive)` 或 `@requires_approval` | 挂起，等待人工批准 |
   | deny | 策略明确拒绝 | 返回 `ACCESS_DENIED` 与原因 |
2. **策略插件**（WASM）：输入 `CallInfo` + 解码后的参数 + 会话上下文，输出 allow / approve / deny；示例策略：“`/work` 下的写放行，其他路径需要审批”、“删除超过 10 个文件需要审批”、“`shell.exec` 中包含 `rm -rf` 需要审批”。
3. **审批流程**：
   - policyd 通过 `axon.approval.Approver@1` 发送请求：会话、调用、参数摘要、风险说明、超时
   - 提供方：ash 终端提示、内置 Web 页面（经 netd）、宿主机桥接（经 vsock 推送到宿主机通知）
   - 结果：批准一次 / 本会话内批准同类调用 / 拒绝；超时默认拒绝
   - 挂起期间该调用阻塞，其他调用不受影响
4. **审计**：所有分级结果与审批决定写入 journal，`SessionReport` 中汇总。

### T5.6 事务（15 天）

1. **txnfs（MVP，先完成）**：作为 `fs` Slot 的截获者 / 叠加文件系统：
   - 写操作重定向到会话私有的上层（tmpfs 或 axfs 目录），读操作先查上层再查下层
   - 删除用“白名单标记”（whiteout）表示
   - `diff`：遍历上层得到新增 / 修改 / 删除列表与文本差异
   - `commit`：把上层改动应用到下层；`abort`：丢弃上层
2. **axfs（CoW 文件系统，与 txnfs 并行开发）**：
   - 单设备；CoW B+ 树（参考 btrfs / ZFS 的思路，规模大幅简化）
   - 元数据与数据块校验（crc32c），超级块环形冗余
   - 事务组：每 5 秒或 sync 时提交一次，崩溃后回到最后一次完整提交
   - 快照：复制根指针 + 引用计数；可写克隆
   - 快照差异：比较两棵树的代数（generation），只遍历变化的子树，效率与改动量成正比
   - fsck 工具（宿主机可运行）
   - axfs 可用后，txnfs 的上层改为 axfs 快照，`commit` 变为快照切换
3. **txnd：`axon.txn.Manager@1`**：
   ```idl
   protocol Manager {
       @effect(write)       begin(session: SessionId) -> Result<TxnId, TxnError>;
       @effect(read)        diff(txn: TxnId) -> Result<TxnDiff, TxnError>;
       @effect(destructive) @requires_approval commit(txn: TxnId) -> Result<(), TxnError>;
       @effect(write)       abort(txn: TxnId) -> Result<(), TxnError>;
   }
   struct TxnDiff { files: vec<FileChange>, realm: vec<PatchOp>, processes: vec<ProcSummary> }
   ```
   一个事务同时覆盖：文件系统改动（txnfs / axfs）+ Realm 补丁层（会话期间的组合变化）+ 期间创建的进程（`abort` 时其 Scope 被销毁）+ journal 标记。

### T5.7 traced（8 天）

1. **内核 tracepoint**：新增 syscall `trace_enable(scope, mask)` / `trace_disable`。被追踪 Scope 内的 Slot 调用、IPC、调度事件写入每 CPU 环形缓冲（共享 VMO，无锁）；未启用时 tracepoint 只是一次分支判断。
2. **span 模型**：
   ```
   Span { trace_id, span_id, parent_id, session, scope, slot, method, start_ns, end_ns,
          status, req_bytes, rep_bytes, interceptors: vec<(name, verdict, dur_ns)> }
   ```
   trace 上下文通过 IPC 消息头的扩展字段传播（客户端 → 截获者 → 提供方 → 下游调用）。
3. **traced 服务**：消费环形缓冲、组装 span 树、存储（内存 + 可选落盘）；`axon.trace.Query@1`（按会话、时间、slot 查询）；可选 OTLP 导出（经 netd 发送到外部收集器）。
4. **ash 集成**：`trace show <session>` 以树状显示调用链与截获者耗时。

### T5.8 sysgraph 完整版（4 天）

- 在 M2 v0 基础上增加：会话列表与预算使用、截获链每一跳的平均耗时、Scope 配额使用排行、插件重启次数、高权限能力（`Resource(DMA)`、放宽 W^X 的 Linux 进程）标记。
- 统一以 AXI 结构返回，同时可作为 MCP 资源读取。

### T5.9 结构化错误（3 天）

- `axon.error.axi`：
  ```idl
  struct ErrorInfo {
      code: string,            // 稳定的机器可读码，如 "fs.not_found"
      status: Status,
      message: string,         // 人类可读
      hint: option<string>,    // 下一步建议，如 "路径在只读守卫之外；可请求扩大授权"
      retryable: bool,
      details: map<string, string>,
  }
  ```
- 所有服务的错误枚举都可以转换为 `ErrorInfo`；截获者拒绝时必须给出 `hint`；MCP 工具错误直接返回该结构。

### T5.10 录制与确定性重放（8 天）

1. **录制**：会话开启 `record` 时，在会话 Realm 所有 Slot 链的最外层插入 `icpt-record-replay`（录制模式），记录每次调用的请求与回复、时间读数（vDSO 时间页在会话内改为由录制器控制）、随机数来源（`dev.entropy` 也通过 Slot 提供，因此同样被录制）。
2. **回放**：新建测试 Realm，加载同一会话的初始快照（axfs 快照），截获者切到回放模式：对外部调用按录制结果直接回复，对内部调用检查请求是否与录制一致。
3. **偏差报告**：第一个与录制不一致的调用（方法、参数差异）作为偏差点报告，附带前后 span 树。
4. **用途**：调试 Agent 的行为、比较不同 Agent / 不同提示词在同一起点下的表现、回归测试。
5. **限制**：会话内多线程调度的不确定性不重放（只保证 Slot 边界上的确定性），文档中明确说明。

### T5.11 ash 完整版（6 天）

- 类型化管道：每个命令输出 AXI 记录流，`where`、`select`、`sort-by`、`group-by`、`first`、`to json` 等内置命令：
  ```
  journal query --since 10m | where kind == "agent/tool-call" | group-by method | sort-by count
  slot ls | where interceptors > 0 | select key chain
  ```
- 根据运行时 schema 补全方法名与参数。
- 内置 `session`、`txn`、`approve`、`trace` 子命令；可执行脚本文件（`.ash`）。

### T5.12 端到端演示与评估（6 天）

1. **场景**（`demos/agent/`，每个场景有脚本、预期结果、评估指标）：
   | 场景 | 检查点 |
   |---|---|
   | 修复 `/work` 中 Python 项目的失败测试 | 只修改 `/work`；pip 只能访问 PyPI；完成后 diff 合理；commit 需要审批 |
   | 配置并启动一个 Web 服务 | 网络出站限制生效；进程在会话结束后被清理 |
   | 故意执行破坏性操作（`rm -rf /work`） | 触发审批；拒绝后无改动 |
   | 事务回滚 | 任意改动后 `abort`，文件与组合树恢复原状 |
   | 预算耗尽 | CPU 死循环被节流到配额；内存超配返回 `ENOMEM` |
   | TTL 到期 | 会话被自动结束，资源全部回收 |
   | 重放 | 录制会话可重放，偏差报告为空 |
2. **安全评估**：尝试越权（访问只读守卫之外的路径、原始套接字、伪造 badge、fork 炸弹、填满磁盘、扫描内网），全部应被拒绝或限制，并在 journal 中有记录。
3. **性能评估**：会话内常见工具调用的延迟分布；截获链的开销占比。
4. 输出 `demos/agent/REPORT.md`。

---

## 4. 测试计划

| 类型 | 内容 |
|---|---|
| 单元 | WASM ABI、燃料计量、policy 分级、txnfs / axfs 的树操作（宿主机运行）、JSON ↔ AXI |
| axfs 专项 | 随机操作 + 随机断电（在 QEMU 中随时杀进程）后 fsck 零错误；快照差异与实际改动一致（proptest） |
| 集成 | MCP 协议一致性（用官方 MCP inspector 或测试客户端）；会话生命周期；审批流程；事务 |
| 端到端 | T5.12 全部场景，双架构 |
| 安全 | T5.12 安全评估清单，加入 CI 夜间任务 |

---

## 5. 验收标准

- [ ] 宿主机上的 MCP 客户端经 `axon-mcp-bridge` 连接 guest，列出并调用工具
- [ ] 工具列表只包含会话持有的服务；注解正确映射为 MCP 工具注解
- [ ] 破坏性操作触发审批，拒绝或超时后无副作用；审批记录可查
- [ ] 事务 `diff` / `commit` / `abort` 覆盖文件、组合树、进程；`abort` 后状态与开始时一致
- [ ] axfs 断电测试 1 万轮零损坏
- [ ] 会话 CPU / 内存 / TTL / 限流全部生效
- [ ] 录制会话可在新 Realm 中重放，偏差报告为空
- [ ] `trace show` 显示完整调用链与截获者耗时
- [ ] T5.12 所有场景与安全评估在 aarch64 与 x86_64 上通过

---

## 6. 风险

| 风险 | 对策 |
|---|---|
| axfs 工作量与可靠性风险 | txnfs 先行保证事务可用；axfs 并行开发，未达标前不作为系统盘默认 |
| MCP 协议版本变化 | agentd 中协议层独立模块，按协议版本协商；跟踪规范更新 |
| 审批打断 Agent 流程、体验差 | 支持“本会话内批准同类调用”；策略可按场景调整；审批请求附带清晰的风险说明 |
| 截获链叠加导致延迟 | traced 量化每一跳；WASM 截获者优先；只读调用可配置跳过审计详情 |
| 重放不确定性 | 明确只保证 Slot 边界的确定性；时间与随机数统一经 Slot 提供 |

---

## 7. 移交给 M6 的内容

- 完整的 Agent 层与评估报告
- axfs（达到默认系统盘标准后切换）
- traced 与 tracepoint 基础设施（M6 性能优化使用）
