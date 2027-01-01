import { computed, type ComputedRef } from 'vue'
import { useI18n } from 'vue-i18n'

import { useDecoderCopy } from '@/composables/useDecoderCopy'
import { activeCatalog, typeOf } from '@/decode/catalog'
import type { Reading } from '@/decode/present'
import type { Quantity } from '@/decode/quantity'

/**
 * How the events of a node type read (DESIGN.md §6.3, §9): what the catalog says its numbers
 * measure, the sample rate that turns ticks into time, and the words of the interface's
 * language.
 */
export function useEventReading(
  type: () => string | undefined,
  samplerate: () => number,
): ComputedRef<Reading> {
  const { t } = useI18n()
  const copy = useDecoderCopy()
  // Every field of every event in view is looked up, so the catalog is indexed once.
  const quantities = computed(() => {
    const name = type()
    const events = name === undefined ? [] : (typeOf(name, activeCatalog.value)?.events ?? [])
    return new Map(
      events.map((event) => [
        event.kind,
        new Map<string, Quantity | undefined>(
          event.fields.map((field) => [field.name, field.quantity]),
        ),
      ]),
    )
  })
  return computed(() => {
    const name = type()
    const known = quantities.value
    return {
      quantityOf: (kind, field) => known.get(kind as string)?.get(field),
      samplerate: samplerate(),
      enumValue: (field, value) =>
        name === undefined ? value : copy.valueLabel(name, field, value),
      yes: t('decode.yes'),
      no: t('decode.no'),
      none: t('decode.none'),
    }
  })
}
