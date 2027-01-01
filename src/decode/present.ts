/**
 * How decoded events show, whatever the protocol (DESIGN.md §6.3, §9): an event is its kind
 * and its fields as the contract names them; a number the bus carried shows in the decoder's
 * number format, one that measures or counts as its quantity, a byte array as its bytes, an
 * enumerated value by its name.
 */
import { formatNumber, type NumberFormat } from './numberFormat'
import { formatQuantity, type Quantity } from './quantity'

/** What a field of a kind of event measures or counts, as its decoder declares it. */
export type QuantityOf = (kind: unknown, field: string) => Quantity | undefined

/** What reading the events of a node type takes beside the events themselves. */
export interface Reading {
  quantityOf: QuantityOf
  /** Samples per second, which turn ticks into time; 0 when not known. */
  samplerate: number
  /** The name of an enumerated value `value` of `field`, or the value itself. */
  enumValue: (field: string, value: string) => string
  yes: string
  no: string
  /** For a field that holds nothing (`null`). */
  none: string
}

export interface FieldText {
  name: string
  text: string
  /** Whether the field numbers the transfer the event belongs to, the same for all of its
   * events. */
  id: boolean
}

/** The fields of a payload other than its kind, in the contract's order. */
export function payloadFields(payload: Record<string, unknown>): [string, unknown][] {
  return Object.entries(payload).filter(([name]) => name !== 'kind')
}

const isNumbers = (value: unknown): value is number[] =>
  Array.isArray(value) && value.every((item) => typeof item === 'number')

/** Whether a number counts or times the event rather than saying what it carried or read. */
function isMeta(quantity: Quantity | undefined): boolean {
  return quantity !== undefined && ['count', 'id', 'tick'].includes(quantity.unit as string)
}

/**
 * The fields a block shows beside the kind, at most `limit` of them: measured values (a
 * temperature rather than the register it was read from, the duty cycle of PWM), else bus
 * numbers and byte arrays (both lines of a JTAG shift or SPI word), else counts and times (the
 * length of a break), else the first string, else the number of the transfer; nothing for an
 * event of booleans alone.
 */
export function primaryFields(
  payload: Record<string, unknown>,
  quantityOf: QuantityOf,
  limit = 2,
): [string, unknown][] {
  const fields = payloadFields(payload)
  const quantity = (name: string) => quantityOf(payload.kind, name)
  const numeric = fields.filter(([, value]) => typeof value === 'number' || isNumbers(value))
  const data = numeric.filter(([name]) => !isMeta(quantity(name)))
  const measured = data.filter(([name]) => quantity(name) !== undefined)
  if (measured.length > 0) return measured.slice(0, limit)
  if (data.length > 0) return data.slice(0, limit)
  const counts = numeric.filter(([name]) => quantity(name)?.unit !== 'id')
  if (counts.length > 0) return counts.slice(0, limit)
  const fallback = fields.find(([, value]) => typeof value === 'string') ?? numeric[0]
  return fallback ? [fallback] : []
}

/** A field's value as shown: `quantity` is what its number measures, if it does. */
export function valueText(
  field: string,
  value: unknown,
  quantity: Quantity | undefined,
  format: NumberFormat,
  reading: Reading,
): string {
  if (value === null || value === undefined) return reading.none
  if (typeof value === 'number') {
    return quantity
      ? formatQuantity(value, quantity, reading.samplerate)
      : formatNumber(value, format)
  }
  if (typeof value === 'boolean') return value ? reading.yes : reading.no
  if (typeof value === 'string') return reading.enumValue(field, value)
  if (isNumbers(value)) return value.map((item) => formatNumber(item, format)).join(' ')
  if (Array.isArray(value))
    return value.map((item) => valueText(field, item, quantity, format, reading)).join(' ')
  return JSON.stringify(value)
}

/** Every field of a payload as shown, in the contract's order. */
export function fieldTexts(
  payload: Record<string, unknown>,
  format: NumberFormat,
  reading: Reading,
): FieldText[] {
  return payloadFields(payload).map(([name, value]) => {
    const quantity = reading.quantityOf(payload.kind, name)
    return {
      name,
      text: valueText(name, value, quantity, format, reading),
      id: quantity?.unit === 'id',
    }
  })
}
