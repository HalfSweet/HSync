// SPDX-License-Identifier: Apache-2.0

import fs from 'node:fs'
import path from 'node:path'

import type { Module } from './ir.ts'

/** Write disposable IR, dropping JSON for modules no longer present in the source set. */
export function writeIrModules(directory: string, modules: readonly Module[]): void {
  const outputs = new Map<string, string>()
  for (const module of modules) {
    const filename = `${module.name}.json`
    if (outputs.has(filename)) throw new Error(`duplicate IR module: ${module.name}`)
    outputs.set(filename, `${JSON.stringify(module, null, 2)}\n`)
  }

  fs.mkdirSync(directory, { recursive: true })
  for (const [filename, text] of outputs) {
    fs.writeFileSync(path.join(directory, filename), text)
  }
  for (const entry of fs.readdirSync(directory, { withFileTypes: true })) {
    if (entry.isFile() && entry.name.endsWith('.json') && !outputs.has(entry.name)) {
      fs.unlinkSync(path.join(directory, filenameOf(entry.name)))
    }
  }
  console.error(`wrote ${outputs.size} IR modules to ${path.relative(process.cwd(), directory)}`)
}

function filenameOf(name: string): string {
  return name
}
