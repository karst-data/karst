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
        packages = {
          default = pkgs.rustPlatform.buildRustPackage {
            pname = "karst";
            version = "0.4.10";
            src = ./.;
            cargoLock.lockFile = ./Cargo.lock;
            cargoBuildFlags = [ "-p" "karst-cli" ];
            nativeBuildInputs = [ pkgs.pkg-config ];
            buildInputs = [ pkgs.sqlite ];
            doCheck = false;
          };
          karst = self.packages.${system}.default;
        };

        apps.default = flake-utils.lib.mkApp {
          drv = self.packages.${system}.default;
          name = "karst";
        };

        devShells.default = pkgs.mkShell {
          buildInputs = with pkgs; [
            rustc
            cargo
            rustfmt
            clippy
            rust-analyzer
            lld
            lefthook
            pkg-config
            openssl
            sqlite
          ];

          shellHook = ''
            export PATH="$PWD/target/release:$PWD/target/debug:$PATH"
            echo "karst development shell"
            echo "  Rust:  $(rustc --version)"
            echo "  Cargo: $(cargo --version)"
            lefthook install >/dev/null 2>&1 || true
          '';
        };
      });
}
