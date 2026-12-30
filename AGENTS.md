# AGENTS.md

面向在本仓库中工作的 AI 编码代理 / 贡献者的工程约束与操作指南。修改前先读 `README.md` 与本文件；不要凭旧版文档示例或直觉改协议字段——以主程序宿主源码、锁定版 SDK 源码和本仓库测试为准。

## 1. 项目是什么

- **名称**：`agent2api-plugin-inscode`（包 ID `agent2api-wasm-inscode`，提供商 ID `inscode`）。
- **目标仓库**：`https://github.com/qoqxkaqoq/agent2api-plugin-inscode`（初期私有，后续开源）。
- **类型**：Agent2API 第三方独立 **WebAssembly 提供商插件**（`wasm32-unknown-unknown`，无 WASI，`protocol: 1`、`abi: 1`）。
- **上游**：CSDN InsCode 免费额度背后的 taotoken 网关。业务与协议事实来自 `magpie-inscode`（MIT）及其参照的 `inscode2api`；SDK 与工程结构参考 `ProvidersPlugin/Agent2Providers`（`agent2api-wasm-sdk` 与 `atomcode` 示例，均 `AGPL-3.0-only`）。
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

### 4.3 上游端点与签名事实（已在源码/公开探测中核实）

- OAuth 授权页：`https://taotoken.net/oauth?sid=<UUID>`（只带 `sid`，线上组件校验 8-4-4-4-12 hex UUID）。
- 会话端点：`POST https://api.taotoken.net/v1/codex/session/{sid}/complete?deviceId=...`，请求头带 `x-tt-device-id`（非空时），**空请求体**（与源一致），`sid`/`deviceId` 必须百分号编码。
  - 成功信封 `{ code: 200, msg: "success", data: { status: "SUCCESS", ... } }`（外层 `code` 是 `200` 不是 `0`）；未授权完成时 `data.status: "WAITING"`。
- 对话：`POST https://taotoken.net/api/v1/chat/completions`（POST 需签名）；模型：`GET https://taotoken.net/api/v1/models`（纯 Bearer 不签名，路径带 `/api/v1`，不是 `taotoken.net/v1`）。
- HMAC 规范串（SHA-256 body 小写 hex、HMAC-SHA256 小写 hex）：
  `POST\n{path}\n{ts_ms}\n{nonce_b64}\n{key_id}\n{body_sha256_hex}`
  - `nonce` 是 16 字节随机数的**标准 base64**（不是 hex），canonical 与 header 用同一字符串。
  - 头名精确为 `x-tt-keyid`（**是 keyid 不是 key-id**）、`x-tt-ts`、`x-tt-nonce`、`x-tt-sign`、`x-tt-sign-version: v1`、非空时的 `x-tt-device-id`。
  - 用于计算签名的字节必须与 `http::open_raw` 实际发送的 `bytes` 完全一致（签名前先序列化 `body`，不要再改 body）。
- `signKey` base64 解码兼容空白、标准/url-safe、有无 padding（`sign::decode_sign_key`）。OAuth 的 `signKey` 内层字段是 camelCase `{ keyId, signKey, expireAt }`（下划线 `key_id`/`sign_key` 是本机文件 `taotoken.json` 的字段，不要混为一谈）。

### 4.4 账号身份、登录状态与错误协议

- **`identity` 绝不能用 `nickname` 或 `params.name`（备注名）**：手动表单默认昵称相同会导致两个不同 API Key 算出相同 `identity`，宿主 `pluginIdentityContract` 会按 identity 把第二把 key 的 secret **覆盖**第一把。只使用已存 `accountIdentity`、`userId`/`uid`、`username` 或 `apiKey` 的 SHA-256（`credential-<hex>`）。
- **`secret.deviceId` 与 `secret.sid` 必须持久化并复用**：`login.poll` 要把本次会话的 `sid`（响应 `data.sid` 缺省也兜底）和 `deviceId` 写进 secret。否则聊天少发 `x-tt-device-id`、回读丢失设备上下文。
- **`login.interaction.v1` + `Scope::Login` 的 CAS 模式**（`state.get` + `compare_exchange`）保持，登录流程 state 以 `null` 清理并用 revision CAS 防止迟到账号覆盖新流程。
- **`credential_scope` 绝不赋值 `"access"`**（`plugin_host/errors.rs` 白名单不含 `"access"`，会把整条错误改判成 502 `plugin_protocol_error` hard_stop）。最稳妥保持 `None`。
- 返回宿主的 `Error` 必须满足：`status` 在 `400..=599`（业务信封 HTTP 200 报错时不要返回 `status: 200`）、`message` UTF-8 长度 ≤ 8 KiB（宿主硬上限 16 KiB）、`reset_at` 归一到毫秒且处于未来合理范围（0 < ms ≤ 2100-01-01 且 > now）。
- 错误分类：
  - `content_filter` / `content_policy_violation` / `safety` → `content_blocked`（HTTP 403、code `content_filter`），不要当成 `token_expired`；
  - 401 → `token_expired`（先给宿主 `refresh_then_switch` 一次机会）；403 无明确认证失效证据不要判 `token_expired`；
  - `msg` / `err`（Spring 信封）、`message`、`error.message`、字符串 `code`（如 `invalid_client_signature`）都要识别；OAuth 信封 `code:200` 与 `error:""` 不算业务错误。

### 4.5 `usage.query` 与 `token.refresh`（核心不变量）

- **`/complete` 是 OAuth 会话状态端点，不是长期额度 API**。登录后该会话可能回到 `WAITING`；`WAITING`/`EXPIRED` **不等于长期 `apiKey` 失效**（与源 `magpie-inscode/index.mjs` 的 `refreshBind` 策略一致）。
- `usage.query`：
  - **只读，绝不调用 `account.update`**（避免与 `token.refresh` 抢 CAS、污染宿主 `credential_stamp`）。
  - 回读 `status == "SUCCESS"` 才返回实时结果（合并 fresh 非空 `buckets`，否则快照）并标 `active`，缓存 60 秒。
  - 非 `SUCCESS` 或失败时：若本地有 5 小时桶快照且账号**未**标 `needsRelogin` → 返回快照 `Ok`（`status: "unknown"` + `note`/`warnings` 非实时说明，缓存 30 秒）。
  - 无快照、已标 `needsRelogin` 或无 `sid` → 返回 **`code: "usage_unavailable"`（HTTP 503）**：这是宿主内置标准码（自动映射 `NoUsageRetry` 与 usage notice），宿主显示 `unqueried` 而非 `failed`、不重试、非 403 不会清 `needsRelogin`。**不要**把它改回泛化 502 或 `relogin_required`。
  - 额度桶只取 `quotaCode == "5_hour"`，`usagePercent` 是已用百分比（可 >100）；UI 字段必须同时输出 `available`、`wallets[].balance/total/remaining`、`windows[]`（含数值毫秒 `resetsAt`）、`subscription`、`quotaSources`。
- `token.refresh`：只在会话 `SUCCESS` 时合并并 CAS（`expect` 原值比较）写回新 `signKey`（无变化不写库）；会话 `WAITING`/`EXPIRED`、会话端点 401/403、无 `sid` 时返回普通 `inscode_session_not_ready`（HTTP 503）Err，**不要标 `relogin_required`**，也**绝不返回 `Ok(旧 token)`**（那会触发宿主 `note_refresh_success` 清失败计数）。
- `token.expiring` 固定 `false`（源明确不需要主动 `auth.refresh`，避免后台定时拿返回 `WAITING` 的会话端点刷失败）。

### 4.6 对话流与模型目录

- `chat.rs` **首段缓冲不可删**：在出现真实文本/思考/工具调用（`meaningful`）或缓冲 >64 KiB 前不要发 `stream_head(200)`（宿主发头后会 `confirm_stream_started` 永久锁死重放）。空 `role` 帧、`usage` 尾帧、普通 `finish_reason` 都不算 `meaningful`。
- SSE EOF 用 `decoder.push(b"\n\n")` 冲刷残留帧；已 `normal_finish && meaningful` 但未见 `[DONE]` 可补发 `[DONE]`；非 2xx 非 JSON 纯文本错误体要保留进 `http_error`，不要丢成 `null`。
- 对话 `Accept: text/event-stream`，强制 `stream: true`（宿主契约），**不默认注入 `stream_options`**（源不注入，未验证上游是否接受）。
- `models.rs`：
  - 账号 `supportModels` 非空时优先使用（源实际行为）；为空时拉 `/models`；失败/空列表返回 `refreshed: false` 保留宿主现有目录，**绝不把静态兜底伪装成 `meta.remote: true`**（宿主 `rpc.rs:1429` 会校验 `meta.remote`、`count == models.len()`、`id` 非空且 ≤512 字节）。
  - `wire_id` 禁止 `split('/').last()`（上游 id 可能含 `/`）；只做目录精确匹配和自身 `inscode/` 前缀兜底剥离。
  - **`maxInputTokens` 只在上游显式给出有效窗口时写入**（`context_window`/`contextWindow`/`context_length`/`contextLength`/`max_input_tokens`/`maxInputTokens`）；未知窗口一律省略该键，交给宿主 `models.dev` 或用户能力覆盖，**不要硬写 128,000**。
- `i18n.rs`：`method["label"]` 必须是**字符串**（写数组会让宿主 `LoginMethodMetadata` 反序列化失败返回 502）。注意 SDK `export_provider!` 在 `admin.action auth.methods` 返回后还会自动跑 `login::prepare_methods`。

### 4.7 SDK 与工具链

- `Cargo.toml` 中 SDK git 依赖保持 `https://github.com/ProvidersPlugin/Agent2Providers.git` 默认分支（当前仅 `main`，**远端已无 `beta` 分支**），通过已提交的 `Cargo.lock` + `--locked` 锁定修订版，不要加 `branch = "beta"`。
- 官网 `/plugin-docs` 与 `docs/provider-plugins.md` 中部分最小模板（`provider.manifest`、`chat.stream`、`Error::unsupported(method)`）已过时；真实 RPC 是 `provider.info`、`conversation`、`Error::unsupported()`。参考 `Agent2Providers/wasm` 中当前真实实现与主程序 `plugin_host/` 源码。

## 5. 提交、发布与开源流程

1. 修改 `pack.json.version` 时必须同步修改 `Cargo.toml` 的 `package.version`（并更新 `Cargo.lock`）与 README 中的版本号/文件名，以及需要时的 User-Agent 版本。
2. 发版 tag 使用 **`v{version}`**（例如 `v0.1.3`），tag 对应的仓库根目录必须存在合规的 `pack.json` 与 `wasm.json`。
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
