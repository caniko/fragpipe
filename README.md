# fragpipe

<!-- simit:badges:start -->

[![CI](https://img.shields.io/badge/CI-managed-2088ff)](.github/workflows/ci.yaml) [![Nix](https://img.shields.io/badge/Nix-drift-5277c3)](flake.nix) [![crates.io](https://img.shields.io/badge/crates.io-publishable-f46623)](https://crates.io/crates/fragpipe) ![artifacts](https://img.shields.io/badge/artifacts-configured-2ea44f)

<!-- simit:badges:end -->

Bare-metal multiplayer and Android device test orchestration.

Fragpipe owns local, bare-metal, SSH, and Android-device smoke testing for
projects that can expose deterministic CLI launch modes. It does not replace
cluster harnesses such as steampipe, which remain better suited for VM, Steam,
chaos, and isolated-host orchestration.

## WebRTC 1v1

From a Chessbender checkout with `fragpipe.toml`:

```bash
fragpipe webrtc-1v1 --max-runs 1
fragpipe webrtc-1v1 --remote nomad --max-runs 1
```

By default, `webrtc-1v1` starts both the listening peer and joining peer
locally, waiting for `WEBRTC_JOIN_ADDR=...`. Pass `--remote <name>` to run the
joining peer over SSH; in SSH mode, configure a reachable `[webrtc].local_ip`
so fragpipe can rewrite wildcard or loopback listen addresses to a reachable
local IP before starting the remote peer.

## Direct LAN 1v1

`direct-1v1` runs a physical host-to-host UDP game. It deploys the configured
binary and assets to the named SSH peer, starts the local UDP listener, waits
for its readiness marker, launches the remote joiner, and requires the pass
marker in both logs:

```bash
fragpipe direct-1v1 --config fragpipe.toml --remote nomad --headless --max-runs 1
```

The game config owns host/join arguments and the direct-link address. This
runner supports LAN transport; Steam stays a separate cluster workflow.
On unrestricted peers, cleanup stops remote runs via per-peer PID files and also
matches the configured binary path and process name, so it can stop other
matching processes on that peer.

Each non-dry run makes a best-effort attempt to preserve the local listener
log, remote log tail, and JSON result report under
`logs/fragpipe/direct-1v1/run-NN/` (override with `[direct].artifact_dir`).

## Direct LAN Tournament

`direct-tournament` runs one local coordinator, optional additional local
players, and one or more players on one unrestricted SSH peer (restricted SSH
peers are rejected); the project config owns the player split and arguments.
Every process must reach the configured completion marker and exit successfully.

```bash
fragpipe direct-tournament --config fragpipe.toml --remote nomad --max-runs 1
```

Remote players use per-player-index PID and log files (not per-run IDs); startup
and cleanup stop processes via those player PID files, so do not run concurrent
tournaments sharing the same remote directory. Per-player logs are saved under
`[tournament].artifact_dir` (failure to capture or validate per-player logs can
fail an otherwise successful run), while the JSON report is saved on a
best-effort basis.

## Ship

`ship` builds with `[game].build_command`, deploys to a peer, and with
`--restart` relaunches it. Tests do not gate a ship by default; pass
`--require-green` to run `[game].test_command` first and abort on failure:

```bash
fragpipe ship --remote nomad --restart --require-green
```

### Restricted SSH peers

Set `restricted = true` on remotes using an OpenSSH forced command. Restricted
peers send typed lifecycle requests to `fragpipe ssh-gate`; rsync uploads are
write-only, cannot delete, and stay inside the configured root.

```toml
[[remote]]
name = "atlas"
host = "regicide-atlas"
remote_dir = "/var/lib/regicide-peer/fragpipe"
restricted = true
```

The authorized key's forced command fixes every server-side path:

```text
restrict,command="fragpipe ssh-gate --root /var/lib/regicide-peer/fragpipe --binary chessbender-game --log-file game.log --pid-file .fragpipe.pid --rrsync /run/current-system/sw/bin/rrsync" ssh-ed25519 ...
```

Pass an absolute path to `rrsync`, not `rsync`. Keep OpenSSH's `restrict` key
option to disable forwarding; `fragpipe ssh-gate` rejects interactive shells,
arbitrary commands, path traversal, and unknown protocol fields.

## Android 1v1

The example config below ships with its `[android]` section commented out;
uncomment and fill in `[android]` in your config before running any of the
Android commands below.

`android-1v1` starts a desktop listener and launches an Android joining peer
from the configured APK:

```bash
fragpipe android-1v1 --config examples/chessbender.toml --max-runs 1
```

The Android config determines whether fragpipe boots an emulator or targets a
physical device by `adb_serial`. Projects define the APK build command;
fragpipe only runs it, installs the APK, pushes the rendezvous file, captures
logcat, and saves per-run artifacts.

## Android UI

`android-ui` launches the configured full app, waits briefly for startup,
asserts a landscape Android display, captures a screenshot, and saves logcat
plus a JSON report:

```bash
fragpipe android-ui --config examples/chessbender.toml --max-runs 1
```

For the semantic visual matrix, `all` and globs select from the project's
configured `[android].visual_fixtures` list rather than a built-in catalog.
Fragpipe writes each selected fixture to the Android launch contract, and the
app must acknowledge it before fragpipe accepts the screenshot:

```bash
fragpipe android-ui --config examples/chessbender.toml --visual-fixtures all
fragpipe android-ui --config examples/chessbender.toml --visual-fixtures 'battle_*'
```

The starter example config lists `["main_menu", "settings"]` in
`[android].visual_fixtures`, so add `battle_hud` before running `'battle_*'` (or
replace `'battle_*'` with `'main_*'`). Example fixture names you can configure:
`main_menu`, `settings`, `game_browser`, `quick_match`, `host_lobby`,
`awaiting_room`, `chat`, `battle_hud`, `tactics_draft`, `board_formation`,
`game_over`, and `android_steam_unavailable`. Naming a fixture does not count
as coverage; both app acknowledgement and the downstream visual rubric evidence
manifest are required.

When `launch_config_path` is customized, fragpipe also mirrors the fixture
request to `/data/local/tmp/chessbender-launch.json` (the Regicide client's
canonical path) so fixture selection cannot silently disappear.

Run `android-doctor` before a loop to check APK paths and the configured AVD
(for device targets, it checks only that `adb_serial` is set—it does not verify
that the device is connected), resolve the `adb` path, and print the configured
package and activity values:

```bash
fragpipe android-doctor --config examples/chessbender.toml
```

## Remote Android workers

Named slots expose emulators or devices on another PC to local builds and
tests over a loopback-only SSH tunnel. Worker config defaults to
`$XDG_CONFIG_HOME/fragpipe/workers.toml`:

```toml
[[android_worker]]
name = "nomad"
host = "dnomad"
adb_server_port = 5037
local_port = 15037

[[android_worker.slots]]
name = "nomad-aosp35-0"
kind = "emulator"
adb_serial = "emulator-5554"
systemd_unit = "canix-android-aosp35-0.service"

[[android_worker.slots]]
name = "nomad-aosp35-1"
kind = "emulator"
adb_serial = "emulator-5556"
systemd_unit = "canix-android-aosp35-1.service"
```

Pass one slot to existing runners, or lease several for a local command. All
slots in a lease must belong to one worker and share one SSH tunnel;
`FRAGPIPE_ANDROID_SERIAL_0`, `_1`, and so on follow command-line order. The
tunnel's local port is `local_port` plus the first requested slot's zero-based
position in the worker config, so non-overlapping leases starting at different
slots can run concurrently.

```bash
fragpipe android-doctor --config examples/chessbender.toml --slot nomad-aosp35-0
fragpipe android-with --slot nomad-aosp35-0 --slot nomad-aosp35-1 -- ./test.sh
```

## MCP and Codex Plugin

Fragpipe ships a `fragpipe-mcp` binary and Codex plugin metadata. The MCP
server exposes individual runners via separate `job_start` calls (direct LAN,
native WebRTC, Android WebRTC, and Android UI) alongside the dedicated
`android_doctor` tool, rather than a single combined matrix tool. Run it with:

```bash
nix run git+ssh://git@github.com/caniko/fragpipe.git#fragpipe-mcp
```

The plugin manifest is at `.codex-plugin/plugin.json`, MCP server config at
`.mcp.json`, and fix-loop skills under `skills/`.
