{
  description = "Conclave — symbol-level source control built natively on Alakir primitives";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    alakir.url = "github:kinoko-sh/alakir";
  };

  outputs = { self, nixpkgs, alakir }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" "aarch64-darwin" "x86_64-darwin" ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f (import nixpkgs { inherit system; }));
    in
    {
      packages = forAllSystems (pkgs: {
        default = pkgs.rustPlatform.buildRustPackage {
          pname = "conclave";
          version = "0.1.0";
          src = ./.;
          cargoLock.lockFile = ./Cargo.lock;
        };
      });

      # Native Alakir App bundle (`alakir deploy .#alakir.<system>.default`)
      alakir = forAllSystems (pkgs: {
        default = alakir.lib.alakir.mkApp {
          databases.conclave = {
            replicas = 3;
            idle_suspend_ms = 60000;
          };

          services.conclave = alakir.lib.alakir.mkService {
            name = "conclave";
            package = self.packages.${pkgs.system}.default;
            exec = [ "bin/conclave" "serve" ];
            replicas = 2;
            internal_port = 8080;
            healthcheck = { HttpGet = { path = "/healthz"; }; };
            resources = { memory_mb = 256; cpu_millicores = 500; };
            databases = [ "conclave" ];
            capabilities = {
              databases = [ "conclave" ];
              cas = [ "read" "write" ];
              sandbox = {
                max_concurrent = 8;
                max_memory_mb = 1024;
                max_cpu_millicores = 2000;
                max_timeout_ms = 120000;
                max_disk_mb = 512;
                allow_capture_layer = true;
                egress = [ "registry.npmjs.org" "github.com" ];
                databases = [ "conclave" ];
              };
            };
          };
        };
      });
    };
}
