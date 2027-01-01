import { describe, expect, it } from 'vitest'

import { decimal, formatQuantity, stepUnit, type Quantity } from './quantity'

const MHZ = 1_000_000
const show = (value: number, unit: Quantity['unit'], exponent = 0, samplerate = MHZ) =>
  formatQuantity(value, { unit, exponent }, samplerate)

describe('quantities', () => {
  it('shift the decimal point exactly', () => {
    expect(decimal(2500, -2)).toBe('25')
    expect(decimal(2505, -2)).toBe('25.05')
    expect(decimal(5, -3)).toBe('0.005')
    expect(decimal(-55, -1)).toBe('-5.5')
    expect(decimal(7, 3)).toBe('7000')
    expect(decimal(0, 3)).toBe('0')
    expect(decimal(0, -3)).toBe('0')
    expect(decimal(9_007_199_254_740_991, -6)).toBe('9007199254.740991')
  })

  it('pick the SI prefix that keeps the number readable', () => {
    expect(show(3_300_000, 'V', -6)).toBe('3.3 V')
    expect(show(250, 'A', -3)).toBe('250 mA')
    expect(show(1000, 'A', -3)).toBe('1 A')
    expect(show(999_999, 'V', -6)).toBe('999.999 mV')
    expect(show(433_920_000, 'Hz')).toBe('433.92 MHz')
    expect(show(1, 'W', -7)).toBe('100 nW')
    expect(show(0, 'V', -6)).toBe('0 V')
    expect(show(-5000, 'V', -3)).toBe('-5 V')
  })

  it('never count seconds in thousands', () => {
    expect(show(4_500_000, 's')).toBe('4500000 s')
    expect(show(1_500, 's', -6)).toBe('1.5 ms')
  })

  it('show temperatures and other units without a prefix', () => {
    expect(show(23_062_500, '°C', -6)).toBe('23.0625 °C')
    expect(show(5, '°C', -3)).toBe('0.005 °C')
    expect(show(123, { symbol: 'NTU' }, -1)).toBe('12.3 NTU')
  })

  it('give the metre, g, farad and bit rates their prefixes too', () => {
    expect(show(1_534_250, { symbol: 'm' }, -12)).toBe('1.53425 µm')
    expect(show(10_000, { symbol: 'm' })).toBe('10 km')
    expect(show(10_100, { symbol: 'bit/s' }, 6)).toBe('10.1 Gbit/s')
    expect(show(9578, { symbol: 'bit/s' })).toBe('9.578 kbit/s')
    expect(show(62_500, { symbol: 'g' }, -6)).toBe('62.5 mg')
    expect(show(12_000, { symbol: 'F' }, -15)).toBe('12 pF')
    expect(show(17_500, { symbol: 'dB' }, -3)).toBe('17.5 dB')
  })

  it('show a ratio in percent', () => {
    expect(show(250_000, 'ratio', -6)).toBe('25%')
    expect(show(333_333, 'ratio', -6)).toBe('33.33%')
    expect(show(1, 'ratio', -6)).toBe('0.0001%')
    expect(show(1, 'ratio')).toBe('100%')
    expect(show(55_300, 'ratio', -5)).toBe('55.3%')
  })

  it('show ticks as the time they last', () => {
    expect(show(250, 'tick')).toBe('250 µs')
    expect(show(245, 'tick', 0, 25 * MHZ)).toBe('9.80 µs')
    expect(show(250, 'tick', 0, 0)).toBe('250')
  })

  it('show counts and ids as plain numbers', () => {
    expect(show(64, 'count')).toBe('64')
    expect(show(12, 'id')).toBe('12')
  })

  it('name the step of a setting', () => {
    const step = (unit: Quantity['unit'], exponent = 0) => stepUnit({ unit, exponent })
    expect(step('s', -6)).toBe('µs')
    expect(step('V', -6)).toBe('µV')
    expect(step('Hz')).toBe('Hz')
    expect(step('ratio', -2)).toBe('%')
    expect(step({ symbol: 'bit/s' })).toBe('bit/s')
    expect(step('count')).toBe('')
    expect(step('V', -4)).toBe('×10⁻⁴ V')
    expect(step('°C', -3)).toBe('×10⁻³ °C')
    expect(step('ratio', -6)).toBe('×10⁻⁶')
  })
})
