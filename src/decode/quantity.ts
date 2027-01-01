/**
 * How the numbers of decoded events that measure or count show (DESIGN.md §14). A decoder
 * says what a number is — an integer, a power of ten and a unit — and never how it looks;
 * the prefix, the percent sign and the digits are chosen here.
 */
import type { CatalogQuantity } from '@/ipc/bindings/CatalogQuantity'
import { formatSampled } from '@/utils/units'

export type Quantity = CatalogQuantity

/** SI prefixes by their power of a thousand. */
const PREFIXES: Record<number, string> = {
  [-5]: 'f',
  [-4]: 'p',
  [-3]: 'n',
  [-2]: 'µ',
  [-1]: 'm',
  0: '',
  1: 'k',
  2: 'M',
  3: 'G',
  4: 'T',
}

/** Significant digits of a percentage, which is a quotient rather than an exact reading. */
const RATIO_DIGITS = 4

/**
 * The units written with an SI prefix, and the largest one they take: no kiloseconds. A symbol
 * that is not among them (dB, NTU) never takes one.
 */
const PREFIXED: Record<string, number> = {
  s: 0,
  Hz: 4,
  V: 4,
  A: 4,
  W: 4,
  m: 1,
  g: 0,
  F: 0,
  'bit/s': 4,
}

/** What a unit other than `ratio`, `tick`, `count` and `id` is written with. */
const symbolOf = (unit: Quantity['unit']) => (typeof unit === 'object' ? unit.symbol : unit)

/** `value` × 10^`exponent` as a decimal, exactly and without superfluous zeros. */
export function decimal(value: number, exponent: number): string {
  const sign = value < 0 ? '-' : ''
  const digits = BigInt(Math.abs(value)).toString()
  if (exponent >= 0) return sign + (digits === '0' ? '0' : digits + '0'.repeat(exponent))
  const padded = digits.padStart(1 - exponent, '0')
  const fraction = padded.slice(exponent).replace(/0+$/, '')
  return sign + padded.slice(0, exponent) + (fraction && `.${fraction}`)
}

/**
 * A number as its quantity reads: `3.3 V`, `25%`, `100 µs`. Ticks show as the time they last
 * at `samplerate`; counts and ids are plain decimal numbers.
 */
export function formatQuantity(value: number, quantity: Quantity, samplerate: number): string {
  if (!Number.isInteger(value)) return String(value)
  const { unit, exponent } = quantity
  switch (unit) {
    case 'count':
    case 'id':
      return String(value)
    case 'tick':
      return samplerate > 0 ? formatSampled(value / samplerate, samplerate) : String(value)
    case 'ratio': {
      const percent = Number(decimal(value, exponent + 2))
      return `${Number(percent.toPrecision(RATIO_DIGITS))}%`
    }
    default: {
      const symbol = symbolOf(unit)
      const largest = PREFIXED[symbol]
      if (value === 0 || largest === undefined) return `${decimal(value, exponent)} ${symbol}`
      // The power of ten of the first digit picks the prefix that leaves 1 to 999.
      const order = String(Math.abs(value)).length - 1 + exponent
      const power = Math.min(Math.max(Math.floor(order / 3), -5), largest)
      return `${decimal(value, exponent - 3 * power)} ${PREFIXES[power]}${symbol}`
    }
  }
}

const SUPERSCRIPTS = '⁰¹²³⁴⁵⁶⁷⁸⁹'

/**
 * What one step of an integer setting is, shown after its field: `µs`, `%`, `bit/s`; nothing
 * for a count.
 */
export function stepUnit({ unit, exponent }: Quantity): string {
  if (unit === 'count' || unit === 'id' || unit === 'tick') return ''
  if (unit === 'ratio' && exponent === -2) return '%'
  const symbol = unit === 'ratio' ? '' : symbolOf(unit)
  if (exponent === 0) return symbol
  const power = exponent / 3
  if (power in PREFIXES && power <= (PREFIXED[symbol] ?? -6)) {
    return PREFIXES[power] + symbol
  }
  const raised = String(Math.abs(exponent)).replace(/\d/g, (digit) => SUPERSCRIPTS[+digit]!)
  return `×10${exponent < 0 ? '⁻' : ''}${raised} ${symbol}`.trim()
}
