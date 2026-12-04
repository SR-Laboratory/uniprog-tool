<script setup lang="ts">
import { computed } from 'vue'
import { useProgStore } from '@/stores/prog'
import { t } from '@/i18n'
import type { SwdModelChoice } from '@/services/swd'

const store = useProgStore()

/// The candidates, or nothing when no question is open.
const models = computed<SwdModelChoice[]>(() => store.swdModelPrompt ?? [])

function formatSize(bytes: number): string {
  if (!bytes) return '—'
  if (bytes >= 1024 * 1024 && bytes % (1024 * 1024) === 0) return `${bytes / 1024 / 1024} MiB`
  if (bytes >= 1024 && bytes % 1024 === 0) return `${bytes / 1024} KiB`
  return `${bytes} B`
}

function pick(choice: SwdModelChoice) {
  store.answerSwdModel(choice)
}

function keepAutomatic() {
  store.answerSwdModel(null)
}
</script>

<template>
  <div v-if="store.swdModelPrompt" class="modal-backdrop" @click.self="keepAutomatic">
    <div class="modal swd-pick">
      <h3 class="swd-pick-head">{{ t('swdPick.title') }}</h3>
      <p class="swd-pick-hint">
        {{ t('swdPick.hint') }}<span class="swd-pick-count">{{ models.length }}</span>
      </p>
      <ul class="swd-pick-list">
        <li v-for="choice in models" :key="`${choice.vendor}/${choice.model}`">
          <button class="swd-pick-row" @click="pick(choice)">
            <span class="swd-pick-model">{{ choice.model }}</span>
            <span class="swd-pick-meta">
              {{ choice.vendor }} · {{ formatSize(choice.size) }} · {{ t('swdPick.page') }}
              {{ formatSize(choice.page) }}
            </span>
          </button>
        </li>
      </ul>
      <div class="swd-pick-actions">
        <button class="btn btn-ghost" @click="keepAutomatic">
          {{ t('swdPick.keepAutomatic') }}
        </button>
      </div>
    </div>
  </div>
</template>

<style scoped>
.swd-pick {
  width: 520px;
  max-width: 90vw;
  display: flex;
  flex-direction: column;
  gap: 10px;
}

.swd-pick-head {
  margin: 0;
  font-size: 15px;
  font-weight: 600;
}

.swd-pick-hint {
  margin: 0;
  font-size: 12px;
  opacity: 0.75;
  line-height: 1.5;
}

.swd-pick-count {
  margin-left: 4px;
  font-weight: 600;
}

.swd-pick-list {
  list-style: none;
  margin: 0;
  padding: 0;
  max-height: 320px;
  overflow-y: auto;
  display: flex;
  flex-direction: column;
  gap: 4px;
}

.swd-pick-row {
  width: 100%;
  display: flex;
  align-items: baseline;
  justify-content: space-between;
  gap: 12px;
  padding: 7px 10px;
  border: 1px solid rgba(255, 255, 255, 0.08);
  border-radius: 6px;
  background: rgba(255, 255, 255, 0.03);
  color: inherit;
  font: inherit;
  text-align: left;
  cursor: pointer;
}

.swd-pick-row:hover {
  background: rgba(255, 255, 255, 0.08);
  border-color: rgba(255, 255, 255, 0.2);
}

.swd-pick-model {
  font-weight: 600;
  font-size: 13px;
}

.swd-pick-meta {
  font-size: 11px;
  opacity: 0.65;
  white-space: nowrap;
}

.swd-pick-actions {
  display: flex;
  justify-content: flex-end;
}
</style>
