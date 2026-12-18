{
  description = "Merry - lightweight terminal coding agent (CLI & interactive TUI)";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
  };

  outputs =
    {
      self,
      nixpkgs,
    }:
    let
      systems = [
        "aarch64-darwin"
        "aarch64-linux"
        "x86_64-linux"
      ];

      forEachSystem =
        function: nixpkgs.lib.genAttrs systems (system: function nixpkgs.legacyPackages.${system});

      homeManagerModule = {
        _file = ./flake.nix;
        key = "merry-home-manager";
        imports = [
          ./nix/home-manager.nix
          (
            { lib, pkgs, ... }:
            let
              inherit (pkgs.stdenv.hostPlatform) system;
            in
            {
              _file = ./flake.nix;
              programs.merry.package = lib.mkIf (!(pkgs ? merry) && self.packages ? ${system}) (
                lib.mkDefault self.packages.${system}.merry
              );
            }
          )
        ];
      };
    in
    {
      overlays.default = final: _prev: {
        merry = final.callPackage ./nix/package.nix { };
      };

      packages = forEachSystem (
        pkgs:
        let
          merry = pkgs.callPackage ./nix/package.nix { };
        in
        {
          inherit merry;
          default = merry;
        }
      );

      homeManagerModules = {
        default = homeManagerModule;
        merry = homeManagerModule;
      };

      formatter = forEachSystem (pkgs: pkgs.nixfmt-rs);

      checks = forEachSystem (pkgs: import ./nix/checks.nix { inherit self pkgs; });

      devShells = forEachSystem (pkgs: {
        default = pkgs.mkShell {
          packages = [
            pkgs.cargo
            pkgs.clippy
            pkgs.git
            pkgs.maturin
            pkgs.nodejs_22
            pkgs.nixfmt-rs
            pkgs.pkg-config
            pkgs.python312
            pkgs.ripgrep
            pkgs.rust-analyzer
            pkgs.rustc
            pkgs.rustfmt
            pkgs.uv
          ];

          buildInputs = [
            pkgs.oniguruma
          ];

          env = {
            CARGO_TERM_COLOR = "always";
            PYO3_PYTHON = nixpkgs.lib.getExe pkgs.python312;
            RUST_BACKTRACE = "1";
            RUST_SRC_PATH = "${pkgs.rustPlatform.rustLibSrc}";
            RUSTONIG_SYSTEM_LIBONIG = "1";
            UV_PYTHON = nixpkgs.lib.getExe pkgs.python312;
          };
        };
      });
    };
}
