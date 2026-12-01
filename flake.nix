{
  description = "karst — Doris 4.x + Gravitino Iceberg SQL compiler and state-aware transformation engine";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-utils.url = "github:numtide/flake-utils";
  };

  outputs = { self, nixpkgs, flake-utils }:
    flake-utils.lib.eachDefaultSystem (system:
      let
        pkgs = import nixpkgs { inherit system; };
      in
      {
        devShells.default = pkgs.mkShell {
          buildInputs = with pkgs; [
            rustc
            cargo
            rustfmt
            clippy
            rust-analyzer
            lefthook
            pkg-config
            openssl
            sqlite
          ];

          shellHook = ''
            echo "karst development shell"
            echo "  Rust:  $(rustc --version)"
            echo "  Cargo: $(cargo --version)"
            lefthook install >/dev/null 2>&1 || true
          '';
        };
      });
}
