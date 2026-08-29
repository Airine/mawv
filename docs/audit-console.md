# MAWV 原理可视化与后台审计

MAWV 控制台是运行在 `mawv` 客户端进程中的本地只读界面。它不把
`mawvd` 改造成 TCP 服务：macOS 客户端仍通过 `orb` stdio 调用 VM 内的
Unix socket daemon，浏览器只连接显式启动的 loopback 地址。

## 启动

```sh
mawv console serve --mission <mission-id-or-name>
# 默认：http://127.0.0.1:4780
```

控制台只允许绑定 `127.0.0.0/8` 或 `::1`，只接受 `GET`/`HEAD`，并校验
`Host` 只能是 `localhost`、`127.0.0.1` 或 `[::1]`（可带端口），阻止 DNS
rebinding 借 loopback 读取审计数据。浏览器错误使用通用文案，不回传 daemon
内部路径。以下四个固定路由映射到只读 RPC：

| HTTP | RPC | 用途 |
| --- | --- | --- |
| `/api/snapshot` | `audit.snapshot` | mission、agent、view、activation 与 gate 摘要 |
| `/api/events` | `audit.events` | 按 kind/sequence 分页的审计时间线 |
| `/api/verify` | `audit.verify` | 全局事件前向哈希链与当前 artifact 检查 |
| `/api/export` | `audit.export` | 版本化、自包含、已脱敏的 JSON bundle |

浏览器不能覆盖启动时固定的 mission，也没有 checkpoint、activate、rollback
或 finalize 路由。

## 图中各区域对应的真实机制

1. **Immutable baseline**：mission 固定一个 baseline commit；每个 tree hash
   对应只读 snapshot。
2. **Private agent layers**：每个 agent 使用自己的 OverlayFS upper/work，按
   唯一 scope checkpoint 到私有 branch；宿主 checkout 不会挂入 sandbox。
3. **Deterministic merge chain**：Coordinator 每次只把一个固定 commit OID
   加入上一 clean view；N 分支通过 `merge-tree --write-tree` 和固定元数据的
   synthetic commit 串行组合，冲突不会进入 runtime。
4. **Candidate snapshot**：clean result tree 才会产生 immutable snapshot。
5. **Validation gates**：build、typecheck、contract、smoke 与 health 串行运行；
   lockfile/migration 在 v1 会返回 `derived_layer_required`。
6. **Unique shared runtime**：ops lease 保证一次只有一个 activation。失败恢复
   last green view；恢复也失败则停止服务并标记 degraded。
7. **Final ref**：finalize 只创建 `refs/mawv/integrations/<mission>`，不改 main，
   不 push remote。

## 命令行审计

```sh
mawv audit snapshot --mission <mission>
mawv audit events --mission <mission> --kind activation.finished --limit 100
mawv audit verify --mission <mission>
mawv audit export --mission <mission> --output audit.json
```

`audit.events` 按全局 `sequence` 倒序分页；导出 bundle 中同一 mission 的事件按
`sequence` 正序排列。专用审计 DTO 会移除 agent capability、sandbox/daemon
绝对路径（包括 project bare repo/config 路径），并递归遮蔽 payload 中常见
secret 字段。

## 完整性边界

- SQLite 中的事件使用版本化 SHA-256 前向链。`audit.verify` 总是先校验完整
  **全局链**，mission 过滤只影响事件计数和展示，不会把过滤结果伪装成独立子链。
- daemon 在同一 SQLite 中另存一个本地链头锚，并在事件事务中原子更新。它可以发现
  意外删除尾部事件；链头不一致时后续状态变更会失败关闭，而不是从被截断的尾部续写。
- 从旧数据库首次升级到 v2 是本地链头锚的 trust-on-first-upgrade 起点；升级前已经发生
  的尾删无法被新锚追溯发现。进入 v2 后，NULL/缺失哈希不会自动修复或重锚，校验与后续
  写入会失败关闭，避免通过“制造不完整链后重启”静默洗白尾删。
- 前向链与本地链头锚可以发现正常运行中发生的单行修改、删除或重排；本地锚仍与事件
  位于同一信任域。如果攻击者能同时重写整个 SQLite、链头及外部备份，它不是外部公证。
- v1 没有在 artifact 创建时把 manifest/validation log 的摘要锚定进事件链。
  因此 `current_sha256` 只证明 verify/export 当下读取到的内容，界面不得把它描述为
  “自创建以来未被篡改”。
- 控制台面向可信本地开发环境。loopback 上的其他本地进程仍可能访问页面；它不是
  用户级认证或恶意多租户边界。

## 升级兼容

旧数据库在新 daemon 首次打开时迁移：新增 mission attribution、哈希列和本地链头锚，
并严格按 `sequence` 事务性回填（SQLite `user_version = 2`）。旧 daemon 不认识
`audit.*` 时，控制台会显示明确的 API 不可用错误；必须先升级 `mawvd`，不能把空响应
解释为健康状态。
