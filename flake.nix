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
            for ex in target/*/release/examples/*; do
              if [ -f "$ex" ] && [ -x "$ex" ] && [[ "$ex" != *-* ]]; then
                cp "$ex" $out/bin/zfs-dmu-$(basename "$ex")
              fi
            done
          '';

          meta = {
            description = cargoToml.package.description;
            homepage = "https://github.com/PierreZ/zfs-dmu-rs";
            license = pkgs.lib.licenses.asl20;
            platforms = systems;
            mainProgram = "zfs-dmu-kv";
          };
        };
        default = zfs-dmu;
      });

      apps = forAllSystems (pkgs: {
        default = {
          type = "app";
          program = "${self.packages.${pkgs.stdenv.hostPlatform.system}.zfs-dmu}/bin/zfs-dmu-kv";
        };
      });

      checks = forAllSystems (pkgs: {
        build-and-test = self.packages.${pkgs.stdenv.hostPlatform.system}.zfs-dmu;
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
            pkgs.release-plz
            pkgs.zfs # zdb, zhack, ztest: handy to inspect pools created by the crate
          ];
          # Lets `cargo run` find libzpool and friends without installing them.
          LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath [ pkgs.zfs ];
        };
      });

      formatter = forAllSystems (pkgs: pkgs.nixfmt-rfc-style);
    };
}
