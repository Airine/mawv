# MAWV 原理可视化与后台审计：自举实施报告

> 日期：2026-08-29（Asia/Shanghai）
> Mission：`visual-audit-20260829-124040`
> 结论：功能候选已由 MAWV 自身完成 scope checkpoint、确定性组合和完整门控激活。

## 1. 交付结论

本次交付增加一套可直接使用的本地只读控制台，以及与其配套的后台审计接口：

- 动态展示 baseline、私有 agent upper、确定性 merge chain、candidate snapshot、
  validation gates、唯一 shared runtime 和 final ref 的真实状态。
- 提供 `audit.snapshot/events/verify/export` 四个只读 RPC，以及对应 CLI。
- 每个状态事件进入版本化 SHA-256 前向链；另存同库本地链头锚，用于发现意外尾删，
  链头不一致时后续状态写入失败关闭。
- snapshot、timeline 和 export 使用专用脱敏 DTO，不返回 capability、sandbox/daemon
  绝对路径、验证命令或日志绝对路径。
- Web 服务只允许 loopback、`GET`/`HEAD`、loopback `Host` allowlist 和固定只读路由；
  `mawvd` 仍只暴露 VM 内 Unix socket，不新增 TCP 管理面。

## 2. 自举组织方式

Coordinator 将工作拆为三个严格 scope：

| Agent | Scope | 最后一次功能 checkpoint |
| --- | --- | --- |
| audit | `crates/mawv-core/**` | `24a5a6a6a01d...` |
| visual | `crates/mawv/src/console.rs`、`crates/mawv/assets/**` | `deaa4ad0d050...` |
| coordinator | CLI 接线、README、`docs/**` | `5d9669ae1941...`（报告加入前） |

实现阶段采用模型路由：审计初稿和可视化由 `kimi-coding/k3`（high）完成；审计
P0 加固由 `openrouter/openai/gpt-5.6-sol`（high）完成；风险复核使用
`openrouter/openai/gpt-5.5`（high）。Coordinator 负责接口收口、修复复现、集成、
激活和验收。

三个 agent tip 按 audit → visual → coordinator 顺序组合。报告加入前的 clean view 为
`7f57a9965c987200...`，result tree 为 `573142cd0387f9a3...`，无 merge conflict。

## 3. 自举过程中的有效故障

这次不是只在宿主目录运行测试；MAWV 自己实际拦截并恢复了多类问题：

1. **Git LFS 误报**：首次 project import 因源码中出现 LFS 规范 URL 而被拒绝。
   修复为只有完整 pointer 结构才判定 LFS，新增正反回归测试后重新导入。
2. **scope violation**：macOS tar 产生 AppleDouble `._*` 文件，落到 scope 外路径，
   checkpoint 被拒绝且 branch 未移动。清理这些文件后重试成功。
3. **activation rollback**：首次 build gate 因 systemd 环境缺少 Cargo PATH 而以 127
   失败；MAWV 恢复上一 green view。验证命令改为绝对 Cargo 路径后再次激活成功。
4. **审计尾删缺口**：风险复核证明仅有前向链不能发现“删除最后一条事件”。新增
   同库独立链头锚、事务内原子更新、重启后不自动重置和写入失败关闭测试。
5. **内部路径泄漏**：风险复核发现 `project.created` 事件仍包含 `bare_repo` 与
   `config_path`。递归脱敏扩展到 daemon-owned host path，并增加全局事件与 mission
   export 的绝对路径泄漏回归测试。

## 4. 门控与运行证据

报告加入前的 green activation 为 `76def947-254a-4eb9-8f2f-472b4ee78b2b`：

| Gate | 结果 | 耗时 |
| --- | --- | ---: |
| build | 通过 | 4,689 ms |
| typecheck / Clippy | 通过 | 1,894 ms |
| mawv-core contracts | 通过 | 4,319 ms |
| workspace smoke | 通过 | 4,046 ms |
| runtime health | 通过 | 26 ms |

宿主侧独立验证同样通过：

- `cargo test --workspace`：44 个测试全部通过（14 console、6 core unit、1 activation、
  17 audit、6 Git integration）。
- `cargo clippy --workspace --all-targets -- -D warnings`：通过。
- `cargo fmt --all -- --check` 与 `node --check crates/mawv/assets/app.js`：通过。

正式 warmed p95 与三个真实项目试验结果见
[`docs/benchmarks/2026-08-29.md`](../benchmarks/2026-08-29.md)；本节 activation gate
耗时是本次候选的验证时间，不与 compose/snapshot/runtime delta 的 warmed p95 混用。

## 5. 审计验收

升级候选 daemon 并迁移到 SQLite `user_version = 2` 后：

- 全局链检查：695 条事件，链有效。
- 当前 mission：41 条归属事件。
- 本地链头锚：sequence 695，与事件表链头一致。
- 当前 artifact：31 个，存在且 manifest 可解析。
- mission export：`mawv.audit-export.v1`；未包含三个 agent capability，未包含
  `/var/lib/mawv` 绝对路径。
- export 明确声明：哈希覆盖 SQLite 中原始 `payload_json` 字节；导出 payload 是
  脱敏投影，不是假装与 record hash 同字节的证明。

尾删专项测试会直接删除最后一条 event、关闭并重开 StateStore。结果必须是
`chain_valid = false`、`head_matches_local_anchor = false`；随后尝试创建 mission 必须
失败，mission 行与 event 行在同一事务中回滚。

## 6. 浏览器验收

在 1440×1000 Chromium 中完成真实页面加载和“校验完整性”交互：

- 页面展示三个 agent、10 个 view、最近 gate 和 active/green runtime。
- 校验结果为“链完整 · 已重算 695 条 · 本地链头锚一致”。
- 浏览器 console error 为 0。
- 最终截图：
  [`output/playwright/mawv-audit-console-final-verified.png`](../../output/playwright/mawv-audit-console-final-verified.png)

HTTP 冒烟同时确认 CSP、`X-Content-Type-Options: nosniff`、`X-Frame-Options: DENY`、
`Cache-Control: no-store`，以及 mutation method 返回 405。

## 7. 明确的安全与完整性边界

- 本地链头锚与 events 位于同一 SQLite 信任域，可发现意外尾删，但不是外部时间戳、
  透明日志或第三方公证；能同时重写数据库和锚的攻击者仍可伪造历史。
- artifact 的 `current_sha256` 只是 verify/export 当下读取内容的摘要；v1 没有把创建时
  摘要锚进事件链，不能声称“自创建以来未篡改”。
- loopback 控制台没有用户级认证；同一主机上的其他本地进程可能访问它。
- loopback `Host` allowlist 阻止经任意域名 DNS rebinding 读取页面/API；它不替代本机
  进程隔离。daemon 内部错误细节不会直接回传浏览器。
- bubblewrap/OverlayFS 目标是防可信本地 agent 误操作，不是恶意多租户安全边界。
- 首版仍拒绝 submodule、Git LFS、非 UTF-8 路径和自定义 clean/smudge/merge driver；
  lockfile/migration 变化会被 activation 以 `derived_layer_required` 阻止。

## 8. 最终收口规则

本报告文件作为 coordinator scope 的最后一项变更，还需再次 checkpoint、组合和执行
全量 activation。通过后只调用 `finalize` 创建
`refs/mawv/integrations/visual-audit-20260829-124040`；宿主 `main`、远端和未提交工作区
均不得被修改。最终 view/ref 是对本报告内容的输入，因此不在报告正文中做自指硬编码，
以 `mawv mission status/report` 和审计导出为准。
