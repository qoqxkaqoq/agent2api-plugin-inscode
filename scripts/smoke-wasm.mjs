#!/usr/bin/env node
/**
 * 真实 .wasm 沙箱集成冒烟测试（Node.js 20+ 内置 WebAssembly，零 npm 依赖，不使用 WASI）。
 *
 * 用法：
 *   node scripts/smoke-wasm.mjs [path/to/agent2api_wasm_inscode.wasm]
 *
 * MockHost 支持按 urlMatch 匹配请求与 repeat 持久响应（支持函数 body 按请求体动态生成），
 * 镜像宿主 LoginPoll serde 枚举、catalog::save 与 account_error_semantics 校验点。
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
const MODEL_DETAIL_URL = 'https://api.taotoken.net/v1/goods/models/model_detail'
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
    this.httpScripts = [] // {status, headers, bodyChunks, bodyFn, urlMatch, repeat}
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

  resetHttp() {
    this.httpScripts = []
    this.httpLog = []
    this.httpOpen.clear()
  }

  pushHttp({ status = 200, headers = {}, body, chunks, urlMatch, repeat = false }) {
    const bodyFn = typeof body === 'function' ? body : null
    const bodyChunks = bodyFn
      ? []
      : chunks
        ? chunks.map(c => (Buffer.isBuffer(c) ? c : Buffer.from(c)))
        : [Buffer.isBuffer(body) ? body : Buffer.from(typeof body === 'string' ? body : JSON.stringify(body ?? {}))]
    this.httpScripts.push({ status, headers, bodyChunks, bodyFn, urlMatch, repeat: Boolean(repeat) })
  }

  _matches(script, url) {
    if (script.urlMatch === undefined || script.urlMatch === null) return true
    if (typeof script.urlMatch === 'function') return script.urlMatch(url)
    return url.includes(script.urlMatch)
  }

  takeHttp(url, reqParams) {
    let idx = this.httpScripts.findIndex(s => !s.repeat && s.urlMatch != null && this._matches(s, url))
    if (idx === -1) idx = this.httpScripts.findIndex(s => !s.repeat && (s.urlMatch === undefined || s.urlMatch === null))
    if (idx === -1) idx = this.httpScripts.findIndex(s => s.repeat && this._matches(s, url))
    assert(idx !== -1,
      `插件发起了未预置脚本的上游 HTTP 请求：url=${url}，剩余脚本=${JSON.stringify(this.httpScripts.map(s => s.urlMatch ?? 'any'))}`)
    const script = this.httpScripts[idx]
    if (!script.repeat) this.httpScripts.splice(idx, 1)
    const status = script.status
    let bodyChunks = script.bodyChunks
    if (script.bodyFn) {
      const produced = script.bodyFn(structuredClone(reqParams))
      bodyChunks = [Buffer.isBuffer(produced) ? produced : Buffer.from(typeof produced === 'string' ? produced : JSON.stringify(produced ?? {}))]
    }
    return { status, headers: script.headers, bodyChunks }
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
        for (const secretField of ['apiKey', 'accessToken', 'signKey', 'webToken']) {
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
        const script = this.takeHttp(params.url, params)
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

function pushEmptyGoodsDefault(host) {
  host.pushHttp({
    urlMatch: '/v1/goods/models/model_detail',
    repeat: true,
    body: { code: 200, msg: 'success', data: { goods: { free: 100000, left: null } } },
  })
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

  console.log(`运行 WASM 沙箱集成测试（v0.2.2 含免费 Tokens / 模型可用性修复）：${wasmPath}`)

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

  await test('auth.methods 标签为字符串且含可选 webToken 字段', () => {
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
      const keys = methods[1].prompts.map(p => p.key)
      assert(keys.includes('apiKey') && keys.includes('webToken'))
    }
  })

  await test('手动 normalize：身份稳定、webToken 支持整段 JSON 粘贴且不外泄', () => {
    const mk = (key, label) => rpc('account.normalize', {
      name: label,
      source: { kind: 'manual', payload: { inputs: { apiKey: key } } },
    }).result
    const a1 = mk('manual-key-AAAAAA', '我的号')
    const b1 = mk('manual-key-BBBBBB', '我的号')
    assert(a1.identity !== b1.identity && a1.identity === mk('manual-key-AAAAAA', '改名备注').identity)
    assert.equal(a1.public.hasWebToken, false)

    const withWeb = rpc('account.normalize', {
      source: { kind: 'manual', payload: {
        apiKey: 'manual-apikey-for-web-token-test',
        webToken: '{"token":"web-jwt-secret-abcdef","refreshToken":"web-refresh-xyz"}',
      } },
    }).result
    assert.equal(withWeb.secret.webToken, 'web-jwt-secret-abcdef')
    assert.equal(withWeb.public.hasWebToken, true)
    assert(!JSON.stringify(withWeb.public).includes('web-jwt-secret-abcdef'))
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
      host.resetHttp()
      host.pushHttp({ body: { code: 200, msg: 'success', data: { status: st } } })
      const p = rpc('login.poll', { flow: flowMain })
      checkLoginPollShape(p)
      assert.equal(p.result.state, 'pending', `${st} 应为 pending，实际 ${JSON.stringify(p.result)}`)
    }

    host.resetHttp()
    host.pushHttp({ status: 401, body: { status: '401', error: 'Unauthorized' } })
    const e401 = rpc('login.poll', { flow: flowMain })
    checkLoginPollShape(e401)
    assert.equal(e401.result.state, 'pending')
    assert(typeof e401.result.hint === 'string' && e401.result.hint.length > 0)

    host.resetHttp()
    host.pushHttp({ body: { code: 900000, msg: '程序异常', data: null, err: 'temporary glitch' } })
    assert.equal(rpc('login.poll', { flow: flowMain }).result.state, 'pending')

    host.resetHttp()
    for (const [flow, st] of [['flow-exp', 'EXPIRED'], ['flow-cons', 'CONSUMED']]) {
      const s = rpc('login.start', { flow, payload: { methodIndex: 0 } })
      assert(s.result?.flow === flow)
      host.pushHttp({ body: { code: 200, data: { status: st } } })
      const p = rpc('login.poll', { flow })
      checkLoginPollShape(p)
      assert.equal(p.result.state, 'failed', `${st} 应为 failed`)
    }

    host.httpLog = []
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
    assert(!JSON.stringify(acc.public).includes('oauth-access-token-initial-001'))

    // 同一 flow 再跑一遍此前所有 /complete 请求的格式检查
    const allOpens = host.httpLog.filter(l => l.params.url.includes('/complete'))
    assert.equal(allOpens.length, 1)
    const p0 = allOpens[0].params
    assert.equal(p0.method, 'POST')
    assert(p0.body == null && !('content-type' in p0.headers) && !('authorization' in p0.headers))
    assert(p0.headers['x-tt-device-id'] === acc.secret.deviceId)
    assert.match(p0.headers['x-inscode-tt-request-id'] || '', UUID_V4_RE)

    host.accounts.set(oauthCtx.accountId, {
      id: oauthCtx.accountId, secret: structuredClone(acc.secret), public: structuredClone(acc.public), updated_at: 1,
    })
    host.catalogs.set(oauthCtx.accountId, null)
  })

  await test('models.refresh（无 supportModels）：GET /coding/v1/models 纯 Bearer 不签名，解析 context_len 与 data 数组', () => {
    host.resetHttp()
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
    assert.equal(mx.maxInputTokens, 64000)
    assert.equal(mx.maxOutputTokens, 16384)
    assert.equal(mx.supportsImages, true)
    assert(!('maxInputTokens' in nw))

    const sent = host.httpLog.at(-1).params
    assert.equal(sent.url, 'https://api.taotoken.net/coding/v1/models')
    assert.equal(sent.headers.authorization, 'Bearer oauth-api-key-123456789')
    assert(!('x-tt-sign' in sent.headers))
    assert.match(sent.headers['x-inscode-tt-request-id'], UUID_V4_RE)
    host.catalogs.set(oauthCtx.accountId, structuredClone(ref))
  })

  await test('models.refresh：/coding/v1/models 失败回落 /v1/models，且兼容顶层 models 数组', () => {
    host.resetHttp()
    host.pushHttp({ status: 503, body: { message: 'bad gateway' } })
    host.pushHttp({ status: 200, body: { models: [{ model: 'fallback-model', context_length: 32000 }] } })
    const ref = rpc('models.refresh', { account: oauthCtx.accountId, force: true }).result
    assert.equal(ref.refreshed, true)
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
    host.resetHttp()
    host.pushHttp({
      urlMatch: 'model_list',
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
    assert.deepEqual(ref.models.map(m => m.id), ['deepseek-flash', 'deepseek-v4-flash', 'plan-only-model'])
    assert.equal(ref.models[0].maxInputTokens, 1000000)
    assert.equal(ref.models[0].maxOutputTokens, 128000)
    assert.equal(ref.models[0].supportsImages, true)
    assert.equal(ref.models[0].supportsReasoning, true)
    assert(!('maxInputTokens' in ref.models[1]))
    assert(!('maxInputTokens' in ref.models[2]))

    assert.equal(host.httpLog.length, 1)
    const sent = host.httpLog[0].params
    assert.equal(sent.url, 'https://api.taotoken.net/v1/open/model/model_list')
    assert(!('authorization' in sent.headers))
    assert.match(sent.headers['x-inscode-tt-request-id'], UUID_V4_RE)
    host.catalogs.set(oauthCtx.accountId, structuredClone(ref))
  })

  // 清理模型快照，避免污染后续使用 usage.query 的候选模型（各 usage 测试自行指定候选模型）。
  host.accounts.get(oauthCtx.accountId).secret.models = []
  host.catalogs.set(oauthCtx.accountId, null)

  await test('usage.query 实时 5h 额度走 /v1/codex/coding_plan/overview（免费 Tokens 无 left 时不干扰）', () => {
    const rec = host.accounts.get(oauthCtx.accountId)
    rec.secret.buckets = [{ quotaCode: '5_hour', usagePercent: 10, endTime: '2026-10-29 03:30:05' }]
    rec.secret.models = ['m-free']
    host.sessions.clear()
    host.resetHttp()
    pushEmptyGoodsDefault(host)
    const updatesBefore = host.accountUpdateCalls.length
    host.pushHttp({
      urlMatch: 'coding_plan/overview',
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

    const overviewCalls = host.httpLog.filter(l => l.params.url === OVERVIEW_URL)
    assert.equal(overviewCalls.length, 1, '5h 实时查询只打一次 overview')
    assert(!host.httpLog.some(l => l.params.url.includes('/complete')), 'usage.query 绝不调 /complete')
    const sent = overviewCalls[0].params
    assert.equal(sent.method, 'GET')
    assert.equal(sent.headers.authorization, 'Bearer oauth-access-token-initial-001')
    assert(!('x-tt-sign' in sent.headers) && !('x-tt-device-id' in sent.headers))
    assert(sent.body == null)
    assert.equal(host.accountUpdateCalls.length, updatesBefore)
  })

  await test('usage.query：overview 401 内部触发官方 /auth/token/refresh 并自动重试一次，CAS 写回 accessToken 与 signKey', () => {
    const rec = host.accounts.get(oauthCtx.accountId)
    rec.secret.tokenExpiresAt = String(host.now + 3_600_000)
    rec.secret.models = []
    host.sessions.clear()
    host.resetHttp()
    pushEmptyGoodsDefault(host)
    const updatesBefore = host.accountUpdateCalls.length
    const newSign = Buffer.from('rotated-sign-key-32-bytes-value!').toString('base64')

    // 使用显式 urlMatch 非 repeat 一次性脚本精确按序匹配 overview 的 3 步（401 -> refresh -> 200）
    host.pushHttp({ urlMatch: 'coding_plan/overview', status: 401, body: { status: '401', error: 'Unauthorized' } })
    host.pushHttp({
      urlMatch: '/auth/token/refresh',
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
      urlMatch: 'coding_plan/overview',
      body: { code: 200, data: { goodsName: 'InsCode Free', buckets: [{ quotaCode: '5_hour', usagePercent: 40, endTime: '2026-10-29 05:00:00' }] } },
    })

    const reply = rpc('usage.query', { account: oauthCtx.accountId })
    assert(reply.result, `401 内部刷新重试应成功：${JSON.stringify(reply.error || reply)}`)
    assert(Math.abs(reply.result.available - 60) < 1e-9)
    assert.equal(reply.result.subscription.status, 'active')
    const flow = host.httpLog.filter(l => l.params.url !== MODEL_DETAIL_URL)
    assert.equal(flow.length, 3)
    const [reqOverview1, reqRefresh, reqOverview2] = flow.map(h => h.params)
    assert.equal(reqOverview1.url, OVERVIEW_URL)
    assert.equal(reqOverview1.headers.authorization, 'Bearer oauth-access-token-initial-001')
    assert.equal(reqRefresh.method, 'POST')
    assert.equal(reqRefresh.url, `https://api.taotoken.net/v1/codex/auth/token/refresh?deviceId=${rec.secret.deviceId}`)
    assert.equal(reqRefresh.headers.authorization, 'Bearer oauth-access-token-initial-001')
    assert.equal(reqRefresh.headers['x-tt-device-id'], rec.secret.deviceId)
    assert(reqRefresh.body == null)
    assert.equal(reqOverview2.headers.authorization, 'Bearer oauth-access-token-refreshed-002')

    assert.equal(host.accountUpdateCalls.length, updatesBefore + 1)
    const after = host.accounts.get(oauthCtx.accountId).secret
    assert.equal(after.accessToken, 'oauth-access-token-refreshed-002')
    assert.equal(after.signKey, newSign)
    assert.equal(after.keyId, 'kid-oauth-2')
    assert.equal(after.signKeyExpireAt, '2027-01-01 00:00:00')
    assert.equal(after.apiKey, 'oauth-api-key-123456789')
  })

  await test('usage.query 失败降级：快照回退 unknown，无快照/已标 needsRelogin 回 usage_unavailable(503) 而非 401/红错', () => {
    const rec = host.accounts.get(oauthCtx.accountId)
    rec.secret.models = []
    const snapshot5h = [{ quotaCode: '5_hour', usagePercent: 10, endTime: '2026-10-29 03:30:05' }]
    const updatesBefore = host.accountUpdateCalls.length

    rec.secret.buckets = [{ quotaCode: '1_week', usagePercent: 20 }]
    host.sessions.clear()
    host.resetHttp()
    pushEmptyGoodsDefault(host)
    host.pushHttp({ urlMatch: 'coding_plan/overview', status: 503, body: { msg: 'temporary unavailable' } })
    const noSnap = rpc('usage.query', { account: oauthCtx.accountId })
    assert(noSnap.error && noSnap.error.code === 'usage_unavailable' && noSnap.error.status === 503)

    rec.secret.buckets = structuredClone(snapshot5h)
    host.sessions.clear()
    host.resetHttp()
    pushEmptyGoodsDefault(host)
    host.pushHttp({ urlMatch: 'coding_plan/overview', body: { code: 900000, msg: '程序异常', data: null, err: 'upstream busy' } })
    const fallback = rpc('usage.query', { account: oauthCtx.accountId })
    assert(fallback.result, JSON.stringify(fallback.error || fallback))
    assert.equal(fallback.result.subscription.status, 'unknown')
    assert(Math.abs(fallback.result.available - 90) < 1e-9)

    rec.needsRelogin = true
    host.sessions.clear()
    host.resetHttp()
    pushEmptyGoodsDefault(host)
    host.pushHttp({ urlMatch: 'coding_plan/overview', status: 503, body: { msg: 'still down' } })
    const flagged = rpc('usage.query', { account: oauthCtx.accountId })
    assert(flagged.error && flagged.error.code === 'usage_unavailable' && flagged.error.status === 503)
    assert.equal(rec.needsRelogin, true)
    assert.equal(host.accountUpdateCalls.length, updatesBefore)
    delete rec.needsRelogin
    rec.secret.buckets = structuredClone(snapshot5h)
    host.sessions.clear()
  })

  // ===== 新增：免费 Tokens（model_detail -> goods.left/free）专项测试 =====

  await test('免费 Tokens（model_detail）：OAuth Bearer 自动查询成功，展示各模型 left/free 卡片并与 5h 共存', () => {
    const rec = host.accounts.get(oauthCtx.accountId)
    rec.secret.accessToken = 'oauth-access-token-refreshed-002'
    rec.secret.tokenExpiresAt = String(host.now + 3_600_000)
    rec.secret.models = ['deepseek-flash', 'qwen3.8-27b']
    delete rec.secret.webToken
    host.catalogs.set(oauthCtx.accountId, null)
    host.sessions.clear()
    host.resetHttp()

    const seenModels = []
    host.pushHttp({
      urlMatch: '/v1/goods/models/model_detail',
      repeat: true,
      body: (req) => {
        assert.equal(req.method, 'POST')
        assert(req.body, 'model_detail 必须携带 JSON body')
        const parsed = JSON.parse(Buffer.from(req.body, 'base64').toString('utf8'))
        seenModels.push(parsed.modelName)
        const table = {
          'deepseek-flash': { left: 100000, free: 100000 },
          'qwen3.8-27b': { left: 8500, free: 10000 },
        }
        const pair = table[parsed.modelName] || { left: 0, free: 100000 }
        return { code: 200, msg: 'success', data: { goods: { ext: pair } } }
      },
    })
    host.pushHttp({
      urlMatch: 'coding_plan/overview',
      body: { code: 200, data: { goodsName: 'InsCode Free', buckets: [{ quotaCode: '5_hour', usagePercent: 30 }] } },
    })

    const reply = rpc('usage.query', { account: oauthCtx.accountId })
    assert(reply.result, JSON.stringify(reply.error || reply))
    const out = reply.result
    assert.equal(out.unit, 'Tokens')
    assert.equal(out.available, 100000)
    assert.equal(out.subscription.status, 'active')
    assert(out.subscription.note.includes('deepseek-flash 100,000/100,000'), out.subscription.note)

    const freeWallets = out.wallets.filter(w => w.type === 'free_token_quota')
    assert.equal(freeWallets.length, 2)
    assert.equal(freeWallets[0].displayName, 'deepseek-flash 免费 Tokens')
    assert.equal(freeWallets[0].balance, 100000)
    assert.equal(freeWallets[0].total, 100000)
    assert.equal(freeWallets[1].displayName, 'qwen3.8-27b 免费 Tokens')
    assert.equal(freeWallets[1].balance, 8500)
    assert.equal(freeWallets[1].remainingPercent, 85)
    assert(out.windows.some(w => w.window === '5h'), '5h 窗口卡片一并保留')

    assert.deepEqual(seenModels, ['deepseek-flash', 'qwen3.8-27b'], '按候选模型逐个传 modelName（模型 id）')
    const detailReqs = host.httpLog.filter(l => l.params.url === MODEL_DETAIL_URL)
    assert.equal(detailReqs.length, 2, '凭据锁定后每个模型只发 1 次请求')
    for (const d of detailReqs) {
      const h = d.params.headers
      assert.equal(h.authorization, 'Bearer oauth-access-token-refreshed-002')
      assert.equal(h['x-auth-type'], 'taotoken')
      assert.equal(h['content-type'], 'application/json')
    }
  })

  await test('免费 Tokens：粘贴 userInfo JSON 解析 webToken 并按网页原样裸 token 头发送；left 从 goods 顶层补；5h 失败也不影响', () => {
    const norm = rpc('account.normalize', {
      source: { kind: 'manual', payload: {
        apiKey: 'manual-key-for-web-token-test-456',
        webToken: '{"token":"web-userinfo-jwt-token-xyz","refreshToken":"web-refresh-123"}',
      } },
    }).result
    norm.secret.models = ['deepseek-v4-flash']
    host.accounts.set('acc-webfree', { id: 'acc-webfree', secret: norm.secret, public: norm.public })
    host.catalogs.set('acc-webfree', null)
    host.sessions.clear()
    host.resetHttp()

    host.pushHttp({
      urlMatch: '/v1/goods/models/model_detail',
      body: {
        code: 200, msg: 'success',
        data: { goods: { ext: '{"free":200000,"contextLen":64000}', left: 65000, free: 200000 } },
      },
    })
    host.pushHttp({ urlMatch: 'coding_plan/overview', status: 503, body: { msg: 'overview down' } })

    const reply = rpc('usage.query', { account: 'acc-webfree' })
    assert(reply.result, `5h 失败时免费 Tokens 仍应独立返回 Ok：${JSON.stringify(reply.error || reply)}`)
    assert.equal(reply.result.available, 65000, 'left 应从 goods 顶层补齐')
    assert.equal(reply.result.unit, 'Tokens')
    assert.equal(reply.result.wallets.length, 1)
    assert.equal(reply.result.wallets[0].total, 200000, 'free 从字符串 ext 解析')
    assert.equal(reply.result.subscription.status, 'active')

    const detailReq = host.httpLog.find(l => l.params.url === MODEL_DETAIL_URL).params
    assert.equal(detailReq.headers.authorization, 'web-userinfo-jwt-token-xyz', 'webToken 应按网页拦截器原样放裸 token，不加 Bearer')
    assert.equal(detailReq.headers['x-auth-type'], 'taotoken')
    const body = JSON.parse(Buffer.from(detailReq.body, 'base64').toString('utf8'))
    assert.deepEqual(body, { modelName: 'deepseek-v4-flash' })
  })

  await test('免费 Tokens：首选凭据 401 后自动换下一种格式并锁定给后续模型复用', () => {
    const rec = host.accounts.get(oauthCtx.accountId)
    rec.secret.accessToken = 'oauth-token-for-401-switch'
    rec.secret.models = ['m-one', 'm-two']
    delete rec.secret.webToken
    host.catalogs.set(oauthCtx.accountId, null)
    host.sessions.clear()
    host.resetHttp()

    // 1. 第一次 model_detail（Bearer 变体）返回 401（一次性脚本优先匹配）
    host.pushHttp({ urlMatch: '/v1/goods/models/model_detail', status: 401, body: { msg: 'unauthorized' } })
    // 2. 后续持久脚本按当前 Authorization 返回不同 left，验证确实换了凭据且锁定后不再用旧凭据
    const authSeen = []
    host.pushHttp({
      urlMatch: '/v1/goods/models/model_detail',
      repeat: true,
      body: (req) => {
        const auth = req.headers.authorization
        authSeen.push(auth)
        const m = JSON.parse(Buffer.from(req.body, 'base64').toString('utf8')).modelName
        const left = m === 'm-one' ? 12345 : 67890
        return { code: 200, data: { goods: { left, free: 100000 } } }
      },
    })
    host.pushHttp({ urlMatch: 'coding_plan/overview', status: 503, body: { msg: 'down' } })

    const reply = rpc('usage.query', { account: oauthCtx.accountId })
    assert(reply.result, JSON.stringify(reply.error || reply))
    assert.equal(reply.result.freeTokens.length, 2)
    const r0 = reply.result.freeTokens.find(x => x.modelId === 'm-one')
    const r1 = reply.result.freeTokens.find(x => x.modelId === 'm-two')
    assert(r0 && r1 && r0.remainingTokens === 12345 && r1.remainingTokens === 67890)
    // 第 1 个请求是 Bearer（返回 401）；第 2 个请求必须已换成裸 token；第 3 个（m-two）直接用锁定的裸 token
    const allAuths = host.httpLog.filter(l => l.params.url === MODEL_DETAIL_URL).map(l => l.params.headers.authorization)
    assert.equal(allAuths.length, 3, JSON.stringify(allAuths))
    assert.equal(allAuths[0], 'Bearer oauth-token-for-401-switch')
    assert.equal(allAuths[1], 'oauth-token-for-401-switch')
    assert.equal(allAuths[2], 'oauth-token-for-401-switch', '锁定成功后第二个模型不再重试旧的 Bearer 格式')
    assert.deepEqual(authSeen, ['oauth-token-for-401-switch', 'oauth-token-for-401-switch'])
  })

  await test('免费 Tokens 兜底安全：只有模板 free 而 left=null 时绝不把模板值当余额', () => {
    const norm = rpc('account.normalize', {
      source: { kind: 'manual', payload: { apiKey: 'manual-apikey-without-web-token-1' } },
    }).result
    norm.secret.models = ['only-template-model']
    host.accounts.set('acc-tmpl', { id: 'acc-tmpl', secret: norm.secret, public: norm.public })
    host.catalogs.set('acc-tmpl', null)
    host.sessions.clear()
    host.resetHttp()

    pushEmptyGoodsDefault(host) // goods: { free: 100000, left: null }
    host.pushHttp({ urlMatch: 'coding_plan/overview', status: 401, body: { status: '401', error: 'Unauthorized' } })

    const reply = rpc('usage.query', { account: 'acc-tmpl' })
    assert(reply.error, '没有真实 left 且无 5h 时必须走 usage_unavailable 提示，不得编造余额')
    assert.equal(reply.error.code, 'usage_unavailable')
    assert.equal(reply.error.status, 503)
    assert.notEqual(reply.error.code, 'relogin_required')
    assert(reply.error.message.includes('网页 token') || reply.error.message.includes('免费 Tokens'), reply.error.message)
  })

  // 恢复 acc-oauth 干净凭据供后续测试
  host.accounts.get(oauthCtx.accountId).secret.models = []

  await test('usage.query 对手动 API Key 账号：fallback Bearer apiKey 探测 5h，401 不触发刷新也不报重登', () => {
    const manual = rpc('account.normalize', {
      source: { kind: 'manual', payload: { apiKey: 'manual-usage-key-123' } },
    }).result
    host.accounts.set('acc-manual-u', { id: 'acc-manual-u', secret: manual.secret, public: manual.public })
    host.sessions.clear()
    host.resetHttp()
    pushEmptyGoodsDefault(host)

    host.pushHttp({ urlMatch: 'coding_plan/overview', status: 401, body: { status: '401', error: 'Unauthorized' } })
    const rejected = rpc('usage.query', { account: 'acc-manual-u' })
    assert(rejected.error && rejected.error.code === 'usage_unavailable' && rejected.error.status === 503)
    const ovCalls = host.httpLog.filter(l => l.params.url === OVERVIEW_URL)
    assert.equal(ovCalls.length, 1)
    assert.equal(ovCalls[0].params.headers.authorization, `Bearer ${manual.secret.apiKey}`)

    host.sessions.clear()
    host.pushHttp({ urlMatch: 'coding_plan/overview', body: { code: 200, data: { buckets: [{ quotaCode: '5_hour', usagePercent: 5 }] } } })
    const accepted = rpc('usage.query', { account: 'acc-manual-u' })
    assert(accepted.result, JSON.stringify(accepted.error || accepted))
    assert(Math.abs(accepted.result.available - 95) < 1e-9)
  })

  await test('token.refresh 与 token.expiring：官方刷新接口契约与宿主语义对齐', () => {
    const rec = host.accounts.get(oauthCtx.accountId)
    const beforeUpdates = host.accountUpdateCalls.length
    const keyB64 = Buffer.from('next-camelcase-sign-key-1234567890').toString('base64')
    host.resetHttp()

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
    assert.equal(ok.result, 'oauth-api-key-123456789')
    assert.equal(host.accountUpdateCalls.length, beforeUpdates + 1)
    const s = rec.secret
    assert.equal(s.accessToken, 'oauth-access-token-camel-003')
    assert.equal(s.signKey, keyB64)
    assert.equal(s.keyId, 'kid-oauth-3')
    assert.equal(s.apiKey, 'oauth-api-key-123456789')

    host.resetHttp()
    host.pushHttp({ status: 401, body: { msg: 'token invalid' } })
    const dead401 = rpc('token.refresh', { account: oauthCtx.accountId })
    assert(dead401.error && dead401.error.status === 401 && dead401.error.code === 'relogin_required')

    host.resetHttp()
    host.pushHttp({ status: 503, body: { msg: 'service unavailable' } })
    const transient = rpc('token.refresh', { account: oauthCtx.accountId })
    assert(transient.error && transient.error.code !== 'relogin_required' && transient.error.status === 503)

    host.resetHttp()
    host.pushHttp({ body: { code: 40001, msg: 'refresh rejected' } })
    const bizErr = rpc('token.refresh', { account: oauthCtx.accountId })
    assert(bizErr.error && bizErr.error.code === 'inscode_refresh_transient' && bizErr.error.status === 503)

    assert.equal(rpc('token.expiring', { account: oauthCtx.accountId }).result, false)
    s.tokenExpiresAt = String(host.now + 30_000)
    assert.equal(rpc('token.expiring', { account: oauthCtx.accountId }).result, true)
    s.tokenExpiresAt = String(host.now + 4 * 60_000)
    assert.equal(rpc('token.expiring', { account: oauthCtx.accountId, minLeadMs: 10 * 60_000 }).result, true)
    assert.equal(rpc('token.expiring', { account: oauthCtx.accountId, minLeadMs: 60_000 }).result, false)
    s.tokenExpiresAt = String(host.now + 86_400_000)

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
    assert.equal(host.httpLog.length, httpBefore)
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
    host.resetHttp()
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

    const rawBody = Buffer.from(sent.body, 'base64')
    const bodyJson = JSON.parse(rawBody.toString('utf8'))
    assert.equal(bodyJson.stream, true)
    assert(!('stream_options' in bodyJson))

    const bodySha = createHash('sha256').update(rawBody).digest('hex')
    const expected = createHmac('sha256', keyBytes)
      .update(['POST', CANONICAL_PATH, sent.headers['x-tt-ts'], sent.headers['x-tt-nonce'], rec.secret.keyId, bodySha].join('\n'))
      .digest('hex')
    assert.equal(sent.headers['x-tt-sign'], expected)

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

  await test('classify 输出只含宿主 ErrorClass 四种 kind（quota_limited/token_expired/content_blocked/fatal）', () => {
    const cases = [
      { status: 429, body: { error: { code: 429, message: '5-hour limit reached' } } },
      { status: 429, body: { error: { code: 429, message: 'deepseek_for_coding requires active Coding Plan quota' } } },
      { status: 401, body: { error: { message: 'invalid token' } } },
      { status: 403, body: { code: 'content_filter' } },
      { status: 400, body: { error: { message: 'bad request' } } },
      { status: 200, body: { code: 429, msg: 'deepseek_for_coding requires active Coding Plan quota' } },
    ]
    const allowed = new Set(['quota_limited', 'token_expired', 'content_blocked', 'fatal'])
    for (const c of cases) {
      const out = rpc('classify', c).result
      assert(allowed.has(out.kind), `非法 kind：${out.kind}（${JSON.stringify(c)}）`)
      assert(typeof out.message === 'string' && out.message.length > 0)
      if (out.reset_at != null) checkHostError({ message: out.message, reset_at: out.reset_at })
    }
    const plan = rpc('classify', { status: 429, body: { error: { code: 429, message: 'deepseek_for_coding requires active Coding Plan quota' } } }).result
    assert.equal(plan.kind, 'fatal')
    assert.equal(plan.status, 429)
    assert(!plan.message.includes('等待窗口重置'))
    const quota = rpc('classify', { status: 429, body: { error: { code: 429, message: '5-hour limit reached' } } }).result
    assert.equal(quota.kind, 'quota_limited')
  })

  await test('模型可用性：旧内置 id 命中 requires active Coding Plan 时按 supportModels 别名重试一次', () => {
    const rec = host.accounts.get(oauthCtx.accountId)
    const prevModels = rec.secret.models
    const prevCatalog = host.catalogs.get(oauthCtx.accountId)
    rec.secret.models = ['deepseek-flash']
    host.catalogs.set(oauthCtx.accountId, null)
    host.resetHttp()
    try {
      let calls = 0
      const sse = [
        'data: {"id":"c6","choices":[{"index":0,"delta":{"content":"ok"},"finish_reason":"stop"}]}',
        'data: [DONE]',
        '',
      ].join('\n\n') + '\n\n'
      host.pushHttp({
        urlMatch: CHAT_URL,
        status: 200,
        headers: { 'content-type': 'application/json' },
        repeat: true,
        body: (req) => {
          const sent = JSON.parse(Buffer.from(req.body, 'base64').toString('utf8'))
          calls++
          if (sent.model === 'deepseek-v4-flash') {
            return { code: 429, msg: 'deepseek_for_coding requires active Coding Plan quota' }
          }
          return { choices: [{ index: 0, message: { role: 'assistant', content: 'ok' }, finish_reason: 'stop' }] }
        },
      })
      host.catalogs.set(oauthCtx.accountId, { models: [{ id: 'deepseek-v4-flash' }, { id: 'deepseek-flash' }], meta: { remote: true, refreshed_at: host.now } })
      host.resetStream()
      const conv = rpc('conversation', { account: oauthCtx.accountId, body: { model: 'deepseek-v4-flash', messages: [] } }, { streaming: true })
      assert(!conv.error, JSON.stringify(conv.error))
      assert.equal(calls, 2, '应只对旧 id 重试一次')
      const sentModels = host.httpLog.filter(l => l.params.url === CHAT_URL).map(l => JSON.parse(Buffer.from(l.params.body, 'base64').toString('utf8')).model)
      assert.deepEqual(sentModels, ['deepseek-v4-flash', 'deepseek-flash'])
    } finally {
      rec.secret.models = prevModels
      host.catalogs.set(oauthCtx.accountId, prevCatalog)
    }
  })

  await test('模型可用性：账号 supportModels 不含别名时不静默替换，原样返回模型不可用错误', () => {
    const rec = host.accounts.get(oauthCtx.accountId)
    const prevModels = rec.secret.models
    const prevCatalog = host.catalogs.get(oauthCtx.accountId)
    rec.secret.models = ['some-other-model']
    host.catalogs.set(oauthCtx.accountId, null)
    host.resetHttp()
    try {
      let calls = 0
      host.pushHttp({
        urlMatch: CHAT_URL,
        status: 200,
        headers: { 'content-type': 'application/json' },
        body: () => {
          calls++
          return { code: 429, msg: 'deepseek_for_coding requires active Coding Plan quota' }
        },
      })
      host.catalogs.set(oauthCtx.accountId, { models: [{ id: 'deepseek-v4-flash' }, { id: 'deepseek-flash' }], meta: { remote: true, refreshed_at: host.now } })
      host.resetStream()
      const conv = rpc('conversation', { account: oauthCtx.accountId, body: { model: 'deepseek-v4-flash', messages: [] } }, { streaming: true })
      assert(conv.error && conv.error.status === 429 && conv.error.code === 'account_model_unavailable', JSON.stringify(conv.error))
      assert(!conv.error.message.includes('等待窗口重置'), conv.error.message)
      assert(conv.error.message.includes('deepseek_for_coding requires active Coding Plan quota'), conv.error.message)
      assert.equal(calls, 1, '不支持别名时不得重试')
    } finally {
      rec.secret.models = prevModels
      host.catalogs.set(oauthCtx.accountId, prevCatalog)
    }
  })

  await test('模型可用性：默认模型已改为官方 deepseek-flash 且不含旧内置 id', () => {
    const list = rpc('models.list', { account: oauthCtx.accountId }).result
    assert(list.models.some(m => m.id === 'deepseek-flash'), JSON.stringify(list.models))
    assert(!list.models.some(m => m.id === 'deepseek-v4-flash'), '默认目录不应再暴露旧内置 deepseek-v4-flash')
  })

  console.log(`\n结果：${passed} 通过，${failures} 失败。`)
  if (failures > 0) process.exit(1)
}

main().catch(err => {
  console.error(err)
  process.exit(1)
})
