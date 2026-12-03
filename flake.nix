{
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-utils.url = "github:numtide/flake-utils";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    git-hooks = {
      url = "github:cachix/git-hooks.nix";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      nixpkgs,
      flake-utils,
      git-hooks,
      rust-overlay,
      ...
    }:
    flake-utils.lib.eachDefaultSystem (
      system:
      let
        overlays = [ (import rust-overlay) ];
        pkgs = import nixpkgs { inherit system overlays; };
        rustToolchain =
          version: extensions:
          pkgs.rust-bin.stable.${version}.minimal.override {
            inherit extensions;
            targets = [
              "wasm32-unknown-unknown"
              "wasm32-wasip2"
            ];
          };
        toolchain = rustToolchain "1.98.1" [
          "clippy"
          "rust-analyzer"
          "rust-src"
          "rustfmt"
        ];
        minimumRustVersion =
          (builtins.fromTOML (builtins.readFile ./Cargo.toml)).workspace.package.rust-version;
        minimumToolchain = rustToolchain (pkgs.lib.versions.pad 3 minimumRustVersion) [ ];
        nodeTypes = pkgs.fetchzip {
          url = "https://registry.npmjs.org/@types/node/-/node-24.19.1.tgz";
          hash = "sha256-E93EuH2zDUf92WfYtJ4Zjr+FaWbvtmngSBNUsskK0Gc=";
        };
        typescriptDependencies = pkgs.linkFarm "typescript-dependencies" [
          {
            name = "@types/node";
            path = nodeTypes;
          }
          {
            name = "playwright-core";
            path = pkgs.playwright-driver;
          }
        ];
        typescriptCheck = pkgs.writeShellApplication {
          name = "typescript-check";
          runtimeInputs = [ pkgs.typescript ];
          text = ''
            rm -f .typescript
            ln -s ${typescriptDependencies} .typescript
            tsc --noEmit
          '';
        };
        cargoHook =
          {
            name,
            text,
            runtimeInputs ? [ ],
            stages ? [ "pre-commit" ],
          }:
          {
            enable = true;
            entry = "${
              pkgs.writeShellApplication {
                inherit name text;
                runtimeInputs = [
                  toolchain
                  pkgs.wasm-tools
                ]
                ++ runtimeInputs;
              }
            }/bin/${name}";
            files = "(^|/)(Cargo\\.(toml|lock)|.*\\.rs)$";
            pass_filenames = false;
            inherit stages;
          };
        offlineHooks = {
          biome = {
            enable = true;
            files = "^(scripts/|crates/[^/]+/js/|(?:biome|tsconfig)\\.json$)";
          };
          nixfmt.enable = true;
          check-toml.enable = true;
          end-of-file-fixer.enable = true;
          trim-trailing-whitespace.enable = true;
        };
        cargoHooks = {
          rustfmt = cargoHook {
            name = "rustfmt-hook";
            text = "cargo fmt --all -- --check";
          };
          clippy = cargoHook {
            name = "clippy-hook";
            text = ''
              cargo clippy --workspace --all-targets --locked -- -D warnings
              cargo check -p wasm-junction-core --target wasm32-unknown-unknown --locked
              cargo check -p wasm-junction --target wasm32-unknown-unknown --locked
              cargo check -p wasm-junction --test bindgen_calls --test bindgen_handles --test bindgen_resources --test bindgen_streams --test bindgen_with --target wasm32-unknown-unknown --no-default-features --locked
              cargo clippy -p wasm-junction-wasmtime --no-default-features --locked -- -D warnings
              cargo clippy -p wasm-junction --no-default-features --features wasmtime --locked -- -D warnings
              cargo clippy -p wasm-junction --no-default-features --features wasmtime,wasi-p3 --locked -- -D warnings
              cargo clippy -p wasm-junction --no-default-features --features wasmtime,wasi-http --locked -- -D warnings
            '';
          };
          cargo-deny = cargoHook {
            name = "cargo-deny-hook";
            runtimeInputs = [ pkgs.cargo-deny ];
            text = "cargo deny check bans licenses sources";
          };
          # New advisories appear without any change here, so this runs on every push.
          cargo-deny-advisories =
            cargoHook {
              name = "cargo-deny-advisories-hook";
              runtimeInputs = [ pkgs.cargo-deny ];
              text = "cargo deny check advisories";
              stages = [ "pre-push" ];
            }
            // {
              always_run = true;
            };
          cargo-nextest = cargoHook {
            name = "cargo-nextest-hook";
            runtimeInputs = [ pkgs.cargo-nextest ];
            text = ''
              cargo nextest run --workspace --locked --no-tests fail
              cargo nextest run -p wasm-junction --no-default-features --locked
              cargo nextest run -p wasm-junction-wasmtime --no-default-features --locked
              cargo nextest run -p wasm-junction --no-default-features --features wasmtime --locked
              cargo nextest run -p wasm-junction-wasmtime --features wasi-p3 --locked
              cargo nextest run -p wasm-junction --no-default-features --features wasmtime,wasi-p3 --locked
              cargo nextest run -p wasm-junction-wasmtime --features wasi-http --locked
              cargo nextest run -p wasm-junction --no-default-features --features wasmtime,wasi-http --locked
              cargo nextest run -p wasm-junction-wasmtime --features wasi-http,wasi-p3 --locked
              cargo nextest run -p wasm-junction --no-default-features --features wasmtime,wasi-http,wasi-p3 --locked
            '';
            stages = [ "pre-push" ];
          };
          browser-tests = cargoHook {
            name = "browser-tests-hook";
            runtimeInputs = [
              pkgs.nodejs_24
              pkgs.playwright-driver
              pkgs.wasm-bindgen-cli
            ];
            text = ''
              scripts/browser-test all -- --workspace-tests
            '';
            stages = [ "pre-push" ];
          };
          doctests = cargoHook {
            name = "doctests-hook";
            text = "cargo test --doc --workspace --locked";
            stages = [ "pre-push" ];
          };
          docs = cargoHook {
            name = "docs-hook";
            text = ''
              RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --locked
            '';
            stages = [ "pre-push" ];
          };
          feature-combinations = cargoHook {
            name = "feature-combinations-hook";
            text = ''
              check() {
                cargo clippy --locked --all-targets "$@" -- -D warnings
                RUSTDOCFLAGS="-D warnings" cargo doc --locked --no-deps "$@"
              }
              check_browser() {
                cargo clippy --locked --target wasm32-unknown-unknown "$@" -- -D warnings
                RUSTDOCFLAGS="-D warnings" cargo doc --locked --no-deps --target wasm32-unknown-unknown "$@"
              }
              check -p wasm-junction-core
              check_browser -p wasm-junction-core
              check -p wasm-junction-macros
              check -p wasm-junction-wasmtime
              check -p wasm-junction-wasmtime --all-features
              check -p wasm-junction-wasmtime --no-default-features
              for features in parallel-compilation wasi wasi-p3 wasi-http wasi-http,wasi-p3; do
                check -p wasm-junction-wasmtime --no-default-features --features "$features"
              done
              check -p wasm-junction-jco
              check_browser -p wasm-junction-jco
              check -p wasm-junction
              check -p wasm-junction --all-features
              check -p wasm-junction --no-default-features
              for features in wasmtime wasmtime,wasi wasmtime,wasi-p3 wasmtime,wasi-http wasmtime,jco,wasi; do
                check -p wasm-junction --no-default-features --features "$features"
              done
              check_browser -p wasm-junction
              check_browser -p wasm-junction --all-features
              check_browser -p wasm-junction --no-default-features
              check_browser -p wasm-junction --no-default-features --features jco
            '';
            stages = [ "pre-push" ];
          };
          packaging = cargoHook {
            name = "packaging-hook";
            text = ''
              # Verification builds each crate against the others from a temporary registry at a
              # fixed version, and Cargo never re-extracts or rebuilds a registry crate it already
              # has at that version. Our crates' extracted sources and builds are cleared so they
              # always match what is packaged; these crates are not on crates.io.
              export CARGO_TARGET_DIR=target/packaging
              rm -rf "''${CARGO_HOME:-$HOME/.cargo}"/registry/src/*/wasm-junction*
              rm -rf "$CARGO_TARGET_DIR"/debug/.fingerprint/wasm-junction-* "$CARGO_TARGET_DIR"/debug/deps/*wasm_junction*
              crates="wasm-junction-core wasm-junction-macros wasm-junction-wasmtime wasm-junction-jco wasm-junction"
              set --
              for crate in $crates; do
                set -- "$@" -p "$crate"
              done
              cargo package --locked --allow-dirty "$@"

              # cargo package builds natively, so the browser code is built from the packages here.
              target_dir=$(cargo metadata --format-version 1 --no-deps | sed 's/.*"target_directory":"\([^"]*\)".*/\1/')
              version=$(cargo pkgid -p wasm-junction | sed 's/.*[#@]//')
              overlay=$(mktemp -d)
              trap 'rm -rf "$overlay"' EXIT
              printf '[workspace]\nresolver = "3"\nmembers = ["wasm-junction-jco", "wasm-junction"]\n[patch.crates-io]\n' > "$overlay/Cargo.toml"
              for crate in $crates; do
                mkdir "$overlay/$crate"
                tar -xzf "$target_dir/package/$crate-$version.crate" -C "$overlay/$crate" --strip-components=1
                printf '%s = { path = "%s" }\n' "$crate" "$crate" >> "$overlay/Cargo.toml"
              done
              cp Cargo.lock "$overlay/"
              cargo check --manifest-path "$overlay/Cargo.toml" --target-dir "$target_dir" \
                --target wasm32-unknown-unknown -p wasm-junction-jco -p wasm-junction
            '';
            stages = [ "pre-push" ];
          };
        };
        regalLint = pkgs.writeShellApplication {
          name = "regal-lint";
          runtimeInputs = [ pkgs.regal ];
          text = ''
            REGAL_DISABLE_VERSION_CHECK=true regal lint examples/assistant
          '';
        };
        toolingHooks = {
          regal = {
            enable = true;
            entry = "${regalLint}/bin/regal-lint";
            files = "^examples/assistant/.*\\.rego$";
            pass_filenames = false;
          };
          typescript = {
            enable = true;
            entry = "${typescriptCheck}/bin/typescript-check";
            files = "(^|/)(scripts|crates)/.*\\.[cm]?[jt]sx?$|^(flake\\.nix|tsconfig\\.json)$";
            pass_filenames = false;
          };
        };
        gitHooks = git-hooks.lib.${system}.run {
          src = ./.;
          hooks = offlineHooks // toolingHooks // cargoHooks;
        };
      in
      {
        checks.pre-commit = git-hooks.lib.${system}.run {
          src = ./.;
          hooks = offlineHooks;
        };

        devShells = rec {
          default = pkgs.mkShell ({
            packages = [
              toolchain
              pkgs.wasm-tools
              pkgs.cargo-nextest
              pkgs.cargo-deny
              pkgs.git-absorb
              pkgs.libiconv
              pkgs.nodejs_24
              pkgs.playwright-driver
              pkgs.wasm-bindgen-cli
              pkgs.regal
              typescriptCheck
            ]
            ++ gitHooks.enabledPackages;
            PLAYWRIGHT_NODE_PATH = "${pkgs.playwright-driver}";
            REGAL_DISABLE_VERSION_CHECK = "true";
            inherit (gitHooks) shellHook;
          });
          # NixOS can't run the generic Linux browsers Playwright downloads.
          nixos = default.overrideAttrs {
            PLAYWRIGHT_BROWSERS_PATH = "${pkgs.playwright-driver.browsers}";
          };
          msrv = pkgs.mkShell {
            packages = [
              minimumToolchain
              pkgs.wasm-tools
            ];
          };
        };
      }
    );
}
