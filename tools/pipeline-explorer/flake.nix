{
  description = "A very basic flake";

  inputs = {
    nixpkgs.url = "github:nixos/nixpkgs";
    rust-overlay.url = "github:oxalica/rust-overlay";
  };

  outputs =
    inputs@{
      flake-parts,
      rust-overlay,
      ...
    }:
    flake-parts.lib.mkFlake { inherit inputs; } (
      { ... }:
      {
        systems = [
          "x86_64-linux"
          "aarch64-linux"
          "x86_64-darwin"
          "aarch64-darwin"
        ];
        perSystem =
          {
            system,
            pkgs,
            ...
          }:
          let
            buildTarget = "wasm32-unknown-unknown";
            rustToolchain = pkgs.rust-bin.stable.latest.default.override {
              targets = [ buildTarget ];
            };

            rustPlatform = pkgs.makeRustPlatform {
              cargo = rustToolchain;
              rustc = rustToolchain;
            };
          in
          {
            _module.args.pkgs = import inputs.nixpkgs {
              inherit system;
              overlays = [ rust-overlay.overlays.default ];
            };
            devShells.default = pkgs.mkShell {
              packages = with pkgs; [
                nodejs_22
                wabt
                minify
								just
                rustToolchain
                wasm-bindgen-cli_0_2_114

                fusesoc
                haskellPackages.sv2v

                # The Tauri desktop app in `src-tauri`.
                pkg-config
                openssl
                glib-networking
                webkitgtk_4_1
                gtk3
                libsoup_3
              ];
              # GTK reads the desktop's fonts and scaling through these schemas;
              # without them the app falls back to tiny default sizes. Baked
              # into the binary by `src-tauri/build.rs`.
              PIPELINE_EXPLORER_GSETTINGS_DIRS = builtins.concatStringsSep ":" [
                "${pkgs.gsettings-desktop-schemas}/share/gsettings-schemas/${pkgs.gsettings-desktop-schemas.name}"
                "${pkgs.gtk3}/share/gsettings-schemas/${pkgs.gtk3.name}"
              ];
              # WebKitGTK cannot load https without the gio modules.
              GIO_MODULE_DIR = "${pkgs.glib-networking}/lib/gio/modules/";
            };
            packages.wasm = rustPlatform.buildRustPackage {
              name = "pipeline-explorer-wasm";
              src = ./.;

              cargoLock.lockFile = ./Cargo.lock;

              buildPhase = ''
                cargo build --release -p pipeline-explorer --target=${buildTarget}
              '';

              installPhase = ''
                mkdir -p $out/lib
                cp target/${buildTarget}/release/*.wasm $out/lib/
              '';

              doCheck = false;
            };
          };
      }
    );
}
