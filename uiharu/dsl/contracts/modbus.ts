// SPDX-License-Identifier: Apache-2.0

/** The existing RTU transport JSON contract; declared here for application-layer consumers. */
import type { Bounded, Measure, bool, u16, u32, u64, u8 } from 'uiharu'
import { eventSchema } from 'uiharu'

export type FrameId = u64
export type EndReason = 'complete' | 'bad-crc' | 'short' | 'broken' | 'aborted'
export type ModbusEvent =
  | {
      kind: 'begin'
      frame: Measure<FrameId, 'id'>
      address: u8
      function: u8 | undefined
      exception: bool
      partial: bool
    }
  | {
      kind: 'data'
      frame: Measure<FrameId, 'id'>
      offset: Measure<u32, 'count'>
      bytes: Bounded<u8, 32>
    }
  | { kind: 'crc'; frame: Measure<FrameId, 'id'>; value: u16; ok: bool }
  | { kind: 'end'; frame: Measure<FrameId, 'id'>; reason: EndReason }
export const modbusEvents = eventSchema<ModbusEvent>('modbus.events', 1).roles({
  begin: 'address',
  data: 'data',
  crc: { role: 'check', errorWhen: { ok: false } },
  end: 'framing',
})
