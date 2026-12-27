// @ts-check
/**
 * Sets the hash of the pnpm dependencies in nix/package.nix to what pnpm-lock.yaml now gives. The
 * Nix hash workflow runs it when the lockfile changes on main. Needs Nix on x86_64-linux.
 *
 *   node scripts/nix-hash.mjs
 */
import { spawnSync } from 'node:child_process'
import { readFileSync, writeFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'

const HASH = /(fetchPnpmDeps \{[^}]*?\bhash = ")([^"]*)"/
// No download has this hash, so Nix always fetches the dependencies and reports the real one.
const FAKE = `sha256-${'A'.repeat(43)}=`

const root = fileURLToPath(new URL('..', import.meta.url))
const path = `${root}/nix/package.nix`
const original = readFileSync(path, 'utf8')
const current = HASH.exec(original)?.[2]
if (current === undefined) throw new Error('nix/package.nix has no fetchPnpmDeps hash')

/** @param {string} hash */
const withHash = (hash) => original.replace(HASH, `$1${hash}"`)

let result = original
try {
  writeFileSync(path, withHash(FAKE))
  const build = spawnSync(
    'nix',
    [
      '--extra-experimental-features',
      'nix-command flakes',
      'build',
      '--no-link',
      '--print-build-logs',
      '.#packages.x86_64-linux.hsync.pnpmDeps',
    ],
    { cwd: root, encoding: 'utf8', maxBuffer: 256 * 1024 * 1024 },
  )
  if (build.error) throw build.error
  const hash = /^\s*got:\s+(sha256-\S+)/m.exec(build.stderr)?.[1]
  if (hash === undefined) {
    console.error(build.stderr)
    throw new Error('nix did not report a hash')
  }
  result = withHash(hash)
  console.warn(hash === current ? `up to date: ${hash}` : `${current} -> ${hash}`)
} finally {
  writeFileSync(path, result)
}
