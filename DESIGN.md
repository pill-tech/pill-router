---
version: alpha
name: pill.dev
description: Agentic swarm development harness. Every stroke is a pill. Ink ground, Paper type, one red dose of Signal.
colors:
  primary: "#121311"
  ink: "#121311"
  ink-2: "#1D1E1B"
  ink-3: "#2A2B27"
  ash: "#9FA197"
  paper: "#F4F4F1"
  paper-2: "#E7E7E2"
  graphite: "#5A5C54"
  signal: "#FF4019"
  signal-deep: "#C42B08"
  border-dark: "#2A2B27"
  border-light: "#D9D9D2"
typography:
  display:
    fontFamily: Instrument Sans
    fontSize: 72px
    fontWeight: 600
    lineHeight: 1
    letterSpacing: "-0.03em"
  h1:
    fontFamily: Instrument Sans
    fontSize: 48px
    fontWeight: 600
    lineHeight: 1.05
    letterSpacing: "-0.025em"
  h2:
    fontFamily: Instrument Sans
    fontSize: 32px
    fontWeight: 600
    lineHeight: 1.15
    letterSpacing: "-0.02em"
  h3:
    fontFamily: Instrument Sans
    fontSize: 22px
    fontWeight: 600
    lineHeight: 1.25
    letterSpacing: "-0.01em"
  body-lg:
    fontFamily: Instrument Sans
    fontSize: 19px
    fontWeight: 400
    lineHeight: 1.5
  body:
    fontFamily: Instrument Sans
    fontSize: 16px
    fontWeight: 400
    lineHeight: 1.55
  small:
    fontFamily: Instrument Sans
    fontSize: 13px
    fontWeight: 500
    lineHeight: 1.4
  code:
    fontFamily: JetBrains Mono
    fontSize: 14px
    fontWeight: 400
    lineHeight: 1.55
  app-title:
    fontFamily: Instrument Sans
    fontSize: 24px
    fontWeight: 600
    lineHeight: 1.25
    letterSpacing: "-0.015em"
  app-figure:
    fontFamily: Instrument Sans
    fontSize: 26px
    fontWeight: 600
    lineHeight: 1.2
    letterSpacing: "-0.015em"
  app-section:
    fontFamily: Instrument Sans
    fontSize: 16px
    fontWeight: 600
    lineHeight: 1.4
  app-body:
    fontFamily: Instrument Sans
    fontSize: 14px
    fontWeight: 400
    lineHeight: 1.45
  app-small:
    fontFamily: Instrument Sans
    fontSize: 13px
    fontWeight: 400
    lineHeight: 1.4
  app-meta:
    fontFamily: Instrument Sans
    fontSize: 12px
    fontWeight: 500
    lineHeight: 1.35
rounded:
  none: 0px
  md: 12px
  pill: 999px
spacing:
  xs: 4px
  sm: 8px
  md: 16px
  lg: 24px
  xl: 40px
  2xl: 64px
  section: 160px
components:
  page-dark:
    backgroundColor: "{colors.ink}"
    textColor: "{colors.paper}"
    typography: "{typography.body}"
  page-light:
    backgroundColor: "{colors.paper}"
    textColor: "{colors.ink}"
    typography: "{typography.body}"
  surface-dark:
    backgroundColor: "{colors.ink-2}"
    textColor: "{colors.paper}"
    rounded: "{rounded.md}"
    padding: 24px
  surface-light:
    backgroundColor: "{colors.paper-2}"
    textColor: "{colors.ink}"
    rounded: "{rounded.md}"
    padding: 24px
  control-dark:
    backgroundColor: "{colors.ink-3}"
    textColor: "{colors.paper}"
    rounded: "{rounded.pill}"
    padding: 8px
  text-secondary-dark:
    backgroundColor: "{colors.ink}"
    textColor: "{colors.ash}"
  text-secondary-light:
    backgroundColor: "{colors.paper}"
    textColor: "{colors.graphite}"
  button-primary:
    backgroundColor: "{colors.signal}"
    textColor: "{colors.ink}"
    typography: "{typography.body}"
    rounded: "{rounded.pill}"
    padding: 12px
    height: 44px
  button-primary-hover:
    backgroundColor: "{colors.paper}"
    textColor: "{colors.ink}"
    rounded: "{rounded.pill}"
  button-secondary:
    backgroundColor: "{colors.paper}"
    textColor: "{colors.ink}"
    typography: "{typography.body}"
    rounded: "{rounded.pill}"
    padding: 12px
    height: 44px
  button-on-light:
    backgroundColor: "{colors.ink}"
    textColor: "{colors.paper}"
    typography: "{typography.body}"
    rounded: "{rounded.pill}"
    padding: 12px
    height: 44px
  link-dark:
    backgroundColor: "{colors.ink}"
    textColor: "{colors.signal}"
  link-light:
    backgroundColor: "{colors.paper}"
    textColor: "{colors.signal-deep}"
  code-block:
    backgroundColor: "{colors.ink-2}"
    textColor: "{colors.paper}"
    typography: "{typography.code}"
    rounded: "{rounded.md}"
    padding: 20px
  signal-field:
    backgroundColor: "{colors.signal}"
    textColor: "{colors.ink}"
    typography: "{typography.h2}"
---

## Overview

pill.dev is an agentic swarm development harness: one harness dispenses many coding agents
and runs them in parallel. The identity takes the name literally. **Every stroke is a pill**:
the wordmark is drawn from round-capped strokes of one width, the `p` carries a two-tone
capsule in its descender, and that capsule, given a face, is Glossy Buddy: the mascot and app
icon. One harness, many doses.

The look is clinical and exact, not playful: a dark Ink ground, Paper type, and a single
dose of Signal red. Nothing glows, nothing has a gradient, nothing floats. Surfaces separate by
a small step in tone. Controls are full pills; panels have a quiet 12px corner.

Marks: the wordmark (the logo), Glossy Buddy (mascot and app icon, `logo/mascot/`), the
buddy + wordmark lockup for first contact (`logo/lockup/`), and the geometric capsule as a
minimal secondary mark. Glossy Buddy has no cheek blush (a clean porcelain face) and every
buddy, icon and lockup file has true alpha. Assets: `logo/`, `favicon/`, `social/`. Never redraw
the wordmark in a font or the buddy by hand. Full rules: `BRAND.md`.

## Colors

- **Ink (#121311):** the ground. Default background for product, docs, slides and social.
  About 70% of any composition.
- **Ink 2 (#1D1E1B) / Ink 3 (#2A2B27):** one and two tone steps up from Ink, for panels,
  code blocks and controls. Use these instead of borders or shadows.
- **Ash (#9FA197):** secondary text on Ink (7.1:1).
- **Paper (#F4F4F1):** type on Ink, and the light ground. About 25%.
- **Paper 2 (#E7E7E2):** a tone step on Paper. **Graphite (#5A5C54):** secondary text on Paper (6.2:1).
- **Signal (#FF4019):** the dose. The capsule, the primary action, one highlight. About 5%,
  never more than one Signal thing per view besides the logo. 5.3:1 on Ink. On Paper it is
  3.2:1, so it never sets text on Paper.
- **Signal Deep (#C42B08):** Signal for links and small text on Paper (5.2:1).

Text on a Signal field is always Ink (5.3:1), never Paper (3.2:1).

## Typography

The wordmark is custom lettering and is never typed. Everything else uses two families:

- **Instrument Sans** (OFL) for display, headings and text. Headings are 600 with tight
  tracking; text is 400 at 16-19px with 1.5-1.55 line height, 45-75 characters a line.
  Sentence case everywhere. No all-caps labels, no letter-spaced small caps.
- **JetBrains Mono** (OFL) only for code, commands, file paths and terminal output. Never for
  labels, captions or decoration.

Five sizes do the work on any one page. Display is reserved for one statement per view.

## Layout

An 8px base. Generous section spacing (160px on desktop, 96px on phones). One pair of equal
outer margins per page. Left-aligned by default; centre at most one moment. Large things go
large: a statement in display type or a single field of Signal does more than a grid of cards.

## Elevation & Depth

Flat. No drop shadows on things at rest, no glows, no glass or blur. Depth is a tone step
(Ink to Ink 2 to Ink 3, or Paper to Paper 2). Only real overlays (menus, dialogs) may cast a
small, neutral shadow. Glossy Buddy's drawn gloss is the single exception and stays inside the
supplied mascot files; never borrow it for UI.

## Shapes

The capsule is the brand's one shape. Buttons, tags, toggles and progress bars are full pills
(999px). Panels and code blocks use 12px. App-icon tiles use a 22.5% corner. Strokes in
illustrations and diagrams are round-capped and one weight, like the wordmark. No other
decorative shapes, blobs or gradients.

## Components

`button-primary` is Signal with Ink text and the only Signal control on screen.
`button-secondary` is Paper with Ink text. On light pages the main button is Ink with Paper
text (`button-on-light`). Links are Signal on Ink and Signal Deep on Paper. Code sits in
`code-block` on Ink 2. A `signal-field` (a whole section in Signal with Ink type) may appear
once per page as its loudest moment.

## App screens

The pill-router portal (`web/`) is an Operate surface in the **Achromatic ledger** style: answers
first, plain sentences in ink, Signal kept for the one number that matters.

- **Brand mark:** the portal's top-left mark (sidebar, phone top bar, sign-in screen) is the
  `pill router` lockup: Glossy Buddy with the `pill router` wordmark, from
  `web/public/brand/pill-router-lockup-on-dark.svg` and `pill-router-lockup-on-light.svg`
  (wordmark-only: `pill-router-wordmark-on-{dark,light}.svg`). Its accessible name is
  "pill router". 28-32px tall in the sidebar and top bar, 40px on sign-in. Nothing sits beside it:
  no "router" chip, no product name in text. The favicon and small buddy is
  `web/public/favicon.svg`.
- **Type scale (app):** 12px meta and axis text, 13px secondary, 14px body and rows, 16px section
  heads, 24px screen titles, 26px figures. The lead answer on each screen is `h2` (32px; 26px on
  phones). Nothing under 12px. Figures use tabular numerals in Instrument Sans; JetBrains Mono only
  for model names, IDs, keys, URLs and config.
- **Borders:** a 1px rule separates rows and frames controls: `border-dark` (#2A2B27) on Ink,
  `border-light` (#D9D9D2) on Paper. A rule or a tone step, never both, and never a shadow at rest.
- **Shell:** open plane. A 236px labelled sidebar on the page ground, no top bar. At 768px and
  below it folds into a 48px top bar with the screen name and a menu button that opens a full-screen
  nav sheet.
- **Signal budget:** the lead answer figure, the runway chart's main line, focus rings and critical
  dots. Buttons are Ink on Paper (light) or Paper on Ink (dark) pills, never Signal-filled.
- **Control start-edge alignment:** the outer box edge of every button, pill, picker and input sits
  flush with the left edge of the heading or label above it. No negative inline-start margins.
  In the sidebar the brand lockup, the group labels, the nav pills' outer boxes and the footer
  controls all start on the sidebar's own padding edge; nothing gets an extra inline-start inset.
- **Pickers:** one segmented row. On phones, a picker with more or longer names than one row holds
  (the five providers in Add account) becomes separate pills that wrap with 8px gaps, no track
  behind them, flush with the label above; the chosen one is filled like a primary button.
- **Touch targets:** on touch, every control takes a 44x44 tap. Phones grow the controls themselves
  to 44px; coarse pointers at desktop widths keep the desktop look and add an invisible `::after`
  hit box that never overlaps a neighbour's (so the tablet sidebar nav gap is 10px, not 2px, and
  stacked or wrapped controls whose boxes reach 8px each sit 16px apart). Text fields take no
  `::after`, so they grow to 44px on both. An inline link in prose grows its tap height with block
  padding, so the line keeps its height.
- **Light and dark** both ship; the sidebar footer toggles them and the choice persists, defaulting
  to `prefers-color-scheme`.
- **Capacity grammar:** every quota bar says three things with no new colour. Solid ink (`--tx`) is
  what can be spent now (`usable_now_pct`); a hollow 1.5px `--mu` outline with a 45° `--mu` hatch is
  quota that exists but is out of reach (a full 5h window, a sign-in, a lock); the track is spent.
  Nothing spendable means no solid ink at all, never an average. Bars are 6px for the 5h window
  ("Now") and 8px for the week. A provider's pool strips give each enabled account a segment sized
  by `tier_weight / total_weight`, in the same order on both strips, so account N lines up. An
  account never polled draws no ink at all and reads "Not checked yet".
- **Account states:** four glyphs with plain words: `●` Ready (muted "Low" when nearly spent),
  `◐` Waiting on 5h, `○` Week spent, Month spent or Group spent, `⊘` Needs sign-in, Locked or
  Disabled. Only a needed sign-in takes a Signal glyph. A poll older than 15 minutes mutes the row's solid ink to
  Ash and shows its age (the row's own `is-stale` modifier; the rest of the row keeps its type).
  A model group out for its week reads "spent"; one behind a full 5h window reads "waiting"; one a
  provider flag holds back with weekly room left reads "unavailable".
- **Weekly and monthly plans:** a plan is named after the long window that meters it. A Grok plan
  metered by the month reads "Month" in its row and drawer, "Month left" in the provider header,
  "Month spent" in the row, the Wall and the drawer, and "Month refills" in the forecast, never
  "Week". A provider with both kinds says "Quota left", and "Quota spent" where one label stands
  for both. A skipped month reads "Out of quota (Monthly)".
- **Resting:** an account its operator set to Rest (and not disabled, needing sign-in or locked)
  reads `⊘ Resting` in the muted ink, never Signal. It is read from the routing priority or the
  `rest` binding, never from the quota state. It draws no solid ink on either bar; its weekly room
  is hollow and hatched (trapped). It never carries Next, and in Wall mode it sits in its own
  collapsed Resting group, never under Ready. The provider summary counts it ("2 resting").
- **Routing priority:** set in the account drawer with four wrap-safe pills (Use first · Normal ·
  Save for last · Rest; a pill group, not a radio group, so arrow keys never change it; a click,
  Space or Enter does) and one muted line on how it applies: new sessions follow it, running
  sessions stay put until they end or fail over, and Rest moves them at once. Rows carry a
  quiet `tag-mu` pill for Use first or Save for last (12px, never Signal); Normal and Rest carry
  none (Rest reads in the state column).
- **Account health:** a row whose account is not healthy carries one state chip beside its plan
  and priority tags: `Broken · <reason>` (the critical tag, Signal dot), `Suspect · <reason>`
  (ink outline), `Unverified` (quiet muted tag); healthy shows nothing. Reasons read in plain words
  (Never served, Stopped serving, Whole domain out, Needs sign-in, Needs verification, Test turn
  failed), never as codes. A broken account the router excludes reads `Excluded` in the state
  column and the drawer header (muted, never Signal, like Resting), never Ready; it draws no solid
  ink on either bar (its room is hollow and hatched), never carries Next, sits in its own collapsed
  Excluded group in Wall mode, and is never counted as available. A broken account that is only
  flagged (`[health] enforce = false`) keeps its quota state and bars. A drained
  Workspace domain is one notice above the list (`Whole domain out` · domain · plan · accounts ·
  since), never one alert per seat. The drawer's Health section is labelled rows (State, Reason,
  Since, Last served, Attempts, Domain, Routing, Last test turn, Next test) with a "Run test turn"
  button only where the provider has a probe.
- **Direct Grok connection:** a Grok account connected straight to xAI that the router can't use that way
  carries one critical tag on its row, beside the plan: `Grok CLI too old` or `Bad sign-in file`. Its
  drawer says what to do about it under Last error. It reads `Excluded` in every way a broken account
  the router excludes does.
- **Questions before a switch goes on:** a switch whose on position carries a risk asks first, in the
  shared confirmation. The title names the account, the button repeats the title's verb, and the focus
  starts on Cancel. Turning it off never asks.
- **Next:** the badge marks the router's `route_rank` 0 (0-based: 0 is the next account served).
- **Account rows:** one flat four-column row per account (who, 5h and week bars, state, one
  action); every provider, whatever its size, opens as a Wall grouped by state, every group
  collapsed to its title, count and first return, with a Wall | List toggle. Disabled accounts
  sit in their own Disabled group (no return time), never under Needs sign-in or locked.
  Details open in a 400px side drawer (a full-width sheet on phones).
- **Runway and provider names:** a runway under a day reads in hours (`< 1h`, `5h`, `22h`), from a
  day on in days (`3.8 days`). A provider whose demand sits on one model group is named with it,
  e.g. "Antigravity (Gemini)", in the headline, the secondary figures and the strip.
- **Login end (Claude Code):** the drawer has one row, `Login ends` · `9–12 Jan · estimated` (no
  `estimated` when Anthropic gave the date). From a week before the first of those days it also
  offers "Sign in again", a plain pill: the account still works. The overview has one alert for all
  such accounts ("29 Claude logins end soon", with the days), below what is out now (sign-ins,
  verifications, low credit, broken accounts); a single account is named, and its button opens its
  sign-in. Its dot, and that of its line in the activity log, is ink: a warning, not a fault. The days
  stay on one line and drop under the text when both don't fit. No count includes them.
- **Activity log:** newest first, one ledger row per event: a 6px dot, the router's plain-English
  summary and a relative time (the exact time on hover). The dot is muted for information, ink for
  a warning, and Signal only for an error or a sign-in alert (but ink for logins that end soon). Raw
  details, codes and payloads are never shown. Overview's "Recent activity" shows 15 with wrap-safe
  pill filters (All, Switches, Quota locks, Resets, Paid API, Sign-ins, Controls, Health); the account
  drawer shows that account's last 10. "Show more" pages back.
- **What-if:** under the forecast's horizon and filters, a Demand segmented control (Normal · 1.5× ·
  2×) and a collapsible "Take accounts offline" pill strip, scoped to the provider shown. While any
  of them (or a previewed reset) is on, one flat panel (1px rule, `s1` tone, no shadow) leads with a
  headline in covered hours ("+10h covered · −$38 paid API"; paid API only when there is any), a
  muted line on what it is compared with ("Compared with the live forecast", or "…with the same
  what-if without this reset" when a previewed reset joins a demand or offline change), and keeps
  three figures apart: **First short hour** (when subscriptions first
  fall short, before → after), **Covered hours** (hours short across the whole horizon, gained or
  lost) and **Paid API** (before → after). A what-if that fails says so in plain words instead of
  showing the last one's figures. "Reset what-if" goes back to the live forecast. With no
  reset previewed the chart draws one line, never a "with resets" comparison.
- **Preview reset:** each banked reset row has a bordered "Preview reset" button beside "Use reset".
  It asks the router for a dry run (nothing is spent, no confirmation), but only once a read-only
  forecast has shown the router understands one; an older router would spend the reset, so it
  reads "Previewing a reset needs a newer router." and nothing is sent. A reply that is not a dry
  run is an error, never a preview. It shows the same figures inline over the planner's horizon
  (labelled with it, e.g. 14d), a covered-hours headline when the reset would apply now (the
  router's own sentence otherwise), an On hold or "Can't be used right now" tag when that applies,
  and a "Show on chart" pill that charts the reset against the same forecast without it. A policy
  change on the row closes the preview. "Use reset" still confirms.

## Do's and Don'ts

- Do use the supplied logo files; pick lockup, wordmark or buddy first, then the variant named
  for the background.
- Do use the lockup for first contact (header, README top, covers, social), the wordmark alone
  when the buddy is already in view, and the buddy alone in square spaces (icon, favicon, avatar).
- Do keep two stroke widths (2s) of clear space around the wordmark, lockup and capsule.
- Do keep Signal to the capsule, one action and at most one highlight.
- Don't set "pill.dev" in a font, change its letter spacing, or capitalise it.
- Don't recolour the descender capsule to anything but Signal (or Ink on Signal, or seamed in one colour).
- Don't rotate the capsule to another angle, stretch it, or outline it.
- Don't put the geometric capsule next to the wordmark; the descender already carries it. The
  only pairing is the supplied buddy lockup; never re-space or rebuild it.
- Don't give Glossy Buddy cheek blush, recolour it, stretch it, or put a box behind it.
- Don't add shadows, glows, gradients, bevels or 3D to any mark.
- Don't use Signal for body text on Paper; use Signal Deep.
