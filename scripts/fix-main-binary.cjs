#!/usr/bin/env node
/* global require, process, __dirname, console */
/* eslint-disable @typescript-eslint/no-require-imports */
// Tauri `beforeBundleCommand` hook: make sure `target/release/uniprog.exe` is
// the real application before the installer bundles it.
//
// A package with more than one bin target (this one also builds
// `sidecar_mock` for the integration tests) makes the Tauri bundler pick the
// wrong main executable, so the binary has to be restored right before
// bundling.
//
// Sources, in order of preference:
//   1. `target/release/uniprog.exe.orig` — snapshot taken by tools/build.mjs
//      right after `cargo build --release`. This is the documented one; it
//      does not depend on cargo's internal artifact layout.
//   2. `target/release/deps/uniprog.exe` — cargo's hardlink to the same file.
//      Kept as a fallback because it is what this hook used originally.
//   3. `target/release/deps/uniprog-<hash>.exe` — hashed artifact name.
//
// Usage:
//   node scripts/fix-main-binary.cjs [--src-tauri <path>]

const fs = require('fs')
const path = require('path')

const exeName = process.platform === 'win32' ? 'uniprog.exe' : 'uniprog'

const argIndex = process.argv.indexOf('--src-tauri')
const srcTauri =
  argIndex >= 0
    ? path.resolve(process.argv[argIndex + 1])
    : path.resolve(__dirname, '..', 'src-tauri')

const roots = [srcTauri, path.resolve(srcTauri, '..')]

// The bundler writes the main executable here, so this is the destination.
const destinations = roots.map((root) => path.join(root, 'target', 'release', exeName))
const dst = destinations.find((candidate) => fs.existsSync(candidate))

// Collect every restore source that is actually on disk, remembering why each
// one was considered so a failure reports the paths instead of just a name.
const tried = []
for (const root of roots) {
  const release = path.join(root, 'target', 'release')
  tried.push({ src: `${path.join(release, exeName)}.orig`, why: 'build snapshot' })
  tried.push({ src: path.join(release, 'deps', exeName), why: 'cargo artifact hardlink' })

  const deps = path.join(release, 'deps')
  if (fs.existsSync(deps)) {
    const hashed = new RegExp(`^${escapedStem()}-[0-9a-f]{6,}\\.(exe|dll)$`, 'i')
    for (const entry of fs.readdirSync(deps)) {
      if (hashed.test(entry)) {
        tried.push({ src: path.join(deps, entry), why: 'hashed cargo artifact' })
      }
    }
  }
}

const source = tried.find((candidate) => fs.existsSync(candidate.src))

if (!source) {
  console.error(`[fix-main-binary] no ${exeName} restore source found. Tried:`)
  for (const candidate of tried) {
    console.error(`  - ${candidate.src} (${candidate.why})`)
  }
  process.exit(1)
}

if (!dst) {
  console.error('[fix-main-binary] main binary destination not found. Tried:')
  for (const candidate of destinations) {
    console.error(`  - ${candidate}`)
  }
  process.exit(1)
}

// The snapshot and the destination can legitimately be the same file when
// cargo already produced the right binary; copying it onto itself would fail.
if (path.resolve(source.src) === path.resolve(dst)) {
  console.log(`[fix-main-binary] ${dst} is already in place`)
  process.exit(0)
}

fs.copyFileSync(source.src, dst)
console.log(`[fix-main-binary] restored ${dst} from ${source.src} (${source.why})`)

function escapedStem() {
  return path.parse(exeName).name.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')
}
