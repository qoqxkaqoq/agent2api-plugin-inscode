#!/usr/bin/env node
/**
 * 真实 .wasm 沙箱集成冒烟测试（Node.js 20+ 内置 WebAssembly，零 npm 依赖，不使用 WASI）。
 *
 * 用法：
 *   node scripts/smoke-wasm.mjs [path/to/agent2api_wasm_inscode.wasm]
 *
 * 模拟主程序的 agent2api.call / agent2api.read 双向通道、宿主服务与流式 sink；
 * 每次 RPC 新建 WASM 实例（对齐宿主“实例不跨调用保留内存”模型），共享宿主侧账号库/登录状态。
 * 并镜像宿主的 LoginPoll serde 枚举、catalog::save 与 account_error_semantics 校验点。
 */
import assert from 'node:assert/strict'
import { createHash, createHmac, randomBytes } from 'node:crypto'
import { existsSync, readFileSync } from 'node:fs'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..')
const wasmPath = process.argv[2]
  ? resolve(process.argv[2])
  : join(root, 'target', 'agent2api-pack', 'wasm32-unknown-unknown', 'release', 'agent2api_wasm_inscode.wasm')

if (!existsSync(wasmPath)) {
  console.error(`找不到 WASM 文件：${wasmPath}\n请先运行 node scripts/pack.mjs 或传入 .wasm 路径。`)
  process.exit(2)
}

const CREDENTIAL_SCOPES = new Set([
  'account', 'provider', 'local', 'source', 'session', 'subscription', 'oauth', 'api',
  'credential', 'refresh', 'token', 'model', 'request', 'usage', 'none', 'unknown',
])
const UUID_V4_RE = /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/i
const OVERVIEW_URL = 'https://api.taotoken.net/v1/codex/coding_plan/overview'
const CHAT_URL = 'https://api.taotoken.net/coding/v1/chat/completions'
const CANONICAL_PATH = '/coding/v1/chat/completions'

function checkHostError(error) {
  assert(error && typeof error === 'object', '插件返回的 error 必须是对象')
  assert(typeof error.message === 'string' && error.message.length > 0, 'Error.message 必须非空')
  assert(Buffer.byteLength(error.message, 'utf8') <= 16 * 1024, 'Error.message 超过宿主 16 KiB 上限')
  if (error.credential_scope != null) {
    assert(CREDENTIAL_SCOPES.has(error.credential_scope), `非法 credential_scope：${error.credential_scope}`)
  }
  if (error.reset_at != null) {
    const ms = error.reset_at
    assert(Number.isInteger(ms) && ms >= 0 && ms <= (2 ** 53 - 1), `非法 reset_at：${ms}`)
    assert(!Number.isNaN(new Date(ms).getTime()), `chrono 无法解析的 reset_at：${ms}`)
  }
}

function checkLoginPollShape(reply) {
  assert(reply.result, `login.poll 必须返回 result：${JSON.stringify(reply.error || reply)}`)
  const p = reply.result
  assert(['pending', 'done', 'failed'].includes(p.state), `未知 LoginPoll state：${p.state}`)
  if (p.state === 'done') assert(p.account && p.account.identity && p.account.secret, 'LoginPoll::Done 缺 account')
  if (p.state === 'failed') assert(typeof p.message === 'string' && p.message.length > 0, 'LoginPoll::Failed 缺 message')
  if (p.hint != null) assert(typeof p.hint === 'string' && p.hint.length > 0 && p.hint.length <= 8192, 'LoginPoll hint 非法')
}

/** 镜像宿主 plugin_host/rpc.rs + plugin_host/wasm/catalog.rs 对 models.refresh / catalog::save 的硬校验。 */
function checkCatalogSaveCompatible(list) {
  assert(list && list.refreshed === true, '只有 refreshed=true 才能进入 catalog::save')
  assert.equal(typeof list.count, 'number', '宿主 rpc.rs 要求 wasm models.refresh 显式携带 count')
  assert(list.meta && list.meta.remote === true, 'catalog::save 要求 meta.remote == true')
  assert(Number.isInteger(list.meta.refreshed_at) && list.meta.refreshed_at >= 0, 'catalog::save 要求 refreshed_at >= 0')
  assert(Array.isArray(list.models) && list.models.length === list.count, 'count 必须等于 models.length')
  assert(list.models.length <= 4096, 'catalog 条目数超过宿主 4096 上限')
  assert(Buffer.byteLength(JSON.stringify({ models: list.models, meta: list.meta }), 'utf8') <= 256 * 1024,
    'catalog::list 拒绝超过 256 KiB 的单账号目录 JSON')
  for (const m of list.models) {
    assert(typeof m.id === 'string' && m.id.trim().length > 0 && m.id.length <= 512, `非法模型 id：${m.id}`)
  }
}

function canonicalJson(value) {
  if (Array.isArray(value)) return `[${value.map(canonicalJson).join(',')}]`
  if (value && typeof value === 'object') {
    return `{${Object.keys(value).sort().map(k => `${JSON.stringify(k)}:${canonicalJson(value[k])}`).join(',')}}`
  }
  return JSON.stringify(value)
}

function jsonEqual(a, b) {
  return canonicalJson(a) === canonicalJson(b)
}

function uuidFromOAuthUrl(url) {
  const parsed = new URL(url)
  const sid = parsed.searchParams.get('sid') || ''
  assert.match(sid, UUID_V4_RE, `非法 UUID sid：${sid}`)
  return sid
}

class MockHost {
  constructor() {
    this.now = Date.now()
    this.accounts = new Map()
    this.loginState = new Map()
    this.loginSeq = 0
    this.sessions = new Map()
    this.catalogs = new Map()
    this.httpScripts = []
    this.httpLog = []
    this.httpOpen = new Map()
    this.httpSeq = 0
    this.accountUpdateCalls = []
    this.resetStream()
    this.lockHeld = false
    this.currentFlow = ''
    this.currentAccount = ''
    this.streamingAllowed = false
  }

  resetStream() {
    this.headSent = false
    this.headCalls = []
    this.chunkCalls = []
  }

  pushHttp({ status = 200, headers = {}, body, chunks }) {
    const bodyChunks = chunks
      ? chunks.map(c => (Buffer.isBuffer(c) ? c : Buffer.from(c)))
      : [Buffer.isBuffer(body) ? body : Buffer.from(typeof body === 'string' ? body : JSON.stringify(body ?? {}))]
    this.httpScripts.push({ status, headers, bodyChunks })
  }

  takeHttp() {
    assert(this.httpScripts.length > 0, '插件发起了未预置脚本的上游 HTTP 请求：' + JSON.stringify(this.httpLog.at(-1)))
    return this.httpScripts.shift()
  }

  call(method, params) {
    const accountScoped = new Set(['account.get', 'account.update', 'lock.acquire'])
    if (accountScoped.has(method) && !this.currentAccount) {
      throw { message: `当前调用没有账号上下文（${method}）`, code: 'forbidden' }
    }
    switch (method) {
      case 'clock.now':
        return this.now
      case 'random.bytes':
        return randomBytes(params.length).toString('base64')
      case 'lock.acquire':
        if (this.lockHeld) throw { message: '同一次调用不能嵌套申请账号锁', code: 'forbidden' }
        this.lockHeld = true
        return 'account'
      case 'lock.release':
        this.lockHeld = false
        return null
      case 'account.get': {
        const rec = this.accounts.get(this.currentAccount)
        if (!rec) throw { message: `未知账号 ${this.currentAccount}`, code: 'forbidden' }
        return structuredClone(rec)
      }
      case 'account.update': {
        this.accountUpdateCalls.push(structuredClone(params))
        const rec = this.accounts.get(this.currentAccount)
        if (!rec) throw { message: '账号不存在', code: 'forbidden' }
        const publicText = JSON.stringify(params.public)
        for (const secretField of ['apiKey', 'accessToken', 'signKey']) {
          const val = params.secret[secretField]
          if (typeof val === 'string' && val.length >= 8 && publicText.includes(val)) {
            throw { message: `public 视图泄露凭据字段 ${secretField}`, code: 'forbidden' }
          }
        }
        if (jsonEqual(rec.secret, params.expect)) {
          rec.secret = structuredClone(params.secret)
          rec.public = structuredClone(params.public)
          rec.updated_at = ++this.now
          return { updated: true }
        }
        return { updated: false }
      }
      case 'state.get': {
        if (params.scope === 'login') assert(this.currentFlow, 'Scope::Login 缺少 Context.flow')
        const k = `${params.scope}:${params.scope === 'login' ? this.currentFlow : this.currentAccount}:${params.key}`
        const entry = this.loginState.get(k)
        if (!entry) return { revision: 0, schema: params.schema, value: null, compatible: true }
        return { ...entry, compatible: entry.schema === params.schema }
      }
      case 'state.compare_exchange': {
        if (params.scope === 'login') assert(this.currentFlow, 'Scope::Login 缺少 Context.flow')
        const k = `${params.scope}:${params.scope === 'login' ? this.currentFlow : this.currentAccount}:${params.key}`
        const entry = this.loginState.get(k)
        const rev = entry ? entry.revision : 0
        if (rev !== params.revision) return { updated: false, revision: rev }
        const nextRev = ++this.loginSeq
        this.loginState.set(k, { revision: nextRev, schema: params.schema, value: structuredClone(params.value) })
        return { updated: true, revision: nextRev }
      }
      case 'catalog.get':
        return structuredClone(this.catalogs.get(this.currentAccount) ?? null)
      case 'session.get':
        return structuredClone(this.sessions.get(params.id) ?? null)
      case 'session.put':
        this.sessions.set(params.id, structuredClone(params.value))
        return null
      case 'http.open': {
        assert(typeof params.url === 'string' && params.url.startsWith('https://'), `HTTP URL 非 https：${params.url}`)
        const origin = new URL(params.url).origin
        assert(['https://taotoken.net', 'https://api.taotoken.net'].includes(origin), `请求超出 origins 白名单：${origin}`)
        const script = this.takeHttp()
        const id = `http-${++this.httpSeq}`
        this.httpLog.push({ id, params: structuredClone(params) })
        this.httpOpen.set(id, { chunks: [...script.bodyChunks], cursor: 0 })
        return { status: script.status, headers: script.headers, id }
      }
      case 'http.read': {
        const h = this.httpOpen.get(params.id)
        if (!h) throw { message: 'HTTP 句柄已关闭', code: 'bad_params' }
        if (h.cursor >= h.chunks.length) {
          this.httpOpen.delete(params.id)
          return { done: true, data: '' }
        }
        const chunk = h.chunks[h.cursor++]
        return { done: false, data: chunk.toString('base64') }
      }
      case 'http.close':
        this.httpOpen.delete(params.id)
        return null
      case 'stream.head':
        assert(this.streamingAllowed, '非流式调用不允许 stream.head')
        assert(!this.headSent, '插件重复发送 stream.head')
        assert(params.status === 200, `stream.head 非预期状态：${params.status}`)
        this.headSent = true
        this.headCalls.push(structuredClone(params))
        return null
      case 'stream.chunk':
        assert(this.streamingAllowed, '非流式调用不允许 stream.chunk')
        assert(this.headSent, '插件在 stream.head 之前发送了 stream.chunk')
        this.chunkCalls.push(Buffer.from(params.data, 'base64'))
        return null
      default:
        throw { message: `MockHost 未实现的宿主方法：${method}`, code: 'unsupported' }
    }
  }
}

async function loadModule(bytes) {
  return WebAssembly.compile(bytes)
}

function makeInstance(module, host) {
  let pendingReply = Buffer.alloc(0)
  let instance = null
  const imports = {
    agent2api: {
      call(ptr, len) {
        const mem = new Uint8Array(instance.exports.memory.buffer)
        const req = JSON.parse(Buffer.from(mem.subarray(ptr, ptr + len)).toString('utf8'))
        let reply
        try {
          reply = JSON.stringify({ result: host.call(req.method, req.params ?? null) })
        } catch (err) {
          const msg = err && typeof err === 'object' && err.message ? String(err.message) : String(err)
          const clean = { message: `[${req.method}] ${msg}` }
          if (err && typeof err === 'object' && typeof err.code === 'string') clean.code = err.code
          reply = JSON.stringify({ error: clean })
        }
        pendingReply = Buffer.from(reply, 'utf8')
        return pendingReply.length
      },
      read(ptr, cap) {
        const n = Math.min(cap, pendingReply.length)
        new Uint8Array(instance.exports.memory.buffer).set(pendingReply.subarray(0, n), ptr)
        return n
      },
    },
  }
  instance = new WebAssembly.Instance(module, imports)
  return instance
}

async function main() {
  const module = await loadModule(readFileSync(wasmPath))
  const host = new MockHost()
  let failures = 0
  let passed = 0

  function rpc(method, params = {}, { flow = '', account = '', streaming = false } = {}) {
    const fullParams = {
      provider: 'inscode',
      ...(account ? { account } : {}),
      ...(flow ? { flow } : {}),
      ...params,
    }
    host.currentFlow = typeof fullParams.flow === 'string' ? fullParams.flow : ''
    host.currentAccount = typeof fullParams.account === 'string' ? fullParams.account : ''
    host.lockHeld = false
    host.streamingAllowed = streaming
    if (!streaming) host.resetStream()
    const input = Buffer.from(JSON.stringify({ method, params: fullParams }), 'utf8')
    const instance = makeInstance(module, host)
    const ptr = instance.exports.a2a_alloc(input.length)
    assert(ptr > 0, 'a2a_alloc 返回空指针')
    new Uint8Array(instance.exports.memory.buffer).set(input, ptr)
    const packed = BigInt(instance.exports.a2a_call(ptr, input.length))
    const outPtr = Number(packed & 0xffffffffn)
    const outLen = Number((packed >> 32n) & 0xffffffffn)
    const outBytes = new Uint8Array(instance.exports.memory.buffer).slice(outPtr, outPtr + outLen)
    const reply = JSON.parse(Buffer.from(outBytes).toString('utf8'))
    if (reply.error) checkHostError(reply.error)
    assert(!host.lockHeld, `RPC ${method} 结束后未释放账号锁`)
    return reply
  }

  async function test(name, fn) {
    try {
      await fn()
      passed++
      console.log(`  ✓ ${name}`)
    } catch (err) {
      failures++
      console.error(`  ✗ ${name}`)
      console.error('    ', err && err.stack ? err.stack.split('\n').slice(0, 5).join('\n     ') : err)
    }
  }

  console.log(`运行 WASM 沙箱集成测试（协议对齐官方 v2.4.5）：${wasmPath}`)

  await test('init / provider.info 元数据与能力声明完整', () => {
    const init = rpc('init')
    assert(init.result && init.result.length === 1, JSON.stringify(init))
    const meta = init.result[0]
    assert.equal(meta.id, 'inscode')
    assert.equal(meta.capabilities.web_login, true)
    assert.equal(meta.capabilities.refresh, true)
    assert(meta.error_semantics === undefined || meta.error_semantics.length === 0)
    assert(!('maxInputTokens' in meta.default_models[0]), '默认兜底不应硬写 maxInputTokens')
  })

  await test('auth.methods 标签为字符串', () => {
    for (const locale of ['zh-CN', 'en-US']) {
      const reply = rpc('admin.action', { action: 'auth.methods', payload: { locale } })
      assert(reply.result, JSON.stringify(reply.error || reply))
      const methods = reply.result.methods || reply.result
      assert.equal(methods.length, 2)
      for (const m of methods) {
        assert(typeof m.label === 'string' && m.label.length > 0)
        assert(Array.isArray(m.prompts))
        assert(typeof m.type === 'string')
      }
    }
  })

  await test('手动 normalize：身份稳定且不外泄凭据', () => {
    const mk = (key, label) => rpc('account.normalize', {
      name: label,
      source: { kind: 'manual', payload: { inputs: { apiKey: key } } },
    }).result
    const a1 = mk('manual-key-AAAAAA', '我的号')
    const b1 = mk('manual-key-BBBBBB', '我的号')
    const a2 = mk('manual-key-AAAAAA', '改名备注')
    assert(a1.identity && b1.identity && a1.identity !== b1.identity)
    assert.equal(a1.identity, a2.identity)
    assert(a1.public.hasApiKey && a1.public.hasSignKey === false && a1.public.hasAccessToken === false)
  })

  const oauthCtx = { accountId: 'acc-oauth' }

  await test('login.poll 对齐官方状态机：只有 EXPIRED/CONSUMED 终态，401/业务错误/未知状态均 pending(hint)', () => {
    const flowMain = 'flow-oauth-main'
    const start = rpc('login.start', { flow: flowMain, payload: { methodIndex: 0 } })
    assert(start.result, JSON.stringify(start.error || start))
    const sid = uuidFromOAuthUrl(start.result.url)
    assert.equal(new URL(start.result.url).origin + new URL(start.result.url).pathname, 'https://taotoken.net/oauth')
    assert.deepEqual(Array.from(new URL(start.result.url).searchParams.keys()), ['sid'], '官方 OAuth URL 只有 sid 参数')
    assert.equal(start.result.poll_interval_ms, 2000)

    for (const st of ['WAITING', 'PENDING', 'FAILED', 'REJECTED', 'BOUND', 'UNAUTHORIZED', 'unknown_future_state']) {
      host.pushHttp({ body: { code: 200, msg: 'success', data: { status: st } } })
      const p = rpc('login.poll', { flow: flowMain })
      checkLoginPollShape(p)
      assert.equal(p.result.state, 'pending', `${st} 应为 pending，实际 ${JSON.stringify(p.result)}`)
    }

    // 上游 HTTP 401 / 403：官方按 transient_error 继续轮询，不直接 failed。
    host.pushHttp({ status: 401, body: { status: '401', error: 'Unauthorized' } })
    const e401 = rpc('login.poll', { flow: flowMain })
    checkLoginPollShape(e401)
    assert.equal(e401.result.state, 'pending')
    assert(typeof e401.result.hint === 'string' && e401.result.hint.length > 0)

    // 业务码非 200（Spring code:900000 信封）：继续 pending。
    host.pushHttp({ body: { code: 900000, msg: '程序异常', data: null, err: 'temporary glitch' } })
    const e900 = rpc('login.poll', { flow: flowMain })
    checkLoginPollShape(e900)
    assert.equal(e900.result.state, 'pending')

    // EXPIRED / CONSUMED 是仅有的两个失败终态。
    for (const [flow, st] of [['flow-exp', 'EXPIRED'], ['flow-cons', 'CONSUMED']]) {
      const s = rpc('login.start', { flow, payload: { methodIndex: 0 } })
      assert(s.result?.flow === flow)
      host.pushHttp({ body: { code: 200, data: { status: st } } })
      const p = rpc('login.poll', { flow })
      checkLoginPollShape(p)
      assert.equal(p.result.state, 'failed', `${st} 应为 failed`)
    }

    // 主流程 SUCCESS：官方解析器最小字段集（token / tokenExpiresAt / apiKey / signKey，不含 codingPlan/sid）。
    host.pushHttp({
      body: {
        code: 200, msg: 'success',
        data: {
          status: 'SUCCESS',
          token: 'oauth-access-token-initial-001',
          tokenExpiresAt: host.now + 3_600_000,
          apiKey: 'oauth-api-key-123456789',
          username: 'oauth_user', nickname: 'OAuth 用户',
          signKey: { keyId: 'kid-oauth-1', signKey: 'AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=', expireAt: '2026-12-30 00:11:56' },
        },
      },
    })
    const done = rpc('login.poll', { flow: flowMain })
    checkLoginPollShape(done)
    assert.equal(done.result.state, 'done', JSON.stringify(done))
    const acc = done.result.account
    assert.equal(acc.secret.sid, sid)
    assert.match(acc.secret.deviceId, UUID_V4_RE)
    assert.equal(acc.secret.apiKey, 'oauth-api-key-123456789')
    assert.equal(acc.secret.accessToken, 'oauth-access-token-initial-001')
    assert(acc.secret.tokenExpiresAt && acc.secret.keyId === 'kid-oauth-1' && acc.secret.signKey)
    assert.equal(acc.public.hasAccessToken, true)
    assert(!JSON.stringify(acc.public).includes('oauth-access-token-initial-001'), 'public 不得泄露 OAuth access_token')

    // 核对所有 /complete 请求：POST、空 body、无 Content-Type、带 X-Tt-Device-Id 与每次唯一的 x-inscode-tt-request-id。
    const opens = host.httpLog.filter(l => l.params.url.includes('/complete'))
    assert(opens.length > 5)
    const reqIds = new Set()
    for (const o of opens) {
      const p = o.params
      assert.equal(p.method, 'POST')
      assert(p.body == null, `complete 不应带 body：${JSON.stringify(p.body)}`)
      assert(!('content-type' in p.headers), 'complete 不应带 content-type')
      assert(!('authorization' in p.headers), 'complete 不应带 authorization')
      assert(p.headers['x-tt-device-id'], 'complete 必须带 x-tt-device-id')
      assert.match(p.headers['x-inscode-tt-request-id'] || '', UUID_V4_RE)
      assert(p.headers['user-agent'].startsWith('InsCode/2.4.5(atomcode/'))
      reqIds.add(p.headers['x-inscode-tt-request-id'])
    }
    assert.equal(reqIds.size, opens.length, '每次 complete 请求的 x-inscode-tt-request-id 必须不同')

    host.accounts.set(oauthCtx.accountId, {
      id: oauthCtx.accountId, secret: structuredClone(acc.secret), public: structuredClone(acc.public), updated_at: 1,
    })
    host.catalogs.set(oauthCtx.accountId, null)
  })

  await test('models.refresh（无 supportModels）：GET /coding/v1/models 纯 Bearer 不签名，解析 context_len 与 data 数组', () => {
    host.httpLog = []
    host.pushHttp({
      status: 200, headers: { 'content-type': 'application/json' },
      body: {
        code: 200, data: [
          { id: 'vendor/model-x', name: 'Model X', context_len: 64000, max_tokens: 16384, modalities: ['text', 'image_url'] },
          { id: 'no-window-model', context_len: 0 },
        ],
      },
    })
    const ref = rpc('models.refresh', { account: oauthCtx.accountId, force: true }).result
    assert.equal(ref.refreshed, true, JSON.stringify(ref))
    checkCatalogSaveCompatible(ref)
    assert.equal(ref.count, 2)
    const mx = ref.models.find(m => m.id === 'vendor/model-x')
    const nw = ref.models.find(m => m.id === 'no-window-model')
    assert.equal(mx.maxInputTokens, 64000, '官方 context_len 必须映射为 maxInputTokens')
    assert.equal(mx.maxOutputTokens, 16384)
    assert.equal(mx.supportsImages, true)
    assert(!('maxInputTokens' in nw), 'context_len=0 视为未提供窗口，省略 maxInputTokens')

    const sent = host.httpLog.at(-1).params
    assert.equal(sent.url, 'https://api.taotoken.net/coding/v1/models')
    assert.equal(sent.method, 'GET')
    assert.equal(sent.headers.authorization, 'Bearer oauth-api-key-123456789')
    assert(!('x-tt-sign' in sent.headers), 'GET /models 不应签名')
    assert.match(sent.headers['x-inscode-tt-request-id'], UUID_V4_RE)
    host.catalogs.set(oauthCtx.accountId, structuredClone(ref))
  })

  await test('models.refresh：/coding/v1/models 失败回落 /v1/models，且兼容顶层 models 数组', () => {
    host.httpLog = []
    host.pushHttp({ status: 503, body: { message: 'bad gateway' } })
    host.pushHttp({
      status: 200,
      body: { models: [{ model: 'fallback-model', context_length: 32000 }] },
    })
    const ref = rpc('models.refresh', { account: oauthCtx.accountId, force: true }).result
    assert.equal(ref.refreshed, true, JSON.stringify(ref))
    checkCatalogSaveCompatible(ref)
    assert.equal(ref.models[0].id, 'fallback-model')
    assert.equal(ref.models[0].maxInputTokens, 32000)
    assert.deepEqual(host.httpLog.map(h => h.params.url), [
      'https://api.taotoken.net/coding/v1/models',
      'https://api.taotoken.net/v1/models',
    ])
    host.catalogs.set(oauthCtx.accountId, structuredClone(ref))
  })

  await test('models.refresh：supportModels 定范围 + 公开目录补 contextLen/模态，公开目录未收录的不编造窗口', () => {
    const rec = host.accounts.get(oauthCtx.accountId)
    rec.secret.models = ['deepseek-flash', 'deepseek-v4-flash', 'plan-only-model']
    host.sessions.clear()
    host.httpLog = []
    host.pushHttp({
      status: 200,
      body: {
        code: 200, msg: 'success',
        data: [
          { id: 'deepseek-flash', name: 'DeepSeek-Flash', supportedModalities: ['text', 'image_url'], ext: { contextLen: 1000000, maxTokens: 128000, tags: ['深度思考'] } },
          { id: 'not-in-plan-model', name: '不该越权出现', ext: { contextLen: 555555 } },
        ],
      },
    })
    const ref = rpc('models.refresh', { account: oauthCtx.accountId, force: true }).result
    assert.equal(ref.refreshed, true)
    checkCatalogSaveCompatible(ref)
    assert.deepEqual(ref.models.map(m => m.id), ['deepseek-flash', 'deepseek-v4-flash', 'plan-only-model'], '必须严格限定在 supportModels 集合内')
    const flash = ref.models[0]
    assert.equal(flash.name, 'DeepSeek-Flash')
    assert.equal(flash.maxInputTokens, 1000000)
    assert.equal(flash.maxOutputTokens, 128000)
    assert.equal(flash.supportsImages, true)
    assert.equal(flash.supportsReasoning, true)
    assert(!('maxInputTokens' in ref.models[1]), '公开目录未收录的 supportModels 条目不应编造 maxInputTokens')
    assert(!('maxInputTokens' in ref.models[2]))

    assert.equal(host.httpLog.length, 1)
    const sent = host.httpLog[0].params
    assert.equal(sent.url, 'https://api.taotoken.net/v1/open/model/model_list')
    assert.equal(sent.method, 'GET')
    assert(!('authorization' in sent.headers), '公开模型目录不应带 Authorization')
    assert.match(sent.headers['x-inscode-tt-request-id'], UUID_V4_RE)
    host.catalogs.set(oauthCtx.accountId, structuredClone(ref))
  })

  await test('usage.query 实时额度走 /v1/codex/coding_plan/overview（Bearer OAuth token、不查 /complete）', () => {
    const rec = host.accounts.get(oauthCtx.accountId)
    rec.secret.buckets = [{ quotaCode: '5_hour', usagePercent: 10, endTime: '2026-10-29 03:30:05' }]
    host.sessions.clear()
    host.httpLog = []
    const updatesBefore = host.accountUpdateCalls.length
    host.pushHttp({
      body: {
        code: 200, msg: 'success',
        data: {
          goodsName: 'InsCode Free', planTier: 'free', periodEnd: '2026-12-31 23:59:59',
          buckets: [
            { quotaCode: '5_hour', usagePercent: 25, endTime: '2026-10-29 03:30' },
            { quotaCode: '1_week', usagePercent: 80 },
          ],
        },
      },
    })
    const reply = rpc('usage.query', { account: oauthCtx.accountId })
    assert(reply.result, JSON.stringify(reply.error || reply))
    assert(Math.abs(reply.result.available - 75) < 1e-9)
    assert.equal(reply.result.wallets.length, 1)
    assert.equal(reply.result.subscription.status, 'active')
    assert.equal(reply.result.subscription.planName, 'InsCode Free')
    assert.equal(reply.result.windows[0].resetsAt > 0, true)
    assert.equal(host.httpLog.length, 1, 'usage.query 只应打一次额度概览请求，绝不再打 /complete')
    const sent = host.httpLog[0].params
    assert.equal(sent.method, 'GET')
    assert.equal(sent.url, OVERVIEW_URL)
    assert.equal(sent.headers.authorization, 'Bearer oauth-access-token-initial-001', '额度接口必须用 OAuth accessToken Bearer')
    assert.match(sent.headers['x-inscode-tt-request-id'], UUID_V4_RE)
    assert(!('x-tt-sign' in sent.headers) && !('x-tt-device-id' in sent.headers))
    assert(sent.body == null)
    assert.equal(host.accountUpdateCalls.length, updatesBefore, '实时查询不应写 account.update')
  })

  await test('usage.query：401 内部触发官方 /auth/token/refresh 并自动重试一次，CAS 写回 accessToken 与 signKey', () => {
    const rec = host.accounts.get(oauthCtx.accountId)
    rec.secret.tokenExpiresAt = String(host.now + 3_600_000) // 远离过期，不触发预刷新
    host.sessions.clear()
    host.httpLog = []
    const updatesBefore = host.accountUpdateCalls.length
    const newSign = Buffer.from('rotated-sign-key-32-bytes-value!').toString('base64')

    host.pushHttp({ status: 401, body: { status: '401', error: 'Unauthorized' } })
    host.pushHttp({
      body: {
        code: 200, msg: 'success',
        data: {
          access_token: 'oauth-access-token-refreshed-002',
          token_expires_at: host.now + 7_200_000,
          user: { id: 'user-99', name: 'OAuth 用户' },
          sign_key: { key_id: 'kid-oauth-2', sign_key: newSign, expire_at: '2027-01-01 00:00:00' },
        },
      },
    })
    host.pushHttp({
      body: { code: 200, data: { goodsName: 'InsCode Free', buckets: [{ quotaCode: '5_hour', usagePercent: 40, endTime: '2026-10-29 05:00:00' }] } },
    })

    const reply = rpc('usage.query', { account: oauthCtx.accountId })
    assert(reply.result, `401 内部刷新重试应成功：${JSON.stringify(reply.error || reply)}`)
    assert(Math.abs(reply.result.available - 60) < 1e-9)
    assert.equal(reply.result.subscription.status, 'active')
    assert.equal(host.httpLog.length, 3, '应为 概览401 -> 续期 -> 概览重试 三步')
    const [reqOverview1, reqRefresh, reqOverview2] = host.httpLog.map(h => h.params)
    assert.equal(reqOverview1.url, OVERVIEW_URL)
    assert.equal(reqOverview1.headers.authorization, 'Bearer oauth-access-token-initial-001')
    assert.equal(reqRefresh.method, 'POST')
    assert.equal(reqRefresh.url, `https://api.taotoken.net/v1/codex/auth/token/refresh?deviceId=${rec.secret.deviceId}`)
    assert.equal(reqRefresh.headers.authorization, 'Bearer oauth-access-token-initial-001', '刷新接口用旧 OAuth access_token 做 Bearer')
    assert.equal(reqRefresh.headers['x-tt-device-id'], rec.secret.deviceId)
    assert.match(reqRefresh.headers['x-inscode-tt-request-id'], UUID_V4_RE)
    assert(!('content-type' in reqRefresh.headers) && reqRefresh.body == null)
    assert.equal(reqOverview2.headers.authorization, 'Bearer oauth-access-token-refreshed-002', '重试概览必须用刷新后的新 token')

    assert.equal(host.accountUpdateCalls.length, updatesBefore + 1, '刷新应恰好 CAS 写回一次')
    const after = host.accounts.get(oauthCtx.accountId).secret
    assert.equal(after.accessToken, 'oauth-access-token-refreshed-002')
    assert.equal(after.signKey, newSign)
    assert.equal(after.keyId, 'kid-oauth-2')
    assert.equal(after.signKeyExpireAt, '2027-01-01 00:00:00')
    assert.equal(after.apiKey, 'oauth-api-key-123456789', '续期不换长期 apiKey')
    assert(after.deviceId, 'deviceId 必须保持')
  })

  await test('usage.query 失败降级：快照回退 unknown，无快照/已标 needsRelogin 回 usage_unavailable(503) 而非 401/红错', () => {
    const rec = host.accounts.get(oauthCtx.accountId)
    const savedBuckets = structuredClone(rec.secret.buckets)
    const snapshot5h = [{ quotaCode: '5_hour', usagePercent: 10, endTime: '2026-10-29 03:30:05' }]
    const updatesBefore = host.accountUpdateCalls.length

    // 1. 无 5h 快照 + 上游 503：返回 usage_unavailable 503（绝不返回 401，避免宿主红错链）。
    rec.secret.buckets = [{ quotaCode: '1_week', usagePercent: 20 }]
    host.sessions.clear()
    host.pushHttp({ status: 503, body: { msg: 'temporary unavailable' } })
    const noSnap = rpc('usage.query', { account: oauthCtx.accountId })
    assert(noSnap.error, '无快照失败应返回提示错误')
    assert.equal(noSnap.error.code, 'usage_unavailable')
    assert.equal(noSnap.error.status, 503)
    assert.notEqual(noSnap.error.code, 'relogin_required')

    // 2. 有快照 + 业务错误信封：返回 Ok 快照并标 unknown + warnings。
    rec.secret.buckets = structuredClone(snapshot5h)
    host.sessions.clear()
    host.pushHttp({ body: { code: 900000, msg: '程序异常', data: null, err: 'upstream busy' } })
    const fallback = rpc('usage.query', { account: oauthCtx.accountId })
    assert(fallback.result, JSON.stringify(fallback.error || fallback))
    assert.equal(fallback.result.subscription.status, 'unknown')
    assert(Math.abs(fallback.result.available - 90) < 1e-9)
    assert(Array.isArray(fallback.result.warnings) && fallback.result.warnings[0].includes('非实时'))

    // 3. 已标 needsRelogin：即使 overview 成功也不准乱写，只有失败时不准返回 Ok 清标记。
    rec.needsRelogin = true
    host.sessions.clear()
    host.pushHttp({ status: 503, body: { msg: 'still down' } })
    const flagged = rpc('usage.query', { account: oauthCtx.accountId })
    assert(flagged.error && flagged.error.code === 'usage_unavailable' && flagged.error.status === 503)
    assert.equal(rec.needsRelogin, true)
    assert.equal(host.accountUpdateCalls.length, updatesBefore)
    delete rec.needsRelogin
    rec.secret.buckets = savedBuckets
    host.sessions.clear()
  })

  await test('usage.query 对手动 API Key 账号：fallback Bearer apiKey 探测一次，401 不触发刷新也不报重登', () => {
    const manual = rpc('account.normalize', {
      source: { kind: 'manual', payload: { apiKey: 'manual-usage-key-123' } },
    }).result
    host.accounts.set('acc-manual-u', { id: 'acc-manual-u', secret: manual.secret, public: manual.public })
    host.sessions.clear()
    host.httpLog = []

    // 1. 接口拒绝 apiKey 当 Bearer（401）-> 只发 1 次请求，不刷新、不报红，返回 usage_unavailable 503。
    host.pushHttp({ status: 401, body: { status: '401', error: 'Unauthorized' } })
    const rejected = rpc('usage.query', { account: 'acc-manual-u' })
    assert(rejected.error && rejected.error.code === 'usage_unavailable' && rejected.error.status === 503)
    assert.equal(host.httpLog.length, 1, '无 OAuth token 的 401 不应触发续期或重试')
    assert.equal(host.httpLog[0].params.headers.authorization, `Bearer ${manual.secret.apiKey}`)

    // 2. 若服务端接受 apiKey -> 返回实时 5h 读数。
    host.sessions.clear()
    host.pushHttp({ body: { code: 200, data: { buckets: [{ quotaCode: '5_hour', usagePercent: 5 }] } } })
    const accepted = rpc('usage.query', { account: 'acc-manual-u' })
    assert(accepted.result, JSON.stringify(accepted.error || accepted))
    assert(Math.abs(accepted.result.available - 95) < 1e-9)
  })

  await test('token.refresh 与 token.expiring：官方刷新接口契约与宿主语义对齐', () => {
    const rec = host.accounts.get(oauthCtx.accountId)
    const beforeUpdates = host.accountUpdateCalls.length
    const keyB64 = Buffer.from('next-camelcase-sign-key-1234567890').toString('base64')
    host.httpLog = []

    host.pushHttp({
      body: {
        code: 200, msg: 'success',
        data: {
          accessToken: 'oauth-access-token-camel-003',
          tokenExpiresAt: host.now + 86_400_000,
          signKey: { keyId: 'kid-oauth-3', signKey: keyB64, expireAt: '2027-02-01 00:00:00' },
        },
      },
    })
    const ok = rpc('token.refresh', { account: oauthCtx.accountId })
    assert.equal(ok.result, 'oauth-api-key-123456789', 'token.refresh 返回网关 apiKey 字符串')
    assert.equal(host.accountUpdateCalls.length, beforeUpdates + 1)
    const s = rec.secret
    assert.equal(s.accessToken, 'oauth-access-token-camel-003')
    assert.equal(s.signKey, keyB64)
    assert.equal(s.keyId, 'kid-oauth-3')
    assert.equal(s.apiKey, 'oauth-api-key-123456789')
    const rUrl = new URL(host.httpLog[0].params.url)
    assert.equal(rUrl.pathname, '/v1/codex/auth/token/refresh')
    assert.equal(rUrl.searchParams.get('deviceId'), s.deviceId)

    // 只有 HTTP 401 映射 relogin_required。
    host.pushHttp({ status: 401, body: { msg: 'token invalid' } })
    const dead401 = rpc('token.refresh', { account: oauthCtx.accountId })
    assert(dead401.error && dead401.error.status === 401 && dead401.error.code === 'relogin_required', JSON.stringify(dead401.error))

    // 503 / 业务码失败不携带 relogin_required，防止误标 needsRelogin。
    host.pushHttp({ status: 503, body: { msg: 'service unavailable' } })
    const transient = rpc('token.refresh', { account: oauthCtx.accountId })
    assert(transient.error && transient.error.code !== 'relogin_required')
    assert.equal(transient.error.status, 503)

    host.pushHttp({ body: { code: 40001, msg: 'refresh rejected' } })
    const bizErr = rpc('token.refresh', { account: oauthCtx.accountId })
    assert(bizErr.error && bizErr.error.code === 'inscode_refresh_transient' && bizErr.error.status === 503)

    // token.expiring：临期 60s 与宿主 minLeadMs。
    assert.equal(rpc('token.expiring', { account: oauthCtx.accountId }).result, false)
    s.tokenExpiresAt = String(host.now + 30_000)
    assert.equal(rpc('token.expiring', { account: oauthCtx.accountId }).result, true)
    s.tokenExpiresAt = String(host.now + 4 * 60_000)
    assert.equal(rpc('token.expiring', { account: oauthCtx.accountId, minLeadMs: 10 * 60_000 }).result, true)
    assert.equal(rpc('token.expiring', { account: oauthCtx.accountId, minLeadMs: 60_000 }).result, false)
    s.tokenExpiresAt = String(host.now + 86_400_000)

    // 手动无 OAuth token 账号：expiring=false，refresh 返回 credential_refresh_unavailable 且不发请求。
    host.accounts.set('acc-manual', {
      id: 'acc-manual',
      secret: rpc('account.normalize', {
        source: { kind: 'manual', payload: { apiKey: 'manual-no-sid-key', keyId: 'k', signKey: 'AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=' } },
      }).result.secret,
      public: { name: 'manual' },
    })
    assert.equal(rpc('token.expiring', { account: 'acc-manual' }).result, false)
    const httpBefore = host.httpLog.length
    const manualRefresh = rpc('token.refresh', { account: 'acc-manual' })
    assert(manualRefresh.error && manualRefresh.error.code === 'credential_refresh_unavailable' && manualRefresh.error.status === 503)
    assert.equal(host.httpLog.length, httpBefore, '无 OAuth token 时不应发起刷新请求')
  })

  await test('对话 SSE 链路：官方 URL、canonical path、6 个 X-Tt 头 + x-inscode-tt-request-id + UA + 条件 session 头', () => {
    const rec = host.accounts.get(oauthCtx.accountId)
    rec.secret.keyId = 'kid-sign-test'
    rec.secret.signKey = 'AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8='
    rec.secret.deviceId = '11111111-2222-4333-8444-555555555555'
    const keyBytes = Buffer.from(rec.secret.signKey, 'base64')
    const sse = [
      'data: {"id":"c1","object":"chat.completion.chunk","model":"deepseek-flash","choices":[{"index":0,"delta":{"role":"assistant","content":""}}]}\n\n',
      'data: {"id":"c1","object":"chat.completion.chunk","model":"deepseek-flash","choices":[{"index":0,"delta":{"content":"你好"}}]}\n\n',
      'data: {"id":"c1","object":"chat.completion.chunk","model":"deepseek-flash","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}\n\n',
      'data: [DONE]\n\n',
    ]
    host.httpLog = []
    host.pushHttp({ status: 200, headers: { 'content-type': 'text/event-stream' }, chunks: sse.map(s => Buffer.from(s)) })
    host.resetStream()
    const reply = rpc('conversation', {
      account: oauthCtx.accountId, session: 'conv-session-xyz-1',
      body: { model: 'deepseek-flash', messages: [{ role: 'user', content: 'hi' }] }, stream: true,
    }, { streaming: true })
    assert(!reply.error, JSON.stringify(reply.error))
    assert.equal(host.headCalls.length, 1)
    const out = Buffer.concat(host.chunkCalls).toString('utf8')
    assert(out.includes('"你好"') && out.endsWith('data: [DONE]\n\n'), out)

    const sent = host.httpLog.at(-1).params
    assert.equal(sent.method, 'POST')
    assert.equal(sent.url, CHAT_URL)
    assert.equal(sent.headers.accept, 'text/event-stream')
    assert.equal(sent.headers['content-type'], 'application/json')
    assert.equal(sent.headers['user-agent'], 'InsCode/2.4.5(atomcode/5.2.3)')
    assert.equal(sent.headers.authorization, `Bearer ${rec.secret.apiKey}`)
    assert.equal(sent.headers['x-atomcode-session-id'], 'conv-session-xyz-1')
    assert.equal(sent.headers['x-tt-keyid'], rec.secret.keyId)
    assert.equal(sent.headers['x-tt-sign-version'], 'v1')
    assert.equal(sent.headers['x-tt-device-id'], rec.secret.deviceId)
    assert.match(sent.headers['x-inscode-tt-request-id'], UUID_V4_RE)
    assert(sent.headers['x-inscode-tt-request-id'] !== sent.headers['x-tt-nonce'])

    const rawBody = Buffer.from(sent.body, 'base64')
    const bodyJson = JSON.parse(rawBody.toString('utf8'))
    assert.equal(bodyJson.stream, true)
    assert(!('stream_options' in bodyJson))

    const bodySha = createHash('sha256').update(rawBody).digest('hex')
    const expected = createHmac('sha256', keyBytes)
      .update(['POST', CANONICAL_PATH, sent.headers['x-tt-ts'], sent.headers['x-tt-nonce'], rec.secret.keyId, bodySha].join('\n'))
      .digest('hex')
    assert.equal(sent.headers['x-tt-sign'], expected, '必须按 /coding/v1/chat/completions canonical 验签')

    // 不传 session 时条件头省略（对齐官方 len != 0 判断）。
    host.pushHttp({ status: 200, headers: { 'content-type': 'text/event-stream' },
      chunks: [Buffer.from('data: {"id":"c5","choices":[{"index":0,"delta":{"content":"ok"},"finish_reason":"stop"}]}\n\ndata: [DONE]\n\n')] })
    host.resetStream()
    const noSess = rpc('conversation', { account: oauthCtx.accountId, body: { model: 'deepseek-flash', messages: [] } }, { streaming: true })
    assert(!noSess.error)
    assert(!('x-atomcode-session-id' in host.httpLog.at(-1).params.headers))
  })

  await test('对话错误分类：SSE 内 429 首段拦截、401 invalid_client_signature 与 content_filter 保持宿主契约', () => {
    host.pushHttp({
      status: 200, headers: { 'content-type': 'text/event-stream' },
      chunks: [
        Buffer.from('data: {"id":"c2","choices":[{"index":0,"delta":{"role":"assistant","content":""}}]}\n\n'),
        Buffer.from('data: {"error":{"code":429,"message":"5-hour limit reached"}}\n\n'),
      ],
    })
    host.resetStream()
    const e429 = rpc('conversation', { account: oauthCtx.accountId, body: { model: 'deepseek-flash', messages: [] } }, { streaming: true })
    assert(e429.error && e429.error.status === 429 && e429.error.code === 'inscode_quota_limited')
    assert.equal(host.headCalls.length, 0)

    host.pushHttp({ status: 401, headers: { 'content-type': 'text/plain' }, body: 'invalid_client_signature: bad sign' })
    host.resetStream()
    const e401 = rpc('conversation', { account: oauthCtx.accountId, body: { model: 'deepseek-flash' } }, { streaming: true })
    assert(e401.error && e401.error.status === 401 && e401.error.code === 'inscode_sign_rejected')
    assert(e401.error.credential_scope === undefined)
    assert(e401.error.code !== 'relogin_required', '对话 401 不应携带 relogin_required，留给宿主走 auth refresh_then_switch')

    host.pushHttp({
      status: 200, headers: { 'content-type': 'text/event-stream' },
      chunks: [
        Buffer.from('data: {"id":"c3","choices":[{"index":0,"delta":{"role":"assistant"}}]}\n\n'),
        Buffer.from('data: {"id":"c3","choices":[{"index":0,"delta":{},"finish_reason":"content_filter"}]}\n\n'),
      ],
    })
    host.resetStream()
    const eContent = rpc('conversation', { account: oauthCtx.accountId, body: { model: 'deepseek-flash' } }, { streaming: true })
    assert(eContent.error && eContent.error.status === 403 && eContent.error.code === 'content_filter')
    assert.equal(host.headCalls.length, 0)
  })

  await test('含 / 的上游模型 id 经对话保持完整不被截断', () => {
    host.pushHttp({
      status: 200, headers: { 'content-type': 'text/event-stream' },
      chunks: [Buffer.from('data: {"id":"c4","choices":[{"index":0,"delta":{"content":"ok"},"finish_reason":"stop"}]}\n\ndata: [DONE]\n\n')],
    })
    host.resetStream()
    const conv = rpc('conversation', { account: oauthCtx.accountId, body: { model: 'vendor/model-x', messages: [] } }, { streaming: true })
    assert(!conv.error, JSON.stringify(conv.error))
    const sentBody = JSON.parse(Buffer.from(host.httpLog.at(-1).params.body, 'base64').toString('utf8'))
    assert.equal(sentBody.model, 'vendor/model-x')
  })

  console.log(`\n结果：${passed} 通过，${failures} 失败。`)
  if (failures > 0) process.exit(1)
}

main().catch(err => {
  console.error(err)
  process.exit(1)
})
