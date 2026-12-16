{
  description = "Rostra";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.05";
    nixpkgs-agent-browser.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-utils.url = "github:numtide/flake-utils";
    # Flakebox's Fenix pin still ships Rust 1.98.1.
    fenix = {
      url = "github:nix-community/fenix?rev=609e13405ef28bce28bde1715bed15f6585e8ef5";
      inputs.nixpkgs.follows = "flakebox/nixpkgs";
    };
    flakebox = {
      url = "github:rustshop/flakebox?rev=e636b157992d950f0a07b2feed787d9ae9f5ee9a";
      inputs.fenix.follows = "fenix";
    };

    bundlers = {
      url = "github:NixOS/bundlers";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      nixpkgs-agent-browser,
      flake-utils,
      flakebox,
      bundlers,
      ...
    }:
    {
      bundlers = bundlers.bundlers;
    }
    // flake-utils.lib.eachDefaultSystem (
      system:
      let
        pkgs = nixpkgs.legacyPackages.${system};
        agentBrowser = nixpkgs-agent-browser.legacyPackages.${system}.agent-browser;
        projectName = "rostra";

        flakeboxLib =
          (flakebox.lib.mkLib pkgs {
            config = {
              github.ci.buildOutputs = [ ".#ci.${projectName}" ];
              just.importPaths = [ "justfile.rostra.just" ];
              just.rules.watch.enable = false;
              linker.mold.enable = true;
              linker.wild.enable = false;
              toolchain.channel = "stable";
              rust.rustfmt.enable = false;
            };
          }).overrideScope
            (
              _final: prev: {
                fenix = import ./nix/checked-fenix.nix {
                  inherit (prev) fenix;
                  inherit (pkgs) lib;
                  inherit (pkgs.stdenv.hostPlatform) isLinux;
                  inherit system;
                };
              }
            );

        toolchainArgs = {
          # extraRustFlags = "-Z threads=0";
        };

        stdToolchains = (flakeboxLib.mkStdToolchains (toolchainArgs // { }));

        wasmToolchainArgs = toolchainArgs // {
          targets = pkgs.lib.getAttrs [ "default" "wasm32-unknown" ] (flakeboxLib.mkStdTargets { });
        };

        toolchainAll = flakeboxLib.mkFenixToolchain wasmToolchainArgs;
        wasmToolchain = flakeboxLib.mkFenixToolchain (
          wasmToolchainArgs
          // {
            components = [
              "cargo"
              "rustc"
            ];
          }
        );

        buildPaths = [
          "Cargo.toml"
          "Cargo.lock"
          "crates"
        ];

        buildSrc = flakeboxLib.source.fromPaths {
          root = ./.;
          paths = buildPaths;
        };

        browserIdentityWasm = wasmToolchain.craneLib.buildPackage {
          pname = "rostra-browser-identity-wasm";
          src = buildSrc;
          cargoExtraArgs = "--package rostra-browser-identity --target wasm32-unknown-unknown";
          doCheck = false;
          installPhaseCommand = ''
            mkdir -p $out
            cp target/wasm32-unknown-unknown/$CARGO_PROFILE/rostra_browser_identity.wasm $out/identity.wasm
          '';
        };

        multiBuild =
          (flakeboxLib.craneMultiBuild {
            toolchains = stdToolchains;
          })
            (
              craneLib':
              let
                craneLib = (
                  craneLib'.overrideArgs {
                    pname = projectName;
                    src = buildSrc;
                    nativeBuildInputs = [ ];
                    env.RUSTDOCFLAGS = "-D warnings";
                    env.ROSTRA_BROWSER_IDENTITY_WASM = "${browserIdentityWasm}/identity.wasm";
                  }
                );
              in
              rec {
                webUiJavascript =
                  pkgs.runCommand "rostra-web-ui-javascript-tests"
                    {
                      nativeBuildInputs = [ pkgs.nodejs ];
                    }
                    ''
                      ROSTRA_ALPINE_AJAX_BUNDLE=${buildSrc}/crates/rostra-web-ui/assets/libs/alpine-ajax@0.12.6.js \
                        ROSTRA_LINK_ROUTE_SOURCE=${buildSrc}/crates/rostra-web-ui/src/routes/link.rs \
                        node --test ${./crates/rostra-web-ui/tests/alpine-ajax.js}
                      ROSTRA_APP_JS=${buildSrc}/crates/rostra-web-ui/assets/app.js \
                        node --test ${./crates/rostra-web-ui/tests/shoutbox-keyboard.js}
                      ROSTRA_APP_JS=${buildSrc}/crates/rostra-web-ui/assets/app.js \
                        node --test ${./crates/rostra-web-ui/tests/media-picker.js}
                      ROSTRA_APP_JS=${buildSrc}/crates/rostra-web-ui/assets/app.js \
                        node --test ${./crates/rostra-web-ui/tests/post-navigation.js}
                      ROSTRA_APP_JS=${buildSrc}/crates/rostra-web-ui/assets/app.js \
                        node --test ${./crates/rostra-web-ui/tests/keyboard-dismissal.js}
                      ROSTRA_APP_JS=${buildSrc}/crates/rostra-web-ui/assets/app.js \
                        node --test ${./crates/rostra-web-ui/tests/messages.js}
                      ROSTRA_BROWSER_IDENTITY_WASM=${browserIdentityWasm}/identity.wasm \
                        ROSTRA_BROWSER_IDENTITY_JS=${buildSrc}/crates/rostra-web-ui/assets/browser-identity.js \
                        ROSTRA_BROWSER_MEDIA_VECTOR=${buildSrc}/crates/rostra-browser-identity/tests/fixtures/media-signature.json \
                        node --test ${./crates/rostra-web-ui/tests/browser-identity.js}
                      touch $out
                    '';

                inherit browserIdentityWasm;

                workspaceDeps = craneLib.buildWorkspaceDepsOnly { };

                workspace = craneLib.buildWorkspace {
                  cargoArtifacts = workspaceDeps;
                };

                rostraCoreFeatures = craneLib.mkCargoDerivation {
                  pname = "rostra-core-features";
                  cargoArtifacts = workspaceDeps;
                  doInstallCargoArtifacts = false;
                  installArtifacts = false;
                  buildPhaseCargoCommand = ''
                    for combo in \
                      "--no-default-features" \
                      "--no-default-features --features raster-avatar" \
                      "--no-default-features --features avatar-display" \
                      "--no-default-features --features bincode" \
                      "--no-default-features --features ed25519-dalek" \
                      "--no-default-features --features serde" \
                      "--no-default-features --features browser-signing" \
                      "--no-default-features --features ed25519-dalek,bincode" \
                      "--no-default-features --features ed25519-dalek,serde" \
                      "--no-default-features --features serde,bincode" \
                      "--no-default-features --features ed25519-dalek,serde,bincode" \
                      "--all-features" \
                    ; do
                      >&2 echo "Checking rostra-core $combo ..."
                      cargo check --locked --profile $CARGO_PROFILE --package rostra-core $combo
                    done
                    cargo test --locked --profile $CARGO_PROFILE --package rostra-core --features raster-avatar avatar::
                    cargo test --locked --profile $CARGO_PROFILE --package rostra-core --features raster-avatar static_media::
                    cargo test --locked --profile $CARGO_PROFILE --package rostra-core --features avatar-display avatar_display::
                    cargo clippy --locked --profile $CARGO_PROFILE --package rostra-core --features avatar-display --lib --tests -- -D warnings
                    cargo test --locked --profile $CARGO_PROFILE --package rostra-client-db --features native-media native_media::
                    cargo test --locked --profile $CARGO_PROFILE --package rostra-client-db --features native-media-jpeg native_media::
                    cargo test --locked --profile $CARGO_PROFILE --package rostra-jpeg-validate
                    cargo clippy --locked --profile $CARGO_PROFILE --package rostra-jpeg-validate --all-targets -- -D warnings
                    cargo clippy --locked --profile $CARGO_PROFILE --package rostra-client-db --features native-media-jpeg --all-targets -- -D warnings
                    cargo test --locked --profile $CARGO_PROFILE --package rostra-client-db --features native-media media_request_tests::
                    cargo test --locked --profile $CARGO_PROFILE --package rostra-client --features native-media media_request_tests::
                    cargo clippy --locked --profile $CARGO_PROFILE --package rostra-client --features native-media --all-targets -- -D warnings
                    cargo clippy --locked --profile $CARGO_PROFILE --package rostra-client-db --features native-media --all-targets -- -D warnings
                  '';
                };

                tests = craneLib.cargoNextest {
                  cargoArtifacts = workspace;
                  doInstallCargoArtifacts = false;
                  cargoNextestExtraArgs = "--locked --workspace --show-progress none";
                };

                clippy = craneLib.cargoClippy {
                  # must be deps, otherwise it will not rebuild
                  # anything and thus not detect anything
                  cargoArtifacts = workspaceDeps;
                  doInstallCargoArtifacts = false;
                  env.CARGO_BUILD_WARNINGS = "deny";
                  cargoClippyExtraArgs = "-- -D warnings";
                };

                rostraDeps = craneLib.buildDepsOnly { };
                rostra = craneLib.buildPackage {
                  meta.mainProgram = "rostra";
                  cargoArtifacts = rostraDeps;

                  preBuild = ''
                    export ROSTRA_SHARE_DIR=$out/share
                  '';
                };
              }
            );

        rostra-web-ui = pkgs.writeShellScriptBin "rostra-web-ui" ''
          ${multiBuild.rostra}/bin/rostra web-ui "$@"
        '';

        rostra-web-ui-tor = pkgs.writeShellScriptBin "rostra-web-ui-tor" ''
          ${rostra-tor}/bin/rostra-tor web-ui "$@"
        '';

        rostra-tor = pkgs.writeShellScriptBin "rostra-tor" ''
          set -e

          # Create temporary directory for Unix socket
          rostra_tmpdir=$(mktemp --tmpdir --directory rostra-ui-XXXX)
          export ROSTRA_LISTEN="''${rostra_tmpdir}/ui.sock"

          # Separate cleanup functions
          cleanup_tempdir() { rm -rf "''${rostra_tmpdir}" 2>/dev/null || true; }
          trap cleanup_tempdir EXIT


          # Start rostra web-ui with oniux (Tor proxy) in background
          ${pkgs.oniux}/bin/oniux ${multiBuild.rostra}/bin/rostra "$@" &
          rostra_pid=$!

          cleanup_rostra() { kill -9 "$rostra_pid" 2>/dev/null || true; }
          trap cleanup_rostra EXIT

          # Wait for Unix socket to be created
          timeout=30
          while [ $timeout -gt 0 ] && [ ! -S "''${ROSTRA_LISTEN}" ]; do
            sleep 0.1
            timeout=$((timeout - 1))
          done

          if [ ! -S "''${ROSTRA_LISTEN}" ]; then
            echo "Error: Unix socket was not created within timeout"
            exit 1
          fi

          # Find an available TCP port (starting from 3378)
          tcp_port=3378
          while ${pkgs.netcat}/bin/nc -z localhost $tcp_port 2>/dev/null; do
            tcp_port=$((tcp_port + 1))
          done

          echo "Forwarding TCP port $tcp_port to Unix socket"

          # Start socat to forward TCP to Unix socket
          ${pkgs.socat}/bin/socat TCP-LISTEN:$tcp_port,reuseaddr,fork UNIX-CONNECT:"''${ROSTRA_LISTEN}" &
          socat_pid=$!

          cleanup_socat() { kill -9 "$socat_pid" 2>/dev/null || true; }
          trap cleanup_socat EXIT

          # Give socat a moment to start
          sleep .1

          ${pkgs.xdg-utils}/bin/xdg-open "http://127.0.0.1:$tcp_port" || {
            echo "Failed to open browser. Please navigate to http://127.0.0.1:$tcp_port manually"
          }

          wait $rostra_pid
        '';
      in
      {
        packages = {
          inherit rostra-web-ui rostra-tor rostra-web-ui-tor;
          default = rostra-web-ui;
          rostra = multiBuild.rostra;
        };

        legacyPackages = multiBuild;

        devShells = flakeboxLib.mkShells {
          toolchain = toolchainAll;
          packages = with pkgs; [
            agentBrowser
            chromium
            flock
            jq
            systemfd
            cargo-mutants
          ];
        };
      }
    );
}
