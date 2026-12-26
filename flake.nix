{
  description = "Mimir: a keyboard-first multiplexer and build factory for coding agents (TUI).";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-utils.url = "github:numtide/flake-utils";
    crane.url = "github:ipetkov/crane";
  };

  outputs = { self, nixpkgs, flake-utils, crane, ... }:
    flake-utils.lib.eachDefaultSystem (system:
      let
        pkgs = import nixpkgs { inherit system; };

        # CLIs the daemon shells out to (worktrees, diffs, PRs, plan limits). Appended
        # (--suffix) so user-installed ones on PATH win.
        runtimeBinPath = pkgs.lib.makeBinPath [ pkgs.git pkgs.gh pkgs.curl ];

        craneLib = crane.mkLib pkgs;

        # Only what cargo needs, so edits elsewhere don't invalidate the build.
        src = pkgs.lib.fileset.toSource {
          root = ./.;
          fileset = pkgs.lib.fileset.unions [
            ./Cargo.toml
            ./Cargo.lock
            ./src
            ./crates
          ];
        };

        commonArgs = {
          inherit src;
          pname = "mimir";
          version = "0.1.0";
          strictDeps = true;
        };

        # Dependencies are built once in their own derivation and only rebuilt
        # when Cargo.lock changes.
        cargoArtifacts = craneLib.buildDepsOnly commonArgs;

        mimir = craneLib.buildPackage (commonArgs // {
          inherit cargoArtifacts;

          nativeBuildInputs = [ pkgs.makeWrapper ];

          # The daemon tests spawn PTYs and git repos, which the build sandbox doesn't allow.
          doCheck = false;

          postFixup = ''
            wrapProgram $out/bin/mimir --suffix PATH : "${runtimeBinPath}"
          '';

          meta = with pkgs.lib; {
            description = "Keyboard-first multiplexer and build factory for coding agents";
            license = licenses.mit;
            platforms = platforms.linux;
            mainProgram = "mimir";
          };
        });
      in
      {
        packages.default = mimir;
        packages.mimir = mimir;

        apps.default = {
          type = "app";
          program = "${mimir}/bin/mimir";
        };

        devShells.default = pkgs.mkShell {
          packages = [
            pkgs.cargo
            pkgs.rustc
            pkgs.clippy
            pkgs.rustfmt
            pkgs.gh
            pkgs.git
          ];
          RUST_SRC_PATH = "${pkgs.rustPlatform.rustLibSrc}";
        };
      });
}
