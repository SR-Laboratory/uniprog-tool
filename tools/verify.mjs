/* global process, console */
import fs from 'node:fs'
import path from 'node:path'
import { spawnSync } from 'node:child_process'

// Assembles a profile and runs the complete Rust verification suite inside
// the generated workspace:
//   fmt --check, check --all-targets, clippy -D warnings, test --all-targets.
//
// The cargo invocations carry the feature set the profile actually ships.
// Leaving them off is not neutral: the device crate falls back to the DLL
// backend on Windows when neither backend feature is given, and the sidecar
// binaries declare required-features, so an unqualified run verifies a
// different product than the one the profile builds.
//
// Nothing here writes to the repository. The version files are checked, not
// synchronised: a verification run that edits five files makes "the tree was
// clean before I started" impossible to state.
//
// Usage:
//   node tools/verify.mjs --profile desktop-tauri-libusb

const root = path.resolve(import.meta.dirname, '..')

function run(command, args, cwd) {
  console.log(`[verify] $ ${command} ${args.join(' ')}`)
  const result = spawnSync(command, args, { cwd, stdio: 'inherit' })
  return result.status ?? 1
}

function fail(message) {
  console.error(`[verify] ${message}`)
  process.exit(1)
}

function readField(text, name) {
  return new RegExp(`^${name} = "([^"]+)"`, 'm').exec(text)?.[1] ?? null
}

const args = process.argv.slice(2)
const profileIndex = args.indexOf('--profile')
const profile = profileIndex >= 0 ? args[profileIndex + 1] : null
if (!profile) fail('missing --profile <name>')

const profileFile = path.join(root, 'profiles', `${profile}.toml`)
if (!fs.existsSync(profileFile)) fail(`profile not found: ${profileFile}`)
const profileText = fs.readFileSync(profileFile, 'utf8')

const ui = readField(profileText, 'ui') ?? 'tauri'
if (!['tauri', 'slint'].includes(ui)) fail(`profile ui must be "tauri" or "slint": ${profileFile}`)

const backend = readField(profileText, 'backend') ?? 'libusb'
if (!['libusb', 'dll'].includes(backend)) {
  fail(`profile backend must be "libusb" or "dll": ${profileFile}`)
}

// One --features list, so cargo never sees the flag twice.
const features = []
if (ui === 'slint') features.push('ui-slint')
features.push(backend === 'dll' ? 'hal-dll' : 'hal-libusb')
// The integration tests spawn the mock sidecar, whose bin target is behind
// this feature so that a release bundle never ships it.
features.push('mock-sidecar')
const featureArgs = ['--features', features.join(',')]

// The version files must already match version.toml. Fixing them is a
// separate, explicit act: `npm run version:sync`.
const versionCheck = run(
  process.execPath,
  [path.join(root, 'tools', 'set-version.mjs'), '--check'],
  root,
)
if (versionCheck !== 0) fail('version files are out of sync with version.toml')

// Assembled without `--require-payload`: this path does not build the frontend,
// so a plugin package is expected to be missing its `dist` here. Payload
// completeness is a packaging question, and `tools/build.mjs` enforces it.
const assemble = run(
  process.execPath,
  [path.join(root, 'tools', 'assemble.mjs'), '--profile', profile],
  root,
)
if (assemble !== 0) fail('assembler failed')

const srcTauri = path.join(root, 'build', profile, 'src-tauri')
if (!fs.existsSync(path.join(srcTauri, 'Cargo.toml'))) fail('generated Cargo.toml missing')

const steps = [
  ['cargo', ['fmt', '--all', '--', '--check']],
  ['cargo', ['check', '--all-targets', ...featureArgs]],
  ['cargo', ['clippy', '--all-targets', ...featureArgs, '--', '-D', 'warnings']],
  ['cargo', ['test', '--workspace', '--all-targets', ...featureArgs]],
]

for (const [command, commandArgs] of steps) {
  if (run(command, commandArgs, srcTauri) !== 0) fail(`${command} ${commandArgs.join(' ')} failed`)
}

console.log(
  `[verify] profile ${profile} (ui=${ui}, backend=${backend}, features=${features.join(',')}) passed all checks`,
)
