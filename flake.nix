{
  description = "time-machine-excluder: keeps dependency and build directories out of Time Machine backups";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";

  outputs =
    { self, nixpkgs }:
    let
      systems = [
        "aarch64-darwin"
        "x86_64-darwin"
      ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
    in
    {
      packages = forAllSystems (pkgs: {
        default = pkgs.rustPlatform.buildRustPackage {
          pname = "time-machine-excluder";
          version = (pkgs.lib.importTOML ./Cargo.toml).package.version;
          src = pkgs.lib.cleanSource ./.;
          cargoLock.lockFile = ./Cargo.lock;
          # The tests set extended attributes, run git and listen to FSEvents,
          # none of which work inside the build sandbox. Run `cargo test` instead.
          doCheck = false;
          meta = {
            description = "Keeps dependency and build directories out of Time Machine backups";
            homepage = "https://github.com/nakanoasaservice/time-machine-excluder";
            license = pkgs.lib.licenses.mit;
            mainProgram = "time-machine-excluder";
            platforms = pkgs.lib.platforms.darwin;
          };
        };
      });

      # For Home Manager: `imports = [ time-machine-excluder.homeManagerModules.default ];`
      homeManagerModules.default = import ./nix/home-manager.nix self;
      homeModules = self.homeManagerModules;

      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          packages = with pkgs; [
            cargo
            rustc
            clippy
            rustfmt
            rust-analyzer
          ];
        };
      });
    };
}
