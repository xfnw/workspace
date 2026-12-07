# SPDX-FileCopyrightText: 2025 xfnw
# SPDX-License-Identifier: MIT

{
  inputs = {
    crane.url = "github:ipetkov/crane";
    flake-utils.url = "github:numtide/flake-utils";
    nixpkgs.url = "https://channels.nixos.org/nixpkgs-unstable/nixexprs.tar.zst";
  };

  outputs = { self, crane, flake-utils, nixpkgs }:
    flake-utils.lib.eachDefaultSystem (system:
      let
        pkgs = nixpkgs.legacyPackages.${system};
        inherit (pkgs.lib) attrValues concatLines fileset genAttrs map optionalString;
        crane' = (crane.mkLib pkgs).overrideScope (final: prev: {
          # simplified buildDepsOnly that allows artifacts
          buildDepsOnly = {
            pname,
            version,
            cargoExtraArgs ? "--locked",
            cargoBuildCommand ? "cargoWithProfile build",
            cargoCheckCommand ? "cargoWithProfile check",
            cargoCheckExtraArgs ? "--all-targets",
            cargoTestCommand ? "cargoWithProfile test",
            cargoTestExtraArgs ? "--no-run",
            ...
          }@args: let
            src = final.mkDummySrc args;
            dargs = args // { inherit src; };
            doCheck = args.doCheck or true;
          in final.mkCargoDerivation (args // {
            inherit src doCheck;
            pnameSuffix = "-deps";
            cargoArtifacts = args.cargoArtifacts or null;
            cargoVendorDir = args.cargoVendorDir or (final.vendorCargoDeps dargs);
            env = (args.env or { }) // { CRANE_BUILD_DEPS_ONLY = 1; };
            buildPhaseCargoCommand = ''
              ${optionalString doCheck "${cargoCheckCommand} ${cargoExtraArgs} ${cargoCheckExtraArgs}"}
              ${cargoBuildCommand} ${cargoExtraArgs}
            '';
            checkPhaseCargoCommand = ''
              ${cargoTestCommand} ${cargoExtraArgs} ${cargoTestExtraArgs}
            '';
            doInstallCargoArtifacts = true;
          });
        });
        src = ./.;
        common = {
          pname = "workspace";
          version = "0";
          inherit src;
          cargoVendorDir = crane'.vendorMultipleCargoDeps {
            cargoLockList = [
              ./Cargo.lock
              ./crates/vancouver/tests/data/violation/Cargo.lock
            ];
          };
          nativeBuildInputs = [ pkgs.pkgconf ];
          buildInputs = [ pkgs.aws-lc ];
          env.AWS_LC_SYS_USE_SYSTEM = true;
        };
        cargoArtifacts = crane'.buildDepsOnly common;
        commonFileSet = fileset.union ./Cargo.toml ./Cargo.lock;
        buildPackage = pname: deps: let
          inherit (crane'.crateNameFromCargoToml {
            src = "${src}/crates/${pname}";
          }) version;
          cargoExtraArgs = "--offline -p ${pname}";
          depsFileSet = fileset.unions ([
            commonFileSet
          ] ++ map (p: ./crates/${p}) deps);
          depsSrc = fileset.toSource {
            root = ./.;
            fileset = depsFileSet;
          };
          src = fileset.toSource {
            root = ./.;
            fileset = fileset.union depsFileSet ./crates/${pname};
          };
        in crane'.buildPackage (common // {
          inherit pname version src cargoExtraArgs;
          cargoArtifacts = crane'.buildDepsOnly (common // {
            inherit pname version src cargoExtraArgs cargoArtifacts;
            extraDummyScript = ''
              # mkDummySrc tries to eat workspace lints. put them back
              ln -sf ${depsSrc}/Cargo.toml $out/Cargo.toml

              ${concatLines (map (crate: ''
                rm -r $out/crates/${crate}
                ln -s ${depsSrc}/crates/${crate} $out/crates
              '') deps)}
            '';
            doCheck = false; # the workspace deps build checks deps already
          });
          doCheck = false; # tests are run as a flake check
        });
        members = {
          appendhttpd = buildPackage "appendhttpd" [ "append-kv" ];
          append-kv-tools = (buildPackage "append-kv-tools" [ "append-kv" ]).overrideAttrs { meta.mainProgram = "akv"; };
          gekker = buildPackage "gekker" [ "irc-connect" ];
          maw = buildPackage "maw" [ ];
          offerparty = buildPackage "offerparty" [ "foxerror" "irc-connect" ];
          vancouver = buildPackage "vancouver" [ "foxerror" ];
          vasm = buildPackage "vasm" [ "foxerror" ];
        };
      in {
        checks = {
          clippy = crane'.cargoClippy (common // {
            inherit cargoArtifacts;
            doInstallCargoArtifacts = false;
            cargoClippyExtraArgs = "--all-targets -- -D warnings";
          });
          doc = crane'.cargoDoc (common // {
            inherit cargoArtifacts;
            env.RUSTDOCFLAGS = "-D warnings";
          });
          test = crane'.cargoTest (common // {
            inherit cargoArtifacts;
            doInstallCargoArtifacts = false;
          });
          fmt = crane'.cargoFmt common;
          reuse = pkgs.runCommand "workspace-reuse" { } ''
            cd ${src}
            ${pkgs.reuse}/bin/reuse lint
            touch $out
          '';
        };

        packages = members // {
          default = crane'.buildPackage (common // {
            inherit cargoArtifacts;
            src = fileset.toSource {
              root = ./.;
              fileset = fileset.union commonFileSet ./crates;
            };
            cargoBuildExtraArgs = "--bins";
            doCheck = false; # tests are run as a flake check
          });
          doc = crane'.cargoDoc (common // {
            inherit cargoArtifacts;
            cargoDocExtraArgs = "";
          });
          coverage = crane'.mkCargoDerivation (common // {
            pnameSuffix = "-coverage";
            # we rebuild everything regardless
            cargoArtifacts = null;
            doInstallCargoArtifacts = false;
            buildPhaseCargoCommand = "cargo test";
            installPhaseCommand = ''
              ${pkgs.grcov}/bin/grcov "$TMPDIR/prof" \
                --llvm --llvm-path ${pkgs.rustc.llvm}/bin \
                --binary-path target/debug \
                -s . -t html -o $out
            '';
            env = (common.env or { }) // {
              # TODO: add --persist-doctests once stabilized,
              # so we can get doctest coverage too
              # https://github.com/rust-lang/rust/issues/56925
              RUSTFLAGS = "-Cinstrument-coverage";
              LLVM_PROFILE_FILE = "%t/prof/%p-%m.profraw";
            };
          });
        };

        devShells.default = crane'.devShell {
          checks = self.checks.${system};
        };
      });
}
