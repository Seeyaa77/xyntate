# xyntate — taste & vetoes

Owner: Rina. Read this before adding any control to the GUI.

## What this product is
A local utility a developer leaves open on a second monitor while working: one dense
table of traffic, one number that matters (is it working), and a proxy address to paste
into another tool. It is a *console*, not a dashboard and not a landing page.

## Vetoes (do not ship these)
- Purple/blue gradients, glassmorphism, "aurora" backgrounds, neon glows.
- A card that exists only to hold a number nobody acts on.
- Two buttons that do the same thing, or a toggle with no backend.
- Any control that is drawn but cannot be reached with Tab/Enter.
- Fake progress. If the work has no measurable fraction, it is indeterminate.
- Emoji as icons. 20×20 px inline SVG/painter strokes only, 1.5 px, same color as label.
- Sentence-case essays in the UI. Labels ≤ 24 chars, tooltips carry the detail.
- Confirmation dialogs for reversible actions; no dialog for the destructive one either
  (update) — use an inline popover with the consequence written in it.

## Taste
- One primary action per screen. Header primary = the update (rare, time-sensitive).
  `Rotate IP` is frequent but secondary, so it lives as a ghost button next to the
  WARP status it affects.
- Density over airiness: 12 px gutters, 26 px table rows, but never smaller than 11 px text.
- The most-needed string in the app is `http://127.0.0.1:20129/v1` — it must be copyable
  in one click from the first screen, in 13 px mono, not 10.5 px grey in a footer.
- Honest emptiness: `waiting for traffic — send a prompt`, `reconnecting…` keep the last
  snapshot on screen. Zeroing every card on a 5 s poll timeout is a lie about the system.
- Failure states name the cause in ≤ 90 chars and keep the retry one click away.
- Motion budget: 200 ms fade for value changes, 1 pulse/s for the health dot. Nothing else.

## Terminology (fix the collision for good)
| Place | Old label | New label |
|---|---|---|
| Header/tab action | `Rotate IP` | `New exit` (proxy hop) |
| Cloudflare tab | `Connect/Disconnect` | `Reconnect WARP` / `Stop WARP` |
| Version chip | `v0.4.5 → 0.4.6` | `Update to v0.4.6` |

One word, one meaning: *exit* = the IP the proxy leaves through; *hop* = one rotation;
*WARP* = the Cloudflare tunnel.
