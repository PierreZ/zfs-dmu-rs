{
  description = "Rust bindings to the ZFS DMU (Data Management Unit), running in userspace on top of libzpool";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs = { self, nixpkgs }:
    let
      # libzpool is only built for Linux in nixpkgs.
      systems = [ "x86_64-linux" "aarch64-linux" ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});

      cargoToml = builtins.fromTOML (builtins.readFile ./crates/zfs-dmu/Cargo.toml);
    in
    {
      packages = forAllSystems (pkgs: rec {
        # Builds the workspace, runs the test-suite (which creates real pools on
        # file vdevs inside the sandbox) and installs the example binaries.
        zfs-dmu = pkgs.rustPlatform.buildRustPackage {
          pname = "zfs-dmu";
          inherit (cargoToml.package) version;
          src = pkgs.lib.cleanSourceWith {
            src = ./.;
            filter = path: type:
              let base = baseNameOf path; in
              !(builtins.elem base [ "target" "result" ".direnv" ]);
          };
          cargoLock.lockFile = ./Cargo.lock;

          nativeBuildInputs = [ pkgs.pkg-config pkgs.rustPlatform.bindgenHook ];
          buildInputs = [ pkgs.zfs pkgs.libtirpc ];

          cargoBuildFlags = [ "--workspace" "--examples" ];
          cargoTestFlags = [ "--workspace" ];

          # buildRustPackage only installs [[bin]] targets; ship the examples too.
          postInstall = ''
            mkdir -p $out/bin
            for ex in target/*/release/examples/* target/release/examples/*; do
              name=$(basename "$ex")
              # Skip cargo's hashed duplicates (name-<hash>) and non-binaries.
              if [ -f "$ex" ] && [ -x "$ex" ] && [[ "$name" != *-* ]]; then
                cp "$ex" "$out/bin/zfs-dmu-$name"
              fi
            done
          '';

          meta = {
            description = cargoToml.package.description;
            homepage = "https://github.com/PierreZ/zfs-dmu-rs";
            license = pkgs.lib.licenses.asl20;
            platforms = systems;
            mainProgram = "zfs-dmu-hello";
          };
        };
        default = zfs-dmu;
      });

      # `nix run .#<example>`, e.g. `nix run .#hello` or `nix run .#kv -- /tmp/kv list`.
      apps = forAllSystems (pkgs:
        let
          pkg = self.packages.${pkgs.stdenv.hostPlatform.system}.zfs-dmu;
          app = name: {
            type = "app";
            program = "${pkg}/bin/zfs-dmu-${name}";
            meta.description = "zfs-dmu example: ${name}";
          };
          names = [ "hello" "objects" "snapshots" "txg" "tree" "inspect" "concurrency" "kv" "blocks" "changes" "clones" "rollback" "bench" "properties" "dnodes" "encryption" "selfheal" "replicate" "dbufs" "zil" "attributes" "resilver" "throttle" "checkpoint" "reflink" "layout" "raidz" "classes" "draid" "trim" "removal" "logstore" ];
        in
        nixpkgs.lib.genAttrs names app // { default = app "hello"; });

      checks = forAllSystems (pkgs:
        let
          pkg = self.packages.${pkgs.stdenv.hostPlatform.system}.zfs-dmu;
        in
        {
          # Build + the full test-suite (real pools on file vdevs, as the
          # unprivileged nixbld user, inside the sandbox).
          build-and-test = pkg;

          clippy = pkg.overrideAttrs (old: {
            pname = "zfs-dmu-clippy";
            nativeBuildInputs = old.nativeBuildInputs ++ [ pkgs.clippy ];
            buildPhase = ''
              runHook preBuild
              cargo clippy --workspace --all-targets --offline -- -D warnings
              runHook postBuild
            '';
            doCheck = false;
            installPhase = "touch $out";
          });

          # Every example is a self-contained experiment: run them all.
          examples = pkgs.runCommand "zfs-dmu-examples" { } ''
            export TMPDIR=$(mktemp -d)
            for ex in hello objects snapshots txg tree inspect concurrency blocks changes clones rollback properties dnodes encryption selfheal replicate zil attributes resilver checkpoint reflink layout raidz classes draid trim removal logstore; do
              echo "=== $ex"
              ${pkg}/bin/zfs-dmu-$ex
            done
            echo "=== dbufs (small)"
            ${pkg}/bin/zfs-dmu-dbufs 16
            echo "=== throttle (small)"
            ${pkg}/bin/zfs-dmu-throttle 32
            echo "=== bench (small)"
            ${pkg}/bin/zfs-dmu-bench 32
            echo "=== kv"
            kv=${pkg}/bin/zfs-dmu-kv
            $kv $TMPDIR/kv put hello world
            $kv $TMPDIR/kv put hello again
            test "$($kv $TMPDIR/kv get hello)" = again
            $kv $TMPDIR/kv list
            $kv $TMPDIR/kv del hello
            ! $kv $TMPDIR/kv get hello
            touch $out
          '';

          fmt = pkgs.runCommand "zfs-dmu-fmt" { nativeBuildInputs = [ pkgs.cargo pkgs.rustfmt ]; } ''
            cd ${./.}
            cargo fmt --all --check
            touch $out
          '';

          docs = pkg.overrideAttrs (old: {
            pname = "zfs-dmu-docs";
            buildPhase = ''
              runHook preBuild
              RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --offline
              runHook postBuild
            '';
            doCheck = false;
            installPhase = "cp -r target/doc $out";
          });
        });

      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          inputsFrom = [ self.packages.${pkgs.stdenv.hostPlatform.system}.zfs-dmu ];
          packages = [
            pkgs.cargo
            pkgs.rustc
            pkgs.clippy
            pkgs.rustfmt
            pkgs.rust-analyzer
            pkgs.zfs # zdb, zhack, ztest: handy to inspect pools created by the crate
          ];
          # Lets `cargo run` find libzpool and friends without installing them.
          LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath [ pkgs.zfs ];
        };
      });

      formatter = forAllSystems (pkgs: pkgs.nixfmt-rfc-style);
    };
}
