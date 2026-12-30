# agent2api-plugin-inscode

把 **CSDN InsCode 免费额度**（taotoken 网关）接入
[Agent2API](https://github.com/aimod-cc/Agent2API) 的独立单提供商 WebAssembly（WASM）插件。
协议与端点在 `v0.2.0` 起已对照官方 **InsCode 桌面客户端 v2.4.5**（Authenticode 签名验证通过的 `InsCode.exe` 纯静态反汇编与内嵌前端源码）逐项交叉核验与修正，并参考 [magpie-inscode](https://github.com/KmBase/magpie-inscode)；宿主接口适配 Agent2API 当前协议（`protocol: 1`、`abi: 1`）与 SDK（`agent2api-wasm-sdk`）。

---

## ⚠️ 先分清“安装包”和“源码包”（本次报错的原因）

如果安装时提示 **「插件包文件不完整、超限或存在路径歧义」**，几乎一定是把**源码压缩包**拖进了安装器。

主程序（`plugin_host/packages/provenance/archive.rs`）只把 ZIP **根层级精确名为 `pack.json`** 的文件当作包清单。
一旦压缩包里多套了一层文件夹（例如 `agent2api-plugin-inscode/pack.json`），根层级 `pack.json` 为空，就直接报这句错。
即使只把源码拍平到根目录，源码包里没有编译好的 `inscode.wasm`，下一关仍会因入口不存在而被拒。

| 文件类型 | 典型内容 / 文件名 | 能否在「插件 → 从文件安装」导入 |
|---|---|---|
| **安装包（本项目的分发产物）** | `agent2api-wasm-inscode-<version>-wasm32-unknown-unknown.zip`：根目录直接放 `pack.json`、`wasm.json`、`inscode.wasm`、`assets/...`、`licenses/...` | **能（选这个）** |
| 源码压缩包 | `*-src.zip`、源码根目录含 `Cargo.toml`、`src/*.rs`，通常还带外层文件夹 | 不能（只用于看代码/二次开发） |
| GitHub 自动生成的 `Source code (zip)` | 根目录自动多套一层 `owner-repo-<tag>/`，且不含编译好的 `.wasm` | **绝对不能**（即使根目录放了源码清单也会多套目录） |
| `.sha256` 校验文件 | `*.zip.sha256` | 不能（放在 ZIP 外面，供核对完整性） |

**一句话**：安装时只选 Release 里的 **`agent2api-wasm-inscode-<版本号>-wasm32-unknown-unknown.zip`**（不要带 `-src`，也不要是 GitHub 自动生成的 Source code zip）。

---

## 功能与行为（v0.2.2 对齐官方 InsCode v2.4.5 与 TaoToken 网页额度）

- **浏览器 OAuth 登录**（主推荐，完全对齐官方 `auth.rs`）：
  1. 插件生成 UUID v4 `sid` 与 `deviceId`，打开 `https://taotoken.net/oauth?sid=<sid>`（仅 `sid` 一个 query 参数），`sid` 有效期 300 秒、轮询间隔 2 秒（与官方一致）；
  2. 轮询 `POST https://api.taotoken.net/v1/codex/session/{sid}/complete?deviceId=<deviceId>`：**空请求体、无 Content-Type、无 Authorization**，仅带 `X-Tt-Device-Id` 与每次新生成的 `x-inscode-tt-request-id`（36 字符 UUID v4）及官方 UA；
  3. **官方状态机**：只有 `EXPIRED`、`CONSUMED` 是失败终态；`WAITING`/`PENDING`/其它未知状态一律继续 `pending`；HTTP 401/5xx、`code != 200` 与网络/解析错误均按官方 `transient_error` 语义返回 `pending`（进度提示写入宿主字段 `hint`）；
  4. `SUCCESS` 持久化：`apiKey`（兼容 `apikey`）、OAuth 令牌 `accessToken`（来自官方字段 `data.token`）、`tokenExpiresAt`、`keyId`/`signKey`/`signKeyExpireAt`（兼容 `key_id`/`sign_key`/`expire_at`）、`deviceId` 与 `sid`（仅留档）；**登录成功后不再调用 `/complete`**（与官方一致，`/complete` 只是会话认领接口，事后回 `WAITING` 很正常）。
- **手动 API Key 表单**（备用）：
  - 必填 `apiKey`；可选填 `keyId`、`signKey`（base64）、`deviceId`、`webToken`（查网页赠送免费 Tokens 用，支持整段粘贴 JSON）以及可选 `accessToken`/`tokenExpiresAt`。兼容 `key_id`/`sign_key` 别名与嵌套 `signKey` 对象。
  - **限制**：对话需 `keyId` + `signKey` 签名（缺失时本地提前提示）；无 OAuth `accessToken` 的手动账号不触发后台续期，`token.refresh` 返回标准 `credential_refresh_unavailable`（宿主映射 `NoUsageRetry` 而**不是**重登）。若官方额度接口接受 `apiKey` 做 Bearer，也会实时显示 5h 额度，否则走快照或用量提示。
  - 账号身份 `identity` 由稳定用户 ID/用户名或 API Key 哈希生成，**与显示昵称/备注名无关**，连续添加多把不同的 Key 不会互相覆盖。
- **对话转发**（`POST https://api.taotoken.net/coding/v1/chat/completions`）：
  - `Authorization: Bearer <apiKey>` + 6 个 `X-Tt` 头（`X-Tt-KeyId`、`X-Tt-Ts`、`X-Tt-Nonce`、`X-Tt-Sign`、`X-Tt-Sign-Version: v1`、`X-Tt-Device-Id`）+ wrapper 追加的 **`x-inscode-tt-request-id`**；
  - **canonical `path` 显式固定为官方写死的 `/coding/v1/chat/completions`**（官方签名闭包 `0x14103260c` 硬编码该路径，不取任意 URL path；当前 URL path 与之完全一致）；
  - `User-Agent: InsCode/2.4.5(atomcode/5.2.3)`（官方内嵌 `atomcode` 包版本），并在宿主传入 `session` 时携带条件头 `x-atomcode-session-id`；
  - 按宿主契约强制 `stream: true`；**不注入 `stream_options`**（官方二进制中该字段出现 0 次，已证实官方不发）；
  - **首段缓冲**：出现真实文本/思考/工具调用或缓冲超 64 KiB 前不发 `stream_head(200)`，上游业务错误/内容审核/401 可在头部提交前交给宿主自动续签重试或换号；对话 401 / 签名被拒被宿主 `auth -> refresh_then_switch` 规则捕获时会先调 `token.refresh` 续签 `signKey` 再在原账号重试一次。
- **模型可用性与错误分类**（`v0.2.2` 修复）：
  - 内置默认模型 id 改为官方客户端实际使用的 **`deepseek-flash`**（本机官方 `taotoken.json` 的 `enabled_models` 亦为它）；旧版静态兜底的 `deepseek-v4-flash` 在部分账号上会被上游以 HTTP 429 `deepseek_for_coding requires active Coding Plan quota` 拒绝，并不是「5 小时窗口已达上限」。
  - 旧 id 命中「模型需要有效 Coding Plan」且账号 `supportModels` 明确包含 `deepseek-flash` 时，自动按别名重试一次；不满足条件不静默替换。
  - 非额度类的 429（如模型级 Coding Plan 限制）不再伪装成「当前额度窗口已达上限，等待窗口重置」，而是保留上游原文并kind 返回宿主允许的 `fatal`、code 返回宿主识别的 `account_model_unavailable`（避免宿主按额度冷却模型 1 小时；不要发明第五种 kind，宿主 ErrorClass 是封闭枚举）；真正 429 额度/限流仍返回 `inscode_quota_limited`。
- **模型目录**（`catalog.accounts.v1` 按账号隔离）：
  - **套餐范围优先**：账号 `supportModels` 非空时，严格只输出套餐内模型 ID，并用官方**免鉴权公开模型目录** `GET https://api.taotoken.net/v1/open/model/model_list`（缓存 600 秒）补充 `name`、`ext.contextLen`（窗口）、`ext.maxTokens`（最大输出）、模态 `supportedModalities`、`ext.capabilities` 与 `tags`（映射 `supportsImages`/`supportsVideo`/`supportsReasoning`）；公开目录未收录的套餐模型保持无窗口声明；
  - 无 `supportModels` 快照时按 Key 拉 `GET https://api.taotoken.net/coding/v1/models`（失败回落 `GET https://api.taotoken.net/v1/models`）：GET、纯 `Bearer <apiKey>`、不签名、带 `x-inscode-tt-request-id`；兼容 `data` / `models` 数组信封与 `context_len`；
  - 拉取失败返回 `refreshed: false` 保留宿主现有清单，**不把静态兜底伪装成 `remote: true`**；模型 id 保留含 `/` 的完整原始字符串；
  - **上下文窗口（`maxInputTokens`）不硬写兜底值**：只在上游显式给出有效窗口（`context_len`、`contextLen`、`ext.contextLen`、`context_window` 等）时写入；未知时一律**省略 `maxInputTokens`**，交主程序 `models.dev` 或用户覆盖，绝不硬写 128K 或 1M。
- **各模型赠送免费 Tokens 查询**（`v0.2.2` 新增，对应网页「当前模型剩余免费 Tokens：100,000 / 100,000」）：
  - 数据源与 TaoToken 网页模型体验配额条（`ModelExperienceQuotaBar`）完全同源：`POST https://api.taotoken.net/v1/goods/models/model_detail`，请求体 `{"modelName": "<模型 id>"}`；按网页 `Jn()` 规则从 `data.goods` 提取 `left`（剩余）与 `free`（总量）（优先 `goods.ext`，缺失从 `goods` 顶层补）。
  - **凭据自动选择与可选 `webToken`**：按序尝试 `webToken`（网页原样 `Authorization: <token>` + `x-auth-type: taotoken` 头）→ OAuth `accessToken`（`Bearer` / 裸 token）→ `apiKey`（`Bearer`）；401/403 自动换下一种格式，首个返回合法 `goods` 的凭据自动锁定给本次其余模型复用。
  - **可选填 `webToken`**：在「手动填写 API Key」表单里新增可选栏「网页 token」。可直接粘贴网页 `localStorage.userInfo.token`，**也可整段粘贴 `{"token":"...","refreshToken":...}` JSON**（插件自动提取 `token`）。不填不影响对话与其它额度。
  - **展示方式与诚实兜底**：只有 `left`（剩余）非空才生成额度读数，**绝不把静态模板总量 `free` 冒充成剩余余额**；每张卡片显示「`<model_id>` 免费 Tokens」（`unit: "Tokens"`，`balance`/`remaining` = `left`，`total`/`limit` = `free`），同时写入 `wallets` 与 `quotaSources`（`label` 标题），顶部 `available` + `unit` 显示首个免费模型剩余 Tokens，摘要 `subscription.note` 列出各模型 `left/free`。若只查到 5 小时窗口没有免费 Tokens，5h 卡片照常返回；两者任一实时成功即返回 `Ok`。
- **5 小时免费额度查询**（`usage.query`，彻底解决登录后查余额报 `WAITING` 的问题）：
  - 改用官方账户菜单「套餐用量」同源接口：**`GET https://api.taotoken.net/v1/codex/coding_plan/overview`**（`Authorization: Bearer <accessToken>` + `x-inscode-tt-request-id`，不签名、**不依赖 sid、不调用 `/complete`**）；
  - 解析 `data.buckets` 的 `quotaCode == "5_hour"`（兼容 snake_case 别名）与 `usagePercent`（已用百分比，剩余 `100 - used`），以及 `goodsName`/`planTier`/`periodEnd`；`endTime` 支持 `YYYY-MM-DD HH:mm` 与带秒格式；只输出 5 小时窗口，输出宿主标准 `available`、`wallets`、`windows`、`subscription`、`quotaSources`；
  - **官方 401 / 临期处理在插件内部完成**：`accessToken` 临期 60 秒先自动续期；额度接口 401 时内部刷新 OAuth 令牌并重试一次，**绝不把 401 抛给宿主全局红错链**；
  - 实时成功返回 `status: "active"` 并缓存 60 秒；持续失败时有 5h 快照且未标 `needsRelogin` → 回退快照 `Ok`（`unknown` + 非实时提示，缓存 30 秒）；无快照或已标 `needsRelogin` → 返回宿主标准码 `usage_unavailable`（HTTP 503，`unqueried` 用量提示、`NoUsageRetry`，不设也不清 `needsRelogin`）。手动 `apiKey` 无 `accessToken` 时也尝试 `Bearer apiKey` 探测一次，失败同样不报错标重登。常规查询只读，不写 `account.update`。
- **签名密钥与 OAuth 刷新**（`token.refresh` / `token.expiring`）：
  - 走官方续期接口：**`POST https://api.taotoken.net/v1/codex/auth/token/refresh?deviceId=<deviceId>`**（`Authorization: Bearer <旧 accessToken>` + `X-Tt-Device-Id` + `x-inscode-tt-request-id`、空 body）；
  - 按官方 `0x141010cea` 解析 `data.access_token|accessToken`（必填非空才更新）、`token_expires_at|tokenExpiresAt`、`user.{id,name}` 与 `signKey|sign_key`，在账号锁内用 CAS（`expect` 原值比较）原子写回；**不覆盖长期 `apiKey`、`deviceId` 与 `accountIdentity`**；
  - **只有 HTTP 401** 返回标准码 `relogin_required`（官方 `0x140dde8f8` 同样以 HTTP 401 判登录失效）；5xx、超时、`code != 200`、缺少字段等一律返回非重登错误，绝不误标 `needsRelogin`，也绝不返回 `Ok(旧 token)`；
  - `token.expiring` 按官方 60 秒提前量（并取宿主传入 `minLeadMs` 较大值）检查 `tokenExpiresAt`，仅对有 `accessToken` + `deviceId` 的账号返回 `true`，让宿主后台维护自动保持 `signKey` 新鲜。

## 声明的网络白名单与宿主能力

`wasm.json` 网络白名单（安装预览时会展示）：
- `https://taotoken.net`（OAuth 授权页来源）
- `https://api.taotoken.net`（所有官方 HTTP API：对话 `/coding/v1/chat/completions`、模型 `/coding/v1/models` 与 `/v1/models` 与公开目录 `/v1/open/model/model_list`、套餐概览 `/v1/codex/coding_plan/overview`、登录 `/v1/codex/session/{sid}/complete`、续期 `/v1/codex/auth/token/refresh`）

声明的关键 `requires`（共 16 项，均为第三方开放能力，无官方专属保留能力）：
`http.v1`、`http.timeout.v1`、`resources.v1`、`accounts.cas.v1`、`accounts.identity.v1`、`clock.v1`、
`random.v1`、`locks.v1`、`state.v1`、`sessions.v1`、`catalog.v1`、`catalog.accounts.v1`、`chat.stream.v1`、
`login.forms.v1`、`login.interaction.v1`、`errors.v1`。

> 两个容易漏掉的宿主依赖：
> - **`login.interaction.v1`**：宿主只在该能力（或 `login.callback.v1`）声明时才向 `login.start` 注入 `params["flow"]`；
>   而 `Scope::Login` 登录状态读写强制要求 `Context.flow` 非空。缺它 OAuth 登录 100% 报「主程序未分配登录流程」。
> - **`catalog.accounts.v1`**：让宿主按账号隔离模型目录缓存，避免不同套餐账号共享全局目录互相覆盖。
>
> `wasm.json` 的 `verified` 在真实账号全链路验收前保持 `false`（当前未完成真实账号在线联调）。

## 安装

### 本地离线安装（未签名第三方包允许安装）

1. 获取或自行构建 `agent2api-wasm-inscode-0.2.2-wasm32-unknown-unknown.zip`。
2. 打开 Agent2API → **插件** → **更多操作 → 从文件安装…**，选择这个 zip。
3. 安装预览会展示上面的 `origins` 和 `requires`，确认后安装。未签名包会标注为第三方/本地来源（属正常策略，不是伪造签名）。
4. 前往 **账号** 页面添加 **InsCode**（浏览器登录，或手动填写 API Key 及签名密钥）。

### 从 GitHub 仓库安装 / 社区收录（发布者操作）

本插件的目标仓库为 **https://github.com/qoqxkaqoq/agent2api-plugin-inscode**。当前按用户要求先设为**私有仓库**，私有阶段请使用本地安装包通过「从文件安装」导入（客户端对私有仓库无法走匿名 Releases API 做仓库直装，社区自动收录也要求公开仓库）；后续改为 Public 后，下方流程即可直接生效。

主程序从 GitHub 仓库直装时**只读 Release 里的 `*-wasm32-unknown-unknown.zip` 资产**，不会下载源码 zip 兜底。发布时请：

1. 建立你自己的公开 GitHub 仓库，**仓库根目录**包含 `pack.json`、`wasm.json`、`Cargo.toml`、`src/` 等（不要外层再套一层项目文件夹）；
2. 在 `pack.json` 中把可选字段 `homepage` 设为你自己的仓库地址（如 `"homepage": "https://github.com/qoqxkaqoq/agent2api-plugin-inscode"`；不设则客户端回退到仓库地址）；
3. 提交并推送与 `pack.json.version` 一致的 tag：**`v0.2.2`**（版本号同时保持与 `Cargo.toml` 一致）；
4. 创建**正式 Release**（非 Draft、非 Prerelease，tag `v0.2.2`），上传资产：
   - `agent2api-wasm-inscode-0.2.2-wasm32-unknown-unknown.zip`
   - `agent2api-wasm-inscode-0.2.2-wasm32-unknown-unknown.zip.sha256`（建议附带）
5. 若希望参与社区自动收录，再给仓库添加 GitHub Topic **`agent2api-plugin`**，并确保 `id` 不与其他已收录插件冲突。
6. 本仓库附带了 `.github/workflows/release.yml`：推送 `v<version>` 标签（如 `git tag v0.2.2 && git push origin v0.2.2`）即会自动跑全部测试和沙箱冒烟测试，构建并上传规范命名的安装包与 `.sha256` 到对应 Release。

> **发版后不要重新打包覆盖同名 Release 资产**：客户端社区目录会强校验 `asset.sha256`，替换字节会导致摘要漂移而拒绝安装。

## 本地一键构建与打包

环境要求：**Rust 1.88+**（含 `wasm32-unknown-unknown` target）、**Node.js 20+**。

```bash
rustup target add wasm32-unknown-unknown
node scripts/pack.mjs
```

这一条命令会依次完成：
1. `cargo test --locked`（52 个 Rust 单元测试：签名向量、错误分类、时间解析、账号身份隔离、字段映射等）；
2. `cargo build --release --target wasm32-unknown-unknown --locked`（显式独立 `target-dir` + 解析 Cargo JSON 产物路径，不受外层目录或其他 Cargo workspace 干扰）；
3. WASM 魔数/大小、导入模块（仅允许 `agent2api`，无 WASI）、必需导出（`memory`、`a2a_abi_version`、`a2a_alloc`、`a2a_call`、`a2a_message_limit`）检查；
4. `scripts/smoke-wasm.mjs`：在 Node 内置 V8 WebAssembly 引擎中真实实例化 `.wasm` 跑 23 组沙箱集成测试（可用 `--skip-smoke` 跳过）；
5. 严格 JSON 校验（拒绝重复键、UTF-8 BOM、超深嵌套）、收集图标与 `licenses/` 许可文本、生成确定性 Deflate 安装包；
6. 自校验 ZIP 本地头/中央目录一致性、ASCII 安全路径、无 `ui/`、根级 `pack.json`/`wasm.json`/入口 `.wasm` 齐全。

输出位置：
```text
dist/agent2api-wasm-inscode-0.2.2-wasm32-unknown-unknown.zip
dist/agent2api-wasm-inscode-0.2.2-wasm32-unknown-unknown.zip.sha256
```

也可以单独对已有的 `.wasm` 跑沙箱测试：
```bash
node scripts/smoke-wasm.mjs path/to/agent2api_wasm_inscode.wasm
```

### 手动打包（等价的最小安装包）

若手动执行 `cargo build --release --target wasm32-unknown-unknown`：
- 找到编译产物 `agent2api_wasm_inscode.wasm`，复制并改名为 **`inscode.wasm`**（与 `pack.json.entry["wasm32-unknown-unknown"]` 一致）；
- 把 **`pack.json`、`wasm.json`、`inscode.wasm`** 和 **`assets/inscode.svg`** 直接放在 **ZIP 根目录**（压缩方法选 Deflate 或 Stored，不要选 BZip2/LZMA/Zstd；不要写 `ui/`；不要打 `target/` 和源码目录）。

## 与源插件（magpie-inscode）的真实差异

不宣称“完全行为等价”，主要差异如下：

| 项目 | magpie-inscode（Magpie JS 插件） | 本插件（Agent2API WASM） |
|---|---|---|
| 登录方式 | 浏览器 OAuth + 本机凭据目录（`configDir` 读 `taotoken.json`/`device.json`/`auth.json`） | 浏览器 OAuth + 手动 API Key 表单（WASM 无文件系统，不能读磁盘） |
| 手动 Key 签名与刷新 | 本机文件自带 keyId/signKey/deviceId | 需手动补 `keyId`/`signKey` 才能对话；无 OAuth `accessToken` 时不触发后台续期，续期报 `credential_refresh_unavailable`（非重登） |
| `deviceId` 来源 | 优先插件 option → 本机 `device.json` → 随机 UUID | 每次登录生成 UUID v4，持久化到账号 secret，在该账号的签名、`/complete` 与刷新接口一致复用 |
| `token.refresh` | 源无 `auth.refresh`（`README` 标注 not needed） | 按官方 v2.4.5 `/v1/codex/auth/token/refresh` 轮换 OAuth `accessToken` 与 `signKey`，只有 HTTP 401 判 `relogin_required` |
| 用量来源 | `codingPlan.buckets` 5h 桶 + 本机 `taotoken.json` `usageFromCreds` 回退 | 官方同源 `GET /v1/codex/coding_plan/overview`（Bearer OAuth `accessToken`，不依赖 sid、不调 `/complete`）+ 快照/标准 `usage_unavailable` 降级 |
| 模型来源 | `meta.models`（`supportModels`）非空时优先，否则 `/api/v1/models`；内置回退 `deepseek-flash` | `supportModels` 定范围 + 官方公开目录 `/v1/open/model/model_list` 补 `contextLen` 等富元数据，空快照走 `/coding/v1/models`（回落 `/v1/models`）；`catalog.accounts.v1` 按账号隔离 |
| 对话 body | 插件层不改写 body，`stream` 由调用方 SDK 决定，不注入 `stream_options` | 按 Agent2API `conversation` 契约强制 `stream: true`、改写模型 wire id；不注入 `stream_options`；增加 SSE 首段缓冲与宿主 SSE 字节输出 |
| 缺少签名密钥 | 回落纯 Bearer 发送，由网关回 `401 invalid_client_signature` | 本地提前报明确错误（`inscode_sign_key_missing`），省去必然失败的上游往返 |
| 签到 | 可选环境变量端点（默认关闭且端点未证实） | 不支持（`checkin: false`） |

## 仍需真实账号在线验收的项目（`verified: false` 的原因）

本地已用模拟宿主完成 Rust 单测和真实 `.wasm` 沙箱集成测试，并用无凭据 GET/OPTIONS 核实了公开端点存在性，
但以下项目前无法在不使用真实账号的前提下定论：

1. 真实账号登录时 `/complete` SUCCESS 载荷中 `data.token` / `data.tokenExpiresAt` 的实际值形态（键名已由官方解析器 `0x141011842` 确认）；
2. `POST /v1/codex/auth/token/refresh` 在真实账号上的响应字段与 `signKey` 轮换生效时机（接口 URL/头/响应键名已由反汇编 `0x141010cea` 确认）；
3. 网关对 `https://api.taotoken.net/coding/v1/chat/completions` + canonical `/coding/v1/chat/completions` 的真实账号签名验收（静态确认官方闭包写死该 canonical path，且该路由无凭据探测返回方法受限而非 404）；
4. 服务端是否同时接受 `apiKey` 作为 `/v1/codex/coding_plan/overview` 的 Bearer（插件已做尝试并在 401 时优雅降级，不影响账号）。

请使用本人测试账号完成一次“浏览器登录 → 模型列表 → 对话 → 额度查询 → signKey 轮换刷新”后再把 `verified` 改为 `true`。

## 开发文档避坑说明

阅读官方文档时注意以下已知过时点（以主程序源码和 `Agent2Providers` 当前 `main` 分支真实实现为准）：
- 官网 `/plugin-docs` 与部分文档里的最小代码示例写了 `"provider.manifest"`、`"chat.stream"`、`Error::unsupported(method)`：当前 SDK 实际入口是 `provider.info`、`conversation`、`Error::unsupported()`，模型/流式/账号 RPC 请参考 `wasm/atomcode` 或 `wasm/commandcode`。
- `docs/provider-plugins.md` 示例里的 SDK `branch = "beta"` 已过时：`Agent2Providers` 已停用 `beta` 分支并切到 `main` 单主干。保持现有 git URL 并通过提交的 `Cargo.lock` + `--locked` 锁定修订版即可。

## 许可

本项目整体采用 **AGPL-3.0-only**（见 `LICENSE` 与 `NOTICE.md`）：
- `agent2api-wasm-sdk` 与官方 `atomcode` 示例均为 `AGPL-3.0-only`，SDK 被静态链接进 WASM 二进制，且部分模块结构改编来自 `atomcode`（原仓库误标为 MIT 并声称“未复制示例实现代码”，已在此更正）；
- 上游 `magpie-inscode`（MIT）的版权与许可声明已完整保留在 `NOTICE.md` 和 `licenses/magpie-inscode-MIT.txt` 中；
- 公开分发编译后的插件包时，请公开对应版本的源码仓库以履行 AGPL 义务。
