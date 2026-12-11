# xyntate GUI v0.5 — layout redesign + update control

Status: ready for implementation. Owner of code: Sugeng. Tokens: `.deslop/recipes.md`.
Taste and terminology: `.deslop/taste.md`. Reference render: `docs/design/mockup.html`.
Line references are against `crate/src/main.rs` as of 10 Dec 2026 (3 066 lines).

Sample numbers in the mockup are labelled as sample data — do not read them as live state.

---

## 1. Why the layout changes

Four things are wrong with the current single header row (`main.rs:2193-2295`):

1. One row holds brand + subtitle + 4 tabs + Support + `Rotate IP` + Start proxy + the
   version/update chip + WARP pill + egress IP. It overflows below ~1100 px and the
   right-hand items get clipped at the 980 px minimum width.
2. The update affordance is a *status chip that happens to be clickable*
   (`v0.4.5 → 0.4.6`, `main.rs:2248-2264`). It never says the verb, it shares the row's
   visual weight with a version label, and when a new build exists it is one click from
   downloading and restarting — with no preview of what that does.
3. The version chip and the WARP pill are two different kinds of information (release
   identity vs runtime health) sitting in the same visual slot.
4. The client endpoint — the only string the user actually needs to copy — is 10.5 px
   `MUTE` in the footer (`main.rs:2319`).

The redesign splits the header into **two bands**: actions on top, facts underneath.

## 2. Structure (desktop, 1180 × 780)

```
┌──────────────────────────────────────────────────────────────────────────────┐
│ ● xyntate  failover proxy    Live  Usage  IP  Cloudflare        [Update v0.4.6] [♡] │  52
├──────────────────────────────────────────────────────────────────────────────┤
│ ● warp on │ 2a09:bac5:3a51:15f::  ·  20 exits burned  ·  last hop 3m   │ 127.0.0.1:20129/v1 ⧉ │ v0.4.5 ● latest │  36
├──────────────────────────────────────────────────────────────────────────────┤
│ ┌ requests ────┐ ┌ limits dodged ┐ ┌ ip hops ─────┐ ┌ tokens ──────────────┐ │
│ │ 3 142        │ │ 109           │ │ 81           │ │ 2.4M → 6.1M          │ │  76
│ │ 95% answered │ │ model+retry   │ │ warp exit    │ │ in → out             │ │
│ └──────────────┘ └───────────────┘ └──────────────┘ └──────────────────────┘ │
├──────────────────────────────────────────────────────┬───────────────────────┤
│ LIVE TRAFFIC               newest first   [filter ▾] │ ENDPOINT        copy ⧉ │
│ time     model                        in   out  res  │ http://127.0.0.1:20129/v1 │
│ 15:31:05 oc/gweh                     812  1.2k  ok   │ 5 models in pool      │
│ 15:31:04 oc/gweh · hop               640  900   limit│                       │
│ …                                                    │ 9ROUTER USAGE · LIVE  │
│                                                      │ …                     │
│                                                      │ EXITS TODAY           │
│                                                      │ …                     │
├──────────────────────────────────────────────────────┴───────────────────────┤
│ 20129 · pool 5 · updated 2s ago                                      up 3d 9h │  24
└──────────────────────────────────────────────────────────────────────────────┘
```

Bands, top to bottom: `head` 52 · `status` 36 · `stats` 76 · content · `foot` 24.
Gutters stay 12; nothing overlaps at 980 px because the status strip is the only band
that can drop items (uptime, then burned count), in that order.

Narrow behaviour 980–1119: the 320 px rail becomes a collapsible "Details" panel toggled
from the traffic header; the table's model column absorbs the free width
(`widths` in `traffic()`, `main.rs:2482`, becomes `[62, *, 54, 54, 70, 52, 44]` with the
model column clamped to ≥ 140).

## 3. Header band (`Panel::top("head")`, replaces `main.rs:2193-2279`)

Left → right, vertically centred, 12 px gutter:

- health dot 6 px + `xyntate` 19 semibold (TEXT) + `failover proxy` 11 (MUTE, hidden
  below 1040 px).
- 24 px gap, then the 4 tabs: 13 px, MUTE inactive / TEXT active, 2 px `ACCENT`
  underline inset 2 px, 8 px apart horizontally, 6 px vertical padding so the hit target
  is ≥ 30 px. Active tab also gets `semibold` so color is not the only cue.
- Right group, right-to-left: `♡ Support` (ghost icon+label, 30 px, becomes icon-only
  under 1040 px) → `Update to vX` *only when a newer build exists* → `New exit`
  (ghost, 30 px, with a 14 px rotate arrow).

Ordering rule: the update button is the leftmost item of the right group, so it never
shifts when Support changes width. `New exit` is ghost (`fill: transparent`,
`stroke: BORDER`) — it is frequent but not the point of the screen; amber belongs to the
update.

`Start proxy` moves out of the header into the offline banner (see §5), because it only
exists in one state.

## 4. Status band (`Panel::top("status")`, new, 36 px, fill `STRIP`)

```
left:  ● warp on  │  2a09:bac5:3a51:15f::  │  20 exits burned  │  last hop 3m ago
right: [ http://127.0.0.1:20129/v1  ⧉ ]    v0.4.5 · latest ●
```

- WARP pill: `OK` at 14 % fill + 6 px dot, label `warp on` / `warp off` (FAIL).
- Egress IP: Consolas 13, `ACCENT`, middle truncated to keep the /64 readable.
- `N exits burned`: `DIM`, from `burned` in state; tooltip "exits that answered a real
  limit today, not reused until 01:05 UTC".
- `last hop 3m ago` / `rotating…` (LIMIT) while `hop.running`.
- Right: endpoint chip — `SUNK` fill, 1 px BORDER, radius 8, 30 px tall, mono 13
  `http://<host>:<port>/v1` + copy glyph; on click copies and swaps the glyph for
  `copied` for 1.2 s (fix `now()` second resolution, `main.rs:2105` area, use
  `ctx.input(|i| i.time)`).
- Far right: release label — `v0.4.5` + state dot + short state word, 11/MUTE. This is
  the *only* place the running version lives. It is clickable (`Click to check again`)
  but styled as text, so it never competes with the real update button.

## 5. Update control — the whole point of this release

The button exists **only** when there is something to install. Everything else is a
quiet, honest line in the status band.

### 5.1 Anatomy of the button (visible state)

Height 32, radius 8, padding 12/8, icon 14 px `arrow-down-to-line` + label 12.5 semibold,
gap 6. Fill `LIMIT`, text `BG`, no stroke. Label: `Update to v0.4.6`. Hover: fill lightens
6 % (`#F5C067`), cursor pointer. Focus: 1.5 px `ACCENT` outer ring. Pressed: fill
`#D9A044`. Width is intrinsic; it is never truncated — below 1040 px the label shortens to
`Update v0.4.6`, below 980 px to `v0.4.6` (never happens, min width is 900 with the rail
collapsed).

### 5.2 States (all seven, with copy)

| # | Condition (`state.update`) | Control | Where |
|---|---|---|---|
| 1 | `checked == 0` | none yet; status band shows `v0.4.5 · checking…` + breathing dot | status |
| 2 | `available == false`, no error | no button; `v0.4.5 · up to date` (OK dot) | status |
| 3 | `available == true` | **`Update to v0.4.6`** amber, as above | head |
| 4 | popover open | same button, pressed fill + popover below (§5.3) | head |
| 5 | `state == "downloading"` | button disabled: `Downloading…` + 3-dash indeterminate bar inside; status shows `11.7 MB` once known | head |
| 6 | `state == "installing"` | button disabled `Installing…`; full-width inline banner above the stats band: `Update installed — restarting xyntate…` (ACCENT 14 % fill) | head + banner |
| 7 | `error != ""` | no button; status line `v0.4.5 · check failed` (FAIL dot) with tooltip = full error and a `Retry` link in the popover | status |

Also: `available == true` **and** `auto == true` → append a 10.5 px note inside the
popover, not on the button: `installs on its own when idle`.

### 5.3 Popover (one click, then confirm)

320 × ~168, `CARD2` fill, 1 px `BORDER`, radius 10, 8 px below the button, right-aligned,
no arrow, no shadow, dismiss on outside click or Esc.

```
┌──────────────────────────────────────────┐
│ New release v0.4.6            11.7 MB    │  13 semibold / 11 MUTE
│ you have v0.4.5                          │  11 MUTE
├──────────────────────────────────────────┤
│ Release notes on GitHub  ↗               │  12 ACCENT link → state.update.url
│ Installing closes this window and        │  11 MUTE, wraps to 2 lines
│ reopens it when the new build is in.     │
├──────────────────────────────────────────┤
│ [ Install & restart ]      [ Later ]     │  amber 30 / ghost 30
└──────────────────────────────────────────┘
```

- Both buttons are real buttons, Tab-reachable; `Enter` on the popover = Install, `Esc` =
  Later.
- `Install & restart` sends the existing `Cmd::Update` (`main.rs:1922`) — no new endpoint
  needed. This is the only path that installs.
- `Later` closes the popover and remembers the dismissed version in the GUI process for
  30 min, so a routine `autoUpdate` install does not fight the user. On the next launch
  the button returns.
- `Release notes` opens `state.update.url` via `open_url` (`main.rs:2058`).

### 5.4 Copy defects to fix while implementing

1. **The window disappears on install.** `swap_exe` relaunches `exe --headless`
   (`main.rs:1312`) and then `process::exit(0)` (`main.rs:1365`). A GUI click therefore
   kills the window and leaves a headless proxy — the user thinks it crashed.
   Backend fix (Abdi/Sugeng, one line): remember the launch mode and respawn with no
   arguments when the process was the GUI. Until that lands, the popover must keep the
   sentence `Installing closes this window…` — do not hide the consequence.
2. **One click installs.** Today a click on the chip downloads and restarts with no
   preview. The popover above is the confirmation; it is UI-only, the endpoint still
   re-checks on every call, which is the right behaviour.
3. **`checked`/`error` semantics.** `error` is set on a *check* failure while a cached
   `latest` may still be valid; today that renders `offline` even though the last known
   release is fine. Show `check failed` + keep the known version, per state 7.
4. **No size sanity in the UI.** `swap_exe` rejects a size mismatch but only in the log.
   Surface it in the status band: `Update failed — size 11.2 MB ≠ 11.7 MB` with Retry.
5. **`autoUpdate` is invisible and on by default.** It silently restarts the app every
   30 min window. Show it in the popover footer as a read-only value plus
   `set autoUpdate in config.json` until a config endpoint exists. Marking it as a toggle
   without a backend is banned by `.deslop/taste.md`.

## 6. Content band

### Stats (`main.rs:2297-2313`)

- Card 96 → 76 px tall, 14 padding, label 10/MUTE uppercase +0.6 tracking (currently
  `requests` in 10/MUTE — keep the word, fix size to 11), value 22, sub 11/MUTE.
- Keep the 4-card row ≥ 1120 px; below that, 2 × 2 with the same height.
- Empty/stale: show `—` in `DISABLED` when a value was never measured, and keep the last
  value with a `stale` badge when the poll fails (see §7).

### Traffic table (`main.rs:2473-2552`)

- Add a header row controls cluster, right-aligned: a `filter` chip (All / ok / limit /
  failed) and, below 1120 px, a `Details` toggle for the rail. Filter is client-side over
  `events`, default `All`.
- Row: 26 px, radius 7, zebra `#181B21` (was `#181B21` ok), newest-2 s tint kept.
- New column `#` is not needed; instead make `model` copyable on click (mono, ACCENT on
  hover, `copied` toast in the status band).
- Column heads 11/MUTE, right-align numeric columns (`in`, `out`, `took`).
- Hover pauses autoscroll for 3 s; scroll position must not jump when a new row arrives
  at the top while the user is scrolled down (only auto-scroll when already at 0).
- Cap the DOM at 100 rendered rows with a `show 100 more` row — `EVENT_KEEP` is 200 and
  the frame clones every event (`main.rs:2503`).

### Rail (`main.rs:2425-2472`, `router_feed`)

Card order: `ENDPOINT` (copyable, 13 mono) → `9ROUTER USAGE · LIVE` → `EXITS TODAY`.
The endpoint card is new and is the first thing a new user needs; it replaces the footer
text at `main.rs:2319`.

## 7. Global fixes that ride along

1. **Stale ≠ offline.** `poll()` sets `state = None` on any timeout
   (`main.rs:1956-1960`), so a 5 s hiccup zeroes every card. Keep the last good snapshot,
   set `stale = true`, and render a `reconnecting…` pill with the age of the snapshot.
   Only a *first* connection may show the offline state.
2. **Disabled must look disabled.** `override_text_color = Some(TEXT)` (`main.rs:1882`)
   makes `add_enabled(false, …)` render at full strength. Remove the override; set
   `widgets.noninteractive.fg_stroke`, `widgets.inactive.fg_stroke`,
   `widgets.hovered.fg_stroke`, `widgets.active.fg_stroke` explicitly, and add
   `v.widgets.noninteractive.bg_fill = CARD` so disabled fills dim.
3. **Contrast.** `MUTE` → `#828B99` (`main.rs:1788`). Fixes 3.4:1 on CARD.
4. **Window geometry.** Start size `min(1180, work_area.w − 80) × min(780, work_area.h − 80)`,
   `min_inner_size 900 × 600`, and persist size/pos (eframe `persistence` feature or a
   `ui.json` next to the exe). Today 1180 × 780 does not fit a 1366 × 768 laptop.
5. **Focus visibility.** Tabs already take Tab focus (transparent `Button`); draw
   `rect_stroke(…, 1.5, ACCENT)` when `r.has_focus()`. `Support` is painted by hand
   (`main.rs:2076`) — replace the painter click with
   `ui.allocate_response(size, Sense::click())` plus Enter/Space, and give it a focus ring.
6. **Shortcuts.** `Alt+1..4` switches tabs; `Ctrl+U` opens the update popover when a build
   is available. Show them only in tooltips — no legend in the chrome.
7. **Hop progress honesty.** `frac = hop_elapsed / 70` (`main.rs:2290`, `2818`) is invented.
   Use the indeterminate bar and the current `hop.step` text; both already exist.

## 8. Handoff checklist for Sugeng

1. `MUTE` + `theme()` rewrite (§7.2–7.3) — 10 lines, no layout risk. Do first.
2. Split header: `head` keeps brand/tabs/actions, new `status` band takes WARP, IP,
   burned, last hop, endpoint, version. Delete the footer duplication.
3. Add `Win { upd_open: bool, upd_dismissed: Option<(String, f64)> }` and an
   `update_btn(ui, &state, &tx, &mut open, &mut dismissed, time)` helper reproducing §5.2.
4. Popover per §5.3 with `Cmd::Update` behind `Install & restart`.
5. Endpoint card in the rail + copy via `OutputCommand::CopyText`.
6. Stale snapshot handling in `poll()`/`Shared` (§7.1).
7. Responsive widths in `traffic()` and the 2 × 2 stat fallback.
8. Re-run `cargo clippy --release`; Asep's gate wants `-D warnings` clean.

Second check: I review the rendered window against `.deslop/recipes.md` and this file once
Sugeng has a build, and file the delta as a short list — not a second redesign.
