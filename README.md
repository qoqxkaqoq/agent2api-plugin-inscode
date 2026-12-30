# agent2api-plugin-inscode

把 **CSDN InsCode 免费额度**（taotoken 网关）接入
[Agent2API](https://github.com/aimod-cc/Agent2API) 的独立单提供商 WebAssembly（WASM）插件。
协议与业务规则移植自 [magpie-inscode](https://github.com/KmBase/magpie-inscode)，并按
Agent2API 当前宿主协议（`protocol: 1`、`abi: 1`）与 SDK（`agent2api-wasm-sdk`）适配与修正。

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

## 功能与行为

- **浏览器 OAuth 登录**（主推荐）：
  1. 插件生成随机 UUID `sid` 与 `deviceId`，打开 `https://taotoken.net/oauth?sid=<sid>`；
  2. 你在页面完成授权绑定；
  3. 插件按宿主节奏轮询 `POST https://api.taotoken.net/v1/codex/session/{sid}/complete?deviceId=…`
     （空请求体、携带 `x-tt-device-id` 头），直到 `data.status == "SUCCESS"`；
  4. 持久化 `apiKey`、`keyId`、`signKey`、`signKeyExpireAt`、`sid` 和 `deviceId`（响应缺 `sid` 时用发起登录的 `sid` 兜底），以及套餐资料、`supportModels` 和 `buckets`。
- **手动 API Key 表单**（备用）：
  - 必填 `apiKey`；可选填 `keyId`、`signKey`（base64）、`deviceId`。也兼容 `key_id`/`sign_key`/`signKeyB64` 别名与嵌套 `signKey` 对象导入。
  - **限制**：不填 `keyId` + `signKey` 时，taotoken 网关会拒绝未签名的对话 POST（插件会在本地提前提示补签）；手动账号没有 OAuth 会话 `sid`，不支持自动刷新签名密钥和实时额度回读。
  - 账号身份 `identity` 由稳定用户 ID/用户名或 API Key 哈希生成，**与显示昵称/备注名无关**，连续添加多把不同的 Key 不会互相覆盖。
- **对话转发**（`POST https://taotoken.net/api/v1/chat/completions`）：
  - `Authorization: Bearer` + `X-Tt` 签名头（`x-tt-keyid`、`x-tt-ts`、`x-tt-nonce`、`x-tt-sign`、`x-tt-sign-version: v1`、非空时的 `x-tt-device-id`），`Accept: text/event-stream`；
  - 按宿主契约强制 `stream: true`；**不默认注入 `stream_options`**（源插件也不注入，避免上游严格校验未知字段）；
  - **首段缓冲**：首个空 `role` 帧不会提前发送 `stream_head(200)`。出现真实文本/思考/工具调用（或缓冲超 64 KiB）前若上游报业务错误或内容审核拦截，请求在响应头提交前失败，宿主可正常刷新凭证/切换账号；EOF 时若已收到正常 `finish_reason` 但缺 `[DONE]` 会补全结束标记。
- **模型目录**（`catalog.accounts.v1` 按账号隔离）：
  - 账号 `supportModels` 快照非空时优先使用它（与源 `index.mjs` 实际行为一致，无需再调 `/models`）；
  - 为空时拉取 `GET https://taotoken.net/api/v1/models`（纯 Bearer 不签名）；
  - 上游拉取失败时返回 `refreshed: false` 保留现有清单，**不会把静态兜底伪装成 `remote: true`**；内置兜底模型为已验证的 `deepseek-v4-flash`；
  - 模型 id 保留完整原始字符串（含 `/` 的 id 不会被截断）。
  - **上下文窗口（`maxInputTokens`）不硬写兜底值**：只有上游 `/models` 显式给出有效正整数窗口时才声明（兼容 `context_window`/`contextWindow`/`context_length`/`contextLength`/`max_input_tokens`/`maxInputTokens`）；`supportModels` 快照、内置 `default_models` 及未提供窗口的行一律**省略 `maxInputTokens`**，交由主程序的 `models.dev` 自动补全层填充，或用户在「模型能力」弹窗中手动覆盖，不再把兜底的 128K 冒充成上游声明。
- **5 小时免费额度查询**（`usage.query`）：
  - 通过幂等 session-complete 端点回读最新 `codingPlan.buckets`，只筛选 `quotaCode == "5_hour"`（已用百分比 `usagePercent`，剩余为 `100 - used`）；
  - 输出 Agent2API 标准字段（`available`、`wallets[].balance/total`、`windows[]`、`subscription`、`quotaSources`）与 `planExpiresAt`；
  - **会话回读返回非 `SUCCESS`（如 `WAITING`/`EXPIRED`）或失败时不判为账号故障**：`/complete` 是 OAuth 会话端点，登录后可能回到 `WAITING`，不代表长期 `apiKey` 失效。此时若本地有登录快照中的 5 小时桶、且账号未标 `needsRelogin`，与源 `refreshBind` 一致**回退显示快照**（`status: "unknown"` + `note`/`warnings` 提示非实时，缓存 30 秒）；无可用快照、无 `sid`（手动 Key）或已标 `needsRelogin` 时返回宿主内置标准码 `usage_unavailable`（HTTP 503）——宿主将其归为用量提示（`unqueried` 而非 `failed`），内置 `NoUsageRetry` 阻止 1s/2s/4s 重试，非 403 状态既不设也不清 `needsRelogin`。
  - 实时结果缓存 60 秒；**只读**，不在用量查询里写 `account.update`。
- **签名密钥刷新**（`token.refresh`）：
  - 在账号锁内回读 session-complete，确认 `SUCCESS` 后用 CAS（`expect` 原值比较）写回轮换后的 `signKey`；无变化时不写库，避免污染 `credential_stamp`；
  - `/complete` 返回非 `SUCCESS`（`WAITING`/`EXPIRED` 等）、会话端点 401/403 或无 `sid` 时返回普通失败 `inscode_session_not_ready`（HTTP 503），**不把 OAuth 会话状态当作 API Key 失效来标记重登**，也绝不返回 `Ok(旧 token)` 冒充刷新成功；临时网络或 5xx 错误返回原始错误。
- **后台定时续期**：`token.expiring` 固定返回 `false`（对齐源插件“`auth.refresh` 不需要主动续期”的设计），避免后台拿常回 `WAITING` 的 OAuth 会话端点做定时续期而累计失败；`token.refresh` 仍可在被动/手动触发时尝试回读。

## 声明的网络白名单与宿主能力

`wasm.json` 网络白名单（安装预览时会展示）：
- `https://taotoken.net`（OAuth 页面、`/api/v1/models`、`/api/v1/chat/completions`）
- `https://api.taotoken.net`（`/v1/codex/session/{sid}/complete`）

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

1. 获取或自行构建 `agent2api-wasm-inscode-0.1.3-wasm32-unknown-unknown.zip`。
2. 打开 Agent2API → **插件** → **更多操作 → 从文件安装…**，选择这个 zip。
3. 安装预览会展示上面的 `origins` 和 `requires`，确认后安装。未签名包会标注为第三方/本地来源（属正常策略，不是伪造签名）。
4. 前往 **账号** 页面添加 **InsCode**（浏览器登录，或手动填写 API Key 及签名密钥）。

### 从 GitHub 仓库安装 / 社区收录（发布者操作）

本插件的目标仓库为 **https://github.com/qoqxkaqoq/agent2api-plugin-inscode**。当前按用户要求先设为**私有仓库**，私有阶段请使用本地安装包通过「从文件安装」导入（客户端对私有仓库无法走匿名 Releases API 做仓库直装，社区自动收录也要求公开仓库）；后续改为 Public 后，下方流程即可直接生效。

主程序从 GitHub 仓库直装时**只读 Release 里的 `*-wasm32-unknown-unknown.zip` 资产**，不会下载源码 zip 兜底。发布时请：

1. 建立你自己的公开 GitHub 仓库，**仓库根目录**包含 `pack.json`、`wasm.json`、`Cargo.toml`、`src/` 等（不要外层再套一层项目文件夹）；
2. 在 `pack.json` 中把可选字段 `homepage` 设为你自己的仓库地址（如 `"homepage": "https://github.com/qoqxkaqoq/agent2api-plugin-inscode"`；不设则客户端回退到仓库地址）；
3. 提交并推送与 `pack.json.version` 一致的 tag：**`v0.1.3`**（版本号同时保持与 `Cargo.toml` 一致）；
4. 创建**正式 Release**（非 Draft、非 Prerelease，tag `v0.1.3`），上传资产：
   - `agent2api-wasm-inscode-0.1.3-wasm32-unknown-unknown.zip`
   - `agent2api-wasm-inscode-0.1.3-wasm32-unknown-unknown.zip.sha256`（建议附带）
5. 若希望参与社区自动收录，再给仓库添加 GitHub Topic **`agent2api-plugin`**，并确保 `id` 不与其他已收录插件冲突。
6. 本仓库附带了 `.github/workflows/release.yml`：推送 `v<version>` 标签（如 `git tag v0.1.3 && git push origin v0.1.3`）即会自动跑全部测试和沙箱冒烟测试，构建并上传规范命名的安装包与 `.sha256` 到对应 Release。

> **发版后不要重新打包覆盖同名 Release 资产**：客户端社区目录会强校验 `asset.sha256`，替换字节会导致摘要漂移而拒绝安装。

## 本地一键构建与打包

环境要求：**Rust 1.88+**（含 `wasm32-unknown-unknown` target）、**Node.js 20+**。

```bash
rustup target add wasm32-unknown-unknown
node scripts/pack.mjs
```

这一条命令会依次完成：
1. `cargo test --locked`（41 个 Rust 单元测试：签名向量、错误分类、时间解析、账号身份隔离、字段映射等）；
2. `cargo build --release --target wasm32-unknown-unknown --locked`（显式独立 `target-dir` + 解析 Cargo JSON 产物路径，不受外层目录或其他 Cargo workspace 干扰）；
3. WASM 魔数/大小、导入模块（仅允许 `agent2api`，无 WASI）、必需导出（`memory`、`a2a_abi_version`、`a2a_alloc`、`a2a_call`、`a2a_message_limit`）检查；
4. `scripts/smoke-wasm.mjs`：在 Node 内置 V8 WebAssembly 引擎中真实实例化 `.wasm` 跑 11 组沙箱集成测试（可用 `--skip-smoke` 跳过）；
5. 严格 JSON 校验（拒绝重复键、UTF-8 BOM、超深嵌套）、收集图标与 `licenses/` 许可文本、生成确定性 Deflate 安装包；
6. 自校验 ZIP 本地头/中央目录一致性、ASCII 安全路径、无 `ui/`、根级 `pack.json`/`wasm.json`/入口 `.wasm` 齐全。

输出位置：
```text
dist/agent2api-wasm-inscode-0.1.3-wasm32-unknown-unknown.zip
dist/agent2api-wasm-inscode-0.1.3-wasm32-unknown-unknown.zip.sha256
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
| 手动 Key 签名与刷新 | 本机文件自带 keyId/signKey/deviceId | 需手动补 `keyId`/`signKey` 才能对话；无 `sid` 时不能刷新 signKey 或查实时额度 |
| `deviceId` 来源 | 优先插件 option → 本机 `device.json` → 随机 UUID | 每次登录生成随机 UUID，但持久化到账号 secret 并复用 |
| `token.refresh` | 源无 `auth.refresh`（`README` 标注 not needed） | 新增：session-complete 回读轮换 `signKey`，严格区分可重登与临时失败 |
| 用量来源 | `codingPlan.buckets` 5h 桶 + 本机 `taotoken.json` `usageFromCreds` 回退 | 实时 session-complete 回读（需 OAuth `sid`）+ 当次内层 buckets 快照；无本地文件回退；输出 Agent2API wallets/windows 标准字段 |
| 模型来源 | `meta.models`（`supportModels`）非空时优先，否则 `/api/v1/models`；内置回退 `deepseek-v4-flash` | 相同优先级与内置回退；额外通过 `catalog.accounts.v1` 交给宿主按账号缓存隔离 |
| 对话 body | 插件层不改写 body，`stream` 由调用方 SDK 决定，不注入 `stream_options` | 按 Agent2API `conversation` 契约强制 `stream: true`、改写模型 wire id；不注入 `stream_options`；增加 SSE 首段缓冲与宿主 SSE 字节输出 |
| 缺少签名密钥 | 回落纯 Bearer 发送，由网关回 `401 invalid_client_signature` | 本地提前报明确错误（`inscode_sign_key_missing`），省去必然失败的上游往返 |
| 签到 | 可选环境变量端点（默认关闭且端点未证实） | 不支持（`checkin: false`） |

## 仍需真实账号在线验收的项目（`verified: false` 的原因）

本地已用模拟宿主完成 Rust 单测和真实 `.wasm` 沙箱集成测试，并用无凭据 GET/OPTIONS 核实了公开端点存在性，
但以下项目前无法在不使用真实账号的前提下定论：

1. 未绑定 sid 调 `POST /complete`（空 body）在真实环境中的响应是否为 `HTTP 200` + `data.status: "WAITING"`（若是 401/403，按源和本插件逻辑都会立即判失败）；
2. `/complete` 的 `BOUND` 实际触发时序（登录页 `/bind` 已确认存在 `BOUND`，源与线上页面文案称其为“链接已被使用”；幂等 `/complete` 是否总是回 `SUCCESS` 待实测）；
3. 网关对带正确 `keyId`/`signKey`/`deviceId` 的对话 POST 签名与额度回读的线上验收；
4. 线上 `supportModels` 与 `/api/v1/models` 的实际差异、`context_window` 与 `endTime`/`expireAt` 的实际类型。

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
