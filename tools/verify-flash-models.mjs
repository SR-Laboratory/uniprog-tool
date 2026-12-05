/* global process, console */
import fs from 'node:fs'
import path from 'node:path'
import { spawnSync } from 'node:child_process'

// Runs the family model check: every STM32 family's erase and program path is
// driven against a model of the part, and the exit status is the check's own.
//
// The example lives in the generated workspace, so a tree that predates it has
// to be assembled first. Only that one workspace is affected; the profile's
// build directory is the one `npm run assemble:dll` and `npm run verify:dll`
// already use.
//
// Usage:
//   npm run verify:flash-models
//   node tools/verify-flash-models.mjs -- --only 0x410

const root = path.resolve(import.meta.dirname, '..')
const profile = 'desktop-tauri-dll'
const srcTauri = path.join(root, 'build', profile, 'src-tauri')
const assembled = path.join(srcTauri, 'crates', 'upt-devices', 'examples', 'flash_model_check.rs')
const chiplib = path.join(root, 'build', 'chipdb', 'chiplib.bin')

function fail(message) {
  console.error(`[models] ${message}`)
  process.exit(1)
}

function run(command, args, cwd) {
  console.log(`[models] $ ${command} ${args.join(' ')}`)
  const result = spawnSync(command, args, { cwd, stdio: 'inherit' })
  return result.status ?? 1
}

// The newest file under a directory, so a source tree that moved on after the
// last assembly is assembled again instead of being checked as it was.
function newest(directory) {
  let latest = 0
  for (const entry of fs.readdirSync(directory, { withFileTypes: true })) {
    const full = path.join(directory, entry.name)
    if (entry.isDirectory()) {
      latest = Math.max(latest, newest(full))
    } else {
      latest = Math.max(latest, fs.statSync(full).mtimeMs)
    }
  }
  return latest
}

const sources = [
  path.join(root, 'modules', 'upt-devices-runtime', 'crate'),
  path.join(root, 'modules', 'upt-chipdb-runtime', 'crate'),
]
const stale =
  !fs.existsSync(assembled) ||
  sources.some((source) => newest(source) > fs.statSync(assembled).mtimeMs)

if (stale) {
  if (
    run(
      process.execPath,
      [path.join(root, 'tools', 'assemble.mjs'), '--profile', profile],
      root,
    ) !== 0
  ) {
    fail('assembler failed')
  }
}

// Compile every run: a stale bin would let the check pass against a database
// that no longer matches the sources, and --require-families turns an
// incomplete family into a failure instead of a zero.
if (
  run(
    process.execPath,
    [path.join(root, 'tools', 'compile-chipdb.mjs'), '--output', chiplib, '--require-families'],
    root,
  ) !== 0
) {
  fail('the chip database could not be compiled')
}

const extra = process.argv.slice(2)
const status = run(
  'cargo',
  [
    'run',
    '--quiet',
    '-p',
    'upt-devices',
    '--example',
    'flash_model_check',
    '--',
    '--chiplib',
    chiplib,
    ...extra,
  ],
  srcTauri,
)
process.exit(status)
