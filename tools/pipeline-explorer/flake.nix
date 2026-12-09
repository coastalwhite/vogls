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

            inherit (pkgs) lib;
            version = (lib.importTOML ./src-tauri/Cargo.toml).package.version;

            # The Rust the app is built from: the vogls workspace, which the
            # crate here belongs to. The webapp is left out, so editing it
            # does not rebuild the Rust.
            rustSrc = lib.fileset.toSource {
              root = ../..;
              fileset = lib.fileset.unions [
                ../../Cargo.toml
                ../../Cargo.lock
                ../../crates
                (lib.fileset.difference ../../tools ./webapp)
              ];
            };

            # The one submodule the cores compile in (`src/cores/picorv32.rs`).
            # Fetched alone: taking the flake's submodules would copy all of
            # them, OpenTitan included. Keep `rev` at the submodule's commit.
            picorv32 = pkgs.fetchFromGitHub {
              owner = "YosysHQ";
              repo = "picorv32";
              rev = "87c89acc18994c8cf9a2311e871818e87d304568";
              hash = "sha256-OVOWu0kIhwZXNwZudDVuPmXZdsJS7PTXj9xKvntoi4o=";
            };
            linkSubmodules = ''
              mkdir -p submodules
              ln -s ${picorv32} submodules/picorv32
            '';

            # The simulator for the webapp, as `wasm-bindgen` lays it out for
            # `webapp/src/wasm`.
            wasm = rustPlatform.buildRustPackage {
              pname = "pipeline-explorer-wasm";
              inherit version;
              src = rustSrc;
              cargoLock.lockFile = ../../Cargo.lock;
              postPatch = linkSubmodules;
              nativeBuildInputs = [ pkgs.wasm-bindgen-cli_0_2_114 ];

              buildPhase = ''
                runHook preBuild
                cargo build --release --lib -p pipeline-explorer --target=${buildTarget}
                runHook postBuild
              '';
              installPhase = ''
                runHook preInstall
                wasm-bindgen target/${buildTarget}/release/pipeline_explorer.wasm \
                  --out-dir $out --target web
                runHook postInstall
              '';
              doCheck = false;
            };

            # The built webapp: the static site, and what the desktop app
            # embeds. Portable, so the release workflow takes it from here.
            webapp = pkgs.buildNpmPackage {
              pname = "pipeline-explorer-webapp";
              inherit version;
              src = ./webapp;
              nodejs = pkgs.nodejs_22;
              npmDeps = pkgs.importNpmLock { npmRoot = ./webapp; };
              npmConfigHook = pkgs.importNpmLock.npmConfigHook;

              preBuild = ''
                cp --no-preserve=mode ${wasm}/* src/wasm/
              '';
              installPhase = ''
                runHook preInstall
                cp -r dist $out
                runHook postInstall
              '';
            };

            # The desktop app, simulating natively with Cranelift.
            app = rustPlatform.buildRustPackage {
              pname = "pipeline-explorer";
              inherit version;
              src = rustSrc;
              # `src-tauri` is a workspace of its own, with its own lock file.
              cargoRoot = "tools/pipeline-explorer/src-tauri";
              buildAndTestSubdir = "tools/pipeline-explorer/src-tauri";
              cargoLock.lockFile = ./src-tauri/Cargo.lock;
              buildFeatures = [ "custom-protocol" ];

              postPatch = linkSubmodules + ''
                # `tauri.conf.json`'s `frontendDist`, embedded at compile time.
                mkdir -p tools/pipeline-explorer/webapp
                cp -r ${webapp} tools/pipeline-explorer/webapp/dist
              '';

              nativeBuildInputs = with pkgs; [
                pkg-config
                # Puts the gsettings schemas and gio modules on the app's
                # path, which the dev shell's variables do for `cargo run`.
                wrapGAppsHook3
              ];
              buildInputs = with pkgs; [
                openssl
                glib-networking
                webkitgtk_4_1
                gtk3
                libsoup_3
              ];
              doCheck = false;

              meta = {
                description = "Pipeline Explorer, a viewer for RISC-V core pipelines";
                mainProgram = "pipeline-explorer-app";
                platforms = lib.platforms.linux;
              };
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
                cargo-tauri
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
            packages = {
              inherit wasm webapp;
              default = app;
            };
          };
      }
    );
}
