/**
 * Conventional Commits, see AGENTS.md "Commit conventions".
 *
 * @type {import('@commitlint/types').UserConfig}
 */
export default {
  extends: ['@commitlint/config-conventional'],
  rules: {
    'scope-enum': [
      2,
      'always',
      [
        // Rust crates
        'core',
        'capture',
        'driver',
        'dslogic',
        'atklogic',
        'pxlogic',
        'fx2lafw',
        'demo',
        'decode',
        'fileio',
        'session',
        'cli',
        'app',
        // The uiharu decode engine (uiharu/)
        'uiharu',
        // Frontend
        'ui',
        'timeline',
        'stream',
        'trigger',
        'render',
        'i18n',
        'theme',
        'ipc',
        'store',
        // Cross-cutting
        'deps',
        'tooling',
        'repo',
      ],
    ],
  },
}
