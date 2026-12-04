use serde::Serialize;
use std::collections::HashMap;
use std::fs;
use std::mem::size_of;

const MAGIC: u32 = 0x50494843;
const MAX_ID_LEN: usize = 16;
/// Marks the family table that follows the chip data.
const FAMILY_MAGIC: u32 = 0x4c4d_4146;
/// Fixed size of one family record.
const FAMILY_ENTRY_SIZE: usize = 40;
/// Magic, byte length and count.
const FOOTER_SIZE: usize = 12;
/// Marks the controller mask segment that sits in front of the family table.
const MASK_MAGIC: u32 = 0x4b53_4d46;
/// The only layout of that segment this reader understands.
///
/// A file written for an earlier layout carries none of the option-register
/// numbers below, so it reads as no family table at all rather than as a table
/// whose bank arrangement is unknown. The third layout adds the family's largest
/// capacity, the rule that some parts are two-bank whatever their option word
/// says, and the polarity of the option bit, in the word the second layout kept
/// free; no offset moved, and a file without them reads as no table rather than
/// as one whose capacities are zero.
const MASK_VERSION: u32 = 4;
/// Twelve words per family: busy, error, page erase, mass erase, the address of
/// the option register, the two bits that select the two-bank arrangement, the
/// control bit that names the second bank, one word holding the family's
/// largest capacity and the rule that reads the option word, the three bit
/// positions that describe how the family's part builds its control word, the
/// parallelism field and the control word for programming, and the four offsets
/// of the block the family's part presents.
const MASK_ENTRY_SIZE: usize = 52;
/// Magic, byte length, count and the segment's own version.
const MASK_FOOTER_SIZE: usize = 16;

/// Bit of [`FamilyRecord::flags`] that records the family was checked on a part.
///
/// The byte carries the programming width, the bank count, the rule that reads
/// the bank count from the part and the rule that reads the erase unit from the
/// part in its low four bits. The fifth was free, so the claim travels there: no
/// offset moved, and a record written before the claim read a zero, which is the
/// answer for a family nobody has checked rather than a second kind of gap.
pub const FLAG_VERIFIED_ON_HARDWARE: u8 = 0b0001_0000;

/// Bit of [`FamilyRecord::flags`] that says the family describes its own control
/// word.
///
/// The controller that computes a word per part (`4`) cannot be driven through
/// fixed bits, and the word's shape differs between its parts, so a family of
/// that controller carries the positions in the mask segment. The bit is what
/// says the numbers there are a description rather than a row of zeroes: a
/// family whose controller exposes fixed bits leaves it clear, and the segment's
/// words for it read as nothing described.
pub const FLAG_CONTROL_ENCODED: u8 = 0b0010_0000;

/// One family's flash controller parameters, as the library carries them.
///
/// The values travel with the library so the driver does not have to know which
/// family a part belongs to: `controller` selects the mechanism and the numbers
/// fill it in. The four masks are the parts of that description that vary
/// between families sharing a controller, so they are carried per family too.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FamilyRecord {
    pub device_id: String,
    pub controller: u8,
    /// The programming width, the bank rules and the verification claim, one
    /// bit each. See [`FLAG_VERIFIED_ON_HARDWARE`].
    pub flags: u8,
    pub page: u32,
    pub page_dual: u32,
    pub regs_base: u32,
    /// Bytes added to `regs_base` to reach the second bank's register block.
    ///
    /// Zero for a family whose banks share one block, which is every family
    /// that names its second bank with a control bit. A part whose banks have a
    /// block each carries the distance between the two here, and the operation
    /// path refuses an address in the second bank of a family that names
    /// neither.
    pub regs_base_dual_offset: u32,
    pub size_reg: u32,
    pub block: u16,
    /// Status bits that are set while the controller is working.
    pub sr_bsy_mask: u32,
    /// Status bits that mean an operation failed.
    pub sr_error_mask: u32,
    /// Control bits that select a page or sector erase.
    pub cr_page_erase: u32,
    /// Control bits that select a whole-chip erase.
    pub cr_mass_erase: u32,
    /// Address of the register that holds the part's stored option word.
    ///
    /// Zero for a family that carries no such option, which is every family
    /// whose bank count is a fixed property of the part.
    pub optr_reg: u32,
    /// Bit in that word that selects the two-bank arrangement when the part is
    /// at the family's largest flash capacity.
    ///
    /// Zero for a family that has no such choice.
    pub optr_dual_bit: u8,
    /// Bit that selects the arrangement on the smaller capacities, zero when one
    /// bit decides at every capacity.
    pub optr_dual_bit_small: u8,
    /// Control bit that names the second bank, zero when the family has no such
    /// bit described.
    pub cr_bker: u32,
    /// Largest capacity the family has, in KiB.
    ///
    /// Zero for a family whose record predates the field. A family that reads
    /// its capacity from the part needs it: a register value above the family's
    /// largest part is not a capacity, and a part at that value selects its bank
    /// arrangement with the family's top-part rule.
    pub max_flash_kb: u32,
    /// Whether the option bit selects the two-bank arrangement by reading clear.
    pub optr_dual_bit_clear: bool,
    /// Capacity above which the part is always in the two-bank arrangement, in
    /// KiB, zero when the family has no such rule.
    pub dual_above_kb: u32,
    /// Whether one erase unit covers the whole part at one size.
    ///
    /// False for a family whose erase unit is a stepped sector map: `page` is
    /// the smallest sector there, not the unit the address is divided by.
    pub sector_uniform: bool,
    /// Whether the numbers below describe the family's control word.
    ///
    /// True for a family whose controller computes the whole word per part,
    /// which is the controller the driver cannot express with fixed bits. False
    /// is the answer for every family whose controller exposes them, and for
    /// every record written before the description existed.
    pub control_encoded: bool,
    /// Bit position that starts an operation in the family's control word.
    pub cr_start_bit: u8,
    /// Bit position the sector number starts at in that word.
    pub cr_page_shift: u8,
    /// Status bit that reports a finished operation, zero where the block
    /// reports it by clearing a busy flag.
    pub cr_completion_bit: u8,
    /// Parallelism bits the word carries, zero where the encoding drops them.
    pub cr_psize: u32,
    /// The whole control word that selects programming.
    pub cr_program: u32,
    /// Offset of the family's key register from its register base.
    pub regs_key: u8,
    /// Offset of the status register the wait reads.
    pub regs_status: u8,
    /// Offset of the control register the erase writes.
    pub regs_control: u8,
    /// Offset of the register the latched flags are written back to.
    pub regs_clear: u8,
}

impl FamilyRecord {
    /// Whether one programming step is a quad word rather than a halfword.
    pub fn quad_word(&self) -> bool {
        self.flags & 0b0001 != 0
    }

    /// Whether the part can present two banks.
    pub fn two_banks(&self) -> bool {
        self.flags & 0b0010 != 0
    }

    /// Whether the bank count is answered by the part at run time.
    pub fn banks_at_run_time(&self) -> bool {
        self.flags & 0b0100 != 0
    }

    /// Whether the family has been checked on a part.
    ///
    /// A report rather than a gate: routing, the erase and the program path act
    /// on the same numbers whichever way this answers. False also covers every
    /// record written before the claim was carried, because none of them
    /// recorded a check.
    pub fn verified_on_hardware(&self) -> bool {
        self.flags & FLAG_VERIFIED_ON_HARDWARE != 0
    }

    /// Fields a flash operation needs but this record does not carry.
    ///
    /// An entry can be present and still be unusable: a value of zero means the
    /// build did not have it, which is why routing must ask this rather than
    /// whether the record exists. Two zeroes are descriptions rather than
    /// gaps, and are named below.
    pub fn missing_fields(&self) -> Vec<&'static str> {
        let mut missing = Vec::new();
        if self.regs_base == 0 {
            missing.push("regs_base");
        }
        if self.size_reg == 0 {
            missing.push("size_reg");
        }
        // A family whose erase unit comes from the part's own entry carries no
        // page of its own: the part knows it, so the family not knowing it is
        // the description rather than a hole in one.
        if self.page == 0 && !self.page_per_model() {
            missing.push("page");
        }
        if self.block == 0 {
            missing.push("block");
        }
        if self.controller == 0xff {
            missing.push("controller");
        }
        // No busy mask means the wait watches the completion flag instead of a
        // busy bit, which is how the controller this driver was written for
        // reports its work.
        if self.sr_error_mask == 0 {
            missing.push("sr_error_mask");
        }
        if self.cr_page_erase == 0 {
            missing.push("cr_page_erase");
        }
        if self.cr_mass_erase == 0 {
            missing.push("cr_mass_erase");
        }
        // A family whose erase unit changes with the bank arrangement has to say
        // which bit selects it: without that the page size is a guess, and the
        // erase of a two-bank part would take the single-bank unit.
        if self.page != self.page_dual && self.optr_dual_bit == 0 {
            missing.push("optr_dual_bit");
        }
        // The bit is worth nothing without the register it lives in.
        if self.optr_dual_bit != 0 && self.optr_reg == 0 {
            missing.push("optr_reg");
        }
        // Same reason as the option bit: the page number restarts in the second
        // bank, so an erase that does not name the bank erases the same page in
        // the first one instead.
        if self.optr_dual_bit != 0 && self.cr_bker == 0 {
            missing.push("cr_bker");
        }
        // The erase reads the part's capacity and compares it with the family's
        // largest part, so both the register it is read from and the value it is
        // compared against have to travel with the option bit.
        if self.optr_dual_bit != 0 && self.size_reg == 0 {
            missing.push("size_reg");
        }
        if self.optr_dual_bit != 0 && self.max_flash_kb == 0 {
            missing.push("max_flash_kb");
        }
        // A family that says it describes its own control word has to carry the
        // positions that make one. Each of them is a number the word is built
        // from, and a zero there is not a bit the part has: a start bit at
        // position zero, a sector number at position zero and a register at the
        // block's base are not descriptions of anything this driver can drive.
        if self.control_encoded {
            if self.cr_start_bit == 0 {
                missing.push("cr_start_bit");
            }
            if self.cr_page_shift == 0 {
                missing.push("cr_page_shift");
            }
            if self.regs_key == 0 {
                missing.push("regs_key");
            }
            if self.regs_status == 0 {
                missing.push("regs_status");
            }
            if self.regs_control == 0 {
                missing.push("regs_control");
            }
            if self.regs_clear == 0 {
                missing.push("regs_clear");
            }
        }
        missing
    }

    /// Whether this record describes enough to act on.
    pub fn is_complete(&self) -> bool {
        self.missing_fields().is_empty()
    }

    /// Whether the erase unit comes from the part's own entry.
    pub fn page_per_model(&self) -> bool {
        self.flags & 0b1000 != 0
    }
}

/// Find the family that matches a device id, comparing with leading zeros
/// trimmed on both sides.
///
/// A caller that gets `None` has no description to work from and must refuse the
/// part rather than fall back to a plausible default.
pub fn find_family<'a>(families: &'a [FamilyRecord], device_id: &str) -> Option<&'a FamilyRecord> {
    let wanted = device_id.trim_start_matches("0x").trim_start_matches('0');
    families.iter().find(|family| {
        let id = family.device_id.trim_start_matches('0');
        !family.device_id.is_empty()
            && id.eq_ignore_ascii_case(if wanted.is_empty() { "0" } else { wanted })
    })
}

/// Read the family table that follows the chip data.
///
/// A library without one is not an error: that is what every older build
/// produces, and a caller then has no family to route with. The same holds for a
/// table whose controller masks are absent: that build described where a
/// family's registers are but not how its controller reports and starts an
/// operation, and a record that cannot do either is not worth handing out.
fn parse_families(file: &[u8]) -> Vec<FamilyRecord> {
    if file.len() < FOOTER_SIZE {
        return Vec::new();
    }
    let footer = &file[file.len() - FOOTER_SIZE..];
    let magic = u32::from_le_bytes([footer[0], footer[1], footer[2], footer[3]]);
    if magic != FAMILY_MAGIC {
        return Vec::new();
    }
    let bytes = u32::from_le_bytes([footer[4], footer[5], footer[6], footer[7]]) as usize;
    let count = u32::from_le_bytes([footer[8], footer[9], footer[10], footer[11]]) as usize;
    if count == 0 || bytes != count * FAMILY_ENTRY_SIZE || file.len() < FOOTER_SIZE + bytes {
        return Vec::new();
    }
    let start = file.len() - FOOTER_SIZE - bytes;
    let Some(masks) = parse_family_masks(file, start, count) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(count);
    for (index, mask) in masks.iter().enumerate() {
        let at = start + index * FAMILY_ENTRY_SIZE;
        let raw_id = &file[at..at + MAX_ID_LEN];
        let end = raw_id.iter().position(|&b| b == 0).unwrap_or(MAX_ID_LEN);
        let word = |offset: usize| {
            u32::from_le_bytes([
                file[at + offset],
                file[at + offset + 1],
                file[at + offset + 2],
                file[at + offset + 3],
            ])
        };
        let [sr_bsy_mask, sr_error_mask, cr_page_erase, cr_mass_erase, optr_reg, bits, cr_bker, option_rule, encoding, cr_psize, cr_program, offsets, dual_offset] =
            *mask;
        out.push(FamilyRecord {
            device_id: String::from_utf8_lossy(&raw_id[..end]).into_owned(),
            controller: file[at + 16],
            flags: file[at + 17],
            page: word(20),
            page_dual: word(24),
            regs_base: word(28),
            // The full distance travels in the mask segment: the record's
            // spare byte keeps the low eight bits, where it has always been,
            // and a part whose second block sits further above the first one
            // than that can still describe it.
            regs_base_dual_offset: dual_offset,
            size_reg: word(32),
            block: u16::from_le_bytes([file[at + 36], file[at + 37]]),
            sr_bsy_mask,
            sr_error_mask,
            cr_page_erase,
            cr_mass_erase,
            optr_reg,
            optr_dual_bit: bits as u8,
            optr_dual_bit_small: (bits >> 8) as u8,
            cr_bker,
            max_flash_kb: option_rule & 0xFFFF,
            optr_dual_bit_clear: option_rule & (1 << 16) != 0,
            dual_above_kb: option_rule >> 17,
            // Byte 18 is the record's own spare slot; the code is 0 for one
            // erase unit and 1 for the stepped sector map.
            sector_uniform: file[at + 18] == 0,
            control_encoded: file[at + 17] & FLAG_CONTROL_ENCODED != 0,
            cr_start_bit: encoding as u8,
            cr_page_shift: (encoding >> 8) as u8,
            cr_completion_bit: (encoding >> 16) as u8,
            cr_psize,
            cr_program,
            regs_key: offsets as u8,
            regs_status: (offsets >> 8) as u8,
            regs_control: (offsets >> 16) as u8,
            regs_clear: (offsets >> 24) as u8,
        });
    }
    out
}

/// Read the controller mask segment, one entry per family record.
///
/// The segment is written just in front of the table, so a file compiled before
/// it existed has nothing there and this returns `None`. The entry count and the
/// segment version both have to match what this reader expects: a segment that
/// disagrees with the table it precedes describes some other table.
fn parse_family_masks(file: &[u8], table_start: usize, count: usize) -> Option<Vec<[u32; 13]>> {
    let footer_at = table_start.checked_sub(MASK_FOOTER_SIZE)?;
    let footer = &file[footer_at..table_start];
    let word = |offset: usize| {
        u32::from_le_bytes([
            footer[offset],
            footer[offset + 1],
            footer[offset + 2],
            footer[offset + 3],
        ])
    };
    if word(0) != MASK_MAGIC || word(12) != MASK_VERSION {
        return None;
    }
    let bytes = word(4) as usize;
    let entries = word(8) as usize;
    if entries != count || bytes != count.checked_mul(MASK_ENTRY_SIZE)? {
        return None;
    }
    let start = footer_at.checked_sub(bytes)?;
    let mut out = Vec::with_capacity(count);
    for index in 0..count {
        let at = start + index * MASK_ENTRY_SIZE;
        let word = |offset: usize| {
            u32::from_le_bytes([
                file[at + offset],
                file[at + offset + 1],
                file[at + offset + 2],
                file[at + offset + 3],
            ])
        };
        out.push([
            word(0),
            word(4),
            word(8),
            word(12),
            word(16),
            word(20),
            word(24),
            word(28),
            word(32),
            word(36),
            word(40),
            word(44),
            word(48),
        ]);
    }
    Some(out)
}

fn obf_rol(value: u8, r: usize) -> u8 {
    let r = r % 8;
    let v = value as u16;
    (((v << r) | (v >> (8 - r))) & 0xFF) as u8
}

fn obf_ror(value: u8, r: usize) -> u8 {
    let r = r % 8;
    let v = value as u16;
    (((v >> r) | (v << (8 - r))) & 0xFF) as u8
}

fn obf_mask(i: usize) -> u8 {
    let mask = (1u32 << (i & 3)) ^ (1u32 << (i % 7)) ^ (1u32 << ((i % 13) + 4));
    (mask & 0xFF) as u8
}

fn obfuscate(data: &[u8]) -> Vec<u8> {
    data.iter()
        .enumerate()
        .map(|(i, &byte)| obf_rol(byte ^ obf_mask(i), i % 8))
        .collect()
}

fn deobfuscate(data: &[u8]) -> Vec<u8> {
    data.iter()
        .enumerate()
        .map(|(i, &byte)| obf_ror(byte, i % 8) ^ obf_mask(i))
        .collect()
}

#[repr(C)]
struct Header {
    magic: u32,
    version: u32,
    chip_count: u32,
    data_offset: u32,
    index_entry_size: u16,
    padding: u16,
}

#[repr(C)]
#[derive(Clone)]
struct IndexEntry {
    id: [u8; MAX_ID_LEN],
    data_offset: u32,
    data_len: u16,
    protocol: u16,
}

pub struct Chiplib {
    entries: Vec<IndexEntry>,
    data: Vec<u8>,
    version: u32,
    /// Family parameters that followed the chip data, if the build wrote any.
    families: Vec<FamilyRecord>,
}

#[derive(Serialize, Clone, Copy)]
pub struct ImportStats {
    pub dat_records: usize,
    pub matched_by_id: usize,
    pub matched_by_name: usize,
    pub entries_updated: usize,
}

#[derive(Clone)]
pub struct ChipInfo {
    pub id: String,
    pub vendor: String,
    pub model: String,
    pub protocol: String,
    pub size: u64,
    pub page: u32,
    /// Raw attribute bag from the data section. Self-describing key=value
    /// records keep the bin format forward compatible when new fields
    /// (sector, block, addr4bit, vcc, spare, besize, planes, timing, ...)
    /// are added later.
    pub attrs: HashMap<String, String>,
}

impl ChipInfo {
    #[allow(dead_code)] // used by the chip database importer / UI layers
    pub fn attr(&self, key: &str) -> Option<&str> {
        self.attrs.get(key).map(|s| s.as_str())
    }

    pub fn attr_u32(&self, key: &str) -> Option<u32> {
        self.attrs.get(key).and_then(|v| v.parse().ok())
    }

    #[allow(dead_code)] // used by the chip database importer / UI layers
    pub fn attr_u64(&self, key: &str) -> Option<u64> {
        self.attrs.get(key).and_then(|v| v.parse().ok())
    }
}

impl Chiplib {
    pub fn load_auto(xml_path: &str, bin_path: &str) -> Result<Self, String> {
        if let Ok(lib) = Self::load_bin(bin_path) {
            return Ok(lib);
        }
        let lib = Self::load_xml(xml_path)?;
        let _ = lib.save_bin(bin_path);
        Ok(lib)
    }

    pub fn convert_xml_to_bin(xml_path: &str, bin_path: &str) -> Result<(), String> {
        let lib = Self::load_xml(xml_path)?;
        lib.save_bin(bin_path)
    }

    /// Enrich the library from IMSProg.Dat (68 bytes per record, EZP format).
    ///
    /// Matching order:
    /// 1. exact JEDEC ID (`%02X%02X%02X` of Dat bytes 0x32/0x31/0x30);
    /// 2. normalized model name (+ manufacturer when available).
    ///
    /// Fields are only filled when missing in chiplib.bin, so manual values
    /// already present are never overwritten. Added keys: `sector`, `block`,
    /// `addr4bit` (low nibble: 4B addressing, high nibble: algorithm),
    /// `timing`, `vcc`.
    pub fn import_imsprog_dat(&mut self, dat_path: &str) -> Result<ImportStats, String> {
        const REC_LEN: usize = 68;

        #[derive(Clone)]
        struct DatChip {
            id: String,
            model: String,
            manufacturer: String,
            sector: u32,
            block: u32,
            algorithm: u8,
            addr4bit: u8,
            timing: u16,
            vcc: Option<String>,
        }

        fn norm(s: &str) -> String {
            s.chars()
                .filter(|c| c.is_alphanumeric())
                .flat_map(char::to_lowercase)
                .collect()
        }

        let bytes = fs::read(dat_path).map_err(|e| e.to_string())?;
        let mut dat_chips: Vec<DatChip> = Vec::new();
        let mut pos = 0usize;
        while pos + REC_LEN <= bytes.len() {
            let rec = &bytes[pos..pos + REC_LEN];
            pos += REC_LEN;
            if rec[1] == 0 {
                break; // end record
            }

            let text_end = rec[..0x30].iter().position(|&b| b == 0).unwrap_or(0x30);
            let text = String::from_utf8_lossy(&rec[..text_end]);
            let mut fields = text.split(',');
            let _chip_type_txt = fields.next().unwrap_or("");
            let manufacturer = fields.next().unwrap_or("").trim().to_string();
            let model = fields.next().unwrap_or("").trim().to_string();
            if model.is_empty() {
                continue;
            }

            let man = rec[0x32];
            let dev = rec[0x31];
            let cap = rec[0x30];
            let id = if man == 0 && dev == 0 && cap == 0 {
                String::new()
            } else {
                format!("{:02X}{:02X}{:02X}", man, dev, cap)
            };

            let sector = rec[0x38] as u32 | ((rec[0x39] as u32) << 8);
            let algorithm = rec[0x3B];
            let addr4bit = rec[0x3E];
            let timing = rec[0x3C] as u16 | ((rec[0x3D] as u16) << 8);
            let block = (rec[0x3F] as u32) * 256 * 1024 + (rec[0x40] as u32) * 1024;
            let vcc = match rec[0x43] {
                0x00 => Some("3.3".to_string()),
                0x01 => Some("1.8".to_string()),
                0x02 => Some("5.0".to_string()),
                0x03 => Some("2.5".to_string()),
                _ => None,
            };

            dat_chips.push(DatChip {
                id,
                model,
                manufacturer,
                sector,
                block,
                algorithm,
                addr4bit,
                timing,
                vcc,
            });
        }

        let mut by_id: HashMap<String, DatChip> = HashMap::new();
        let mut by_model: HashMap<String, Vec<DatChip>> = HashMap::new();
        let mut matched_by_id = 0usize;
        for chip in &dat_chips {
            if !chip.id.is_empty() {
                by_id.entry(chip.id.clone()).or_insert_with(|| chip.clone());
            }
            let key = format!("{}|{}", norm(&chip.manufacturer), norm(&chip.model));
            by_model.entry(key).or_default().push(chip.clone());
        }

        let mut updated = 0usize;
        let mut matched_by_name = 0usize;

        for entry in &mut self.entries {
            let mut id_str = String::new();
            for &b in &entry.id {
                if b == 0 {
                    break;
                }
                id_str.push(b as char);
            }
            // A damaged index entry addresses no payload. Skipping it leaves
            // the chip un-enriched instead of aborting the whole import with a
            // panic; `load_bin` already refuses files where this can happen.
            let Some(data_slice) = Self::entry_slice(&self.data, entry) else {
                continue;
            };
            let attrs = Self::parse_data_attrs(data_slice);
            let model = attrs.get("model").cloned().unwrap_or_default();
            let vendor = attrs.get("vendor").cloned().unwrap_or_default();

            let candidate = if !id_str.is_empty() {
                if let Some(chip) = by_id.get(&id_str) {
                    matched_by_id += 1;
                    Some(chip.clone())
                } else {
                    None
                }
            } else {
                None
            };

            let candidate = candidate.or_else(|| {
                let key = format!("{}|{}", norm(&vendor), norm(&model));
                if let Some(list) = by_model.get(&key) {
                    if let Some(chip) = list.first() {
                        matched_by_name += 1;
                        return Some(chip.clone());
                    }
                }
                None
            });

            let Some(chip) = candidate else {
                continue;
            };

            let mut attrs = attrs;
            let mut changed = false;
            if chip.sector > 0 && !attrs.contains_key("sector") {
                attrs.insert("sector".into(), chip.sector.to_string());
                changed = true;
            }
            if chip.block > 0 && !attrs.contains_key("block") {
                attrs.insert("block".into(), chip.block.to_string());
                changed = true;
            }
            if !attrs.contains_key("algorithm") {
                attrs.insert("algorithm".into(), chip.algorithm.to_string());
                changed = true;
            }
            if !attrs.contains_key("addr4bit") {
                attrs.insert("addr4bit".into(), chip.addr4bit.to_string());
                changed = true;
            }
            if chip.timing > 0 && !attrs.contains_key("timing") {
                attrs.insert("timing".into(), chip.timing.to_string());
                changed = true;
            }
            if !attrs.contains_key("vcc") {
                if let Some(vcc) = &chip.vcc {
                    attrs.insert("vcc".into(), vcc.clone());
                    changed = true;
                }
            }

            if !changed {
                continue;
            }

            // Canonical serialization: vendor/model/protocol first, then the
            // remaining keys in sorted order. Trailing NUL matches the binary
            // writer in save_bin().
            let mut parts: Vec<String> = Vec::with_capacity(attrs.len());
            for key in ["vendor", "model", "protocol"] {
                if let Some(value) = attrs.get(key) {
                    parts.push(format!("{}={}", key, value));
                }
            }
            let mut rest: Vec<&String> = attrs
                .keys()
                .filter(|k| !["vendor", "model", "protocol"].contains(&k.as_str()))
                .collect();
            rest.sort();
            for key in rest {
                if let Some(value) = attrs.get(key) {
                    parts.push(format!("{}={}", key, value));
                }
            }
            let mut blob = parts.join("\0").into_bytes();
            blob.push(0);

            entry.data_offset = self.data.len() as u32;
            entry.data_len = blob.len() as u16;
            self.data.extend_from_slice(&blob);
            updated += 1;
        }

        self.version = 20260101;
        Ok(ImportStats {
            dat_records: dat_chips.len(),
            matched_by_id,
            matched_by_name,
            entries_updated: updated,
        })
    }

    pub fn find_by_id(&self, id_str: &str) -> Option<ChipInfo> {
        let mut key = [0u8; MAX_ID_LEN];
        let src = id_str.as_bytes();
        let len = src.len().min(MAX_ID_LEN);
        key[..len].copy_from_slice(&src[..len]);
        self.entries
            .binary_search_by(|e| e.id.cmp(&key))
            .ok()
            .and_then(|idx| {
                let entry = &self.entries[idx];
                // A damaged index entry addresses no data; report the chip as
                // absent instead of panicking on the slice.
                let data_slice = self.entry_data(entry)?;
                let attrs = Self::parse_data_attrs(data_slice);
                let vendor = attrs.get("vendor").cloned().unwrap_or_default();
                let model = attrs.get("model").cloned().unwrap_or_default();
                let protocol = attrs.get("protocol").cloned().unwrap_or_default();
                let size = attrs.get("size").and_then(|v| v.parse().ok()).unwrap_or(0);
                let page = attrs.get("page").and_then(|v| v.parse().ok()).unwrap_or(0);
                Some(ChipInfo {
                    id: id_str.to_string(),
                    vendor,
                    model,
                    protocol,
                    size,
                    page,
                    attrs,
                })
            })
    }

    /// Every chip that shares one identification string.
    ///
    /// Entries are ordered by id, so everything carrying the same id sits
    /// together. One is found by binary search and the neighbouring equal ids
    /// are collected around it.
    ///
    /// This is what a debug-port identification needs: a device id names a
    /// density class rather than a single part, and the caller has to offer the
    /// choice.
    /// The family parameters for a device id, when the library carries them.
    ///
    /// A caller that gets `None` has no description to work from and must refuse
    /// the part rather than fall back to a plausible default.
    pub fn family_for(&self, device_id: &str) -> Option<&FamilyRecord> {
        find_family(&self.families, device_id)
    }

    /// Every family the library carries, in the order the table holds them.
    ///
    /// Looking a family up answers "what is this part?"; walking the table
    /// answers "what does this build describe?", which is a different question
    /// and the one a check over the whole table asks. A library written before
    /// the table existed carries none, and the slice is then empty rather than
    /// an error.
    pub fn families(&self) -> &[FamilyRecord] {
        &self.families
    }

    pub fn find_all_by_id(&self, id_str: &str) -> Vec<ChipInfo> {
        let mut key = [0u8; MAX_ID_LEN];
        let src = id_str.as_bytes();
        let len = src.len().min(MAX_ID_LEN);
        key[..len].copy_from_slice(&src[..len]);

        let Ok(found) = self.entries.binary_search_by(|e| e.id.cmp(&key)) else {
            return Vec::new();
        };

        let mut first = found;
        while first > 0 && self.entries[first - 1].id == key {
            first -= 1;
        }
        let mut last = found;
        while last + 1 < self.entries.len() && self.entries[last + 1].id == key {
            last += 1;
        }

        (first..=last)
            .filter_map(|idx| {
                let entry = &self.entries[idx];
                // One entry with a bad offset must not hide the other parts
                // sharing this id, and it must not panic either.
                let data_slice = self.entry_data(entry)?;
                let attrs = Self::parse_data_attrs(data_slice);
                let vendor = attrs.get("vendor").cloned().unwrap_or_default();
                let model = attrs.get("model").cloned().unwrap_or_default();
                let protocol = attrs.get("protocol").cloned().unwrap_or_default();
                let size = attrs.get("size").and_then(|v| v.parse().ok()).unwrap_or(0);
                let page = attrs.get("page").and_then(|v| v.parse().ok()).unwrap_or(0);
                Some(ChipInfo {
                    id: id_str.to_string(),
                    vendor,
                    model,
                    protocol,
                    size,
                    page,
                    attrs,
                })
            })
            .collect()
    }

    /// Look up a chip by its database coordinates (manual selection path for
    /// I2C / Microwire / EEPROM chips that have no JEDEC ID).
    pub fn find_by_model(&self, protocol: &str, vendor: &str, model: &str) -> Option<ChipInfo> {
        for entry in &self.entries {
            // Skip an entry whose payload is missing; the rest of the table is
            // still searchable.
            let Some(data_slice) = self.entry_data(entry) else {
                continue;
            };
            let attrs = Self::parse_data_attrs(data_slice);
            if attrs.get("protocol").map(String::as_str) != Some(protocol)
                || attrs.get("vendor").map(String::as_str) != Some(vendor)
                || attrs.get("model").map(String::as_str) != Some(model)
            {
                continue;
            }
            let id = attrs.get("id").cloned().unwrap_or_default();
            return Some(ChipInfo {
                id,
                vendor: vendor.to_string(),
                model: model.to_string(),
                protocol: protocol.to_string(),
                size: attrs.get("size").and_then(|v| v.parse().ok()).unwrap_or(0),
                page: attrs.get("page").and_then(|v| v.parse().ok()).unwrap_or(0),
                attrs,
            });
        }
        None
    }

    #[allow(dead_code)] // used by the chipdb_tool example
    pub fn entry_count(&self) -> usize {
        self.entries.len()
    }

    /// Data section slice addressed by one index entry.
    ///
    /// The offsets come from the file, so a damaged index can name a range
    /// past the end of the data section, and slicing that range directly
    /// panics. Every reader goes through here instead and treats such an entry
    /// as absent, so one bad index entry cannot take the process down.
    /// `load_bin` already rejects files like that; this is the second line of
    /// defence for indexes built in memory.
    fn entry_data(&self, entry: &IndexEntry) -> Option<&[u8]> {
        Self::entry_slice(&self.data, entry)
    }

    /// The same lookup against a standalone data section, for loops that
    /// already hold a mutable borrow of `self.entries` and therefore cannot
    /// borrow all of `self`.
    ///
    /// The returned slice borrows `data`, not `entry`, so the lifetime is
    /// spelled out: with two input references and no `self`, elision has no
    /// rule to pick the output lifetime.
    fn entry_slice<'a>(data: &'a [u8], entry: &IndexEntry) -> Option<&'a [u8]> {
        let start = entry.data_offset as usize;
        let end = start.checked_add(entry.data_len as usize)?;
        data.get(start..end)
    }

    /// Number of entries per protocol, ordered by the fixed protocol id.
    ///
    /// Every entry lands in exactly one row, so the counts sum to
    /// [`Chiplib::entry_count`]. An id outside `PROTOCOL_NAMES` — only
    /// reachable from a damaged index — shares the trailing `Unknown` row
    /// rather than disappearing from the total.
    pub fn protocol_counts(&self) -> Vec<(String, usize)> {
        // Sized from the protocol table itself: extending `PROTOCOL_NAMES` is
        // the only step needed, and no id can fall off a hard-coded bound.
        let unknown_row = PROTOCOL_NAMES.len();
        let mut counts = vec![0usize; unknown_row + 1];
        for entry in &self.entries {
            let id = entry.protocol as usize;
            if id < unknown_row {
                counts[id] += 1;
            } else {
                counts[unknown_row] += 1;
            }
        }
        counts
            .into_iter()
            .enumerate()
            .filter(|(_, count)| *count > 0)
            .map(|(id, count)| (protocol_id_to_name(id as u16), count))
            .collect()
    }

    // 新增：列出所有协议类型（去重，按原数字顺序）
    pub fn list_protocols(&self) -> Vec<String> {
        let mut protos = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for entry in &self.entries {
            let proto_name = protocol_id_to_name(entry.protocol);
            if seen.insert(proto_name.clone()) {
                protos.push(proto_name);
            }
        }
        protos
    }

    // 新增：列出某协议下的所有厂商
    pub fn list_vendors(&self, protocol_name: &str) -> Vec<String> {
        let proto_id = protocol_name_to_id(protocol_name);
        let mut vendors = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for entry in &self.entries {
            if entry.protocol == proto_id {
                // A missing payload names no vendor; skip it rather than panic.
                let Some(data_slice) = self.entry_data(entry) else {
                    continue;
                };
                let attrs = Self::parse_data_attrs(data_slice);
                if let Some(vendor) = attrs.get("vendor") {
                    if seen.insert(vendor.clone()) {
                        vendors.push(vendor.clone());
                    }
                }
            }
        }
        vendors.sort();
        vendors
    }

    // 新增：列出某协议某厂商下的所有型号
    pub fn list_models(&self, protocol_name: &str, vendor_name: &str) -> Vec<String> {
        let proto_id = protocol_name_to_id(protocol_name);
        let mut models = Vec::new();
        for entry in &self.entries {
            if entry.protocol == proto_id {
                // A missing payload names no model; skip it rather than panic.
                let Some(data_slice) = self.entry_data(entry) else {
                    continue;
                };
                let attrs = Self::parse_data_attrs(data_slice);
                if let Some(vendor) = attrs.get("vendor") {
                    if vendor == vendor_name {
                        if let Some(model) = attrs.get("model") {
                            models.push(model.clone());
                        }
                    }
                }
            }
        }
        models.sort();
        models
    }

    pub fn load_bin(path: &str) -> Result<Self, String> {
        let raw = fs::read(path).map_err(|e| e.to_string())?;
        // 兼容旧版明文 bin：以 CHIP magic 开头则直接解析，否则视为混淆数据。
        // 解码只在内存中进行，绝不写回明文文件。
        let file = if raw.starts_with(b"CHIP") {
            raw
        } else {
            deobfuscate(&raw)
        };
        if file.len() < size_of::<Header>() {
            return Err("bin 文件太小".into());
        }
        let header = unsafe { &*(file.as_ptr() as *const Header) };
        if header.magic != MAGIC {
            return Err("魔术不匹配".into());
        }
        if header.index_entry_size as usize != size_of::<IndexEntry>() {
            return Err("索引项大小不一致".into());
        }
        let count = header.chip_count as usize;
        let index_start = size_of::<Header>();
        let index_end = index_start + count * size_of::<IndexEntry>();
        if file.len() < index_end {
            return Err("索引区不完整".into());
        }
        let entries: Vec<IndexEntry> = unsafe {
            let ptr = file.as_ptr().add(index_start) as *const IndexEntry;
            std::slice::from_raw_parts(ptr, count).to_vec()
        };
        let data_start = header.data_offset as usize;
        if data_start > file.len() {
            // The offset comes from the file header. A truncated download or a
            // hand-edited header can point past the end, and slicing there
            // panics, so the file is refused instead. `load_auto` then falls
            // back to the XML source and rewrites the bin.
            return Err(format!(
                "数据段偏移 {} 超过文件长度 {}",
                data_start,
                file.len()
            ));
        }
        let data = file[data_start..].to_vec();
        // Every index entry has to address a range inside that data section.
        // A truncated file usually still carries a readable index, so this is
        // the check that catches it.
        for (index, entry) in entries.iter().enumerate() {
            let end = u64::from(entry.data_offset) + u64::from(entry.data_len);
            if end > data.len() as u64 {
                return Err(format!(
                    "第 {} 个索引项越界: offset {} + len {} 超过数据段 {} 字节",
                    index,
                    entry.data_offset,
                    entry.data_len,
                    data.len()
                ));
            }
        }
        Ok(Chiplib {
            entries,
            data,
            families: parse_families(&file),
            version: header.version,
        })
    }

    pub fn load_xml(path: &str) -> Result<Self, String> {
        let raw = fs::read(path).map_err(|e| e.to_string())?;
        // 兼容旧版明文 XML；混淆后的 XML 先解码再解析，解码结果不落盘。
        let file_bytes = if raw.starts_with(b"<") {
            raw
        } else {
            let decoded = deobfuscate(&raw);
            if !decoded.starts_with(b"<") {
                return Err("XML 混淆数据无效".into());
            }
            decoded
        };
        let xml_data = String::from_utf8_lossy(&file_bytes).into_owned();
        let mut entries = Vec::new();
        let mut data_blob = Vec::new();
        let protocol_map: HashMap<&str, u16> = [
            ("SPI_EC", 0),
            ("SPI_DATA_45", 1),
            ("SPI_NAND", 2),
            ("SPI_NOR", 3),
            ("SPI_EEPROM", 4),
            ("SPI_F-RAM", 5),
            ("I2C", 6),
            ("I2C_F-RAM", 7),
            ("I2C_SPD", 8),
            ("Microwire", 9),
            ("AVR", 10),
            ("MCU", 11),
            ("PARALLEL_NAND", 12),
            ("SWD", 13),
        ]
        .iter()
        .cloned()
        .collect();

        #[derive(Clone)]
        struct StackItem {
            tag_type: String,
            name: String,
        }
        let mut stack: Vec<StackItem> = Vec::new();
        let mut pos = 0;
        let bytes = xml_data.as_bytes();
        let len = bytes.len();

        while pos < len {
            if let Some(tag_start) = bytes[pos..].iter().position(|&b| b == b'<') {
                let tag_start = pos + tag_start;
                let inner_start = tag_start + 1;
                if let Some(tag_end) = bytes[inner_start..].iter().position(|&b| b == b'>') {
                    let tag_end = inner_start + tag_end;
                    let tag_content = &xml_data[inner_start..tag_end];

                    if tag_content.starts_with("!--") {
                        if let Some(comment_end) = xml_data[tag_start..].find("-->") {
                            pos = tag_start + comment_end + 3;
                            continue;
                        }
                    }

                    let is_closing = tag_content.starts_with('/');
                    let mut clean_content = if is_closing {
                        &tag_content[1..]
                    } else {
                        tag_content
                    };
                    clean_content = clean_content.trim();
                    let is_self_closing = clean_content.ends_with('/');
                    if is_self_closing {
                        clean_content = clean_content[..clean_content.len() - 1].trim();
                    }

                    let (tag_name, attr_str) =
                        if let Some(space_idx) = clean_content.find(char::is_whitespace) {
                            let name = &clean_content[..space_idx];
                            let rest = clean_content[space_idx..].trim();
                            (name, rest)
                        } else {
                            (clean_content, "")
                        };

                    if is_closing {
                        if let Some(top) = stack.last() {
                            if top.name == tag_name {
                                stack.pop();
                            }
                        }
                    } else {
                        if protocol_map.contains_key(tag_name) {
                            stack.push(StackItem {
                                tag_type: "protocol".into(),
                                name: tag_name.to_string(),
                            });
                        } else {
                            let current_protocol = stack
                                .iter()
                                .rev()
                                .find(|s| s.tag_type == "protocol")
                                .map(|s| s.name.clone());
                            let current_vendor = stack
                                .iter()
                                .rev()
                                .find(|s| s.tag_type == "vendor")
                                .map(|s| s.name.clone());
                            if let Some(proto) = current_protocol {
                                if attr_str.is_empty() {
                                    stack.push(StackItem {
                                        tag_type: "vendor".into(),
                                        name: tag_name.to_string(),
                                    });
                                } else {
                                    let attrs = parse_attr_string(attr_str);
                                    let mut id = String::new();
                                    let mut attr_pairs = String::new();
                                    let vendor_name = current_vendor.unwrap_or_default();
                                    attr_pairs.push_str(&format!("vendor={}\0", vendor_name));
                                    attr_pairs.push_str(&format!("model={}\0", tag_name));
                                    attr_pairs.push_str(&format!("protocol={}\0", proto));
                                    for (key, value) in &attrs {
                                        if key == "id" {
                                            id = value.clone();
                                        }
                                        attr_pairs.push_str(&format!("{}={}\0", key, value));
                                    }
                                    let mut id_bytes = [0u8; MAX_ID_LEN];
                                    let src = id.as_bytes();
                                    let len = src.len().min(MAX_ID_LEN);
                                    id_bytes[..len].copy_from_slice(&src[..len]);
                                    let data_offset = data_blob.len() as u32;
                                    let data_bytes = attr_pairs.into_bytes();
                                    let data_len = data_bytes.len() as u16;
                                    let proto_num =
                                        protocol_map.get(proto.as_str()).copied().unwrap_or(0xFF);
                                    entries.push(IndexEntry {
                                        id: id_bytes,
                                        data_offset,
                                        data_len,
                                        protocol: proto_num,
                                    });
                                    data_blob.extend(data_bytes);
                                }
                            }
                        }
                    }
                    pos = tag_end + 1;
                } else {
                    break;
                }
            } else {
                break;
            }
        }

        entries.sort_by_key(|a| a.id);
        Ok(Chiplib {
            entries,
            data: data_blob,
            families: Vec::new(),
            version: 20250628,
        })
    }

    pub fn save_bin(&self, path: &str) -> Result<(), String> {
        let index_size = self.entries.len() * size_of::<IndexEntry>();
        let data_offset = (size_of::<Header>() + index_size) as u32;
        let header = Header {
            magic: MAGIC,
            version: self.version,
            chip_count: self.entries.len() as u32,
            data_offset,
            index_entry_size: size_of::<IndexEntry>() as u16,
            padding: 0,
        };

        // 先在内存中生成明文二进制，混淆后一次性写盘；工作目录中不会出现明文库。
        let mut plain = Vec::with_capacity(data_offset as usize + self.data.len());
        plain.extend_from_slice(unsafe {
            std::slice::from_raw_parts(&header as *const Header as *const u8, size_of::<Header>())
        });
        for e in &self.entries {
            plain.extend_from_slice(unsafe {
                std::slice::from_raw_parts(
                    e as *const IndexEntry as *const u8,
                    size_of::<IndexEntry>(),
                )
            });
        }
        plain.extend_from_slice(&self.data);

        let sealed = obfuscate(&plain);
        fs::write(path, &sealed).map_err(|e| e.to_string())
    }

    /// Insert or replace one chip entry by JEDEC ID while keeping every
    /// other entry untouched. The previous data blob (when replacing) is
    /// intentionally left in place; save_bin() writes the new appended blob.
    #[allow(dead_code)] // used by the chipdb_tool example
    pub fn upsert_chip(
        &mut self,
        id: &str,
        vendor: &str,
        model: &str,
        protocol: &str,
        extra_attrs: &[(&str, &str)],
    ) -> Result<(), String> {
        let proto_id = protocol_name_to_id(protocol);
        if proto_id == 0xFF {
            return Err(format!("未知协议: {}", protocol));
        }
        if id.is_empty() || id.len() > MAX_ID_LEN {
            return Err(format!("无效 ID: {}", id));
        }

        let mut attrs: Vec<(String, String)> = vec![
            ("vendor".into(), vendor.to_string()),
            ("model".into(), model.to_string()),
            ("protocol".into(), protocol.to_string()),
        ];
        attrs.extend(
            extra_attrs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string())),
        );
        if !attrs.iter().any(|(k, _)| k == "id") {
            attrs.push(("id".into(), id.to_string()));
        }
        let blob = Self::build_blob(&attrs)?;

        let mut id_bytes = [0u8; MAX_ID_LEN];
        id_bytes[..id.len()].copy_from_slice(id.as_bytes());
        let entry = IndexEntry {
            id: id_bytes,
            data_offset: self.data.len() as u32,
            data_len: blob.len() as u16,
            protocol: proto_id,
        };
        match self.entries.binary_search_by(|e| e.id.cmp(&id_bytes)) {
            Ok(idx) => self.entries[idx] = entry,
            Err(idx) => self.entries.insert(idx, entry),
        }
        self.data.extend_from_slice(&blob);
        Ok(())
    }

    /// Merge mode used by the SNANDer table importer: missing chips are
    /// inserted; existing chips only get the keys they don't already have,
    /// so enriched fields (sector/block/vcc/timing, ...) are never lost.
    #[allow(dead_code)] // used by the chipdb_tool example
    pub fn upsert_chip_merge(
        &mut self,
        id: &str,
        vendor: &str,
        model: &str,
        protocol: &str,
        extra_attrs: &[(&str, &str)],
    ) -> Result<(), String> {
        // Same guard as `upsert_chip`: a longer id makes the copy below panic.
        // An empty id stays legal here because `upsert_chip` already rejects it
        // on the insert path, and an existing entry can carry one.
        if id.len() > MAX_ID_LEN {
            return Err(format!("无效 ID: {}", id));
        }
        let mut id_bytes = [0u8; MAX_ID_LEN];
        id_bytes[..id.len()].copy_from_slice(id.as_bytes());

        let result = if let Ok(idx) = self.entries.binary_search_by(|e| e.id.cmp(&id_bytes)) {
            let entry = &self.entries[idx];
            // The attributes live behind this offset. Without them the merge
            // would rewrite the chip empty, so the entry is refused instead.
            let Some(data_slice) = self.entry_data(entry) else {
                return Err(format!("芯片 {} 的索引项越界，无法合并", id));
            };
            let mut attrs = Self::parse_data_attrs(data_slice);
            if attrs.get("vendor").filter(|v| !v.is_empty()).is_none() && !vendor.is_empty() {
                attrs.insert("vendor".into(), vendor.to_string());
            }
            if attrs.get("model").filter(|v| !v.is_empty()).is_none() && !model.is_empty() {
                attrs.insert("model".into(), model.to_string());
            }
            for (key, value) in extra_attrs {
                if !attrs.contains_key(*key) && !value.is_empty() {
                    attrs.insert(key.to_string(), value.to_string());
                }
            }
            self.replace_entry_blob(idx, attrs)
        } else {
            self.upsert_chip(id, vendor, model, protocol, extra_attrs)
        };
        self.version = 20260816;
        result
    }

    fn build_blob(attrs: &[(String, String)]) -> Result<Vec<u8>, String> {
        // Canonical serialization: vendor/model/protocol first, remaining
        // keys sorted, trailing NUL (matches import_imsprog_dat).
        let mut parts: Vec<String> = Vec::with_capacity(attrs.len());
        for key in ["vendor", "model", "protocol"] {
            if let Some((_, value)) = attrs.iter().find(|(k, _)| k == key) {
                parts.push(format!("{}={}", key, value));
            }
        }
        let mut rest: Vec<&(String, String)> = attrs
            .iter()
            .filter(|(k, _)| !["vendor", "model", "protocol"].contains(&k.as_str()))
            .collect();
        rest.sort_by(|a, b| a.0.cmp(&b.0));
        for (key, value) in rest {
            parts.push(format!("{}={}", key, value));
        }
        let mut blob = parts.join("\0").into_bytes();
        blob.push(0);
        if blob.len() > u16::MAX as usize {
            return Err("芯片属性块超过 64KB 上限".into());
        }
        Ok(blob)
    }

    fn replace_entry_blob(
        &mut self,
        idx: usize,
        attrs: HashMap<String, String>,
    ) -> Result<(), String> {
        let entry = &self.entries[idx];
        let all: Vec<(String, String)> =
            attrs.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        let blob = Self::build_blob(&all)?;
        let new_entry = IndexEntry {
            id: entry.id,
            data_offset: self.data.len() as u32,
            data_len: blob.len() as u16,
            protocol: entry.protocol,
        };
        self.entries[idx] = new_entry;
        self.data.extend_from_slice(&blob);
        Ok(())
    }

    fn parse_data_attrs(data: &[u8]) -> HashMap<String, String> {
        let mut map = HashMap::new();
        let mut start = 0;
        while start < data.len() {
            if let Some(eq_pos) = data[start..].iter().position(|&b| b == b'=') {
                let key = String::from_utf8_lossy(&data[start..start + eq_pos]).to_string();
                start += eq_pos + 1;
                let val_end = data[start..]
                    .iter()
                    .position(|&b| b == 0)
                    .unwrap_or(data.len() - start);
                let val = String::from_utf8_lossy(&data[start..start + val_end]).to_string();
                map.insert(key, val);
                start += val_end + 1;
            } else {
                break;
            }
        }
        map
    }
}

fn parse_attr_string(s: &str) -> Vec<(String, String)> {
    let mut attrs = Vec::new();
    let mut i = 0;
    let bytes = s.as_bytes();
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let key_start = i;
        while i < bytes.len() && bytes[i] != b'=' && !bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let key = String::from_utf8_lossy(&bytes[key_start..i]).to_string();
        while i < bytes.len() && (bytes[i] == b'=' || bytes[i].is_ascii_whitespace()) {
            i += 1;
        }
        if i < bytes.len() && bytes[i] == b'"' {
            i += 1;
            let val_start = i;
            while i < bytes.len() && bytes[i] != b'"' {
                i += 1;
            }
            let value = String::from_utf8_lossy(&bytes[val_start..i]).to_string();
            i += 1;
            attrs.push((key, value));
        } else {
            let val_start = i;
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            let value = String::from_utf8_lossy(&bytes[val_start..i]).to_string();
            attrs.push((key, value));
        }
    }
    attrs
}

/// Names of the protocols an index entry can carry, in id order.
///
/// This table is the single source of truth: [`protocol_id_to_name`],
/// [`protocol_name_to_id`] and [`Chiplib::protocol_counts`] all derive from it,
/// so adding a protocol means extending this one list and nothing else. Ids are
/// positions in the on-disk format, so a new protocol may only be appended.
const PROTOCOL_NAMES: &[&str] = &[
    "SPI_EC",
    "SPI_DATA_45",
    "SPI_NAND",
    "SPI_NOR",
    "SPI_EEPROM",
    "SPI_F-RAM",
    "I2C",
    "I2C_F-RAM",
    "I2C_SPD",
    "Microwire",
    "AVR",
    "MCU",
    "PARALLEL_NAND",
    "SWD",
];

fn protocol_id_to_name(id: u16) -> String {
    PROTOCOL_NAMES
        .get(id as usize)
        .copied()
        .unwrap_or("Unknown")
        .to_string()
}

fn protocol_name_to_id(name: &str) -> u16 {
    PROTOCOL_NAMES
        .iter()
        .position(|candidate| *candidate == name)
        .map(|position| position as u16)
        .unwrap_or(0xFF)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// Root directory that contains `chiplib.bin` and `chiplib.xml`.
    ///
    /// Cargo runs unit tests with the package root (`crates/upt-chipdb`) as
    /// the current directory, so the default is two levels up. Set
    /// `UNIPROG_ROOT` to point elsewhere when running a compiled test binary
    /// directly from a different directory.
    fn uniprog_root() -> PathBuf {
        if let Some(dir) = std::env::var_os("UNIPROG_ROOT") {
            return PathBuf::from(dir);
        }
        PathBuf::from("../../")
    }

    #[test]
    fn find_all_by_id_returns_every_part_sharing_an_id() {
        let bin_path = uniprog_root().join("chiplib.bin");
        let bin_path = bin_path.to_str().expect("path must be UTF-8");
        let lib = Chiplib::load_bin(bin_path).expect("load compiled chiplib.bin");

        // A debug device id names a density class rather than one part, so
        // several models share it and the caller has to offer the choice.
        let all = lib.find_all_by_id("410");
        assert!(
            all.len() > 1,
            "expected several parts under one device id, got {}",
            all.len()
        );
        assert!(all.iter().all(|chip| chip.protocol == "SWD"));
        assert!(all.iter().any(|chip| chip.model == "STM32F103C8"));

        // An unknown id yields nothing rather than a placeholder.
        assert!(lib.find_all_by_id("ZZZZZZ").is_empty());
    }

    #[test]
    fn the_database_exposes_the_debug_protocol_to_the_picker() {
        let bin_path = uniprog_root().join("chiplib.bin");
        let bin_path = bin_path.to_str().expect("path must be UTF-8");
        let lib = Chiplib::load_bin(bin_path).expect("load compiled chiplib.bin");

        // The picker offers whatever this returns, so a protocol missing here is
        // a protocol the user cannot choose no matter what is in the data.
        let protocols = lib.list_protocols();
        assert!(
            protocols.iter().any(|name| name == "SWD"),
            "the debug protocol must be offered by the picker, got {protocols:?}"
        );

        // And the levels below it have to be populated, or choosing the type
        // leads nowhere.
        let vendors = lib.list_vendors("SWD");
        assert!(
            vendors.iter().any(|name| name == "ST"),
            "the debug protocol must list its vendors, got {vendors:?}"
        );
        assert!(
            vendors.iter().any(|name| name == "RaspberryPi"),
            "the debug protocol must list Raspberry Pi, got {vendors:?}"
        );

        let models = lib.list_models("SWD", "RaspberryPi");
        assert!(
            models.iter().any(|name| name == "RP2350"),
            "Raspberry Pi must list the parts, got {models:?}"
        );
    }

    #[test]
    fn identified_debug_parts_are_present_under_the_ids_the_hardware_reports() {
        let bin_path = uniprog_root().join("chiplib.bin");
        let bin_path = bin_path.to_str().expect("path must be UTF-8");
        let lib = Chiplib::load_bin(bin_path).expect("load compiled chiplib.bin");

        // These are the values the identification register produces after its
        // mask is applied, so a part reachable over its debug port has to appear
        // under exactly these strings or it can never be matched.
        //
        // 0x4927 is the RP2350: part 0x0004, manufacturer 0x493, packed as
        // (part << 12) | (manufacturer << 1) | 1 and masked to 28 bits.
        let rp2350 = lib.find_all_by_id("4927");
        assert!(
            rp2350.iter().any(|chip| chip.model == "RP2350"),
            "RP2350 must be reachable under the id the hardware reports"
        );
        assert!(rp2350.iter().all(|chip| chip.protocol == "SWD"));

        let rp2040 = lib.find_all_by_id("2927");
        assert!(rp2040.iter().any(|chip| chip.model == "RP2040"));

        // The ST parts report the low twelve bits of their debug block.
        let stm32f103 = lib.find_all_by_id("410");
        assert!(stm32f103
            .iter()
            .any(|chip| chip.model.starts_with("STM32F103")));
    }

    #[test]
    fn obfuscation_round_trip() {
        let original = b"CHIP-vendor=WINBOND-model=W25Q64-size=8388608";
        let sealed = obfuscate(original);
        assert_ne!(sealed.as_slice(), original.as_slice());
        assert!(!String::from_utf8_lossy(&sealed).contains("WINBOND"));
        assert_eq!(deobfuscate(&sealed), original);
    }

    #[test]
    fn compiled_bin_contains_new_chip() {
        let bin_path = uniprog_root().join("chiplib.bin");
        let bin_path = bin_path.to_str().expect("path must be UTF-8");
        let lib = Chiplib::load_bin(bin_path).expect("load compiled chiplib.bin");
        // Coarse guard against a truncated or empty database. The exact count is
        // deliberately not pinned: adding chips must not turn this test red.
        assert!(
            lib.entry_count() >= 1429,
            "compiled database shrank below the 1429-entry baseline: {}",
            lib.entry_count()
        );
        let d40 = lib
            .find_by_id("5E3213")
            .expect("ZB25D40B in compiled database");
        assert_eq!(d40.vendor, "Zbit");
        assert_eq!(d40.model, "ZB25D40B");
        assert_eq!(d40.protocol, "SPI_NOR");
        assert_eq!(d40.page, 256);
        assert_eq!(d40.size, 512 * 1024);
        assert_eq!(d40.attr_u32("sector"), Some(4096));
        assert_eq!(d40.attr_u32("block"), Some(64 * 1024));
        assert_eq!(d40.attr("vcc"), Some("3.3"));

        let merged = lib
            .find_by_id("0B4018")
            .expect("XT25F128B in compiled database after library expansion");
        assert_eq!(merged.vendor, "XTX");
        assert_eq!(merged.protocol, "SPI_NOR");
        assert_eq!(merged.size, 16 * 1024 * 1024);

        let ratchet_merged = lib
            .find_by_id("EF4021")
            .expect("W25Q01JV imported from ratchet chip database");
        assert_eq!(ratchet_merged.protocol, "SPI_NOR");
        assert_eq!(ratchet_merged.size, 128 * 1024 * 1024);
        assert_eq!(ratchet_merged.attr_u32("sector"), Some(4096));
        assert_eq!(ratchet_merged.attr_u32("block"), Some(65536));

        let prepend = lib
            .find_by_id("C8B1")
            .expect("GD5F1GQ4UC imported with dummy mode");
        assert_eq!(prepend.protocol, "SPI_NAND");
        assert_eq!(prepend.attr("dummyMode"), Some("prepend"));
        assert_eq!(prepend.attr("readMode"), Some("dual"));
        assert_eq!(prepend.attr_u32("feature"), Some(0));
    }

    #[test]
    fn load_enriched_bin() {
        let bin_path = uniprog_root().join("chiplib.bin");
        let bin_path = bin_path.to_str().expect("path must be UTF-8");
        let lib = Chiplib::load_bin(bin_path).expect("load chiplib.bin");
        // Same rationale as compiled_bin_contains_new_chip: a floor, not a pin.
        assert!(
            lib.entries.len() >= 1429,
            "loaded database shrank below the 1429-entry baseline: {}",
            lib.entries.len()
        );

        let nor = lib.find_by_id("EF4018").expect("W25Q128 JEDEC");
        assert_eq!(nor.protocol, "SPI_NOR");
        assert_eq!(nor.vendor, "Winbond");
        assert_eq!(nor.size, 16 * 1024 * 1024);
        assert!(nor.attr_u32("sector").is_some());
        assert!(nor.attr_u32("block").is_some());

        let ratchet_merged = lib
            .find_by_id("EF4021")
            .expect("W25Q01JV imported from ratchet chip database");
        assert_eq!(ratchet_merged.protocol, "SPI_NOR");
        assert_eq!(ratchet_merged.size, 128 * 1024 * 1024);
        assert_eq!(ratchet_merged.attr_u32("sector"), Some(4096));
        assert_eq!(ratchet_merged.attr_u32("block"), Some(65536));
        assert_eq!(ratchet_merged.attr("addr4bit"), Some("01"));

        let d40 = lib.find_by_id("5E3213").expect("Zbit ZB25D40B JEDEC");
        assert_eq!(d40.protocol, "SPI_NOR");
        assert_eq!(d40.vendor, "Zbit");
        assert_eq!(d40.model, "ZB25D40B");
        assert_eq!(d40.size, 512 * 1024);
        assert_eq!(d40.attr_u32("sector"), Some(4096));
        assert_eq!(d40.attr_u32("block"), Some(64 * 1024));

        let xtx = lib
            .find_by_id("0B4018")
            .expect("XT25F128B from library expansion");
        assert_eq!(xtx.protocol, "SPI_NOR");
        assert_eq!(xtx.vendor, "XTX");
        assert_eq!(xtx.model, "XT25F128B");
        assert_eq!(xtx.size, 16 * 1024 * 1024);

        let nand = lib
            .find_by_id("EFBA22")
            .expect("W25N02KWZEIR from library expansion");
        assert_eq!(nand.protocol, "SPI_NAND");
        assert_eq!(nand.vendor, "Winbond");
        assert_eq!(nand.model, "W25N02KWZEIR");
        assert_eq!(nand.page, 2048);
        assert_eq!(nand.size, 256 * 1024 * 1024);
        assert_eq!(nand.attr_u32("spare"), Some(128));
        assert_eq!(nand.attr_u32("pagePerBlock"), Some(64));
        assert!(nand.attr("IsBMM").is_some());

        let dataflash = lib
            .find_by_id("1F2200")
            .expect("AT45DB011D binary from library expansion");
        assert_eq!(dataflash.protocol, "SPI_DATA_45");
        assert_eq!(dataflash.vendor, "Atmel");
        assert_eq!(dataflash.model, "AT45DB011D_3V3_binary");
        assert_eq!(dataflash.page, 256);
        assert_eq!(dataflash.size, 128 * 1024);

        let i2c = lib
            .find_by_model("I2C", "Generic", "_24C02")
            .expect("24C02");
        assert_eq!(i2c.size, 256);
        assert!(i2c.attr("addrtype").is_some());

        let prepend = lib
            .find_by_id("C8B1")
            .expect("GD5F1GQ4UC imported with dummy mode");
        assert_eq!(prepend.protocol, "SPI_NAND");
        assert_eq!(prepend.attr("dummyMode"), Some("prepend"));
        assert_eq!(prepend.attr("readMode"), Some("dual"));
    }

    /// One entry as a test states it: id, protocol number, and its attributes.
    type ChipSpec<'a> = (&'a str, u16, &'a [(&'a str, &'a str)]);

    /// Build a library in memory: one `(id, protocol, attributes)` triple per
    /// entry. Entries are sorted by id like a file-loaded index, so the binary
    /// searches in the readers work on the result.
    fn lib_from_specs(specs: &[ChipSpec<'_>]) -> Chiplib {
        let mut entries = Vec::new();
        let mut data = Vec::new();
        for (id, protocol, attrs) in specs {
            let mut blob = Vec::new();
            for (key, value) in attrs.iter() {
                blob.extend_from_slice(key.as_bytes());
                blob.push(b'=');
                blob.extend_from_slice(value.as_bytes());
                blob.push(0);
            }
            let mut id_bytes = [0u8; MAX_ID_LEN];
            let src = id.as_bytes();
            let len = src.len().min(MAX_ID_LEN);
            id_bytes[..len].copy_from_slice(&src[..len]);
            entries.push(IndexEntry {
                id: id_bytes,
                data_offset: data.len() as u32,
                data_len: blob.len() as u16,
                protocol: *protocol,
            });
            data.extend_from_slice(&blob);
        }
        entries.sort_by_key(|entry| entry.id);
        Chiplib {
            entries,
            data,
            version: 20260816,
            families: Vec::new(),
        }
    }

    /// Serialize a library the way `save_bin` does, so `load_bin` can be fed a
    /// deliberately damaged file.
    fn synth_bin(header: Header, entries: &[IndexEntry], data: &[u8]) -> Vec<u8> {
        let mut plain = Vec::new();
        plain.extend_from_slice(&header.magic.to_le_bytes());
        plain.extend_from_slice(&header.version.to_le_bytes());
        plain.extend_from_slice(&header.chip_count.to_le_bytes());
        plain.extend_from_slice(&header.data_offset.to_le_bytes());
        plain.extend_from_slice(&header.index_entry_size.to_le_bytes());
        plain.extend_from_slice(&header.padding.to_le_bytes());
        for entry in entries {
            plain.extend_from_slice(&entry.id);
            plain.extend_from_slice(&entry.data_offset.to_le_bytes());
            plain.extend_from_slice(&entry.data_len.to_le_bytes());
            plain.extend_from_slice(&entry.protocol.to_le_bytes());
        }
        plain.extend_from_slice(data);
        obfuscate(&plain)
    }

    fn temp_bin_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("upt-chipdb-test-{}-{name}.bin", std::process::id()))
    }

    #[test]
    fn protocol_counts_covers_every_protocol_and_sums_to_the_entry_count() {
        // One chip per protocol id. Ids 12 (PARALLEL_NAND) and 13 (SWD) are the
        // ones a hard-coded bound of twelve used to drop, so both have to be
        // reported for the rows to add up to entry_count().
        let mut entries = Vec::new();
        let mut data = Vec::new();
        for id in 0..PROTOCOL_NAMES.len() as u16 {
            let blob = format!(
                "vendor=Test\0model=Part{id}\0protocol={}\0",
                protocol_id_to_name(id)
            );
            let mut id_bytes = [0u8; MAX_ID_LEN];
            let text = format!("{id:02X}");
            id_bytes[..text.len()].copy_from_slice(text.as_bytes());
            entries.push(IndexEntry {
                id: id_bytes,
                data_offset: data.len() as u32,
                data_len: blob.len() as u16,
                protocol: id,
            });
            data.extend_from_slice(blob.as_bytes());
        }
        entries.sort_by_key(|entry| entry.id);
        let lib = Chiplib {
            entries,
            data,
            version: 20260816,
            families: Vec::new(),
        };

        let counts = lib.protocol_counts();
        assert_eq!(
            counts.len(),
            PROTOCOL_NAMES.len(),
            "every protocol must get a row: {counts:?}"
        );
        assert_eq!(
            counts.iter().map(|(_, count)| count).sum::<usize>(),
            lib.entry_count(),
            "the rows must add up to entry_count(): {counts:?}"
        );
        for (id, expected) in [(12u16, "PARALLEL_NAND"), (13, "SWD")] {
            assert!(
                counts
                    .iter()
                    .any(|(name, count)| name == expected && *count == 1),
                "id {id} ({expected}) is missing from {counts:?}"
            );
        }
    }

    #[test]
    fn an_unknown_protocol_id_is_counted_instead_of_dropped() {
        // A damaged index can carry an id past the table. Dropping it would
        // make the rows disagree with entry_count(), which is the bug.
        let mut lib =
            lib_from_specs(&[("EF4018", 3, &[("vendor", "Winbond"), ("model", "W25Q128")])]);
        lib.entries.push(IndexEntry {
            id: [0xAA; MAX_ID_LEN],
            data_offset: 0,
            data_len: 0,
            protocol: 0xFFFF,
        });

        let counts = lib.protocol_counts();
        assert_eq!(
            counts.iter().map(|(_, count)| count).sum::<usize>(),
            lib.entry_count(),
            "{counts:?}"
        );
        assert!(
            counts
                .iter()
                .any(|(name, count)| name == "Unknown" && *count == 1),
            "{counts:?}"
        );
    }

    #[test]
    fn an_index_entry_outside_the_data_section_is_skipped_instead_of_panicking() {
        // The two shapes a damaged file leaves behind: an offset past the data
        // section and a length that runs past its end. Neither may panic.
        for (offset_delta, len) in [(8u32, 4u16), (0, u16::MAX)] {
            let mut lib =
                lib_from_specs(&[("EF4018", 3, &[("vendor", "Winbond"), ("model", "W25Q128")])]);
            let data_len = lib.data.len() as u32;
            lib.entries[0].data_offset = data_len + offset_delta;
            lib.entries[0].data_len = len;

            assert!(lib.find_by_id("EF4018").is_none());
            assert!(lib.find_all_by_id("EF4018").is_empty());
            assert!(lib.find_by_model("SPI_NOR", "Winbond", "W25Q128").is_none());
            assert!(lib.list_vendors("SPI_NOR").is_empty());
            assert!(lib.list_models("SPI_NOR", "Winbond").is_empty());

            // The merge path cannot read the attributes, so it refuses rather
            // than writing the chip back empty.
            assert!(lib
                .upsert_chip_merge("EF4018", "Winbond", "W25Q128", "SPI_NOR", &[])
                .is_err());
        }
    }

    #[test]
    fn load_bin_refuses_a_data_offset_past_the_end_of_the_file() {
        let entries = [IndexEntry {
            id: *b"EF4018\0\0\0\0\0\0\0\0\0\0",
            data_offset: 0,
            data_len: 2,
            protocol: 3,
        }];
        let header = Header {
            magic: MAGIC,
            version: 20260816,
            chip_count: 1,
            // Past the end of a file that only carries the two data bytes.
            data_offset: 4096,
            index_entry_size: size_of::<IndexEntry>() as u16,
            padding: 0,
        };
        let path = temp_bin_path("offset-past-eof");
        fs::write(&path, synth_bin(header, &entries, b"ab")).unwrap();

        let loaded = Chiplib::load_bin(path.to_str().unwrap());
        let _ = fs::remove_file(&path);

        let Err(error) = loaded else {
            panic!("a data offset past EOF must be refused");
        };
        assert!(error.contains("数据段偏移"), "{error}");
    }

    #[test]
    fn load_bin_refuses_an_entry_that_runs_past_the_data_section() {
        // Header is consistent but the single entry claims 64 bytes where the
        // file only carries two: what a truncated download looks like.
        let entries = [IndexEntry {
            id: *b"EF4018\0\0\0\0\0\0\0\0\0\0",
            data_offset: 0,
            data_len: 64,
            protocol: 3,
        }];
        let header = Header {
            magic: MAGIC,
            version: 20260816,
            chip_count: 1,
            data_offset: (size_of::<Header>() + size_of::<IndexEntry>()) as u32,
            index_entry_size: size_of::<IndexEntry>() as u16,
            padding: 0,
        };
        let path = temp_bin_path("truncated-data");
        fs::write(&path, synth_bin(header, &entries, b"ab")).unwrap();

        let loaded = Chiplib::load_bin(path.to_str().unwrap());
        let _ = fs::remove_file(&path);

        let Err(error) = loaded else {
            panic!("an entry past the data must be refused");
        };
        assert!(error.contains("索引项越界"), "{error}");
    }

    #[test]
    fn a_file_without_a_family_table_loads_with_no_family() {
        // What every build from before the family table looks like: the chip
        // data and nothing behind it. Loading it must not fail -- it is every
        // older library -- and the caller then has no family to route with
        // rather than an error it cannot act on.
        let blob = b"vendor=ST\0model=STM32F103C8\0protocol=SWD\0";
        let entries = [IndexEntry {
            id: *b"410\0\0\0\0\0\0\0\0\0\0\0\0\0",
            data_offset: 0,
            data_len: blob.len() as u16,
            protocol: 13,
        }];
        let header = Header {
            magic: MAGIC,
            version: 20250628,
            chip_count: 1,
            data_offset: (size_of::<Header>() + size_of::<IndexEntry>()) as u32,
            index_entry_size: size_of::<IndexEntry>() as u16,
            padding: 0,
        };
        let path = temp_bin_path("no-family-table");
        fs::write(&path, synth_bin(header, &entries, blob)).unwrap();

        let loaded = Chiplib::load_bin(path.to_str().unwrap());
        let _ = fs::remove_file(&path);

        let lib = loaded.expect("a library without a family table must load");
        assert!(
            lib.family_for("410").is_none(),
            "no family was described, so none may be found"
        );
        // The chip data itself is still readable: only the description behind
        // it is missing.
        assert!(lib.find_by_id("410").is_some());
    }

    #[test]
    fn upsert_chip_merge_refuses_an_id_longer_than_the_index_field() {
        let mut lib = lib_from_specs(&[]);
        // One byte past MAX_ID_LEN: the copy into the index field used to panic.
        let overlong = "0123456789ABCDEF0";
        assert_eq!(overlong.len(), MAX_ID_LEN + 1);

        let error = lib
            .upsert_chip_merge(overlong, "Vendor", "Model", "SPI_NOR", &[])
            .expect_err("an overlong id must be refused");

        assert!(error.contains("无效 ID"), "{error}");
        assert_eq!(lib.entry_count(), 0);
    }

    #[test]
    fn importing_a_dat_file_skips_an_entry_it_cannot_read() {
        // The importer reads the payload of every entry before matching it. A
        // damaged entry used to panic there; now that chip is just left alone.
        let mut lib =
            lib_from_specs(&[("EF4018", 3, &[("vendor", "Winbond"), ("model", "W25Q128")])]);
        let data_len = lib.data.len() as u32;
        lib.entries[0].data_offset = data_len + 8;

        // One 68-byte EZP record: comma separated text first, the JEDEC id at
        // 0x32/0x31/0x30. Byte 1 is part of that text and therefore non-zero,
        // which is what keeps the record from being read as the end marker.
        let mut record = [0u8; 68];
        let text = b"0,Winbond,W25Q128";
        record[..text.len()].copy_from_slice(text);
        record[0x32] = 0xEF;
        record[0x31] = 0x40;
        record[0x30] = 0x18;

        let path = temp_bin_path("importer-dat").with_extension("dat");
        fs::write(&path, record).unwrap();
        let result = lib.import_imsprog_dat(path.to_str().unwrap());
        let _ = fs::remove_file(&path);

        let stats = result.expect("a damaged entry must not fail the whole import");
        assert_eq!(stats.entries_updated, 0);
        assert_eq!(stats.matched_by_id, 0);
    }
}

#[cfg(test)]
mod family_table_tests {
    use super::*;

    /// Build the tail the compiler writes: the mask segment, then the records,
    /// then the family footer. The segment sits in front of the table so that
    /// the table stays next to the footer, where a reader that predates the
    /// masks still looks for it.
    fn tail(records: &[FamilyRecord]) -> Vec<u8> {
        let mut masks = Vec::new();
        for record in records {
            for mask in [
                record.sr_bsy_mask,
                record.sr_error_mask,
                record.cr_page_erase,
                record.cr_mass_erase,
                record.optr_reg,
                u32::from(record.optr_dual_bit) | (u32::from(record.optr_dual_bit_small) << 8),
                record.cr_bker,
                (record.max_flash_kb & 0xFFFF)
                    | if record.optr_dual_bit_clear {
                        1 << 16
                    } else {
                        0
                    }
                    | (record.dual_above_kb << 17),
                u32::from(record.cr_start_bit)
                    | (u32::from(record.cr_page_shift) << 8)
                    | (u32::from(record.cr_completion_bit) << 16),
                record.cr_psize,
                record.cr_program,
                u32::from(record.regs_key)
                    | (u32::from(record.regs_status) << 8)
                    | (u32::from(record.regs_control) << 16)
                    | (u32::from(record.regs_clear) << 24),
                record.regs_base_dual_offset,
            ] {
                masks.extend_from_slice(&mask.to_le_bytes());
            }
        }
        let mut out = Vec::new();
        out.extend_from_slice(&masks);
        out.extend_from_slice(&MASK_MAGIC.to_le_bytes());
        out.extend_from_slice(&(masks.len() as u32).to_le_bytes());
        out.extend_from_slice(&(records.len() as u32).to_le_bytes());
        out.extend_from_slice(&MASK_VERSION.to_le_bytes());
        for record in records {
            let mut raw = [0u8; FAMILY_ENTRY_SIZE];
            let id = record.device_id.as_bytes();
            raw[..id.len()].copy_from_slice(id);
            raw[16] = record.controller;
            // The claim that a control word is described travels in a flag of
            // its own, so the encoder derives it from the field: the two have to
            // agree or a record would read back with a flag nobody set.
            raw[17] = (record.flags & !FLAG_CONTROL_ENCODED)
                | if record.control_encoded {
                    FLAG_CONTROL_ENCODED
                } else {
                    0
                };
            raw[18] = u8::from(!record.sector_uniform);
            // The record's spare byte keeps the low eight bits of the second
            // block's distance; the mask segment carries the whole number.
            raw[19] = record.regs_base_dual_offset as u8;
            raw[20..24].copy_from_slice(&record.page.to_le_bytes());
            raw[24..28].copy_from_slice(&record.page_dual.to_le_bytes());
            raw[28..32].copy_from_slice(&record.regs_base.to_le_bytes());
            raw[32..36].copy_from_slice(&record.size_reg.to_le_bytes());
            raw[36..38].copy_from_slice(&record.block.to_le_bytes());
            out.extend_from_slice(&raw);
        }
        out.extend_from_slice(&FAMILY_MAGIC.to_le_bytes());
        out.extend_from_slice(&((records.len() * FAMILY_ENTRY_SIZE) as u32).to_le_bytes());
        out.extend_from_slice(&(records.len() as u32).to_le_bytes());
        out
    }

    fn sample() -> FamilyRecord {
        FamilyRecord {
            device_id: "450".into(),
            controller: 4,
            flags: 0b0010_0011,
            page: 131_072,
            page_dual: 65_536,
            regs_base: 0x5200_2000,
            regs_base_dual_offset: 0x40,
            size_reg: 0x1FF1_E880,
            block: 32,
            sr_bsy_mask: 0x0000_0004,
            sr_error_mask: 0x07EE_0000,
            cr_page_erase: 0x0000_0004,
            cr_mass_erase: 0x0000_0008,
            optr_reg: 0x5200_201C,
            optr_dual_bit: 22,
            optr_dual_bit_small: 0,
            cr_bker: 0x0000_0800,
            max_flash_kb: 2048,
            optr_dual_bit_clear: false,
            dual_above_kb: 0,
            sector_uniform: true,
            control_encoded: true,
            cr_start_bit: 7,
            cr_page_shift: 8,
            cr_completion_bit: 0,
            cr_psize: 0x0000_0030,
            cr_program: 0x0000_0032,
            regs_key: 0x04,
            regs_status: 0x10,
            regs_control: 0x0C,
            regs_clear: 0x14,
        }
    }

    #[test]
    fn a_family_record_survives_the_round_trip() {
        let parsed = parse_families(&tail(&[sample()]));
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0], sample());
        assert!(parsed[0].quad_word());
        assert!(parsed[0].two_banks());
        assert!(!parsed[0].banks_at_run_time());
        // The second block's distance travels in the record's spare byte.
        assert_eq!(parsed[0].regs_base_dual_offset, 0x40);
    }

    #[test]
    fn the_verification_claim_survives_the_round_trip() {
        // The claim travels in a free bit of the record's own flags byte, so
        // both answers have to come back: a reader that dropped the bit would
        // report every family as unchecked, and one that read the wrong bit
        // would report the programming width as a claim.
        let mut claimed = sample();
        claimed.flags |= FLAG_VERIFIED_ON_HARDWARE;
        let parsed = parse_families(&tail(&[claimed.clone(), sample()]));
        assert_eq!(parsed.len(), 2);
        assert!(parsed[0].verified_on_hardware());
        assert!(!parsed[1].verified_on_hardware());
        // The bits that were already there still answer for what they did.
        assert!(parsed[0].quad_word());
        assert!(parsed[0].two_banks());
        assert!(!parsed[0].banks_at_run_time());
        assert!(!parsed[0].page_per_model());
        assert_eq!(parsed[0], claimed);
    }

    #[test]
    fn a_record_written_before_the_claim_reads_unverified() {
        // Every record the database carried before the claim was carried has a
        // zero in that bit. Reading it as anything but "nobody recorded a
        // check" would invent a verification, so it is a plain false and not a
        // reason to drop the record.
        let mut record = sample();
        record.flags &= !FLAG_VERIFIED_ON_HARDWARE;
        let parsed = parse_families(&tail(&[record.clone()]));
        assert_eq!(parsed.len(), 1);
        assert!(!parsed[0].verified_on_hardware());
        assert_eq!(parsed[0], record);
    }

    #[test]
    fn the_control_word_positions_survive_the_round_trip() {
        // The positions a part's control word is built from, and the block that
        // presents them, travel in the mask segment rather than in the record.
        // The second block's distance is one of them, and it is wider than the
        // record's spare byte: the largest part of this controller puts it 0x100
        // above the first block, which a byte cannot carry.
        let mut record = sample();
        record.cr_start_bit = 5;
        record.cr_page_shift = 6;
        record.cr_completion_bit = 16;
        record.cr_psize = 0;
        record.cr_program = 0x02;
        record.regs_status = 0x24;
        record.regs_control = 0x10;
        record.regs_clear = 0x28;
        record.regs_base_dual_offset = 0x100;
        let parsed = parse_families(&tail(&[record.clone()]));
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0], record);
        assert_eq!(parsed[0].regs_base_dual_offset, 0x100);
        assert_eq!(parsed[0].cr_page_shift, 6);
        assert_eq!(parsed[0].cr_completion_bit, 16);
    }

    #[test]
    fn a_record_without_a_control_word_reads_as_none_described() {
        // The flag is what says the numbers are a description rather than a row
        // of zeroes: a family whose controller exposes fixed bits carries none.
        let mut record = sample();
        record.flags &= !FLAG_CONTROL_ENCODED;
        record.control_encoded = false;
        record.cr_start_bit = 0;
        record.cr_page_shift = 0;
        record.cr_completion_bit = 0;
        record.cr_psize = 0;
        record.cr_program = 0;
        record.regs_key = 0;
        record.regs_status = 0;
        record.regs_control = 0;
        record.regs_clear = 0;
        let parsed = parse_families(&tail(&[record.clone()]));
        assert_eq!(parsed[0], record);
        assert!(!parsed[0].control_encoded);
    }

    #[test]
    fn the_controller_masks_survive_the_round_trip() {
        // One family of each shape the database carries, because the masks are
        // per family and a reader that shifted them by one record would still
        // pass a single-record test.
        let records = vec![
            {
                let mut record = sample();
                record.device_id = "413".into();
                record.controller = 1;
                record.sr_bsy_mask = 0x0001_0000;
                record.sr_error_mask = 0x0000_00F2;
                record.cr_page_erase = 0x0000_0002;
                record.cr_mass_erase = 0x0000_0004;
                record
            },
            {
                let mut record = sample();
                record.device_id = "417".into();
                record.controller = 2;
                record.sr_bsy_mask = 0x0000_0001;
                record.sr_error_mask = 0x0000_0F00;
                record.cr_page_erase = 0x0000_0208;
                record.cr_mass_erase = 0x0000_0208;
                record
            },
            {
                let mut record = sample();
                record.device_id = "469".into();
                record.controller = 3;
                record.sr_bsy_mask = 0x0003_0000;
                record.sr_error_mask = 0x0000_00FA;
                record.cr_page_erase = 0x0000_0002;
                record.cr_mass_erase = 0x0000_8004;
                record
            },
        ];
        let parsed = parse_families(&tail(&records));
        assert_eq!(parsed, records);
        assert_eq!(parsed[0].sr_bsy_mask, 0x0001_0000);
        assert_eq!(parsed[1].cr_mass_erase, 0x0000_0208);
        assert_eq!(parsed[2].sr_error_mask, 0x0000_00FA);
        assert_eq!(parsed[2].cr_mass_erase, 0x0000_8004);
    }

    #[test]
    fn the_option_register_numbers_survive_the_round_trip() {
        // The four numbers travel in the mask segment rather than in the record,
        // so a reader that took them out of the record would take the next
        // family's masks instead.
        let parsed = parse_families(&tail(&[sample()]));
        assert_eq!(parsed[0].optr_reg, 0x5200_201C);
        assert_eq!(parsed[0].optr_dual_bit, 22);
        assert_eq!(parsed[0].optr_dual_bit_small, 0);
        assert_eq!(parsed[0].cr_bker, 0x0000_0800);
        assert_eq!(parsed[0].max_flash_kb, 2048);
        assert!(!parsed[0].optr_dual_bit_clear);
        assert_eq!(parsed[0].dual_above_kb, 0);
        assert!(parsed[0].sector_uniform);
    }

    #[test]
    fn the_words_that_read_the_option_word_survive_the_round_trip() {
        // The largest capacity, the polarity of the bit and the capacity above
        // which the part is always two-bank share one word. A reader that took
        // them apart at the wrong offsets would answer a different arrangement
        // for the same part.
        let mut record = sample();
        record.max_flash_kb = 2048;
        record.optr_dual_bit_clear = true;
        record.dual_above_kb = 1024;
        record.sector_uniform = false;
        let parsed = parse_families(&tail(&[record.clone()]));
        assert_eq!(parsed[0].max_flash_kb, 2048);
        assert!(parsed[0].optr_dual_bit_clear);
        assert_eq!(parsed[0].dual_above_kb, 1024);
        assert!(!parsed[0].sector_uniform);
        assert_eq!(parsed[0], record);
    }

    #[test]
    fn a_two_bank_family_without_its_largest_capacity_is_named() {
        // The erase compares the capacity it reads with the family's largest
        // part, so the value has to travel with the option bit.
        let mut record = sample();
        record.max_flash_kb = 0;
        assert_eq!(record.missing_fields(), vec!["max_flash_kb"]);
        record.max_flash_kb = 2048;
        assert!(record.missing_fields().is_empty(), "{record:?}");
    }

    #[test]
    fn the_two_option_bits_are_carried_apart() {
        let mut record = sample();
        record.optr_dual_bit = 22;
        record.optr_dual_bit_small = 21;
        let parsed = parse_families(&tail(&[record]));
        assert_eq!(parsed[0].optr_dual_bit, 22);
        assert_eq!(parsed[0].optr_dual_bit_small, 21);
    }

    #[test]
    fn a_mask_segment_of_the_older_layout_yields_no_families() {
        // The first layout carried four words per family and no option numbers.
        // Reading it as the wider layout would pull each family's option
        // address out of the next family's masks, so it is refused whole.
        let mut out = Vec::new();
        let mut masks = Vec::new();
        for mask in [0x0001_0000u32, 0x00F2, 0x0002, 0x8004] {
            masks.extend_from_slice(&mask.to_le_bytes());
        }
        out.extend_from_slice(&masks);
        out.extend_from_slice(&MASK_MAGIC.to_le_bytes());
        out.extend_from_slice(&(masks.len() as u32).to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
        let mut raw = [0u8; FAMILY_ENTRY_SIZE];
        raw[..3].copy_from_slice(b"470");
        out.extend_from_slice(&raw);
        out.extend_from_slice(&FAMILY_MAGIC.to_le_bytes());
        out.extend_from_slice(&(FAMILY_ENTRY_SIZE as u32).to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
        assert!(parse_families(&out).is_empty());
    }

    #[test]
    fn a_table_without_its_mask_segment_yields_no_families() {
        // What a build from before the masks looks like: the records and their
        // footer, and nothing in front of them. The description is not
        // half usable -- the caller must see no family rather than one it
        // cannot erase through.
        let full = tail(&[sample()]);
        let table_only = &full[MASK_FOOTER_SIZE + MASK_ENTRY_SIZE..];
        assert!(!table_only.is_empty());
        assert!(parse_families(table_only).is_empty());
    }

    #[test]
    fn a_mask_segment_that_disagrees_with_its_table_is_ignored() {
        let mut bytes = tail(&[sample()]);
        // Claim two families' masks while the table holds one.
        let at = MASK_ENTRY_SIZE;
        bytes[at + 8..at + 12].copy_from_slice(&2u32.to_le_bytes());
        assert!(parse_families(&bytes).is_empty());
    }

    #[test]
    fn a_library_without_a_family_table_yields_none_rather_than_an_error() {
        // Every older build looks like this, and the caller must be able to tell
        // "no description" from "corrupt description".
        assert!(parse_families(&[0u8; 32]).is_empty());
        assert!(parse_families(&[]).is_empty());
    }

    #[test]
    fn a_footer_that_disagrees_with_its_count_is_ignored() {
        let mut bytes = tail(&[sample()]);
        let len = bytes.len();
        // Claim two records while only one is present.
        bytes[len - 4..].copy_from_slice(&2u32.to_le_bytes());
        assert!(parse_families(&bytes).is_empty());
    }

    #[test]
    fn the_lookup_trims_leading_zeros_on_both_sides() {
        let families = vec![sample()];
        assert!(find_family(&families, "0x450").is_some());
        assert!(find_family(&families, "450").is_some());
        assert!(find_family(&families, "0451").is_none());
        assert!(find_family(&families, "480").is_none());
    }
}

#[cfg(test)]
mod family_completeness_tests {
    use super::*;

    fn complete() -> FamilyRecord {
        FamilyRecord {
            device_id: "414".into(),
            controller: 0,
            flags: 8,
            page: 1024,
            page_dual: 1024,
            regs_base: 0x4002_2000,
            regs_base_dual_offset: 0,
            size_reg: 0x1FFF_7E0A,
            block: 2,
            sr_bsy_mask: 0x0000_0001,
            sr_error_mask: 0x0000_00F2,
            cr_page_erase: 0x0000_0002,
            cr_mass_erase: 0x0000_0004,
            optr_reg: 0,
            optr_dual_bit: 0,
            optr_dual_bit_small: 0,
            cr_bker: 0,
            max_flash_kb: 1024,
            optr_dual_bit_clear: false,
            dual_above_kb: 0,
            sector_uniform: true,
            control_encoded: false,
            cr_start_bit: 0,
            cr_page_shift: 0,
            cr_completion_bit: 0,
            cr_psize: 0,
            cr_program: 0,
            regs_key: 0,
            regs_status: 0,
            regs_control: 0,
            regs_clear: 0,
        }
    }

    #[test]
    fn a_filled_record_has_nothing_missing() {
        assert!(complete().is_complete());
        assert!(complete().missing_fields().is_empty());
    }

    #[test]
    fn a_family_that_claims_a_control_word_is_held_to_its_positions() {
        // The claim without the numbers is half a description: a start bit at
        // position zero, a sector number at position zero and a register at the
        // block's base are not things the part has, so each is named.
        let mut record = complete();
        record.control_encoded = true;
        let missing = record.missing_fields();
        for field in [
            "cr_start_bit",
            "cr_page_shift",
            "regs_key",
            "regs_status",
            "regs_control",
            "regs_clear",
        ] {
            assert!(missing.contains(&field), "{field} is named: {missing:?}");
        }
        // The completion bit is not on that list: a block that latches no flag
        // says so with a zero, which is a description rather than a gap.
        assert!(!missing.contains(&"cr_completion_bit"), "{missing:?}");
    }

    #[test]
    fn an_empty_field_is_named_rather_than_assumed() {
        // A zero is what the compiler writes when the source did not carry the
        // value, so it has to read as missing and not as a plausible number.
        let mut record = complete();
        record.regs_base = 0;
        record.block = 0;
        let missing = record.missing_fields();
        assert!(missing.contains(&"regs_base"), "{missing:?}");
        assert!(missing.contains(&"block"), "{missing:?}");
        assert!(!record.is_complete());
    }

    #[test]
    fn an_unset_controller_is_missing_rather_than_written_as_f1() {
        let mut record = complete();
        record.controller = 0xff;
        assert!(record.missing_fields().contains(&"controller"));
    }

    /// Clear one mask and check that it, and only it, is reported as missing.
    fn only_missing(field: &str, clear: impl Fn(&mut FamilyRecord)) {
        let mut record = complete();
        clear(&mut record);
        assert_eq!(record.missing_fields(), vec![field], "{field}");
        assert!(!record.is_complete());
    }

    #[test]
    fn an_unset_mask_is_named_rather_than_assumed() {
        // Each mask that selects or reports an operation is reported under its
        // own name: a caller told only that "the controller bits are missing"
        // would fill in the one it heard about.
        only_missing("sr_error_mask", |record| record.sr_error_mask = 0);
        only_missing("cr_page_erase", |record| record.cr_page_erase = 0);
        only_missing("cr_mass_erase", |record| record.cr_mass_erase = 0);
    }

    #[test]
    fn a_busy_mask_of_zero_is_a_description_rather_than_a_gap() {
        // Zero says the wait watches the completion flag, which is the
        // arrangement this driver was written for. Reading it as a gap would
        // park the one controller whose sequence has been checked.
        let mut record = complete();
        record.sr_bsy_mask = 0;
        assert!(record.missing_fields().is_empty(), "{record:?}");
        assert!(record.is_complete());
    }

    #[test]
    fn a_page_of_zero_is_a_gap_only_when_the_part_does_not_name_it() {
        // F0/F1/F3 carry the erase unit on each part's own entry, so a family
        // that says so has no page of its own and is still complete.
        let mut record = complete();
        record.page = 0;
        record.page_dual = 0;
        assert!(record.flags & 0b1000 != 0);
        assert!(record.missing_fields().is_empty(), "{record:?}");
        assert!(record.is_complete());
        // Without that flag nothing says what the erase unit is, so the same
        // zero is a hole.
        record.flags &= !0b1000;
        assert_eq!(record.missing_fields(), vec!["page"]);
        assert!(!record.is_complete());
    }

    #[test]
    fn a_changing_erase_unit_without_its_selecting_bit_is_named() {
        // A family whose two arrangements have different erase units has to say
        // which bit selects one, or the erase takes the wrong unit for the part
        // in front of it.
        let mut record = complete();
        record.page = 4096;
        record.page_dual = 2048;
        assert_eq!(record.missing_fields(), vec!["optr_dual_bit"]);
    }

    #[test]
    fn an_option_bit_without_its_register_or_bank_bit_is_named() {
        // The bit is an index into a register and its meaning is the bank's
        // page number restarting, so both the register and the control bit have
        // to travel with it.
        let mut record = complete();
        record.page = 4096;
        record.page_dual = 2048;
        record.optr_dual_bit = 22;
        assert_eq!(record.missing_fields(), vec!["optr_reg", "cr_bker"]);
        record.optr_reg = 0x4002_2020;
        assert_eq!(record.missing_fields(), vec!["cr_bker"]);
        record.cr_bker = 0x0000_0800;
        assert!(record.missing_fields().is_empty(), "{record:?}");
    }

    #[test]
    fn one_erase_unit_and_no_option_bit_stays_complete() {
        // Every family whose bank count is fixed looks like this; requiring an
        // option bit there would park all of them.
        let mut record = complete();
        record.optr_reg = 0x4002_2020;
        record.optr_dual_bit = 0;
        record.cr_bker = 0;
        assert!(record.missing_fields().is_empty(), "{record:?}");
    }
}
