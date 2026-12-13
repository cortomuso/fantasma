{
  description = "Fantasma: portable fantacalcio leagues";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-utils.url = "github:numtide/flake-utils";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = { nixpkgs, flake-utils, rust-overlay, ... }:
    flake-utils.lib.eachDefaultSystem (system:
      let
        pkgs = import nixpkgs {
          inherit system;
          overlays = [ rust-overlay.overlays.default ];
        };
        rust = pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml;
      in
      {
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
            typos
            gitleaks
            actionlint
            zizmor
            oha
          ];
          env.RUST_BACKTRACE = "1";
        };
      });
}
