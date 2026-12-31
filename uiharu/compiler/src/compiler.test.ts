// SPDX-License-Identifier: Apache-2.0
// @vitest-environment node

/**
 * The compiler on the reference decoders and on snippets outside the subset: the PWM
 * decoder lowers to the IR written by hand in `uiharu-ir`'s fixtures, every reference
 * decoder compiles without diagnostics, and what the subset leaves out is reported
 * where it is. Rust tests check generated sources against the freshly compiled IR.
 */

import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

import { describe, expect, test } from 'vitest'

import { lowerModule } from './module.ts'
import { loadProject, moduleFiles, type Diagnostic } from './program.ts'

const here = path.dirname(fileURLToPath(import.meta.url))
const dsl = path.resolve(here, '..', '..', 'dsl')
const config = path.join(dsl, 'tsconfig.json')
const fixture = path.resolve(
  here,
  '..',
  '..',
  'crates',
  'uiharu-ir',
  'tests',
  'fixtures',
  'pwm.json',
)

function read(file: string): unknown {
  return JSON.parse(fs.readFileSync(file, 'utf8')) as unknown
}

describe('the modules', () => {
  const project = loadProject(config)
  const files = moduleFiles(project)

  test('are the contracts and the decoders', () => {
    const declared = ['contracts', 'decoders'].flatMap((directory) =>
      fs
        .readdirSync(path.join(dsl, directory))
        .filter((name) => name.endsWith('.ts'))
        .map((name) => `${directory}/${name}`),
    )
    expect(files.map((file) => path.relative(dsl, file.fileName)).sort()).toEqual(declared.sort())
  })

  test('pwm lowers to the IR written by hand', () => {
    const file = files.find((candidate) => candidate.fileName.endsWith('pwm.ts'))
    if (!file) throw new Error('pwm.ts is a reference decoder')
    const { module, diagnostics } = lowerModule(project, file)
    expect(diagnostics).toEqual([])
    expect(module).toEqual(read(fixture))
  })

  test('i2c declares a contract and no decoder', () => {
    const file = files.find((candidate) => candidate.fileName.endsWith('i2c.ts'))
    if (!file) throw new Error('i2c.ts is a contract module')
    const { module, diagnostics } = lowerModule(project, file)
    expect(diagnostics).toEqual([])
    expect(module?.decoder).toBeUndefined()
    expect(module?.contracts?.map((contract) => contract.framing)).toEqual([
      {
        begin: 'begin',
        items: ['address', 'data', 'restart'],
        end: 'end',
        id: 'tx',
        partial: 'partial',
        reason: 'reason',
        normal: ['stop', 'restart'],
      },
    ])
  })

  test.each(files.map((file) => [path.basename(file.fileName, '.ts'), file] as const))(
    '%s compiles without diagnostics',
    (name, file) => {
      const { module, diagnostics } = lowerModule(project, file)
      expect(diagnostics).toEqual([])
      expect(module?.name).toBe(name)
    },
  )
})

/** A decoder module around `body`, the class body, and `extra` top-level statements. */
function snippet(body: string, extra = ''): string {
  return `
import type { Channel, Tick, u64 } from 'uiharu'
import { LogicDecoder, atLeast, defineLogicDecoder, eventSchema, mask, over } from 'uiharu'

export type Event = { kind: 'tick'; at: u64 }
export const events = eventSchema<Event>('test.events', 1).roles({ tick: 'data' })
export interface Config { channel: Channel }
${extra}
class Test extends LogicDecoder<Config, Event> {
  readonly watch = mask(this.config.channel)
  last: Tick | undefined = undefined
  ${body}
}

export const test = defineLogicDecoder({
  name: 'test',
  category: 'line',
  config: { defaults: { channel: 0 } },
  requires: (config) => ({ channels: atLeast(config.channel + 1) }),
  output: events,
  decoder: Test,
})
`
}

const virtualFile = path.join(dsl, 'decoders', 'virtual-test.ts')

function lowerSnippet(text: string): ReturnType<typeof lowerModule> {
  const project = loadProject(config, { [virtualFile]: text })
  const file = project.program.getSourceFile(virtualFile)
  if (!file) throw new Error('the virtual file is in the program')
  return lowerModule(project, file)
}

function compileSnippet(text: string): { ok: boolean; diagnostics: Diagnostic[] } {
  const { module, diagnostics } = lowerSnippet(text)
  return { ok: module !== undefined, diagnostics }
}

const RUN = `
  override async run(): Promise<void> {
    for (;;) {
      const edge = await this.signal.nextChange(this.watch)
      if (this.last !== undefined) {
        await this.out.emit({ kind: 'tick', at: edge.tick - this.last }, over(this.last, edge.tick, edge.tick))
      }
      this.last = edge.tick
    }
  }`

describe('the subset', () => {
  test('accepts a well-formed snippet', () => {
    const { ok, diagnostics } = compileSnippet(snippet(RUN))
    expect(diagnostics).toEqual([])
    expect(ok).toBe(true)
  })

  test.each([
    [
      'a closure',
      snippet(`${RUN}
  helper(): u64 {
    const f = () => 1
    return f()
  }`),
      'ArrowFunction is not in the subset',
    ],
    [
      'an integer local without its width',
      snippet(`${RUN}
  helper(): u64 {
    let n = 0
    n += 1
    return n
  }`),
      'an integer local declared with a literal says its width',
    ],
    [
      'an operation that is not awaited',
      snippet(`${RUN}
  helper(): void {
    this.signal.sample()
  }`),
      'an operation is awaited',
    ],
    [
      'an async free function',
      snippet(RUN, 'export async function helper(): Promise<void> {}'),
      'a free function is synchronous',
    ],
    [
      'destructuring',
      snippet(`${RUN}
  helper(): u64 {
    const { channel } = this.config
    return channel
  }`),
      'destructuring is not in the subset',
    ],
    [
      'a narrowed option read after it was assigned',
      snippet(`${RUN}
  helper(): u64 {
    if (this.last === undefined) return 0
    this.last = 1
    return this.last
  }`),
      'was assigned after it was narrowed',
    ],
    [
      'a contract without the roles of its events',
      snippet(RUN).replace(".roles({ tick: 'data' })", ''),
      'a contract declares the role of each kind of event',
    ],
  ])('reports %s', (_what, text, message) => {
    const { ok, diagnostics } = compileSnippet(text)
    expect(ok).toBe(false)
    expect(diagnostics.map((diagnostic) => diagnostic.message).join('\n')).toContain(message)
    expect(diagnostics[0]?.file).toBe(virtualFile)
    expect(diagnostics[0]?.line).toBeGreaterThan(0)
  })

  test('targets nested switch breaks and continues independently of enclosing loops', () => {
    const { module, diagnostics } = lowerSnippet(
      snippet(`${RUN}
      helper(value: u64): u64 {
        let count: u64 = 0
        for (let i: u64 = 0; i < 3; i++) {
          switch (value) {
            case 0:
              if (i === 0) break
              if (i === 1) continue
              for (let j: u64 = 0; j < 2; j++) {
                if (j === 0) break
              }
              count += 10
              break
            default:
              count += 1
              break
          }
          count += 1
        }
        return count
      }`),
    )
    expect(diagnostics).toEqual([])
    const helper = module?.decoder?.methods.find((method) => method.name === 'helper')
    const loop = helper?.body[1]
    expect(loop?.stmt).toBe('for')
    if (loop?.stmt !== 'for') throw new Error('helper contains the counted loop')
    const exit = loop.body[0]
    expect(exit?.stmt).toBe('block')
    if (exit?.stmt !== 'block') throw new Error('switch has its own exit target')
    expect(exit.label).toBeDefined()
    expect(loop.label).toBeDefined()
    expect(exit.body).toHaveLength(1)
    const match = exit.body[0]
    if (match?.stmt !== 'match') throw new Error('switch lowers to a match')
    const body = match.arms[0]?.body
    expect(body?.[0]).toMatchObject({
      stmt: 'if',
      then: [{ stmt: 'break', label: exit.label }],
    })
    expect(body?.[1]).toMatchObject({
      stmt: 'if',
      then: [{ stmt: 'continue', label: loop.label }],
    })
    expect(body?.[2]).toMatchObject({
      stmt: 'for',
      body: [{ stmt: 'if', then: [{ stmt: 'break' }] }],
    })
  })

  test('lowers the roles of a contract, a lone error condition as a list', () => {
    const text = snippet(RUN).replace(
      ".roles({ tick: 'data' })",
      ".roles({ tick: { role: 'check', errorWhen: { at: 0 } } })",
    )
    const { module, diagnostics } = lowerSnippet(text)
    expect(diagnostics).toEqual([])
    expect(module?.contracts?.[0]?.roles).toEqual({
      tick: { role: 'check', errorWhen: [{ at: 0 }] },
    })
  })

  test('reports a module with neither a decoder nor a contract', () => {
    const { ok, diagnostics } = compileSnippet(`
import type { u64 } from 'uiharu'

export type Event = { kind: 'tick'; at: u64 }
`)
    expect(ok).toBe(false)
    expect(diagnostics.map((diagnostic) => diagnostic.message).join('\n')).toContain(
      'a module declares a decoder or a contract',
    )
  })

  test('lowers the copy a decoder declares by language tag, literals only', () => {
    const locales = `locales: {
    'en-US': {
      name: 'Test',
      summary: 'Ticks between edges',
      fields: { channel: 'Signal line' },
      events: { tick: 'Tick' },
      eventFields: { at: 'Since the last edge' },
    },
    'zh-CN': { name: '测试' },
  },
  decoder: Test,`
    const { module, diagnostics } = lowerSnippet(snippet(RUN).replace('decoder: Test,', locales))
    expect(diagnostics).toEqual([])
    expect(module?.decoder?.locales).toEqual({
      'en-US': {
        name: 'Test',
        summary: 'Ticks between edges',
        fields: { channel: 'Signal line' },
        events: { tick: 'Tick' },
        eventFields: { at: 'Since the last edge' },
      },
      'zh-CN': { name: '测试' },
    })

    const computed = snippet(RUN).replace(
      'decoder: Test,',
      "locales: { 'en-US': { name: `Te${'s'}t` } },\n  decoder: Test,",
    )
    const { ok, diagnostics: refused } = compileSnippet(computed)
    expect(ok).toBe(false)
    expect(refused.map((diagnostic) => diagnostic.message)).toEqual(['locales is made of literals'])
  })

  test('reports TypeScript errors first', () => {
    const { ok, diagnostics } = compileSnippet(
      snippet(RUN).replace('mask(this.config.channel)', 'mask(this.config.nowhere)'),
    )
    expect(ok).toBe(false)
    expect(diagnostics[0]?.message).toContain('nowhere')
  })

  test('marks the configuration fields that name channels, left out or listed too', () => {
    const text = `
import type { Bounded, Channel, Tick, u8, u64 } from 'uiharu'
import { LogicDecoder, atLeast, defineLogicDecoder, eventSchema, mask, over } from 'uiharu'

export type Event = { kind: 'tick'; at: u64 }
export const events = eventSchema<Event>('test.events', 1).roles({ tick: 'data' })
export interface Config {
  clk: Channel
  cs: Channel | undefined
  lines: Bounded<Channel, 2>
  mode: u8
}

class Test extends LogicDecoder<Config, Event> {
  readonly watch = mask(this.config.clk, this.config.cs)
  last: Tick | undefined = undefined
  ${RUN}
}

export const test = defineLogicDecoder({
  name: 'test',
  category: 'line',
  config: { defaults: { clk: 0, cs: 1, lines: [2, 3], mode: 0 } },
  requires: (config) => ({ channels: atLeast(config.clk + 1) }),
  output: events,
  decoder: Test,
})
`
    const project = loadProject(config, { [virtualFile]: text })
    const file = project.program.getSourceFile(virtualFile)
    if (!file) throw new Error('the virtual file is in the program')
    const { module, diagnostics } = lowerModule(project, file)
    expect(diagnostics).toEqual([])
    const record = module?.types?.find((def) => def.name === 'Config')
    const fields = record?.type === 'record' ? record.fields : []
    expect(fields.map((field) => [field.name, field.channel ?? false])).toEqual([
      ['clk', true],
      ['cs', true],
      ['lines', true],
      ['mode', false],
    ])
  })

  test('lowers width conversion intrinsics u8..u64 and lossless 64-bit bigint literals', () => {
    const text = `
import type { Channel, Tick } from 'uiharu'
import { LogicDecoder, atLeast, defineLogicDecoder, eventSchema, mask, one, u8, u16, u32, u64 } from 'uiharu'

export type Event = { kind: 'val'; a: u8; b: u16; c: u32; d: u64 }
export const events = eventSchema<Event>('test.events', 1).roles({ val: 'data' })
export interface Config { channel: Channel }

const MASK64 = u64(0xffff_ffff_ffff_fffen)

class Test extends LogicDecoder<Config, Event> {
  readonly watch = mask(this.config.channel)
  override async run(): Promise<void> {
    for (;;) {
      const edge = await this.signal.nextChange(this.watch)
      const t: Tick = edge.tick
      await this.out.emit(
        {
          kind: 'val',
          a: u8(t & 0xff),
          b: u16(t),
          c: u32(t),
          d: u64(0xfedc_ba98_7654_3210n) ^ MASK64,
        },
        one(t),
      )
    }
  }
}

export const test = defineLogicDecoder({
  name: 'test',
  category: 'line',
  config: { defaults: { channel: 0 } },
  requires: (c) => ({ channels: atLeast(c.channel + 1) }),
  output: events,
  decoder: Test,
})
`

    const { module, diagnostics } = lowerSnippet(text)
    expect(diagnostics).toEqual([])
    expect(module?.consts?.[0]).toEqual({
      name: 'MASK64',
      type: 'u64',
      value: '0xfffffffffffffffe',
    })
    const json = JSON.stringify(module)
    expect(json).toContain('"value":"0xfedcba9876543210"')

    const bad = text.replace('u64(0xfedc_ba98_7654_3210n)', 'u64(0x1_0000_0000_0000_0000n)')
    const { ok, diagnostics: overflow } = compileSnippet(bad)
    expect(ok).toBe(false)
    expect(overflow[0]?.message).toContain('u64')
  })

  test('lowers FixedBuf state, inclusive counted loops, symmetric variant checks and shadow-safe borrows', () => {
    const text = `
import type { Channel, FixedBuf, bool, u8, u64 } from 'uiharu'
import { LogicDecoder, atLeast, defineLogicDecoder, eventSchema, fixedBuf, mask, one } from 'uiharu'

export type Event = { kind: 'sum'; total: u64 } | { kind: 'idle' }
export const events = eventSchema<Event>('test.events', 1).roles({ sum: 'data', idle: 'line' })
export interface Config { channel: Channel }
interface Boxed { count: u64 }

function bumpBox(b: Boxed): void {
  b.count += 1
}

function isSum(ev: Event): bool {
  if ('sum' === ev.kind) {
    return ev.total > 0
  }
  return false
}

class Test extends LogicDecoder<Config, Event> {
  readonly watch = mask(this.config.channel)
  buf: FixedBuf<u8, 4> = fixedBuf(4, 0)
  box: Boxed = { count: 0 }
  optBox: Boxed | undefined = undefined

  helper(): u64 {
    const borrowed = this.box
    bumpBox(borrowed)

    const unborrowed = this.box
    if (unborrowed.count > 0) {
      let unborrowed: Boxed = { count: 1 }
      unborrowed.count += 2
    }

    let acc: u64 = 0
    for (let i: u8 = 0; i <= 255; i++) {
      acc += i
    }
    this.buf.fill(1)
    this.buf.set(2, 9)
    for (const item of this.buf) {
      acc += item
    }
    return acc + this.buf.get(2) + this.buf.length + (isSum({ kind: 'sum', total: 1 }) ? 1 : 0)
  }

  override async run(): Promise<void> {
    for (;;) {
      const edge = await this.signal.nextChange(this.watch)
      await this.out.emit({ kind: 'sum', total: this.helper() }, one(edge.tick))
    }
  }
}

export const test = defineLogicDecoder({
  name: 'test',
  category: 'line',
  config: { defaults: { channel: 0 } },
  requires: (c) => ({ channels: atLeast(c.channel + 1) }),
  output: events,
  decoder: Test,
})
`
    const { module, diagnostics } = lowerSnippet(text)
    expect(diagnostics).toEqual([])
    const bufState = module?.decoder?.state?.find((s) => s.name === 'buf')
    expect(bufState?.type).toEqual({ fixedBuf: 'u8', length: 4 })
    const helper = module?.decoder?.methods.find((m) => m.name === 'helper')
    // `borrowed` is passed to mutating `bumpBox`, so it becomes `let-ref`.
    expect(helper?.body[0]).toMatchObject({ stmt: 'let-ref', name: 'borrowed' })
    // `unborrowed` is only mutated inside an inner shadowed `let unborrowed`, so outer stays `let`.
    expect(helper?.body[2]).toMatchObject({ stmt: 'let', name: 'unborrowed' })
    const inclusiveFor = helper?.body.find((s) => s.stmt === 'for')
    expect(inclusiveFor).toMatchObject({ stmt: 'for', inclusive: true })
  })
})
