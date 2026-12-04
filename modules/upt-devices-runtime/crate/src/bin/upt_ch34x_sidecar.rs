// CH34X sidecar adapter process for the v1 sidecar protocol.
//
// It speaks framed JSON-RPC on stdin/stdout with the same 4-byte
// little-endian length + UTF-8 JSON framing as the serprog sidecar.
// Debug logs go to stderr only; stdout is reserved for protocol frames.
//
// The process is meant to be spawned later as a cold-start plugin by the
// upt-hal sidecar transport, so it only depends on the `upt-devices` crate
// and never on the app crate.

use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::{json, Value};
use std::io::{self, Read, Write};

use upt_devices::ch34x::{self, Ch34xDevice, Ch34xSettings, ChipKind, DeviceMode};
use upt_devices::swd::{
    self, AddressSpace, Ch347Swd, PortShape, SwdError, WAKE_JTAG_TO_DORMANT_TO_SWD,
    WAKE_JTAG_TO_SWD,
};
use upt_devices::target::TargetAccess;

const FRAME_HEADER_LEN: usize = 4;
const MAX_FRAME_LEN: usize = 64 * 1024 * 1024;

const CAPABILITY_NOT_EXPOSED: i32 = -32001;
const BUSY: i32 = -32002;
const INVALID_PARAMS: i32 = -32602;
const METHOD_NOT_FOUND: i32 = -32601;
const SERVER_ERROR: i32 = -32000;

// ---------------------------------------------------------------------------
// Frame helpers (same wire format as examples/serprog_sidecar.rs).
// ---------------------------------------------------------------------------

fn encode_frame(payload: &[u8]) -> Result<Vec<u8>, String> {
    let len = u32::try_from(payload.len())
        .map_err(|_| format!("payload too large to frame: {} bytes", payload.len()))?;
    let mut frame = Vec::with_capacity(FRAME_HEADER_LEN + len as usize);
    frame.extend_from_slice(&len.to_le_bytes());
    frame.extend_from_slice(payload);
    Ok(frame)
}

fn write_frame<W: Write>(writer: &mut W, payload: &[u8]) -> Result<(), String> {
    let frame = encode_frame(payload)?;
    writer
        .write_all(&frame)
        .map_err(|e| format!("failed to write frame: {e}"))
}

fn read_frame<R: Read>(reader: &mut R) -> Result<Vec<u8>, String> {
    let mut header = [0u8; FRAME_HEADER_LEN];
    reader
        .read_exact(&mut header)
        .map_err(|e| format!("failed to read 4-byte frame length header: {e}"))?;

    let payload_len = u32::from_le_bytes(header) as usize;
    if payload_len > MAX_FRAME_LEN {
        return Err(format!(
            "declared frame length {payload_len} exceeds maximum {MAX_FRAME_LEN}"
        ));
    }

    let mut payload = vec![0u8; payload_len];
    reader
        .read_exact(&mut payload)
        .map_err(|e| format!("failed to read frame payload of {payload_len} bytes: {e}"))?;
    Ok(payload)
}

// ---------------------------------------------------------------------------
// JSON-RPC helpers.
// ---------------------------------------------------------------------------

/// Append one line describing a hardware request to the trace file.
///
/// The caller's log says what it meant to do; this says what actually arrived,
/// with the values that decide where an operation lands. Set `UNIPROG_TRACE` to
/// pick the file, otherwise it goes in the temporary directory. Every failure is
/// ignored: a trace that cannot be written must never affect the operation it
/// describes.
fn trace_request(op: &str, request: &Value, session: &str) {
    use std::io::Write;

    let Some(sink) = trace_sink() else { return };
    let mut fields = String::new();
    for key in [
        "address",
        "length",
        "count",
        "page_size",
        "batch",
        "divider",
    ] {
        if let Some(value) = request.get(key) {
            fields.push_str(&format!(" {key}={value}"));
        }
    }
    if let Some(data) = request.get("data_b64").and_then(Value::as_str) {
        // Base64 carries three bytes per four characters; the length is what
        // matters here, not the payload.
        fields.push_str(&format!(" data_bytes={}", data.len() * 3 / 4));
    }
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis())
        .unwrap_or(0);
    if let Ok(mut file) = sink.lock() {
        let _ = writeln!(file, "{stamp} session={session} op={op}{fields}");
    }
}

/// Where the trace goes, opened once.
///
/// `UNIPROG_TRACE` names the file. When it is unset nothing is recorded at all:
/// a shipped build then pays neither the write nor the disk, and the log cannot
/// grow behind the user's back.
static TRACE: std::sync::OnceLock<Option<std::sync::Mutex<std::fs::File>>> =
    std::sync::OnceLock::new();

fn trace_sink() -> Option<&'static std::sync::Mutex<std::fs::File>> {
    TRACE
        .get_or_init(|| {
            let path = std::env::var("UNIPROG_TRACE").ok()?;
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .ok()
                .map(std::sync::Mutex::new)
        })
        .as_ref()
}

fn success_response(id: u64, result: Value) -> Value {
    json!({ "id": id, "result": result })
}

fn error_response(id: u64, code: i32, message: impl Into<String>) -> Value {
    json!({ "id": id, "error": { "code": code, "message": message.into() } })
}

// ---------------------------------------------------------------------------
// Device enumeration / open parsing.
// ---------------------------------------------------------------------------

fn kind_wire(kind: ChipKind) -> (&'static str, &'static str) {
    match kind {
        ChipKind::Ch341A => ("ch341", "CH341A"),
        ChipKind::Ch347T => ("ch347", "CH347T"),
        ChipKind::Ch347F => ("ch347f", "CH347F"),
    }
}

/// A CH34X device id has one of these forms:
/// `ch34x:<kind>:<dll-index>` or `ch34x:<kind>:<bus>:<address>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeviceLocation {
    DllIndex(u32),
    UsbBusAddr { bus: u8, address: u8 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ParsedDeviceId {
    kind: ChipKind,
    location: DeviceLocation,
}

fn parse_ch34x_device_id(device_id: &str) -> Result<ParsedDeviceId, String> {
    let rest = device_id
        .strip_prefix("ch34x:")
        .ok_or_else(|| format!("device_id must start with 'ch34x:': {device_id}"))?;

    let mut parts = rest.split(':');
    let kind_str = parts.next().unwrap_or("");
    let kind = match kind_str {
        "ch341" => ChipKind::Ch341A,
        "ch347" => ChipKind::Ch347T,
        "ch347f" => ChipKind::Ch347F,
        other => return Err(format!("unknown CH34X kind '{other}' in device_id")),
    };

    let first = parts
        .next()
        .ok_or_else(|| "device_id must include an index or bus:address".to_string())?;
    let second = parts.next();
    let third = parts.next();
    if third.is_some() {
        return Err("device_id has too many ':'-separated parts".to_string());
    }

    match second {
        Some(addr) => {
            let bus = first
                .parse::<u8>()
                .map_err(|e| format!("invalid USB bus '{first}': {e}"))?;
            let address = addr
                .parse::<u8>()
                .map_err(|e| format!("invalid USB address '{addr}': {e}"))?;
            Ok(ParsedDeviceId {
                kind,
                location: DeviceLocation::UsbBusAddr { bus, address },
            })
        }
        None => {
            let index = first
                .parse::<u32>()
                .map_err(|e| format!("invalid DLL device index '{first}': {e}"))?;
            Ok(ParsedDeviceId {
                kind,
                location: DeviceLocation::DllIndex(index),
            })
        }
    }
}

fn settings_for(parsed: &ParsedDeviceId) -> Ch34xSettings {
    match parsed.location {
        DeviceLocation::DllIndex(index) => Ch34xSettings {
            kind: parsed.kind,
            device_index: index,
            ..Ch34xSettings::default()
        },
        DeviceLocation::UsbBusAddr { bus, address } => Ch34xSettings {
            kind: parsed.kind,
            usb_bus: Some(bus),
            usb_address: Some(address),
            ..Ch34xSettings::default()
        },
    }
}

fn device_json(id: String, kind: &str, detail: String) -> Value {
    json!({ "id": id, "kind": kind, "detail": detail })
}

#[cfg(hal_backend_dll)]
fn probe_programmer_devices() -> Vec<Value> {
    match ch34x::DllHal::enumerate() {
        Ok(devices) => devices
            .into_iter()
            .map(|(index, kind)| {
                let (wire, label) = kind_wire(kind);
                device_json(
                    format!("ch34x:{wire}:{index}"),
                    wire,
                    format!("{label} at DLL index {index}"),
                )
            })
            .collect(),
        Err(e) => {
            eprintln!("[upt_ch34x_sidecar] probe enumeration error: {e}");
            Vec::new()
        }
    }
}

#[cfg(hal_backend_libusb)]
fn probe_programmer_devices() -> Vec<Value> {
    if let Err(e) = rusb::devices() {
        eprintln!("[upt_ch34x_sidecar] probe enumeration error: {e}");
        return Vec::new();
    }

    ch34x::enumerate_libusb_devices()
        .into_iter()
        .map(|(kind, bus, address)| {
            let (wire, label) = kind_wire(kind);
            device_json(
                format!("ch34x:{wire}:{bus}:{address}"),
                wire,
                format!("{label} at USB bus {bus} address {address}"),
            )
        })
        .collect()
}

#[cfg(not(any(hal_backend_dll, hal_backend_libusb)))]
fn probe_programmer_devices() -> Vec<Value> {
    eprintln!("[upt_ch34x_sidecar] probe enumeration unavailable: no CH34X HAL backend configured");
    Vec::new()
}

/// Prefix of a device id that selects the debug path instead of the programmer.
const SWD_DEVICE_PREFIX: &str = "swd:ch347f:";

/// Every device that can be driven: the programmer paths first, then the debug
/// path.
///
/// The debug adapter is discovered through the interface the vendor driver
/// exposes, not through libusb or the vendor library, so it is found even where
/// neither of those enumerations reports a CH347F. Only that adapter gains SWD,
/// which is what keeps the debug-only parts out of reach on anything else.
fn probe_devices() -> Vec<Value> {
    let mut devices = probe_programmer_devices();

    match swd::enumerate_interfaces() {
        Ok(paths) => {
            for index in 0..paths.len() {
                devices.push(device_json(
                    format!("{SWD_DEVICE_PREFIX}{index}"),
                    "ch347f",
                    format!("CH347F debug interface {index}"),
                ));
            }
        }
        Err(error) => eprintln!("[upt_ch34x_sidecar] SWD enumeration error: {error}"),
    }

    devices
}

fn handle_open(
    id: u64,
    params: &Value,
    session: &mut Option<Session>,
    next_session_id: &mut u64,
) -> Value {
    let device_id = params
        .get("device_id")
        .and_then(Value::as_str)
        .unwrap_or("?");
    eprintln!("[upt_ch34x_sidecar] open device={device_id}");

    // The debug path addresses the adapter's driver interface directly, so it
    // has its own id shape and does not go through the programmer setup.
    if let Some(index) = device_id.strip_prefix(SWD_DEVICE_PREFIX) {
        let index: usize = match index.parse() {
            Ok(index) => index,
            Err(_) => {
                return error_response(
                    id,
                    INVALID_PARAMS,
                    format!("invalid SWD index in {device_id}"),
                )
            }
        };
        return match Ch347Swd::open_index(index) {
            Ok(adapter) => {
                let sid = format!("swd-session-{next_session_id}");
                *next_session_id += 1;
                *session = Some(Session {
                    id: sid.clone(),
                    backend: SessionBackend::Swd {
                        adapter,
                        shape: None,
                    },
                });
                success_response(id, json!({ "session_id": sid }))
            }
            Err(e) => error_response(id, SERVER_ERROR, format!("failed to open {device_id}: {e}")),
        };
    }

    let parsed = match parse_ch34x_device_id(device_id) {
        Ok(parsed) => parsed,
        Err(e) => {
            let message = format!("invalid device_id: {e}");
            eprintln!("[upt_ch34x_sidecar] {message}");
            return error_response(id, INVALID_PARAMS, message);
        }
    };

    let settings = settings_for(&parsed);
    match Ch34xDevice::open_with_mode(&settings, DeviceMode::Spi) {
        Ok(device) => {
            let sid = format!("ch34x-session-{next_session_id}");
            *next_session_id += 1;
            *session = Some(Session {
                id: sid.clone(),
                backend: SessionBackend::Programmer(device),
            });
            success_response(id, json!({ "session_id": sid }))
        }
        Err(e) => error_response(id, SERVER_ERROR, format!("failed to open {device_id}: {e}")),
    }
}

// ---------------------------------------------------------------------------
// execute helpers.
// ---------------------------------------------------------------------------

#[derive(Debug, PartialEq, Eq)]
struct SpiTransact {
    write_bytes: Vec<u8>,
    read_len: usize,
}

fn decode_spi_transact(op: &Value) -> Result<SpiTransact, (i32, String)> {
    let Some(write_b64) = op.get("write_b64") else {
        return Err((INVALID_PARAMS, "missing write_b64".to_string()));
    };
    let Some(write_b64) = write_b64.as_str() else {
        return Err((INVALID_PARAMS, "write_b64 must be a string".to_string()));
    };

    let Some(read_len) = op.get("read_len") else {
        return Err((INVALID_PARAMS, "missing read_len".to_string()));
    };
    let Some(read_len) = read_len.as_u64() else {
        return Err((
            INVALID_PARAMS,
            "read_len must be an unsigned integer".to_string(),
        ));
    };
    let Ok(read_len) = usize::try_from(read_len) else {
        return Err((INVALID_PARAMS, "read_len does not fit usize".to_string()));
    };

    let write_bytes = STANDARD
        .decode(write_b64)
        .map_err(|e| (INVALID_PARAMS, format!("invalid write_b64: {e}")))?;

    Ok(SpiTransact {
        write_bytes,
        read_len,
    })
}

fn spi_transact(device: &mut Ch34xDevice, request: &SpiTransact) -> Result<Vec<u8>, String> {
    let mut read_buf = vec![0u8; request.read_len];

    device.cs_low().map_err(|e| format!("cs_low failed: {e}"))?;

    let result = device
        .spi_tx(&request.write_bytes)
        .map_err(|e| format!("spi_tx failed: {e}"))
        .and_then(|_| {
            device
                .spi_rx(&mut read_buf)
                .map_err(|e| format!("spi_rx failed: {e}"))
        });
    let cs_result = device.cs_high().map_err(|e| format!("cs_high failed: {e}"));

    match (result, cs_result) {
        (Err(e), _) => Err(e),
        (Ok(()), Err(e)) => Err(e),
        (Ok(()), Ok(())) => Ok(read_buf),
    }
}

fn handle_spi_transact(id: u64, op: &Value, device: &mut Ch34xDevice) -> Value {
    let request = match decode_spi_transact(op) {
        Ok(request) => request,
        Err((code, message)) => return error_response(id, code, message),
    };

    match spi_transact(device, &request) {
        Ok(data) => {
            eprintln!(
                "[upt_ch34x_sidecar] spi_transact write_len={} read_len={}",
                request.write_bytes.len(),
                request.read_len
            );
            success_response(id, json!({ "data_b64": STANDARD.encode(&data) }))
        }
        Err(e) => error_response(id, SERVER_ERROR, format!("spi_transact failed: {e}")),
    }
}

// ---------------------------------------------------------------------------
// Debug path helpers.
// ---------------------------------------------------------------------------

/// Build a port shape from request parameters.
///
/// The three things that differ between parts travel with every request rather
/// than being remembered here, so a caller that switches parts cannot leave a
/// stale setting behind.
fn decode_port_shape(op: &Value) -> Result<PortShape, (i32, String)> {
    let space = match op.get("address_space").and_then(Value::as_str) {
        Some("adiv6") => AddressSpace::Adiv6,
        Some("adiv5") | None => AddressSpace::Adiv5,
        Some(other) => return Err((INVALID_PARAMS, format!("unknown address space: {other}"))),
    };

    let ap_number = op.get("ap_number").and_then(Value::as_u64).unwrap_or(0) as u32;

    let wake = match op.get("wake").and_then(Value::as_str) {
        Some("dormant") => WAKE_JTAG_TO_DORMANT_TO_SWD,
        Some("switch") | None => WAKE_JTAG_TO_SWD,
        Some(other) => return Err((INVALID_PARAMS, format!("unknown wake sequence: {other}"))),
    };

    let clear = op
        .get("clear_errors_each_transfer")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    Ok(PortShape::custom(space, ap_number, wake, clear))
}

fn shape_or_error(shape: &Option<PortShape>) -> Result<PortShape, (i32, String)> {
    shape.ok_or((
        BUSY,
        "port shape not set: send swd_identify first".to_string(),
    ))
}

fn swd_error(id: u64, what: &str, error: swd::SwdError) -> Value {
    error_response(id, SERVER_ERROR, format!("{what} failed: {error}"))
}

fn handle_swd_enter(id: u64, op: &Value, adapter: &Ch347Swd) -> Value {
    let divider = op.get("divider").and_then(Value::as_u64).unwrap_or(1) as u16;
    if let Err(error) = adapter.set_timeout(500, 500) {
        return error_response(id, SERVER_ERROR, format!("timeout setup failed: {error}"));
    }
    match adapter.enter_swd(divider) {
        Ok(()) => success_response(id, json!({ "divider": divider })),
        Err(error) => error_response(id, SERVER_ERROR, format!("enter swd failed: {error}")),
    }
}

fn handle_swd_identify(
    id: u64,
    op: &Value,
    adapter: &Ch347Swd,
    slot: &mut Option<PortShape>,
) -> Value {
    let shape = match decode_port_shape(op) {
        Ok(shape) => shape,
        Err((code, message)) => return error_response(id, code, message),
    };
    // Both wake sequences are tried because which one works depends on how the
    // part came out of reset, and the caller cannot know that.
    match adapter.identify_trying_both(shape) {
        Ok((device_id, used)) => {
            *slot = Some(PortShape {
                wake: used,
                ..shape
            });
            success_response(
                id,
                json!({
                    "device_id": device_id,
                    "wake_used": if swd::is_plain_switch(used) { "switch" } else { "dormant" },
                }),
            )
        }
        Err(error) => {
            // Leave the port as it was found: a rejected shape can latch an error
            // that makes the next candidate fail for no reason of its own.
            let _ = adapter.clear_port_errors();
            swd_error(id, "identify", error)
        }
    }
}

fn handle_swd_power_up(id: u64, adapter: &Ch347Swd) -> Value {
    match adapter.power_up() {
        Ok(()) => success_response(id, json!({})),
        Err(error) => swd_error(id, "power up", error),
    }
}

/// Read an address from a request.
///
/// Accepts a number or a string, decimal or with a leading `0x`. Serialisers
/// disagree about large values: some render anything past the signed range in
/// scientific notation, which no integer parser accepts, so callers that cannot
/// guarantee a plain integer can send text instead.
fn decode_address(op: &Value) -> Option<u32> {
    match op.get("address")? {
        Value::Number(number) => number.as_u64().map(|value| value as u32),
        Value::String(text) => {
            let trimmed = text.trim();
            let (digits, radix) = match trimmed
                .strip_prefix("0x")
                .or_else(|| trimmed.strip_prefix("0X"))
            {
                Some(rest) => (rest, 16),
                None => (trimmed, 10),
            };
            u32::from_str_radix(digits, radix).ok()
        }
        _ => None,
    }
}

/// A page size a caller sent, or why it cannot be used.
///
/// The erase arithmetic divides by this, so a zero has to be refused at the
/// edge rather than turned into a division by zero deeper in.
fn decode_page_size(op: &Value) -> Result<usize, String> {
    let page_size = op.get("page_size").and_then(Value::as_u64).unwrap_or(1024) as usize;
    if page_size == 0 {
        return Err("page_size must be non-zero".to_string());
    }
    Ok(page_size)
}

/// The optional family description an internal-flash operation carries.
///
/// The sidecar keeps no family table: the layer that read the library sends the
/// numbers the erase and program paths act on. The field is optional so an
/// operation that names no family keeps the register block this sidecar has
/// always built. When the object is present every number is required — a zero
/// or absent one is named in the error rather than replaced with the default
/// family's value, because a controller driven through another family's masks
/// erases the wrong pages.
///
/// The object:
///
/// ```json
/// "family": {
///   "controller": 0,
///   "regs_base": 1073872896,
///   "banks": 2,
///   "regs_base_dual_offset": 64,
///   "block": 2,
///   "sr_bsy_mask": 1,
///   "sr_error_mask": 20,
///   "cr_page_erase": 2,
///   "page": 1024,
///   "page_dual": 1024,
///   "optr_reg": 0,
///   "optr_dual_bit": 0,
///   "optr_dual_bit_small": 0,
///   "cr_bker": 0,
///   "device_id": 1040,
///   "verified_on_hardware": false
/// }
/// ```
///
/// `controller` is the code the library writes into its family table (0 F1,
/// 1 F2, 2 Lx, 3 L4, 4 H7). `block` is the programming width in bytes, and the
/// three masks are the status bits that report work and failure and the control
/// bits that select a page erase. `size_reg` is where the part reports its
/// capacity, in KiB, and `max_flash_kb` is the largest capacity the family has;
/// the erase reads the first and refuses a value outside `1..=max`. `page`,
/// `page_dual`, `optr_reg`, `optr_dual_bit`, `optr_dual_bit_small`,
/// `optr_dual_bit_clear`, `dual_above_kb` and `cr_bker` are what the erase needs
/// to take the part's own arrangement: they are zero for a family whose bank
/// count is fixed, and the erase then behaves as it always has.
/// `sector_uniform` is false for a family whose erase unit is a stepped sector
/// map rather than one page size. `banks` is how many banks the part presents,
/// and `regs_base_dual_offset` is how far the second bank's register block sits
/// above the first one's; both are one and zero for a part whose bank count is a
/// fixed property it does not have to name. `device_id` and `verified_on_hardware` are not
/// read here: they name the family in the log and report whether it was checked
/// on a part, which is [`family_claim`].
fn decode_family(op: &Value) -> Result<Option<upt_devices::stm32_flash::FlashFamily>, String> {
    let Some(value) = op.get("family") else {
        return Ok(None);
    };
    // A serialiser that renders an absent optional field as null still means
    // "no family", which is what an operation without the field has.
    if value.is_null() {
        return Ok(None);
    }
    if !value.is_object() {
        return Err("family must be an object".to_string());
    }
    let number = |name: &str| {
        value
            .get(name)
            .and_then(Value::as_u64)
            .and_then(|number| u32::try_from(number).ok())
    };
    // A bit position is a byte. A value that does not fit is not a bit of a
    // 32 bit register, so it is refused rather than truncated.
    let bit = |name: &str| -> Result<u8, String> {
        match number(name) {
            None => Ok(0),
            Some(value) => {
                u8::try_from(value).map_err(|_| format!("{name} is not a bit position: {value}"))
            }
        }
    };
    let controller = value
        .get("controller")
        .and_then(Value::as_u64)
        .and_then(|code| u8::try_from(code).ok());
    let family = upt_devices::stm32_flash::FlashFamily::from_numbers(
        controller,
        number("regs_base"),
        number("block"),
        number("sr_bsy_mask"),
        number("sr_error_mask"),
        number("cr_page_erase"),
    )
    .map_err(|error| error.to_string())?;
    // A family without a selecting bit is a single-bank description, so the
    // option numbers are not built at all: a zero bit is what the caller sends
    // when there is nothing to select.
    let dual_bit = bit("optr_dual_bit")?;
    let option = (dual_bit != 0).then(|| upt_devices::stm32_flash::BankOption {
        register: number("optr_reg").unwrap_or(0),
        dual_bit,
        small_bit: bit("optr_dual_bit_small").unwrap_or(0),
        dual_bit_clear: value
            .get("optr_dual_bit_clear")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        dual_above_kb: number("dual_above_kb").unwrap_or(0),
    });
    let family = family
        .with_banks(upt_devices::stm32_flash::FamilyBanks {
            page_single: number("page").unwrap_or(0),
            page_dual: number("page_dual").unwrap_or(0),
            banks: number("banks").unwrap_or(1),
            regs_base_dual_offset: number("regs_base_dual_offset").unwrap_or(0),
            size_reg: number("size_reg").unwrap_or(0),
            max_capacity_kb: number("max_flash_kb").unwrap_or(0),
            option,
            bank_select: number("cr_bker").unwrap_or(0),
            sector_uniform: value
                .get("sector_uniform")
                .and_then(Value::as_bool)
                .unwrap_or(true),
        })
        .map_err(|error| error.to_string())?;
    Ok(Some(family))
}

/// What the family object says about the family's own verification, as the
/// device id it was filed under and whether a check on a part was recorded.
///
/// The two are identity and a report rather than numbers the erase acts on, so
/// they are read here instead of being folded into the register description.
/// `None` means the operation carried no family at all, which is an operation
/// the caller described nothing for; a family object without the claim reads as
/// unverified, because nothing in it recorded a check.
fn family_claim(op: &Value) -> Option<(u32, bool)> {
    let family = op.get("family")?.as_object()?;
    let device_id = family
        .get("device_id")
        .and_then(Value::as_u64)
        .and_then(|value| u32::try_from(value).ok())
        .unwrap_or(0);
    let verified = family
        .get("verified_on_hardware")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Some((device_id, verified))
}

/// Say which family an operation is about to act on when it was never checked
/// on a part.
///
/// The claim is a report and never a gate: the erase and the program run the
/// same sequence whichever way it answers, and the one thing that changes is
/// this line. It is written once at the entry of the operation rather than from
/// inside the erase loop, so one request prints one line instead of one per page
/// or per programming step.
fn note_unverified_family(operation: &str, op: &Value) {
    let Some((device_id, verified)) = family_claim(op) else {
        return;
    };
    if verified {
        return;
    }
    eprintln!(
        "[upt_ch34x_sidecar] {operation}: family 0x{device_id:X} has not been verified on hardware"
    );
}

fn handle_swd_read_word(
    id: u64,
    op: &Value,
    adapter: &Ch347Swd,
    slot: &Option<PortShape>,
) -> Value {
    let shape = match shape_or_error(slot) {
        Ok(shape) => shape,
        Err((code, message)) => return error_response(id, code, message),
    };
    let Some(address) = decode_address(op) else {
        return error_response(id, INVALID_PARAMS, "missing or unreadable address");
    };
    match adapter.read_word(shape, address) {
        Ok(value) => success_response(id, json!({ "value": value })),
        Err(error) => swd_error(id, "read word", error),
    }
}

fn handle_swd_write_word(
    id: u64,
    op: &Value,
    adapter: &Ch347Swd,
    slot: &Option<PortShape>,
) -> Value {
    let shape = match shape_or_error(slot) {
        Ok(shape) => shape,
        Err((code, message)) => return error_response(id, code, message),
    };
    let Some(address) = decode_address(op) else {
        return error_response(id, INVALID_PARAMS, "missing or unreadable address");
    };
    let Some(value) = op.get("value").and_then(Value::as_u64) else {
        return error_response(id, INVALID_PARAMS, "missing value");
    };
    match adapter.write_word(shape, address, value as u32) {
        Ok(()) => success_response(id, json!({})),
        Err(error) => swd_error(id, "write word", error),
    }
}

/// Read a run of words with several travelling in one packet.
///
/// The per-word operation below issues seven exchanges for every word, which is
/// fine for a handful and hopeless for a whole part. This is what a bulk read
/// uses.
fn handle_swd_read_words(
    id: u64,
    op: &Value,
    adapter: &Ch347Swd,
    slot: &Option<PortShape>,
) -> Value {
    let shape = match shape_or_error(slot) {
        Ok(shape) => shape,
        Err((code, message)) => return error_response(id, code, message),
    };
    let Some(address) = decode_address(op) else {
        return error_response(id, INVALID_PARAMS, "missing or unreadable address");
    };
    let count = op.get("count").and_then(Value::as_u64).unwrap_or(0) as usize;
    if count == 0 {
        return error_response(id, INVALID_PARAMS, "count must be non-zero");
    }
    // Same reasoning as the byte-at-a-time read: the count drives an allocation
    // on both sides of the wire, so it is bounded before it is used.
    if count > upt_devices::target::MAX_TRANSFER_BYTES / 4 {
        return error_response(
            id,
            INVALID_PARAMS,
            format!(
                "count {count} exceeds the {} word transfer limit",
                upt_devices::target::MAX_TRANSFER_BYTES / 4
            ),
        );
    }
    let batch = op.get("batch").and_then(Value::as_u64).unwrap_or(64) as usize;

    match adapter.read_words(shape, address, count, batch) {
        Ok(values) => {
            let mut data = Vec::with_capacity(values.len() * 4);
            for value in values {
                data.extend_from_slice(&value.to_le_bytes());
            }
            success_response(id, json!({ "data_b64": STANDARD.encode(&data) }))
        }
        Err(error) => swd_error(id, "read words", error),
    }
}

/// Access to a halted part that also lets its core be used.
///
/// Programming an internal flash needs the part to do the writing, so this hands
/// the sequences both the memory access and the core control they need.
struct ProgrammerPort<'a> {
    adapter: &'a Ch347Swd,
    shape: PortShape,
}

impl upt_devices::target::TargetAccess for ProgrammerPort<'_> {
    fn read(&mut self, address: u32) -> Result<u32, SwdError> {
        self.adapter.read_word(self.shape, address)
    }

    fn write(&mut self, address: u32, value: u32) -> Result<(), SwdError> {
        self.adapter.write_word(self.shape, address, value)
    }

    fn write_halfword(&mut self, address: u32, value: u16) -> Result<(), SwdError> {
        self.adapter.write_halfword(self.shape, address, value)
    }

    /// The adapter can put a whole burst in one packet, which is what the flash
    /// sequences are written to ask for.
    fn write_pairs(&mut self, writes: &[(u32, u32)]) -> Result<(), SwdError> {
        self.adapter.write_pairs(self.shape, writes)
    }

    fn halt_core(&mut self) -> Result<(), SwdError> {
        self.adapter.halt_core(self.shape)
    }

    fn resume_core(&mut self) -> Result<(), SwdError> {
        self.adapter.resume_core(self.shape)
    }

    fn reset_core(&mut self) -> Result<(), SwdError> {
        self.adapter.reset_core(self.shape)
    }

    fn core_halted(&mut self) -> Result<bool, SwdError> {
        Ok(self.adapter.core_state(self.shape)?.halted)
    }

    fn read_core_register(&mut self, register: u16) -> Result<u32, SwdError> {
        self.adapter.read_core_register(self.shape, register)
    }

    fn write_core_register(&mut self, register: u16, value: u32) -> Result<(), SwdError> {
        self.adapter
            .write_core_register(self.shape, register, value)
    }
}

/// Erase pages of an internal flash.
fn handle_swd_erase_internal(
    id: u64,
    op: &Value,
    adapter: &Ch347Swd,
    slot: &Option<PortShape>,
) -> Value {
    let shape = match shape_or_error(slot) {
        Ok(shape) => shape,
        Err((code, message)) => return error_response(id, code, message),
    };
    let Some(address) = decode_address(op) else {
        return error_response(id, INVALID_PARAMS, "missing or unreadable address");
    };
    let length = op.get("length").and_then(Value::as_u64).unwrap_or(0) as usize;
    if length == 0 {
        return error_response(id, INVALID_PARAMS, "length must be non-zero");
    }
    let page_size = match decode_page_size(op) {
        Ok(page_size) => page_size,
        Err(message) => return error_response(id, INVALID_PARAMS, message),
    };
    let family = match decode_family(op) {
        Ok(family) => family,
        Err(message) => return error_response(id, INVALID_PARAMS, message),
    };
    let registers = match family {
        Some(family) => family.registers(),
        None => upt_devices::stm32_flash::FlashRegisters::f1(),
    };
    // Said before the erase starts: the family this request is about to erase
    // through has not been checked on a part.
    note_unverified_family("erase", op);

    let mut port = ProgrammerPort { adapter, shape };
    let mut flash = upt_devices::stm32_flash::InternalFlash::new(&mut port, registers, page_size);
    // The part's own arrangement decides the erase unit and where the second
    // bank's numbering restarts, and on a family whose sectors step it decides
    // the size of every one of them. The erase reads the part's capacity from
    // the register the description names, so a family that describes no
    // arrangement is acted on exactly as before while a described part is erased
    // by its own numbers.
    let geometry = match family {
        Some(family) => match family.erase_geometry() {
            Ok(geometry) => geometry,
            Err(error) => return error_response(id, INVALID_PARAMS, error.to_string()),
        },
        None => None,
    };
    flash.set_erase_geometry(geometry);
    // The part's second bank, when it has one: its registers either sit in a
    // block of their own or the bank is named by a control bit of the erase. A
    // description that says neither is refused at the first address inside that
    // bank rather than driven through the first bank's registers.
    let second_bank = match family {
        Some(family) => match family.second_bank() {
            Ok(second) => second,
            Err(error) => return error_response(id, INVALID_PARAMS, error.to_string()),
        },
        None => None,
    };
    flash.set_second_bank(second_bank);
    match flash.erase_range(address, length, &mut |_, _| {}) {
        Ok(()) => success_response(id, json!({ "erased": length })),
        Err(error) => swd_error(id, "erase", error),
    }
}

/// Program an internal flash, with the part doing the writing.
fn handle_swd_program_internal(
    id: u64,
    op: &Value,
    adapter: &Ch347Swd,
    slot: &Option<PortShape>,
) -> Value {
    let shape = match shape_or_error(slot) {
        Ok(shape) => shape,
        Err((code, message)) => return error_response(id, code, message),
    };
    let Some(address) = decode_address(op) else {
        return error_response(id, INVALID_PARAMS, "missing or unreadable address");
    };
    let Some(data_b64) = op.get("data_b64").and_then(Value::as_str) else {
        return error_response(id, INVALID_PARAMS, "missing data_b64");
    };
    let Ok(bytes) = STANDARD.decode(data_b64) else {
        return error_response(id, INVALID_PARAMS, "data_b64 is not valid base64");
    };
    let page_size = match decode_page_size(op) {
        Ok(page_size) => page_size,
        Err(message) => return error_response(id, INVALID_PARAMS, message),
    };
    let family = match decode_family(op) {
        Ok(family) => family,
        Err(message) => return error_response(id, INVALID_PARAMS, message),
    };
    let registers = match family {
        Some(family) => family.registers(),
        None => upt_devices::stm32_flash::FlashRegisters::f1(),
    };
    // A description that names a family also names the width one programming
    // step takes; the default is the halfword this sidecar has always used.
    let program_width = family.map_or(2, |family| family.block as usize);
    // Said once, before the part is stopped: the family this request is about to
    // program through has not been checked on a part.
    note_unverified_family("program", op);

    let mut port = ProgrammerPort { adapter, shape };

    // The core has to be stopped before it is asked to run anything.
    if let Err(error) = port.halt_core() {
        return swd_error(id, "halt", error);
    }

    let outcome = {
        let mut flash =
            upt_devices::stm32_flash::InternalFlash::new(&mut port, registers, page_size);
        flash.set_program_width(program_width);
        // Same rule as the erase: a part with a second bank is driven through
        // that bank's own block, and a part whose second bank nothing names is
        // refused at an address inside it.
        let second_bank = match family {
            Some(family) => match family.second_bank() {
                Ok(second) => second,
                Err(error) => return error_response(id, INVALID_PARAMS, error.to_string()),
            },
            None => None,
        };
        flash.set_second_bank(second_bank);
        flash.program_via_core(address, &bytes, &mut |_, _| {})
    };

    // Restart the part either way: it was stopped part way through a routine,
    // and restarting is what leaves it in a state it understands.
    let _ = port.reset_core();

    match outcome {
        Ok(()) => success_response(id, json!({ "written": bytes.len() })),
        Err(error) => swd_error(id, "program", error),
    }
}

fn handle_swd_read_memory(
    id: u64,
    op: &Value,
    adapter: &Ch347Swd,
    slot: &Option<PortShape>,
) -> Value {
    let shape = match shape_or_error(slot) {
        Ok(shape) => shape,
        Err((code, message)) => return error_response(id, code, message),
    };
    let Some(address) = decode_address(op) else {
        return error_response(id, INVALID_PARAMS, "missing or unreadable address");
    };
    let length = op.get("length").and_then(Value::as_u64).unwrap_or(0) as usize;
    // Reads are whole words, so a length that is not a multiple of four cannot
    // be served.
    if length == 0 || !length.is_multiple_of(4) {
        return error_response(
            id,
            INVALID_PARAMS,
            "length must be a non-zero multiple of four",
        );
    }
    // The length becomes an allocation and a loop count, so it is bounded before
    // either happens rather than after.
    if length > upt_devices::target::MAX_TRANSFER_BYTES {
        return error_response(
            id,
            INVALID_PARAMS,
            format!(
                "length {length} exceeds the {} byte transfer limit",
                upt_devices::target::MAX_TRANSFER_BYTES
            ),
        );
    }

    let mut data = Vec::with_capacity(length);
    let words = length / 4;
    for index in 0..words {
        let at = address.wrapping_add((index as u32) * 4);
        match adapter.read_word(shape, at) {
            Ok(value) => data.extend_from_slice(&value.to_le_bytes()),
            Err(error) => return swd_error(id, "read memory", error),
        }
    }
    success_response(id, json!({ "data_b64": STANDARD.encode(&data) }))
}

fn handle_swd_spi_transfer(
    id: u64,
    op: &Value,
    adapter: &Ch347Swd,
    slot: &Option<PortShape>,
) -> Value {
    let shape = match shape_or_error(slot) {
        Ok(shape) => shape,
        Err((code, message)) => return error_response(id, code, message),
    };
    let Some(tx_b64) = op.get("tx_b64").and_then(Value::as_str) else {
        return error_response(id, INVALID_PARAMS, "missing tx_b64");
    };
    let Ok(tx) = STANDARD.decode(tx_b64) else {
        return error_response(id, INVALID_PARAMS, "tx_b64 is not valid base64");
    };
    let dummy = op.get("dummy_len").and_then(Value::as_u64).unwrap_or(0) as usize;
    let rx_len = op.get("rx_len").and_then(Value::as_u64).unwrap_or(0) as usize;

    match adapter.rp2350_spi_transfer(shape, &tx, dummy, rx_len) {
        Ok(bytes) => success_response(id, json!({ "rx_b64": STANDARD.encode(&bytes) })),
        Err(error) => swd_error(id, "spi transfer", error),
    }
}

// ---------------------------------------------------------------------------
// Main loop.
// ---------------------------------------------------------------------------

/// What a session is driving.
///
/// The programmer paths use the existing device abstraction. The debug path is
/// separate because it talks to the adapter's driver interface directly rather
/// than through the SPI or I2C setup, and its state is a port shape rather than
/// a selected chip.
enum SessionBackend {
    Programmer(Ch34xDevice),
    Swd {
        adapter: Ch347Swd,
        shape: Option<PortShape>,
    },
}

struct Session {
    id: String,
    backend: SessionBackend,
}

fn main() {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = stdin.lock();
    let mut writer = stdout.lock();
    let mut session: Option<Session> = None;
    let mut next_session_id: u64 = 1;

    eprintln!("[upt_ch34x_sidecar] ready");

    loop {
        let payload = match read_frame(&mut reader) {
            Ok(payload) => payload,
            Err(e) => {
                eprintln!("[upt_ch34x_sidecar] read error: {e}");
                break;
            }
        };

        // Every frame is answered, including one that cannot be parsed. A
        // request left unanswered desynchronises the stream: the client is
        // waiting for a frame, so whatever arrives next is matched to the wrong
        // call and nothing lines up again.
        let request: Value = match serde_json::from_slice(&payload) {
            Ok(request) => request,
            Err(error) => {
                eprintln!("[upt_ch34x_sidecar] invalid JSON request: {error}");
                let failure =
                    error_response(0, INVALID_PARAMS, format!("invalid JSON request: {error}"));
                if !reply(&mut writer, &failure) {
                    break;
                }
                continue;
            }
        };

        let Some(id) = request.get("id").and_then(Value::as_u64) else {
            eprintln!("[upt_ch34x_sidecar] request without a numeric id");
            let failure = error_response(0, INVALID_PARAMS, "request without a numeric id");
            if !reply(&mut writer, &failure) {
                break;
            }
            continue;
        };
        let method = request.get("method").and_then(Value::as_str).unwrap_or("");
        let params = request.get("params").cloned().unwrap_or_else(|| json!({}));

        // A handler that panics would otherwise end the process, and the client
        // would see stdout close with no explanation. Catching it here turns the
        // worst failure available — a silent dead connection — into an error the
        // caller can report.
        let dispatched = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match method {
            "handshake" => {
                eprintln!("[upt_ch34x_sidecar] handshake");
                success_response(
                    id,
                    json!({
                        "protocol_version": 1,
                        "name": "upt.hal.ch34x-sidecar",
                        "version": "1.0.0",
                        "plugin_api": 1,
                        "capabilities": {
                            "spi": {
                                "pins": ["CS0", "SCK", "MOSI", "MISO"],
                                "max_frame": 4092,
                                "max_freq_khz": 60_000
                            }
                        }
                    }),
                )
            }
            "probe" => {
                eprintln!("[upt_ch34x_sidecar] probe");
                let devices = probe_devices();
                eprintln!(
                    "[upt_ch34x_sidecar] probe found {} CH34X device(s)",
                    devices.len()
                );
                success_response(id, json!({ "devices": devices }))
            }
            "open" => handle_open(id, &params, &mut session, &mut next_session_id),
            "close" => {
                let sid = params
                    .get("session_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                match session.as_ref() {
                    Some(current) if current.id == sid => {
                        eprintln!("[upt_ch34x_sidecar] close session={sid}");
                        session = None;
                        success_response(id, json!({}))
                    }
                    _ => error_response(id, BUSY, "close before open or unknown session_id"),
                }
            }
            "execute" => {
                let sid = params
                    .get("session_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                match session.as_mut() {
                    Some(current) if current.id == sid => {
                        let op = params.get("op").cloned().unwrap_or_else(|| json!({}));
                        let op_name = op.get("op").and_then(Value::as_str).unwrap_or("");
                        trace_request(op_name, &op, sid);
                        match &mut current.backend {
                            SessionBackend::Programmer(device) => match op_name {
                                "spi_transact" => handle_spi_transact(id, &op, device),
                                "gpio_set" => {
                                    eprintln!("[upt_ch34x_sidecar] gpio_set denied");
                                    error_response(
                                        id,
                                        CAPABILITY_NOT_EXPOSED,
                                        "capability not exposed: gpio_set",
                                    )
                                }
                                other => error_response(
                                    id,
                                    CAPABILITY_NOT_EXPOSED,
                                    format!("capability not exposed: {other}"),
                                ),
                            },
                            SessionBackend::Swd { adapter, shape } => match op_name {
                                "swd_enter" => handle_swd_enter(id, &op, adapter),
                                "swd_identify" => handle_swd_identify(id, &op, adapter, shape),
                                "swd_power_up" => handle_swd_power_up(id, adapter),
                                "swd_read_word" => handle_swd_read_word(id, &op, adapter, shape),
                                "swd_write_word" => handle_swd_write_word(id, &op, adapter, shape),
                                "swd_read_memory" => {
                                    handle_swd_read_memory(id, &op, adapter, shape)
                                }
                                "swd_read_words" => handle_swd_read_words(id, &op, adapter, shape),
                                "swd_program_internal" => {
                                    handle_swd_program_internal(id, &op, adapter, shape)
                                }
                                "swd_erase_internal" => {
                                    handle_swd_erase_internal(id, &op, adapter, shape)
                                }
                                "swd_spi_transfer" => {
                                    handle_swd_spi_transfer(id, &op, adapter, shape)
                                }
                                other => error_response(
                                    id,
                                    CAPABILITY_NOT_EXPOSED,
                                    format!("capability not exposed: {other}"),
                                ),
                            },
                        }
                    }
                    _ => error_response(id, BUSY, "execute before open or unknown session_id"),
                }
            }
            _ => error_response(id, METHOD_NOT_FOUND, format!("method not found: {method}")),
        }));

        let response = match dispatched {
            Ok(response) => response,
            Err(payload) => {
                let text = panic_text(payload.as_ref());
                eprintln!("[upt_ch34x_sidecar] request {id} panicked: {text}");
                error_response(id, SERVER_ERROR, text)
            }
        };

        if !reply(&mut writer, &response) {
            break;
        }
    }

    eprintln!("[upt_ch34x_sidecar] exiting");
}

/// Write one response frame.
///
/// False means the pipe is gone and the caller should stop. Encoding happens
/// here as well, so a reply that cannot be built is reported rather than
/// panicked on.
fn reply<W: Write>(writer: &mut W, response: &Value) -> bool {
    let payload = match serde_json::to_vec(response) {
        Ok(payload) => payload,
        Err(error) => {
            eprintln!("[upt_ch34x_sidecar] response encoding failed: {error}");
            return false;
        }
    };
    if let Err(error) = write_frame(writer, &payload) {
        eprintln!("[upt_ch34x_sidecar] write error: {error}");
        return false;
    }
    if let Err(error) = writer.flush() {
        eprintln!("[upt_ch34x_sidecar] flush error: {error}");
        return false;
    }
    true
}

/// What a caught panic was carrying.
fn panic_text(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(text) = payload.downcast_ref::<&str>() {
        format!("internal error: {text}")
    } else if let Some(text) = payload.downcast_ref::<String>() {
        format!("internal error: {text}")
    } else {
        "internal error: the handler panicked".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_encode_decode_roundtrip() {
        let payload = b"{\"id\":7,\"method\":\"handshake\",\"params\":{}}";
        let frame = encode_frame(payload).expect("payload should encode");
        let mut cursor = &frame[..];
        let decoded = read_frame(&mut cursor).expect("frame should decode");
        assert_eq!(decoded, payload);
        assert!(cursor.is_empty());
    }

    #[test]
    fn spi_transact_decodes_valid_base64_and_read_len() {
        let op = json!({
            "op": "spi_transact",
            "write_b64": STANDARD.encode([0x03, 0x9F, 0x00]),
            "read_len": 4
        });
        let decoded = decode_spi_transact(&op).expect("op should decode");
        assert_eq!(decoded.write_bytes, [0x03, 0x9F, 0x00]);
        assert_eq!(decoded.read_len, 4);
    }

    #[test]
    fn spi_transact_rejects_malformed_base64() {
        let op = json!({
            "op": "spi_transact",
            "write_b64": "!!!not-base64!!!",
            "read_len": 1
        });
        let (code, message) = decode_spi_transact(&op).expect_err("base64 should be rejected");
        assert_eq!(code, INVALID_PARAMS);
        assert!(message.contains("invalid write_b64"), "{message}");
    }

    #[test]
    fn spi_transact_rejects_missing_read_len() {
        let op = json!({
            "op": "spi_transact",
            "write_b64": ""
        });
        let (code, message) =
            decode_spi_transact(&op).expect_err("missing read_len should be rejected");
        assert_eq!(code, INVALID_PARAMS);
        assert!(message.contains("missing read_len"), "{message}");
    }

    #[test]
    fn spi_transact_rejects_non_unsigned_read_len() {
        let op = json!({
            "op": "spi_transact",
            "write_b64": "",
            "read_len": -1
        });
        let (code, message) =
            decode_spi_transact(&op).expect_err("negative read_len should be rejected");
        assert_eq!(code, INVALID_PARAMS);
        assert!(message.contains("unsigned integer"), "{message}");
    }

    #[test]
    fn parses_index_and_bus_addr_device_ids() {
        let parsed = parse_ch34x_device_id("ch34x:ch341:2").expect("index id should parse");
        assert_eq!(parsed.kind, ChipKind::Ch341A);
        assert_eq!(parsed.location, DeviceLocation::DllIndex(2));

        let parsed = parse_ch34x_device_id("ch34x:ch347:3:9").expect("bus:addr id should parse");
        assert_eq!(parsed.kind, ChipKind::Ch347T);
        assert_eq!(
            parsed.location,
            DeviceLocation::UsbBusAddr { bus: 3, address: 9 }
        );

        let parsed = parse_ch34x_device_id("ch34x:ch347f:1").expect("ch347f id should parse");
        assert_eq!(parsed.kind, ChipKind::Ch347F);
        assert_eq!(parsed.location, DeviceLocation::DllIndex(1));
    }

    #[test]
    fn rejects_malformed_device_ids() {
        assert!(parse_ch34x_device_id("serprog:COM3").is_err());
        assert!(parse_ch34x_device_id("ch34x:ch999:0").is_err());
        assert!(parse_ch34x_device_id("ch34x:ch341:1:2:3").is_err());
        assert!(parse_ch34x_device_id("ch34x:ch341").is_err());
        assert!(parse_ch34x_device_id("ch34x:ch341:256:1").is_err());
    }

    #[test]
    fn a_zero_page_size_is_refused_at_the_edge() {
        let refused =
            decode_page_size(&json!({ "page_size": 0 })).expect_err("a zero must be refused");
        assert_eq!(refused, "page_size must be non-zero");
        // Absent means the documented default; anything else is taken as given.
        assert_eq!(decode_page_size(&json!({})), Ok(1024));
        assert_eq!(decode_page_size(&json!({ "page_size": 4096 })), Ok(4096));
    }

    #[test]
    fn an_operation_without_a_family_names_none() {
        assert!(decode_family(&json!({ "op": "swd_erase_internal" }))
            .expect("the field is optional")
            .is_none());
        // A serialiser that writes the absent field as null means the same.
        assert!(decode_family(&json!({ "family": null }))
            .expect("null is absent")
            .is_none());
        // Anything that is not an object cannot be a description.
        assert!(decode_family(&json!({ "family": 7 })).is_err());
    }

    #[test]
    fn a_family_with_a_zero_or_missing_number_is_refused_by_name() {
        let zero_mask = json!({
            "family": {
                "controller": 0,
                "regs_base": 0x4002_2000,
                "block": 2,
                "sr_bsy_mask": 1,
                "sr_error_mask": 0,
                "cr_page_erase": 2
            }
        });
        let message = decode_family(&zero_mask).expect_err("a zero mask must be refused");
        assert!(message.contains("sr_error_mask"), "{message}");

        let missing = json!({
            "family": {
                "controller": 0,
                "regs_base": 0x4002_2000,
                "block": 2,
                "sr_bsy_mask": 1,
                "cr_page_erase": 2
            }
        });
        let message = decode_family(&missing).expect_err("a missing mask must be refused");
        assert!(message.contains("sr_error_mask"), "{message}");
    }

    #[test]
    fn a_complete_family_reaches_the_register_description() {
        let op = json!({
            "family": {
                "controller": 0,
                "regs_base": 0x4002_2000,
                "block": 2,
                "sr_bsy_mask": 1,
                "sr_error_mask": 0x14,
                "cr_page_erase": 4
            }
        });
        let family = decode_family(&op)
            .expect("a complete description decodes")
            .expect("the field is present");
        let registers = family.registers();
        assert_eq!(registers.control, 0x4002_2010);
        assert_eq!(registers.error_mask, 0x14);
        assert_eq!(registers.page_erase, 4);
    }

    #[test]
    fn a_family_object_says_whether_it_was_verified() {
        // The pair is what the log line is built from, so both answers and the
        // id they name have to come out of the object.
        assert_eq!(
            family_claim(
                &json!({ "family": { "device_id": 0x410, "verified_on_hardware": true } })
            ),
            Some((0x410, true))
        );
        assert_eq!(
            family_claim(
                &json!({ "family": { "device_id": 0x411, "verified_on_hardware": false } })
            ),
            Some((0x411, false))
        );
        // A description that carries no claim is not a claim of verification:
        // nothing in it recorded a check, so it reads unverified.
        assert_eq!(
            family_claim(&json!({ "family": { "device_id": 0x413 } })),
            Some((0x413, false))
        );
        // An operation that describes no family has nothing to report.
        assert_eq!(family_claim(&json!({ "op": "swd_erase_internal" })), None);
        assert_eq!(family_claim(&json!({ "family": null })), None);
    }

    #[test]
    fn a_caught_panic_carries_its_message() {
        let from_str: Box<dyn std::any::Any + Send> = Box::new("boom");
        assert_eq!(panic_text(from_str.as_ref()), "internal error: boom");
        let from_string: Box<dyn std::any::Any + Send> = Box::new(String::from("bang"));
        assert_eq!(panic_text(from_string.as_ref()), "internal error: bang");
        // A panic payload need not carry text at all.
        let unknown: Box<dyn std::any::Any + Send> = Box::new(7u32);
        assert_eq!(
            panic_text(unknown.as_ref()),
            "internal error: the handler panicked"
        );
    }
}
