# Mobile target and lease contracts, schema 1

`mobile-target` decides **use**, **boot** or **error** from one host snapshot.
It does not discover, boot, unlock, pair or reserve a device. A decision is
not a lease. Canicode owns the session and must acquire the resource before
booting or using it.

## Request

```text
mobile-target --inventory PATH|- [--platform android|ios] --json
  [--config PATH] [--target auto|physical|emulator|worker|simulator]
  [--transport auto|usb|wifi|emulator|worker|x86sim]
  [--serial SERIAL] [--prefer-serial SERIAL]... [--clear-prefer-serials]
  [--model MODEL]
  [--avd NAME] [--simulator UDID] [--boot-timeout-seconds N]
```

`-` reads one inventory from stdin. Write exactly one UTF-8 JSON result and
newline to stdout, including on failure. Diagnostics go to stderr. Do not
print credentials or dump the inventory. No positional arguments, implicit
host lookup or prompts. Only `--prefer-serial` repeats; order matters.

The CLI defaults to Android. `--config` selects a strict TOML file that must
exist. Without it, Fragpipe looks for `$XDG_CONFIG_HOME/fragpipe/mobile.toml`.
If `XDG_CONFIG_HOME` is unset or relative, it uses `~/.config/fragpipe/mobile.toml`
instead. If the default file is missing, Fragpipe uses built-in defaults.
To load `./mobile.toml`, pass `--config ./mobile.toml`. Example:

```toml
schema = 1

[android]
target = "physical"
transport = "usb"
serial = "USB42"
preferSerials = ["USB42", "USB43"]
model = "Pixel 8"
bootTimeoutSeconds = 120

[ios]
target = "simulator"
transport = "x86sim"
simulator = "01234567-89ab-cdef-0123-456789abcdef"
model = "iPhone 15"
bootTimeoutSeconds = 120
```

`android.avd` (string) is also allowed instead of a physical selector. Only
`schema` (integer 1) is required in a file. Both tables and all their keys
are optional. Reject unknown keys/tables at any depth, duplicate keys, wrong
types, unsupported versions and invalid combinations, even in the unused table.
Never coerce strings to numbers. `bootTimeoutSeconds` is an integer 1–3600,
`preferSerials` an ordered array of distinct strings. Other values are strings.
Strings are nonempty, without leading/trailing whitespace. Match exactly,
case sensitively. The command-line spellings map to the camelCase keys above;
one or more `--prefer-serial` values replace the whole list. Android
`--clear-prefer-serials` sets `preferSerials: []` and cannot be combined
with `--prefer-serial`. Omitting both inherits the configured list. Precedence
per key: explicit flags, selected platform table, defaults. Android defaults
to target `auto`, USB first with AVD fallback for unpinned requests, `[]` for
preferred serials and 120 seconds. Explicit `usb` never falls back to an AVD.
iOS defaults to `simulator`, `x86sim` and 180 seconds. Other filters are
absent. Validate the merged request again.

For `device_open`, `selection.policy` is `fragpipe`; the remaining selection
keys are the same explicit overrides. `hostId` routes to one host; `platform`
is outside `selection`. If omitted, require exactly one supported platform
on the selected host, otherwise return `ambiguous_target`. Never combine
`selection` with `deviceId`. Neither field is required for legacy opens.

- Android targets: `auto`, `physical`, `emulator` (AVD), `worker`. Transport
  `usb` or `wifi` implies physical; `emulator` implies AVD; `worker` implies
  a worker slot. `avd` names an AVD, `serial` pins the current Android
  transport serial. They are mutually exclusive. `preferSerials` ranks but
  never filters. `simulator` and transport `x86sim` are invalid on Android.
- iOS targets: `auto` or `simulator`, transport `auto` or `x86sim`.
  `simulator` pins a UDID. No Android serial, preference list or AVD key.
- `auto` imposes no filter. `model` is an exact filter on either platform.
  Reject contradictory target, transport and selector kinds as `invalid_request`;
  a well-formed combination absent from the snapshot is not a syntax error.

## Inventory

All fields below are required unless specific to a provider. Reject unknown
fields, duplicate keys, invalid types, unsupported schemas and invalid ID
bindings before selection. Integers are JSON safe integers. Strings follow
the request rule unless a narrower syntax is given.

| Field | Type and invariant |
| --- | --- |
| `schema` | Integer `1` |
| `hostId` | Stable host key, not a connection alias |
| `revision` | Nonnegative integer; change on every inventory change, never reuse on that host |
| `complete` | Boolean; false if discovery was partial, failed or timed out |
| `devices` | Array, possibly empty; order has no significance |

Each device carries:

| Field | Type and invariant |
| --- | --- |
| `id` | Opaque string, at most 256 characters, unique in this host snapshot; becomes `deviceId` |
| `resourceId` | Canonical lease key below, **not** the transport or `id` |
| `platform`, `kind`, `provider`, `transport` | Strings from one row of the provider table |
| `name`, `model`, `abi` | Display name, exact model and architecture strings |
| `state` | `running`, `stopped`, `offline`, `unauthorized` or `unavailable` |
| `authorized` | Boolean; host has permission to use this route |
| `locked` | Boolean; interactive unlock is required |
| `busy` | Boolean; another session holds the resource |
| `blockers` | Array of distinct machine-readable reason strings; nonempty prevents use or boot |

| Platform | Kind | Provider | Transport | Additional required keys |
| --- | --- | --- | --- | --- |
| `android` | `physical` | `adb` | `usb` or `wifi` | `hardwareId`, `serial` |
| `android` | `emulator` | `avd` | `emulator` | `avd`, `serial` |
| `android` | `emulator` | `worker` | `worker` | `slot`, `serial` |
| `ios` | `simulator` | `x86sim` | `x86sim` | `udid`, `runtime` |

Additional keys are forbidden on other rows. All are strings except that
Android `serial` is null when a non-running virtual device has no transport.
Each non-null serial identifies one current route on the host. A physical phone's
`hardwareId` is the verified, stable hardware identity shared across all USB
and Wi-Fi sightings, not an IP, port, model or transient adb serial. If it
cannot be established, omit the unsafe route and mark discovery incomplete.
`stopped` is valid only for virtual devices. An unauthorized route is never
eligible. iOS `runtime` is Harbor's exact runtime build, not a model or OS
label. Preserve Harbor's UDID and `x86_64` ABI.

### Resource identity

| Resource | Canonical `resourceId` |
| --- | --- |
| Android hardware | `android:hw:<id>` where `id` is `hardwareId` |
| Android virtual device | `avd:<host>:<name>` where `name` is `avd`, not the display label |
| Dedicated emulator worker | `worker:<host>:<slot>` |
| Harbor simulator | `x86sim:<host>:<udid>` |

`host` is the fleet-unique, persistent `hostId` matching
`[A-Za-z0-9][A-Za-z0-9_-]{0,127}`. Resolve `local` and SSH aliases to this
key first; `local` itself is reserved. UDIDs are lowercase UUIDs in 8-4-4-4-12
hex form. Encode each other variable component independently as UTF-8 bytes:
leave only ASCII letters, digits and `-._~` literal; percent-encode every
other byte with uppercase hex. No case folding, double decoding or optional
escapes. Thus `lab:a` and `lab%3Aa` become `lab%3Aa` and `lab%253Aa`.
Reject malformed or noncanonical keys. Derive and compare, never trust an
unverified key supplied with a device.

A worker owns a dedicated slot, never a second listing of a selectable AVD.
Never assign two identities to the same underlying device. Only physical
routes may share a key. They must agree on hardware, model, ABI, lock and
busy state. Conflicting identities, repeated virtual keys, duplicate route
IDs or repeated non-null serials are `identity_conflict`. All hosts seeing
the same hardware must use the same lease authority.

## Selection order and result

1. Validate arguments, config and wire schema. Reject identity conflicts,
   then `complete:false` (`inventory_incomplete`), even for an exact match.
2. Intersect platform, target, transport, serial, model, AVD and simulator
   filters. Never widen them. No match with `serial`, `model`, `avd` or
   `simulator` is `target_not_found`; otherwise `unavailable`.
3. Eligible rows are authorized, unlocked, not busy, free of blockers and
   either running (`use`) or stopped virtual (`boot`). If none qualify,
   return the first applicable reason across matches: `device_locked`,
   `device_busy`, `unauthorized` (state or permission), `offline`, then
   `unavailable`. A blocked explicit serial never falls back to another.
   If no physical phone qualifies, an otherwise eligible locked phone blocks
   virtual fallback. Return `device_locked` even when several such phones tie.
4. Rank eligible rows by first preferred serial (unlisted last), then `use`
   before `boot`, then physical before AVD before worker. For tied routes of
   one phone prefer USB over Wi-Fi. Equal best rank across resources is
   `ambiguous_target`; never choose by array order. Multiple tied routes of
   one resource on the same transport are `identity_conflict`.
5. Return the winning snapshot IDs. Revalidate under lease before acting;
   a changed revision, identity or route requires a fresh decision. The boot
   deadline starts at boot request, not discovery. Never silently retarget a
   live session after disconnect.

Success has exactly these keys (`action` is `use` or `boot`):

```json
{"schema":1,"action":"use","hostId":"lab1","revision":17,"deviceId":"usb42","resourceId":"android:hw:HW42","bootTimeoutSeconds":120}
```

Types match the inventory and resolved timeout. Canicode returns this object
as `selectionMeta` on policy opens. Failure has only `schema`, `action` and
`code`, e.g. `{"schema":1,"action":"error","code":"device_locked"}`.

| Exit | Action or failure codes |
| --- | --- |
| 0 | `use`, `boot` |
| 1 | `internal` (unexpected execution or I/O failure) |
| 2 | `invalid_request`, `invalid_config`, `invalid_schema` |
| 3 | `unavailable`, `offline`, `unauthorized` |
| 4 | `target_not_found`, `ambiguous_target`, `device_locked`, `device_busy`, `identity_conflict`, `inventory_incomplete` |

## Lease lifetime

`mobile-lease hold --resource-id ID --json` takes one canonical key, attempts
exclusive acquisition without waiting, then writes and flushes exactly one
JSON line. A successful reply includes the holder's process ID, for example
`{"schema":1,"status":"acquired","resourceId":"android:hw:HW42","pid":1234}`.
Only `acquired` with the requested key and a live holder grants access.
On contention emit
`{"schema":1,"status":"error","code":"device_busy"}` and exit 4 immediately.
Invalid input exits 2 (`invalid_request`), an unavailable authority exits 3
(`unavailable`), and internal errors exit 1 (`internal`), same error shape.
Never substitute a host-local lock for a shared hardware lease.

The caller keeps the holder's stdin pipe open for the entire session, through
cleanup. Send no bytes. EOF releases the lease and exits 0. Termination or
holder death releases ownership; loss of authority must stop work and end
the session, never imply renewal. Unexpected EOF on stdout, a malformed
reply or premature process exit is failure, even after `acquired`. There is no
second success line. Keep diagnostics on stderr. A disconnect ends the bound
session; retry requires a new open and lease.

## Golden cases

[`mobile_target_v1.json`](../tests/fixtures/mobile_target_v1.json) contains
`schema:1`, one `inventory` and `cases`. Each case starts from that snapshot,
applies its optional `inventoryOverride` as a shallow replacement, then uses
`platform` and `selection` as above. Optional `config` is the parsed TOML
object; absence means no config. Compare the entire `expected` object and
`exit` exactly, ignoring JSON key order.
