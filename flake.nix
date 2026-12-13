{
  description = "Development Nix flake for OpenAI Codex CLI";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = { self, nixpkgs, rust-overlay, ... }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "x86_64-darwin"
        "aarch64-darwin"
      ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems f;

      # Read the version from the workspace Cargo.toml (the single source of
      # truth used by the release workflow).
      cargoToml = builtins.fromTOML (builtins.readFile ./codex-rs/Cargo.toml);
      cargoVersion = cargoToml.workspace.package.version;

      # Build with the toolchain the workspace pins for development and CI.
      rustChannel =
        (builtins.fromTOML (builtins.readFile ./codex-rs/rust-toolchain.toml)).toolchain.channel;

      # When building from a release commit the Cargo.toml already carries the
      # real version (e.g. "0.101.0").  On the main branch it is the placeholder
      # "0.0.0", which the backend treats as too old for new models: it leaves
      # them out of the model catalog it serves to the client.  The bundled
      # catalog lists the oldest release each model supports, and main is
      # ahead of all of them, so a dev build claims the minor release after the
      # newest one.  The server's minimum for a model can be a patch release
      # past the bundled value, so claiming the newest value itself is not
      # enough.
      lib = nixpkgs.lib;
      catalogVersion = lib.foldl'
        (newest: model:
          let v = model.minimal_client_version or "0.0.0";
          in if lib.versionOlder newest v then v else newest)
        "0.0.0"
        (builtins.fromJSON (builtins.readFile ./codex-rs/models-manager/models.json)).models;
      nextMinor =
        let parts = lib.splitVersion catalogVersion;
        in "${lib.elemAt parts 0}.${toString (lib.toInt (lib.elemAt parts 1) + 1)}.0";
      version =
        if cargoVersion != "0.0.0"
        then cargoVersion
        else "${nextMinor}-dev+${self.shortRev or "dirty"}";
    in
    {
      homeModules.default = import ./nix/home-manager.nix { inherit self; };

      packages = forAllSystems (system:
        let
          pkgs = import nixpkgs {
            inherit system;
            overlays = [ rust-overlay.overlays.default ];
          };
          codex-rs = pkgs.callPackage ./codex-rs {
            inherit version;
            rustPlatform = pkgs.makeRustPlatform {
              cargo = pkgs.rust-bin.stable.${rustChannel}.minimal;
              rustc = pkgs.rust-bin.stable.${rustChannel}.minimal;
            };
          };
        in
        {
          codex-rs = codex-rs;
          default = codex-rs;
        }
      );

      devShells = forAllSystems (system:
        let
          pkgs = import nixpkgs {
            inherit system;
            overlays = [ rust-overlay.overlays.default ];
          };
          rust = pkgs.rust-bin.stable.${rustChannel}.default.override {
            extensions = [ "rust-src" "rust-analyzer" ];
          };
        in
        {
          default = pkgs.mkShell {
            buildInputs = [
              rust
              pkgs.pkg-config
              pkgs.openssl
              pkgs.cmake
              pkgs.llvmPackages.clang
              pkgs.llvmPackages.libclang.lib
            ] ++ pkgs.lib.optionals pkgs.stdenv.isLinux [ pkgs.libcap ];
            PKG_CONFIG_PATH = "${pkgs.openssl.dev}/lib/pkgconfig";
            LIBCLANG_PATH = "${pkgs.llvmPackages.libclang.lib}/lib";
            # Use clang for BoringSSL compilation (avoids GCC 15 warnings-as-errors)
            shellHook = ''
              export CC=clang
              export CXX=clang++
            '';
          };
        }
      );
    };
}
