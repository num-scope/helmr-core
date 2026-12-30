import { execFileSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import { copyFile, mkdir, readFile, readdir, writeFile } from 'node:fs/promises'
import { join } from 'node:path'

const tag = process.env.GITHUB_REF_NAME
if (!/^v\d+\.\d+\.\d+$/.test(tag)) throw new Error('Expected vMAJOR.MINOR.PATCH')
const publicKey = process.env.HELMR_UPDATE_PUBLIC_KEY
if (!publicKey || Buffer.from(publicKey, 'base64').length !== 32) throw new Error('Invalid Core public key')
const assets = {}
const out = 'target/publish'
await mkdir(out, { recursive: true })
if ((await readdir(out)).length) throw new Error('Expected an empty publication directory')
const platforms = ['macos-aarch64', 'macos-x86_64', 'linux-x86_64', 'windows-x86_64']
let generation
for (const target of platforms) {
  const dir = join('target/artifacts', 'core-' + target)
  const { version, protocol, platform } = JSON.parse(await readFile(join(dir, 'info.json'), 'utf8'))
  generation ??= protocol
  if ('v' + version !== tag || platform !== target || !Number.isSafeInteger(protocol) ||
      protocol < 1 || generation !== protocol) throw new Error('Inconsistent Core build ' + target)
  const suffix = platform.startsWith('windows') ? '.exe' : ''
  const name = 'helmr-core-' + platform + suffix
  const file = join(dir, 'helmr-core' + suffix)
  const bytes = await readFile(file)
  if (!bytes.length || bytes.length > 128 * 1024 * 1024) throw new Error('Invalid Core size')
  const sha256 = createHash('sha256').update(bytes).digest('hex')
  // Keep the raw executable for older updaters and direct downloads.
  const raw = join(out, name)
  await copyFile(file, raw)
  execFileSync('xz', ['--threads=1', '-6', '--keep', raw])
  const archive = await readFile(raw + '.xz')
  const xz = { size: archive.length, sha256: createHash('sha256').update(archive).digest('hex') }
  assets[platform] = { size: bytes.length, sha256, xz }
}
await writeFile(join(out, 'core-release.json'), JSON.stringify({
  version: tag.slice(1), protocol: generation, publicKey, assets,
}))
