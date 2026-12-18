{
  description = "menderctl — CLI Rust pour l'API Mender";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.05";

  outputs =
    { nixpkgs, ... }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "x86_64-darwin"
        "aarch64-darwin"
      ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
    in
    {
      packages = forAllSystems (
        pkgs:
        let
          menderctl = pkgs.rustPlatform.buildRustPackage {
            pname = "menderctl";
            version = "0.1.2";

            # Flake git : seuls les fichiers suivis par git sont copiés dans
            # le store (Cargo.toml, Cargo.lock, src/…).
            src = ./.;

            cargoLock.lockFile = ./Cargo.lock;

            # native-tls (reqwest, tokio-tungstenite) compile contre OpenSSL.
            buildInputs = [ pkgs.openssl ];
            nativeBuildInputs = [ pkgs.pkg-config ];

            # `cargo test` tourne pendant le checkPhase (28 tests unitaires).
            # Les désactiver ici si l'un d'eux dépend d'un état local :
            # doCheck = false;
            nativeInstallCheckInputs = [ pkgs.versionCheckHook ];
            doInstallCheck = true;
            versionCheckProgramArg = "--version";

            meta = {
              description = "A native, user-friendly Rust CLI for the Mender management APIs";
              homepage = "https://github.com/YohanCamim/menderctl";
              license = pkgs.lib.licenses.asl20;
              mainProgram = "menderctl";
            };
          };
        in
        {
          inherit menderctl;
          default = menderctl;
        }
      );

      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          packages = with pkgs; [
            cargo
            rustc
            rustfmt
            clippy
            openssl
            pkg-config
          ];
        };
      });
    };
}
