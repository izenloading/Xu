// Update the offline chat catalog from an installed, version-matched pi release.
// node scripts/sync-pi-catalog.mjs /path/to/node_modules/@earendil-works
import { readFile, writeFile } from 'node:fs/promises'
import { resolve } from 'node:path'
import { pathToFileURL } from 'node:url'

const root = process.argv[2]
if (!root) throw new Error('Pass the directory containing pi-ai and pi-coding-agent')
const version = '1.10.0'
for (const pkg of ['pi-ai', 'pi-coding-agent']) {
  const manifest = JSON.parse(await readFile(resolve(root, pkg, 'package.json'), 'utf8'))
  if (manifest.version !== version || manifest.name !== '@earendil-works/' + pkg) {
    throw new Error('Expected ' + pkg + ' ' + version)
  }
}
const { getBuiltinModels, getBuiltinProviders, builtinProviders } =
  await import(pathToFileURL(resolve(root, 'pi-ai/dist/providers/all.js')))
const { defaultModelPerProvider } =
  await import(pathToFileURL(resolve(root, 'pi-coding-agent/dist/core/model-resolver.js')))

const providers = builtinProviders()
const rows = []
let count = 0
for (const id of getBuiltinProviders()) {
  if (getBuiltinModels(id).length && !Object.hasOwn(defaultModelPerProvider, id)) {
    throw new Error('Missing default for ' + id)
  }
}
// Preserve startup priority. Most providers share one API and origin across their models.
for (const [id, preferred] of Object.entries(defaultModelPerProvider)) {
  const models = getBuiltinModels(id)
  const main = models.find(m => m.id === preferred)
  if (!main) throw new Error('Unknown default ' + id + '/' + preferred)
  const provider = providers.find(p => p.id === id)
  const header = { id, preferred, api: main.api, baseUrl: main.baseUrl,
    oauth: !!provider?.auth.oauth || id === 'google-ai-ultra',
    apiKey: !!provider?.auth.apiKey }
  const entries = models.map(m => {
    const { id, name, reasoning, contextWindow, maxTokens, thinkingLevelMap, headers, compat,
      inputLimits, promptCache, samplingParams, samplingParamsByThinkingLevel } = m
    const { input, output, cacheRead, cacheWrite, tiers } = m.cost
    const cost = tiers ? { input, output, cacheRead, cacheWrite, tiers } : [input, output, cacheRead, cacheWrite]
    const api = m.api !== main.api ? m.api : undefined
    const baseUrl = m.baseUrl !== main.baseUrl ? m.baseUrl : undefined
    return JSON.stringify({ id, name, api, baseUrl, reasoning, images: m.input.includes('image'),
      contextWindow, maxTokens, cost, thinkingLevelMap, headers, compat, inputLimits,
      promptCache, samplingParams, samplingParamsByThinkingLevel })
  })
  count += entries.length
  rows.push(JSON.stringify(header).slice(0, -1) + ',"models":[\n' + entries.join(',\n') + '\n]}')
}
const output = '[\n' + rows.join(',\n') + '\n]\n'
await writeFile(new URL('../src/catalog.json', import.meta.url), output)
console.log('pi ' + version + ', ' + rows.length + ' providers, ' + count + ' chat models')
