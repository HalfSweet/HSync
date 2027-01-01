// SPDX-License-Identifier: Apache-2.0
/** Canonical SWD transport DTO, preserving swd.events@1 wire JSON. */
import type { Measure, bool, u8, u32, u64 } from 'uiharu'
import { eventSchema } from 'uiharu'
export type Ack = 'ok' | 'wait' | 'fault' | { other: u8 }
export type EndReason = 'complete' | 'wait' | 'fault' | 'protocol-error' | 'aborted'
export type Interface = 'swd' | 'jtag' | 'dormant'
export type SwdEvent =
  | { kind: 'begin'; tx: Measure<u64, 'id'> }
  | { kind: 'request'; tx: Measure<u64, 'id'>; apndp: bool; rnw: bool; addr: u8; parityOk: bool }
  | { kind: 'ack'; tx: Measure<u64, 'id'>; value: Ack }
  | { kind: 'data'; tx: Measure<u64, 'id'>; value: u32; parityOk: bool; fromTarget: bool }
  | { kind: 'end'; tx: Measure<u64, 'id'>; reason: EndReason }
  | { kind: 'line-reset' }
  | { kind: 'switch'; to: Interface }
export const swdEvents = eventSchema<SwdEvent>('swd.events', 1).roles({
  begin: 'framing',
  request: 'command',
  ack: 'handshake',
  data: 'data',
  end: 'framing',
  'line-reset': 'line',
  switch: 'control',
})
