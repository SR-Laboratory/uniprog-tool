// Debug port operations.
//
// These go through the sidecar adapter that reports itself as debug-capable,
// so a part reached this way is only ever offered on an adapter that can host
// the connection.
//
// A device id names a density class rather than a single part, which is why
// identification returns every model that shares it and the caller has to pick.

import { call } from '@/services/ipc'

/// One part number sharing an identified device id.
export interface SwdModelChoice {
  vendor: string
  model: string
  size: number
  page: number
}

/// How a part has to be addressed, together with the family it belongs to.
///
/// Narrower than the identification result so a caller that only kept those
/// fields can still issue reads and writes.
export interface SwdShape {
  addressSpace: string
  apNumber: number
  wake: string
  family: string
}

/// What identification settled on.
export interface SwdIdentifyResult extends SwdShape {
  deviceId: number
  addressSpace: string
  apNumber: number
  wake: string
  /// Which family the register word belongs to, empty when unknown.
  ///
  /// A part whose external flash sits behind an SPI bridge is programmed with
  /// serial flash commands, while one with internal flash is programmed through
  /// a controller. The backend uses this to pick between them.
  family: string
  matched: boolean
  models: SwdModelChoice[]
  text: string
}

/// What an erase or a program over the debug port reports back.
///
/// The message is the line the caller shows: it read the same when these
/// commands returned a bare string, so it is still what goes into the log. The
/// flag says whether the family the operation was described by has been checked
/// on a part; it is a report rather than a gate, and both kinds of family are
/// erased and programmed through the same sequence.
export interface SwdFlashReport {
  message: string
  verifiedOnHardware: boolean
}

/// Ask the part on the selected debug adapter who it is.
export async function swdDetectChip(): Promise<SwdIdentifyResult> {
  return call<SwdIdentifyResult>('swd_detect_chip')
}

/// Read a block of target memory using the shape identification settled on.
export async function swdReadMemory(
  shape: SwdShape,
  address: number,
  length: number,
): Promise<Uint8Array> {
  const bytes = await call<number[]>('swd_read_memory', {
    address,
    length,
    addressSpace: shape.addressSpace,
    apNumber: shape.apNumber,
    wake: shape.wake,
    clearErrors: false,
  })
  return Uint8Array.from(bytes)
}

/// The port shape and family fields every flash operation carries.
function shapeArgs(shape: SwdShape, pageSize: number) {
  return {
    addressSpace: shape.addressSpace,
    apNumber: shape.apNumber,
    wake: shape.wake,
    clearErrors: false,
    family: shape.family,
    pageSize,
  }
}

/// Erase the sectors covering a run of flash.
///
/// The address is the one the part answers on: memory mapped for an external
/// flash, the flash base for an internal one. Which applies follows from the
/// family, so the caller passes the address it means and the backend picks.
export async function swdFlashErase(
  shape: SwdShape,
  address: number,
  length: number,
  pageSize: number,
): Promise<SwdFlashReport> {
  return call<SwdFlashReport>('swd_flash_erase', {
    address,
    length,
    ...shapeArgs(shape, pageSize),
  })
}

/// Ask the flash operation that is running to stop.
///
/// The command that is running reports how it ended; this only asks, and says
/// whether there was anything to ask.
export async function swdFlashCancel(): Promise<boolean> {
  return call<boolean>('swd_flash_cancel')
}

/// Program a firmware image into flash.
///
/// The file is read in the backend rather than passed through the call: an
/// image of any size would otherwise be serialised as a list of numbers.
export async function swdFlashWrite(
  shape: SwdShape,
  address: number,
  path: string,
  pageSize: number,
): Promise<SwdFlashReport> {
  return call<SwdFlashReport>('swd_flash_write', {
    address,
    path,
    ...shapeArgs(shape, pageSize),
  })
}

/// Compare flash against a firmware image without changing anything.
export async function swdFlashVerify(
  shape: SwdShape,
  address: number,
  path: string,
  pageSize: number,
): Promise<string> {
  return call<string>('swd_flash_verify', {
    address,
    path,
    ...shapeArgs(shape, pageSize),
  })
}

/// Ask the user for a file.
export async function pickFile(): Promise<string | null> {
  return call<string | null>('open_file_dialog')
}

/// Format a device id the way the chip library stores it: hex without padding,
/// upper case.
export function formatDeviceId(id: number): string {
  return id.toString(16).toUpperCase()
}
