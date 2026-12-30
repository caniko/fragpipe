{
  description = "Bare-metal multiplayer and Android device test orchestration";

  inputs = {
    harbor.url = "git+https://github.com/caniko/harbor.git?ref=feat/harbor-monorepo-components&rev=55cb6193437399261944f10afdc0f6f28284b003&submodules=1";
    harbor-rs.url = "git+https://github.com/caniko/harbor-rs.git?ref=trunk&rev=d43ae828e6c33744f744b1d84df8e632c6cee4a9";

    nixpkgs.follows = "harbor-rs/nixpkgs";
    rust-overlay.follows = "harbor-rs/rust-overlay";
    crane.follows = "harbor-rs/crane";
    flake-utils.url = "github:numtide/flake-utils";

    # The steampipe cluster harness (cluster-ctl + lib.mkTestCluster). fragpipe
    # re-exports it (see `lib.steampipe` and `packages.cluster-ctl` below) so
    # downstream consumers reach steampipe THROUGH fragpipe rather than
    # depending on it directly.
    steampipe = {
      url = "git+https://github.com/caniko/steampipe.git";
      inputs.nixpkgs.follows = "nixpkgs";
      inputs.rust-overlay.follows = "rust-overlay";
      inputs.crane.follows = "crane";
      inputs.flake-utils.follows = "flake-utils";
    };
  };

  outputs = {
    self,
    nixpkgs,
    harbor-rs,
    flake-utils,
    rust-overlay,
    steampipe,
    ...
  }: let
    # Wrap `fragpipe-mcp` with the Android SDK/NDK environment variables it
    # needs in order to drive `android-1v1`, `android-ui`, and `android-doctor`.
    # Consumers pass in an `androidComposition` (from `androidenv.composeAndroidPackages`)
    # plus the NDK version and platform they target. The defaults match the
    # values fragpipe assumes when invoked from `nix develop .#android`.
    mkFragpipeMcpAndroidWrapper = {
      pkgs,
      fragpipeMcp,
      androidComposition,
      ndkVersion,
      cargoNdkPlatform ? 28,
      name ? "fragpipe-mcp-android",
      extraRuntimeInputs ? [],
      extraEnv ? {},
    }: let
      ndkRoot = "${androidComposition.androidsdk}/libexec/android-sdk/ndk/${ndkVersion}";
      sdkRoot = "${androidComposition.androidsdk}/libexec/android-sdk";
      extraExports =
        builtins.concatStringsSep "\n"
        (builtins.map (k: ''export ${k}="${builtins.getAttr k extraEnv}"'')
          (builtins.attrNames extraEnv));
    in
      pkgs.writeShellApplication {
        inherit name;
        runtimeInputs =
          [
            androidComposition.androidsdk
            pkgs.cargo-ndk
            pkgs.gradle
            pkgs.jdk21
          ]
          ++ extraRuntimeInputs;
        text = ''
          export ANDROID_NDK_HOME="${ndkRoot}"
          export ANDROID_NDK_ROOT="$ANDROID_NDK_HOME"
          export ANDROID_SDK_ROOT="${sdkRoot}"
          export ANDROID_HOME="$ANDROID_SDK_ROOT"
          export ANDROID_AVD_HOME="''${ANDROID_AVD_HOME:-$HOME/.config/.android/avd}"
          export CARGO_NDK_PLATFORM=${toString cargoNdkPlatform}
          ${extraExports}
          exec ${fragpipeMcp}/bin/fragpipe-mcp "$@"
        '';
      };
  in
    {
      lib = {
        inherit mkFragpipeMcpAndroidWrapper;
        # Re-export the steampipe flake so consumers reach the cluster harness
        # (lib.mkTestCluster, nixosModules, packages) through fragpipe.
        inherit steampipe;
      };
    }
    // flake-utils.lib.eachDefaultSystem (system: let
      pkgs = import nixpkgs {
        inherit system;
        overlays = [(import rust-overlay)];
      };

      toolchain = harbor-rs.lib.mkToolchain {inherit pkgs; toolchainProfile = "nightly";};
      inherit (toolchain) craneLib;

      src = pkgs.lib.cleanSourceWith {
        src = ./.;
        filter = path: type:
          craneLib.filterCargoSources path type
          || path == toString ./tests/fixtures/mobile_target_v1.json;
      };

      commonArgs = {
        inherit src;
        strictDeps = true;
      };

      cargoArtifacts = craneLib.buildDepsOnly commonArgs;
      mcpCargoArtifacts = craneLib.buildDepsOnly (commonArgs // {cargoExtraArgs = "--features mcp";});

      fragpipePackage = craneLib.buildPackage (commonArgs
        // {
          inherit cargoArtifacts;
          cargoExtraArgs = "--bin fragpipe";
        });
      rawFragpipeMcpPackage = craneLib.buildPackage (commonArgs
        // {
          cargoArtifacts = mcpCargoArtifacts;
          pname = "fragpipe-mcp";
          cargoExtraArgs = "--features mcp --bin fragpipe-mcp";
        });
      fragpipeMcpPackage = pkgs.writeShellApplication {
        name = "fragpipe-mcp";
        runtimeInputs = [fragpipePackage];
        text = ''
          exec ${rawFragpipeMcpPackage}/bin/fragpipe-mcp "$@"
        '';
      };
    in {
      packages = {
        default = fragpipePackage;
        fragpipe = fragpipePackage;
        fragpipe-mcp = fragpipeMcpPackage;
        # Re-exported from steampipe so consumers pull cluster-ctl via fragpipe.
        cluster-ctl = steampipe.packages.${system}.default;
      };

      apps =
        {
          default = {
            type = "app";
            program = "${fragpipePackage}/bin/fragpipe";
          };
          fragpipe = {
            type = "app";
            program = "${fragpipePackage}/bin/fragpipe";
          };
          fragpipe-mcp = {
            type = "app";
            program = "${fragpipeMcpPackage}/bin/fragpipe-mcp";
          };
        }
        // pkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
          # Simit prebuild publication on trunk (secret ATTIC_TOKEN). Linux
          # outputs only: the packages canix consumes, pushed to the public
          # canix cache.
          push-flake-inputs = harbor-rs.lib.mkAtticPush {
            inherit pkgs;
            flake = ".";
            paths = [fragpipePackage fragpipeMcpPackage];
            adapter = harbor-rs.lib.mkAdapter {
              attic = {
                endpoint = "https://attic.candee.baby";
                cache = "canix";
                tokenEnvVar = "ATTIC_TOKEN";
              };
            };
          };
        };

      checks = {
        default = fragpipePackage;
        fragpipe-mcp = rawFragpipeMcpPackage;
        steampipe-revision = let
          lock = builtins.fromTOML (builtins.readFile ./Cargo.lock);
          packages = builtins.filter (p: p.name == "steampipe" || p.name == "mcp-layer") lock.package;
          expected = "git+https://github.com/caniko/steampipe?rev=${steampipe.rev}#${steampipe.rev}";
        in
          assert builtins.length packages == 2 && builtins.all (p: (p.source or "") == expected) packages;
            pkgs.runCommand "steampipe-revision" {} "touch $out";

        clippy = craneLib.cargoClippy (commonArgs
          // {
            inherit cargoArtifacts;
            cargoClippyExtraArgs = "--all-targets -- --deny warnings";
          });

        fmt = craneLib.cargoFmt {
          inherit src;
        };
        # Fail if flake inputs ever point at the retired Codeberg/Codefloe
        # mirrors again (fleet migrated to github.com/caniko/*).
        # sourceUrl package metadata is excluded: informational only, not fetched.
        host-pinning =
          let
            # Split across literals so this file never matches its own pattern.
            staleHosts = "cod" + "eberg|cod" + "efloe";
          in
          pkgs.runCommand "fragpipe-host-pinning" {} ''
            if ${pkgs.lib.getExe pkgs.ripgrep} -v "sourceUrl" ${./flake.nix} ${./flake.lock} \
              | ${pkgs.lib.getExe pkgs.ripgrep} -q "${staleHosts}"; then
              echo "ERROR: retired forge host in flake inputs:" >&2
              ${pkgs.lib.getExe pkgs.ripgrep} -v "sourceUrl" ${./flake.nix} ${./flake.lock} \
                | ${pkgs.lib.getExe pkgs.ripgrep} -n "${staleHosts}" >&2 || true
              exit 1
            fi
            touch $out
          '';
      };

      devShells.default = craneLib.devShell {
        checks = self.checks.${system};
        packages = with pkgs; [
          cargo-nextest
          rust-analyzer
        ];
      };
    });
}
