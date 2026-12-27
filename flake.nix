{
  description = "Fantasma: portable fantacalcio leagues";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-utils.url = "github:numtide/flake-utils";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    crane.url = "github:ipetkov/crane";
  };

  outputs = { nixpkgs, flake-utils, rust-overlay, crane, ... }:
    flake-utils.lib.eachDefaultSystem (system:
      let
        pkgs = import nixpkgs {
          inherit system;
          overlays = [ rust-overlay.overlays.default ];
        };
        lib = pkgs.lib;
        rust = pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml;

        musl = pkgs.pkgsStatic;
        target = musl.stdenv.hostPlatform.rust.rustcTarget;
        craneLib = (crane.mkLib pkgs).overrideToolchain
          (p: rust.override { targets = [ target ]; });
        src = lib.cleanSourceWith {
          src = ./.;
          filter = path: type:
            path != toString ./sdk
            && path != toString ./example
            && path != toString ./docs
            && (craneLib.filterCargoSources path type
              || lib.hasSuffix ".sql" path
              || lib.hasSuffix ".json" path
              || lib.hasSuffix ".js" path);
        };
        common = {
          inherit src;
          pname = "fantasma";
          version = (lib.importTOML ./Cargo.toml).workspace.package.version;
          strictDeps = true;
          doCheck = false;
          SQLX_OFFLINE = "true";
          CARGO_BUILD_TARGET = target;
          CARGO_BUILD_RUSTFLAGS = "-C target-feature=+crt-static -C link-arg=-Wl,-z,pack-relative-relocs";
          "CC_${builtins.replaceStrings [ "-" ] [ "_" ] target}" = "${musl.stdenv.cc}/bin/${musl.stdenv.cc.targetPrefix}cc";
          "CARGO_TARGET_${lib.toUpper (builtins.replaceStrings [ "-" ] [ "_" ] target)}_LINKER" = "${musl.stdenv.cc}/bin/${musl.stdenv.cc.targetPrefix}cc";
        };
        fantasma = craneLib.buildPackage (common // {
          cargoExtraArgs = "--locked -p fantasma";
          cargoArtifacts = craneLib.buildDepsOnly common;
          # Embeds the crate list, so the SBOM is read from the binary that ships.
          nativeBuildInputs = [ pkgs.cargo-auditable ];
          cargoBuildCommand = "cargo auditable build --profile release";
        });
        image = pkgs.dockerTools.buildLayeredImage {
          name = "fantasma";
          tag = "latest";
          contents = [ fantasma pkgs.cacert ];
          config = {
            Entrypoint = [ "/bin/fantasma" ];
            Cmd = [ "serve" ];
            User = "65534:65534";
            ExposedPorts."8080/tcp" = { };
          };
        };
      in
      {
        packages = lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
          inherit fantasma image;
          default = fantasma;
        };

        devShells.default = pkgs.mkShell {
          packages = with pkgs; [
            rust
            just
            cargo-nextest
            cargo-llvm-cov
            cargo-deny
            cargo-machete
            cargo-codspeed
            sqlx-cli
            postgresql_18
            openssl
            typos
            shellcheck
            gitleaks
            actionlint
            zizmor
            oha
            release-plz
            skopeo
            syft
            jq
            mdbook
            lychee
            opentofu
            dnsutils
            curl
          ];
          env.RUST_BACKTRACE = "1";
        };

        devShells.example = pkgs.mkShell {
          packages = with pkgs; [
            jq
            openapi-generator-cli
            nodejs
            typescript
            postgresql_18
            openssl
            curl
            mailpit
          ];
          env.CHROME = "${pkgs.playwright-driver.components.chromium-headless-shell}/chrome-headless-shell-linux64/chrome-headless-shell";
        };

        devShells.deploy = pkgs.mkShell {
          packages = with pkgs; [
            just
            jq
            curl
            openssl
            openssh
            skopeo
            postgresql_18
            oha
            mailpit
            haproxy
            distribution
            age
            versitygw
            awscli2
            qemu_kvm
            xorriso
            passt
            iproute2
          ];
        };

        devShells.sdk = pkgs.mkShell {
          packages = with pkgs; [
            just
            jq
            openapi-generator-cli
            swift
            swiftpm
            nodejs
            typescript
            jdk_headless
            gradle
            gnupg
            curl
            zip
          ];
          # The oldest Node the TypeScript SDK says it runs on.
          env.OLDEST_NODE = lib.getExe pkgs.nodejs-slim_22;
          # The oldest Java the Kotlin SDK says it runs on.
          env.OLDEST_JAVA = lib.getExe' pkgs.jre8_headless "java";
        };
      });
}
