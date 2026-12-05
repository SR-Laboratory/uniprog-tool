//! Transport-agnostic HAL client for the sidecar adapter protocol.
//!
//! This module is intentionally Tauri-free. It defines the v1 sidecar
//! protocol client ([`SidecarClient`]), the message-level transport trait
//! ([`SidecarTransport`]) and a small framing codec ([`frame`]) for the
//! wire format used by sidecar processes on stdio:
//!
//! ```text
//! +----------------+----------------------+
//! | 4 bytes LE len | UTF-8 JSON payload   |
//! +----------------+----------------------+
//! ```

use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::process::{Child, ChildStdin, Command, Stdio};

/// Current sidecar protocol version.
pub const SIDECAR_PROTOCOL_VERSION: u32 = 1;
/// The version this build speaks: two lengths in the frame, codes in the
/// errors, events during an operation, and bytes beside the JSON.
pub const PULSAR_PROTOCOL_VERSION: u32 = 2;
/// How long an erase may run before the sidecar stops it between erase units.
pub const ERASE_DEADLINE_MS: u64 = 120_000;
/// The same for a program run, which is slower per byte.
pub const PROGRAM_DEADLINE_MS: u64 = 300_000;

/// Error code returned by sidecars when a capability was not declared.
const ERR_CAPABILITY_NOT_EXPOSED: i32 = -32001;
/// Error code returned by sidecars when an adapter/session is busy.
const ERR_BUSY: i32 = -32002;

/// A message-level transport for sidecar protocol frames.
///
/// Implementations are responsible for their own wire framing (for example
/// the 4-byte little-endian length prefix used over stdio). `send` delivers
/// one complete payload and `recv` returns the next complete payload.
pub trait SidecarTransport: Send {
    fn send(&mut self, bytes: &[u8]) -> Result<(), String>;
    /// Send one frame whose JSON travels with a data segment beside it.
    ///
    /// A transport that cannot carry the second section says so rather than
    /// dropping it: a caller that believes its bytes travelled is worse off
    /// than one that gets an error.
    fn send_with_data(&mut self, _json: &[u8], _data: &[u8]) -> Result<(), String> {
        Err("this transport cannot carry a data segment".to_string())
    }
    fn recv(&mut self) -> Result<Vec<u8>, String>;
    /// Receive one frame together with the data segment beside its JSON.
    ///
    /// A transport that carries only one section returns the JSON and no data,
    /// which is what a reply that has none looks like.
    fn recv_with_data(&mut self) -> Result<(Vec<u8>, Vec<u8>), String> {
        Ok((self.recv()?, Vec::new()))
    }
    /// Receive with a deadline. A transport that cannot wait ignores it.
    fn recv_with_data_timeout(
        &mut self,
        _timeout: std::time::Duration,
    ) -> Result<(Vec<u8>, Vec<u8>), String> {
        self.recv_with_data()
    }
    /// The child's input, when this transport owns one, for a cancel to use.
    fn stdin_handle(&self) -> Option<std::sync::Arc<std::sync::Mutex<Option<ChildStdin>>>> {
        None
    }
}

/// How a part's debug port has to be addressed.
///
/// The three fields travel with every request because they are properties of
/// the part, not of the adapter, and a wrong combination simply produces no
/// answer rather than an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SwdPortShape {
    /// `"adiv5"` or `"adiv6"`.
    pub address_space: &'static str,
    /// Access port number. Zero for most parts; the RP2350 uses 0x2000.
    pub ap_number: u32,
    /// `"switch"` for a port that powers up in JTAG mode, `"dormant"` for one
    /// that needs the longer wake sequence.
    pub wake: &'static str,
    /// Clear a latched error around every access port transfer.
    pub clear_errors_each_transfer: bool,
}

impl SwdPortShape {
    /// ADIv5, port zero, plain switch sequence.
    pub const fn adiv5() -> Self {
        Self {
            address_space: "adiv5",
            ap_number: 0,
            wake: "switch",
            clear_errors_each_transfer: false,
        }
    }

    /// ADIv6, port zero, plain switch sequence.
    pub const fn adiv6() -> Self {
        Self {
            address_space: "adiv6",
            ap_number: 0,
            wake: "switch",
            clear_errors_each_transfer: true,
        }
    }

    /// ADIv6 with a non-zero port number, as the RP2350 needs.
    pub const fn adiv6_port(ap_number: u32) -> Self {
        Self {
            address_space: "adiv6",
            ap_number,
            wake: "switch",
            clear_errors_each_transfer: false,
        }
    }

    /// Build a shape from the values a caller carries around.
    ///
    /// The strings come back from an earlier identification, so this rejects
    /// anything unrecognised rather than silently falling back to a default.
    pub fn custom_from(
        address_space: &str,
        ap_number: u32,
        wake: &str,
        clear_errors_each_transfer: bool,
    ) -> Result<Self, String> {
        let space: &'static str = match address_space {
            "adiv5" => "adiv5",
            "adiv6" => "adiv6",
            other => return Err(format!("unknown address space: {other}")),
        };
        let wake: &'static str = match wake {
            "switch" => "switch",
            "dormant" => "dormant",
            other => return Err(format!("unknown wake sequence: {other}")),
        };
        Ok(Self {
            address_space: space,
            ap_number,
            wake,
            clear_errors_each_transfer,
        })
    }
}

/// One family's flash controller description, as an internal-flash operation
/// carries it.
///
/// The sidecar keeps no family table of its own: the layer that read the
/// library sends every number the erase and program paths act on. The numbers
/// are the ones the library holds for the family — the controller code, the
/// register base, the programming width and the three masks — so a description
/// that is incomplete is refused by the sidecar rather than filled in. The
/// family's device id and the claim that it was checked on a part travel with
/// them: the sidecar names the family by the id, and reports the claim instead
/// of acting on it.
///
/// A family whose controller assembles its whole control word per part sends
/// the positions that word is built from as well: the start bit, the position
/// of the sector number, the parallelism field, the programming word and the
/// four register offsets. Those are required for such a family, because the
/// controller answers with no fixed start bit and no fixed programming select —
/// a description that reaches the sidecar without them would erase through a
/// word with nothing to start it. A family whose controller answers with fixed
/// bits carries zeroes there, and the sidecar does not read them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FlashFamily {
    /// Controller code: 0 F1, 1 F2, 2 Lx, 3 L4, 4 H7.
    pub controller: u8,
    /// Base of the flash register block.
    pub regs_base: u32,
    /// How many banks the part presents: one, or two.
    pub banks: u32,
    /// Bytes added to `regs_base` to reach the second bank's registers, or zero
    /// for a part whose banks share one block.
    pub regs_base_dual_offset: u32,
    /// Bytes written per programming step.
    pub block: u32,
    /// Status bits that are set while the controller is working.
    pub sr_bsy_mask: u32,
    /// Status bits that mean an operation failed.
    pub sr_error_mask: u32,
    /// Control bits that select a page or sector erase.
    pub cr_page_erase: u32,
    /// Erase unit when the part reports one bank.
    pub page: u32,
    /// Erase unit when it reports two.
    pub page_dual: u32,
    /// Address of the register that reports the part's flash capacity, in KiB.
    pub size_reg: u32,
    /// Largest capacity the family has, in KiB.
    pub max_flash_kb: u32,
    /// Address of the register that holds the part's stored option word.
    pub optr_reg: u32,
    /// Bit of that word that selects the two-bank arrangement.
    pub optr_dual_bit: u8,
    /// Bit that selects it on the family's smaller capacities, or zero.
    pub optr_dual_bit_small: u8,
    /// Whether that bit selects the arrangement by reading clear.
    pub optr_dual_bit_clear: bool,
    /// Capacity above which the part is always in the two-bank arrangement.
    pub dual_above_kb: u32,
    /// Control bit that names the second bank, or zero.
    pub cr_bker: u32,
    /// Bit position that starts an operation in a control word the family
    /// assembles, or zero for a family whose controller answers with fixed bits.
    pub cr_start_bit: u8,
    /// Bit position the sector number starts at in that word.
    pub cr_page_shift: u8,
    /// Status bit that reports a finished operation, zero where the block
    /// reports it by clearing its busy flag.
    pub cr_completion_bit: u8,
    /// Parallelism bits that word carries, zero where the encoding drops them.
    pub cr_psize: u32,
    /// The whole control word that selects programming.
    pub cr_program: u32,
    /// Offset of the key register from the family's register base.
    pub regs_key: u8,
    /// Offset of the status register the wait reads.
    pub regs_status: u8,
    /// Offset of the control register the erase writes.
    pub regs_control: u8,
    /// Offset of the register the latched flags are written back to.
    pub regs_clear: u8,
    /// Whether one erase unit covers the whole part at one size.
    pub sector_uniform: bool,
    /// Device id the library files this description under.
    ///
    /// It is identity rather than a number the erase acts on, and it travels so
    /// the sidecar can name the family it is working on: the sidecar keeps no
    /// table, so without it the only thing it could name is a register block.
    pub device_id: u32,
    /// Whether the family has been checked on a part.
    ///
    /// A report that travels with the operation: the erase and the program path
    /// run the same sequence whichever way it answers, and the sidecar says so
    /// in its log rather than changing what it does.
    pub verified_on_hardware: bool,
}

impl FlashFamily {
    /// The object sent inside an operation.
    fn to_op(self) -> Value {
        json!({
            "controller": self.controller,
            "regs_base": self.regs_base,
            "banks": self.banks,
            "regs_base_dual_offset": self.regs_base_dual_offset,
            "block": self.block,
            "sr_bsy_mask": self.sr_bsy_mask,
            "sr_error_mask": self.sr_error_mask,
            "cr_page_erase": self.cr_page_erase,
            "page": self.page,
            "page_dual": self.page_dual,
            "size_reg": self.size_reg,
            "max_flash_kb": self.max_flash_kb,
            "optr_reg": self.optr_reg,
            "optr_dual_bit": self.optr_dual_bit,
            "optr_dual_bit_small": self.optr_dual_bit_small,
            "optr_dual_bit_clear": self.optr_dual_bit_clear,
            "dual_above_kb": self.dual_above_kb,
            "cr_bker": self.cr_bker,
            "cr_start_bit": self.cr_start_bit,
            "cr_page_shift": self.cr_page_shift,
            "cr_completion_bit": self.cr_completion_bit,
            "cr_psize": self.cr_psize,
            "cr_program": self.cr_program,
            "regs_key": self.regs_key,
            "regs_status": self.regs_status,
            "regs_control": self.regs_control,
            "regs_clear": self.regs_clear,
            "sector_uniform": self.sector_uniform,
            "device_id": self.device_id,
            "verified_on_hardware": self.verified_on_hardware,
        })
    }
}

/// A device reported by a sidecar `probe`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SidecarDevice {
    pub id: String,
    pub kind: String,
    pub detail: String,
}

impl SidecarDevice {
    /// True when this device is the debug-capable adapter.
    ///
    /// Debug parts are offered only on an adapter that reports this kind, which
    /// is what keeps them out of reach on anything else.
    pub fn supports_swd(&self) -> bool {
        self.kind == "ch347f" && self.id.starts_with("swd:")
    }
}

/// A handle that can stop the request a client is waiting on.
pub struct CancelHandle {
    stdin: std::sync::Arc<std::sync::Mutex<Option<ChildStdin>>>,
    ids: std::sync::Arc<std::sync::atomic::AtomicU64>,
    task: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl CancelHandle {
    /// Ask the sidecar to stop the request in flight.
    ///
    /// The sidecar does not answer this request: the reply the caller waits for
    /// is the one the operation sends when it stops.
    pub fn cancel(&self) -> Result<(), String> {
        let task = self.task.load(std::sync::atomic::Ordering::Relaxed);
        if task == 0 {
            return Ok(());
        }
        let id = self.ids.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let request = json!({ "id": id, "method": "cancel", "params": { "task": task } });
        let bytes = serde_json::to_vec(&request)
            .map_err(|e| format!("failed to encode the cancel request: {e}"))?;
        let mut guard = self
            .stdin
            .lock()
            .map_err(|_| "sidecar stdin lock poisoned".to_string())?;
        let stdin = guard
            .as_mut()
            .ok_or_else(|| "sidecar stdin is not connected".to_string())?;
        frame::write_frame(stdin, &bytes)?;
        std::io::Write::flush(stdin).map_err(|e| format!("failed to flush the cancel: {e}"))
    }
}

/// Transport-agnostic JSON-RPC 2.0 style client for one sidecar adapter.
pub struct SidecarClient {
    transport: Box<dyn SidecarTransport>,
    /// The id the next request takes.
    ///
    /// Shared with every cancel handle, so a cancel is a request of its own and
    /// cannot reuse the id of the call it is stopping.
    ids: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// The request this client is waiting on, zero when it is not waiting.
    task: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// The device each open session belongs to.
    ///
    /// The sidecar owns the session table; this client only holds a handle. The
    /// mapping is what lets a handle that the sidecar no longer knows be opened
    /// again without asking the caller to track device ids as well.
    sessions: std::collections::HashMap<String, String>,
    /// The data segment of the last received frame, when it carried one.
    pending_data: Vec<u8>,
    /// How long to wait for one answer, when a caller sets a bound.
    request_timeout: Option<std::time::Duration>,
    /// Whether the sidecar takes an operation named at the top level.
    flat_operations: bool,
}

impl SidecarClient {
    pub fn new(transport: Box<dyn SidecarTransport>) -> Self {
        Self {
            transport,
            ids: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(1)),
            task: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            sessions: std::collections::HashMap::new(),
            pending_data: Vec::new(),
            request_timeout: None,
            flat_operations: false,
        }
    }

    /// Bound how long one request may wait for its answer.
    pub fn set_request_timeout(&mut self, timeout: std::time::Duration) {
        self.request_timeout = Some(timeout);
    }

    /// A handle that can stop the request this client is waiting on.
    ///
    /// It writes on the sidecar's own input, which is why it works while this
    /// client is blocked: the handle does not borrow anything of the client's.
    pub fn cancel_handle(&self) -> Option<CancelHandle> {
        let stdin = self.transport.stdin_handle()?;
        Some(CancelHandle {
            stdin,
            ids: std::sync::Arc::clone(&self.ids),
            task: std::sync::Arc::clone(&self.task),
        })
    }

    /// The method name an operation travels under, given the sidecar's shape.
    fn operation_method(&self, flat: &'static str) -> &'static str {
        if self.flat_operations {
            flat
        } else {
            "execute"
        }
    }

    /// The parameters for one operation in whichever shape the sidecar speaks.
    fn operation_params(&self, session_id: &str, nested_name: &str, mut fields: Value) -> Value {
        if self.flat_operations {
            fields["session_id"] = json!(session_id);
            return fields;
        }
        fields["op"] = json!(nested_name);
        json!({ "session_id": session_id, "op": fields })
    }

    /// Perform the `handshake` method and verify the protocol version.
    pub fn handshake(
        &mut self,
        name: &str,
        version: &str,
        capabilities: &upt_plugin::CapabilitySet,
    ) -> Result<(), String> {
        let params = json!({
            "name": name,
            "version": version,
            "plugin_api": upt_plugin::PLUGIN_API_VERSION,
            "capabilities": capabilities,
        });
        let result = self.request("handshake", params)?;
        // Pulsar announces itself as a major version; the older single number is
        // still read, so a sidecar that has not moved yet is accepted on the
        // version it does report.
        match result.pointer("/protocol/major").and_then(Value::as_u64) {
            Some(major) if major == u64::from(PULSAR_PROTOCOL_VERSION) => {}
            Some(other) => {
                return Err(format!(
                    "sidecar speaks protocol {other}, this build speaks {PULSAR_PROTOCOL_VERSION}"
                ));
            }
            None => {
                let protocol_version = result
                    .get("protocol_version")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| "handshake response names no protocol".to_string())?;
                if protocol_version != u64::from(SIDECAR_PROTOCOL_VERSION) {
                    return Err(format!(
                        "unsupported sidecar protocol version {protocol_version} (expected {SIDECAR_PROTOCOL_VERSION})"
                    ));
                }
            }
        }
        // What the manifest requires has to be there before the first request: a
        // capability found missing at the handshake is a configuration error;
        // found missing mid-operation, it is a corrupted chip.
        if capabilities.spi.is_some() {
            let Some(spi) = result.pointer("/capabilities/spi") else {
                return Err("capability_missing: spi".to_string());
            };
            if spi.get("max_frame").and_then(Value::as_u64).is_none() {
                return Err("capability_missing: spi.max_frame".to_string());
            }
        }
        self.flat_operations = result
            .pointer("/capabilities/flat_operations")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        Ok(())
    }

    /// Ask the sidecar to report its candidate devices.
    pub fn probe(&mut self) -> Result<Vec<SidecarDevice>, String> {
        #[derive(Deserialize)]
        struct ProbeResult {
            devices: Vec<SidecarDevice>,
        }

        let result = self.request("probe", json!({}))?;
        let probe_result: ProbeResult =
            serde_json::from_value(result).map_err(|e| format!("invalid probe response: {e}"))?;
        Ok(probe_result.devices)
    }

    /// Open a session for `device_id` and return the session id.
    pub fn open(&mut self, device_id: &str) -> Result<String, String> {
        let result = self.request("open", json!({ "device_id": device_id }))?;
        let session_id = result
            .get("session_id")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| "open response missing session_id".to_string())?;
        self.sessions
            .insert(session_id.clone(), device_id.to_string());
        Ok(session_id)
    }

    /// Close a session.
    pub fn close(&mut self, session_id: &str) -> Result<(), String> {
        let _ = self.request("close", json!({ "session_id": session_id }))?;
        self.sessions.remove(session_id);
        Ok(())
    }

    /// SPI full-duplex transaction: clock `write_bytes` out while capturing
    /// `read_len` bytes from the adapter.
    pub fn spi_transact(
        &mut self,
        session_id: &str,
        write_bytes: &[u8],
        read_len: usize,
    ) -> Result<Vec<u8>, String> {
        let op = json!({
            "op": "spi_transact",
            "write_b64": STANDARD.encode(write_bytes),
            "read_len": read_len,
        });
        let result = self.execute(session_id, &op)?;
        let data_b64 = result
            .get("data_b64")
            .and_then(Value::as_str)
            .ok_or_else(|| "spi_transact response missing data_b64".to_string())?;
        STANDARD
            .decode(data_b64)
            .map_err(|e| format!("invalid base64 in spi_transact response: {e}"))
    }

    /// Generic `execute` call. `op` must be a JSON object such as
    /// `{"op":"spi_transact","write_b64":"...","read_len":4}`.
    pub fn execute(&mut self, session_id: &str, op: &Value) -> Result<Value, String> {
        if !op.is_object() {
            return Err("execute op must be a JSON object".to_string());
        }
        self.request("execute", json!({ "session_id": session_id, "op": op }))
    }

    /// `execute`, returning the data segment of its answer when it carried one.
    pub fn execute_with_data(
        &mut self,
        session_id: &str,
        op: &Value,
    ) -> Result<(Value, Vec<u8>), String> {
        let value = self.execute(session_id, op)?;
        Ok((value, std::mem::take(&mut self.pending_data)))
    }

    /// Generic `execute` that also receives the operation's progress events.
    pub fn execute_with_events(
        &mut self,
        session_id: &str,
        op: &Value,
        events: &mut dyn FnMut(&Value),
    ) -> Result<Value, String> {
        if !op.is_object() {
            return Err("execute op must be a JSON object".to_string());
        }
        self.request_with_events(
            "execute",
            json!({ "session_id": session_id, "op": op }),
            events,
        )
    }

    // -- debug path --------------------------------------------------------

    /// Put the adapter into debug mode at the given clock divider, where 0
    /// selects the fastest setting and 1 selects 1 MHz.
    pub fn swd_enter(&mut self, session_id: &str, divider: u16) -> Result<(), String> {
        let op = json!({ "op": "swd_enter", "divider": divider });
        self.execute(session_id, &op).map(|_| ())
    }

    /// Read the port identification word for the given port shape.
    ///
    /// A shape the part does not use simply produces no answer, so callers may
    /// walk through the candidates without disturbing anything.
    pub fn swd_identify(&mut self, session_id: &str, shape: &SwdPortShape) -> Result<u32, String> {
        let op = json!({
            "op": "swd_identify",
            "address_space": shape.address_space,
            "ap_number": shape.ap_number,
            "wake": shape.wake,
            "clear_errors_each_transfer": shape.clear_errors_each_transfer,
        });
        let result = self.execute(session_id, &op)?;
        result
            .get("device_id")
            .and_then(Value::as_u64)
            .map(|value| value as u32)
            .ok_or_else(|| "swd_identify response missing device_id".to_string())
    }

    /// Power both debug domains and clear any latched error.
    pub fn swd_power_up(&mut self, session_id: &str) -> Result<(), String> {
        let op = json!({ "op": "swd_power_up" });
        self.execute(session_id, &op).map(|_| ())
    }

    /// Read one word of target memory.
    pub fn swd_read_word(&mut self, session_id: &str, address: u32) -> Result<u32, String> {
        let op = json!({ "op": "swd_read_word", "address": address });
        let result = self.execute(session_id, &op)?;
        result
            .get("value")
            .and_then(Value::as_u64)
            .map(|value| value as u32)
            .ok_or_else(|| "swd_read_word response missing value".to_string())
    }

    /// Write one word of target memory.
    pub fn swd_write_word(
        &mut self,
        session_id: &str,
        address: u32,
        value: u32,
    ) -> Result<(), String> {
        let op = json!({ "op": "swd_write_word", "address": address, "value": value });
        self.execute(session_id, &op).map(|_| ())
    }

    /// Read a run of words, returned as little-endian bytes.
    pub fn swd_read_memory(
        &mut self,
        session_id: &str,
        address: u32,
        length: usize,
    ) -> Result<Vec<u8>, String> {
        let op = json!({
            "op": "swd_read_memory",
            "address": address,
            "length": length,
            "data": { "inline": true },
        });
        let (result, data) = self.execute_with_data(session_id, &op)?;
        if let Some(declared) = result.pointer("/data/inline").and_then(Value::as_u64) {
            if declared as usize == data.len() {
                return Ok(data);
            }
            return Err(format!(
                "swd_read_memory answered {declared} inline bytes but sent {}",
                data.len()
            ));
        }
        let data_b64 = result
            .get("data_b64")
            .and_then(Value::as_str)
            .ok_or_else(|| "swd_read_memory response missing data_b64".to_string())?;
        STANDARD
            .decode(data_b64)
            .map_err(|e| format!("invalid base64 in swd_read_memory response: {e}"))
    }

    /// Read a run of words with several travelling in one packet.
    ///
    /// Returns little-endian bytes. This is the bulk path: the per-word
    /// operation costs seven exchanges per word, which is unusable for a whole
    /// part.
    pub fn swd_read_words(
        &mut self,
        session_id: &str,
        address: u32,
        count: usize,
    ) -> Result<Vec<u8>, String> {
        let op = json!({
            "op": "swd_read_words",
            "address": address,
            "count": count,
            "data": { "inline": true },
        });
        let (result, data) = self.execute_with_data(session_id, &op)?;
        if let Some(declared) = result.pointer("/data/inline").and_then(Value::as_u64) {
            if declared as usize == data.len() {
                return Ok(data);
            }
            return Err(format!(
                "swd_read_words answered {declared} inline bytes but sent {}",
                data.len()
            ));
        }
        let data_b64 = result
            .get("data_b64")
            .and_then(Value::as_str)
            .ok_or_else(|| "swd_read_words response missing data_b64".to_string())?;
        STANDARD
            .decode(data_b64)
            .map_err(|e| format!("invalid base64 in swd_read_words response: {e}"))
    }

    /// Erase pages of an internal flash.
    ///
    /// When `family` is given, the operation carries that family's controller,
    /// register base, programming width and masks, and the sidecar builds its
    /// register block from those numbers. Without it the sidecar keeps the
    /// default block it has always used.
    pub fn swd_erase_internal(
        &mut self,
        session_id: &str,
        address: u32,
        length: usize,
        page_size: usize,
        family: Option<&FlashFamily>,
    ) -> Result<usize, String> {
        let mut fields = json!({
            "address": address,
            "length": length,
            "page_size": page_size,
            "deadline_ms": ERASE_DEADLINE_MS,
        });
        if let Some(family) = family {
            fields["family"] = family.to_op();
        }
        let params = self.operation_params(session_id, "swd_erase_internal", fields);
        let method = self.operation_method("swd.erase");
        let result = self.request(method, params)?;
        Ok(result.get("erased").and_then(Value::as_u64).unwrap_or(0) as usize)
    }

    /// Program an internal flash, with the part doing the writing.
    ///
    /// Returns the number of bytes written. `family` travels the same way it
    /// does for an erase; without it the sidecar uses its default description.
    pub fn swd_program_internal(
        &mut self,
        session_id: &str,
        address: u32,
        data: &[u8],
        page_size: usize,
        family: Option<&FlashFamily>,
    ) -> Result<usize, String> {
        self.program_internal(
            session_id,
            address,
            data,
            page_size,
            family,
            false,
            &mut |_| {},
        )
    }

    /// One programming request, with its bytes in the frame's data segment.
    ///
    /// The image no longer travels base64-encoded inside the JSON: that spent a
    /// third more bytes on the wire and two copies on each side. The JSON
    /// declares the length it sends and the sidecar checks the two agree before
    /// it writes anything.
    #[allow(clippy::too_many_arguments)] // each argument is one parameter of the request
    fn program_internal(
        &mut self,
        session_id: &str,
        address: u32,
        data: &[u8],
        page_size: usize,
        family: Option<&FlashFamily>,
        progress: bool,
        on_event: &mut dyn FnMut(&Value),
    ) -> Result<usize, String> {
        let mut fields = json!({
            "address": address,
            "page_size": page_size,
            "data": { "inline": data.len() },
            "deadline_ms": PROGRAM_DEADLINE_MS,
        });
        if progress {
            fields["progress"] = json!(true);
        }
        if let Some(family) = family {
            fields["family"] = family.to_op();
        }
        let params = self.operation_params(session_id, "swd_program_internal", fields);
        let method = self.operation_method("swd.program");
        let result = self.request_with_data_and_events(method, params, data, on_event)?;
        Ok(result.get("written").and_then(Value::as_u64).unwrap_or(0) as usize)
    }

    /// Erase pages, reporting each page as it completes.
    pub fn swd_erase_internal_with_progress(
        &mut self,
        session_id: &str,
        address: u32,
        length: usize,
        page_size: usize,
        family: Option<&FlashFamily>,
        on_progress: &mut dyn FnMut(usize, usize),
    ) -> Result<usize, String> {
        let mut fields = json!({
            "address": address,
            "length": length,
            "page_size": page_size,
            "progress": true,
            "deadline_ms": ERASE_DEADLINE_MS,
        });
        if let Some(family) = family {
            fields["family"] = family.to_op();
        }
        let params = self.operation_params(session_id, "swd_erase_internal", fields);
        let method = self.operation_method("swd.erase");
        let mut events = |event: &Value| report_progress(event, on_progress);
        let result = self.request_with_events(method, params, &mut events)?;
        Ok(result.get("erased").and_then(Value::as_u64).unwrap_or(0) as usize)
    }

    /// Program a run, reporting each programming step as it completes.
    pub fn swd_program_internal_with_progress(
        &mut self,
        session_id: &str,
        address: u32,
        data: &[u8],
        page_size: usize,
        family: Option<&FlashFamily>,
        on_progress: &mut dyn FnMut(usize, usize),
    ) -> Result<usize, String> {
        let mut events = |event: &Value| report_progress(event, on_progress);
        self.program_internal(
            session_id,
            address,
            data,
            page_size,
            family,
            true,
            &mut events,
        )
    }

    /// Move bytes through the target's own SPI bridge.
    ///
    /// This is how the external flash of a part that exposes one is reached:
    /// the bytes are serial flash commands, and the reply is the device's
    /// answer. Chip select is held for the whole exchange.
    pub fn swd_spi_transfer(
        &mut self,
        session_id: &str,
        tx: &[u8],
        dummy_len: usize,
        rx_len: usize,
    ) -> Result<Vec<u8>, String> {
        let op = json!({
            "op": "swd_spi_transfer",
            "tx_b64": STANDARD.encode(tx),
            "dummy_len": dummy_len,
            "rx_len": rx_len,
        });
        let result = self.execute(session_id, &op)?;
        let rx_b64 = result
            .get("rx_b64")
            .and_then(Value::as_str)
            .ok_or_else(|| "swd_spi_transfer response missing rx_b64".to_string())?;
        STANDARD
            .decode(rx_b64)
            .map_err(|e| format!("invalid base64 in swd_spi_transfer response: {e}"))
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.request_with_events(method, params, &mut |_| {})
    }

    /// Send one request and read until its own answer arrives.
    ///
    /// Event frames — progress from a long operation — are handed to `events`
    /// and are not the answer: a client that read exactly one frame would take
    /// the first event for the reply. They carry the id of the request they
    /// belong to, which is how the two are told apart on one stream.
    fn request_with_events(
        &mut self,
        method: &str,
        params: Value,
        events: &mut dyn FnMut(&Value),
    ) -> Result<Value, String> {
        self.request_with_data_and_events(method, params, &[], events)
    }

    /// Send one request, and open the session again once if the sidecar says it
    /// no longer knows the handle.
    ///
    /// The session table lives in the sidecar; this client holds a handle. A
    /// handle the sidecar dropped — after a shutdown, a restart, or a session it
    /// closed on its own — is not a dead end: it is reopened and the request is
    /// sent once more, which is what keeps a stale cache from turning into a
    /// connection that can never work again.
    fn request_with_data_and_events(
        &mut self,
        method: &str,
        params: Value,
        data: &[u8],
        events: &mut dyn FnMut(&Value),
    ) -> Result<Value, String> {
        match self.request_once(method, params.clone(), data, events) {
            Err(error) if error.starts_with("not_open") => {
                let device_id = params
                    .get("session_id")
                    .and_then(Value::as_str)
                    .and_then(|session| self.sessions.get(session))
                    .cloned();
                let Some(device_id) = device_id else {
                    return Err(error);
                };
                self.open(&device_id)?;
                self.request_once(method, params, data, events)
            }
            other => other,
        }
    }

    /// One request and its answer, with no recovery of its own.
    fn request_once(
        &mut self,
        method: &str,
        params: Value,
        data: &[u8],
        events: &mut dyn FnMut(&Value),
    ) -> Result<Value, String> {
        let id = self.ids.fetch_add(1, std::sync::atomic::Ordering::Relaxed);

        let request = json!({ "id": id, "method": method, "params": params });
        let payload = serde_json::to_vec(&request)
            .map_err(|e| format!("failed to encode '{method}' request: {e}"))?;
        if data.is_empty() {
            self.transport
                .send(&payload)
                .map_err(|e| format!("failed to send '{method}' request: {e}"))?;
        } else {
            self.transport
                .send_with_data(&payload, data)
                .map_err(|e| format!("failed to send '{method}' request: {e}"))?;
        }

        let mut skipped = 0usize;
        self.task.store(id, std::sync::atomic::Ordering::Relaxed);
        loop {
            let received = match self.request_timeout {
                Some(timeout) => self.transport.recv_with_data_timeout(timeout),
                None => self.transport.recv_with_data(),
            };
            let (response_payload, response_data) =
                received.map_err(|e| format!("failed to receive '{method}' response: {e}"))?;
            let response: Value = serde_json::from_slice(&response_payload)
                .map_err(|e| format!("invalid JSON in '{method}' response: {e}"))?;

            if response.get("kind").and_then(Value::as_str) == Some("evt") {
                events(&response);
                continue;
            }
            self.task.store(0, std::sync::atomic::Ordering::Relaxed);
            // The answer's own bytes, when it carried any.
            self.pending_data = response_data;

            let response_id = response
                .get("id")
                .and_then(Value::as_u64)
                .ok_or_else(|| format!("'{method}' response missing numeric id"))?;
            if response_id != id {
                // A late answer to an operation that was given up on. The
                // stream is still on a frame boundary, so it is skipped rather
                // than treated as a desync; a run of them is a desync.
                skipped += 1;
                if skipped > 8 {
                    return Err(format!(
                        "'{method}' kept receiving other requests' answers: expected {id}, \
                         got {response_id}"
                    ));
                }
                continue;
            }

            if let Some(error) = response.get("error") {
                return Err(parse_sidecar_error(error).to_string());
            }

            return response
                .get("result")
                .cloned()
                .ok_or_else(|| format!("'{method}' response missing result"));
        }
    }
}

/// A real child-process transport that speaks framed JSON on the child's
/// stdin/stdout. Stderr is inherited so sidecar debug logs stay visible.
type FrameQueue = std::sync::mpsc::Receiver<Result<(Vec<u8>, Vec<u8>), String>>;

pub struct ChildTransport {
    child: Child,
    /// Shared so a cancel can be written while a request waits for its answer.
    stdin: std::sync::Arc<std::sync::Mutex<Option<ChildStdin>>>,
    /// Frames read by the thread that owns the child's output.
    ///
    /// Reading on this side of a channel is what lets a caller stop waiting
    /// without abandoning bytes: the thread keeps consuming the pipe, so the
    /// next request starts on a frame boundary even if the previous answer
    /// arrives late.
    frames: FrameQueue,
}

impl ChildTransport {
    /// Spawn `program` with `args` as a sidecar process.
    ///
    /// The child is started with piped stdin/stdout. Stderr is inherited when
    /// the parent has attached a debug console (`UNIPROG_DEBUG_CONSOLE=1`);
    /// otherwise it is discarded and, on Windows, the child is created with
    /// `CREATE_NO_WINDOW` so no console flashes at startup.
    pub fn spawn_child(program: &str, args: &[String]) -> Result<Self, String> {
        let mut command = Command::new(program);
        command.args(args);
        command.stdin(Stdio::piped());
        command.stdout(Stdio::piped());

        let debug_console = std::env::var_os("UNIPROG_DEBUG_CONSOLE").is_some();
        if debug_console {
            command.stderr(Stdio::inherit());
        } else {
            command.stderr(Stdio::null());
        }

        #[cfg(windows)]
        if !debug_console {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }

        let mut child = command
            .spawn()
            .map_err(|e| format!("failed to spawn sidecar process '{program}': {e}"))?;
        let stdin = std::sync::Arc::new(std::sync::Mutex::new(child.stdin.take()));
        let stdout = child.stdout.take().ok_or_else(|| {
            let _ = child.kill();
            let _ = child.wait();
            "failed to capture sidecar stdout pipe".to_string()
        })?;

        let (sender, frames) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut stdout = stdout;
            loop {
                match frame::read_frame(&mut stdout) {
                    Ok(frame) => {
                        if sender.send(Ok((frame.json, frame.data))).is_err() {
                            break;
                        }
                    }
                    Err(error) => {
                        let _ = sender.send(Err(format!("sidecar frame read failed: {error}")));
                        break;
                    }
                }
            }
        });

        Ok(Self {
            child,
            stdin,
            frames,
        })
    }

    /// The next frame, optionally giving up after `timeout`.
    fn recv_frame(
        &mut self,
        timeout: Option<std::time::Duration>,
    ) -> Result<(Vec<u8>, Vec<u8>), String> {
        match timeout {
            Some(timeout) => self
                .frames
                .recv_timeout(timeout)
                .map_err(|error| match error {
                    std::sync::mpsc::RecvTimeoutError::Timeout => {
                        "the sidecar did not answer in time".to_string()
                    }
                    std::sync::mpsc::RecvTimeoutError::Disconnected => {
                        "the sidecar closed its output".to_string()
                    }
                })?,
            None => self
                .frames
                .recv()
                .map_err(|_| "the sidecar closed its output".to_string())?,
        }
    }
}

impl SidecarTransport for ChildTransport {
    fn send(&mut self, bytes: &[u8]) -> Result<(), String> {
        let mut guard = self
            .stdin
            .lock()
            .map_err(|_| "sidecar stdin lock poisoned".to_string())?;
        let stdin = guard
            .as_mut()
            .ok_or_else(|| "sidecar stdin is not connected".to_string())?;
        frame::write_frame(stdin, bytes)
    }

    fn send_with_data(&mut self, json: &[u8], data: &[u8]) -> Result<(), String> {
        let mut guard = self
            .stdin
            .lock()
            .map_err(|_| "sidecar stdin lock poisoned".to_string())?;
        let stdin = guard
            .as_mut()
            .ok_or_else(|| "sidecar stdin is not connected".to_string())?;
        frame::write_frame_with_data(stdin, json, data)
    }

    fn stdin_handle(&self) -> Option<std::sync::Arc<std::sync::Mutex<Option<ChildStdin>>>> {
        Some(std::sync::Arc::clone(&self.stdin))
    }

    fn recv_with_data(&mut self) -> Result<(Vec<u8>, Vec<u8>), String> {
        self.recv_frame(None)
    }

    fn recv_with_data_timeout(
        &mut self,
        timeout: std::time::Duration,
    ) -> Result<(Vec<u8>, Vec<u8>), String> {
        self.recv_frame(Some(timeout))
    }

    fn recv(&mut self) -> Result<Vec<u8>, String> {
        let (json, data) = self.recv_frame(None)?;
        // Nothing reads a data segment yet; a frame that carried one is
        // reported rather than silently stripped, so a caller cannot believe
        // bytes travelled when they were dropped on arrival.
        if !data.is_empty() {
            return Err(format!(
                "a frame carried a {} byte data segment, which this build does not read",
                data.len()
            ));
        }
        Ok(json)
    }
}

impl Drop for ChildTransport {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Spawn a sidecar adapter process and perform the protocol handshake.
pub fn spawn_sidecar(
    program: &str,
    args: &[String],
    name: &str,
    version: &str,
    capabilities: &upt_plugin::CapabilitySet,
) -> Result<SidecarClient, String> {
    let transport = ChildTransport::spawn_child(program, args)?;
    let mut client = SidecarClient::new(Box::new(transport));
    client.handshake(name, version, capabilities)?;
    Ok(client)
}

/// One error as the sidecar reported it.
///
/// The code is the stable part: a caller branches on it instead of reading the
/// sentence beside it, and the sentence may change without that being a
/// compatibility event.
#[derive(Debug, Clone, PartialEq)]
pub struct SidecarError {
    pub code: String,
    pub retryable: bool,
    pub detail: String,
    pub context: Value,
}

impl std::fmt::Display for SidecarError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.detail)
    }
}

/// The token a numeric code printed before codes became strings.
fn legacy_code_token(code: i64) -> &'static str {
    if code == i64::from(ERR_CAPABILITY_NOT_EXPOSED) {
        "CAPABILITY_NOT_EXPOSED"
    } else if code == i64::from(ERR_BUSY) {
        "BUSY"
    } else {
        "SERVER_ERROR"
    }
}

/// Read one error object, in either shape a sidecar speaks.
///
/// A string `code` is the current form and carries its own retryability and
/// context. A numeric one is the older form, kept readable while the sidecars
/// that still send it are converted; it maps to the token it used to print, so
/// a caller sees no change in the text.
fn parse_sidecar_error(error: &Value) -> SidecarError {
    let detail = error
        .get("detail")
        .and_then(Value::as_str)
        .or_else(|| error.get("message").and_then(Value::as_str))
        .unwrap_or("unknown error")
        .to_string();
    match error.get("code") {
        Some(Value::String(code)) => SidecarError {
            code: code.clone(),
            retryable: error
                .get("retryable")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            detail,
            context: error.get("context").cloned().unwrap_or(Value::Null),
        },
        Some(Value::Number(code)) => {
            let code = code.as_i64().unwrap_or(0);
            SidecarError {
                code: legacy_code_token(code).to_string(),
                retryable: code == i64::from(ERR_BUSY),
                detail,
                context: Value::Null,
            }
        }
        _ => SidecarError {
            code: "SERVER_ERROR".to_string(),
            retryable: false,
            detail,
            context: Value::Null,
        },
    }
}

/// Hand one progress event to a caller's counter, when that is what arrived.
fn report_progress(event: &Value, on_progress: &mut dyn FnMut(usize, usize)) {
    if event.get("event").and_then(Value::as_str) != Some("progress") {
        return;
    }
    let done = event.get("done").and_then(Value::as_u64).unwrap_or(0) as usize;
    let total = event.get("total").and_then(Value::as_u64).unwrap_or(0) as usize;
    on_progress(done, total);
}

/// Wire framing codec shared by sidecar transports.
pub mod frame {
    use std::io::{Read, Write};

    /// Two lengths: the JSON message, then the bare bytes that follow it.
    ///
    /// A frame that carries no data segment is the message it always was; the
    /// second length is what lets a bulk payload travel beside the JSON instead
    /// of being encoded into it.
    pub const HEADER_LEN: usize = 8;
    /// A hard ceiling per section, so a corrupt length cannot ask for an
    /// unbounded allocation.
    pub const MAX_FRAME_LEN: usize = 64 * 1024 * 1024;

    /// One frame as it arrives: the JSON message and its data segment.
    #[derive(Debug)]
    pub struct Frame {
        pub json: Vec<u8>,
        pub data: Vec<u8>,
    }

    /// Encode the two sections as one frame: both lengths, then both bodies.
    pub fn encode(json: &[u8], data: &[u8]) -> Result<Vec<u8>, String> {
        let json_len = u32::try_from(json.len())
            .map_err(|_| format!("json payload too large to frame: {} bytes", json.len()))?;
        let data_len = u32::try_from(data.len())
            .map_err(|_| format!("data payload too large to frame: {} bytes", data.len()))?;
        let mut frame = Vec::with_capacity(HEADER_LEN + json.len() + data.len());
        frame.extend_from_slice(&json_len.to_le_bytes());
        frame.extend_from_slice(&data_len.to_le_bytes());
        frame.extend_from_slice(json);
        frame.extend_from_slice(data);
        Ok(frame)
    }

    /// Write one complete frame to `writer`.
    pub fn write_frame<W: Write>(writer: &mut W, json: &[u8]) -> Result<(), String> {
        write_frame_with_data(writer, json, &[])
    }

    /// Write one frame whose JSON carries a data segment beside it.
    pub fn write_frame_with_data<W: Write>(
        writer: &mut W,
        json: &[u8],
        data: &[u8],
    ) -> Result<(), String> {
        let frame = encode(json, data)?;
        writer
            .write_all(&frame)
            .map_err(|e| format!("failed to write frame: {e}"))
    }

    /// Read one complete frame from `reader`.
    pub fn read_frame<R: Read>(reader: &mut R) -> Result<Frame, String> {
        let mut header = [0u8; HEADER_LEN];
        reader
            .read_exact(&mut header)
            .map_err(|e| format!("failed to read {HEADER_LEN}-byte frame header: {e}"))?;

        let json_len = u32::from_le_bytes([header[0], header[1], header[2], header[3]]) as usize;
        let data_len = u32::from_le_bytes([header[4], header[5], header[6], header[7]]) as usize;
        if json_len > MAX_FRAME_LEN {
            return Err(format!(
                "declared json length {json_len} exceeds maximum {MAX_FRAME_LEN}"
            ));
        }
        if data_len > MAX_FRAME_LEN {
            return Err(format!(
                "declared data length {data_len} exceeds maximum {MAX_FRAME_LEN}"
            ));
        }

        let mut json = vec![0u8; json_len];
        reader
            .read_exact(&mut json)
            .map_err(|e| format!("failed to read json payload of {json_len} bytes: {e}"))?;
        let mut data = vec![0u8; data_len];
        reader
            .read_exact(&mut data)
            .map_err(|e| format!("failed to read data payload of {data_len} bytes: {e}"))?;
        Ok(Frame { json, data })
    }
}

/// Test-only in-memory transports and a tiny mock sidecar server loop.
#[cfg(test)]
pub mod testing {
    use super::SidecarTransport;
    use std::sync::mpsc::{channel, Receiver, Sender};

    /// One end of a paired in-memory message channel.
    pub struct ChannelTransport {
        tx: Sender<Vec<u8>>,
        rx: Receiver<Vec<u8>>,
    }

    impl ChannelTransport {
        fn new(tx: Sender<Vec<u8>>, rx: Receiver<Vec<u8>>) -> Self {
            Self { tx, rx }
        }
    }

    impl SidecarTransport for ChannelTransport {
        fn send(&mut self, bytes: &[u8]) -> Result<(), String> {
            self.tx
                .send(bytes.to_vec())
                .map_err(|_| "mock channel send failed".to_string())
        }

        fn recv(&mut self) -> Result<Vec<u8>, String> {
            self.rx
                .recv()
                .map_err(|_| "mock channel recv failed".to_string())
        }
    }

    /// A pair of connected in-memory transports. `client` and `server` are
    /// opposite ends of two mpsc channels and can be used to run a mock
    /// sidecar server loop in a test thread.
    pub struct PairedTransport {
        pub client: ChannelTransport,
        pub server: ChannelTransport,
    }

    impl PairedTransport {
        pub fn new() -> Self {
            let (client_tx, server_rx) = channel();
            let (server_tx, client_rx) = channel();
            Self {
                client: ChannelTransport::new(client_tx, client_rx),
                server: ChannelTransport::new(server_tx, server_rx),
            }
        }
    }

    impl Default for PairedTransport {
        fn default() -> Self {
            Self::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::PairedTransport;
    use super::*;
    use std::thread;
    use upt_plugin::{CapabilitySet, SpiCapability};

    const JEDEC_ID: [u8; 3] = [0xEF, 0x40, 0x18];

    fn spi_capabilities() -> CapabilitySet {
        CapabilitySet {
            spi: Some(SpiCapability {
                pins: Some((
                    "CS0".to_string(),
                    "SCK".to_string(),
                    "MOSI".to_string(),
                    "MISO".to_string(),
                )),
                max_frame: 4092,
                max_freq_khz: 60000,
            }),
            ..CapabilitySet::default()
        }
    }

    fn spawn_mock_server(mut server: super::testing::ChannelTransport) -> thread::JoinHandle<()> {
        thread::spawn(move || {
            while let Ok(payload) = server.recv() {
                let Ok(request) = serde_json::from_slice::<Value>(&payload) else {
                    continue;
                };
                let Some(id) = request.get("id").and_then(Value::as_u64) else {
                    continue;
                };
                let method = request.get("method").and_then(Value::as_str).unwrap_or("");
                let params = request.get("params").cloned().unwrap_or_else(|| json!({}));

                let response = match method {
                    "handshake" => json!({
                        "id": id,
                        "result": {
                            "protocol_version": 2,
                            "protocol": { "major": 2, "minor": 0 },
                            "capabilities": {
                                "spi": {
                                    "pins": ["CS0", "SCK", "MOSI", "MISO"],
                                    "max_frame": 4092,
                                    "max_freq_khz": 60000
                                }
                            }
                        }
                    }),
                    "probe" => json!({
                        "id": id,
                        "result": {
                            "devices": [
                                { "id": "mock-0", "kind": "spi", "detail": "Mock SPI adapter" }
                            ]
                        }
                    }),
                    "open" => json!({ "id": id, "result": { "session_id": "sess-1" } }),
                    "close" => json!({ "id": id, "result": {} }),
                    "execute" => {
                        let session_id = params.get("session_id").and_then(Value::as_str);
                        if session_id != Some("sess-1") {
                            json!({
                                "id": id,
                                "error": { "code": -32002, "message": "execute before open or unknown session_id" }
                            })
                        } else {
                            let op = params.get("op").cloned().unwrap_or_else(|| json!({}));
                            let op_name = op.get("op").and_then(Value::as_str).unwrap_or("");
                            match op_name {
                                "spi_transact" => {
                                    let write_b64 =
                                        op.get("write_b64").and_then(Value::as_str).unwrap_or("");
                                    let read_len =
                                        op.get("read_len").and_then(Value::as_u64).unwrap_or(0)
                                            as usize;
                                    let write_bytes =
                                        STANDARD.decode(write_b64).unwrap_or_default();
                                    let mut data = vec![0xFFu8; read_len];
                                    if write_bytes.contains(&0x9F) {
                                        for (i, byte) in JEDEC_ID.iter().enumerate().take(read_len)
                                        {
                                            data[i] = *byte;
                                        }
                                    }
                                    json!({
                                        "id": id,
                                        "result": { "data_b64": STANDARD.encode(&data) }
                                    })
                                }
                                _ => json!({
                                    "id": id,
                                    "error": { "code": -32001, "message": format!("capability not exposed: {op_name}") }
                                }),
                            }
                        }
                    }
                    _ => json!({
                        "id": id,
                        "error": { "code": -32601, "message": format!("method not found: {method}") }
                    }),
                };

                let Ok(response_payload) = serde_json::to_vec(&response) else {
                    continue;
                };
                if server.send(&response_payload).is_err() {
                    break;
                }
            }
        })
    }

    fn open_mock_session(client: &mut SidecarClient) -> String {
        client
            .handshake("upt-hal-test", "0.1.0", &spi_capabilities())
            .expect("handshake should succeed");
        let devices = client.probe().expect("probe should succeed");
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].id, "mock-0");
        client.open("mock-0").expect("open should succeed")
    }

    /// A transport that records what the client sends and answers with one
    /// canned response.
    struct RecordingTransport {
        sent: std::sync::Arc<std::sync::Mutex<Vec<Value>>>,
        reply: Value,
    }

    impl SidecarTransport for RecordingTransport {
        fn send(&mut self, bytes: &[u8]) -> Result<(), String> {
            let request: Value = serde_json::from_slice(bytes)
                .map_err(|error| format!("invalid request payload: {error}"))?;
            self.sent
                .lock()
                .map_err(|_| "recording lock poisoned".to_string())?
                .push(request);
            Ok(())
        }

        fn recv(&mut self) -> Result<Vec<u8>, String> {
            serde_json::to_vec(&self.reply)
                .map_err(|error| format!("failed to encode the canned reply: {error}"))
        }
    }

    #[test]
    fn an_internal_erase_carries_the_family_description_it_is_given() {
        let sent = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let transport = RecordingTransport {
            sent: std::sync::Arc::clone(&sent),
            reply: json!({ "id": 1, "result": { "erased": 1024 } }),
        };
        let mut client = SidecarClient::new(Box::new(transport));
        let family = FlashFamily {
            controller: 0,
            regs_base: 0x4002_2000,
            banks: 1,
            regs_base_dual_offset: 0,
            block: 2,
            sr_bsy_mask: 1,
            sr_error_mask: 0x14,
            cr_page_erase: 4,
            page: 1024,
            page_dual: 1024,
            size_reg: 0x1FFF_7E0A,
            max_flash_kb: 0,
            optr_reg: 0,
            optr_dual_bit: 0,
            optr_dual_bit_small: 0,
            optr_dual_bit_clear: false,
            dual_above_kb: 0,
            cr_bker: 0,
            // The F1 controller answers with fixed bits, so this family
            // describes no control word of its own: the positions travel as
            // zeroes and the sidecar does not read them.
            cr_start_bit: 0,
            cr_page_shift: 0,
            cr_completion_bit: 0,
            cr_psize: 0,
            cr_program: 0,
            regs_key: 0,
            regs_status: 0,
            regs_control: 0,
            regs_clear: 0,
            sector_uniform: true,
            device_id: 0x410,
            verified_on_hardware: false,
        };

        client
            .swd_erase_internal("sess-1", 0x0800_0000, 1024, 1024, Some(&family))
            .expect("the erase should be accepted");

        let requests = sent.lock().expect("the recording lock");
        let op = &requests[0]["params"]["op"];
        assert_eq!(op["family"]["controller"], 0);
        assert_eq!(op["family"]["regs_base"], 0x4002_2000u64);
        assert_eq!(op["family"]["sr_bsy_mask"], 1);
        assert_eq!(op["family"]["sr_error_mask"], 0x14);
        assert_eq!(op["family"]["cr_page_erase"], 4);
        // The erase unit and the option numbers travel with the family as well:
        // the page size decides the page number, and the option word decides
        // which unit it is.
        assert_eq!(op["family"]["page"], 1024);
        assert_eq!(op["family"]["page_dual"], 1024);
        assert_eq!(op["family"]["size_reg"], 0x1FFF_7E0Au64);
        assert_eq!(op["family"]["optr_reg"], 0);
        assert_eq!(op["family"]["optr_dual_bit"], 0);
        // The positions a control word is built from travel with every family,
        // zero for one whose controller answers with fixed bits: the sidecar
        // reads them only for a family that assembles its own word, so a
        // description that drops the keys entirely still drives this family.
        assert_eq!(op["family"]["cr_start_bit"], 0);
        assert_eq!(op["family"]["cr_page_shift"], 0);
        assert_eq!(op["family"]["cr_psize"], 0);
        assert_eq!(op["family"]["cr_program"], 0);
        assert_eq!(op["family"]["regs_key"], 0);
        assert_eq!(op["family"]["regs_status"], 0);
        assert_eq!(op["family"]["regs_control"], 0);
        assert_eq!(op["family"]["regs_clear"], 0);
        // The id and the claim travel too: the sidecar names the family by the
        // first and reports the second, so a request that dropped either would
        // leave it with nothing to say about the part it is erasing.
        assert_eq!(op["family"]["device_id"], 0x410);
        assert_eq!(op["family"]["verified_on_hardware"], false);
    }

    #[test]
    fn an_internal_erase_without_a_family_sends_no_object() {
        let sent = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let transport = RecordingTransport {
            sent: std::sync::Arc::clone(&sent),
            reply: json!({ "id": 1, "result": { "erased": 1024 } }),
        };
        let mut client = SidecarClient::new(Box::new(transport));

        client
            .swd_erase_internal("sess-1", 0x0800_0000, 1024, 1024, None)
            .expect("the erase should be accepted");

        let requests = sent.lock().expect("the recording lock");
        assert!(
            requests[0]["params"]["op"].get("family").is_none(),
            "an operation without a family must not send one: {}",
            requests[0]
        );
    }

    #[test]
    fn handshake_probe_open_spi_roundtrip() {
        let pair = PairedTransport::new();
        let server = spawn_mock_server(pair.server);
        let mut client = SidecarClient::new(Box::new(pair.client));

        let session = open_mock_session(&mut client);
        assert_eq!(session, "sess-1");

        let jedec = client
            .spi_transact(&session, &[0x9F], 4)
            .expect("spi_transact should succeed");
        assert_eq!(jedec, vec![0xEF, 0x40, 0x18, 0xFF]);

        let padded = client
            .spi_transact(&session, &[0x00], 2)
            .expect("spi_transact should succeed");
        assert_eq!(padded, vec![0xFF, 0xFF]);

        client.close(&session).expect("close should succeed");
        drop(client);
        server.join().expect("mock server should exit");
    }

    #[test]
    fn undeclared_capability_returns_capability_not_exposed() {
        let pair = PairedTransport::new();
        let server = spawn_mock_server(pair.server);
        let mut client = SidecarClient::new(Box::new(pair.client));

        let session = open_mock_session(&mut client);

        let err = client
            .execute(
                &session,
                &json!({ "op": "gpio_set", "pin": "IO0", "level": true }),
            )
            .expect_err("gpio_set must be rejected");
        assert!(err.contains("CAPABILITY_NOT_EXPOSED"), "{err}");

        let err = client
            .execute(&session, &json!({ "op": "i2c_transfer" }))
            .expect_err("unknown op must be rejected");
        assert!(err.contains("CAPABILITY_NOT_EXPOSED"), "{err}");

        drop(client);
        server.join().expect("mock server should exit");
    }

    #[test]
    fn truncated_frame_length_is_readable_error() {
        let mut truncated_header: &[u8] = &[0x01, 0x00];
        let err = frame::read_frame(&mut truncated_header).expect_err("truncated header");
        assert!(err.contains("frame header"), "{err}");

        // A complete header whose JSON section is shorter than it claims: the
        // header says one byte and the frame carries none.
        let mut truncated_payload: &[u8] = &[0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
        let err = frame::read_frame(&mut truncated_payload).expect_err("truncated payload");
        assert!(err.contains("json payload"), "{err}");
    }

    #[test]
    fn a_structured_error_keeps_its_code_and_retryability() {
        let error = json!({
            "code": "halt_failed",
            "retryable": false,
            "detail": "the core did not stop",
            "context": { "dhcsr": 16842753 }
        });
        let parsed = parse_sidecar_error(&error);
        assert_eq!(parsed.code, "halt_failed");
        assert!(!parsed.retryable);
        assert_eq!(parsed.detail, "the core did not stop");
        assert_eq!(parsed.context["dhcsr"], 16842753);
        assert_eq!(parsed.to_string(), "halt_failed: the core did not stop");
    }

    #[test]
    fn a_numeric_error_still_reads_as_the_token_it_printed() {
        let error = json!({ "code": -32002, "message": "execute before open" });
        let parsed = parse_sidecar_error(&error);
        assert_eq!(parsed.code, "BUSY");
        assert!(parsed.retryable);
        assert_eq!(parsed.to_string(), "BUSY: execute before open");
    }

    #[test]
    fn progress_events_arrive_before_the_answer() {
        let PairedTransport { client, mut server } = PairedTransport::new();
        let thread = thread::spawn(move || {
            let request = server.recv().expect("the request");
            let request: Value = serde_json::from_slice(&request).expect("json request");
            let id = request.get("id").and_then(Value::as_u64).expect("id");
            server
                .send(
                    format!(
                        "{{\"kind\":\"evt\",\"task\":{id},\"event\":\"progress\",\
                         \"done\":1024,\"total\":2048}}"
                    )
                    .as_bytes(),
                )
                .expect("the event");
            server
                .send(format!("{{\"id\":{id},\"result\":{{\"erased\":2048}}}}").as_bytes())
                .expect("the answer");
        });

        let mut client = SidecarClient::new(Box::new(client));
        let mut seen = Vec::new();
        let result = client
            .execute_with_events(
                "sess-1",
                &json!({ "op": "swd_erase_internal" }),
                &mut |event| seen.push(event.clone()),
            )
            .expect("the operation answers");

        assert_eq!(result.get("erased").and_then(Value::as_u64), Some(2048));
        assert_eq!(seen.len(), 1, "one event preceded the answer");
        assert_eq!(
            seen[0].get("event").and_then(Value::as_str),
            Some("progress")
        );
        assert_eq!(seen[0].get("done").and_then(Value::as_u64), Some(1024));
        thread.join().expect("server thread");
    }

    #[test]
    fn a_lost_session_is_opened_again_and_the_request_retried_once() {
        let PairedTransport { client, mut server } = PairedTransport::new();
        let thread = thread::spawn(move || {
            let mut ids = Vec::new();
            for round in 0..4 {
                let request: Value =
                    serde_json::from_slice(&server.recv().expect("request")).expect("json");
                let id = request.get("id").and_then(Value::as_u64).expect("id");
                ids.push(id);
                let answer = match round {
                    0 | 2 => format!(r#"{{"id":{id},"result":{{"session_id":"dev-1"}}}}"#),
                    1 => format!(
                        r#"{{"id":{id},"error":{{"code":"not_open","retryable":true,"detail":"gone"}}}}"#
                    ),
                    _ => format!(r#"{{"id":{id},"result":{{"value":7}}}}"#),
                };
                server.send(answer.as_bytes()).expect("answer");
            }
            ids
        });

        let mut client = SidecarClient::new(Box::new(client));
        let session = client.open("dev-1").expect("open");
        assert_eq!(session, "dev-1");
        let result = client
            .execute("dev-1", &json!({ "op": "probe_value" }))
            .expect("the retry answers");
        assert_eq!(result.get("value").and_then(Value::as_u64), Some(7));

        let ids = thread.join().expect("server thread");
        assert_eq!(ids, vec![1, 2, 3, 4], "open, failed execute, open, retry");
    }

    fn handshake_against(result: Value) -> Result<(), String> {
        let PairedTransport { client, mut server } = PairedTransport::new();
        let thread = thread::spawn(move || {
            let request: Value =
                serde_json::from_slice(&server.recv().expect("request")).expect("json");
            let id = request.get("id").and_then(Value::as_u64).expect("id");
            let response = json!({ "id": id, "result": result });
            server
                .send(&serde_json::to_vec(&response).expect("encode"))
                .expect("answer");
        });
        let mut client = SidecarClient::new(Box::new(client));
        let outcome = client.handshake("test", "1.0.0", &spi_capabilities());
        thread.join().expect("server thread");
        outcome
    }

    #[test]
    fn a_pulsar_handshake_is_accepted() {
        let result = json!({
            "protocol_version": 2,
            "protocol": { "major": 2, "minor": 0 },
            "also_supports": [1],
            "capabilities": { "spi": { "max_frame": 4092, "max_freq_khz": 60000 } }
        });
        assert!(handshake_against(result).is_ok());
    }

    #[test]
    fn a_sidecar_without_the_required_capability_fails_at_the_handshake() {
        let result = json!({
            "protocol_version": 2,
            "protocol": { "major": 2, "minor": 0 },
            "capabilities": {}
        });
        let error = handshake_against(result).expect_err("spi is required");
        assert!(error.contains("capability_missing"), "{error}");
    }

    /// A transport that answers with frames written out in advance.
    struct ScriptedTransport {
        frames: Vec<(Vec<u8>, Vec<u8>)>,
    }

    impl SidecarTransport for ScriptedTransport {
        fn send(&mut self, _bytes: &[u8]) -> Result<(), String> {
            Ok(())
        }

        fn recv(&mut self) -> Result<Vec<u8>, String> {
            Err("the client is expected to read the data segment".to_string())
        }

        fn recv_with_data(&mut self) -> Result<(Vec<u8>, Vec<u8>), String> {
            if self.frames.is_empty() {
                return Err("no frame left".to_string());
            }
            Ok(self.frames.remove(0))
        }
    }

    #[test]
    fn a_read_answer_carries_its_bytes_beside_the_json() {
        let json = br#"{"id":1,"result":{"data":{"inline":4}}}"#.to_vec();
        let transport = ScriptedTransport {
            frames: vec![(json, vec![0xDE, 0xAD, 0xBE, 0xEF])],
        };
        let mut client = SidecarClient::new(Box::new(transport));
        let bytes = client
            .swd_read_memory("sess-1", 0, 4)
            .expect("the read answers");
        assert_eq!(bytes, vec![0xDE, 0xAD, 0xBE, 0xEF]);
    }

    #[test]
    fn an_answer_to_another_request_is_skipped_rather_than_taken() {
        // This is what a late answer looks like after a caller stopped waiting:
        // the stream is still on a frame boundary, so the stale frame is passed
        // over and the request reads its own answer next.
        let stale = br#"{"id":7,"result":{"data":{"inline":1}}}"#.to_vec();
        let own = br#"{"id":1,"result":{"data":{"inline":4}}}"#.to_vec();
        let transport = ScriptedTransport {
            frames: vec![(stale, vec![0x00]), (own, vec![1, 2, 3, 4])],
        };
        let mut client = SidecarClient::new(Box::new(transport));
        let bytes = client
            .swd_read_memory("sess-1", 0, 4)
            .expect("the read answers");
        assert_eq!(bytes, vec![1, 2, 3, 4]);
    }

    /// A transport that answers from a script and keeps what was sent.
    struct ScriptedRecordingTransport {
        frames: std::sync::Mutex<Vec<(Vec<u8>, Vec<u8>)>>,
        sent: std::sync::Arc<std::sync::Mutex<Vec<Vec<u8>>>>,
    }

    impl SidecarTransport for ScriptedRecordingTransport {
        fn send(&mut self, bytes: &[u8]) -> Result<(), String> {
            self.sent.lock().expect("sent").push(bytes.to_vec());
            Ok(())
        }

        fn send_with_data(&mut self, json: &[u8], _data: &[u8]) -> Result<(), String> {
            self.sent.lock().expect("sent").push(json.to_vec());
            Ok(())
        }

        fn recv(&mut self) -> Result<Vec<u8>, String> {
            Ok(self.frames.lock().expect("frames").remove(0).0)
        }

        fn recv_with_data(&mut self) -> Result<(Vec<u8>, Vec<u8>), String> {
            Ok(self.frames.lock().expect("frames").remove(0))
        }
    }

    #[test]
    fn an_operation_travels_flat_when_the_sidecar_takes_it_that_way() {
        let sent = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let transport = ScriptedRecordingTransport {
            frames: std::sync::Mutex::new(vec![
                (
                    br#"{"id":1,"result":{"protocol_version":2,"protocol":{"major":2},"capabilities":{"spi":{"max_frame":4092},"flat_operations":true}}}"#.to_vec(),
                    Vec::new(),
                ),
                (br#"{"id":2,"result":{"written":2}}"#.to_vec(), Vec::new()),
            ]),
            sent: std::sync::Arc::clone(&sent),
        };
        let mut client = SidecarClient::new(Box::new(transport));
        client
            .handshake("test", "1.0.0", &spi_capabilities())
            .expect("handshake");
        client
            .swd_program_internal("sess", 0, &[1, 2], 2, None)
            .expect("program");

        let sent = sent.lock().expect("sent");
        let request: Value = serde_json::from_slice(sent[1].as_slice()).expect("json");
        assert_eq!(request.get("method"), Some(&json!("swd.program")));
        assert_eq!(request["params"]["data"]["inline"], json!(2));
        assert!(
            request["params"].get("op").is_none(),
            "nothing is nested when the name is flat"
        );
    }

    #[test]
    fn a_transport_without_an_input_pipe_offers_no_cancel_handle() {
        let transport = ScriptedTransport { frames: Vec::new() };
        let client = SidecarClient::new(Box::new(transport));
        assert!(client.cancel_handle().is_none());
    }
}
