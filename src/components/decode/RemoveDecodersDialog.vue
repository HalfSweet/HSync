<script setup lang="ts">
import { onKeyStroke } from '@vueuse/core'
import { onMounted, shallowRef, useTemplateRef } from 'vue'
import { useI18n } from 'vue-i18n'

import AppIcon from '@/components/common/AppIcon.vue'
import { useBackendText } from '@/composables/useBackendText'
import { toUiError, type UiError } from '@/ipc/errors'
import { useDecodeStore } from '@/stores/decode'

/** Asks before every decoder of the capture goes (DESIGN.md §11): nothing brings them back. */
const emit = defineEmits<{ close: [] }>()

const { t } = useI18n()
const text = useBackendText()
const decode = useDecodeStore()
const dialog = useTemplateRef<HTMLElement>('dialog')
const removing = shallowRef(false)
const error = shallowRef<UiError | null>(null)

onKeyStroke('Escape', () => emit('close'))
// The panel has the focus, not a button, so that a stray Enter removes nothing.
onMounted(() => dialog.value?.focus())

async function remove(): Promise<void> {
  removing.value = true
  error.value = null
  try {
    await decode.setEntries([])
    emit('close')
  } catch (reason) {
    error.value = toUiError(reason)
  } finally {
    removing.value = false
  }
}
</script>

<template>
  <div
    class="fixed inset-0 z-40 flex items-center justify-center modal-veil"
    @click.self="emit('close')"
  >
    <div
      ref="dialog"
      role="alertdialog"
      aria-modal="true"
      :aria-label="t('removeDecoders.title')"
      aria-describedby="remove-decoders-note"
      tabindex="-1"
      class="flex w-[min(400px,calc(100vw-32px))] flex-col rounded-6 bg-raise text-small outline-none"
    >
      <header
        class="flex h-10 flex-none items-center justify-between border-b border-line pr-2 pl-4"
      >
        <h2 class="font-medium">{{ t('removeDecoders.title') }}</h2>
        <button class="btn-icon" :aria-label="t('decoderDialog.cancel')" @click="emit('close')">
          <AppIcon name="close" />
        </button>
      </header>
      <div class="flex flex-col gap-3 p-4">
        <p id="remove-decoders-note">{{ t('removeDecoders.note') }}</p>
        <p v-if="error" role="alert" class="rise-in rounded-4 bg-alert-wash px-2 py-1.5 text-alert">
          {{ text.error(error) }}
        </p>
      </div>
      <footer class="flex h-12 flex-none items-center justify-end gap-2 border-t border-line px-4">
        <button class="btn-ghost" @click="emit('close')">{{ t('decoderDialog.cancel') }}</button>
        <button class="btn-ghost text-alert" :disabled="removing" @click="remove">
          {{ t('removeDecoders.confirm') }}
        </button>
      </footer>
    </div>
  </div>
</template>
