// Offline request comparison. Use the same versioned installation as sync-pi-catalog.mjs.
// node scripts/check-pi-requests.mjs /path/to/node_modules/@earendil-works [xu] [--all-models] [--history | --image-history]
import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import { once } from 'node:events'
import { mkdtemp, readFile, rm, writeFile } from 'node:fs/promises'
import { createServer } from 'node:http'
import { createRequire } from 'node:module'
import { Socket } from 'node:net'
import { tmpdir } from 'node:os'
import { resolve } from 'node:path'
import { createInterface } from 'node:readline'
import { pathToFileURL } from 'node:url'
import { zstdDecompressSync } from 'node:zlib'

if (!process.argv[2]) throw new Error('Pass the directory containing pi-ai and pi-coding-agent')
const root = resolve(process.argv[2], 'pi-ai')
const allModels = process.argv.includes('--all-models')
const imageHistory = process.argv.includes('--image-history')
const withHistory = imageHistory || process.argv.includes('--history')
const binary = resolve(process.argv.slice(3).find(arg => !arg.startsWith('--')) ?? 'target/debug/xu')
const catalog = JSON.parse(await readFile(new URL('../src/catalog.json', import.meta.url)))
const version = JSON.parse(await readFile(resolve(root, 'package.json'))).version
assert.equal(version, '1.10.0')

// Block outbound connections even for SDKs that bypass the supplied fetch implementation.
Socket.prototype.connect = () => { throw new Error('No external network during request checks') }
globalThis.fetch = async () => { throw new Error('Unexpected fetch') }
for (const name of Object.keys(process.env)) delete process.env[name]
process.env.HOME = '/var/empty'
const load = path => import(pathToFileURL(resolve(root, 'dist', path)))
const { normalizeContext, clampThinkingLevel } = await load('index.js')
const { builtinProviders, getBuiltinModels } = await load('providers/all.js')
const { googleAiUltraProvider } = await load('providers/google-ai-ultra.js')
const { NodeHttpHandler } = createRequire(resolve(root, 'package.json'))('@smithy/node-http-handler')
const providers = new Map(builtinProviders().map(p => [p.id, p]))
providers.set('google-ai-ultra', googleAiUltraProvider({ clientId: 'demo', clientSecret: 'demo' }))
const cloud = { CLOUDFLARE_ACCOUNT_ID: 'test', CLOUDFLARE_GATEWAY_ID: 'test' }
const key = 'sk-example-offline'
const account = { 'https://api.openai.com/auth': { chatgpt_account_id: 'acct' } }
const codexKey = 'a.' + Buffer.from(JSON.stringify(account)).toString('base64url') + '.z'
const levels = ['off', 'minimal', 'low', 'medium', 'high', 'xhigh', 'max']
const ceiling = 4096
let tools

// Continue the same conversation on every target after switching from a different provider.
const text = value => ({ type: 'text', text: value })
const call = { type: 'toolCall', id: 'call_abc123', name: 'ls', arguments: { path: '.' } }
const usage = { input: 50, output: 8, cacheRead: 0, cacheWrite: 0, totalTokens: 58,
  cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 } }
const assistant = { role: 'assistant', provider: 'lab', model: 'previous', api: 'openai-completions',
  timestamp: 0, usage }
const history = [
  { role: 'user', content: 'List the files', timestamp: 0 },
  { ...assistant, content: [text('Checking.'), call], stopReason: 'toolUse' },
  { role: 'toolResult', toolCallId: call.id, toolName: call.name, content: [text('README.md')], isError: false, timestamp: 0 },
  { ...assistant, content: [text('One file.')], stopReason: 'stop' }
]
if (imageHistory) {
  const pixel = { type: 'image', mimeType: 'image/png',
    data: 'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=' }
  const second = { ...call, id: 'call_def456', arguments: { path: 'missing' } }
  history[0].content = [text(history[0].content), pixel]
  history[1].content.push(second)
  history[2].content.push(pixel)
  history.splice(3, 0, { ...history[2], toolCallId: second.id, content: [text('Missing'), pixel], isError: true })
}
// Session v1 requires a 32-digit hex session ID and 16-digit hex entry IDs.
const entryId = index => index.toString(16).padStart(16, '0')

async function writeHistory(home) {
  const rows = history.map(message => {
    const content = typeof message.content === 'string' ? [text(message.content)] : message.content.map(block => {
      if (block.type === 'toolCall') return { ...block, type: 'tool_call' }
      if (block.type === 'image') return { type: 'image', mime: block.mimeType, data: block.data }
      return block
    })
    if (message.role === 'user') return { role: 'user', content }
    if (message.role === 'toolResult') return { role: 'tool_result', id: message.toolCallId,
      name: message.toolName, content, error: message.isError }
    return { role: 'assistant', model: message.provider + '/' + message.model, api: message.api,
      usage: { input: message.usage.input, output: message.usage.output },
      content, stop: message.stopReason === 'toolUse' ? 'tools' : 'end' }
  })
  rows.push({ role: 'user', content: [text('rewind here')] })
  const records = [{ type: 'session', version: 1, id: '0'.repeat(32), cwd: home, created: 0 }]
  rows.forEach((message, i) => records.push({ type: 'message', message, at: 0,
    id: entryId(i), parent: i === 0 ? null : entryId(i - 1) }))
  await writeFile(resolve(home, 'history.jsonl'), records.map(row => JSON.stringify(row)).join('\n') + '\n')
}

async function reference(id, model, level) {
  const provider = providers.get(id)
  const context = normalizeContext({
    systemPrompt: 'sys', tools, messages: [
      ...(withHistory ? structuredClone(history) : []), { role: 'user', content: 'hello', timestamp: 0 }
    ]
  })
  const env = { ...cloud, AZURE_OPENAI_BASE_URL: 'https://demo.openai.azure.com/openai/v1',
    AWS_REGION: 'us-east-1', AWS_BEDROCK_FORCE_HTTP1: '1', AWS_BEARER_TOKEN_BEDROCK: key }
  const reasoning = clampThinkingLevel(model, level)
  let wire
  const options = {
    env, disableContinuation: true, apiKey: id === 'openai-codex' ? codexKey : key,
    maxRetries: 0, reasoning: reasoning === 'off' ? undefined : reasoning,
    sessionId: 'sid', transport: 'sse',
    fetch: async (target, init) => {
      const request = new Request(target, init)
      const headers = Object.fromEntries(request.headers)
      const body = headers['content-encoding'] === 'zstd'
        ? JSON.parse(zstdDecompressSync(await request.arrayBuffer())) : await request.json()
      const url = new URL(request.url)
      wire = { body, headers, path: url.pathname + url.search }
      return new Response('{"error":{"message":"end of capture"}}', { status: 400 })
    }
  }
  if (id === 'amazon-bedrock') {
    delete options.fetch
    NodeHttpHandler.prototype.handle = async request => {
      const body = JSON.parse(new TextDecoder().decode(request.body))
      wire = { body, path: request.path, headers: Object.fromEntries(new Headers(request.headers)) }
      throw new Error('end of capture')
    }
  }
  if (id === 'cloudflare-ai-gateway') {
    const auth = await provider.auth.apiKey.resolve({
      ctx: { env: name => env[name] }, credential: { type: 'api_key', key }, signal: new AbortController().signal
    })
    options.headers = auth.auth.headers
  }
  if (id === 'google-ai-ultra') options.headers = { Authorization: 'Bearer ' + key }
  const result = await provider.streamSimple({ ...model, maxTokens: ceiling }, context, options).result()
  assert.ok(wire, result.errorMessage ?? 'pi produced no request')
  return wire
}

// The loopback model returns an error so no assistant turn or tool is executed.
let captured
const server = createServer(async (request, response) => {
  const chunks = []
  for await (const chunk of request) chunks.push(chunk)
  captured = { path: request.url, headers: request.headers, body: JSON.parse(Buffer.concat(chunks)) }
  response.writeHead(400, { 'Content-Type': 'application/json' })
  response.end('{"error":{"message":"end of capture"}}')
})

function comparable({ headers, body }) {
  const result = {}
  for (const name of ['authorization', 'api-key', 'x-api-key', 'x-goog-api-key', 'cf-aig-authorization',
    'anthropic-beta', 'anthropic-version', 'openai-beta', 'chatgpt-account-id', 'openai-intent', 'x-initiator']) {
    if (name in headers) result[name] = headers[name]
  }
  for (const name of ['session-id', 'session_id', 'x-session-id', 'x-session-affinity', 'x-client-request-id', 'x-affinity']) {
    if (headers[name]) result[name] = 'sid'
  }
  // The coding agent adds its own workspace to the system prompt and allocates a fresh session.
  const payload = JSON.parse(JSON.stringify(body, (name, value) => {
    if (name === 'sessionId' || name === 'prompt_cache_key') return 'sid'
    if (typeof value === 'string' && value.startsWith('sys\n\n<environment>')) return 'sys'
    return value
  }))
  return { headers: result, body: payload }
}
function representativeModels(provider) {
  const seen = new Set()
  return [...getBuiltinModels(provider.id)]
    .sort((a, b) => Number(b.id === provider.preferred) - Number(a.id === provider.preferred))
    .filter(model => {
      const group = JSON.stringify([model.api, model.reasoning, model.compat, model.thinkingLevelMap,
        imageHistory ? model.input : null])
      if (!allModels && seen.has(group)) return false
      seen.add(group)
      return true
    })
}

async function check(home, provider) {
  const id = provider.id
  const models = representativeModels(provider)
  // Set the same ceiling on both sides so tokenizer estimates and prompt lengths do not affect the comparison.
  const modelOverrides = Object.fromEntries(models.map(m => [m.id, { maxTokens: ceiling }]))
  const config = { modelOverrides, baseUrl: 'http://127.0.0.1:' + server.address().port + '/' + id }
  if (provider.baseUrl.includes('api.anthropic.com')) config.compat = { supportsMessageThreads: true }
  const credential = ['google-ai-ultra', 'openai-codex'].includes(id)
    ? { type: 'oauth', access: id === 'openai-codex' ? codexKey : key, refresh: 'unused', accountId: 'acct', expires: 4102444800000 }
    : { type: 'api_key', key }
  await writeFile(resolve(home, 'models.json'), JSON.stringify({ providers: { [id]: config } }))
  await writeFile(resolve(home, 'auth.json'), JSON.stringify({ [id]: credential }), { mode: 0o600 })
  const session = withHistory ? ['--import', 'history.jsonl'] : ['--no-session']
  const agent = spawn(binary, ['--mode', 'rpc', ...session, '--no-context-files',
    '--provider', id, '--tools', 'ls', '--system-prompt', 'sys'], {
    cwd: home, env: { HOME: home, XU_HOME: home, PATH: '/bin:/usr/bin', ...cloud },
    stdio: ['pipe', 'pipe', 'inherit'], timeout: withHistory ? 300000 : 120000, killSignal: 'SIGKILL'
  })
  const lines = createInterface({ input: agent.stdout })[Symbol.asyncIterator]()
  async function until(type) {
    for (;;) {
      const line = await lines.next()
      if (line.done) throw new Error(id + ' stopped before ' + type)
      const data = JSON.parse(line.value)
      if (data.type === type) return data
    }
  }
  async function command(type, args = {}) {
    agent.stdin.write(JSON.stringify({ type, ...args }) + '\n')
    const response = await until('response')
    assert.ok(response.ok, response.error)
    return response.data
  }
  try {
    await until('ready')
    for (const model of models) {
      const selected = await command('set_model', { provider: id, modelId: model.id })
      const capabilities = {
        provider: id, id: model.id, api: model.api, name: model.name, contextWindow: model.contextWindow,
        maxTokens: ceiling, reasoning: model.reasoning, thinkingLevelMap: model.thinkingLevelMap ?? {},
        input: model.input, cost: model.cost, inputLimits: model.inputLimits, promptCache: model.promptCache
      }
      assert.deepEqual(selected, JSON.parse(JSON.stringify(capabilities)), id + '/' + model.id)
      for (const level of levels) {
        const label = id + '/' + model.id + ':' + level
        if (withHistory) await command('rewind', { entry: entryId(history.length) })
        else await command('new_session')
        await command('set_thinking_level', { level })
        assert.equal((await command('get_state')).thinking, clampThinkingLevel(model, level), label)
        captured = undefined
        await command('prompt', { message: 'hello' })
        const finished = await until('prompt_finished')
        assert.ok(captured, label + ' ' + finished.error)
        // Radius exposes the exact neutral tool definitions Xu supplies to all its adapters.
        tools ??= captured.body.context.messages[0].toolsAdded
        const expected = await reference(id, model, level)
        try {
          // The test server replaces the provider's base URL, leaving the route and query intact.
          const route = captured.path.slice(('/' + id).length)
          assert.ok(route.startsWith('/') && expected.path.endsWith(route),
            'unexpected route ' + route + ' for ' + expected.path)
          assert.deepEqual(comparable(captured), comparable(expected))
        } catch (error) {
          console.error(label)
          throw error
        }
      }
    }
    agent.stdin.end()
    const [status] = await once(agent, 'exit')
    assert.equal(status, 0)
    return models.length
  } finally {
    // RPC treats SIGTERM as cancellation of the active turn and continues reading.
    if (agent.exitCode === null) agent.stdin.end()
  }
}

const home = await mkdtemp(resolve(tmpdir(), 'xu-pi-check-'))
try {
  if (withHistory) await writeHistory(home)
  server.listen(0, '127.0.0.1')
  await once(server, 'listening')
  let count = 0
  catalog.sort((a, b) => Number(b.id === 'radius') - Number(a.id === 'radius'))
  for (const provider of catalog) count += await check(home, provider)
  const scenario = imageHistory ? 'image history' : withHistory ? 'history' : 'first-turn'
  console.log('Matched pi ' + version + ' for ' + catalog.length + ' providers, ' +
    count + ' model configurations, ' + count * levels.length + ' ' + scenario + ' requests')
} finally {
  server.close()
  await rm(home, { force: true, recursive: true })
}
