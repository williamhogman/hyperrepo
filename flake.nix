{
  description = "hyperrepo: fast, lazily mounted Git worktrees for coding agents and large repositories";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
  };

  outputs = { self, nixpkgs }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
        "x86_64-darwin"
      ];
      forAllSystems = f:
        nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});

      mkHyperrepo = pkgs:
        pkgs.rustPlatform.buildRustPackage {
          pname = "hyperrepo";
          version = "0.0.0";
          src = pkgs.lib.cleanSource ./.;

          cargoLock = {
            lockFile = ./Cargo.lock;
          };

          nativeBuildInputs = [
            pkgs.pkg-config
          ];

          buildInputs = [
            pkgs.zstd
          ];

          # hr-proto uses pure-Rust protox and hr-fuse speaks raw /dev/fuse
          # via libc; libzstd is linked via pkg-config for hr-store.
          cargoBuildFlags = [
            "-p" "hr-cli" "--bin" "hr"
            "-p" "hyperrepod" "--bin" "hyperrepod"
            "-p" "hr-server" "--bin" "hyperrepo-server"
            "-p" "hr-snapfs" "--bin" "snapfs"
            "-p" "hr-fuse" "--bin" "hr-holder"
            "-p" "hr-fsmonitor" "--bin" "hr-fsmonitor"
          ];

          postInstall = ''
            ln -s snapfs "$out/bin/hr-snapfs"
          '';

          # Full workspace tests (including Git subprocesses, cargo metadata
          # dependency walls, and Linux FUSE3/overlayfs mount suites) run via
          # `cargo test --workspace` outside the Nix build sandbox.
          doCheck = false;

          meta = {
            description = "Fast, lazily mounted Git worktrees for coding agents and large repositories";
            homepage = "https://github.com/williamhogman/hyperrepo";
            license = with pkgs.lib.licenses; [ mit asl20 ];
            mainProgram = "hr";
            platforms = systems;
          };
        };

      hyperrepoModule = { config, lib, pkgs, ... }:
        let
          cfg = config.services.hyperrepo;
          tomlFormat = pkgs.formats.toml { };

          baseSettings = {
            node = {
              state_dir = cfg.stateDir;
              run_dir = cfg.runDir;
              slot_root = cfg.slotRoot;
              bin_dir = "${cfg.package}/bin";
            } // lib.optionalAttrs (cfg.nodeId != "") {
              node_id = cfg.nodeId;
            };
            volume = {
              path = cfg.volumePath;
            };
            server = {
              endpoint = cfg.serverEndpoint;
            };
            repo = {
              name = cfg.repo.name;
              pinned_refs = cfg.repo.pinnedRefs;
              git = "${pkgs.git}/bin/git";
              push_url = cfg.repo.pushUrl;
              owner_uid = cfg.repo.ownerUid;
              owner_gid = cfg.repo.ownerGid;
            };
            service = {
              listen = cfg.server.listen;
              state_dir = cfg.server.stateDir;
              upstream = cfg.server.upstream;
              watched_refs = cfg.server.watchedRefs;
              poll_interval_ms = cfg.server.pollIntervalMs;
              resolve_lfs = cfg.server.resolveLfs;
            };
          };

          mergedSettings = lib.recursiveUpdate baseSettings cfg.settings;
          configFile = tomlFormat.generate "hyperrepo-config.toml" mergedSettings;
        in
        {
          options.services.hyperrepo = {
            enable = lib.mkEnableOption "hyperrepo per-node daemon stack (hr-holder, snapfs, hyperrepod)";

            package = lib.mkOption {
              type = lib.types.package;
              default = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
              defaultText = lib.literalExpression "inputs.hyperrepo.packages.\${pkgs.stdenv.hostPlatform.system}.default";
              description = "The hyperrepo package providing hr, hyperrepod, snapfs, hr-holder, hr-fsmonitor, and hyperrepo-server.";
            };

            stateDir = lib.mkOption {
              type = lib.types.str;
              default = "/var/lib/hyperrepo";
              description = "Node state directory holding the local store, templates, mirror, and event logs.";
            };

            runDir = lib.mkOption {
              type = lib.types.str;
              default = "/run/hyperrepo";
              description = "Runtime directory holding control sockets and the snapfs FUSE mountpoint.";
            };

            slotRoot = lib.mkOption {
              type = lib.types.str;
              default = "/hr/wt";
              description = "Directory containing worktree overlay slot mountpoints (s000..s999).";
            };

            volumePath = lib.mkOption {
              type = lib.types.str;
              default = "/var/lib/hyperrepo/volume";
              description = "Volume root holding persistent worktree upper layers and metadata (.hyperrepo).";
            };

            nodeId = lib.mkOption {
              type = lib.types.str;
              default = "";
              description = "Optional node identifier reported in leases and events (defaults to hostname when empty).";
            };

            serverEndpoint = lib.mkOption {
              type = lib.types.str;
              default = "http://127.0.0.1:7411";
              description = "gRPC endpoint of hyperrepo-server (http://host:port or unix:/path).";
            };

            repo = {
              name = lib.mkOption {
                type = lib.types.str;
                default = "monorepo";
                description = "Repository name served by this node.";
              };

              pinnedRefs = lib.mkOption {
                type = lib.types.listOf lib.types.str;
                default = [ "refs/heads/main" ];
                description = "Refs kept prefetched and pre-warmed on this node.";
              };

              pushUrl = lib.mkOption {
                type = lib.types.str;
                default = "";
                description = "Optional push URL written to remote.origin.pushurl for worktrees.";
              };

              ownerUid = lib.mkOption {
                type = lib.types.ints.unsigned;
                default = 1000;
                description = "Default UID for created worktree views when caller credentials do not specify one.";
              };

              ownerGid = lib.mkOption {
                type = lib.types.ints.unsigned;
                default = 1000;
                description = "Default GID for created worktree views when caller credentials do not specify one.";
              };
            };

            server = {
              enable = lib.mkEnableOption "hyperrepo-server Git ingestion and gRPC batch server";

              listen = lib.mkOption {
                type = lib.types.str;
                default = "127.0.0.1:7411";
                description = "Listen address for hyperrepo-server gRPC endpoint.";
              };

              stateDir = lib.mkOption {
                type = lib.types.str;
                default = "/var/lib/hyperrepo-server";
                description = "State directory for hyperrepo-server (bare mirror, store, leases, events).";
              };

              upstream = lib.mkOption {
                type = lib.types.str;
                default = "";
                description = "Upstream Git URL or local bare repository path mirrored by hyperrepo-server.";
              };

              watchedRefs = lib.mkOption {
                type = lib.types.listOf lib.types.str;
                default = [ "refs/heads/main" ];
                description = "Ref patterns ingested automatically by hyperrepo-server.";
              };

              pollIntervalMs = lib.mkOption {
                type = lib.types.ints.positive;
                default = 1000;
                description = "Upstream poll interval in milliseconds.";
              };

              resolveLfs = lib.mkOption {
                type = lib.types.bool;
                default = true;
                description = "Whether hyperrepo-server resolves Git LFS pointers during ingest.";
              };

              user = lib.mkOption {
                type = lib.types.str;
                default = "hyperrepo";
                description = "System user under which hyperrepo-server runs.";
              };

              group = lib.mkOption {
                type = lib.types.str;
                default = "hyperrepo";
                description = "System group under which hyperrepo-server runs.";
              };
            };

            settings = lib.mkOption {
              type = tomlFormat.type;
              default = { };
              description = "Additional hyperrepo TOML configuration merged into the generated config.toml.";
            };
          };

          config = lib.mkIf (cfg.enable || cfg.server.enable) {
            assertions = [
              {
                assertion = !cfg.server.enable || cfg.server.upstream != "";
                message = "services.hyperrepo.server.upstream must be set when services.hyperrepo.server.enable is true.";
              }
            ];

            environment.systemPackages = [ cfg.package ];

            environment.etc."hyperrepo/config.toml".source = configFile;

            boot.kernelModules = lib.mkIf cfg.enable [
              "fuse"
              "overlay"
            ];

            users.users = lib.mkIf (cfg.server.enable && cfg.server.user == "hyperrepo") {
              hyperrepo = {
                isSystemUser = true;
                group = cfg.server.group;
                home = cfg.server.stateDir;
                description = "hyperrepo-server service user";
              };
            };

            users.groups = lib.mkIf (cfg.server.enable && cfg.server.group == "hyperrepo") {
              hyperrepo = { };
            };

            systemd.tmpfiles.rules =
              lib.optionals cfg.enable [
                "d ${cfg.stateDir} 0755 root root -"
                "d ${cfg.runDir} 0755 root root -"
                "d ${cfg.slotRoot} 0755 root root -"
                "d ${cfg.volumePath} 0755 root root -"
              ]
              ++ lib.optionals cfg.server.enable [
                "d ${cfg.server.stateDir} 0750 ${cfg.server.user} ${cfg.server.group} -"
              ];

            systemd.services = lib.mkMerge [
              (lib.mkIf cfg.server.enable {
                hyperrepo-server = {
                  description = "hyperrepo Git ingestion and gRPC batch server";
                  after = [ "network-online.target" ];
                  wants = [ "network-online.target" ];
                  wantedBy = [ "multi-user.target" ];
                  path = [ pkgs.git ];
                  serviceConfig = {
                    Type = "simple";
                    User = cfg.server.user;
                    Group = cfg.server.group;
                    ExecStart = "${cfg.package}/bin/hyperrepo-server --config ${configFile}";
                    Restart = "on-failure";
                    RestartSec = 2;
                  };
                };
              })

              (lib.mkIf cfg.enable {
                hyperrepo-holder = {
                  description = "hyperrepo FUSE session holder (hr-holder)";
                  after = [ "local-fs.target" ];
                  wantedBy = [ "multi-user.target" ];
                  serviceConfig = {
                    Type = "simple";
                    ExecStart = "${pkgs.bash}/bin/bash -ec 'exec ${cfg.package}/bin/hr-holder $(${cfg.package}/bin/hr --config ${configFile} holder-args)'";
                    Restart = "on-failure";
                    RestartSec = 1;
                    LimitNOFILE = 65536;
                  };
                };

                hyperrepo-snapfs = {
                  description = "hyperrepo lazy read-only FUSE snapshot filesystem (snapfs)";
                  requires = [ "hyperrepo-holder.service" ];
                  after = [ "hyperrepo-holder.service" ]
                    ++ lib.optional cfg.server.enable "hyperrepo-server.service";
                  wantedBy = [ "multi-user.target" ];
                  serviceConfig = {
                    Type = "simple";
                    ExecStart = "${cfg.package}/bin/snapfs --config ${configFile}";
                    Restart = "on-failure";
                    RestartSec = 1;
                    LimitNOFILE = 65536;
                  };
                };

                hyperrepod = {
                  description = "hyperrepo per-node worktree daemon (hyperrepod)";
                  after = [ "hyperrepo-snapfs.service" ]
                    ++ lib.optional cfg.server.enable "hyperrepo-server.service";
                  wants = [ "hyperrepo-snapfs.service" ];
                  wantedBy = [ "multi-user.target" ];
                  path = [ pkgs.git ];
                  serviceConfig = {
                    Type = "simple";
                    ExecStart = "${cfg.package}/bin/hyperrepod --config ${configFile}";
                    ExecStop = "${cfg.package}/bin/hr --config ${configFile} shutdown";
                    KillMode = "mixed";
                    Restart = "on-failure";
                    RestartSec = 1;
                    LimitNOFILE = 65536;
                  };
                };
              })
            ];
          };
        };
    in
    {
      packages = forAllSystems (pkgs:
        let
          hyperrepo = mkHyperrepo pkgs;
        in
        {
          inherit hyperrepo;
          default = hyperrepo;
        });

      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          packages =
            [
              pkgs.rustc
              pkgs.cargo
              pkgs.clippy
              pkgs.rustfmt
              pkgs.rust-analyzer
              pkgs.git
              pkgs.pkg-config
              pkgs.zstd
            ]
            ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [
              pkgs.util-linux
              pkgs.fuse3
            ];

          RUST_SRC_PATH = "${pkgs.rustPlatform.rustLibSrc}";
        };
      });

      nixosModules = {
        hyperrepo = hyperrepoModule;
        default = hyperrepoModule;
      };

      checks = forAllSystems (pkgs:
        let
          system = pkgs.stdenv.hostPlatform.system;
        in
        {
          package = self.packages.${system}.default;
        }
        // pkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
          nixos-module =
            let
              eval = nixpkgs.lib.nixosSystem {
                inherit system;
                modules = [
                  self.nixosModules.default
                  {
                    fileSystems."/" = {
                      device = "/dev/null";
                      fsType = "ext4";
                    };
                    boot.loader.grub.enable = false;
                    system.stateVersion = "25.05";

                    services.hyperrepo = {
                      enable = true;
                      server = {
                        enable = true;
                        upstream = "/var/lib/example/repo.git";
                      };
                    };
                  }
                ];
              };
              configToml = eval.config.environment.etc."hyperrepo/config.toml".source;
              units = builtins.attrNames eval.config.systemd.services;
            in
            pkgs.runCommand "hyperrepo-nixos-module-check" { } ''
              test -f "${configToml}"
              grep -q 'slot_root = "/hr/wt"' "${configToml}"
              grep -q 'upstream = "/var/lib/example/repo.git"' "${configToml}"
              "${self.packages.${system}.default}/bin/hr" --config "${configToml}" holder-args | grep -q -- "--run-dir /run/hyperrepo"
              for unit in hyperrepo-server hyperrepo-holder hyperrepo-snapfs hyperrepod; do
                echo "${builtins.concatStringsSep "\n" units}" | grep -qx "$unit"
              done
              touch "$out"
            '';
        });
    };
}
