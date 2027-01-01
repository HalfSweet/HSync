// SPDX-License-Identifier: Apache-2.0
/** Exact native DMX transport contract, without interpreting alternate start codes. */
import type { Bounded, Measure, u8, u32, u64 } from 'uiharu'
import { eventSchema } from 'uiharu'
export type EndReason = 'break' | 'aborted'
export type Dmx512Event =
  | { kind: 'packet-begin'; packet: Measure<u64, 'id'>; breakTicks: Measure<u64, 'tick'> }
  | { kind: 'start-code'; packet: Measure<u64, 'id'>; code: u8 }
  | {
      kind: 'slots'
      packet: Measure<u64, 'id'>
      offset: Measure<u32, 'count'>
      values: Bounded<u8, 32>
    }
  | {
      kind: 'packet-end'
      packet: Measure<u64, 'id'>
      slots: Measure<u32, 'count'>
      reason: EndReason
    }
  | { kind: 'error'; packet: Measure<u64, 'id'>; slot: Measure<u32, 'count'> }
export const dmx512Events = eventSchema<Dmx512Event>('dmx512.events', 1).roles({
  'packet-begin': 'framing',
  'start-code': 'command',
  slots: 'data',
  'packet-end': 'framing',
  error: 'error',
})
