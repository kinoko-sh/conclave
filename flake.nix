{
  description = "Conclave — symbol-level source control built natively on Alakir primitives";

  inputs = {
    alakir.url = "github:kinoko-sh/alakir";
    nixpkgs.follows = "alakir/nixpkgs";
    crane.follows = "alakir/crane";
    rust-overlay.follows = "alakir/rust-overlay";
  };

  outputs = { self, alakir, nixpkgs, crane, rust-overlay }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" "aarch64-darwin" ];
      pkgsFor = system: import nixpkgs {
        inherit system;
        overlays = [ (import rust-overlay) ];
      };
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f (pkgsFor system));

      mkConclave = pkgs:
        let
          rustToolchain = pkgs.rust-bin.stable.latest.minimal.override {
            extensions = [ "rustfmt" "clippy" ];
          };
          craneLib = (crane.mkLib pkgs).overrideToolchain (_: rustToolchain);
          uiFilter = path: _type:
            (builtins.match ".*\\.(html|svg)$" path) != null;
          src = pkgs.lib.cleanSourceWith {
            src = ./.;
            filter = path: type:
              (uiFilter path type) || (craneLib.filterCargoSources path type);
          };
          commonArgs = {
            inherit src;
            pname = "conclave";
            version = "0.1.0";
            strictDeps = true;
          };
          cargoArtifacts = craneLib.buildDepsOnly commonArgs;
          package = craneLib.buildPackage (commonArgs // {
            inherit cargoArtifacts;
            doCheck = false;
          });
        in
        {
          inherit package;
          checks = {
            fmt = craneLib.cargoFmt {
              inherit src;
              pname = "conclave";
              version = "0.1.0";
            };
            clippy = craneLib.cargoClippy (commonArgs // {
              inherit cargoArtifacts;
              cargoClippyExtraArgs = "--workspace --all-targets -- -D warnings";
            });
            tests = craneLib.cargoTest (commonArgs // {
              inherit cargoArtifacts;
              cargoTestExtraArgs = "--workspace";
            });
            build = package;
          };
        };
    in
    {
      packages = forAllSystems (pkgs: {
        default = (mkConclave pkgs).package;
      });

      checks = forAllSystems (pkgs: (mkConclave pkgs).checks);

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
