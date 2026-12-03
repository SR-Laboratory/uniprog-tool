/* global process, console */
import fs from 'node:fs'
import path from 'node:path'
import { spawnSync } from 'node:child_process'

// Full generated release build.
//
//   node tools/build.mjs --profile desktop-tauri-libusb
//   node tools/build.mjs --profile desktop-tauri-dll
//   node tools/build.mjs --profile desktop-slint-libusb
//   node tools/build.mjs --profile desktop-tauri-libusb --skip-smoke   # CI
//
// Pipeline (Tauri): frontend build -> assemble -> cargo release ->
//   prepare sidecars -> tauri bundle (NSIS + resources) inside build/<profile>.
// Pipeline (Slint): frontend build -> assemble -> cargo release ->
//   prepare sidecars -> portable-only package (no NSIS installer).

const root = path.resolve(import.meta.dirname, '..')

function run(command, args, cwd, shell = false) {
  console.log(`[build] $ ${command} ${args.join(' ')}`)
  const result = spawnSync(command, args, { cwd, stdio: 'inherit', shell })
  if (result.error) console.error(`[build] spawn error: ${result.error.message}`)
  return result.status ?? 1
}

function fail(message) {
  console.error(`[build] ${message}`)
  process.exit(1)
}

const args = process.argv.slice(2)
const profileIndex = args.indexOf('--profile')
const profileName = profileIndex >= 0 ? args[profileIndex + 1] : null
if (!profileName) fail('missing --profile <name>')
const skipSmoke = args.includes('--skip-smoke')

const profileFile = path.join(root, 'profiles', `${profileName}.toml`)
if (!fs.existsSync(profileFile)) fail(`profile not found: ${profileFile}`)

// The backend value is needed for cargo feature selection and Tauri config.
const tomlText = fs.readFileSync(profileFile, 'utf8')
const backendMatch = /^backend = "([^"]+)"/m.exec(tomlText)
const backend = backendMatch?.[1] ?? 'libusb'
const uiMatch = /^ui = "([^"]+)"/m.exec(tomlText)
const ui = uiMatch?.[1] ?? 'tauri'
if (!['tauri', 'slint'].includes(ui)) fail(`profile ui must be "tauri" or "slint": ${profileFile}`)

const featureList = []
if (backend === 'libusb') featureList.push('hal-libusb')
if (ui === 'slint') featureList.push('ui-slint')
const features = featureList.length > 0 ? ['--features', featureList.join(',')] : []
const configArg = backend === 'libusb' ? ['--config', 'src-tauri/tauri.libusb.conf.json'] : []

const profileRoot = path.join(root, 'build', profileName)
const srcTauri = path.join(profileRoot, 'src-tauri')

// 0. Sync all version files from the central `version.toml` before building,
//    so editing that one file is enough for a new version.
if (run(process.execPath, [path.join(root, 'tools', 'set-version.mjs')], root) !== 0) {
  fail('version sync failed')
}

// 1. Frontend bundles land in the module package dirs.
const npmCommand = process.platform === 'win32' ? 'npm' : 'npm'
if (run(npmCommand, ['run', 'build'], root, process.platform === 'win32') !== 0) {
  fail('frontend build failed')
}

// 2. Generate the workspace.
if (
  run(
    process.execPath,
    [path.join(root, 'tools', 'assemble.mjs'), '--profile', profileName, '--require-payload'],
    root,
  ) !== 0
) {
  fail('assembler failed')
}

// 3. Cargo release build.
const cargoArgs = [
  'build',
  '--release',
  '--manifest-path',
  path.join(srcTauri, 'Cargo.toml'),
  ...features,
]
if (run('cargo', cargoArgs, srcTauri) !== 0) fail('cargo release build failed')

// 3b. Snapshot the real main binary before the Tauri bundler can touch it.
//
// A package with more than one bin target makes the bundler pick the wrong
// main executable (it took `sidecar_mock` once), so beforeBundleCommand
// restores the correct one. That hook needs a pristine copy, and the copy
// cargo leaves under `target/release/deps/` is a hardlink rather than a
// documented output path, so keep our own next to the declared executable.
const mainBinary = path.join(
  srcTauri,
  'target',
  'release',
  process.platform === 'win32' ? 'uniprog.exe' : 'uniprog',
)
if (!fs.existsSync(mainBinary)) fail(`cargo did not produce ${mainBinary}`)
fs.copyFileSync(mainBinary, `${mainBinary}.orig`)

// 4. Tauri bundler (Tauri shell) or sidecar preparation (Slint shell).
if (ui === 'tauri') {
  const tauriArgs = [
    path.join(root, 'node_modules', '@tauri-apps', 'cli', 'tauri.js'),
    'build',
    ...configArg,
    ...features,
    '--ci',
  ]
  if (run(process.execPath, tauriArgs, profileRoot) !== 0) fail('tauri bundle failed')
} else {
  // Slint has no Tauri bundler; build both sidecars and copy them into the
  // plugin packages. The main binary is already correct, so skip the
  // Tauri-specific main-binary restore hook.
  const prepareArgs = [
    path.join(root, 'scripts', 'prepare-bundle.cjs'),
    '--release',
    '--src-tauri',
    srcTauri,
    '--skip-main-binary',
  ]
  if (run(process.execPath, prepareArgs, root) !== 0) fail('sidecar preparation failed')
}

// 5. Stage 6: collect the finished build into `dist/<profile>/`.
//    CI passes `--skip-smoke` because launching the GUI on a runner is flaky;
//    local builds keep the startup smoke check by default. The Slint shell has
//    no NSIS installer yet, so it uses the portable-only packaging path.
const packageArgs = [path.join(root, 'tools', 'package.mjs'), '--profile', profileName]
if (skipSmoke) packageArgs.push('--skip-smoke')
if (ui !== 'tauri') packageArgs.push('--portable-only')
if (run(process.execPath, packageArgs, root) !== 0) fail('packaging failed')

console.log(`[build] profile ${profileName} finished in ${profileRoot}`)
