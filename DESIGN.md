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
