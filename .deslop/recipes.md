# xyntate — design tokens (single source of truth)

Owner: Rina (UI/UX). Consumers: Sugeng (egui GUI), Sari (docs screenshots).
Applies to `crate/src/main.rs`, `mod gui` (eframe 0.37, dark only).

Every value below is either lifted from the running code or changed with a measured
reason. Nothing here is decorative for its own sake.

## 1. Palette

| Token | Hex | RGB | On BG #0C0E12 | On CARD #14171D | Use |
|---|---|---|---|---|---|
| `BG` | `#0C0E12` | 12,14,18 | — | — | window / panel fill |
| `SUNK` | `#0A0C0F` | 10,12,15 | — | — | table body, code, endpoints (new; = `extreme_bg_color`) |
| `STRIP` | `#10131A` | 16,19,26 | — | — | status strip under the header (new) |
| `CARD` | `#14171D` | 20,23,29 | — | — | cards |
| `CARD2` | `#1A1E26` | 26,30,38 | — | — | raised chips, popover, hovered rows |
| `BORDER` | `#22272F` | 34,39,47 | 1.3:1 | 1.2:1 | hairlines only, never text |
| `TEXT` | `#E8ECF2` | 232,236,242 | 16.7:1 | 15.5:1 | body, headings |
| `DIM` | `#98A2B0` | 152,162,176 | 7.5:1 | 6.9:1 | secondary values |
| `MUTE` | `#828B99` | **130,139,153** | **5.6:1** | **5.2:1** | captions, column heads — *was #646D7A, 3.4:1, AA fail* |
| `OK` | `#58D692` | 88,214,146 | 10.5:1 | — | success, warp on, "up to date" |
| `LIMIT` | `#F2B44E` | 242,180,78 | 10.5:1 | — | limit events + **update attention** |
| `FAIL` | `#F0746C` | 240,116,108 | 6.8:1 | — | failure, proxy offline |
| `ACCENT` | `#7EAEFF` | 126,174,255 | 8.6:1 | — | links, nav active, focus ring, IPs |
| `DISABLED` | `#5A6270` | 90,98,112 | 2.8:1 | — | disabled label only (AA exempt) |

Rules
- Text is never `BORDER`-brightness. If it is readable, it is at least `MUTE` (5.6:1).
- Amber `LIMIT` means "attention now" (an update is waiting, a limit just hit). It is
  used for **one** thing per screen. Blue `ACCENT` means "navigable / copyable".
- Green `OK` is a state, never an action. No green buttons.
- No gradients, no glow. The one animation allowed is the 6 px status dot pulse.

## 2. Type scale (px, Segoe UI / Consolas)

| Role | Size | Weight | Color | Family |
|---|---|---|---|---|
| Brand | 19 | semibold | TEXT | UI |
| Tab | 13 | regular (active: semibold) | MUTE / TEXT | UI |
| Body / table cell | 12.5 | regular | TEXT / DIM | UI, mono for model+time |
| Button label | 12.5 | semibold | BG on fill, TEXT on ghost | UI |
| Caption, column head | 11 | regular | MUTE | UI |
| Stat value | 22 | semibold | per-metric | UI |
| Stat label | 10 | regular uppercase, +0.6 letter-spacing | MUTE | UI |
| Endpoint / IP | 13 | regular | ACCENT | Consolas |

Minimum size anywhere: **11 px**. The old 10.0–10.5 px captions are banned; they are what
made `MUTE` fail and what turns to mush at 125 % DPI.

## 3. Spacing, geometry

- Base unit 4. Gaps: 4 / 8 / 12 / 16 / 24.
- Panel gutters: 12 horizontal, 10 vertical. Card inner padding: 14.
- Radius: controls 8, cards 10, pills 999 (fully round), table rows 7.
- Stroke: hairline 1 px `BORDER` on cards; 1.5 px `ACCENT` on keyboard focus.
- Row height: table 26, buttons 30 (header CTAs 32), status strip 36, top bar 52, footer 24.
- Side rail: 320 fixed (was 330 — the 296 px inner width clipped the model column).
- Shadow: none. Depth comes from `CARD` on `BG` plus the hairline.

## 4. Breakpoints (window width)

| Width | Behaviour |
|---|---|
| ≥ 1120 | full: top bar + status strip, 4 stat cards, table + 320 rail |
| 980–1119 | rail collapses behind a "Details" toggle in the table header; table model column flexes |
| < 980 | blocked by `min_inner_size`; start size is clamped to the monitor work area |

`min_inner_size` = 900 × 600 (was 980 × 620, which could not fit a 768 px-tall laptop
with a taskbar when combined with the old 780 default height).

## 5. Component contracts

`stat_card(w,label,value,sub,color)` — label 10/MUTE uppercase, value 22/semibold,
sub 11/MUTE, all three truncate with ellipsis. Empty data renders `—`, never `0`.

`pill(text,color)` — 20 px tall, 12.5 text, fill = color at 14 % alpha, dot 6 px.

`bar(frac|indeterminate,color)` — 4 px tall, radius 2. Updates and hops both use the
indeterminate variant (three moving dashes); a fake `elapsed/70` value is a lie and is
removed.

Buttons, 6 states each (see `ui-redesign-v0.5.md` §5): default / hover / focus-visible /
pressed / disabled / loading. Disabled must visibly dim **and** keep its label readable.

## 6. Copy rules

- UI language is English (existing). Docs and chat stay Indonesian.
- A button says what it does: `Update to v0.4.6`, not `v0.4.5 → 0.4.6`.
- Never claim work that did not happen: `checking…` ≠ `up to date`.
- Numbers always carry a unit or a window: `24 h`, `3 m ago`, `11.7 MB`.
