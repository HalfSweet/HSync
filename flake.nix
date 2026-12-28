{
  description = "HSync, a modern logic analyzer app";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.11";

  outputs =
    { self, nixpkgs }:
    let
      system = "x86_64-linux";
      pkgs = nixpkgs.legacyPackages.${system};
      hsync = pkgs.callPackage ./nix/package.nix { src = self; };
    in
    {
      packages.${system} = {
        default = hsync;
        inherit hsync;
      };

      devShells.${system}.default = pkgs.mkShell {
        inputsFrom = [ hsync ];
        packages = with pkgs; [
          clippy
          rustfmt
        ];

        # Use the shell's pnpm: the version package.json asks for would be downloaded, and that
        # binary does not start on NixOS.
        pnpm_config_pm_on_fail = "ignore";

        # GTK's file dialogs abort without their settings schemas; wrapGAppsHook3 only gives them to
        # the installed app.
        shellHook = ''
          export XDG_DATA_DIRS="$GSETTINGS_SCHEMAS_PATH:$XDG_DATA_DIRS"
        '';
      };

      # Installs HSync and its udev rules.
      nixosModules.default =
        { lib, config, ... }:
        {
          options.programs.hsync.enable = lib.mkEnableOption "HSync, a logic analyzer app";
          config = lib.mkIf config.programs.hsync.enable {
            environment.systemPackages = [ hsync ];
            services.udev.packages = [ hsync ];
          };
        };
    };
}
