# AGENTS.md

面向在本仓库中工作的 AI 编码代理 / 贡献者的工程约束与操作指南。修改前先读 `README.md` 与本文件；不要凭旧版文档示例或直觉改协议字段——以主程序宿主源码、锁定版 SDK 源码和本仓库测试为准。

## 1. 项目是什么

- **名称**：`agent2api-plugin-inscode`（包 ID `agent2api-wasm-inscode`，提供商 ID `inscode`）。
- **目标仓库**：`https://github.com/qoqxkaqoq/agent2api-plugin-inscode`（初期私有，后续开源）。
- **类型**：Agent2API 第三方独立 **WebAssembly 提供商插件**（`wasm32-unknown-unknown`，无 WASI，`protocol: 1`、`abi: 1`）。
- **上游**：CSDN InsCode 免费额度背后的 taotoken 网关（生产 API 根 `https://api.taotoken.net`）。**自 `v0.2.0` 起协议以对官方 InsCode 桌面客户端 `v2.4.5`（`InsCode.exe`，Authenticode 签名 `Shenzhen InsCode Co., Ltd.` 有效）纯静态反汇编与内嵌前端明文源码的交叉核验为准**，并参考 `magpie-inscode`（MIT）与 `inscode2api`；SDK 与工程结构参考 `ProvidersPlugin/Agent2Providers`（`AGPL-3.0-only`）。
- **许可**：本仓库整体为 **AGPL-3.0-only**。不得改回 MIT，不得删除根 `LICENSE`、`NOTICE.md` 与 `licenses/` 下的 AGPL / 上游 MIT 声明。

## 2. 目录与根清单约束

```text
<repo-root>/
├── pack.json            # 包清单，必须在仓库根目录与安装 ZIP 根目录
├── wasm.json            # 沙箱权限/域名白名单（严格 deny_unknown_fields），必须在根目录
├── Cargo.toml           # crate-type = ["cdylib"]，version 必须与 pack.json.version 一致
├── Cargo.lock           # 已提交并锁定 SDK 修订版；构建/测试一律用 --locked
├── src/                 # Rust 源码（lib.rs 为入口）
├── assets/inscode.svg   # icons 目录图标（1 字节 ~ 2 MiB，无脚本/外链）
├── scripts/
│   ├── pack.mjs         # 一键测试 + WASM 构建 + 沙箱冒烟测试 + 打包 + 自校验
│   └── smoke-wasm.mjs   # Node 内置 WebAssembly 沙箱集成测试（模拟宿主，零 npm 依赖）
├── licenses/            # 随安装包分发的许可文本（仅 .txt/.md/.json，单文件 ≤256 KiB）
├── .github/workflows/release.yml  # tag v* 自动构建并发布规范 Release 资产
├── NOTICE.md            # 来源与许可声明（保留上游 MIT 通知）
├── LICENSE              # AGPL-3.0 全文
└── README.md
```

- **禁止**在 `pack.json` 加 `ui` 字段，**禁止**仓库或 ZIP 中出现 `ui/`（WASM 插件禁止携带可执行网页）。
- **安装包**（用于导入和 Release 资产）：`dist/agent2api-wasm-inscode-<version>-wasm32-unknown-unknown.zip`（根层级直接放 `pack.json`、`wasm.json`、`inscode.wasm`、`assets/...`、`licenses/...`），外加同目录下的 `.zip.sha256`（**放在 ZIP 外面**）。
- **源码压缩包**（如 `*-src.zip`）和 GitHub 自动生成的 **`Source code (zip)`** 都**不是**安装包。绝不要把它们上传到 Release 充当安装资产。

## 3. 常用命令

环境：Rust 1.88+（含 `wasm32-unknown-unknown` target）、Node.js 20+。无需 `npm install`（脚本零 npm 依赖）。

```bash
rustup target add wasm32-unknown-unknown

# 完整流水线（cargo test --locked → release WASM → 沙箱测试 → 打包与自校验）
node scripts/pack.mjs

# 可选跳过项（正式发版不要跳过）
node scripts/pack.mjs --skip-tests
node scripts/pack.mjs --skip-smoke

# 单独运行宿主目标单元测试 / 单独跑 WASM 沙箱测试
cargo test --locked
node scripts/smoke-wasm.mjs dist/../target/agent2api-pack/wasm32-unknown-unknown/release/agent2api_wasm_inscode.wasm
```

提交前检查：
- `cargo test --locked` 与 `node scripts/pack.mjs` 全部通过；
- `git status` 干净（`target/` 与 `dist/` 已被 `.gitignore` 忽略，**不要提交构建产物**，也不要提交 `inscode.wasm` 到源码根目录）；
- 不要改动全局 git 配置或把凭据写进代码/文档。

## 4. 修改时必须守住的宿主契约（血泪教训，禁止回退）

### 4.1 打包与清单

- ZIP 根层级必须有精确的 `pack.json`、`wasm.json` 以及 `pack.json.entry["wasm32-unknown-unknown"]` 指向的 `.wasm` 文件（当前为 `inscode.wasm`）。多套一层文件夹会触发宿主 `archive.rs:179` 的 `facts.pack.is_empty()` → 报错「插件包文件不完整、超限或存在路径歧义」。
- 压缩方法只用 **Deflate (8)** 或 **Stored (0)**（宿主 `zip` crate 只启用了 `deflate` feature；BZip2/LZMA/Zstd 会导致解压失败并报同一句 `INVALID`）。禁止加密、符号链接、路径穿越、大小写别名路径、中央目录 comment。
- 大小与结构上限：ZIP ≤ 24 MiB、`.wasm` ≤ 16 MiB、`pack.json` ≤ 64 KiB、`wasm.json` ≤ 32 KiB、`ui/` 严禁；两个 JSON 均要求 UTF-8（无 BOM）、容器深度 ≤ 32、全层级无重复键。
- `wasm.json` 是 `deny_unknown_fields`，未知顶层字段一律拒绝（不要把 `license`、`description`、`min_app_version` 写进 `wasm.json`；`min_app_version` 只放 `pack.json`）。
- `pack.json` 中：`id` 仅小写字母/数字/`-`（≤64 字符），`protocol: 1`，`providers` 恰好 1 项，`entry` 仅含 `"wasm32-unknown-unknown"` 一项。
- ZIP 打包使用 `scripts/pack.mjs`（官方 `zip.mjs` 风格的无目录条目、连续本地头、无 extra 格式），不要随手用右键压缩或 7-Zip 换特殊算法。

### 4.2 `wasm.json` 能力与 `origins`

- 必须保留 **`login.interaction.v1`**：宿主只在声明了 `login.interaction.v1`（或 `login.callback.v1`）时才在 `login.start` 注入 `params["flow"]`，而 `Context.flow` 为空时 `state::Scope::Login` 会直接拒绝读写（`state.rs:122`）。删掉它浏览器登录 100% 失败。
- 必须保留 **`catalog.accounts.v1`**：按账号隔离模型目录缓存，避免不同套餐账号互相覆盖（同时 `models::cached()` 已处理无目录/无账号上下文回退，不能改成直接 `?` 传播）。
- 能力前置依赖不可破坏：`http.timeout.v1 → http.v1`、`accounts.identity.v1 → accounts.cas.v1`、`login.interaction.v1 → login.forms.v1 + state.v1`、`catalog.accounts.v1 → catalog.v1 + accounts.cas.v1`。
- `requires` 不要添加官方保留能力（如 `desktop.credentials.v1`、`antigravity.acp.v1`、`http.managed-task.v1` 等）。
- `origins` 只声明精确 HTTPS 源（当前为 `https://taotoken.net` 和 `https://api.taotoken.net`），不带路径/尾斜杠/query。新增任何 HTTP 目标 host 必须先加入 `origins`（且重定向也不能跳出白名单）。
- **`verified` 未通过本人真实账号全链路验收前保持 `false`**，不得虚标 `true`。

### 4.3 上游端点与签名事实（官方 v2.4.5 二进制逐指令核验，禁止回退到旧第三方猜测）

- **环境根地址**：`taotoken_env.rs` `0x14091f219` 生产环境 host 是 **`https://api.taotoken.net`**（test=`test-api.taotoken.net`、pre=`pre-api.taotoken.net`），不是 `https://taotoken.net/api/v1`（后者只是 `provider_presets.rs` 里手动自定义提供商的通用预设，不是官方登录态通道）。
- **UA 与通用头**：官方 reqwest 客户端构造器 `0x14091f12e` 设置 UA（`0x140793760`）为 **`InsCode/2.4.5(atomcode/5.2.3)`**（`atomcode` 内嵌包版本 `5.2.3`）；wrapper `0x1407f1eff` 与多个业务函数（UUID v4 生成器 `0x14091f321`）发送 **`x-inscode-tt-request-id: <36 字符 UUID v4>`**（每次请求新生成，**不参与 HMAC canonical**）。
- **OAuth 授权页**：`https://taotoken.net/oauth?sid=<UUID v4>`（只带 `sid`）。
- **登录会话端点（仅登录期间调用！）**：`POST https://api.taotoken.net/v1/codex/session/{sid}/complete?deviceId=...`
  - 头只有 `user-agent`、`x-tt-device-id`（`X-Tt-Device-Id`）与 `x-inscode-tt-request-id`；**空请求体、无 Content-Type、无 Authorization**。
  - 响应解析器 `0x141011842`：外层 `code` 需 `200` 且 `data.status` 为字符串；**只把精确大写 `SUCCESS`、`EXPIRED`、`CONSUMED` 当专用分支**，`WAITING`/`PENDING`/**其它任意状态**一律 `pending`；传输错误、非 2xx、`code != 200` 均当 `transient_error` 继续轮询（前端 2000ms 间隔、300s 超时、瞬时错误上限 10 次）。**严禁**恢复 `FAILED`/`BOUND`/`REJECTED` 等子串判死或 401 直接 `failed`。
  - `SUCCESS` 读取键（已按 `(rdx,r8d)` 精确核验）：`token`（OAuth access_token，存到 `secret.accessToken`）、`tokenExpiresAt`、`username`、`nickname`、`avatar`、`apiKey`（回落 `apikey`）、`signKey|sign_key`（内层 `keyId|key_id`、`signKey|sign_key`、`expireAt|expire_at`）。官方解析器**不读** `codingPlan`（若响应附带则顺手存快照兜底，但不依赖它）。**拿到 SUCCESS 后永远不再调 `/complete`**。
- **官方 OAuth 续期接口**：`POST https://api.taotoken.net/v1/codex/auth/token/refresh?deviceId=<deviceId>`（完整 URL 带 `/v1/codex` 前缀，由 `0x14091f66c` + `/auth/token/refresh?deviceId=` 拼出，UA `0x1408de290`）。
  - 头：`Authorization: Bearer <旧 accessToken>`、`X-Tt-Device-Id`、`x-inscode-tt-request-id`；空 body、无 Content-Type。
  - 响应解析器 `0x141010cea`：`code == 200`、`data` 对象、`data.access_token|accessToken`（官方缺失即报 `刷新响应缺少 access_token`）、`token_expires_at|tokenExpiresAt`、`user.{id,name,avatar}`、`signKey|sign_key`。**官方刷新只更新 `auth.json` 的 `access_token`/`token_expires_at` 和 `taotoken.json` 的 `free.sign_key`，不更换长期 `apiKey`**（插件 `merge_refresh_payload` 同样绝不覆盖 `apiKey`/`deviceId`/`accountIdentity`）。
  - 只有 **HTTP 401**（官方 `0x140dde8f8 cmp r14d, 0x191`）映射标准码 `relogin_required`；其他失败一律不携带重登语义；无 `accessToken`/`deviceId` 时返回 `credential_refresh_unavailable`（HTTP 503，宿主映射 `NoUsageRetry` 而非重登）。`token.expiring` 按 `tokenExpiresAt` + `sdk::expiring_lead(params, 60_000)` 判断。
- **对话**：`POST https://api.taotoken.net/coding/v1/chat/completions`（该路由无凭据 GET 探测返回 Spring `Request method 'GET' not supported` 而非 404）。
  - 官方 `openai_compat` URL 拼接规则是 `base_url.trim_end_matches('/') + "/chat/completions"`（`0x14009db0f`），而**签名闭包 canonical_path 硬编码为 `/coding/v1/chat/completions`**（`0x14103260c` 与 `0x140631c1e`）。因此本插件 URL 用 `/coding/v1/chat/completions`，canonical path 用显式常量 `upstream::CHAT_CANONICAL_PATH`（两者完全一致，不依赖任意 URL `.path()` 推导）。
  - 头：`Authorization: Bearer <apiKey>`（**用 apiKey，不是 OAuth access_token**）、`Content-Type: application/json`、`x-atomcode-session-id`（当 `params.session` 非空时条件发送，官方 `0x140132006`）、6 个 `X-Tt-*` 头 + `x-inscode-tt-request-id`（7 个自定义头）。GET `/models` 等查询不签名。
- **HMAC 规范串**（SHA-256 body 小写 hex、HMAC-SHA256 小写 hex）：
  `POST\n{canonical_path}\n{ts_ms}\n{nonce_b64}\n{key_id}\n{body_sha256_hex}`（无尾换行，模板 `0x141920cc8`）。
  - `ts_ms` 是 Unix **毫秒**十进制字符串；`nonce` 是 16 字节随机数的**标准 base64 带 padding**（24 字符）；`signKey` base64 解码为 HMAC key（官方 `0x14108913c` 标准字母表 trim 后解码；我们的解码器是其输入超集）。
  - 6 个头名：`X-Tt-KeyId`、`X-Tt-Ts`、`X-Tt-Nonce`、`X-Tt-Sign`、`X-Tt-Sign-Version: v1`、`X-Tt-Device-Id`（HTTP 头大小写不敏感，JSON 内小写等价）。用于签名的 `bytes` 必须与 `http::open_raw` 实际发送字节完全一致。
  - 遥测 `X-Inscode-*` 签名（`0x140794421`，密钥来自 `INSCODE_TELEMETRY_*` 环境变量，发往 `https://codex.inscode.net/api/v1/events`）是**完全独立的另一套体系**，不要混入账号对话协议，也不要把 `codex.inscode.net` 加进 `origins`。
- **额度与模型端点**（全部在 `https://api.taotoken.net` 下，`origins` 无需新增）：
  - 5h 套餐额度：`GET /v1/codex/coding_plan/overview`（`Authorization: Bearer <accessToken>` + `x-inscode-tt-request-id`；无凭据 GET 实测返回 HTTP 401 证明路径真实存在）。`data` 含 `goodsName`/`planTier`/`showPlanTier`/`periodEnd`/`supportModels`/`buckets`；`buckets[]` 键 `quotaCode`/`usagePercent`/`endTime`（桶解析器 `0x14103dc0f` 精确偏移核验），代码值 `"5_hour"`/`"1_week"`/`"1_month"`。
  - 其他套餐/钱包（未作为主额度源）：`/v1/user/wallet`（`total`）、`/v1/plan/overview`（Credits 月度桶 `used`/`quotaLimit`/`remaining`）同样用 OAuth `access_token` Bearer。
  - 按 Key 模型：`GET /coding/v1/models`（登录 SUCCESS 自动装配 `0x140dfec36`）与 `GET /v1/models`（`taotoken_fetch_models` `0x140dfdf47`），纯 `Bearer apiKey` + `x-inscode-tt-request-id` 不签名；响应 `data` 数组（兼容 `models`），条目含 `id`、`context_len`、`modalities`。
- **各模型赠送免费 Tokens（网页体验配额条同源）**：`POST https://api.taotoken.net/v1/goods/models/model_detail`（请求体 `{"modelName": "<模型 id>"}`；路由已探测存在，`GET` 返回方法受限而非 404）。
  - 网页 `ModelExperienceQuotaBar` 显示「当前模型剩余免费 Tokens：left / free」，数据来自 `data.goods` 经网页 `Jn()` 提取：`goods.ext` 内 `left`/`free` 优先，缺失从 `goods` 顶层补 `left`/`free`/`expireTime`（`Fl`/`Wa` 负责解析 `ext` 字符串或对象，`zn()` 消费 `left`/`free`）。
  - **认证差异**：网页 axios（非 `/v1/admin`）发 **`Authorization: <token>`（裸 token，不加 Bearer）+ `x-auth-type: taotoken`**；用户粘贴的 `{"token":...,"refreshToken":...}` 就是网页 `localStorage.userInfo` 里的 JWT 对（不同于桌面 OAuth `data.token`）。插件按 `webToken` → OAuth `accessToken`（Bearer/裸 token）→ `apiKey`（Bearer，不带 `x-auth-type`）顺序尝试，401/403 才换下一种凭据格式，首个返回合法 `data.goods` 的凭据锁定复用给本次其余模型。
  - 公开模型目录：`GET /v1/open/model/model_list`（`0x140da4f89`，**完全免鉴权**，`Accept: application/json` + `x-inscode-tt-request-id`，官方缓存 600s）；线上实测返回 `{"code":200,"data":[...]}`，字段在 `id`/`name`/`supportedModalities` 和 **`ext.contextLen` / `ext.maxTokens`**（camelCase！）与 `ext.capabilities`/`ext.tags`。

### 4.4 账号身份、登录状态与错误协议

- **`identity` 绝不能用 `nickname` 或 `params.name`（备注名）**：手动表单默认昵称相同会导致两个不同 API Key 算出相同 `identity`，宿主 `pluginIdentityContract` 会按 identity 把第二把 key 的 secret **覆盖**第一把。只使用已存 `accountIdentity`、`userId`/`uid`、`username` 或 `apiKey` 的 SHA-256（`credential-<hex>`）。
- **`secret.deviceId` 与 OAuth 凭据必须持久化**：`login.poll` 要把 `deviceId`、`sid`（仅留档）、`accessToken`（来自 `data.token`）、`tokenExpiresAt`、`apiKey`、`keyId`/`signKey`/`signKeyExpireAt` 写进 secret。`deviceId` 在签名 `X-Tt-Device-Id`、刷新接口与登录 `complete` 中保持一致复用。
- **`login.interaction.v1` + `Scope::Login` 的 CAS 模式**（`state.get` + `compare_exchange`）保持，登录流程 state 以 `null` 清理并用 revision CAS 防止迟到账号覆盖新流程；登录 state TTL 300s，`poll_interval_ms: 2000`。
- **`login.poll` 的进度提示字段是 `hint` 不是 `message`**：宿主 `proto::LoginPoll`（`protocol/src/account.rs`）是 `#[serde(tag="state")]` 枚举，`Pending { hint: Option<String> }`、`Failed { message: String }`、`Done { account }`，写 `message` 会被 serde 静默丢弃。
- **`credential_scope` 绝不赋值 `"access"`**（`plugin_host/errors.rs` 白名单不含 `"access"`，会把整条错误改判成 502 `plugin_protocol_error` hard_stop）。最稳妥保持 `None`。
- 返回宿主的 `Error` 必须满足：`status` 在 `400..=599`（业务信封 HTTP 200 报错时不要返回 `status: 200`）、`message` UTF-8 长度 ≤ 8 KiB（宿主硬上限 16 KiB）、`reset_at` 归一到毫秒且处于未来合理范围（0 < ms ≤ 2100-01-01 且 > now）。
- 错误分类：
  - `content_filter` / `content_policy_violation` / `safety` → `content_blocked`（HTTP 403、code `content_filter`），不要当成 `token_expired`；
  - 401 → `token_expired`（先给宿主 `refresh_then_switch` 一次机会）；403 无明确认证失效证据不要判 `token_expired`；
  - `msg` / `err`（Spring 信封）、`message`、`error.message`、字符串 `code`（如 `invalid_client_signature`）都要识别；OAuth 信封 `code:200` 与 `error:""` 不算业务错误。

### 4.5 `usage.query` 与 `token.refresh`（核心不变量）

- **`/complete` 只在登录轮询使用**：官方登录 SUCCESS 后再不调 `/complete`，所以本插件 `usage.query`、`token.refresh` **严禁回退调用 `/complete`**。这也是用户报「`WAITING` 余额查询失败」与 `token.refresh` 刷不动 `signKey` 的根因。
- `usage.query`：
  - 主数据源固定为 **`GET https://api.taotoken.net/v1/codex/coding_plan/overview`**（Bearer OAuth `accessToken` + `x-inscode-tt-request-id`，不签名）。没有 `accessToken` 时（手动 API Key 或 `0.1.x` 老账号）允许用 `apiKey` 尝试一次，但 401 时不得续期或判重登。
  - **绝不向宿主返回 HTTP 401 或 `relogin_required`**（宿主 `usage_query.rs` 收到 401 会走外部 `token.refresh` 并把失败拼成红字错误；收到 `relogin_required` 会直接标 `needsRelogin`）。OAuth 临期 60s 主动刷新与 401 后刷新重试一次都在插件内部通过 `account::refresh_secret()` 完成（它会自己拿 `AccountLock` 并 CAS 写回）。
  - 实时 `data.buckets` 成功返回 `shape(..., None)`（有 5h 桶时 `subscription.status: "active"`，缓存 60s）。`usage.query` 自身只读不写 `account.update`。
  - 持续失败：有 5h 快照且未标 `needsRelogin` → 回退快照 `Ok`（`status: "unknown"` + `note`/`warnings` 非实时提示，缓存 30s）；无快照或已标 `needsRelogin` → 返回 **`usage_unavailable`（HTTP 503）**（宿主内置 `NoUsageRetry` + usage notice `unqueried`；非 403 不清 `needsRelogin`）。
  - 桶解析兼容 `quotaCode|quota_code`、`usagePercent|usage_percent`、`endTime|end_time`（camelCase 为主，线上实测来自 `0x14103dc0f`）；只取 `"5_hour"`，`usagePercent` 为已用百分比；时间解析兼容无秒 `YYYY-MM-DD HH:mm`（UTC+8）；缺失百分比不编造剩余 100%。
- **免费 Tokens 与 5h 合并展示（`v0.2.2`）**：
  - `usage.query(params)` 先按软预算（18s）拉免费 Tokens（默认最多 4 个候选模型，`params["model"]` 指定时只查该模型；候选来自宿主 `catalog.get` 或 `secret.models`，缓存 key 按模型隔离且 ≤120 字节），再查 5h `coding_plan/overview`；任一实时成功即返回 `Ok`，都失败才走快照或 `usage_unavailable`（503）。
  - **只在 `left` 非空时生成免费 Token 读数**（`left = 0` 是有效已用尽读数！），**绝不把 `free` 模板值填成 `balance`/`remaining`**。
  - 免费 Token 卡片同时放 `wallets`（`displayName`、`balance`、`balanceView`）和 `quotaSources`（`id` 不能叫 `"account"`，`label` 作为标题，`remaining`/`total`/`limit`），均带 `unit: "Tokens"`；顶部主摘要设 `unit: "Tokens"`、`available = entries[0].left`（宿主前端 `accounts-domain` 的 `F()` 优先按 `available` + `unit` 显示；`quotaSources` 文案由 `It()` 格式化 `"剩 x / y Tokens"`，不要传带逗号的 `view` 以免正则失配）。
  - `webToken` 只由 `account::normalize`（`parse_web_token_input` 支持整段 JSON、`Bearer ` 前缀或裸 JWT）或表单写入 `secret.webToken`；`account.view` 只暴露 `hasWebToken` 布尔位，绝不泄露明文。

- `token.refresh`（`account::refresh` → `refresh_secret`）：走 `/v1/codex/auth/token/refresh?deviceId=...` CAS 写回 `accessToken`、`tokenExpiresAt`、`signKey` 等，返回长期 `apiKey` 字符串（宿主 `rpc.rs` 要求字符串返回）。只有 HTTP 401 用 `relogin_required`，无 OAuth token 用 `credential_refresh_unavailable`，其他错误 `inscode_refresh_transient`（非重登）。**绝不返回 `Ok(旧 token)` 冒充刷新成功**。
- `token.expiring`（`account::expiring`）：仅在有 `accessToken` + `deviceId` + 可解析 `tokenExpiresAt` 时，按 `now + expiring_lead(params, 60_000) >= exp_ms` 判断（手动 API Key 账号永远 `false`，避免后台维护空转失败）。

### 4.6 对话流与模型目录

- `chat.rs` **首段缓冲不可删**：在出现真实文本/思考/工具调用（`meaningful`）或缓冲 >64 KiB 前不要发 `stream_head(200)`（宿主发头后会 `confirm_stream_started` 永久锁死重放）。空 `role` 帧、`usage` 尾帧、普通 `finish_reason` 都不算 `meaningful`。
- SSE EOF 用 `decoder.push(b"\n\n")` 冲刷残留帧；已 `normal_finish && meaningful` 但未见 `[DONE]` 可补发 `[DONE]`；非 2xx 非 JSON 纯文本错误体要保留进 `http_error`，不要丢成 `null`。
- 对话 `Accept: text/event-stream`、`Content-Type: application/json`，强制 `stream: true`（宿主契约），**绝不注入 `stream_options`**（官方二进制 0 命中该字符串）；`x-atomcode-session-id` 仅在 `params.session` 非空时发送。
- **模型可用性修复（`v0.2.2`）**：默认兜底模型 id 必须是官方实际下发的 `deepseek-flash`（本机官方 `taotoken.json` 的 `enabled_models` 已核实）；旧内置 `deepseek-v4-flash` 在部分账号会被上游以 429 `deepseek_for_coding requires active Coding Plan quota` 拒绝。`errors.rs` 的 `plan_required_marker` 命中时**不得**按 `quota_limited` 处理（否则宿主按额度冷却 1 小时并误导用户等窗口重置），应返回 `fatal` + `account_model_unavailable` 保留原文（宿主 ErrorClass 仅四种 kind，不能发明 `model_unavailable`）；`chat.rs` 仅在旧内置 id 且账号 `supportModels` 明确包含别名 `deepseek-flash` 时重试一次，不静默替换用户显式选择的其它模型。
- `models.rs`：
  - 账号 `supportModels`（`secret.models`）非空时优先限定可用 ID 集合，并用官方免鉴权公开目录 `/v1/open/model/model_list` 补 `name`、`ext.contextLen`、`ext.maxTokens`、模态与推理/视觉标志（公开目录规范化行用 `session.get`/`session.put` 缓存 600s；`models.list` 的 `cached()` 只读 session 缓存**不发网络请求**）；公开目录未收录的套餐 ID 保持无 `maxInputTokens` 的基础行。
  - 无 `supportModels` 时先拉 `/coding/v1/models` 再回落 `/v1/models`；失败/空列表返回 `refreshed: false` 保留宿主现有目录，**绝不把静态兜底伪装成 `meta.remote: true`**（宿主 `rpc.rs:1429` 与 `catalog.rs` 会校验 `meta.remote`、`count == models.len()`、`id` 非空且 ≤512、目录 JSON ≤256 KiB）。
  - 响应信封兼容 `data` / `models` / 根数组；窗口键兼容 `context_len`、`contextLen` 与 `ext.contextLen` 等（见代码表）。
  - `wire_id` 禁止 `split('/').last()`（上游 id 可能含 `/`）；只做目录精确匹配和自身 `inscode/` 前缀兜底剥离。
  - **`maxInputTokens` 只在上游显式给出有效窗口时写入**（`context_len`/`contextLen`/`context_window` 等及 `ext.contextLen`）；未知窗口一律省略该键，交给宿主 `models.dev` 或用户能力覆盖，**绝不硬写 128,000 或 1,000,000**（官方 UI 默认 1M 只是 UI 展示默认值，不等于每个模型真实窗口，不要因此回填 1M）。
- `i18n.rs`：`method["label"]` 必须是**字符串**（写数组会让宿主 `LoginMethodMetadata` 反序列化失败返回 502）。注意 SDK `export_provider!` 在 `admin.action auth.methods` 返回后还会自动跑 `login::prepare_methods`。

### 4.7 SDK 与工具链

- `Cargo.toml` 中 SDK git 依赖保持 `https://github.com/ProvidersPlugin/Agent2Providers.git` 默认分支（当前仅 `main`，**远端已无 `beta` 分支**），通过已提交的 `Cargo.lock` + `--locked` 锁定修订版，不要加 `branch = "beta"`。
- 官网 `/plugin-docs` 与 `docs/provider-plugins.md` 中部分最小模板（`provider.manifest`、`chat.stream`、`Error::unsupported(method)`）已过时；真实 RPC 是 `provider.info`、`conversation`、`Error::unsupported()`。参考 `Agent2Providers/wasm` 中当前真实实现与主程序 `plugin_host/` 源码。

## 5. 提交、发布与开源流程

1. 修改 `pack.json.version` 时必须同步修改 `Cargo.toml` 的 `package.version`（并更新 `Cargo.lock`）与 README 中的版本号/文件名/测试计数。注意 `upstream::USER_AGENT` 是**官方客户端 UA**（当前 `InsCode/2.4.5(atomcode/5.2.3)`），不要改成插件自身版本；若未来要跟随官方客户端升级 UA，需以新官方安装包内嵌版本为准。
2. 发版 tag 使用 **`v{version}`**（例如 `v0.2.2`），tag 对应的仓库根目录必须存在合规的 `pack.json` 与 `wasm.json`。
3. GitHub Actions `.github/workflows/release.yml` 会在推送 `v*` tag 时运行 `node scripts/pack.mjs` 并自动创建/更新非 Draft 的 Release、上传 `dist/agent2api-wasm-inscode-<version>-wasm32-unknown-unknown.zip` 和 `.sha256`。也可本地跑 `node scripts/pack.mjs` 后手动用 `gh release create` 上传这两个文件。
4. Release 必须是**正式 Release（非 Draft、非 Prerelease）**，安装资产名严格为 `{pack.id}-{version}-wasm32-unknown-unknown.zip`（≤ 24 MiB，`.wasm` ≤ 16 MiB）。
5. **私有仓库阶段**（当前状态）：
   - 只用于保存源码、备份与协作；用户安装走本地文件导入（用本地构建出的安装 zip）。
   - **不要**给私有仓库打 `agent2api-plugin` Topic 或宣称可被社区收录；客户端也无法对私有仓库做匿名 `owner/repo` 仓库直装（公开 Releases API 对私有仓库不可见）。
6. **后续开源（改为 Public）时**：
   - 确认仓库公开且未归档、`pack.json` 中 `homepage` 指向真实仓库 URL、`id`/`inscode` 不与社区已有条目冲突（发布前可再核对 `https://cdn.agent2api.dev/agent2api/feeds/plugins/community-plugins.json`）。
   - 确保最新正式 Release 带有规范命名的安装 zip（不要只依赖 GitHub 自动生成的 Source code zip）。
   - 若希望参与 `#agent2api-plugin` 社区自动收录，再添加 Topic **`agent2api-plugin`**，等待官网后台巡检（文档：https://agent2api.dev/docs?section=plugins&page=plugin-publish ）。
   - **切勿发版后重新打包覆盖同名已发布 Release 附件**：客户端社区目录强校验 `asset.sha256`，覆盖会导致摘要漂移拒绝安装；要改内容请升版本号发新 Release。
