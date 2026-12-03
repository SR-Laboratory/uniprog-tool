/* global process, console */
import fs from 'node:fs'
import path from 'node:path'
import { spawnSync } from 'node:child_process'
import { parse as parseToml } from 'smol-toml'

// makeconfig-style source assembler.
//
// Reads `profiles/<name>.toml`, resolves the selected modules from
// `modules/<module>/module.toml` and copies them into a clean
// `build/<profile>/src-tauri` workspace. The source tree is never modified.
//
// Usage:
//   node tools/assemble.mjs --profile desktop-tauri-libusb

const root = path.resolve(import.meta.dirname, '..')
const profilesDir = path.join(root, 'profiles')
const modulesDir = path.join(root, 'modules')

function fail(message) {
  console.error(`[assemble] ${message}`)
  process.exit(1)
}

function copyDir(source, target) {
  fs.cpSync(source, target, { recursive: true })
}

function copyFile(source, target) {
  fs.mkdirSync(path.dirname(target), { recursive: true })
  fs.copyFileSync(source, target)
}

function cleanDir(target) {
  fs.rmSync(target, { recursive: true, force: true })
  fs.mkdirSync(target, { recursive: true })
}

function readModule(name) {
  const file = path.join(modulesDir, name, 'module.toml')
  if (!fs.existsSync(file)) fail(`module manifest not found: ${file}`)
  const parsed = parseToml(fs.readFileSync(file, 'utf8'))
  const module = parsed.module
  if (!module?.name || !module?.source || !module?.target) {
    fail(`invalid module manifest: ${file}`)
  }
  return module
}

// Built-in plugin packages are shipped as runtime resources, not as source
// trees. Copy only the install payload (`unipkg.toml` plus what
// `[packaging]` declares) so `src/`, `vite.config.js` and friends never end
// up in the installer or the portable zip.
function readUnipkgDocument(sourceDir) {
  const manifestPath = path.join(sourceDir, 'unipkg.toml')
  if (!fs.existsSync(manifestPath)) return null
  try {
    return parseToml(fs.readFileSync(manifestPath, 'utf8'))
  } catch (error) {
    fail(`invalid plugin manifest ${manifestPath}: ${error.message}`)
  }
}

function copyPayloadPattern(sourceDir, targetDir, pattern) {
  const normalized = pattern.replaceAll('\\', '/')
  if (normalized.startsWith('/') || normalized.includes('..')) {
    fail(`unsafe [packaging] include pattern: ${pattern}`)
  }
  const direct = path.join(sourceDir, normalized)
  if (fs.existsSync(direct)) {
    if (fs.statSync(direct).isDirectory()) {
      fs.cpSync(direct, path.join(targetDir, normalized), { recursive: true })
    } else {
      copyFile(direct, path.join(targetDir, normalized))
    }
    return true
  }
  const withExe = `${normalized}.exe`
  if (fs.existsSync(path.join(sourceDir, withExe))) {
    copyFile(path.join(sourceDir, withExe), path.join(targetDir, withExe))
    return true
  }
  return false
}

function copyPluginPackage(source, target) {
  fs.mkdirSync(target, { recursive: true })
  const document = readUnipkgDocument(source)
  if (!document) {
    // Not a unipkg package after all: fall back to a full directory copy.
    copyDir(source, target)
    return []
  }

  copyFile(path.join(source, 'unipkg.toml'), path.join(target, 'unipkg.toml'))
  const manifest = document.package || {}
  const packaging = document.packaging || {}
  const include = Array.isArray(packaging.include) ? packaging.include : null

  // Payloads this package declared but that produced nothing. They are logged
  // below exactly as before; returning them as well lets the release gate refuse
  // them when it is asked to. `unipkg.toml` alone is not the package.
  const gaps = []

  if (include) {
    for (const pattern of include) {
      if (!copyPayloadPattern(source, target, String(pattern))) {
        gaps.push(String(pattern))
        console.log(
          `[assemble] ${manifest.name}: payload ${pattern} not built yet (expected at bundle time)`,
        )
      }
    }
  } else if (manifest.kind === 'ui') {
    if (!copyPayloadPattern(source, target, 'dist')) {
      gaps.push('dist')
      console.log(`[assemble] ${manifest.name}: dist not built yet (expected at bundle time)`)
    }
  } else if (manifest.kind === 'adapter') {
    if (manifest.entry && manifest.entry !== 'builtin') {
      if (!copyPayloadPattern(source, target, manifest.entry)) gaps.push(manifest.entry)
    }
    for (const entry of fs.readdirSync(source, { withFileTypes: true })) {
      if (entry.isFile() && entry.name.toLowerCase().endsWith('.dll')) {
        copyFile(path.join(source, entry.name), path.join(target, entry.name))
      }
    }
  }

  return gaps
}

const args = process.argv.slice(2)
const profileIndex = args.indexOf('--profile')
const profileName = profileIndex >= 0 ? args[profileIndex + 1] : null
if (!profileName) fail('missing --profile <name>')

const profileFile = path.join(profilesDir, `${profileName}.toml`)
if (!fs.existsSync(profileFile)) fail(`profile not found: ${profileFile}`)
const profile = parseToml(fs.readFileSync(profileFile, 'utf8')).build
if (!profile?.name || !Array.isArray(profile.modules)) fail(`invalid profile: ${profileFile}`)
const ui = profile.ui ?? 'tauri'
if (!['tauri', 'slint'].includes(ui)) fail(`profile ui must be "tauri" or "slint": ${profileFile}`)
if (ui === 'slint' && profile.modules.includes('upt-ui-tauri')) {
  fail(`profile ${profileName}: ui = "slint" must not select upt-ui-tauri`)
}
if (ui === 'tauri' && profile.modules.includes('upt-ui-slint')) {
  fail(`profile ${profileName}: ui = "tauri" must not select upt-ui-slint`)
}
if (ui === 'slint' && !profile.modules.includes('upt-ui-slint')) {
  fail(`profile ${profileName}: ui = "slint" requires the upt-ui-slint module`)
}
if (ui === 'tauri' && !profile.modules.includes('upt-ui-tauri')) {
  fail(`profile ${profileName}: ui = "tauri" requires the upt-ui-tauri module`)
}
const requiredTargets = Array.isArray(profile.required) ? profile.required : []

const buildDir = path.join(root, 'build', profile.name, 'src-tauri')
cleanDir(buildDir)

// The chip database is maintained as per-protocol TOML files under
// `flashdb/protocols/`. Compile them natively into the runtime bin.
const chipDbBuild = spawnSync(
  process.execPath,
  [path.join(root, 'tools', 'compile-chipdb.mjs'), '--output', path.join(buildDir, 'chiplib.bin')],
  { cwd: root, stdio: 'inherit' },
)
if (chipDbBuild.status !== 0) fail('chiplib compilation failed')

// Proprietary vendor DLL only belongs to the local dll profile. It lives in
// `vendor/` (gitignored) and is copied into the generated workspace here.
if (profile.backend === 'dll') {
  const dll = path.join(root, 'vendor', 'CH34X.DLL')
  if (!fs.existsSync(dll)) fail(`vendor DLL not found: ${dll}`)
  copyFile(dll, path.join(buildDir, 'CH34X.DLL'))
}

// Resolve and copy selected modules.
const copied = []
const seenTargets = new Set()
// Module target -> the payloads that module declared but that produced nothing.
const payloadGaps = new Map()
for (const name of profile.modules) {
  const module = readModule(name)
  const source = path.join(root, module.source)
  const target = path.join(buildDir, module.target)
  if (seenTargets.has(module.target)) fail(`duplicate module target: ${module.target}`)
  seenTargets.add(module.target)
  if (!fs.existsSync(source)) fail(`module source not found for ${name}: ${source}`)
  if (module.target.startsWith('plugins/builtin/') && fs.statSync(source).isDirectory()) {
    const gaps = copyPluginPackage(source, target)
    if (gaps.length > 0) payloadGaps.set(module.target, gaps)
  } else if (fs.statSync(source).isDirectory()) {
    copyDir(source, target)
  } else {
    copyFile(source, target)
  }
  copied.push({ name, source: module.source, target: module.target })
  console.log(`[assemble] ${name} -> ${module.target}`)
}

// rustfmt resolves every `mod` declaration, including items behind `#[cfg]`.
// Write an empty stub for the inactive shell so `cargo fmt --all` keeps working
// for both ui = "tauri" and ui = "slint" profiles.
const inactiveUiModule = ui === 'slint' ? 'ui_tauri' : 'ui_slint'
const inactiveFile = path.join(buildDir, 'src', `${inactiveUiModule}.rs`)
const inactiveDir = path.join(buildDir, 'src', inactiveUiModule)
if (!fs.existsSync(inactiveFile) && !fs.existsSync(path.join(inactiveDir, 'mod.rs'))) {
  fs.mkdirSync(path.dirname(inactiveFile), { recursive: true })
  fs.writeFileSync(
    inactiveFile,
    `//! Generated stub for the inactive UI shell; see tools/assemble.mjs.\n`,
  )
}

// `required` is the release gate for the generated workspace, so "the path
// exists" is not enough: `copyPluginPackage` creates the target directory
// before it knows whether a payload exists, and `copyPayloadPattern` only logs
// when a pattern matches nothing. A bare `existsSync` therefore accepts a
// directory that was never filled. A required directory must contain at least
// one non-directory entry, recursively. A required file must also be
// non-empty: the copier never inspects size, but for a direct file target the
// file *is* the artifact, so a 0-byte file is indistinguishable from "not
// produced". All three profiles currently list only directories in `required`,
// so the file branch only guards future profiles; an intentionally empty
// marker does not belong in `required`.
function requiredTargetProblem(buildDir, target) {
  const resolved = path.join(buildDir, target)
  let stats
  try {
    stats = fs.statSync(resolved)
  } catch {
    return 'not found'
  }
  if (stats.isDirectory()) {
    let entries
    try {
      entries = fs.readdirSync(resolved, { recursive: true, withFileTypes: true })
    } catch (error) {
      return `directory could not be read (${error.code ?? 'unknown error'})`
    }
    return entries.some((entry) => !entry.isDirectory()) ? null : 'empty directory (no files)'
  }
  if (!stats.isFile()) return 'not a regular file'
  return stats.size > 0 ? null : 'empty file (0 bytes)'
}

// `--require-payload` tightens the gate beyond "the path was created" to "what
// the package declared it would ship is actually there". It is off by default
// because the verification path (`tools/verify.mjs`) assembles without building
// the frontend first, so a missing `dist` there is expected rather than a
// defect. The release path builds the frontend before assembling and turns it
// on.
const requirePayload = args.includes('--require-payload')
const requiredProblems = requiredTargets
  .map((target) => {
    const missing = requiredTargetProblem(buildDir, target)
    if (missing !== null) return { target, problem: missing }
    const gaps = payloadGaps.get(target)
    if (requirePayload && gaps && gaps.length > 0) {
      return { target, problem: `declared payload not produced: ${gaps.join(', ')}` }
    }
    return { target, problem: null }
  })
  .filter((entry) => entry.problem !== null)
if (requiredProblems.length > 0) {
  fail(
    `profile requires targets that were not produced:\n${requiredProblems
      .map((entry) => `  - ${entry.target}: ${entry.problem}`)
      .join('\n')}`,
  )
}

fs.writeFileSync(
  path.join(buildDir, 'build-manifest.json'),
  `${JSON.stringify({ profile: profileName, ui, backend: profile.backend, modules: copied }, null, 2)}\n`,
)

// Generate a minimal npm shim so `npx tauri build` can run from the profile
// root. Frontend compilation delegates to the repository root; the beforeBundle
// hook is rewritten to the repository's parameterized prepare-bundle script.
const profileRoot = path.join(root, 'build', profile.name)
fs.mkdirSync(profileRoot, { recursive: true })
fs.writeFileSync(
  path.join(profileRoot, 'package.json'),
  `${JSON.stringify(
    {
      private: true,
      type: 'module',
      scripts: {
        build: 'npm --prefix ../../ run build',
        dev: `node ../../scripts/dev-all.cjs --profile ${profile.name}`,
        tauri: 'node ../../node_modules/@tauri-apps/cli/tauri.js',
      },
    },
    null,
    2,
  )}\n`,
)

const tauriConfPath = path.join(buildDir, 'tauri.conf.json')
const tauriConf = JSON.parse(fs.readFileSync(tauriConfPath, 'utf8'))
tauriConf.build.beforeDevCommand = `node ../../scripts/dev-all.cjs --profile ${profile.name} --skip-assemble`
tauriConf.build.beforeBuildCommand = 'npm run build'
tauriConf.build.beforeBundleCommand =
  'node ../../scripts/prepare-bundle.cjs --release --src-tauri src-tauri'
fs.writeFileSync(tauriConfPath, `${JSON.stringify(tauriConf, null, 2)}\n`)

console.log(`[assemble] generated ${buildDir}`)
