{
  description = "Conclave — multi-repo symbol-level source control built natively on Alakir primitives";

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
      ak = alakir.lib.alakir;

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
          conclave-bin = craneLib.buildPackage (commonArgs // {
            inherit cargoArtifacts;
            doCheck = false;
          });
          runtimeDeps = [
            pkgs.git
            pkgs.gh
            pkgs.cacert
            pkgs.coreutils
          ];
          package = pkgs.symlinkJoin {
            name = "conclave";
            paths = [ conclave-bin ];
            nativeBuildInputs = [ pkgs.makeWrapper ];
            postBuild = ''
              wrapProgram $out/bin/conclave \
                --prefix PATH : ${pkgs.lib.makeBinPath runtimeDeps} \
                --set-default SSL_CERT_FILE ${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt
            '';
          };

          appSpec = ak.mkApp {
            databases.conclave = ak.mkDatabase {
              idle_suspend_ms = 60000;
            };

            services.conclave = ak.mkService {
              name = "conclave";
              package = package;
              exec = [ "bin/conclave" "serve" ];
              replicas = 1;
              internal_port = 8080;
              routes = [
                {
                  host = "conclave.dziban.net";
                  path_prefix = "/";
                }
              ];
              healthcheck = { HttpGet = { path = "/healthz"; }; };
              resources = { memory_mb = 256; cpu_millicores = 500; };
              databases = [ "conclave" ];
              secret_env = {
                CONCLAVE_TOKEN = "conclave/api_token";
              };
              capabilities = {
                secrets = [ "conclave/api_token" ];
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

          appSpecJson = pkgs.writeText "conclave-app.json" (builtins.toJSON appSpec);

          conclave-deploy = pkgs.writeShellApplication {
            name = "conclave-deploy";
            runtimeInputs = [
              alakir.packages.${pkgs.system}.default
              pkgs.curl
            ];
            text = ''
              set -euo pipefail
              API="''${ALAKIR_API:-127.0.0.1:7400}"
              HEALTH="''${HEALTH_URL:-https://conclave.dziban.net/healthz}"

              echo "==> Deploying conclave app bundle (${appSpecJson}) to $API"
              alakir deploy "${appSpecJson}" --api "$API" --wait

              echo "==> Verifying $HEALTH"
              curl -fsS --retry 10 --retry-delay 1 --retry-all-errors "$HEALTH"
              echo ""
            '';
          };
        in
        {
          inherit package conclave-deploy appSpec;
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
            deploy = conclave-deploy;
          };
        };
    in
    {
      packages = forAllSystems (pkgs:
        let
          c = mkConclave pkgs;
        in
        {
          default = c.package;
          deploy = c.conclave-deploy;
        }
      );

      checks = forAllSystems (pkgs: (mkConclave pkgs).checks);

      # Native Alakir App bundle (`alakir deploy .#alakir.<system>.default`)
      alakir = forAllSystems (pkgs: {
        default = (mkConclave pkgs).appSpec;
      });

      # Alakir CI post-build CD effect: auto-deploys `conclave` to the cluster on pushes to `main`.
      alakirCi.effects = [
        {
          name = "deploy-conclave";
          only_ref = "refs/heads/main";
          needs = [
            "checks.x86_64-linux.fmt"
            "checks.x86_64-linux.clippy"
            "checks.x86_64-linux.tests"
            "checks.x86_64-linux.build"
            "checks.x86_64-linux.deploy"
          ];
          store_path = "checks.x86_64-linux.deploy";
          exec = [ "bin/conclave-deploy" ];
          env = {
            ALAKIR_API = "127.0.0.1:7400";
            HEALTH_URL = "https://conclave.dziban.net/healthz";
          };
          secret_env = {
            ALAKIR_TOKEN = "conclave/alakir_api_token";
          };
          placement = { };
          system = "x86_64-linux";
          concurrency_group = "deploy-conclave";
        }
      ];
    };
}
