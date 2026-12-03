<!--
  Debug port panel.

  Identification reports a device id that names a density class rather than a
  single part, so the panel offers every model sharing it and lets the user
  choose. Reads are then issued with the port shape identification settled on.

  Only adapters that report themselves as debug-capable reach this panel at all,
  which is what keeps debug-only parts off everything else.
-->
<script setup lang="ts">
import { computed, ref, watch } from 'vue'
import { t } from '@/i18n'
import { formatBytes } from '@/stores/prog'
import UiSelect, { type UiOption } from '@/components/UiSelect.vue'
import {
  formatDeviceId,
  pickFile,
  swdDetectChip,
  swdFlashErase,
  swdFlashVerify,
  swdFlashWrite,
  swdReadMemory,
  type SwdIdentifyResult,
  type SwdModelChoice,
} from '@/services/swd'

const open = defineModel<boolean>('open', { default: false })

const busy = ref(false)
const status = ref('')
const identified = ref<SwdIdentifyResult | null>(null)
const selectedModel = ref('')
const readAddress = ref('08000000')
const readLength = ref('256')
const hex = ref('')

const modelOptions = computed<UiOption[]>(() =>
  (identified.value?.models ?? []).map((chip: SwdModelChoice) => ({
    value: chip.model,
    label: `${chip.model} · ${formatBytes(chip.size)}`,
  })),
)

const canRead = computed(() => !!identified.value?.matched && !busy.value)

/// Page size of the selected part, which an internal flash needs to work out
/// which page an address falls in.
const pageSize = computed(() => {
  const chosen = identified.value?.models.find((chip) => chip.model === selectedModel.value)
  return chosen?.page ?? 1024
})

watch(open, (isOpen) => {
  if (isOpen) {
    identified.value = null
    selectedModel.value = ''
    hex.value = ''
    status.value = ''
  }
})

/// Strip an optional 0x prefix and parse as hex; empty means unreadable.
function parseHex(text: string): number | null {
  const trimmed = text.trim().replace(/^0[xX]/, '')
  if (!trimmed) return null
  const value = Number.parseInt(trimmed, 16)
  return Number.isFinite(value) ? value : null
}

async function detect() {
  if (busy.value) return
  busy.value = true
  status.value = t('swd.detecting')
  hex.value = ''
  try {
    const result = await swdDetectChip()
    identified.value = result
    status.value = result.text
    selectedModel.value = result.models[0]?.model ?? ''
  } catch (error) {
    identified.value = null
    status.value = `${t('swd.detectFailed')}: ${error}`
  } finally {
    busy.value = false
  }
}

async function read() {
  const shape = identified.value
  if (!shape || busy.value) return
  const address = parseHex(readAddress.value)
  const length = parseHex(readLength.value)
  if (address === null || length === null || length <= 0) {
    status.value = t('swd.badRange')
    return
  }

  busy.value = true
  status.value = t('swd.reading')
  try {
    const data = await swdReadMemory(shape, address, Math.min(length, 65536))
    hex.value = Array.from(data, (b) => b.toString(16).padStart(2, '0').toUpperCase()).join(' ')
    status.value = `${t('swd.readDone')}: ${data.length} ${t('swd.bytes')}`
  } catch (error) {
    hex.value = ''
    status.value = `${t('swd.readFailed')}: ${error}`
  } finally {
    busy.value = false
  }
}

/// Ask for an image, then hand its path to whichever operation was chosen.
async function withImage(action: (shape: SwdIdentifyResult, path: string) => Promise<string>) {
  const shape = identified.value
  if (!shape || busy.value) return
  const path = await pickFile()
  if (!path) return

  const address = parseHex(readAddress.value)
  if (address === null) {
    status.value = t('swd.badRange')
    return
  }
  busy.value = true
  status.value = t('swd.working')
  try {
    status.value = await action(shape, path)
  } catch (error) {
    status.value = `${error}`
  } finally {
    busy.value = false
  }
}

function write() {
  void withImage((shape, path) => {
    const address = parseHex(readAddress.value)
    return swdFlashWrite(shape, address ?? 0, path, pageSize.value)
  })
}

function verify() {
  void withImage((shape, path) => {
    const address = parseHex(readAddress.value)
    return swdFlashVerify(shape, address ?? 0, path, pageSize.value)
  })
}

async function erase() {
  const shape = identified.value
  if (!shape || busy.value) return
  const address = parseHex(readAddress.value)
  const length = parseHex(readLength.value)
  if (address === null || length === null || length <= 0) {
    status.value = t('swd.badRange')
    return
  }
  // Erasing cannot be undone, so the range is confirmed rather than assumed.
  if (
    !confirm(
      t('swd.eraseConfirm').replace('{addr}', readAddress.value).replace('{len}', String(length)),
    )
  ) {
    return
  }

  busy.value = true
  status.value = t('swd.working')
  try {
    status.value = await swdFlashErase(shape, address, length, pageSize.value)
  } catch (error) {
    status.value = `${t('swd.eraseFailed')}: ${error}`
  } finally {
    busy.value = false
  }
}
</script>

<template>
  <div v-if="open" class="modal-backdrop" @click.self="open = false">
    <div class="modal swd-modal">
      <div class="modal-header">
        <span>{{ t('swd.title') }}</span>
        <button class="btn btn-ghost btn-sm" @click="open = false">{{ t('swd.close') }}</button>
      </div>

      <div class="modal-body">
        <div class="field">
          <button class="btn btn-primary" :disabled="busy" @click="detect">
            {{ busy ? t('swd.working') : t('swd.detect') }}
          </button>
        </div>

        <p v-if="status" class="field-hint" style="margin-top: 8px">{{ status }}</p>

        <template v-if="identified && identified.matched">
          <div class="divider" />
          <div class="chip-info-line">
            {{ t('swd.deviceId') }}: 0x{{ formatDeviceId(identified.deviceId) }}
          </div>
          <div class="chip-info-line">
            {{ t('swd.port') }}: {{ identified.addressSpace }} · AP 0x{{
              identified.apNumber.toString(16).toUpperCase()
            }}
          </div>

          <div class="field" style="margin-top: 8px">
            <label>{{ t('swd.model') }}</label>
            <UiSelect v-model="selectedModel" :options="modelOptions" />
          </div>

          <div class="divider" />

          <div class="field">
            <label>{{ t('swd.address') }}</label>
            <input v-model="readAddress" class="input" placeholder="08000000" />
          </div>
          <div class="field" style="margin-top: 6px">
            <label>{{ t('swd.length') }}</label>
            <input v-model="readLength" class="input" placeholder="256" />
          </div>
          <div class="field" style="margin-top: 8px; display: flex; gap: 6px">
            <button class="btn btn-secondary" :disabled="!canRead" @click="read">
              {{ t('swd.read') }}
            </button>
          </div>

          <div class="divider" />

          <!-- The address and length above double as the target for these. -->
          <div class="field" style="display: flex; gap: 6px; flex-wrap: wrap">
            <button class="btn btn-warn" :disabled="busy" @click="erase">
              {{ t('swd.erase') }}
            </button>
            <button class="btn btn-primary" :disabled="busy" @click="write">
              {{ t('swd.write') }}
            </button>
            <button class="btn btn-secondary" :disabled="busy" @click="verify">
              {{ t('swd.verify') }}
            </button>
          </div>
          <p class="field-hint" style="margin-top: 6px">{{ t('swd.flashHint') }}</p>

          <pre v-if="hex" class="swd-hex font-mono">{{ hex }}</pre>
        </template>
      </div>
    </div>
  </div>
</template>

<style scoped>
.swd-modal {
  width: 640px;
  max-width: 92vw;
}
.modal-header {
  display: flex;
  align-items: center;
  justify-content: space-between;
}
.modal-body {
  margin-top: 12px;
}
.swd-hex {
  margin-top: 10px;
  max-height: 220px;
  overflow: auto;
  white-space: pre-wrap;
  word-break: break-all;
  font-size: 12px;
  line-height: 1.6;
}
</style>
