// SPDX-License-Identifier: Apache-2.0

/** ADXL345 (I²C). Implemented from Analog Devices ADXL345 Rev G register map and I²C sections. No third-party decoder source is used.
 * Register pointers persist across STOP, but unknown pointers never become fabricated zeroes.
 * Bytes stream immediately; at most one unfinished two-byte semantic value is retained.
 */
import type {
  ItemOf,
  Measure,
  Provenance,
  Tick,
  Transaction,
  bool,
  u32,
  u64,
  u8,
  u16,
} from 'uiharu'
import { BusDecoder, defineBusDecoder, eventSchema, i16, join } from 'uiharu'
import { i2cEvents } from '../contracts/i2c'

type BusItem = ItemOf<typeof i2cEvents>
export type OverlayEnd = 'complete' | 'incomplete' | 'aborted' | 'nack'
export type Axis = 'x' | 'y' | 'z'
export type Field =
  | 'device-id'
  | 'bw-rate'
  | 'power-control'
  | 'interrupt-enable'
  | 'interrupt-map'
  | 'interrupt-source'
  | 'data-format'
  | 'fifo-control'
  | 'fifo-status'
  | 'register'
export type DeviceEvent =
  | { kind: 'begin'; op: Measure<u64, 'id'>; tx: Measure<u64, 'id'>; read: bool; ack: bool }
  | { kind: 'pointer'; op: Measure<u64, 'id'>; register: u8; ack: bool }
  | {
      kind: 'byte'
      op: Measure<u64, 'id'>
      register: u8 | undefined
      value: u8
      read: bool
      ack: bool
    }
  | {
      kind: 'field'
      op: Measure<u64, 'id'>
      register: u8
      field: Field
      value: u32
      valid: bool
    }
  | {
      kind: 'axis'
      op: Measure<u64, 'id'>
      register: u8
      axis: Axis
      value: Measure<i16, 'count'>
    }
  | { kind: 'end'; op: Measure<u64, 'id'>; reason: OverlayEnd }
export const deviceEvents = eventSchema<DeviceEvent>('adxl345.events', 2).roles({
  begin: { role: 'address', errorWhen: { ack: false } },
  pointer: 'address',
  byte: 'data',
  field: { role: 'data', errorWhen: { valid: false } },
  axis: 'data',
  end: 'framing',
})
export interface DeviceConfig {
  address: u16
}
function validate(config: DeviceConfig): string | undefined {
  if (config.address > 127) return 'decode.config.address'
  return undefined
}

class Device extends BusDecoder<DeviceConfig, BusItem, DeviceEvent, OverlayEnd> {
  pointer: u8 | undefined = undefined
  nextOp: u64 = 1
  open = false
  currentOp: u64 = 0
  half: u8 | undefined = undefined
  halfAt: Provenance | undefined = undefined

  override hold(): Tick | undefined {
    return this.halfAt?.span.start
  }
  override onGap(): void {
    this.pointer = undefined
    this.half = undefined
    this.halfAt = undefined
  }
  async close(reason: OverlayEnd, where: Provenance): Promise<void> {
    let ending = reason
    if (this.open) {
      const op = this.currentOp
      if (ending === 'complete' && this.half !== undefined) ending = 'incomplete'
      this.half = undefined
      this.halfAt = undefined
      this.open = false
      await this.out.emit({ kind: 'end', op, reason: ending }, where)
    }
  }
  override async recover(reason: OverlayEnd, where: Provenance): Promise<void> {
    this.pointer = undefined
    await this.close(reason, where)
  }
  async field(
    op: u64,
    register: u8,
    field: Field,
    value: u32,
    valid: bool,
    where: Provenance,
  ): Promise<void> {
    await this.out.emit({ kind: 'field', op, register, field, value, valid }, where)
  }
  async interpret(op: u64, register: u8, byte: u8, read: bool, where: Provenance): Promise<void> {
    if (register >= 0x32 && register <= 0x37 && read) {
      if ((register & 1) === 0) {
        this.half = byte
        this.halfAt = where
        return
      }
      if (this.half === undefined) return
      const value = i16((byte << 8) | this.half)
      const at = join(this.halfAt!, where)
      this.half = undefined
      this.halfAt = undefined
      let axis: Axis = 'x'
      if (register === 0x35) axis = 'y'
      if (register === 0x37) axis = 'z'
      await this.out.emit({ kind: 'axis', op, register: register - 1, axis, value }, at)
      return
    }
    let field: Field = 'register'
    switch (register) {
      case 0:
        field = 'device-id'
        break
      case 0x2c:
        field = 'bw-rate'
        break
      case 0x2d:
        field = 'power-control'
        break
      case 0x2e:
        field = 'interrupt-enable'
        break
      case 0x2f:
        field = 'interrupt-map'
        break
      case 0x30:
        field = 'interrupt-source'
        break
      case 0x31:
        field = 'data-format'
        break
      case 0x38:
        field = 'fifo-control'
        break
      case 0x39:
        field = 'fifo-status'
        break
      default:
        break
    }
    await this.field(op, register, field, byte, true, where)
  }
  advance(register: u8, _ack: bool): void {
    this.pointer = register === 255 ? 0 : register + 1
  }
  override async transaction(tx: Transaction<BusItem>): Promise<void> {
    let active = false
    let read = false
    let first = false
    for (;;) {
      const item = await tx.itemOrEnd()
      if (item === undefined) {
        await this.close('complete', this.consumed())
        return
      }
      const where = this.consumed()
      switch (item.kind) {
        case 'address': {
          await this.close('complete', where)
          active = !item.tenBit && item.address === this.config.address && item.ack
          read = item.read
          first = !read
          if (!item.tenBit && item.address === this.config.address) {
            const op = this.nextOp
            this.nextOp += 1
            this.currentOp = op
            this.open = true
            await this.out.emit({ kind: 'begin', op, tx: tx.id, read, ack: item.ack }, where)
          }
          continue
        }
        case 'restart':
          await this.close('complete', where)
          active = false
          if (item.droppedBits !== 0) this.pointer = undefined
          continue
        case 'data': {
          if (!active || !this.open) continue
          const op = this.currentOp
          if (first) {
            first = false
            this.pointer = item.ack ? item.byte : undefined
            await this.out.emit({ kind: 'pointer', op, register: item.byte, ack: item.ack }, where)
          } else {
            const register = this.pointer
            await this.out.emit(
              { kind: 'byte', op, register, value: item.byte, read, ack: item.ack },
              where,
            )
            if (register !== undefined && (read || item.ack)) {
              await this.interpret(op, register, item.byte, read, where)
              this.advance(register, item.ack)
            }
          }
          if (!item.ack) {
            if (!read) this.pointer = undefined
            await this.close(read ? 'complete' : 'nack', where)
            active = false
          }
          continue
        }
      }
    }
  }
}
export const device = defineBusDecoder({
  name: 'adxl345',
  category: 'device',
  config: { defaults: { address: 83 }, validate },
  input: i2cEvents,
  requires: () => ({}),
  output: deviceEvents,
  props: (config) => ({ address: config.address }),
  locales: {
    'en-US': {
      name: 'ADXL345 (I²C)',
      summary: 'Register access and signed raw acceleration axes',
      fields: { address: 'I²C address' },
      events: {
        begin: 'Address',
        pointer: 'Register pointer',
        byte: 'Register byte',
        field: 'Decoded field',
        axis: 'Axis reading',
        end: 'End',
      },
      eventFields: {
        op: 'Operation',
        tx: 'I²C transaction',
        read: 'Read',
        ack: 'Acknowledged',
        register: 'Register',
        value: 'Value',
        field: 'Field',
        axis: 'Axis',
        valid: 'Valid',
        reason: 'Reason',
      },
    },
    'zh-CN': {
      name: 'ADXL345 (I²C)',
      summary: '寄存器访问和有符号原始加速度轴数据',
      fields: { address: 'I²C 地址' },
      events: {
        begin: '地址',
        pointer: '寄存器指针',
        byte: '寄存器字节',
        field: '解码字段',
        axis: '轴读数',
        end: '结束',
      },
      eventFields: {
        op: '操作号',
        tx: 'I²C 事务',
        read: '读取',
        ack: '应答',
        register: '寄存器',
        value: '值',
        field: '字段',
        axis: '轴',
        valid: '有效',
        reason: '原因',
      },
    },
  },
  partial: 'drain',
  recovery: {
    incomplete: 'incomplete',
    truncated: 'aborted',
    missing: 'aborted',
    gap: 'aborted',
    end: 'aborted',
  },
  decoder: Device,
})
