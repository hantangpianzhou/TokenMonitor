# QwenWork 积分查询接入说明

> 日期：2026-12-25
> 范围：`Provider::QwenWork` 账户侧积分余额查询（与既有 `core/credits` 体系对齐）
> 状态：已实现并通过本机实测

## 一、结论

QwenWork（千问办公 CN）的积分余额**不在**本地 `qwenwork.db` / `agents.db` 中，而在云端 `gateway.qwenwork.cn`。桌面客户端用本机 OAuth token 调用官方接口，TokenMonitor 复用同一套本地凭据与接口，无需用户手填 token/cookie。

本机实测结果（2026-12-25）：

| 项 | 值 |
|---|---|
| 套餐 | 个人基础版（`qwen-office-basic`） |
| 总剩余积分 | **840.9221** |
| 活跃钱包 | 4 笔（500 / 10.9221 / 30 / 300） |
| 最早到期 | 2027-01-21 13:18:12 +08:00（500 积分） |
| 套餐续订日 | 2027-01-21 13:18:12 +08:00 |

## 二、凭据与接口逆向

### 2.1 本地凭据链路

```text
%APPDATA%\QwenWorkCN\Local State
  └─ os_crypt.encrypted_key  ──base64→ 去掉 "DPAPI" ──CryptUnprotectData──▶ 32B AES key
%APPDATA%\QwenWorkCN\auth-v2.dat
  └─ "v10" || nonce(12) || AES-256-GCM(key, JSON) ──────────────────────▶ { token, expiresAt, endpoints.apiOrigin }
                                                                                    │
                                                                                    ▼
                                                         Authorization: Bearer <token>
                                                         GET https://gateway.qwenwork.cn/api/v1/adapter/user/wallets
```

- 这就是 Chromium `os_crypt` / Electron `safeStorage` 方案，与 TeleAgent 本地 token 的加密方式一致，因此 DPAPI 解密实现抽出到 `platform/dpapi.rs` 共用。
- 仅在**同一 Windows 用户、同一台机器**上可解；TokenMonitor 不修改客户端凭据文件，token 只发往 `auth-v2.dat` 中记录的 `endpoints.apiOrigin`（默认 `https://gateway.qwenwork.cn`）。
- `expiresAt`（RFC3339）用于判断本地登录是否过期；QwenWork 客户端自身负责刷新 `auth-v2.dat`，TokenMonitor 每次刷新重新读取。

### 2.2 官方接口契约

| 端点 | 用途 | 关键响应字段 |
|---|---|---|
| `GET /api/v1/adapter/user/wallets` | 主数据源：逐笔钱包与到期日 | `data.active_wallets.wallets[]`：`{ balance, valid_to }`；`monthly_credits.total_balance`、`longterm_credits.total_balance`、`daily_credits.total_balance` |
| `GET /api/v1/adapter/user/account-context?include=user,plan,quota&allow_partial=true` | 兜底：聚合余额与套餐到期 | `data.quota.remaining`、`data.plan.name`、`data.plan.next_due_date` |

请求头：`Accept: application/json`、`Authorization: Bearer <token>`、`User-Agent: qoderwork/2.8.0`（与客户端一致）。

`wallets` 的每笔 `balance` 之和等于 `account-context` 的 `quota.remaining`（实测 500+10.9221+30+300 = 840.9221）。每笔钱包自带 `valid_to`，正好映射到项目既有的 `CreditLot`（`remaining` / `expires_at` / `plan_code`），因此仪表盘卡片「最早到期 MM-DD · N 天 <余额>」无需特殊改造即可展示 QwenWork。

## 三、实现架构

```text
core/credits/qwenwork.rs  ── 纯解析 + 本地凭据读取（无 HTTP 依赖）
        │  read_local_auth / parse_wallets / parse_account_context
        ▼
app/credit_check.rs       ── fetch_qwenwork（GPUI HTTP）
        │  wallets 优先 → 失败/空则 account-context 兜底
        ▼
CreditRepo.replace_provider(Provider::QwenWork, lots)
        │
        ▼
dashboard/card.rs  →  provider_credits_line（最早到期笔）
settings/credit_page.rs → 快照状态 / 到期笔数 / 凭据表单
```

- **自动发现**：与 AtomCode（`~/.atomcode/auth.toml`）、TeleAgent（Electron profile）一致，用户无需在 TokenMonitor 中重复登录。
- **告警**：`expiresAt` 过期或接口返回 401/403 时走既有 `CreditAlert` 链路，卡片显示「凭据已过期」；凭据窗口新增 QwenWork 页签，说明「在 QwenWork 客户端重新登录即可」并提供官网链接。
- **兜底**：分页/接口异常时回退 `account-context` 单笔余额；两者都失败只影响 QwenWork，不干扰其他 provider 快照。

## 四、变更清单

| # | 文件 | 改动 |
|---|---|---|
| 1 | `src/platform/dpapi.rs`（新增） | 抽出本项目共用的 Windows DPAPI `protect`/`unprotect`；非 Windows 返回 `None` |
| 2 | `src/platform/mod.rs` | `pub mod dpapi` + re-export |
| 3 | `src/collector/teleagent_local.rs` | 删除内嵌 `dpapi` 模块，改用 `platform::dpapi_unprotect` / `dpapi_protect`（行为不变） |
| 4 | `src/core/credits/qwenwork.rs`（新增） | `read_local_auth`、`parse_wallets`、`parse_account_context`、URL 构造与 6 个单元测试 |
| 5 | `src/core/credits/mod.rs` | 注册 `pub mod qwenwork` |
| 6 | `src/app/credit_check.rs` | `fetch_qwenwork` 接入 `refresh_credits` / `load_credits`，`stale_note` 升级为多 provider 告警 |
| 7 | `src/app/credentials_window.rs` | 新增 QwenWork 页签（自动读取说明 + 网页登录链接）与映射测试 |
| 8 | `examples/qwenwork_local_credits.rs`（新增） | 端到端冒烟：本机解密凭据 → 调 `wallets` → 打印钱包与合计余额 |

## 五、验证

```bash
cargo fmt --check
cargo check --all-targets
cargo test --lib                              # 298 passed
cargo run --example qwenwork_local_credits    # 本机真实凭据端到端验证
```

端到端实测输出：

```text
本地凭据读取成功：api_origin=https://gateway.qwenwork.cn token_len=533 过期=2026-12-28 06:11 UTC
活跃钱包 4 笔，合计 840.9221，最早到期 2027-01-21
  - 500.0000 积分，到期 2027-01-21 05:18
  - 10.9221 积分，到期 2027-01-21 08:36
  - 30.0000 积分，到期 2027-01-21 08:56
  - 300.0000 积分，到期 2027-03-21 05:16
```

单元测试覆盖：`wallets` 多笔解析与去重键、错误 envelope、空钱包、`account-context` 兜底、`v10` AES-GCM 加解密、RFC3339/epoch 毫秒时间解析、URL 拼接、凭据页签映射。

> 注：本地凭据解密依赖同一 Windows 用户；在其他机器或非 Windows 平台，未安装 / 未登录 QwenWork 时自动静默跳过，不产生错误告警。
