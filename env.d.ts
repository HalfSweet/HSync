/// <reference types="vite/client" />

interface ImportMetaEnv {
  /** Set to 1 when building for a package manager that updates the app itself, such as Nix. */
  readonly VITE_DISABLE_UPDATER?: string
}
