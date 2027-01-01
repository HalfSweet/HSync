// SPDX-License-Identifier: Apache-2.0
/** Exact network wire contract, including hexadecimal ROM IDs. */
import type { HexU64, Measure, bool, u64, u8 } from 'uiharu'
import { eventSchema } from 'uiharu'
export type TxId = u64
export type EndReason = 'reset' | 'bad-slot' | 'aborted'
export type OneWireEvent =
  | { kind: 'begin'; tx: Measure<TxId, 'id'>; presence: bool }
  | { kind: 'rom-command'; tx: Measure<TxId, 'id'>; code: u8 }
  | { kind: 'rom'; tx: Measure<TxId, 'id'>; id: HexU64; family: u8; crcOk: bool }
  | {
      kind: 'search'
      tx: Measure<TxId, 'id'>
      id: HexU64
      crcOk: bool
      conflicts: Measure<u8, 'count'>
      unanswered: Measure<u8, 'count'>
    }
  | { kind: 'byte'; tx: Measure<TxId, 'id'>; value: u8 }
  | { kind: 'bits'; tx: Measure<TxId, 'id'>; value: u8; count: Measure<u8, 'count'> }
  | { kind: 'end'; tx: Measure<TxId, 'id'>; reason: EndReason }
export const onewireEvents = eventSchema<OneWireEvent>('onewire.events', 1).roles({
  begin: 'framing',
  'rom-command': 'command',
  rom: { role: 'address', errorWhen: { crcOk: false } },
  search: { role: 'address', errorWhen: { crcOk: false } },
  byte: 'data',
  bits: 'data',
  end: 'framing',
})
