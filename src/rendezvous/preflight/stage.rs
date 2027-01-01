use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, ensure};
use fleetix::network_exec::client::{DEFAULT_SOCKET, NetworkExecClient};

use crate::config::{Config, DeployPath, load_config, project_root, resolve_path};
use crate::process::ensure_success;
use crate::rendezvous::{ArtifactDigestRecord as StagedArtifacts, RendezvousConfig};
use crate::ssh;

use super::{Cancellation, Peer, Rendezvous1v1Args, execute};

fn identifier(value: &str) -> bool {
    value
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphanumeric)
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
}

pub(in crate::rendezvous) struct Peers {
    pub local: Peer,
    pub remote: Peer,
    pub settings: RendezvousConfig,
}

fn deployment(path: &Path, name: &str) -> Result<(Config, RendezvousConfig)> {
    let mut cfg =
        load_config(path).map_err(|_| anyhow::anyhow!("invalid Fragpipe deployment config"))?;
    let settings = cfg.rendezvous.take().context("missing [rendezvous]")?;
    cfg.remote.retain(|r| r.name == name);
    ensure!(
        settings.remote == name && cfg.remote.len() == 1,
        "expected the configured rendezvous remote"
    );
    // The diagnostic mirrors and verifies the runtime closure itself.
    cfg.remote[0].ship_local_libraries = false;
    cfg.game.project_root = Some(
        path.parent()
            .unwrap_or(Path::new("."))
            .join(project_root(&cfg))
            .canonicalize()?,
    );
    Ok((cfg, settings))
}

fn library_dirs(root: &Path) -> Result<Vec<PathBuf>> {
    resolve_libraries(env::var_os("LD_LIBRARY_PATH"), || {
        // Fragpipe can run from a system profile outside the game's dev shell.
        let output = Command::new("nix")
            .current_dir(root)
            .args(["develop", "--command", "printenv", "-0", "LD_LIBRARY_PATH"])
            .output()?;
        ensure_success(output.status, "reading game dev-shell LD_LIBRARY_PATH")?;
        Ok(std::str::from_utf8(&output.stdout)?
            .trim_end_matches('\0')
            .into())
    })
}

fn resolve_libraries(
    inherited: Option<std::ffi::OsString>,
    dev_shell: impl FnOnce() -> Result<std::ffi::OsString>,
) -> Result<Vec<PathBuf>> {
    let path = match inherited.filter(|p| !p.is_empty()) {
        Some(path) => path,
        None => dev_shell()?,
    };
    let dirs: Vec<_> = env::split_paths(&path)
        .filter(|dir| dir.is_absolute() && dir.is_dir())
        .collect();
    ensure!(!dirs.is_empty(), "no runtime library directories to stage");
    Ok(dirs)
}

pub(in crate::rendezvous) fn load_peers(args: &Rendezvous1v1Args) -> Result<(Config, Peers)> {
    resolve(
        &args.config,
        &args.remote,
        args.local_profile.as_deref(),
        args.remote_profile.as_deref(),
    )
}

pub(in crate::rendezvous) fn resolve(
    path: &Path,
    name: &str,
    local_profile: Option<&str>,
    remote_profile: Option<&str>,
) -> Result<(Config, Peers)> {
    let (cfg, mut settings) = deployment(path, name)?;
    if let Some(profile) = local_profile {
        settings.local_profile = profile.into();
    }
    if let Some(profile) = remote_profile {
        settings.remote_profile = profile.into();
    }
    let game = cfg
        .game
        .binary
        .file_name()
        .and_then(|s| s.to_str())
        .context("missing game binary")?;
    let server = &settings.server;
    ensure!(
        settings.hosts().into_iter().all(identifier)
            && settings.local_host != settings.remote_host
            && [&settings.local_profile, &settings.remote_profile]
                .iter()
                .all(|p| {
                    identifier(p)
                        && p.len() <= 12
                        && !p.bytes().any(|b| b.is_ascii_uppercase() || b == b'_')
                }),
        "invalid VPN hosts or profiles"
    );
    ensure!(
        server.domain.split('.').all(identifier)
            && server.port != 0
            && identifier(&server.peer_id)
            && server.unit.split('.').all(identifier),
        "invalid rendezvous server"
    );
    ensure!(
        identifier(game)
            && identifier(&cfg.game.name)
            && identifier(&settings.probe_package)
            && identifier(&settings.probe_binary)
            && settings.probe_binary != game
            && identifier(&settings.game_env_prefix)
            && !settings.game_features.is_empty()
            && cfg.game.assets_dir.is_some(),
        "invalid rendezvous build settings"
    );
    if cfg.game.name == "chessbender" {
        const PROBE: &str = "chessbender-rendezvous-probe";
        ensure!(
            settings.probe_package == PROBE && settings.probe_binary == PROBE,
            "set both probe_package and probe_binary to {PROBE}"
        );
    }
    let remote = &cfg.remote[0];
    ensure!(
        !remote.restricted && remote.deploy.is_empty(),
        "expected unrestricted staging target"
    );
    let (user, target) = remote.host.split_once('@').context("expected user@host")?;
    ensure!(
        identifier(user)
            && !target.is_empty()
            && !target.starts_with('-')
            && target
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b)),
        "invalid SSH target"
    );
    let root = Path::new(&remote.remote_dir);
    let home = Path::new("/home").join(user);
    ensure!(
        root.starts_with(&home)
            && root != home
            && root.components().all(|c| matches!(
                c,
                std::path::Component::RootDir | std::path::Component::Normal(_)
            ))
            && remote
                .remote_dir
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"/.-_".contains(&b))
            && remote.assets_dir.is_none()
            && remote.binary_name.as_deref().is_none_or(|s| s == game),
        "invalid remote staging paths"
    );
    ensure!(
        cfg.game.binary == Path::new("target/release").join(game),
        "expected release game binary"
    );
    let local = Peer {
        client: NetworkExecClient::local(DEFAULT_SOCKET),
        root: project_root(&cfg).into(),
        probe: project_root(&cfg)
            .join("target/release")
            .join(&settings.probe_binary),
        game: resolve_path(project_root(&cfg), &cfg.game.binary),
        library_path: String::new(),
    };
    let remote = Peer {
        client: NetworkExecClient::ssh(target, user, "fleetix-network"),
        root: root.into(),
        probe: root.join(&settings.probe_binary),
        game: root.join(game),
        library_path: String::new(),
    };
    Ok((
        cfg,
        Peers {
            local,
            remote,
            settings,
        },
    ))
}

fn build_command(cfg: &Config, peers: &Peers, smoke_only: bool) -> Result<Command> {
    let mut build = Command::new("nix");
    build.current_dir(project_root(cfg)).args([
        "develop",
        "--command",
        "cargo",
        "build",
        "--release",
        "-p",
        &peers.settings.probe_package,
        "--bin",
        &peers.settings.probe_binary,
        "--target-dir",
        "target",
    ]);
    if !smoke_only {
        build
            .arg("-p")
            .arg(&cfg.game.name)
            .arg("--bin")
            .arg(
                peers
                    .local
                    .game
                    .file_name()
                    .context("missing game binary")?,
            )
            .arg("--features")
            .arg(&peers.settings.game_features);
    }
    Ok(build)
}

pub(in crate::rendezvous) fn build_once_and_stage(
    mut cfg: Config,
    peers: &mut Peers,
    smoke_only: bool,
    cancel: &Cancellation,
) -> Result<StagedArtifacts> {
    let root = project_root(&cfg);
    let mut build = build_command(&cfg, peers, smoke_only)?;
    let libraries = library_dirs(root)?;
    // Both launchers must use the exact search order we stage.
    peers.local.library_path = env::join_paths(&libraries)?
        .into_string()
        .map_err(|_| anyhow::anyhow!("non-UTF8 library path"))?;
    let remote = &mut peers.remote;
    remote.library_path = (0..libraries.len())
        .map(|i| format!("{}/lib/{i}", remote.root.display()))
        .collect::<Vec<_>>()
        .join(":");
    cancel.check()?;
    ensure_success(build.status()?, "local rendezvous build")?;

    let probe = &peers.local.probe;
    let game = &peers.local.game;
    let assets = resolve_path(
        root,
        cfg.game
            .assets_dir
            .as_deref()
            .context("missing assets directory")?,
    );
    let local = local_digests(probe, &assets, (!smoke_only).then_some(game))?;

    // deploy always ships its primary binary. Make that the probe so smoke runs
    // neither require nor accidentally ship an existing release game.
    let mut peer = cfg.remote.pop().context("missing staging target")?;
    peer.binary_name = Some(peers.settings.probe_binary.clone());
    cfg.game.binary.clone_from(probe);
    cfg.game.assets_dir = None;
    if !smoke_only {
        peer.deploy.push(DeployPath {
            source: game.clone(),
            target: utf8(&remote.game)?.into(),
        });
    }
    cancel.check()?;
    ssh::deploy(&cfg, &peer, false)?;
    // ssh::deploy uses additive rsync. Mirror the managed asset tree separately
    // so removals and renames don't leave a permanently mismatched manifest.
    cancel.check()?;
    sync_tree(
        &assets,
        &format!("{}:{}/assets/", peer.host, peer.remote_dir),
    )?;
    // Match Fragpipe's lib/<index> search order and dereference Nix store links.
    for (index, source) in libraries.iter().enumerate() {
        cancel.check()?;
        sync_tree(
            source,
            &format!("{}:{}/lib/{index}/", peer.host, peer.remote_dir),
        )?;
    }
    let assets = remote.root.join("assets");
    let args = digest_args(
        &remote.probe,
        &assets,
        (!smoke_only).then_some(&remote.game),
    )?;
    let output = execute(
        &remote.client,
        &peers.settings.remote_host,
        &peers.settings.remote_profile,
        "bash",
        &args,
        180,
        cancel,
    )?
    .context("remote artifact hashing failed")?;
    compare(&local, &output, smoke_only)
}

fn sync_tree(source: &Path, destination: &str) -> Result<()> {
    let status = Command::new("rsync")
        .args(["-aL", "--mkpath", "--delete", "--checksum", "--"])
        .arg(source.join(""))
        .arg(destination)
        .status()?;
    ensure_success(status, "remote directory staging")
}

fn utf8(path: &Path) -> Result<&str> {
    path.to_str().context("non-UTF8 staging path")
}

// Identical GNU tools on each peer. Only positional argv carries paths. A hash
// over sorted, NUL-terminated (sha256, relative filename) records commits to
// names and contents, including newlines. Never silently omit links or devices.
const DIGEST: &str = r#"
export LC_ALL=C
binary() {
    [[ -f "$1" && ! -L "$1" && -x "$1" ]] || exit 1
    sha256sum < "$1"
}
binary "$1"
if (( $# == 3 )); then binary "$3"; fi
[[ -d "$2" && ! -L "$2" ]]
cd -- "$2"
invalid=$(find . ! -type d ! -type f -print -quit)
first=$(find . -type f -print -quit)
[[ -z "$invalid" && -n "$first" ]]
find . -type f -print0 | sort -z | xargs -0 -r sha256sum --zero -- | sha256sum
"#;

fn digest_args<'a>(
    probe: &'a Path,
    assets: &'a Path,
    game: Option<&'a Path>,
) -> Result<Vec<&'a str>> {
    let mut args = vec![
        "-euo",
        "pipefail",
        "-c",
        DIGEST,
        "digest",
        utf8(probe)?,
        utf8(assets)?,
    ];
    if let Some(game) = game {
        args.push(utf8(game)?);
    }
    Ok(args)
}

fn local_digests(probe: &Path, assets: &Path, game: Option<&Path>) -> Result<String> {
    let output = Command::new("bash")
        .args(digest_args(probe, assets, game)?)
        .output()?;
    ensure_success(output.status, "local artifact hashing")?;
    Ok(String::from_utf8(output.stdout)?)
}

fn compare(local: &str, remote: &str, smoke_only: bool) -> Result<StagedArtifacts> {
    ensure!(
        local == remote,
        "local and remote artifact SHA-256 mismatch"
    );
    let mut lines = local.lines();
    let mut next = || {
        lines
            .next()
            .and_then(|line| line.strip_suffix("  -"))
            .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            .map(String::from)
            .context("missing or malformed artifact SHA-256")
    };
    let probe_sha256 = next()?;
    let binary_sha256 = if smoke_only { String::new() } else { next()? };
    let assets_manifest_sha256 = next()?;
    ensure!(lines.next().is_none(), "unexpected artifact digest");
    Ok(StagedArtifacts {
        probe_sha256,
        binary_sha256,
        assets_manifest_sha256,
        hosts_match: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn workspace_probe_is_built_and_staged_under_its_binary_name() -> Result<()> {
        const PROBE: &str = "chessbender-rendezvous-probe";
        let dir = tempfile::tempdir()?;
        let config = dir.path().join("fragpipe.toml");
        let deployment = r#"
            [game]
            name = "chessbender"
            binary = "target/release/chessbender-game"
            assets_dir = "assets"
            [[remote]]
            name = "peer"
            host = "tester@node.invalid"
            remote_dir = "/home/tester/game"
            [rendezvous]
            remote = "peer"
            local_host = "first"
            remote_host = "second"
            local_profile = "one"
            remote_profile = "two"
            probe_package = "chessbender-rendezvous-probe"
            probe_binary = "chessbender-rendezvous-probe"
            game_features = "chessbender/dev"
            game_env_prefix = "CHESSBENDER"
            [rendezvous.server]
            domain = "relay.invalid"
            port = 4001
            peer_id = "relay"
            unit = "relay.service"
            "#;
        fs::write(
            &config,
            deployment.replacen(PROBE, "thespan-rendezvous-client", 1),
        )?;
        assert!(resolve(&config, "peer", None, None).is_err());
        fs::write(&config, deployment)?;
        let (cfg, peers) = resolve(&config, "peer", None, None)?;
        let root = dir.path().canonicalize()?;
        assert_eq!(peers.local.probe, root.join("target/release").join(PROBE));
        assert_eq!(
            peers.remote.probe,
            Path::new("/home/tester/game").join(PROBE)
        );
        for smoke_only in [true, false] {
            let build = build_command(&cfg, &peers, smoke_only)?;
            assert_eq!(build.get_current_dir(), Some(root.as_path()));
            let mut expected = vec![
                "develop",
                "--command",
                "cargo",
                "build",
                "--release",
                "-p",
                PROBE,
                "--bin",
                PROBE,
                "--target-dir",
                "target",
            ];
            if !smoke_only {
                expected.extend([
                    "-p",
                    "chessbender",
                    "--bin",
                    "chessbender-game",
                    "--features",
                    "chessbender/dev",
                ]);
            }
            assert!(build.get_args().eq(expected));
        }
        Ok(())
    }

    #[test]
    fn unset_library_path_requires_a_usable_dev_shell_closure() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dirs = resolve_libraries(None, || Ok(tmp.path().into()))?;
        assert_eq!(dirs, [tmp.path()]);
        assert!(resolve_libraries(None, || Ok(Default::default())).is_err());
        assert!(resolve_libraries(None, || Ok(tmp.path().join("missing").into())).is_err());
        Ok(())
    }

    #[test]
    fn restaging_removes_old_asset_names_and_follows_library_links() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let source = tmp.path().join("source");
        let dest = tmp.path().join("staged");
        fs::create_dir(&source)?;
        fs::write(source.join("old"), "asset")?;
        sync_tree(&source, utf8(&dest)?)?;
        fs::rename(source.join("old"), source.join("new"))?;
        std::os::unix::fs::symlink("new", source.join("alias"))?;
        sync_tree(&source, utf8(&dest)?)?;
        assert!(!dest.join("old").exists());
        assert_eq!(fs::read(dest.join("new"))?, b"asset");
        assert!(!dest.join("alias").is_symlink());
        assert_eq!(fs::read(dest.join("alias"))?, b"asset");
        Ok(())
    }

    #[test]
    fn manifest_commits_to_names_contents_and_both_binaries() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let probe = tmp.path().join("probe");
        let game = tmp.path().join("game");
        let assets = tmp.path().join("assets '$(false)");
        fs::create_dir(&assets)?;
        for path in [&probe, &game] {
            fs::write(path, path.as_os_str().as_encoded_bytes())?;
            fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
        }
        let hash = || local_digests(&probe, &assets, Some(&game));
        assert!(hash().is_err());
        let file = assets.join("a\nb");
        fs::write(&file, "first")?;
        fs::write(assets.join("z"), "last")?;
        let original = hash()?;
        let record = compare(&original, &hash()?, false)?;
        assert!(record.hosts_match);
        assert_ne!(record.binary_sha256, record.probe_sha256);
        for path in [&file, &game, &probe] {
            let saved = fs::read(path)?;
            fs::write(path, "changed")?;
            assert!(compare(&original, &hash()?, false).is_err());
            fs::write(path, saved)?;
        }
        fs::rename(&file, assets.join("renamed"))?;
        assert!(compare(&original, &hash()?, false).is_err());
        fs::remove_file(&game)?;
        assert!(hash().is_err());
        let smoke = local_digests(&probe, &assets, None)?;
        assert!(compare(&smoke, &smoke, true)?.binary_sha256.is_empty());
        assert!(compare(&smoke, &smoke, false).is_err());
        assert!(compare("", "", true).is_err());
        std::os::unix::fs::symlink(&probe, &file)?;
        assert!(local_digests(&probe, &assets, None).is_err());
        Ok(())
    }
}
