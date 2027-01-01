// SPDX-License-Identifier: Apache-2.0

/** Signed integers in every construct that reads, makes or prints one; the operands come from
 * the configuration, so that a test can try any of them. Kept outside the production roots. */
import type { Bounded, Channel, Measure, bool, u16, u32, u64, u8 } from 'uiharu'
import {
  LogicDecoder,
  defineLogicDecoder,
  eventSchema,
  i16,
  i32,
  i64,
  i8,
  mask,
  max,
  min,
  one,
  saturatingSub,
  within,
} from 'uiharu'

const OFFSET: i16 = -40
const LOWEST = i64(-0x8000_0000_0000_0000n)
const MASKED = i8(-1)

export interface SignedConfig {
  channel: Channel
  a: i64
  b: i64
  shift: u64
  bias: i8
}

export type SignedEvent = {
  kind: 'signed'
  /** What each operator and helper gives at each width. */
  narrow: Bounded<i8, 16>
  short: Bounded<i16, 16>
  word: Bounded<i32, 16>
  long: Bounded<i64, 16>
  /** `a` against `b`, at 8 and at 64 bits. */
  order: Bounded<bool, 16>
  /** Conversions of `a`: between widths and between signed and unsigned. */
  widened: i64
  bits8: u8
  bits16: u16
  bits32: u32
  bits64: u64
  reread: i64
  /** A reading of `a`'s low 12 bits in two's complement. */
  reading: Measure<i16, '°C', -1>
  negative: i32 | undefined
  /** What a wider context does to an unsigned operand. */
  below: i32
  /** Operands of different signedness, which meet in a type that holds both. */
  mixed: i32
  sign: i8
  counted: i64
  constant: i64
  total: i32
}

export const signedEvents = eventSchema<SignedEvent>('backend-signed.events', 1).roles({
  signed: 'data',
})

function validate(config: SignedConfig): string | undefined {
  if (config.bias < OFFSET)
    return `bias ${config.bias} is below ${OFFSET} by ${OFFSET - config.bias}`
  return undefined
}

function sign(value: i64): i8 {
  switch (max(min(value, 2), -2)) {
    case -2:
    case -1:
      return -1
    case 0:
      return 0
    default:
      return 1
  }
}

/** Counts from -`limit` up to 3: how many steps, and their sum. */
function counted(limit: u8): i64 {
  let steps: i64 = 0
  let sum: i64 = 0
  for (let i: i16 = -limit; i < 3; i++) {
    steps++
    sum += i
  }
  for (let i = MASKED; i <= 1; i++) sum -= i
  return steps * 1000 + sum
}

class Signed extends LogicDecoder<SignedConfig, SignedEvent> {
  private total: i32 = -1

  readonly watch = mask(this.config.channel)
  override async run(): Promise<void> {
    for (;;) {
      const edge = await this.signal.nextChange(this.watch)
      const a = this.config.a
      const b = this.config.b
      const shift = this.config.shift
      const bias = this.config.bias
      const a8 = i8(a)
      const b8 = i8(b)
      const a16 = i16(a)
      const b16 = i16(b)
      const a32 = i32(a)
      const b32 = i32(b)
      const low = a as u8
      const raw = (a as u16) & 0xfff
      const mixed = a8 * 10 + low
      this.total += a8
      this.total -= low
      this.total *= 3
      this.total = this.total / 2
      this.total >>= 1
      await this.out.emit(
        {
          kind: 'signed',
          narrow: [
            a8 + b8,
            a8 - b8,
            a8 * b8,
            a8 / b8,
            a8 % b8,
            a8 << shift,
            a8 >> shift,
            -a8,
            ~a8,
            a8 & b8,
            a8 | b8,
            a8 ^ b8,
            min(a8, b8),
            max(a8, b8),
            saturatingSub(a8, b8),
            bias,
          ],
          short: [
            a16 + b16,
            a16 - b16,
            a16 * b16,
            a16 / b16,
            a16 % b16,
            a16 << shift,
            a16 >> shift,
            -a16,
            ~a16,
            a16 & b16,
            a16 | b16,
            a16 ^ b16,
            min(a16, b16),
            max(a16, b16),
            saturatingSub(a16, b16),
            bias,
          ],
          word: [
            a32 + b32,
            a32 - b32,
            a32 * b32,
            a32 / b32,
            a32 % b32,
            a32 << shift,
            a32 >> shift,
            -a32,
            ~a32,
            a32 & b32,
            a32 | b32,
            a32 ^ b32,
            min(a32, b32),
            max(a32, b32),
            saturatingSub(a32, b32),
            bias,
          ],
          long: [
            a + b,
            a - b,
            a * b,
            a / b,
            a % b,
            a << shift,
            a >> shift,
            -a,
            ~a,
            a & b,
            a | b,
            a ^ b,
            min(a, b),
            max(a, b),
            saturatingSub(a, b),
            bias,
          ],
          order: [
            a8 < b8,
            a8 <= b8,
            a8 > b8,
            a8 >= b8,
            a8 === b8,
            a8 !== b8,
            a < b,
            a <= b,
            a > b,
            a >= b,
            a === b,
            a !== b,
            a16 < low,
            a8 < -5,
          ],
          widened: a8,
          bits8: a as u8,
          bits16: a8 as u16,
          bits32: a16 as u32,
          bits64: a32 as u64,
          reread: i64(a as u32),
          reading: ((raw << 4) as i16) >> 4,
          negative: a < 0 ? a32 : undefined,
          below: low - 300,
          mixed,
          sign: sign(a),
          counted: counted(low & 7),
          constant: OFFSET + LOWEST,
          total: this.total,
        },
        one(edge.tick),
      )
    }
  }
}

export const signed = defineLogicDecoder({
  name: 'backend-signed',
  category: 'line',
  config: {
    defaults: { channel: 0, a: -1, b: 1, shift: 1, bias: -7 },
    validate,
  },
  props: (config) => ({ bias: config.bias }),
  requires: () => ({ channels: within(-1, 64) }),
  output: signedEvents,
  decoder: Signed,
})
