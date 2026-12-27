{
  lib,
  stdenv,
  rustPlatform,
  fetchPnpmDeps,
  pnpmConfigHook,
  pnpm_12,
  nodejs,
  cargo-tauri,
  jq,
  moreutils,
  pkg-config,
  rustfmt,
  wrapGAppsHook3,
  dbus,
  webkitgtk_4_1,
  xdg-utils,

  # The HSync source tree.
  src,
}:

rustPlatform.buildRustPackage (finalAttrs: {
  pname = "hsync";
  version = (lib.importJSON "${src}/package.json").version;

  inherit src;

  cargoLock.lockFile = "${src}/Cargo.lock";

  pnpmDeps = fetchPnpmDeps {
    inherit (finalAttrs) pname version src;
    pnpm = pnpm_12;
    fetcherVersion = 5;
    hash = "sha256-w1AYft3YJO+NnbuPznIwjYYqCKsjlwOB5yjLKnT+Lr8=";
  };

  # Updates come from Nix, and the store is read-only: the frontend offers none, and the updater
  # has nowhere to look.
  env.VITE_DISABLE_UPDATER = "1";

  postPatch = ''
    jq '.plugins.updater.endpoints = []' src-tauri/tauri.conf.json \
      | sponge src-tauri/tauri.conf.json
  '';

  nativeBuildInputs = [
    cargo-tauri.hook
    jq
    moreutils
    nodejs
    pkg-config
    pnpmConfigHook
    pnpm_12
    rustfmt # formats the generated decoders
    wrapGAppsHook3
  ];

  buildInputs = [
    dbus
    webkitgtk_4_1
  ];

  buildAndTestSubdir = "src-tauri";

  # scripts/tauri.mjs normally does this, but cargo-tauri.hook calls Tauri directly.
  preBuild = ''
    pnpm dsl:generate
  '';

  postBuild = ''
    cargo build --offline --profile release -p hsync-cli \
      --target ${stdenv.hostPlatform.rust.rustcTargetSpec}
  '';

  # hsync-cli finds the firmware and demo capture in $out/lib/HSync, beside the app's.
  postInstall = ''
    install -Dm755 -t $out/bin \
      target/${stdenv.hostPlatform.rust.cargoShortTarget}/release/hsync-cli
    install -Dm644 ${./60-hsync.rules} $out/lib/udev/rules.d/60-hsync.rules
  '';

  # The driver for the Sipeed analyzers; the rest of the suite runs in upstream's CI.
  cargoTestFlags = [ "--package=hsync-slogic" ];

  preFixup = ''
    gappsWrapperArgs+=(--suffix PATH : ${lib.makeBinPath [ xdg-utils ]})
  '';

  doInstallCheck = true;
  installCheckPhase = ''
    runHook preInstallCheck
    $out/bin/hsync-cli --version
    test -d $out/lib/HSync/firmware
    runHook postInstallCheck
  '';

  meta = {
    description = "Modern, general-purpose logic analyzer app";
    homepage = "https://github.com/HalfSweet/HSync";
    changelog = "https://github.com/HalfSweet/HSync/blob/main/CHANGELOG.md";
    license = with lib.licenses; [
      asl20
      gpl3Plus
      mit # bundled DSLogic firmware
    ];
    mainProgram = "hsync";
    platforms = [ "x86_64-linux" ];
  };
})
