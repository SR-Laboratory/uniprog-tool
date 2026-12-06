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

const FRAME_HEADER_LEN: usize = 8;
const MAX_FRAME_LEN: usize = 64 * 1024 * 1024;

const CAPABILITY_NOT_EXPOSED: i32 = -32001;
const BUSY: i32 = -32002;
const INVALID_PARAMS: i32 = -32602;
const METHOD_NOT_FOUND: i32 = -32601;
const SERVER_ERROR: i32 = -32000;

// ---------------------------------------------------------------------------
// Frame helpers (same wire format as examples/serprog_sidecar.rs).
// ---------------------------------------------------------------------------

fn encode_frame(json: &[u8], data: &[u8]) -> Result<Vec<u8>, String> {
    let json_len = u32::try_from(json.len())
        .map_err(|_| format!("json payload too large to frame: {} bytes", json.len()))?;
    let data_len = u32::try_from(data.len())
        .map_err(|_| format!("data payload too large to frame: {} bytes", data.len()))?;
    let mut frame = Vec::with_capacity(FRAME_HEADER_LEN + json.len() + data.len());
    frame.extend_from_slice(&json_len.to_le_bytes());
    frame.extend_from_slice(&data_len.to_le_bytes());
    frame.extend_from_slice(json);
    frame.extend_from_slice(data);
    Ok(frame)
}

fn write_frame(writer: &mut dyn Write, json: &[u8]) -> Result<(), String> {
    let frame = encode_frame(json, &[])?;
    writer
        .write_all(&frame)
        .map_err(|e| format!("failed to write frame: {e}"))
}

fn write_frame_with_data(writer: &mut dyn Write, json: &[u8], data: &[u8]) -> Result<(), String> {
    let frame = encode_frame(json, data)?;
    writer
        .write_all(&frame)
        .map_err(|e| format!("failed to write frame: {e}"))
}

fn read_frame<R: Read>(reader: &mut R) -> Result<(Vec<u8>, Vec<u8>), String> {
    let mut header = [0u8; FRAME_HEADER_LEN];
    reader
        .read_exact(&mut header)
        .map_err(|e| format!("failed to read {FRAME_HEADER_LEN}-byte frame header: {e}"))?;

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
    Ok((json, data))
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
    let (kind, retryable) = error_kind(code);
    error_body(id, kind, retryable, message, Value::Null)
}

/// The stable name a numeric code travels under, and whether the same request
/// may be retried unchanged.
fn error_kind(code: i32) -> (&'static str, bool) {
    if code == INVALID_PARAMS {
        ("invalid_params", false)
    } else if code == METHOD_NOT_FOUND {
        ("method_not_found", false)
    } else if code == CAPABILITY_NOT_EXPOSED {
        ("capability_not_exposed", false)
    } else if code == BUSY {
        ("busy", true)
    } else {
        ("internal", false)
    }
}

fn error_body(
    id: u64,
    kind: &str,
    retryable: bool,
    detail: impl Into<String>,
    context: Value,
) -> Value {
    json!({ "id": id, "error": {
        "code": kind,
        "retryable": retryable,
        "detail": detail.into(),
        "context": context,
    } })
}

/// The session a method needs was never opened, or its id names nothing.
///
/// This is not a `busy`: the caller's recovery is to open a session, and the
/// same request fails the same way until it does.
fn not_open(id: u64, method: &str) -> Value {
    error_body(
        id,
        "not_open",
        true,
        format!("{method} before open or unknown session"),
        json!({ "method": method }),
    )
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

/// The interfaces the experimental in-process transports can drive.
///
/// Empty unless the switch is on: a transport that reports devices while it is
/// off would offer a device the rest of the stack cannot open.
#[cfg(all(windows, hal_backend_dll))]
fn native_ch34x_devices() -> Vec<Value> {
    if !ch34x::native_ch34x_enabled() {
        return Vec::new();
    }
    match ch34x::enumerate_native_ch34x() {
        Ok(found) => found
            .into_iter()
            .map(|(index, kind)| {
                let (wire, label) = kind_wire(kind);
                device_json(
                    format!("ch34x:{wire}:{index}"),
                    wire,
                    format!("{label} at in-process index {index}"),
                )
            })
            .collect(),
        Err(e) => {
            eprintln!("[upt_ch34x_sidecar] native enumeration error: {e}");
            Vec::new()
        }
    }
}

#[cfg(hal_backend_dll)]
fn probe_programmer_devices() -> Vec<Value> {
    // The experimental transports own the whole family while the switch is on.
    // Mixing the two sources would offer one adapter twice and leave it unclear
    // which backend answered.
    if ch34x::native_ch34x_enabled() {
        return native_ch34x_devices();
    }

    match ch34x::DllHal::enumerate() {
        Ok(found) => found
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

fn handle_open(id: u64, params: &Value, session: &mut Option<Session>) -> Value {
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
                // The handle names the device, not an allocation: a client that
                // reopens the same device gets the same handle back, so a
                // session it lost can be recovered without every caller being
                // told a new id.
                let sid = format!("swd:{device_id}");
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
            let sid = format!("ch34x:{device_id}");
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
    // The length becomes an allocation and a transfer count, so it is bounded
    // here rather than at the allocation: a frame asking for a terabyte is a
    // request to die, not a request to serve.
    if read_len > upt_devices::target::MAX_TRANSFER_BYTES {
        return Err((
            INVALID_PARAMS,
            format!(
                "read_len {read_len} exceeds the transfer limit {}",
                upt_devices::target::MAX_TRANSFER_BYTES
            ),
        ));
    }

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
    let kind = if error.operation == "cancelled" {
        // The operation did not fail; it was stopped on purpose. Which flag
        // ended it tells a caller's cancel from a deadline.
        if CANCEL_TASK.load(std::sync::atomic::Ordering::Relaxed) == id {
            "cancelled"
        } else {
            "timeout"
        }
    } else {
        match what {
            "halt" => "halt_failed",
            "program" => "program_failed",
            "erase" => "erase_failed",
            "identify" => "identify_failed",
            _ => "internal",
        }
    };
    error_body(
        id,
        kind,
        false,
        format!("{what} failed: {error}"),
        json!({ "stage": what }),
    )
}

/// How long an operation may run before it is stopped between its own units.
const DEFAULT_ERASE_DEADLINE_MS: u64 = 120_000;
const DEFAULT_PROGRAM_DEADLINE_MS: u64 = 300_000;

/// The request a cancel frame named.
///
/// The reader thread sets it; the operation's progress closure compares it with
/// its own id, so a cancel that arrives late — after its operation finished —
/// cannot stop the next one.
static CANCEL_TASK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The moment past which an operation is stopped between units.
///
/// The caller may name its own deadline; without one the operation's default
/// applies, and a deadline of zero means no limit.
fn deadline_for(op: &Value, default_ms: u64) -> Option<std::time::Instant> {
    let ms = op
        .get("deadline_ms")
        .and_then(Value::as_u64)
        .unwrap_or(default_ms);
    if ms == 0 {
        return None;
    }
    Some(std::time::Instant::now() + std::time::Duration::from_millis(ms))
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
///   "cr_start_bit": 7,
///   "cr_page_shift": 8,
///   "cr_completion_bit": 0,
///   "cr_psize": 48,
///   "cr_program": 50,
///   "regs_key": 4,
///   "regs_status": 16,
///   "regs_control": 12,
///   "regs_clear": 20,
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
/// fixed property it does not have to name. The nine fields from `cr_start_bit`
/// to `regs_clear` are the positions a control word is built from, and they are
/// required for a family whose controller assembles its whole word per part
/// ([`decode_control`]); for a family whose controller answers with fixed bits
/// they are not read, which is what keeps a description that predates them on
/// exactly the path it takes today. `device_id` and `verified_on_hardware` are not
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
    // A family whose controller assembles its whole control word per part names
    // no fixed start bit and no fixed programming select: without the positions
    // that word is built from, the erase and program paths would write a word
    // with nothing to start them, the part would do neither, and the operation
    // would still report success. Those positions are therefore required for
    // such a family, and a description that arrives without them is refused by
    // name. A family whose controller answers with fixed bits is untouched here,
    // which is what keeps a request written before these keys existed on exactly
    // the path it takes today.
    let family = if family.controller.encodes_control_per_part() {
        family.with_control(decode_control(value)?)
    } else {
        family
    };
    Ok(Some(family))
}

/// The positions a family that assembles its own control word is built from.
///
/// Every one of the nine is required, because the controller answers for none of
/// them: the start bit, the position of the sector number, the parallelism bits,
/// the word that selects programming and the four register offsets are the whole
/// description of how the operation reaches the part. A number that is absent,
/// unreadable or zero where zero names no position is reported with its own name
/// rather than replaced from another family — a word assembled from a
/// neighbour's positions writes the wrong sector, and one assembled from no
/// positions writes nothing while the part answers as though it had worked.
fn decode_control(value: &Value) -> Result<upt_devices::stm32_flash::FamilyControl, String> {
    let number = |name: &str| -> Result<u32, String> {
        value
            .get(name)
            .and_then(Value::as_u64)
            .and_then(|number| u32::try_from(number).ok())
            .ok_or_else(|| format!("family describes its own control word but {name} is missing"))
    };
    // A position that does not fit a byte is not a bit of a 32 bit register, and
    // position zero is not one of these blocks' bits: the start bit sits at 5 or
    // 7 and the sector number never starts at the bottom of the word.
    let position = |name: &str| -> Result<u8, String> {
        let number = number(name)?;
        match u8::try_from(number) {
            Ok(0) => Err(format!(
                "family describes its own control word but {name} is zero"
            )),
            Ok(position) => Ok(position),
            Err(_) => Err(format!("{name} is not a bit position: {number}")),
        }
    };
    // An offset names one of the four registers relative to the family's base, so
    // zero names the base itself rather than a register this block has.
    let offset = |name: &str| -> Result<u8, String> {
        let number = number(name)?;
        match u8::try_from(number) {
            Ok(0) => Err(format!(
                "family describes its own control word but {name} is zero"
            )),
            Ok(offset) => Ok(offset),
            Err(_) => Err(format!("{name} is not a register offset: {number}")),
        }
    };
    // The completion flag is the one position a word may describe with zero: a
    // family whose part ends by clearing its busy flag names no flag, and that
    // is a description rather than a gap.
    let completion_bit = {
        let number = number("cr_completion_bit")?;
        u8::try_from(number)
            .map_err(|_| format!("cr_completion_bit is not a bit position: {number}"))?
    };
    // A zero programming word selects no operation at all, which is the same
    // silence this path exists to refuse.
    let program = match number("cr_program")? {
        0 => {
            return Err("family describes its own control word but cr_program is zero".to_string())
        }
        program => program,
    };
    Ok(upt_devices::stm32_flash::FamilyControl {
        start_bit: position("cr_start_bit")?,
        page_shift: position("cr_page_shift")?,
        psize: number("cr_psize")?,
        completion_bit,
        program,
        key: offset("regs_key")?,
        status: offset("regs_status")?,
        control: offset("regs_control")?,
        clear: offset("regs_clear")?,
    })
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
    payload: &mut Option<Vec<u8>>,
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
            if wants_inline(op) {
                let length = data.len();
                *payload = Some(data);
                success_response(id, json!({ "data": { "inline": length } }))
            } else {
                success_response(id, json!({ "data_b64": STANDARD.encode(&data) }))
            }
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
    events: &mut dyn Write,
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
    // The bank boundary is half of the capacity the part reports, and a family
    // whose erase unit is fixed still reports one. The pair travels on its own
    // because the arrangement only exists for the families whose unit depends
    // on the part.
    if let Some(family) = family {
        flash.set_capacity_register(family.size_reg, family.max_capacity_kb);
    }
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
    // Progress is reported page by page while the erase runs, and only when the
    // caller asked for it: a client that reads one reply per request would take
    // the first event for its answer.
    let progress = op.get("progress").and_then(Value::as_bool).unwrap_or(false);
    let deadline = deadline_for(op, DEFAULT_ERASE_DEADLINE_MS);
    let mut report = |done: usize, total: usize| {
        if progress {
            emit_progress(events, id, done, total);
        }
        if !(match deadline {
            Some(at) => std::time::Instant::now() < at,
            None => true,
        }) {
            return false;
        }
        CANCEL_TASK.load(std::sync::atomic::Ordering::Relaxed) != id
    };
    match flash.erase_range_until(address, length, &mut report) {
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
    data: &[u8],
    events: &mut dyn Write,
) -> Value {
    let shape = match shape_or_error(slot) {
        Ok(shape) => shape,
        Err((code, message)) => return error_response(id, code, message),
    };
    let Some(address) = decode_address(op) else {
        return error_response(id, INVALID_PARAMS, "missing or unreadable address");
    };
    // The image arrives beside the JSON when the client sends one; the older
    // base64 field is still read, so a client that has not moved yet works.
    let bytes = if !data.is_empty() {
        if let Some(declared) = op
            .get("data")
            .and_then(|value| value.get("inline"))
            .and_then(Value::as_u64)
        {
            if declared as usize != data.len() {
                return error_response(
                    id,
                    INVALID_PARAMS,
                    format!(
                        "the frame carries {} data bytes but declares {declared}",
                        data.len()
                    ),
                );
            }
        }
        data.to_vec()
    } else {
        let Some(data_b64) = op.get("data_b64").and_then(Value::as_str) else {
            return error_response(id, INVALID_PARAMS, "missing data_b64");
        };
        let Ok(decoded) = STANDARD.decode(data_b64) else {
            return error_response(id, INVALID_PARAMS, "data_b64 is not valid base64");
        };
        decoded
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
        // Programming needs the same boundary the erase does: the block that
        // serves a run is chosen by half of the part's own capacity.
        if let Some(family) = family {
            flash.set_capacity_register(family.size_reg, family.max_capacity_kb);
        }
        // The arrangement carries the part's capacity, which is what places the
        // second bank's block. Programming needs it for the same reason the
        // erase does: a run inside a smaller part's second bank would otherwise
        // be armed on the first bank's block and land in the wrong half.
        let geometry = match family {
            Some(family) => match family.erase_geometry() {
                Ok(geometry) => geometry,
                Err(error) => return error_response(id, INVALID_PARAMS, error.to_string()),
            },
            None => None,
        };
        flash.set_erase_geometry(geometry);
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
        let progress = op.get("progress").and_then(Value::as_bool).unwrap_or(false);
        let deadline = deadline_for(op, DEFAULT_PROGRAM_DEADLINE_MS);
        let mut report = |done: usize, total: usize| {
            if progress {
                emit_progress(events, id, done, total);
            }
            if !(match deadline {
                Some(at) => std::time::Instant::now() < at,
                None => true,
            }) {
                return false;
            }
            CANCEL_TASK.load(std::sync::atomic::Ordering::Relaxed) != id
        };
        flash.program_via_core_until(address, &bytes, &mut report)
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
    payload: &mut Option<Vec<u8>>,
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
    if wants_inline(op) {
        let length = data.len();
        *payload = Some(data);
        success_response(id, json!({ "data": { "inline": length } }))
    } else {
        success_response(id, json!({ "data_b64": STANDARD.encode(&data) }))
    }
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

/// Translate a flat operation name into the table's own spelling.
///
/// The dotted name is what a Pulsar caller writes; the table keeps the names
/// the protocol used before it was flattened, so the translation lives in one
/// place and both spellings reach the same handler.
fn flat_operation(name: &str, params: &Value) -> Value {
    let operation = match name {
        "swd.program" => "swd_program_internal".to_string(),
        "swd.erase" => "swd_erase_internal".to_string(),
        other => other.replace('.', "_"),
    };
    let mut op = params.clone();
    op["op"] = Value::String(operation);
    op
}

/// Whether a method's request carries its bytes in the frame's data segment.
///
/// The nested spelling and the flat one name the same operation, so both must
/// be allowed to arrive with an image beside the JSON.
fn method_takes_data(method: &str) -> bool {
    matches!(method, "swd_program_internal" | "swd.program")
}

/// The one table of operations an open session can run.
///
/// Adding an operation is a change here and nowhere else: the request envelope
/// is shared, and the backend only decides which handler a name resolves to.
fn dispatch_operation(
    id: u64,
    op: &Value,
    sid: &str,
    backend: &mut SessionBackend,
    data: &[u8],
    payload: &mut Option<Vec<u8>>,
    events: &mut dyn Write,
) -> Value {
    let op_name = op.get("op").and_then(Value::as_str).unwrap_or("");
    trace_request(op_name, op, sid);
    let response = match backend {
        SessionBackend::Programmer(device) => match op_name {
            "spi_transact" => handle_spi_transact(id, op, device),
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
            "swd_enter" => handle_swd_enter(id, op, adapter),
            "swd_identify" => handle_swd_identify(id, op, adapter, shape),
            "swd_power_up" => handle_swd_power_up(id, adapter),
            "swd_read_word" => handle_swd_read_word(id, op, adapter, shape),
            "swd_write_word" => handle_swd_write_word(id, op, adapter, shape),
            "swd_read_memory" => handle_swd_read_memory(id, op, adapter, shape, payload),
            "swd_read_words" => handle_swd_read_words(id, op, adapter, shape, payload),
            "swd_program_internal" => {
                handle_swd_program_internal(id, op, adapter, shape, data, events)
            }
            "swd_erase_internal" => handle_swd_erase_internal(id, op, adapter, shape, events),
            "swd_spi_transfer" => handle_swd_spi_transfer(id, op, adapter, shape),
            other => error_response(
                id,
                CAPABILITY_NOT_EXPOSED,
                format!("capability not exposed: {other}"),
            ),
        },
    };
    response
}

fn main() {
    let stdout = io::stdout();
    let mut writer = stdout.lock();
    let mut session: Option<Session> = None;

    // Reading happens on its own thread so a cancel can arrive while an
    // operation runs. That frame is not answered — the caller does not wait for
    // one — and only sets the flag the operation's progress closure reads.
    let (sender, incoming) = std::sync::mpsc::channel::<(Value, Vec<u8>)>();
    std::thread::spawn(move || {
        let stdin = io::stdin();
        let mut reader = stdin.lock();
        loop {
            match read_frame(&mut reader) {
                Ok((payload, data)) => {
                    let Ok(request) = serde_json::from_slice::<Value>(&payload) else {
                        let _ = sender.send((Value::Null, Vec::new()));
                        continue;
                    };
                    if request.get("method").and_then(Value::as_str) == Some("cancel") {
                        if let Some(task) = request.pointer("/params/task").and_then(Value::as_u64)
                        {
                            CANCEL_TASK.store(task, std::sync::atomic::Ordering::Relaxed);
                        }
                        continue;
                    }
                    if sender.send((request, data)).is_err() {
                        break;
                    }
                }
                Err(e) => {
                    eprintln!("[upt_ch34x_sidecar] read error: {e}");
                    break;
                }
            }
        }
    });

    eprintln!("[upt_ch34x_sidecar] ready");

    for (request, data) in incoming {
        // Every frame is answered, including one that cannot be parsed. A
        // request left unanswered desynchronises the stream: the client is
        // waiting for a frame, so whatever arrives next is matched to the wrong
        // call and nothing lines up again.
        if request.is_null() {
            eprintln!("[upt_ch34x_sidecar] invalid JSON request");
            let failure = error_response(0, INVALID_PARAMS, "invalid JSON request");
            if !reply(&mut writer, &failure) {
                break;
            }
            continue;
        }

        let Some(id) = request.get("id").and_then(Value::as_u64) else {
            eprintln!("[upt_ch34x_sidecar] request without a numeric id");
            let failure = error_response(0, INVALID_PARAMS, "request without a numeric id");
            if !reply(&mut writer, &failure) {
                break;
            }
            continue;
        };
        let method = request.get("method").and_then(Value::as_str).unwrap_or("");
        // Programming is the one method whose bytes travel beside the JSON.
        // Answering any other frame that carries a data segment keeps the
        // stream aligned and tells the caller its bytes reached nothing.
        //
        // A Pulsar client names it flat, `swd.program`; the nested spelling
        // stayed while both shapes coexist, so both are accepted here.
        let takes_data = method_takes_data(method);
        if !data.is_empty() && !takes_data {
            let failure = error_response(id, INVALID_PARAMS, "this method takes no data segment");
            if !reply(&mut writer, &failure) {
                break;
            }
            continue;
        }
        let params = request.get("params").cloned().unwrap_or_else(|| json!({}));

        // A handler that panics would otherwise end the process, and the client
        // would see stdout close with no explanation. Catching it here turns the
        // worst failure available — a silent dead connection — into an error the
        // caller can report.
        // What a reply may carry beside its JSON: a read's bytes travel there
        // instead of inside the JSON, and the closure below fills it in.
        let mut answer_data: Option<Vec<u8>> = None;
        let dispatched = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match method {
            "handshake" => {
                eprintln!("[upt_ch34x_sidecar] handshake");
                success_response(
                    id,
                    json!({
                        "protocol_version": 2,
                        "protocol": { "major": 2, "minor": 0 },
                        "also_supports": [1],
                        "name": "upt.hal.ch34x-sidecar",
                        "version": "1.0.0",
                        "plugin_api": 1,
                        "capabilities": {
                            "spi": {
                                "pins": ["CS0", "SCK", "MOSI", "MISO"],
                                "max_frame": 4092,
                                "max_freq_khz": 60_000
                            },
                            "flat_operations": true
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
            "open" => handle_open(id, &params, &mut session),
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
                    _ => not_open(id, "close"),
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
                        dispatch_operation(
                            id,
                            &op,
                            sid,
                            &mut current.backend,
                            &data,
                            &mut answer_data,
                            &mut writer,
                        )
                    }
                    _ => not_open(id, "execute"),
                }
            }
            // Pulsar names an operation flat — `swd.program` with its parameters
            // at the top level — so a caller does not wrap one request inside
            // another. The name resolves to the same table `execute` uses.
            other if other.contains('.') => {
                let sid = params
                    .get("session_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                match session.as_mut() {
                    Some(current) if current.id == sid => {
                        let op = flat_operation(other, &params);
                        dispatch_operation(
                            id,
                            &op,
                            sid,
                            &mut current.backend,
                            &data,
                            &mut answer_data,
                            &mut writer,
                        )
                    }
                    _ => not_open(id, other),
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

        let written = match answer_data {
            Some(bytes) => reply_with_data(&mut writer, &response, &bytes),
            None => reply(&mut writer, &response),
        };
        if !written {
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
fn reply(writer: &mut dyn Write, response: &Value) -> bool {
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

/// Write one response frame whose JSON travels with a data segment.
///
/// The bytes are the operation's own payload — a run of memory that was read —
/// and the JSON beside them declares how long it is.
fn reply_with_data(writer: &mut dyn Write, response: &Value, data: &[u8]) -> bool {
    let payload = match serde_json::to_vec(response) {
        Ok(payload) => payload,
        Err(error) => {
            eprintln!("[upt_ch34x_sidecar] response encoding failed: {error}");
            return false;
        }
    };
    if let Err(error) = write_frame_with_data(writer, &payload, data) {
        eprintln!("[upt_ch34x_sidecar] write error: {error}");
        return false;
    }
    if let Err(error) = writer.flush() {
        eprintln!("[upt_ch34x_sidecar] flush error: {error}");
        return false;
    }
    true
}

/// Whether the caller asked for the bytes beside the JSON instead of inside it.
fn wants_inline(op: &Value) -> bool {
    op.pointer("/data/inline")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// Report one progress step of a long operation.
///
/// The event carries the id of the request it belongs to, so a client waiting
/// for the answer can tell the two apart without a second channel. A failure to
/// write it is left to the response that follows: the same pipe will report it
/// there, and the operation itself has not failed.
fn emit_progress(writer: &mut dyn Write, task: u64, done: usize, total: usize) {
    let event = json!({
        "kind": "evt",
        "task": task,
        "event": "progress",
        "done": done,
        "total": total,
    });
    let _ = reply(writer, &event);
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
    use upt_devices::stm32_flash::FamilyControl;

    #[test]
    fn a_flat_name_resolves_to_the_tables_spelling() {
        let params = json!({ "session_id": "s", "address": 0x0800_0000 });
        assert_eq!(
            flat_operation("swd.program", &params).get("op"),
            Some(&Value::String("swd_program_internal".into()))
        );
        assert_eq!(
            flat_operation("swd.erase", &params).get("op"),
            Some(&Value::String("swd_erase_internal".into()))
        );
        assert_eq!(
            flat_operation("swd.identify", &params).get("op"),
            Some(&Value::String("swd_identify".into()))
        );
        assert_eq!(
            flat_operation("spi.transact", &params).get("op"),
            Some(&Value::String("spi_transact".into()))
        );
        // The parameters travel with the name; only the spelling changes.
        assert_eq!(
            flat_operation("swd.identify", &params).get("address"),
            Some(&json!(0x0800_0000))
        );
    }

    #[test]
    fn both_spellings_of_program_take_a_data_segment() {
        // The client switched to the flat name; a sidecar that only accepted
        // the nested one rejected every image with "takes no data segment".
        assert!(method_takes_data("swd.program"));
        assert!(method_takes_data("swd_program_internal"));
        assert!(!method_takes_data("swd.erase"));
        assert!(!method_takes_data("execute"));
    }

    #[test]
    fn frame_encode_decode_roundtrip() {
        let payload = b"{\"id\":7,\"method\":\"handshake\",\"params\":{}}";
        let frame = encode_frame(payload, &[]).expect("payload should encode");
        let mut cursor = &frame[..];
        let (json, data) = read_frame(&mut cursor).expect("frame should decode");
        assert_eq!(json, payload);
        assert!(data.is_empty(), "no data segment was sent");
        assert!(cursor.is_empty());
    }

    #[test]
    fn a_frame_keeps_its_data_segment_after_the_json() {
        let json = b"{\"id\":8}";
        let data = [0x11u8, 0x22, 0x33];
        let frame = encode_frame(json, &data).expect("both sections encode");
        let mut cursor = &frame[..];
        let (decoded_json, decoded_data) = read_frame(&mut cursor).expect("frame should decode");
        assert_eq!(decoded_json, json);
        assert_eq!(decoded_data, data);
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

    /// A transport that keeps the request the client wrote and answers with one
    /// canned reply, so a test can read the object that would have gone over the
    /// wire.
    struct RecordingTransport {
        sent: std::sync::Arc<std::sync::Mutex<Vec<Value>>>,
        reply: Value,
    }

    impl upt_hal::SidecarTransport for RecordingTransport {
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

    /// The operation an internal erase sends for one description, read back out
    /// of the request the client wrote.
    fn erase_op_for(family: &upt_hal::FlashFamily) -> Value {
        let sent = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let transport = RecordingTransport {
            sent: std::sync::Arc::clone(&sent),
            reply: json!({ "id": 1, "result": { "erased": 8192 } }),
        };
        let mut client = upt_hal::SidecarClient::new(Box::new(transport));
        client
            .swd_erase_internal("sess-h7", 0x0800_0000, 8192, 8192, Some(family))
            .expect("the erase should be accepted");
        let requests = sent.lock().expect("the recording lock");
        requests[0]["params"]["op"].clone()
    }

    /// An H7 family described the way the library files one: the block's own
    /// register base, one bank, and the positions the family carries for the
    /// word its controller assembles.
    fn h7_family(device_id: u32, control: FamilyControl) -> upt_hal::FlashFamily {
        upt_hal::FlashFamily {
            controller: 4,
            regs_base: 0x5200_2000,
            banks: 1,
            regs_base_dual_offset: 0,
            block: 16,
            sr_bsy_mask: 0x0000_0004,
            sr_error_mask: 0x07EE_0000,
            cr_page_erase: 0x0000_0004,
            page: 8192,
            page_dual: 8192,
            size_reg: 0x08FF_F80C,
            max_flash_kb: 64,
            optr_reg: 0,
            optr_dual_bit: 0,
            optr_dual_bit_small: 0,
            optr_dual_bit_clear: false,
            dual_above_kb: 0,
            cr_bker: 0,
            cr_start_bit: control.start_bit,
            cr_page_shift: control.page_shift,
            cr_completion_bit: control.completion_bit,
            cr_psize: control.psize,
            cr_program: control.program,
            regs_key: control.key,
            regs_status: control.status,
            regs_control: control.control,
            regs_clear: control.clear,
            sector_uniform: true,
            device_id,
            verified_on_hardware: false,
        }
    }

    #[test]
    fn an_h7_family_reaches_the_sidecar_with_the_control_word_it_was_sent() {
        // The seam this covers is the one that was missing: the client wrote
        // every number except the positions the control word is built from, so a
        // part arrived with a zero start bit, the erase wrote a word with nothing
        // to start it, and the part did neither erase nor program while the
        // operation reported success. The description is written by the client
        // that sends it, read by the decoder that receives it, and the register
        // block the sidecar would act on is what is asserted.
        let family = h7_family(
            0x483,
            FamilyControl {
                start_bit: 7,
                page_shift: 8,
                psize: 0x30,
                completion_bit: 0,
                program: 0x32,
                key: 0x04,
                status: 0x10,
                control: 0x0C,
                clear: 0x14,
            },
        );
        let op = erase_op_for(&family);
        let family = decode_family(&op)
            .expect("the description decodes")
            .expect("the field is present");
        let registers = family.registers();
        // The start bit is what the erase sets to begin: bit 7 for this encoder.
        assert_eq!(registers.start_bit, 1 << 7);
        // The sector number starts at bit 8, and the programming word keeps the
        // parallelism field.
        assert_eq!(registers.page_shift, 8);
        assert_eq!(registers.psize, 0x30);
        assert_eq!(registers.program_select, 0x32);
        // The four registers sit at the offsets the family named above its own
        // base, which is the block's layout rather than the controller's row.
        assert_eq!(registers.key, 0x5200_2004);
        assert_eq!(registers.status, 0x5200_2010);
        assert_eq!(registers.control, 0x5200_200C);
        assert_eq!(registers.clear, 0x5200_2014);
        // This encoder's parts end by clearing the busy flag and name no flag.
        assert_eq!(registers.completion_bit, 0);
    }

    #[test]
    fn an_h7_family_that_reports_completion_carries_the_flag_and_its_own_block() {
        // The second encoder moves the whole word down by two and masks the
        // parallelism field out, and its part reports the end of an operation
        // from a block at other offsets: EOPF at bit 16, read from 0x24 and
        // written back to 0x28. A description that dropped the flag would wait
        // on the busy bit and acknowledge nothing.
        let family = h7_family(
            0x485,
            FamilyControl {
                start_bit: 5,
                page_shift: 6,
                psize: 0,
                completion_bit: 16,
                program: 0x02,
                key: 0x04,
                status: 0x24,
                control: 0x10,
                clear: 0x28,
            },
        );
        let op = erase_op_for(&family);
        let family = decode_family(&op)
            .expect("the description decodes")
            .expect("the field is present");
        let registers = family.registers();
        assert_eq!(registers.start_bit, 1 << 5);
        assert_eq!(registers.page_shift, 6);
        assert_eq!(registers.psize, 0);
        assert_eq!(registers.program_select, 0x02);
        assert_eq!(registers.completion_bit, 1 << 16);
        assert_eq!(registers.key, 0x5200_2004);
        assert_eq!(registers.status, 0x5200_2024);
        assert_eq!(registers.control, 0x5200_2010);
        assert_eq!(registers.clear, 0x5200_2028);
    }

    #[test]
    fn an_h7_family_without_a_position_of_its_control_word_is_refused_by_name() {
        // The complete object, then each position removed or zeroed in turn. The
        // controller answers for none of them, so a description that arrives
        // without one has to be refused with that field named rather than filled
        // in from the controller's row: a word assembled from a default start bit
        // is the silent path this refuses to keep.
        let complete = json!({
            "controller": 4,
            "regs_base": 0x5200_2000u32,
            "banks": 1,
            "block": 32,
            "sr_bsy_mask": 4,
            "sr_error_mask": 0x07EE_0000u32,
            "cr_page_erase": 4,
            "page": 131072,
            "page_dual": 131072,
            "size_reg": 0x1FF1_E880u32,
            "max_flash_kb": 1024,
            "cr_start_bit": 7,
            "cr_page_shift": 8,
            "cr_completion_bit": 0,
            "cr_psize": 0x30,
            "cr_program": 0x32,
            "regs_key": 4,
            "regs_status": 16,
            "regs_control": 12,
            "regs_clear": 20,
        });
        assert!(decode_family(&json!({ "family": complete.clone() }))
            .expect("a complete description decodes")
            .is_some());

        for field in [
            "cr_start_bit",
            "cr_page_shift",
            "cr_completion_bit",
            "cr_psize",
            "cr_program",
            "regs_key",
            "regs_status",
            "regs_control",
            "regs_clear",
        ] {
            let mut missing = complete.clone();
            missing.as_object_mut().expect("an object").remove(field);
            let message = decode_family(&json!({ "family": missing }))
                .expect_err("a description without a position must be refused");
            assert!(message.contains(field), "{field}: {message}");
        }

        // The message is what a caller repairs the description from, so one of
        // them is pinned: the field is named, and the reason is that the family
        // describes its own control word.
        let mut absent = complete.clone();
        absent
            .as_object_mut()
            .expect("an object")
            .remove("cr_start_bit");
        let message = decode_family(&json!({ "family": absent }))
            .expect_err("a description without a start bit must be refused");
        assert_eq!(
            message,
            "family describes its own control word but cr_start_bit is missing"
        );

        // A position is a bit or an offset above the base; zero names neither,
        // so a zero is refused with the same name. The parallelism field and the
        // completion flag may be zero: those describe the family's encoder.
        for field in [
            "cr_start_bit",
            "cr_page_shift",
            "cr_program",
            "regs_key",
            "regs_status",
            "regs_control",
            "regs_clear",
        ] {
            let mut zeroed = complete.clone();
            zeroed[field] = json!(0);
            let message = decode_family(&json!({ "family": zeroed }))
                .expect_err("a zero position must be refused");
            assert!(message.contains(field), "{field}: {message}");
        }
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
