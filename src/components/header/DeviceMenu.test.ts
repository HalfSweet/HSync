import { flushPromises, mount } from '@vue/test-utils'
import { createPinia, setActivePinia } from 'pinia'
import { beforeEach, describe, expect, it, vi } from 'vitest'

import { i18n, setLocale } from '@/i18n'
import type { CaptureSummary } from '@/ipc/bindings/CaptureSummary'
import { useCaptureStore } from '@/stores/capture'

import DeviceMenu from './DeviceMenu.vue'

const summary = (decoders: unknown[]): CaptureSummary => ({
  id: 7,
  source: { kind: 'file', path: '/captures/input.hsync' },
  info: {
    samplerate: 1_000_000,
    sampleCount: 4096,
    triggerSample: null,
    triggerTimeMs: null,
    channels: [0],
    analog: [],
  },
  channels: [{ index: 0, name: 'CLK' }],
  analog: [],
  decoders,
  session: null,
})

const backend = {
  decodeSet: vi.fn((_id: number, decoders: unknown[]) => Promise.resolve(summary(decoders))),
  listDevices: vi.fn(() => Promise.resolve([])),
}
// Whatever else the stores ask of the backend finds nothing; it is no promise itself.
const quiet = new Proxy(backend, {
  get: (target, name: string) =>
    name in target
      ? target[name as keyof typeof target]
      : name === 'then'
        ? undefined
        : name.startsWith('on')
          ? () => Promise.resolve(() => undefined)
          : () => Promise.resolve([]),
})
vi.mock('@/ipc/backend', () => ({ getBackend: () => Promise.resolve(quiet) }))

const entry = (type: string) => ({ nodes: { [type]: { type } } })

async function menu(decoders: unknown[]) {
  useCaptureStore().summary = summary(decoders)
  const wrapper = mount(DeviceMenu, { global: { plugins: [i18n] }, attachTo: document.body })
  await wrapper.get('[aria-haspopup="menu"]').trigger('click')
  await flushPromises()
  const button = (label: string) => wrapper.findAll('button').find((one) => one.text() === label)!
  return { wrapper, button }
}

describe('removing every decoder from the device menu', () => {
  beforeEach(() => {
    setActivePinia(createPinia())
    setLocale('en-US')
    document.body.innerHTML = ''
    backend.decodeSet.mockClear()
  })

  it('asks first, then removes them all at once', async () => {
    const { wrapper, button } = await menu([entry('i2c'), entry('uart')])
    await button('Remove all decoders…').trigger('click')
    expect(wrapper.get('[role="alertdialog"]').text()).toContain('cannot be undone')
    expect(backend.decodeSet).not.toHaveBeenCalled()
    await button('Remove all').trigger('click')
    await flushPromises()
    expect(backend.decodeSet).toHaveBeenCalledExactlyOnceWith(7, [])
    expect(useCaptureStore().summary?.decoders).toEqual([])
    expect(wrapper.find('[role="alertdialog"]').exists()).toBe(false)
    wrapper.unmount()
  })

  it('removes nothing when cancelled', async () => {
    const { wrapper, button } = await menu([entry('i2c')])
    await button('Remove all decoders…').trigger('click')
    await button('Cancel').trigger('click')
    expect(wrapper.find('[role="alertdialog"]').exists()).toBe(false)
    expect(backend.decodeSet).not.toHaveBeenCalled()
    wrapper.unmount()
  })

  it('stays open with the reason when it fails', async () => {
    backend.decodeSet.mockRejectedValueOnce({
      code: 'error.app.unexpected',
      params: { detail: 'removal failed' },
    })
    const { wrapper, button } = await menu([entry('i2c')])
    await button('Remove all decoders…').trigger('click')
    await button('Remove all').trigger('click')
    await flushPromises()
    expect(wrapper.get('[role="alert"]').text()).toContain('removal failed')
    expect(button('Remove all').attributes('disabled')).toBeUndefined()
    wrapper.unmount()
  })

  it('is unavailable without decoders', async () => {
    const { wrapper, button } = await menu([])
    expect(button('Remove all decoders…').attributes('disabled')).toBeDefined()
    wrapper.unmount()
  })
})
