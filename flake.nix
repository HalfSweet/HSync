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
