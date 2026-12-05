/* global process, console, Buffer */
import fs from 'node:fs'
import path from 'node:path'
import { parse as parseToml } from 'smol-toml'

// Compile the split TOML flash database directly into the runtime
// `chiplib.bin` format. There is no XML intermediate step.
//
//   node tools/compile-chipdb.mjs --output build/chipdb/chiplib.bin
//   node tools/compile-chipdb.mjs --check

const root = path.resolve(import.meta.dirname, '..')
const flashDbRoot = path.join(root, 'flashdb')

const MAGIC = 0x50494843
const VERSION = 20250628
const MAX_ID_LEN = 16
const INDEX_ENTRY_SIZE = 24
const HEADER_SIZE = 20

// A family that cannot be described completely must not be routed to. The list
// below is the minimum a flash operation needs; a missing field is reported by
// name, and with --require-families it stops the build.
const MASK_FAMILY_FIELDS = ['sr_bsy_mask', 'sr_error_mask', 'cr_page_erase', 'cr_mass_erase']
// What a family says about its own verification is not on the list below: it
// reports whether the numbers have been checked on a part rather than adding a
// number an operation needs, so a family without it is still complete.
const REQUIRED_FAMILY_FIELDS = [
  'controller',
  'regs_base',
  'page_source',
  'size_reg',
  'program',
  'erase',
  'banks',
  'sector_map',
  ...MASK_FAMILY_FIELDS,
]
// The erase unit is not always a family property: on F0/F1/F3 the page size is
// carried by each part, so a family that says so is complete without one.
const familyMissing = (entry) => {
  const missing = REQUIRED_FAMILY_FIELDS.filter((field) => entry[field] === undefined)
  // A mask that is present but zero is the same as an absent one, except for
  // the busy mask: zero there says the wait watches the completion flag rather
  // than a busy bit, which is a description the runtime acts on. The other
  // three select an operation or report a failure, so a zero is what a record
  // carries when nobody described the value, and the build refuses it here
  // instead of shipping it.
  for (const field of MASK_FAMILY_FIELDS) {
    if (field === 'sr_bsy_mask') continue
    if (Number(entry[field] ?? 0) === 0 && !missing.includes(field)) missing.push(field)
  }
  if (entry.page_source === 'family' && entry.page === undefined) missing.push('page')
  if (entry.page !== undefined && entry.page_dual !== undefined && entry.page !== entry.page_dual) {
    if (entry.optr_dual_bit === undefined) missing.push('optr_dual_bit')
  }
  // The bit is an index into a register, and its effect on the erase command is
  // that the page number restarts in the second bank. Shipping the bit without
  // either of those is shipping half a description.
  if (entry.optr_dual_bit !== undefined) {
    if (Number(entry.optr_reg ?? 0) === 0) missing.push('optr_reg')
    if (Number(entry.cr_bker ?? 0) === 0) missing.push('cr_bker')
    // The erase reads the capacity from the part and compares it with the
    // family's largest part, so both have to be here.
    if (Number(entry.max_flash_kb ?? 0) === 0) missing.push('max_flash_kb')
    const max = Number(entry.max_flash_kb ?? 0)
    const above = Number(entry.dual_above_kb ?? 0)
    if (above !== 0 && max !== 0 && above >= max) missing.push('dual_above_kb(<max_flash_kb)')
  }
  if (entry.optr_dual_bit_small !== undefined && entry.optr_dual_bit === undefined) {
    missing.push('optr_dual_bit')
  }
  if (entry.optr_dual_bit_clear !== undefined && typeof entry.optr_dual_bit_clear !== 'boolean') {
    missing.push('optr_dual_bit_clear(true|false)')
  }
  if (entry.sector_map !== undefined && !['uniform', 'f4_pattern'].includes(entry.sector_map)) {
    missing.push('sector_map(=uniform|f4_pattern)')
  }
  // A stepped map is a rule rather than a table: four sectors of an eighth of
  // the largest, one of half of it, then the largest. The runtime builds it from
  // the smallest sector, so the two numbers have to be the same rule or the map
  // it erases is not the one the part has.
  if (entry.sector_map === 'f4_pattern') {
    const smallest = Number(entry.page ?? 0)
    if (smallest === 0 || Number(entry.sector_max_kb ?? 0) * 1024 !== smallest * 8) {
      missing.push('sector_max_kb(=8*page)')
    }
  }
  if (entry.page_source !== undefined && !['family', 'model'].includes(entry.page_source)) {
    missing.push('page_source(=family|model)')
  }
  // A family whose controller builds the whole control word per part has to
  // carry every position the word is built from: the start bit, the bit the
  // sector number begins at, and the offsets of the block that part presents.
  // A zero there is not something the part has, so it is a missing number
  // rather than a described one.
  if (entry.cr_start_bit !== undefined) {
    for (const field of [
      'cr_start_bit',
      'cr_page_shift',
      'regs_key',
      'regs_status',
      'regs_control',
      'regs_clear',
    ]) {
      if (Number(entry[field] ?? 0) === 0) missing.push(field)
    }
  } else if (
    ['cr_page_shift', 'cr_psize', 'cr_program', 'regs_key', 'regs_status'].some(
      (field) => entry[field] !== undefined,
    )
  ) {
    missing.push('cr_start_bit')
  }
  // A second register block's distance is a word of its own in the mask segment
  // (the record's spare byte keeps the low eight bits), so a family that names
  // one wider than that is still described whole. It also only means something
  // on a part with two banks: with one there is no second block for it to move.
  if (entry.regs_base_dual_offset !== undefined) {
    const offset = Number(entry.regs_base_dual_offset)
    if (!Number.isInteger(offset) || offset <= 0 || offset > 0xffff) {
      missing.push('regs_base_dual_offset(=1..65535)')
    }
    if (Number(entry.banks ?? 1) < 2) missing.push('banks(>=2 with regs_base_dual_offset)')
  }
  return missing
}
const requireFamilies = process.argv.includes('--require-families')

const PROTOCOL_IDS = {
  SPI_EC: 0,
  SPI_DATA_45: 1,
  SPI_NAND: 2,
  SPI_NOR: 3,
  SPI_EEPROM: 4,
  'SPI_F-RAM': 5,
  I2C: 6,
  'I2C_F-RAM': 7,
  I2C_SPD: 8,
  Microwire: 9,
  AVR: 10,
  MCU: 11,
  PARALLEL_NAND: 12,
  SWD: 13,
}

function fail(message) {
  console.error(`[chipdb] ${message}`)
  process.exit(1)
}

function parseArgs(args) {
  const outputIndex = args.indexOf('--output')
  const output = outputIndex >= 0 ? args[outputIndex + 1] : null
  if (!output) fail('missing --output <path>')
  return { output: path.resolve(output), checkOnly: args.includes('--check') }
}

function readManifest() {
  const file = path.join(flashDbRoot, 'manifest.toml')
  if (!fs.existsSync(file)) fail(`manifest not found: ${file}`)
  const document = parseToml(fs.readFileSync(file, 'utf8'))
  const order = document.chipdb?.order
  const sources = document.chipdb?.sources
  if (!Array.isArray(order) || !sources || typeof sources !== 'object') {
    fail(`invalid chiplib manifest: ${file}`)
  }
  return { order, sources }
}

function stringifyTomlValue(value) {
  if (typeof value === 'string') return value
  if (typeof value === 'number') return String(value)
  if (typeof value === 'boolean') return value ? 'true' : 'false'
  return JSON.stringify(value)
}

function collectEntries() {
  const familyIssues = []
  const familyRecords = []
  const { order, sources } = readManifest()
  const entries = []
  const dataChunks = []
  let chips = 0
  const idCounts = new Map()

  for (const tag of order) {
    const protocolId = PROTOCOL_IDS[tag]
    if (protocolId === undefined) fail(`unknown protocol in manifest: ${tag}`)
    const relative = sources[tag]
    if (!relative) fail(`manifest has no source for protocol ${tag}`)
    const file = path.join(flashDbRoot, relative)
    if (!fs.existsSync(file)) fail(`flash database source not found: ${file}`)
    const document = parseToml(fs.readFileSync(file, 'utf8'))
    if (document.protocol !== tag) {
      fail(`${relative}: expected protocol "${tag}", got "${document.protocol}"`)
    }
    const vendors = document.vendors
    if (!vendors || typeof vendors !== 'object') fail(`${relative}: missing [vendors]`)

    for (const vendor of Object.keys(vendors).sort()) {
      const vendorTable = vendors[vendor]
      if (!Array.isArray(vendorTable?.chips)) fail(`${relative}: ${vendor}.chips must be an array`)
      for (const chip of vendorTable.chips) {
        if (!chip || typeof chip !== 'object') fail(`${relative}: invalid chip entry`)
        const model = chip.model
        if (typeof model !== 'string' || model.length === 0) {
          fail(`${relative}: chip entry missing model string`)
        }
        const id = typeof chip.id === 'string' ? chip.id : String(chip.id ?? '')
        const idBuffer = Buffer.alloc(MAX_ID_LEN)
        idBuffer.write(id.slice(0, MAX_ID_LEN), 0, 'utf8')

        const attrKeys = Object.keys(chip)
          .filter((key) => key !== 'model')
          .sort()
        const payload = [`vendor=${vendor}`, `model=${model}`, `protocol=${tag}`]
        for (const key of attrKeys) {
          payload.push(`${key}=${stringifyTomlValue(chip[key])}`)
        }
        const blob = Buffer.from(`${payload.join('\0')}\0`, 'utf8')
        if (blob.length > 0xffff) fail(`${relative}: ${model} attribute blob too large`)

        const dataOffset = dataChunks.reduce((sum, chunk) => sum + chunk.length, 0)
        dataChunks.push(blob)
        entries.push({ id: idBuffer, dataOffset, dataLen: blob.length, protocol: protocolId })
        chips += 1
        if (id) idCounts.set(id, (idCounts.get(id) ?? 0) + 1)
      }
    }
    const families = document.families
    if (families && typeof families === 'object') {
      for (const name of Object.keys(families).sort()) {
        // Only the STM32 family table is held to this shape; the RP2 entries
        // belong to a different subsystem and carry their own description.
        if (!name.startsWith('stm32')) continue
        const entry = families[name] ?? {}
        const missing = familyMissing(entry)
        const record = {
          id: Number(entry.device_id ?? 0)
            .toString(16)
            .toUpperCase(),
          controller: CONTROLLER_CODE[entry.controller] ?? 0xff,
          // The low four bits describe how the part is programmed and how its
          // banks are decided. Bit four records that the family was checked on
          // a part: a report rather than a gate, so an entry that says nothing
          // about it writes a zero and the runtime reports an unverified family
          // instead of refusing it.
          flags:
            (entry.program === 'quadword' ? 1 : 0) |
            ((entry.banks ?? 1) > 1 ? 2 : 0) |
            (entry.banks_runtime ? 4 : 0) |
            (entry.page_source === 'model' ? 8 : 0) |
            (entry.verified_on_hardware === true ? 16 : 0) |
            (entry.cr_start_bit !== undefined ? 32 : 0),
          page: Number(entry.page ?? 0),
          pageDual: Number(entry.page_dual ?? entry.page ?? 0),
          regsBase: Number(entry.regs_base ?? 0),
          regsBaseDualOffset: Number(entry.regs_base_dual_offset ?? 0),
          sizeReg: Number(entry.size_reg ?? 0),
          block: Number(entry.block ?? WIDTH_OF_PROGRAM[entry.program] ?? 0),
          srBsyMask: Number(entry.sr_bsy_mask ?? 0),
          srErrorMask: Number(entry.sr_error_mask ?? 0),
          crPageErase: Number(entry.cr_page_erase ?? 0),
          crMassErase: Number(entry.cr_mass_erase ?? 0),
          optrReg: Number(entry.optr_reg ?? 0),
          optrDualBit: Number(entry.optr_dual_bit ?? 0),
          optrDualBitSmall: Number(entry.optr_dual_bit_small ?? 0),
          optrDualBitClear: entry.optr_dual_bit_clear === true,
          dualAboveKb: Number(entry.dual_above_kb ?? 0),
          crBker: Number(entry.cr_bker ?? 0),
          maxFlashKb: Number(entry.max_flash_kb ?? 0),
          sectorUniform: entry.sector_map !== 'f4_pattern',
          // A family whose controller computes the whole control word says so
          // with the positions the word is built from; the record's flags byte
          // carries the claim, and the numbers travel in the mask segment.
          controlEncoded: entry.cr_start_bit !== undefined,
          crStartBit: Number(entry.cr_start_bit ?? 0),
          crPageShift: Number(entry.cr_page_shift ?? 0),
          crCompletionBit: Number(entry.cr_completion_bit ?? 0),
          crPsize: Number(entry.cr_psize ?? 0),
          crProgram: Number(entry.cr_program ?? 0),
          regsKey: Number(entry.regs_key ?? 0),
          regsStatus: Number(entry.regs_status ?? 0),
          regsControl: Number(entry.regs_control ?? 0),
          regsClear: Number(entry.regs_clear ?? 0),
        }
        if (missing.length === 0) familyRecords.push(record)
        if (missing.length > 0) {
          familyIssues.push(`${relative} [families.${name}] missing ${missing.join(', ')}`)
        }
      }
    }
    console.log(`[chipdb] ${tag} <- ${relative}`)
  }

  let duplicateIds = 0
  for (const count of idCounts.values()) if (count > 1) duplicateIds += 1
  console.log(
    `[chipdb] collected ${chips} chips, ${idCounts.size} unique ids, ${duplicateIds} ids with multiple models`,
  )
  if (familyIssues.length > 0) {
    for (const issue of familyIssues.slice(0, 8)) {
      console.log(`[chipdb] family incomplete: ${issue}`)
    }
    if (familyIssues.length > 8) {
      console.log(`[chipdb] family incomplete: ... ${familyIssues.length - 8} more`)
    }
    if (requireFamilies) {
      fail(`${familyIssues.length} family entries are incomplete; the first is: ${familyIssues[0]}`)
    }
  }
  return { entries, dataChunks, chips, families: familyRecords }
}

// Family parameters are appended after the chip data and located by a footer,
// so their presence moves no offset that already existed. A reader that stops at
// the end of the chip data never looks there.
const FAMILY_MAGIC = 0x4c4d4146
const FAMILY_ENTRY_SIZE = 40
const FOOTER_SIZE = 12
// A family says how wide one programming step is; the record carries it as a
// byte count. A halfword step is two bytes by definition, so a family that names
// its step does not have to repeat the number.
const WIDTH_OF_PROGRAM = { halfword: 2, word: 4, quadword: 16, block: 0 }

const CONTROLLER_CODE = { f1: 0, f2: 1, lx: 2, l4: 3, h7: 4 }

// The controller masks travel in a segment of their own, written just in front
// of the family table. Keeping them out of the record leaves the 40-byte record
// -- and every offset inside it -- as it was, and it leaves the table next to
// its own footer, where a reader that knows nothing about the segment still
// finds it. A file written before the segment existed has none of it, which the
// runtime reads as "no family described" rather than as an error. The segment's
// own version says which layout it holds: the second one adds the option
// register, the bits that select the two-bank arrangement and the control bit
// that names the second bank, and does not move any offset it already had.
const MASK_MAGIC = 0x4b534d46
const MASK_VERSION = 4
const MASK_ENTRY_SIZE = 52
const MASK_FOOTER_SIZE = 16

function encodeFamilies(families) {
  if (families.length === 0) return Buffer.alloc(0)
  const records = Buffer.alloc(families.length * FAMILY_ENTRY_SIZE)
  const masks = Buffer.alloc(families.length * MASK_ENTRY_SIZE)
  families.forEach((family, index) => {
    const at = index * FAMILY_ENTRY_SIZE
    Buffer.from(String(family.id).slice(0, MAX_ID_LEN), 'utf8').copy(records, at, 0, MAX_ID_LEN)
    records.writeUInt8(family.controller ?? 0xff, at + 16)
    records.writeUInt8(family.flags ?? 0, at + 17)
    // The record's spare byte: zero says one erase unit covers the whole part,
    // one says the erase unit is a stepped sector map.
    records.writeUInt8(family.sectorUniform === false ? 1 : 0, at + 18)
    records.writeUInt32LE((family.page ?? 0) >>> 0, at + 20)
    records.writeUInt32LE((family.pageDual ?? 0) >>> 0, at + 24)
    records.writeUInt32LE((family.regsBase ?? 0) >>> 0, at + 28)
    records.writeUInt32LE((family.sizeReg ?? 0) >>> 0, at + 32)
    records.writeUInt16LE((family.block ?? 0) >>> 0, at + 36)
    // The record's other spare byte: how far the second bank's register block
    // sits above the first one's, zero for a part whose banks share a block.
    records.writeUInt8((family.regsBaseDualOffset ?? 0) & 0xff, at + 19)
    const maskAt = index * MASK_ENTRY_SIZE
    masks.writeUInt32LE((family.srBsyMask ?? 0) >>> 0, maskAt)
    masks.writeUInt32LE((family.srErrorMask ?? 0) >>> 0, maskAt + 4)
    masks.writeUInt32LE((family.crPageErase ?? 0) >>> 0, maskAt + 8)
    masks.writeUInt32LE((family.crMassErase ?? 0) >>> 0, maskAt + 12)
    masks.writeUInt32LE((family.optrReg ?? 0) >>> 0, maskAt + 16)
    masks.writeUInt32LE(
      ((family.optrDualBit ?? 0) | ((family.optrDualBitSmall ?? 0) << 8)) >>> 0,
      maskAt + 20,
    )
    masks.writeUInt32LE((family.crBker ?? 0) >>> 0, maskAt + 24)
    masks.writeUInt32LE(
      ((family.maxFlashKb ?? 0) & 0xffff) |
        (family.optrDualBitClear ? 1 << 16 : 0) |
        ((family.dualAboveKb ?? 0) << 17),
      maskAt + 28,
    )
    // How the part builds the control word, for a family whose controller
    // computes it rather than exposing fixed bits: three bit positions in one
    // word, the parallelism field and the programming word in one each, and the
    // four offsets of the block the part presents in the last one. A family
    // that describes none of it writes zeroes, which the runtime reads as no
    // description rather than as a start bit at position zero.
    masks.writeUInt32LE(
      ((family.crStartBit ?? 0) & 0xff) |
        (((family.crPageShift ?? 0) & 0xff) << 8) |
        (((family.crCompletionBit ?? 0) & 0xff) << 16),
      maskAt + 32,
    )
    masks.writeUInt32LE((family.crPsize ?? 0) >>> 0, maskAt + 36)
    masks.writeUInt32LE((family.crProgram ?? 0) >>> 0, maskAt + 40)
    masks.writeUInt32LE(
      (((family.regsKey ?? 0) & 0xff) |
        ((family.regsStatus ?? 0) << 8) |
        ((family.regsControl ?? 0) << 16) |
        ((family.regsClear ?? 0) << 24)) >>>
        0,
      maskAt + 44,
    )
    // The second bank's distance travels whole: the record's spare byte holds
    // the low eight bits, which is not enough for a block that sits 0x100 above
    // the first one.
    masks.writeUInt32LE((family.regsBaseDualOffset ?? 0) >>> 0, maskAt + 48)
  })
  const maskFooter = Buffer.alloc(MASK_FOOTER_SIZE)
  maskFooter.writeUInt32LE(MASK_MAGIC, 0)
  maskFooter.writeUInt32LE(masks.length, 4)
  maskFooter.writeUInt32LE(families.length, 8)
  maskFooter.writeUInt32LE(MASK_VERSION, 12)
  const footer = Buffer.alloc(FOOTER_SIZE)
  footer.writeUInt32LE(FAMILY_MAGIC, 0)
  footer.writeUInt32LE(records.length, 4)
  footer.writeUInt32LE(families.length, 8)
  return Buffer.concat([masks, maskFooter, records, footer])
}

function encodeBin({ entries, dataChunks, families = [] }) {
  entries.sort((a, b) => Buffer.compare(a.id, b.id))
  const data = Buffer.concat(dataChunks)
  const dataOffset = HEADER_SIZE + entries.length * INDEX_ENTRY_SIZE
  const plain = Buffer.alloc(dataOffset + data.length)

  plain.writeUInt32LE(MAGIC, 0)
  plain.writeUInt32LE(VERSION, 4)
  plain.writeUInt32LE(entries.length, 8)
  plain.writeUInt32LE(dataOffset, 12)
  plain.writeUInt16LE(INDEX_ENTRY_SIZE, 16)
  plain.writeUInt16LE(0, 18)

  entries.forEach((entry, index) => {
    const offset = HEADER_SIZE + index * INDEX_ENTRY_SIZE
    entry.id.copy(plain, offset, 0, MAX_ID_LEN)
    plain.writeUInt32LE(entry.dataOffset, offset + MAX_ID_LEN)
    plain.writeUInt16LE(entry.dataLen, offset + MAX_ID_LEN + 4)
    plain.writeUInt16LE(entry.protocol, offset + MAX_ID_LEN + 6)
  })
  data.copy(plain, dataOffset)
  return Buffer.concat([plain, encodeFamilies(families)])
}

function obfuscate(data) {
  const output = Buffer.alloc(data.length)
  for (let i = 0; i < data.length; i += 1) {
    const mask = ((1 << (i & 3)) ^ (1 << (i % 7)) ^ (1 << ((i % 13) + 4))) & 0xff
    const value = (data[i] ^ mask) & 0xff
    const rotate = i % 8
    output[i] = rotate === 0 ? value : ((value << rotate) | (value >> (8 - rotate))) & 0xff
  }
  return output
}

const { output, checkOnly } = parseArgs(process.argv.slice(2))
const collected = collectEntries()
const plain = encodeBin(collected)
const sealed = obfuscate(plain)

if (checkOnly) {
  console.log(`[chipdb] format check passed for ${collected.chips} chips`)
} else {
  fs.mkdirSync(path.dirname(output), { recursive: true })
  fs.writeFileSync(output, sealed)
  console.log(`[chipdb] wrote ${output} (${sealed.length} bytes)`)
}
