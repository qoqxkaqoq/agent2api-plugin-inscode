#!/usr/bin/env node
/**
 * 真实 .wasm 沙箱集成冒烟测试（Node.js 20+ 内置 WebAssembly，零 npm 依赖，不使用 WASI）。
 *
 * 用法：
 *   node scripts/smoke-wasm.mjs [path/to/agent2api_wasm_inscode.wasm]
 *
 * 模拟主程序的 agent2api.call / agent2api.read 双向通道、宿主服务与流式 sink；
 * 每次 RPC 新建 WASM 实例（对齐宿主“实例不跨调用保留内存”模型），共享宿主侧账号库/登录状态。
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
  assert.match(sid, /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/i, `非法 UUID sid：${sid}`)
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
    this.httpScripts = [] // [{status, headers, chunks: Buffer[]}]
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
        const key = typeof params.secret.apiKey === 'string' ? params.secret.apiKey : ''
        if (key.length >= 8 && publicText.includes(key)) throw { message: 'public 视图泄露凭据', code: 'forbidden' }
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
    // 与宿主 Context::new 一致：flow 与 account 上下文都从最终 RPC params 里读取。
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
      console.error('    ', err && err.stack ? err.stack.split('\n').slice(0, 4).join('\n     ') : err)
    }
  }

  console.log(`运行 WASM 沙箱集成测试：${wasmPath}`)

  await test('init / provider.info 元数据与能力声明完整', () => {
    const init = rpc('init')
    assert(init.result, JSON.stringify(init))
    assert.equal(init.result.length, 1)
    const meta = init.result[0]
    assert.equal(meta.id, 'inscode')
    assert.equal(meta.capabilities.web_login, true)
    assert.equal(meta.capabilities.refresh, true)
    assert(meta.error_semantics === undefined || meta.error_semantics.length === 0)
    assert.equal(meta.default_models[0].id, 'deepseek-v4-flash')
    assert(!('maxInputTokens' in meta.default_models[0]), '默认兜底不应硬写 maxInputTokens')
  })

  await test('auth.methods 标签为字符串（含 SDK prepare_methods 后处理）', () => {
    for (const locale of ['zh-CN', 'en-US']) {
      const reply = rpc('admin.action', { action: 'auth.methods', payload: { locale } })
      assert(reply.result, JSON.stringify(reply.error || reply))
      const methods = reply.result.methods || reply.result
      assert.equal(methods.length, 2)
      assert.equal(typeof methods[0].label, 'string')
      assert.equal(typeof methods[1].label, 'string')
      assert(methods[0].label !== methods[1].label)
      // 镜像宿主 session.rs LoginMethodMetadata 解析：label 非空字符串、prompts 数组、type 字符串。
      for (const m of methods) {
        assert(typeof m.label === 'string' && m.label.length > 0)
        assert(Array.isArray(m.prompts))
        assert(typeof m.type === 'string')
      }
    }
  })

  await test('手动 normalize：不同 API Key 不互相覆盖，相同 Key 身份稳定', () => {
    const mk = (key, label) => rpc('account.normalize', {
      name: label,
      source: { kind: 'manual', payload: { inputs: { apiKey: key } } },
    }).result
    const a1 = mk('manual-key-AAAAAA', '我的号')
    const b1 = mk('manual-key-BBBBBB', '我的号')
    const a2 = mk('manual-key-AAAAAA', '改名备注')
    assert(a1.identity && b1.identity && a1.identity !== b1.identity)
    assert.equal(a1.identity, a2.identity)
    assert.equal(a1.public.name, '我的号')
    assert(a1.public.hasApiKey && a1.public.hasSignKey === false)
  })

  const oauthDone = await (async () => {
    let doneAccount = null
    await test('浏览器 OAuth 全流程：start → poll(WAITING) → poll(SUCCESS) 持久化 sid/deviceId', () => {
      const start = rpc('login.start', { flow: 'login_flow_abc', payload: { methodIndex: 0 } })
      assert(start.result, JSON.stringify(start.error || start))
      const sid = uuidFromOAuthUrl(start.result.url)
      assert.equal(start.result.flow, 'login_flow_abc')

      host.pushHttp({ body: { code: 200, msg: 'success', data: { status: 'WAITING' } } })
      const p1 = rpc('login.poll', { flow: 'login_flow_abc' })
      assert.equal(p1.result?.state, 'pending', JSON.stringify(p1))

      host.pushHttp({
        body: {
          code: 200, msg: 'success',
          data: {
            // 故意不回传 sid，验证用发起登录时的 sid 兜底
            status: 'SUCCESS',
            apiKey: 'oauth-api-key-123456789',
            username: 'oauth_user',
            nickname: 'OAuth 用户',
            codingPlan: {
              goodsName: 'InsCode Free', planTier: 'free', periodEnd: '2026-12-31 23:59:59',
              supportModels: ['deepseek-v4-flash', 'deepseek-flash', 'qwen3-vl-8b-instruct'],
              buckets: [{ quotaCode: '5_hour', usagePercent: 10, endTime: '2026-10-29 03:30:05' }],
            },
            signKey: { keyId: 'kid-oauth-1', signKey: 'AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=', expireAt: '2026-12-30 00:11:56' },
          },
        },
      })
      const p2 = rpc('login.poll', { flow: 'login_flow_abc' })
      assert.equal(p2.result?.state, 'done', JSON.stringify(p2))
      const acc = p2.result.account
      assert.equal(acc.secret.sid, sid)
      assert(acc.secret.deviceId, 'secret.deviceId 必须持久化')
      assert.equal(acc.secret.apiKey, 'oauth-api-key-123456789')
      assert(acc.secret.models.length === 3)
      assert(acc.identity && acc.identity.length <= 512)
      // 核对 /complete 请求是 POST、空 body、带 ?deviceId= 与 x-tt-device-id。
      const opens = host.httpLog.filter(l => l.params.url.includes('/complete'))
      assert(opens.length === 2)
      const last = opens.at(-1).params
      assert.equal(last.method, 'POST')
      assert(last.body == null, `session-complete 不应携带 body，实际：${JSON.stringify(last.body)}`)
      assert(last.headers['x-tt-device-id'] === acc.secret.deviceId)
      assert(new URL(last.url).searchParams.get('deviceId') === acc.secret.deviceId)
      doneAccount = acc
      host.accounts.set('acc-oauth', {
        id: 'acc-oauth', secret: structuredClone(acc.secret), public: structuredClone(acc.public), updated_at: 1,
      })
      host.catalogs.set('acc-oauth', null)
    })
    return doneAccount
  })()

  await test('models.refresh：优先 supportModels、不伪装 remote、写入后可被 models.list 读到', () => {
    assert(oauthDone, '前序 OAuth 测试失败')
    const beforeOpens = host.httpLog.length
    const refreshed = rpc('models.refresh', { account: 'acc-oauth', force: true }).result
    assert(refreshed, 'models.refresh 返回 result')
    assert.equal(refreshed.refreshed, true)
    assert.equal(refreshed.count, 3)
    assert.equal(refreshed.models.length, 3)
    assert.equal(refreshed.meta.remote, true)
    assert(refreshed.meta.refreshed_at >= 0)
    assert(refreshed.models.some(m => m.id === 'qwen3-vl-8b-instruct'))
    assert(refreshed.models.every(m => !('maxInputTokens' in m)), 'supportModels 快照未给窗口时不应硬写 maxInputTokens')
    // supportModels 优先时不应额外打 /api/v1/models
    assert.equal(host.httpLog.length, beforeOpens, 'supportModels 非空时无需请求 /models')
    // 模拟宿主 rpc.rs 的 catalog::save 落库
    host.catalogs.set('acc-oauth', structuredClone(refreshed))
    const listed = rpc('models.list', { account: 'acc-oauth' }).result
    assert.equal(listed.models.length, 3)
  })

  await test('usage.query 实时 SUCCESS：只读显示 5h 实时额度且不写 account.update', () => {
    const updatesBefore = host.accountUpdateCalls.length
    host.sessions.clear()
    host.pushHttp({
      body: {
        code: 200, msg: 'success',
        data: {
          status: 'SUCCESS', apiKey: 'oauth-api-key-123456789',
          codingPlan: {
            goodsName: 'InsCode Free',
            buckets: [{ quotaCode: '5_hour', usagePercent: 25, endTime: '2026-10-29 03:30:05' }],
          },
        },
      },
    })
    const reply = rpc('usage.query', { account: 'acc-oauth' })
    assert(reply.result, JSON.stringify(reply.error || reply))
    assert(Math.abs(reply.result.available - 75) < 1e-9)
    assert(Math.abs(reply.result.wallets[0].balance - 75) < 1e-9)
    assert.equal(reply.result.wallets[0].total, 100)
    assert.equal(reply.result.subscription.status, 'active')
    assert.equal(reply.result.windows[0].window, '5h')
    assert.equal(reply.result.quotaSources[0].remainingPercent, 75)
    assert.equal(host.accountUpdateCalls.length, updatesBefore, 'usage.query 不应写 account.update')
  })

  await test('usage.query 会话回 WAITING：有快照回退显示快照，无快照/已标重登用 usage_unavailable', () => {
    const rec = host.accounts.get('acc-oauth')
    const savedBuckets = structuredClone(rec.secret.buckets)
    const snapshot5h = [{ quotaCode: '5_hour', usagePercent: 10, endTime: '2026-10-29 03:30:05' }]
    const updatesBefore = host.accountUpdateCalls.length

    // 场景 1（用户真实报错场景）：登录后快照有 5h 桶，回读返回 WAITING → 返回 Ok 快照 + 非实时提示，不报红错。
    rec.secret.buckets = structuredClone(snapshot5h)
    host.sessions.clear()
    host.pushHttp({ body: { code: 200, msg: 'success', data: { status: 'WAITING' } } })
    const fallback = rpc('usage.query', { account: 'acc-oauth' })
    assert(fallback.result, `WAITING 不应报余额失败：${JSON.stringify(fallback.error || fallback)}`)
    assert.equal(fallback.result.subscription.status, 'unknown')
    assert(Math.abs(fallback.result.available - 90) < 1e-9, JSON.stringify(fallback.result))
    assert(Array.isArray(fallback.result.warnings) && fallback.result.warnings[0].includes('WAITING'))
    assert(fallback.result.subscription.note.includes('快照'))

    // 场景 2：无 5h 快照 + WAITING → usage_unavailable（宿主内置 NoUsageRetry + usage notice），status 503。
    rec.secret.buckets = [{ quotaCode: '1_week', usagePercent: 20 }]
    host.sessions.clear()
    host.pushHttp({ body: { code: 200, msg: 'success', data: { status: 'WAITING' } } })
    const noSnap = rpc('usage.query', { account: 'acc-oauth' })
    assert(noSnap.error, '无快照时应返回 usage_unavailable 提示错误对象')
    assert.equal(noSnap.error.code, 'usage_unavailable')
    assert.equal(noSnap.error.status, 503)

    // 场景 3：账号已标 needsRelogin 时即使快照存在，也不能返回 Ok 让宿主清除标记。
    rec.secret.buckets = structuredClone(snapshot5h)
    rec.needsRelogin = true
    host.sessions.clear()
    host.pushHttp({ body: { code: 200, msg: 'success', data: { status: 'WAITING' } } })
    const flagged = rpc('usage.query', { account: 'acc-oauth' })
    assert(flagged.error, 'marked needsRelogin 时回读非 SUCCESS 不能返回 Ok 清标记')
    assert.equal(flagged.error.code, 'usage_unavailable')
    assert.equal(flagged.error.status, 503, '非 403 才不会被 error_proves_auth_alive 清除重登')
    assert.equal(rec.needsRelogin, true)
    assert.equal(host.accountUpdateCalls.length, updatesBefore, 'usage.query 任何分支都不应写 account.update')

    // 场景 4：手动无 sid 账号查询额度 → 不打上游，直接给 usage_unavailable 提示，不误报 failed 重试。
    const manual = rpc('account.normalize', {
      source: { kind: 'manual', payload: { apiKey: 'manual-usage-key-123' } },
    }).result
    host.accounts.set('acc-manual-u', { id: 'acc-manual-u', secret: manual.secret, public: manual.public })
    const httpCountBefore = host.httpLog.length
    const manualUsage = rpc('usage.query', { account: 'acc-manual-u' })
    assert(manualUsage.error)
    assert.equal(manualUsage.error.code, 'usage_unavailable')
    assert.equal(manualUsage.error.status, 503)
    assert.equal(host.httpLog.length, httpCountBefore, '无 sid 不应请求上游')

    // 恢复现场，避免影响后续用例。
    delete rec.needsRelogin
    rec.secret.buckets = savedBuckets
    host.sessions.clear()
  })

  await test('token.refresh：SUCCESS 写回新 signKey；EXPIRED/无 sid 报错且不误标 Ok', () => {
    const newSign = Buffer.from('rotated-sign-key-32-bytes-value!').toString('base64')
    const beforeUpdates = host.accountUpdateCalls.length
    host.pushHttp({
      body: {
        code: 200, msg: 'success',
        data: {
          status: 'SUCCESS', apiKey: 'oauth-api-key-123456789',
          signKey: { keyId: 'kid-oauth-2', signKey: newSign, expireAt: '2026-12-31 00:00:00' },
        },
      },
    })
    const ok = rpc('token.refresh', { account: 'acc-oauth' })
    assert.equal(ok.result, 'oauth-api-key-123456789', JSON.stringify(ok))
    assert.equal(host.accountUpdateCalls.length, beforeUpdates + 1)
    assert.equal(host.accounts.get('acc-oauth').secret.signKey, newSign)
    assert.equal(host.accounts.get('acc-oauth').secret.keyId, 'kid-oauth-2')
    assert(host.accounts.get('acc-oauth').secret.deviceId, '刷新后 deviceId 不得丢失')

    for (const st of ['EXPIRED', 'WAITING']) {
      host.pushHttp({ body: { code: 200, msg: 'success', data: { status: st } } })
      const miss = rpc('token.refresh', { account: 'acc-oauth' })
      assert(miss.error, `会话 ${st} 时 token.refresh 不能返回 Ok`)
      assert.equal(miss.error.code, 'inscode_session_not_ready')
      assert.equal(miss.error.status, 503, '会话状态非 SUCCESS 不应以 401/relogin_required 判死 API Key')
    }

    host.pushHttp({ status: 503, body: { message: 'service unavailable' } })
    const transient = rpc('token.refresh', { account: 'acc-oauth' })
    assert(transient.error, '上游 503 时 token.refresh 必须返回 Err')
    assert.notEqual(transient.error.code, 'inscode_session_not_ready', '临时网络错误保留原始上游错误分类')

    // 手动无 sid 账号刷新失败返回 Err，不返回旧 apiKey 冒充成功
    const manual = rpc('account.normalize', {
      source: { kind: 'manual', payload: { apiKey: 'manual-no-sid-key', keyId: 'k', signKey: 'AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=' } },
    }).result
    host.accounts.set('acc-manual', { id: 'acc-manual', secret: manual.secret, public: manual.public })
    const manualRefresh = rpc('token.refresh', { account: 'acc-manual' })
    assert(manualRefresh.error)
    assert.equal(manualRefresh.error.code, 'inscode_session_not_ready')
    assert.equal(manualRefresh.error.status, 503)
    assert.equal(rpc('token.expiring', { account: 'acc-oauth' }).result, false)
  })

  await test('对话 SSE 正常链路：6 个签名头 + 真实 HMAC 复算一致、Accept SSE、不注入 stream_options', () => {
    const secret = host.accounts.get('acc-oauth').secret
    const keyBytes = Buffer.from(secret.signKey, 'base64')
    const sse = [
      'data: {"id":"c1","object":"chat.completion.chunk","model":"deepseek-v4-flash","choices":[{"index":0,"delta":{"role":"assistant","content":""}}]}\n\n',
      'data: {"id":"c1","object":"chat.completion.chunk","model":"deepseek-v4-flash","choices":[{"index":0,"delta":{"content":"你好"}}]}\n\n',
      'data: {"id":"c1","object":"chat.completion.chunk","model":"deepseek-v4-flash","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}\n\n',
      'data: [DONE]\n\n',
    ]
    host.httpLog = []
    host.pushHttp({
      status: 200, headers: { 'content-type': 'text/event-stream' },
      chunks: sse.map(s => Buffer.from(s)),
    })
    host.resetStream()
    const reply = rpc('conversation', { account: 'acc-oauth', body: { model: 'deepseek-v4-flash', messages: [{ role: 'user', content: 'hi' }] }, stream: true }, { streaming: true })
    assert(!reply.error, JSON.stringify(reply.error))
    assert.equal(host.headCalls.length, 1)
    const out = Buffer.concat(host.chunkCalls).toString('utf8')
    assert(out.includes('"你好"') && out.endsWith('data: [DONE]\n\n'), out)

    const sent = host.httpLog.at(-1).params
    assert.equal(sent.method, 'POST')
    assert.equal(sent.url, 'https://taotoken.net/api/v1/chat/completions')
    assert.equal(sent.headers.accept, 'text/event-stream')
    assert.equal(sent.headers.authorization, `Bearer ${secret.apiKey}`)
    assert.equal(sent.headers['x-tt-keyid'], secret.keyId)
    assert.equal(sent.headers['x-tt-sign-version'], 'v1')
    assert.equal(sent.headers['x-tt-device-id'], secret.deviceId, '签名请求必须带 x-tt-device-id')
    const rawBody = Buffer.from(sent.body, 'base64')
    const bodyJson = JSON.parse(rawBody.toString('utf8'))
    assert.equal(bodyJson.stream, true)
    assert(!('stream_options' in bodyJson), '不应默认注入未验证的 stream_options')

    const canonical = [
      'POST', '/api/v1/chat/completions', sent.headers['x-tt-ts'],
      sent.headers['x-tt-nonce'], secret.keyId,
      createHash('sha256').update(rawBody).digest('hex'),
    ].join('\n')
    const expected = createHmac('sha256', keyBytes).update(canonical, 'utf8').digest('hex')
    assert.equal(sent.headers['x-tt-sign'], expected, '线路上实际发送字节的签名不匹配')
  })

  await test('SSE 首帧 role 后立即业务错误：未发 stream.head，返回合法 429 错误供宿主换号', () => {
    host.pushHttp({
      status: 200, headers: { 'content-type': 'text/event-stream' },
      chunks: [
        Buffer.from('data: {"id":"c2","choices":[{"index":0,"delta":{"role":"assistant","content":""}}]}\n\n'),
        Buffer.from('data: {"error":{"code":429,"message":"5-hour limit reached"}}\n\n'),
      ],
    })
    host.resetStream()
    const reply = rpc('conversation', { account: 'acc-oauth', body: { model: 'deepseek-v4-flash', messages: [] } }, { streaming: true })
    assert(reply.error, '首段业务错误必须返回 Err')
    assert.equal(reply.error.status, 429)
    assert.equal(reply.error.code, 'inscode_quota_limited')
    assert.equal(host.headCalls.length, 0, 'role 空帧后出错时绝不能已发 stream.head')
    assert.equal(host.chunkCalls.length, 0, '缓冲未提交前不能输出下游 chunk')
  })

  await test('非 JSON 纯文本 401 与 content_filter 分类正确且不破坏宿主错误契约', () => {
    host.pushHttp({
      status: 401, headers: { 'content-type': 'text/plain' },
      body: 'invalid_client_signature: bad sign',
    })
    host.resetStream()
    const e1 = rpc('conversation', { account: 'acc-oauth', body: { model: 'deepseek-v4-flash' } }, { streaming: true })
    assert(e1.error)
    assert.equal(e1.error.status, 401)
    assert.equal(e1.error.code, 'inscode_sign_rejected')
    assert.equal(e1.error.credential_scope, undefined)

    host.pushHttp({
      status: 200, headers: { 'content-type': 'text/event-stream' },
      chunks: [
        Buffer.from('data: {"id":"c3","choices":[{"index":0,"delta":{"role":"assistant"}}]}\n\n'),
        Buffer.from('data: {"id":"c3","choices":[{"index":0,"delta":{},"finish_reason":"content_filter"}]}\n\n'),
      ],
    })
    host.resetStream()
    const e2 = rpc('conversation', { account: 'acc-oauth', body: { model: 'deepseek-v4-flash' } }, { streaming: true })
    assert(e2.error)
    assert.equal(e2.error.status, 403)
    assert.equal(e2.error.code, 'content_filter')
    assert.equal(host.headCalls.length, 0)

    // classify 直接 RPC 返回 proto::ErrorClass 兼容结构
    const c = rpc('classify', { status: 403, body: { code: 'content_filter' } }).result
    assert.equal(c.kind, 'content_blocked')
  })

  await test('含 / 的上游模型 id 经 /models 刷新与对话后保持完整不被截断', () => {
    // 清空 supportModels，使目录回退走 /models 接口
    const rec = host.accounts.get('acc-oauth')
    rec.secret.models = []
    host.pushHttp({
      status: 200, headers: { 'content-type': 'application/json' },
      body: { data: [{ id: 'vendor/model-x', context_window: '64000' }, { id: 'no-window-model' }] },
    })
    const ref = rpc('models.refresh', { account: 'acc-oauth', force: true }).result
    assert.equal(ref.refreshed, true)
    assert.equal(ref.models.length, 2)
    const mx = ref.models.find(m => m.id === 'vendor/model-x')
    const nw = ref.models.find(m => m.id === 'no-window-model')
    assert(mx && nw, JSON.stringify(ref.models))
    assert.equal(mx.maxInputTokens, 64000)
    assert(!('maxInputTokens' in nw), '/models 未给 context_window 的行必须省略 maxInputTokens')
    host.catalogs.set('acc-oauth', structuredClone(ref))

    host.pushHttp({
      status: 200, headers: { 'content-type': 'text/event-stream' },
      chunks: [Buffer.from('data: {"id":"c4","choices":[{"index":0,"delta":{"content":"ok"},"finish_reason":"stop"}]}\n\ndata: [DONE]\n\n')],
    })
    host.resetStream()
    const conv = rpc('conversation', { account: 'acc-oauth', body: { model: 'vendor/model-x', messages: [] } }, { streaming: true })
    assert(!conv.error, JSON.stringify(conv.error))
    const sentBody = JSON.parse(Buffer.from(host.httpLog.at(-1).params.body, 'base64').toString('utf8'))
    assert.equal(sentBody.model, 'vendor/model-x', '模型 id 的 / 不能被截断')
  })

  console.log(`\n结果：${passed} 通过，${failures} 失败。`)
  if (failures > 0) process.exit(1)
}

main().catch(err => {
  console.error(err)
  process.exit(1)
})
