{
  description = "cnvg: lean wrapper in front of MOTIS, with an optional Google fallback";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";

  outputs = { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" ];
      forAll = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
    in
    {
      packages = forAll (pkgs: rec {
        cnvg = pkgs.rustPlatform.buildRustPackage {
          pname = "cnvg";
          version = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).package.version;
          src = builtins.path { path = ./.; name = "cnvg-source"; };
          cargoLock.lockFile = ./Cargo.lock;
          # zstd-sys links the system libzstd under nixpkgs.
          nativeBuildInputs = [ pkgs.pkg-config ];
          buildInputs = [ pkgs.zstd ];
          # The live MOTIS test skips itself without CNVG_LIVE_MOTIS; the rest needs only loopback.
          doCheck = true;
          meta = {
            description = "Lean wrapper in front of MOTIS: address search and routing with an optional Google fallback";
            license = "LGPL-3.0-only WITH LGPL-3.0-linking-exception";
            mainProgram = "cnvg";
          };
        };
        default = cnvg;
      });
    };
}
