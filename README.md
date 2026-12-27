# xyntate

<img src="assets/logo.png" alt="xyntate" width="88" align="right">

Failover proxy for [9router](https://github.com/decolua/9router). Sits between your client and
9router, and when a model hits a rate limit it rotates the Cloudflare WARP exit ip and retries —
so the limit never reaches the client.

```
client (opencode, pi, anything OpenAI-compatible)
        |
        v
  http://127.0.0.1:20129/v1        <- xyntate
        |
        v
  http://127.0.0.1:20128/v1        <- 9router
```

## Download

Two downloads from [Releases](../../releases):

- `xyntate-setup-x.y.z.exe` — the installer. Installs the app, a Start-menu entry, an
  uninstaller and (optionally) an autostart entry, then opens the window.
- `xyntate-windows-x64.zip` — portable. Unzip anywhere and run `xyntate.exe`.

Either way you get the window and the proxy from one launch: the window brings the proxy up
itself when nothing is listening on the port yet, and just polls it when the autostart copy is
already running.

Point your client at `http://127.0.0.1:20129/v1` with your 9router api key.

Chat bodies up to 64 MB are accepted (axum's default was 2 MB, which rejected long chats).
The control API (`/api/*`) only answers a request whose Host is loopback (or the configured
`host`) and that carries no Origin and no cross-site `Sec-Fetch-Site`, so a web page you visit
cannot rotate the exit, start an update or install WARP.

## How a limit is handled

1. The reply is classified. 429/402 or rate-limit/quota text = limit. "not licensed",
   "invalid api key", "deprecated", "model is unavailable" = hard failure, returned as-is.
2. On a limit: **rotate the WARP exit, then retry the same model.** The cap is per exit, so a
   fresh exit usually serves the same model again.
3. If 9router answered in under 400 ms it replayed its own cached failure for that
   (connection, model) pair — the cache, not the ip, is the blocker — so that retry moves to the
   next model in the pool instead.
4. After `maxHops` attempts the limit is passed to the caller.

The model id the caller sends is matched to the pool: `gweh`, `custom:gweh`,
`opencode/deepseek-v4.1-flash-free` and `deepseek-v4.1-flash-free` all resolve, and an id the
upstream has never heard of falls back to the head of the pool instead of a 400.

## Why a rotation alone sometimes changes nothing

The free wall is counted per IPv6 **/64**, and the low 64 bits of a WARP address vary between
connections anyway. Cloudflare hands out /64s that are already spent for today, so "rotate once"
lands on a spent block and the limit looks unchanged.

So a hop rotates up to `hopTries` times and only accepts an exit that is

- a different /64 than the one it started from, and
- not in `burned.json` (every exit that answered a real limit here today), and
- not in the shared spent list, which publishes, as day-salted hashes, the exits that already
  hit the same wall today. That list is read from openhop's cache (`turboFile`) when the file
  exists, and otherwise asked from the service named by `turboUrl` every 10 minutes — so
  xyntate does not need openhop installed. Set `turboUrl` to `""` to stay entirely local.

Both ledgers expire at 01:05 UTC, when opencode's free budget starts over. The Cloudflare tab
shows how many exits are spent today and how many rows the shared list has.

## Updates

The proxy asks GitHub for the newest release right after it boots and every half hour. It reads
the tag from `github.com/<repo>/releases/latest` (the redirect ends in `/tag/vX.Y.Z`), not from the REST
API, because api.github.com allows 60 anonymous calls per hour per IP and a Cloudflare exit is shared with
strangers. The last good answer is kept in `update.json` beside the exe, so a start without network still
names the release it saw. A failed check never turns the header red — it reads `v0.4.4 · offline` and the
reason is in the tooltip. The
window's top bar always carries one button that names the build you run and the build that is published:
`v0.4.3 · latest` when you are current, `v0.4.3 → v0.4.4` when there is something to install. Pressing it
re-reads GitHub and, if a newer release exists, downloads it, drops it next to the old exe and restarts
headless.

With `autoUpdate` on (the default) it installs by itself, but only when no request has gone
through for two minutes — a swap never lands in the middle of a stream. Downloads go through
`curl.exe`, so the binary still needs no TLS stack. The replaced build is left beside it as
`xyntate.old.exe`; the next start removes nothing, so that file is yours to delete.

A download is only installed when its sha256 matches what the release publishes: the
`xyntate.exe.sha256` asset (no API quota, shipped by the release workflow) or, if that asset
is absent, the `digest` GitHub records on the release asset. No digest, no update — the
release is refused and the error is logged. A repo compromise can still replace exe and
checksum together; signing releases needs a key held off the CI machine.

## Window

`xyntate.exe` with no arguments opens the window:

- **Live** — stat cards, live traffic through the proxy (time, model, tokens, result, took, ago),
  9router usage feed, per-ip cards.
- **Usage** — quota burn per ip, usage by model, last 7 days, latest requests. Read from
  9router's own sqlite, so traffic that never touches the proxy shows up too.
- **IP** — the exit you are on right now: full address, the `/64` the free limit is counted
  against, country and Cloudflare colo, your lan address, and when it was last checked. Buttons
  for rotate / connect / disconnect / copy. Below it: every previous exit with requests, limits,
  tokens, when it was last used and whether it is active, clean or already spent today.
- **Cloudflare** — WARP status, connect / disconnect / rotate ip, install detection with a
  download button.

The **Support** button in the header (heart, top right) opens https://saweria.co/skirtorc in your
browser. Nothing else depends on it.

`xyntate.exe --headless` runs the proxy only, no window (this is what autostart uses).
`xyntate.exe --ip` prints the exit ip, block, location, warp state and lan address without
opening anything.

Per-ip "remaining quota" is not stored anywhere by 9router, so the Usage tab shows what was
measured instead: answers served since that ip last hit a limit, and the longest run ever
observed before one (`~N`).

## config.json

Missing or unparsable? The app writes a default one next to the exe and keeps the old file as
`config.json.broken`, then logs why in `xyntate.log`. It never fails to start over it.

| key | meaning |
|---|---|
| `port` / `host` | where the proxy listens (20129) |
| `upstream` / `apiKey` | 9router base url + key |
| `models` | pool used for retries, in order |
| `forceModel` | true = every request uses the pool, false = attempt 0 keeps the caller's model |
| `maxHops` | limit retries before giving up |
| `hopTries` | rotations per hop while the /64 is spent or unchanged (6) |
| `turboFile` | openhop's cached Turbo list, used when present; ignored when missing |
| `turboUrl` | service the shared spent list is fetched from (`https://openhop.cfd`); `""` = local only |
| `hopGapMs` | minimum spacing between automatic rotations |
| `warpCli` | warp-cli.exe path; `""` = find it |
| `egressUrl` | plain-http url used to read the current exit ip (the binary has no TLS stack) |
| `routerDb` | 9router sqlite, read for the Usage tab; `""` = find it |
| `repo` | GitHub `owner/repo` releases are read from; `""` = never check |
| `autoUpdate` | true = install a newer release while the proxy is idle |

`config.json`, `usage.json`, `burned.json`, `xyntate.log` and the exe all live next to each other and are
gitignored - only `config.example.json` is committed.

### Paths are found, not hardcoded

`routerDb`, `warpCli` and `turboFile` point at other people's tools, so one machine's literal
path is wrong everywhere else. At boot the app keeps a configured path only if the file is
really there, otherwise it looks in the usual places - `%APPDATA%\9router\db\data.sqlite`,
`%LOCALAPPDATA%\9router\...`, the global npm folder, `Program Files\Cloudflare\Cloudflare WARP`,
`%LOCALAPPDATA%\openhop\guard\turbo.json` - and then for a folder named `9router` / `Cloudflare
WARP` / `openhop` under your user folders. What it finds is logged and written back into
`config.json`; if 9router is not installed yet the Usage tab says so and the app keeps looking.
`HOP_ROUTER_DB`, `HOP_WARP_CLI` and `HOP_TURBO_FILE` beat everything, and `~` / `%APPDATA%`
style variables work in any path.

### Where it writes

Runtime files sit next to the exe: `config.json`, `xyntate.log`, `usage.json`, `burned.json`,
`update.json`. When that folder is read-only - a copy installed under `Program Files` - the app
tests it at boot, logs, stats and the updater move to `%LOCALAPPDATA%\xyntate` instead, and the
installer now installs per-user into `%LOCALAPPDATA%\Programs\xyntate` so this does not happen.
An update in a read-only folder reports `run the setup exe to update` instead of failing silently.

## Build

```
scripts\build.bat      # local: cargo build --release, copies the exe next to config.json
```

Needs a Rust toolchain and a C compiler (`rusqlite` builds sqlite from source; the script adds
mingw gcc to PATH). CI does the same on `windows-latest` and attaches the exe to the release on
every `v*` tag.

## Layout

```
crate/                  rust source (Cargo.toml, src/main.rs)
scripts/                build.bat, start.bat, start-hidden.vbs, install-autostart.bat
installer/              xyntate.iss, the Inno Setup script for the one-file setup
assets/                 icon and logo
.github/workflows/      release build for windows
config.example.json     template
LICENSE                 MIT
```

## License

MIT — see [LICENSE](LICENSE). Use it, fork it, ship it; the only requirement is keeping the
copyright notice.
