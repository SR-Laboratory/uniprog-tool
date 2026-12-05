<script setup lang="ts">
import { computed, ref, watch } from 'vue'
import { t } from '@/i18n'

const props = defineProps<{
  open: boolean
  title: string
  hint: string
  models: string[]
}>()

const emit = defineEmits<{
  select: [model: string]
  close: []
}>()

const query = ref('')

watch(
  () => props.open,
  (open) => {
    if (open) query.value = ''
  },
)

/// Case-insensitive substring first, then a subsequence match so "f103rc"
/// still finds "STM32F103RC" without the separators.
function fuzzyMatch(text: string, needle: string): boolean {
  const hay = text.toLowerCase()
  const want = needle.trim().toLowerCase()
  if (!want) return true
  if (hay.includes(want)) return true
  let at = 0
  for (const ch of want) {
    at = hay.indexOf(ch, at)
    if (at < 0) return false
    at += 1
  }
  return true
}

const filtered = computed(() => {
  const list = props.models
  if (!query.value.trim()) return list
  return list.filter((model) => fuzzyMatch(model, query.value))
})

function pick(model: string) {
  emit('select', model)
}
</script>

<template>
  <div v-if="open" class="modal-backdrop" @click.self="emit('close')">
    <div class="modal model-pick">
      <h3 class="model-pick-head">{{ title }}</h3>
      <p class="model-pick-hint">{{ hint }}</p>

      <input
        v-model="query"
        class="model-pick-search"
        type="search"
        autofocus
        :placeholder="t('modelPick.search')"
      />

      <ul class="model-pick-list">
        <li v-for="model in filtered" :key="model">
          <button class="model-pick-row" @click="pick(model)">
            <span class="model-pick-name">{{ model }}</span>
          </button>
        </li>
        <li v-if="filtered.length === 0" class="model-pick-empty">
          {{ t('modelPick.empty') }}
        </li>
      </ul>

      <div class="model-pick-actions">
        <span class="model-pick-count">{{ filtered.length }} / {{ models.length }}</span>
        <button class="btn btn-ghost" @click="emit('close')">{{ t('action.cancel') }}</button>
      </div>
    </div>
  </div>
</template>

<style scoped>
.model-pick {
  width: 520px;
  max-width: 90vw;
  display: flex;
  flex-direction: column;
  gap: 10px;
}

.model-pick-head {
  margin: 0;
  font-size: 15px;
  font-weight: 600;
}

.model-pick-hint {
  margin: 0;
  font-size: 12px;
  opacity: 0.75;
}

.model-pick-search {
  width: 100%;
  padding: 7px 10px;
  border: 1px solid var(--border);
  border-radius: var(--radius-sm);
  background: var(--bg-elevated);
  color: var(--text-primary);
  font: inherit;
  font-size: 13px;
}

.model-pick-list {
  list-style: none;
  margin: 0;
  padding: 0;
  max-height: 320px;
  overflow-y: auto;
  display: flex;
  flex-direction: column;
  gap: 4px;
}

.model-pick-row {
  width: 100%;
  padding: 7px 10px;
  border: 1px solid rgba(255, 255, 255, 0.08);
  border-radius: 6px;
  background: rgba(255, 255, 255, 0.03);
  color: inherit;
  font: inherit;
  text-align: left;
  cursor: pointer;
}

.model-pick-row:hover {
  background: rgba(255, 255, 255, 0.08);
  border-color: rgba(255, 255, 255, 0.2);
}

.model-pick-name {
  font-weight: 600;
  font-size: 13px;
}

.model-pick-empty {
  padding: 10px;
  font-size: 12px;
  opacity: 0.6;
  text-align: center;
}

.model-pick-actions {
  display: flex;
  align-items: center;
  justify-content: flex-end;
  gap: 10px;
}

.model-pick-count {
  margin-right: auto;
  font-size: 11px;
  opacity: 0.6;
}
</style>
