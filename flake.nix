{
  description = "netui, a terminal network manager";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-utils.url = "github:numtide/flake-utils";
    crane.url = "github:ipetkov/crane";
    flake-compat = {
      url = "github:edolstra/flake-compat/b4a34015c698c7793d592d66adbab377907a2be8";
      flake = false;
    };
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = { self, nixpkgs, flake-utils, crane, rust-overlay, ... }:
    let
      nixosModule =
        { config, lib, pkgs, ... }:
        let
          cfg = config.programs.netui;
          packages = self.packages.${pkgs.stdenv.hostPlatform.system};
        in
        {
          options.programs.netui = {
            enable = lib.mkEnableOption "netui terminal network manager";

            package = lib.mkOption {
              type = lib.types.package;
              default = packages.netui;
              defaultText = lib.literalExpression "inputs.netui.packages.\${pkgs.stdenv.hostPlatform.system}.netui";
              description = "The netui package to install.";
            };

            helper = {
              enable = lib.mkOption {
                type = lib.types.bool;
                default = config.systemd.network.enable;
                defaultText = lib.literalExpression "config.systemd.network.enable";
                description = ''
                  Whether to install netui-helper, the root service that changes network
                  profiles for netui. It also turns on polkit.
                '';
              };

              package = lib.mkOption {
                type = lib.types.package;
                default = packages.netui-helper;
                defaultText = lib.literalExpression "inputs.netui.packages.\${pkgs.stdenv.hostPlatform.system}.netui-helper";
                description = "The netui-helper package to install.";
              };
            };
          };

          config = lib.mkIf cfg.enable (lib.mkMerge [
            { environment.systemPackages = [ cfg.package ]; }
            (lib.mkIf cfg.helper.enable {
              security.polkit.enable = true;
              # polkit finds its actions through the system packages.
              environment.systemPackages = [ cfg.helper.package ];
              services.dbus.packages = [ cfg.helper.package ];
              systemd.packages = [ cfg.helper.package ];
            })
          ]);
        };
    in
    (flake-utils.lib.eachDefaultSystem
      (system:
        let
          pkgs = import nixpkgs {
            inherit system;
            overlays = [ rust-overlay.overlays.default ];
          };
          rustToolchain = pkgs.rust-bin.stable.latest.default;
          craneLib = (crane.mkLib pkgs).overrideToolchain rustToolchain;
          commonArgs = {
            pname = "netui";
            version = "0.2.1";
            src = craneLib.cleanCargoSource ./.;
            strictDeps = true;
          };
          # The tests start a private bus of each kind. dbus-broker is for Linux only.
          testInputs = [ pkgs.dbus ]
            ++ pkgs.lib.optional pkgs.stdenv.hostPlatform.isLinux pkgs.dbus-broker;
          cargoArtifacts = craneLib.buildDepsOnly commonArgs;
          netui = craneLib.buildPackage (commonArgs // {
            inherit cargoArtifacts;
            # netui only. The helper is of no use without the files of its own package.
            cargoExtraArgs = "--locked --package netui";
            cargoTestExtraArgs = "--workspace";
            nativeCheckInputs = testInputs;
          });
          netui-helper = craneLib.buildPackage (commonArgs // {
            inherit cargoArtifacts;
            pname = "netui-helper";
            cargoExtraArgs = "--locked --package netui-helper";
            nativeCheckInputs = testInputs;
            postInstall = ''
              install -D $out/bin/netui-helper $out/libexec/netui-helper
              rm -r $out/bin

              install -D -m 0644 ${./dist/netui-helper.service} \
                $out/lib/systemd/system/netui-helper.service
              substituteInPlace $out/lib/systemd/system/netui-helper.service \
                --replace-fail /usr/local/libexec $out/libexec
              install -D -m 0644 ${./dist/dev.valentinus.netui1.service} \
                $out/share/dbus-1/system-services/dev.valentinus.netui1.service
              install -D -m 0644 ${./dist/dev.valentinus.netui1.conf} \
                $out/share/dbus-1/system.d/dev.valentinus.netui1.conf
              install -D -m 0644 ${./dist/dev.valentinus.netui1.policy} \
                $out/share/polkit-1/actions/dev.valentinus.netui1.policy
            '';
          });
        in
        {
          packages = {
            default = netui;
            netui = netui;
            netui-helper = netui-helper;
          };

          # CI builds these by name, not with `nix flake check`, which would also run the VM test.
          # The tests run when the two packages are built.
          checks = nixpkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
            formatting = craneLib.cargoFmt commonArgs;
            clippy = craneLib.cargoClippy (commonArgs // {
              inherit cargoArtifacts;
              cargoClippyExtraArgs = "--workspace --all-targets -- -D warnings";
              # Nothing builds on top of it, so keep its target directory out of the cache.
              doInstallCargoArtifacts = false;
            });
            dist-files = import ./tests/dist-files.nix { inherit pkgs netui-helper; };
            netui-helper-vm = import ./tests/vm/netui-helper.nix {
              inherit pkgs;
              module = self.nixosModules.default;
            };
          };

          devShells.default = craneLib.devShell {
            inputsFrom = [ netui ];
            packages = [
              rustToolchain
              pkgs.rust-analyzer
              pkgs.cargo-audit
              pkgs.gcc
            ] ++ testInputs;
          };

          # For coverage and mutation tests by hand, `nix develop .#mutants`. A shell of its own, so
          # that the usual one needs no more downloads.
          devShells.mutants = (craneLib.overrideToolchain (rustToolchain.override {
            extensions = [ "llvm-tools-preview" ];
          })).devShell {
            inputsFrom = [ netui ];
            packages = [
              pkgs.cargo-llvm-cov
              pkgs.cargo-mutants
            ] ++ testInputs;
          };
        })
    // {
      nixosModules = {
        default = nixosModule;
        netui = nixosModule;
      };
    });
}
