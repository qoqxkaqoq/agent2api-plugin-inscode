#!/usr/bin/env node
/**
 * 独立第三方仓库安装包构建脚本（零 npm 依赖，Node.js 20+）。
 *
 * 用法：
 *   node scripts/pack.mjs                 # cargo test + release wasm + WASM 沙箱冒烟测试 + 打安装包
 *   node scripts/pack.mjs --skip-tests    # 跳过宿主单元测试
 *   node scripts/pack.mjs --skip-smoke    # 跳过 .wasm 沙箱集成冒烟测试
 *
 * 输出：
 *   dist/<pack.id>-<pack.version>-wasm32-unknown-unknown.zip
 *   dist/<pack.id>-<pack.version>-wasm32-unknown-unknown.zip.sha256
 *
 * 注意：此产物才是「插件 → 更多操作 → 从文件安装」和 GitHub Release 应上传的 zip；
 *       源码压缩包（含 Cargo.toml、src/、套了一层目录）不能用于安装。
 */
import { spawnSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import { deflateRawSync } from 'node:zlib'
import {
  existsSync, lstatSync, mkdirSync, readFileSync, readdirSync, realpathSync, writeFileSync,
} from 'node:fs'
import { dirname, extname, isAbsolute, join, relative, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

const TARGET = 'wasm32-unknown-unknown'
const MAX_PACK_BYTES = 24 * 1024 * 1024
const MAX_WASM_BYTES = 16 * 1024 * 1024
const MAX_TOTAL_BYTES = 128 * 1024 * 1024
const MAX_FILES = 4096
const MAX_JSON_DEPTH = 32
const IMAGE_EXTS = new Set(['.png', '.webp', '.jpg', '.jpeg', '.svg'])
const LICENSE_EXTS = new Set(['.txt', '.md', '.json'])

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..')
const skipTests = process.argv.includes('--skip-tests')
const skipSmoke = process.argv.includes('--skip-smoke')

function fail(message) {
  throw new Error(message)
}

function sha256(bytes) {
  return createHash('sha256').update(bytes).digest('hex')
}

function assertAsciiPath(path) {
  if (!/^[\x21-\x7e]+$/.test(path) || path.includes('~')) fail(`ZIP 路径必须为非控制 ASCII 且不含 ~：${path}`)
  if (path.length > 512) fail(`ZIP 路径超过 512 字符：${path}`)
  if (/[\\:*?"<>|]/.test(path)) fail(`ZIP 路径包含非法字符：${path}`)
  const parts = path.split('/')
  if (parts.length > 32) fail(`ZIP 路径层级超过 32：${path}`)
  for (const part of parts) {
    if (!part || part === '.' || part === '..' || part.length > 240 || /[. ]$/.test(part)) {
      fail(`ZIP 路径分段非法：${path}`)
    }
    const stem = part.split('.')[0].trimEnd().toUpperCase()
    if (['CON', 'PRN', 'AUX', 'NUL', 'CONIN$', 'CONOUT$'].includes(stem)
      || (/^(COM|LPT)[1-9]$/.test(stem))) {
      fail(`ZIP 路径包含 Windows 保留设备名：${path}`)
    }
  }
  const first = parts[0]
  for (const fixed of ['pack.json', 'wasm.json', 'host.json', 'ui']) {
    if (first.toLowerCase() === fixed.toLowerCase() && first !== fixed) {
      fail(`顶层固定路径大小写非法：${path}`)
    }
  }
}

/** 严格 JSON 解析：UTF-8 无 BOM、拒绝重复键、限制容器嵌套深度。 */
function parseStrictJson(bytes, maxBytes, label) {
  if (!Buffer.isBuffer(bytes) || bytes.length === 0 || bytes.length > maxBytes) {
    fail(`${label} 为空或超过 ${maxBytes} 字节`)
  }
  const text = new TextDecoder('utf-8', { fatal: true }).decode(bytes)
  if (text.charCodeAt(0) === 0xfeff) fail(`${label} 不允许 UTF-8 BOM`)
  let i = 0
  const ws = () => { while (i < text.length && /[\x20\t\n\r]/.test(text[i])) i++ }
  const parseString = () => {
    if (text[i] !== '"') fail(`${label} JSON 字符串语法错误（偏移 ${i}）`)
    i++
    let out = ''
    while (i < text.length) {
      const ch = text[i++]
      if (ch === '"') return out
      if (ch === '\\') {
        const esc = text[i++]
        if (esc === '"' || esc === '\\' || esc === '/') out += esc
        else if (esc === 'b') out += '\b'
        else if (esc === 'f') out += '\f'
        else if (esc === 'n') out += '\n'
        else if (esc === 'r') out += '\r'
        else if (esc === 't') out += '\t'
        else if (esc === 'u') {
          const hex = text.slice(i, i + 4)
          if (!/^[0-9a-fA-F]{4}$/.test(hex)) fail(`${label} unicode 转义非法`)
          out += String.fromCharCode(parseInt(hex, 16))
          i += 4
        } else fail(`${label} 非法转义 \\${esc}`)
      } else {
        if (ch.charCodeAt(0) < 0x20) fail(`${label} 字符串含未转义控制字符`)
        out += ch
      }
    }
    fail(`${label} JSON 字符串未闭合`)
  }
  const value = (depth) => {
    ws()
    const ch = text[i]
    if (ch === '{') {
      if (depth >= MAX_JSON_DEPTH) fail(`${label} JSON 容器深度超过 ${MAX_JSON_DEPTH}`)
      i++
      const obj = {}
      const keys = new Set()
      ws()
      if (text[i] === '}') { i++; return obj }
      while (true) {
        ws()
        const key = parseString()
        if (keys.has(key)) fail(`${label} JSON 存在重复字段：${key}`)
        keys.add(key)
        ws()
        if (text[i++] !== ':') fail(`${label} JSON 缺少冒号`)
        obj[key] = value(depth + 1)
        ws()
        if (text[i] === '}') { i++; return obj }
        if (text[i++] !== ',') fail(`${label} JSON 缺少逗号`)
      }
    }
    if (ch === '[') {
      if (depth >= MAX_JSON_DEPTH) fail(`${label} JSON 容器深度超过 ${MAX_JSON_DEPTH}`)
      i++
      const arr = []
      ws()
      if (text[i] === ']') { i++; return arr }
      while (true) {
        arr.push(value(depth + 1))
        ws()
        if (text[i] === ']') { i++; return arr }
        if (text[i++] !== ',') fail(`${label} JSON 缺少逗号`)
      }
    }
    if (ch === '"') return parseString()
    const rest = text.slice(i)
    const lit = /^(true|false|null)/.exec(rest)
    if (lit) { i += lit[0].length; return lit[0] === 'null' ? null : lit[0] === 'true' }
    const num = /^-?(?:0|[1-9]\d*)(?:\.\d+)?(?:[eE][+-]?\d+)?/.exec(rest)
    if (num) { i += num[0].length; return Number(num[0]) }
    fail(`${label} JSON 语法错误（偏移 ${i}）`)
  }
  const result = value(0)
  ws()
  if (i !== text.length) fail(`${label} JSON 末尾存在多余内容`)
  if (!result || typeof result !== 'object' || Array.isArray(result)) fail(`${label} 顶层必须是对象`)
  return result
}

function runCargo(args) {
  const proc = spawnSync('cargo', args, {
    cwd: root,
    encoding: 'utf8',
    stdio: args.includes('--message-format=json') ? ['inherit', 'pipe', 'inherit'] : 'inherit',
    maxBuffer: 64 * 1024 * 1024,
  })
  if (proc.error) fail(`无法运行 cargo：${proc.error.message}（请确认已安装 Rust 1.88+）`)
  if (proc.status !== 0) fail(`cargo ${args[0]} 失败（退出码 ${proc.status}）`)
  return proc.stdout || ''
}

function compileWasm() {
  // 使用独立显式 target-dir，避免父目录恰好是另一个 Cargo workspace 时串用其 target。
  const targetDir = join(root, 'target', 'agent2api-pack')
  const manifestPath = join(root, 'Cargo.toml')
  const stdout = runCargo([
    'build', '--release', '--target', TARGET, '--locked',
    '--target-dir', targetDir, '--manifest-path', manifestPath,
    '--message-format=json',
  ])
  const wasmCandidates = []
  for (const line of stdout.split(/\r?\n/)) {
    if (!line.startsWith('{')) continue
    let msg
    try { msg = JSON.parse(line) } catch { continue }
    if (msg.reason !== 'compiler-artifact' || !(msg.target?.crate_types || []).includes('cdylib')) continue
    for (const file of msg.filenames || []) {
      if (file.endsWith('.wasm') && existsSync(file)) wasmCandidates.push(file)
    }
  }
  if (wasmCandidates.length !== 1) {
    fail(`Cargo JSON 输出中未能唯一定位 cdylib .wasm（找到 ${wasmCandidates.length} 个）：${wasmCandidates.join(', ')}`)
  }
  return wasmCandidates[0]
}

function inspectWasm(bytes) {
  const magic = Buffer.from([0, 0x61, 0x73, 0x6d, 1, 0, 0, 0])
  if (!bytes.subarray(0, 8).equals(magic)) fail('入口文件不是 WebAssembly v1 模块')
  if (bytes.length === 0 || bytes.length > MAX_WASM_BYTES) fail('WASM 入口为空或超过 16 MiB')
  let pos = 8
  const u8 = () => {
    if (pos >= bytes.length) fail('WASM 段意外结束')
    return bytes[pos++]
  }
  const uleb = () => {
    let value = 0n
    let shift = 0n
    while (true) {
      const b = u8()
      value |= BigInt(b & 0x7f) << shift
      if (!(b & 0x80)) {
        if (value > BigInt(Number.MAX_SAFE_INTEGER)) fail('WASM LEB128 过大')
        return Number(value)
      }
      shift += 7n
      if (shift > 63n) fail('WASM LEB128 超长')
    }
  }
  const skipLimits = () => {
    const flags = uleb()
    uleb()
    if (flags & 1) uleb()
  }
  const imports = []
  const exports = new Map()
  while (pos < bytes.length) {
    const id = u8()
    const size = uleb()
    const end = pos + size
    if (end > bytes.length) fail('WASM section 长度越界')
    if (id === 2) {
      const count = uleb()
      for (let k = 0; k < count; k++) {
        const mlen = uleb(); const mod = bytes.subarray(pos, pos + mlen).toString('utf8'); pos += mlen
        const nlen = uleb(); const name = bytes.subarray(pos, pos + nlen).toString('utf8'); pos += nlen
        const kind = u8()
        if (kind === 0) uleb()
        else if (kind === 1) { u8(); skipLimits() }
        else if (kind === 2) skipLimits()
        else if (kind === 3) { u8(); u8() }
        else fail(`WASM 未知 import kind ${kind}`)
        imports.push([mod, name, kind])
      }
    } else if (id === 7) {
      const count = uleb()
      for (let k = 0; k < count; k++) {
        const nlen = uleb(); const name = bytes.subarray(pos, pos + nlen).toString('utf8'); pos += nlen
        const kind = u8(); const idx = uleb()
        exports.set(name, [kind, idx])
      }
    }
    pos = end
  }
  for (const req of ['memory', 'a2a_abi_version', 'a2a_alloc', 'a2a_call']) {
    if (!exports.has(req)) fail(`WASM 缺少必需导出：${req}`)
  }
  if (exports.get('memory')[0] !== 2) fail('WASM memory 导出类型错误')
  for (const req of ['a2a_abi_version', 'a2a_alloc', 'a2a_call']) {
    if (exports.get(req)[0] !== 0) fail(`${req} 不是函数导出`)
  }
  for (const [mod, name, kind] of imports) {
    if (mod !== 'agent2api' || kind !== 0) fail(`WASM 存在非预期导入（含 WASI/其他模块）：${mod}.${name} kind=${kind}`)
  }
  return { imports: imports.length, hasMessageLimit: exports.has('a2a_message_limit') }
}

function collectIcons(manifest) {
  const dir = manifest.icons
  if (dir == null) return []
  if (typeof dir !== 'string' || !dir || isAbsolute(dir) || /[\\:\0]/.test(dir)
    || dir.split('/').some(part => !part || part === '.' || part === '..')) {
    fail('pack.json 的 icons 必须是包内相对目录')
  }
  const rootReal = realpathSync(root)
  const folder = join(root, dir)
  if (!existsSync(folder) || !lstatSync(folder).isDirectory()) fail(`图标目录不存在：${dir}`)
  const relRoot = relative(rootReal, realpathSync(folder))
  if (isAbsolute(relRoot) || relRoot.split(/[\\/]/).includes('..')) fail('icons 目录不能越界')
  const files = []
  let hasCover = false
  const walk = (current) => {
    for (const item of readdirSync(current, { withFileTypes: true })) {
      const path = join(current, item.name)
      if (item.isSymbolicLink() || /[\\:\0]/.test(item.name)) fail(`图标目录不能含链接或非法文件名：${item.name}`)
      if (item.isDirectory()) walk(path)
      else if (item.isFile() && IMAGE_EXTS.has(extname(item.name).toLowerCase())) {
        const size = lstatSync(path).size
        if (size === 0 || size > 2 * 1024 * 1024) fail(`图标为空或超过 2 MiB：${item.name}`)
        const rel = relative(rootReal, path).split('\\').join('/')
        assertAsciiPath(rel)
        files.push([rel, readFileSync(path)])
        if (current === folder) hasCover = true
      }
    }
  }
  walk(folder)
  if (!hasCover) fail(`图标目录 ${dir} 根层缺少可显示图片`)
  return files.sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0))
}

function collectLicenses() {
  const folder = join(root, 'licenses')
  if (!existsSync(folder)) return []
  const info = lstatSync(folder)
  if (!info.isDirectory() || info.isSymbolicLink()) fail('licenses 必须是普通目录')
  const files = []
  let total = 0
  for (const item of readdirSync(folder, { withFileTypes: true }).sort((a, b) => (a.name < b.name ? -1 : 1))) {
    if (item.isSymbolicLink() || !item.isFile() || !LICENSE_EXTS.has(extname(item.name).toLowerCase())) {
      fail(`licenses 只能包含普通 .txt/.md/.json 文件：${item.name}`)
    }
    const path = join(folder, item.name)
    const size = lstatSync(path).size
    total += size
    if (size === 0 || size > 256 * 1024 || total > 2 * 1024 * 1024 || files.length >= 64) {
      fail('licenses 文件体积或数量超限')
    }
    const rel = `licenses/${item.name}`
    assertAsciiPath(rel)
    files.push([rel, readFileSync(path)])
  }
  return files
}

function buildZip(entries) {
  const locals = []
  const centrals = []
  let offset = 0
  const dosTime = 0
  const dosDate = ((2026 - 1980) << 9) | (1 << 5) | 1
  for (const [path, data] of entries) {
    assertAsciiPath(path)
    const name = Buffer.from(path, 'ascii')
    const packed = deflateRawSync(data, { level: 9 })
    const crc = crc32(data)
    const local = Buffer.alloc(30)
    local.writeUInt32LE(0x04034b50, 0)
    local.writeUInt16LE(20, 4)
    local.writeUInt16LE(0x800, 6)
    local.writeUInt16LE(8, 8)
    local.writeUInt16LE(dosTime, 10)
    local.writeUInt16LE(dosDate, 12)
    local.writeUInt32LE(crc, 14)
    local.writeUInt32LE(packed.length, 18)
    local.writeUInt32LE(data.length, 22)
    local.writeUInt16LE(name.length, 26)
    local.writeUInt16LE(0, 28)

    const central = Buffer.alloc(46)
    central.writeUInt32LE(0x02014b50, 0)
    central.writeUInt16LE(0x314, 4)
    central.writeUInt16LE(20, 6)
    central.writeUInt16LE(0x800, 8)
    central.writeUInt16LE(8, 10)
    central.writeUInt16LE(dosTime, 12)
    central.writeUInt16LE(dosDate, 14)
    central.writeUInt32LE(crc, 16)
    central.writeUInt32LE(packed.length, 20)
    central.writeUInt32LE(data.length, 24)
    central.writeUInt16LE(name.length, 28)
    central.writeUInt32LE((0o100644 << 16) >>> 0, 38)
    central.writeUInt32LE(offset, 42)
    locals.push(local, name, packed)
    centrals.push(central, name)
    offset += 30 + name.length + packed.length
  }
  const centralBuf = Buffer.concat(centrals)
  const end = Buffer.alloc(22)
  end.writeUInt32LE(0x06054b50, 0)
  end.writeUInt16LE(entries.length, 8)
  end.writeUInt16LE(entries.length, 10)
  end.writeUInt32LE(centralBuf.length, 12)
  end.writeUInt32LE(offset, 16)
  return Buffer.concat([...locals, centralBuf, end])
}

function crc32(bytes) {
  let crc = 0xffffffff
  for (const byte of bytes) {
    crc ^= byte
    for (let bit = 0; bit < 8; bit++) crc = (crc >>> 1) ^ ((crc & 1) ? 0xedb88320 : 0)
  }
  return (crc ^ 0xffffffff) >>> 0
}

/** 自校验：复刻主程序 zip_layout.rs 的非 ZIP64 见证路径与 archive.rs 核心约束。 */
function selfVerifyZip(zipBytes, manifest, entryRel) {
  if (zipBytes.length === 0 || zipBytes.length > MAX_PACK_BYTES) fail('ZIP 包体为空或超过 24 MiB')
  let eocdCount = 0
  let eocd = -1
  for (let at = Math.max(0, zipBytes.length - 65557); at <= zipBytes.length - 22; at++) {
    if (zipBytes.readUInt32LE(at) === 0x06054b50 && at + 22 + zipBytes.readUInt16LE(at + 20) === zipBytes.length) {
      eocdCount++
      eocd = at
    }
  }
  if (eocdCount !== 1) fail('EOCD 记录数量异常')
  const count = zipBytes.readUInt16LE(eocd + 10)
  const centralSize = zipBytes.readUInt32LE(eocd + 12)
  const start = zipBytes.readUInt32LE(eocd + 16)
  if (count === 0 || count > MAX_FILES || zipBytes.readUInt16LE(eocd + 4) !== 0 || zipBytes.readUInt16LE(eocd + 6) !== 0
    || zipBytes.readUInt16LE(eocd + 8) !== count || start + centralSize !== eocd) {
    fail('ZIP EOCD 字段不一致或条目数超限')
  }
  const nodes = new Map()
  const ranges = []
  const names = new Set()
  let at = start
  let total = 0
  for (let idx = 0; idx < count; idx++) {
    if (zipBytes.readUInt32LE(at) !== 0x02014b50) fail('中央目录签名错误')
    const verNeed = zipBytes.readUInt16LE(at + 6)
    const flags = zipBytes.readUInt16LE(at + 8)
    const method = zipBytes.readUInt16LE(at + 10)
    const crc = zipBytes.readUInt32LE(at + 16)
    const comp = zipBytes.readUInt32LE(at + 20)
    const size = zipBytes.readUInt32LE(at + 24)
    const nameLen = zipBytes.readUInt16LE(at + 28)
    const extraLen = zipBytes.readUInt16LE(at + 30)
    const commentLen = zipBytes.readUInt16LE(at + 32)
    const local = zipBytes.readUInt32LE(at + 42)
    const next = at + 46 + nameLen + extraLen + commentLen
    if (next > eocd || (flags & ~(0x0800 | 0x0008 | 0x0006)) !== 0 || ![0, 8].includes(method)
      || zipBytes.readUInt16LE(at + 34) !== 0 || verNeed > 45 || extraLen !== 0 || local >= start) {
      fail('中央目录条目字段不兼容严格见证模式')
    }
    const rawName = zipBytes.subarray(at + 46, at + 46 + nameLen)
    const name = rawName.toString('utf8')
    assertAsciiPath(name)
    const isDir = name.endsWith('/')
    if (isDir) fail('安装包不应包含显式目录条目（与官方 zip.mjs 保持一致）')
    // insert_path 规则：大小写唯一、无文件/目录冲突
    const parts = name.split('/')
    let prefix = ''
    for (let p = 0; p < parts.length; p++) {
      prefix = prefix ? `${prefix}/${parts[p]}` : parts[p]
      const last = p === parts.length - 1
      const key = prefix.toLowerCase()
      const prev = nodes.get(key)
      if (prev) {
        if (prev.name !== prefix || !prev.isDir || !(!last) || (last && prev.explicit)) {
          fail(`ZIP 路径重复/大小写别名/文件目录冲突：${name}`)
        }
        if (last) prev.explicit = true
      } else {
        nodes.set(key, { name: prefix, isDir: !last, explicit: last })
      }
    }
    names.add(name)
    const kind = (zipBytes.readUInt32LE(at + 38) >>> 16) & 0o170000
    if (![0, 0o100000].includes(kind) || (kind === 0o100000 && isDir)) fail(`文件 unix mode 类型非法：${name}`)
    total += size
    if (size > MAX_TOTAL_BYTES || total > MAX_TOTAL_BYTES) fail('解压总字节超过 128 MiB')

    if (zipBytes.readUInt32LE(local) !== 0x04034b50) fail('本地头签名错误')
    const localNameLen = zipBytes.readUInt16LE(local + 26)
    const localExtraLen = zipBytes.readUInt16LE(local + 28)
    if (zipBytes.readUInt16LE(local + 4) !== verNeed || zipBytes.readUInt16LE(local + 6) !== flags
      || zipBytes.readUInt16LE(local + 8) !== method || localNameLen !== nameLen || localExtraLen !== 0
      || !zipBytes.subarray(local + 30, local + 30 + localNameLen).equals(rawName)
      || zipBytes.readUInt32LE(local + 14) !== crc || zipBytes.readUInt32LE(local + 18) !== comp
      || zipBytes.readUInt32LE(local + 22) !== size) {
      fail(`本地头与中央目录不一致：${name}`)
    }
    const rangeEnd = local + 30 + localNameLen + localExtraLen + comp
    if (rangeEnd > start) fail('本地数据越过中央目录起点')
    ranges.push([local, rangeEnd])
    at = next
  }
  if (at !== eocd) fail('中央目录长度与实际游标不符')
  ranges.sort((a, b) => a[0] - b[0])
  let cursor = 0
  for (const [begin, finish] of ranges) {
    if (begin !== cursor) fail('本地文件头之间存在间隙/重叠（witness 连续性失败）')
    cursor = finish
  }
  if (cursor !== start) fail('本地数据末尾未对齐中央目录起点')
  if (!names.has('pack.json')) fail('ZIP 根层级缺少 pack.json')
  if (!names.has('wasm.json')) fail('ZIP 根层级缺少 wasm.json')
  if (!names.has(entryRel)) fail(`ZIP 中缺少入口文件：${entryRel}`)
  for (const n of names) {
    if (n === 'ui' || n.startsWith('ui/')) fail('WASM 插件禁止包含 ui/ 目录')
    if (n.includes('/') && !n.startsWith(`${manifest.icons || 'assets'}/`) && !n.startsWith('licenses/') && n !== entryRel) {
      fail(`安装包含非白名单布局文件：${n}（若 entry 在子目录请调整此检查）`)
    }
  }
}

function main() {
  const packBytes = readFileSync(join(root, 'pack.json'))
  const wasmJsonBytes = readFileSync(join(root, 'wasm.json'))
  const manifest = parseStrictJson(packBytes, 64 * 1024, 'pack.json')
  const wasmManifest = parseStrictJson(wasmJsonBytes, 32 * 1024, 'wasm.json')

  if (manifest.protocol !== 1) fail('pack.json protocol 必须为 1')
  if (wasmManifest.abi !== 1) fail('wasm.json abi 必须为 1')
  if (manifest.ui !== undefined) fail('pack.json 不得包含 ui 字段')
  if (!Array.isArray(manifest.providers) || manifest.providers.length !== 1) fail('providers 必须恰好 1 项')
  const packId = manifest.id
  if (typeof packId !== 'string' || !/^[a-z0-9-]{1,64}$/.test(packId)) fail(`pack.json id 非法：${packId}`)

  const cargoToml = readFileSync(join(root, 'Cargo.toml'), 'utf8')
  const pkgSection = /\[package\]([\s\S]*?)(?=\n\[|$)/.exec(cargoToml)?.[1] || ''
  const cargoVersion = /\bversion\s*=\s*"([^"]+)"/.exec(pkgSection)?.[1]
  if (cargoVersion !== manifest.version) fail(`Cargo.toml version (${cargoVersion}) 与 pack.json version (${manifest.version}) 不一致`)

  const entryMap = manifest.entry || {}
  const entryKeys = Object.keys(entryMap)
  if (entryKeys.length !== 1 || entryKeys[0] !== TARGET) fail(`entry 只能包含 ${TARGET} 一项`)
  const entryRel = entryMap[TARGET]
  if (typeof entryRel !== 'string' || !entryRel.endsWith('.wasm') || entryRel.startsWith('/')
    || entryRel.includes('\\') || entryRel.includes(':') || entryRel.split('/').includes('..')) {
    fail(`entry 路径非法：${entryRel}`)
  }
  assertAsciiPath(entryRel)

  if (existsSync(join(root, 'ui')) && lstatSync(join(root, 'ui')).isDirectory()) {
    // 源码仓库可以保留其他文档目录，但不得存在 ui/ 被打包；显式提醒避免误放。
    fail('插件目录下存在 ui/，WASM 提供商包禁止携带自定义 ui/')
  }

  if (!skipTests) {
    runCargo(['test', '--locked', '--manifest-path', join(root, 'Cargo.toml'),
      '--target-dir', join(root, 'target', 'agent2api-test')])
  }
  const builtWasm = compileWasm()
  const wasmBytes = readFileSync(builtWasm)
  const wasmInfo = inspectWasm(wasmBytes)
  if (!skipSmoke) {
    const smoke = spawnSync(process.execPath, [join(root, 'scripts', 'smoke-wasm.mjs'), builtWasm], {
      cwd: root, stdio: 'inherit',
    })
    if (smoke.error) fail(`运行沙箱冒烟测试失败：${smoke.error.message}`)
    if (smoke.status !== 0) fail(`WASM 沙箱集成冒烟测试失败（退出码 ${smoke.status}），已中止打包`)
  }

  const icons = collectIcons(manifest)
  const licenses = collectLicenses()
  const entries = [
    ['pack.json', packBytes],
    ['wasm.json', wasmJsonBytes],
    [entryRel, wasmBytes],
    ...icons,
    ...licenses,
  ]
  if (entries.length > MAX_FILES) fail('安装包文件数超过 4096')

  const zipBytes = buildZip(entries)
  selfVerifyZip(zipBytes, manifest, entryRel)

  const distDir = join(root, 'dist')
  mkdirSync(distDir, { recursive: true })
  const fileName = `${packId}-${manifest.version}-${TARGET}.zip`
  const outFile = join(distDir, fileName)
  writeFileSync(outFile, zipBytes)
  const digest = sha256(zipBytes)
  writeFileSync(`${outFile}.sha256`, `${digest}  ${fileName}\n`)
  console.log(`已生成安装包：${outFile}`)
  console.log(`大小：${zipBytes.length} 字节（ZIP），${wasmBytes.length} 字节（WASM，导入 ${wasmInfo.imports} 个宿主函数，a2a_message_limit=${wasmInfo.hasMessageLimit}）`)
  console.log(`SHA-256：${digest}`)
  console.log(`文件列表：${entries.map(([p]) => p).join(', ')}`)
  console.log('提示：本地安装 / GitHub Release 请上传此 zip（不是源码压缩包）。')
}

main()
