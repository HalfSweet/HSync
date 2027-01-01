import { describe, expect, it } from 'vitest'

import type { NumberFormat } from './numberFormat'
import {
  fieldTexts,
  payloadFields,
  primaryFields,
  valueText,
  type QuantityOf,
  type Reading,
} from './present'
import type { Quantity } from './quantity'

const QUANTITIES: Record<string, Quantity> = {
  tx: { unit: 'id', exponent: 0 },
  scan: { unit: 'id', exponent: 0 },
  frame: { unit: 'id', exponent: 0 },
  pkt: { unit: 'id', exponent: 0 },
  offset: { unit: 'count', exponent: 0 },
  bits: { unit: 'count', exponent: 0 },
  length: { unit: 'count', exponent: 0 },
  stuffCount: { unit: 'count', exponent: 0 },
  periodTicks: { unit: 'tick', exponent: 0 },
  activeTicks: { unit: 'tick', exponent: 0 },
  sincePrevious: { unit: 'tick', exponent: 0 },
  duty: { unit: 'ratio', exponent: -6 },
  microvolts: { unit: 'V', exponent: -6 },
}
/** Every kind of event names its fields alike here, but for `other`, which declares none. */
const quantityOf: QuantityOf = (kind, field) => (kind === 'other' ? undefined : QUANTITIES[field])
const primary = (payload: Record<string, unknown>, limit?: number) =>
  primaryFields(payload, quantityOf, limit)
const primaryField = (payload: Record<string, unknown>) => primary(payload, 1)[0] ?? null

const reading: Reading = {
  quantityOf,
  samplerate: 1_000_000,
  enumValue: (field, value) => `${field}=${value}`,
  yes: 'yes',
  no: 'no',
  none: '—',
}

const text = (field: string, value: unknown, format: NumberFormat) =>
  valueText(field, value, quantityOf('event', field), format, reading)

describe('generic presentation', () => {
  it('lists the fields of a payload without its kind', () => {
    expect(payloadFields({ kind: 'frame', value: 65, parity: null })).toEqual([
      ['value', 65],
      ['parity', null],
    ])
  })

  it('picks the field a block shows', () => {
    expect(primaryField({ kind: 'frame', value: 65, framingOk: true })).toEqual(['value', 65])
    expect(primaryField({ kind: 'data', tx: 1, byte: 4, ack: true })).toEqual(['byte', 4])
    expect(primaryField({ kind: 'begin', tx: 3, partial: false })).toEqual(['tx', 3])
    expect(primaryField({ kind: 'end', reason: 'stop' })).toEqual(['reason', 'stop'])
    expect(primaryField({ kind: 'data', bytes: [1, 2] })).toEqual(['bytes', [1, 2]])
    expect(primaryField({ kind: 'ack', ok: true })).toBeNull()
    // Both lines of an SPI word, but one value at most of a counter or a string.
    expect(primary({ kind: 'word', tx: 1, mosi: 17, miso: 48 })).toEqual([
      ['mosi', 17],
      ['miso', 48],
    ])
    expect(primary({ kind: 'crc', frame: 1, value: 7, ok: true, stuffCount: 4 }, 1)).toEqual([
      ['value', 7],
    ])
    expect(primary({ kind: 'begin', tx: 3, partial: false })).toEqual([['tx', 3]])
    expect(primary({ kind: 'end', reason: 'stop' })).toEqual([['reason', 'stop']])
    expect(primary({ kind: 'ack', ok: true })).toEqual([])
  })

  it('shows JTAG shift data before the scan, offset and bit count', () => {
    const shift = { kind: 'shift', scan: 2, offset: 256, tdi: [15, 1], tdo: [18, 0], bits: 9 }
    expect(primary(shift)).toEqual([
      ['tdi', [15, 1]],
      ['tdo', [18, 0]],
    ])
    expect(primaryField(shift)).toEqual(['tdi', [15, 1]])
    expect(primary({ ...shift, tdi: null })).toEqual([['tdo', [18, 0]]])
    expect(primaryField({ ...shift, tdi: null })).toEqual(['tdo', [18, 0]])
    expect(primary({ ...shift, tdo: null })).toEqual([['tdi', [15, 1]]])
  })

  it('shows USB data before its byte offset', () => {
    const data = { kind: 'data', pkt: 2, offset: 32, bytes: [1, 2] }
    expect(primary(data)).toEqual([['bytes', [1, 2]]])
    expect(primaryField(data)).toEqual(['bytes', [1, 2]])
  })

  it('keeps measurements when an event carries no bus data', () => {
    const pulse = { kind: 'pulse', periodTicks: 100, activeTicks: 25 }
    expect(primary(pulse)).toEqual([
      ['periodTicks', 100],
      ['activeTicks', 25],
    ])
    expect(primaryField(pulse)).toEqual(['periodTicks', 100])
    const edge = { kind: 'edge', slope: 'rising', sincePrevious: 250 }
    expect(primary(edge)).toEqual([['sincePrevious', 250]])
    expect(primaryField(edge)).toEqual(['sincePrevious', 250])
  })

  it('shows a measured value before the times and counts beside it', () => {
    const cycle = { kind: 'cycle', periodTicks: 100, activeTicks: 25, duty: 250_000 }
    expect(primary(cycle)).toEqual([['duty', 250_000]])
  })

  it.each<[Record<string, unknown>, [string, unknown]]>([
    [{ kind: 'scan-begin', scan: 2, register: 'dr' }, ['register', 'dr']],
    [{ kind: 'end', tx: 3, reason: 'stop' }, ['reason', 'stop']],
    [{ kind: 'begin', scan: 2 }, ['scan', 2]],
    [{ kind: 'begin', tx: 3, partial: false }, ['tx', 3]],
    [{ kind: 'edge', slope: 'falling', sincePrevious: null }, ['slope', 'falling']],
  ])('uses the same fallback for one or multiple fields: %j', (payload, expected) => {
    expect(primary(payload)).toEqual([expected])
    expect(primaryField(payload)).toEqual(expected)
  })

  it('shows a measured value rather than the register or the code beside it', () => {
    const output = { kind: 'output', op: 3, register: 49, code: 2748, microvolts: 1_006_347 }
    expect(primary(output)).toEqual([['microvolts', 1_006_347]])
    expect(primary({ kind: 'dac', code: 2748, register: 49 })).toEqual([
      ['code', 2748],
      ['register', 49],
    ])
  })
  it('shows values in the number format and the words given', () => {
    expect(text('value', 0x41, 'hex')).toBe('41')
    expect(text('value', 0x41, 'ascii')).toBe('A')
    expect(text('bytes', [1, 255], 'hex')).toBe('01 FF')
    expect(text('reason', 'stop', 'hex')).toBe('reason=stop')
    expect(text('ack', true, 'hex')).toBe('yes')
    expect(text('ack', false, 'hex')).toBe('no')
    expect(text('parity', null, 'hex')).toBe('—')
    expect(text('nested', { a: 1 }, 'hex')).toBe('{"a":1}')
  })

  it('texts every field in order', () => {
    expect(
      fieldTexts({ kind: 'frame', value: 65, parity: null, framingOk: true }, 'dec', reading),
    ).toEqual([
      { name: 'value', text: '65', id: false },
      { name: 'parity', text: '—', id: false },
      { name: 'framingOk', text: 'yes', id: false },
    ])
  })

  it('reads what measures or counts as its quantity, whatever the format', () => {
    expect(text('tx', 12, 'hex')).toBe('12')
    expect(text('length', 64, 'bin')).toBe('64')
    expect(text('periodTicks', 100, 'hex')).toBe('100 µs')
    expect(text('duty', 250_000, 'hex')).toBe('25%')
    expect(text('address', 0x50, 'dec')).toBe('80')
    expect(fieldTexts({ kind: 'word', tx: 10, mosi: 10 }, 'hex', reading)).toEqual([
      { name: 'tx', text: '10', id: true },
      { name: 'mosi', text: '0A', id: false },
    ])
  })

  it('goes by what the kind of event declares, never by the name of the field', () => {
    expect(fieldTexts({ kind: 'other', tx: 10, duty: 10 }, 'hex', reading)).toEqual([
      { name: 'tx', text: '0A', id: false },
      { name: 'duty', text: '0A', id: false },
    ])
  })
})
