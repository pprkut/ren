<!--
SPDX-FileCopyrightText: Copyright 2026  Heinz Wiesinger, Amsterdam, The Netherlands
SPDX-License-Identifier: GPL-3.0-or-later
-->

# 0022 — Painting only the article view's changed rows

**Status:** accepted (2026-12-12). For
[#102](https://github.com/pprkut/ren/issues/102).

## Context

The article view painted every frame whole (0004, 0010). Selecting text
calls for a frame on every pointer move, and at 2500×1848 pixels on a
laptop each frame took 12 ms to paint, so ren used a whole core and the
selection lagged behind the pointer. 0.1.0 (Blitz 0.3.0-beta.4) lagged
the same way; another, faster laptop didn't, under Wayland or XWayland.

Measured with timing logs while dragging a selection, per frame (median
of 180):

| Styling and layout | Painting | Handling a pointer move |
|---|---|---|
| 0.07 ms | 11.9 ms | 0.05 ms |

Pointer moves already merged into one frame (1.2 moves per frame), so
handling fewer of them wouldn't have helped. Of the painting, generating
Blitz's drawing commands takes about 0.4 ms. The rest is the renderer's
(`anyrender_vello_cpu`), for the whole view, while a selection that grows
by a line changes a few rows.

## Alternatives

- **Find the changed area from the selection:** the rows between the
  old and the new end of the selection. Cheap, but only for selecting;
  hover styles and images loading during a drag would need their own
  handling.
- **Paint a band with Blitz's offset arguments:** `paint_scene` takes a
  height and an offset, but an offset can only move the document down,
  and Blitz would still generate the commands for the whole view.
- **Compare the drawing commands of two frames:** record each frame's
  commands (`anyrender::Scene`), compare them with those of the frame
  the buffer holds, and paint only the rows between the first and the
  last command that differ. It works for any change, not only the
  selection.

## Decision

The view records each frame's commands, through the same painter that
draws the selection in ren's colour, and keeps the last two: the window
takes turns with two frame buffers (0016, "The article's frames go while
a page is shown"), so the buffer about to be painted holds the frame
before last. The window tells `HtmlView::render` how old the buffer is.
If the commands are the same, nothing is painted. If they differ, the
rows between the first and the last differing command are painted
again: the renderer is resized to those rows, and only the commands that
reach them are replayed into it, moved up, straight into those rows of
the buffer. A command's reach is its shape's bounds, a stroke's with
its miter, a glyph run's with an em and a half around the glyphs, a box
shadow's with three times its blur, and a layer's its clip.

The whole view is still painted, directly as before, when the buffer is
new or of another size, after the view was resized, when the changed
rows are more than three quarters of the view (replaying most of the
recording is slower than painting directly), and when either frame has
a layer with a filter: a blur spreads a change beyond the command's
bounds.

## Consequences

- At 2500×1848 with a scale of 2, in a release build without a display
  (a long article, 120 pointer moves that change the selection): 13.7 ms
  per frame painted whole, 1.1 ms by rows (medians; 90th percentiles
  17.2 and 1.8 ms).
- Every frame now costs the recording too, about 0.4 ms at that size,
  and a little memory for the two recordings while the article is shown
  (they go with the renderer).
- After the view is painted by rows, the renderer's buffers have the
  size of those rows; the next full frame makes them for the view's size
  again.
- A test compares each frame painted by rows with the whole view painted
  for the same input, byte for byte, as the pointer moves over boxes
  whose colour or blurred shadow changes on hover. It uses boxes, not
  text, because CI has no system fonts.
- Slint still draws the whole image into the window for every frame,
  which isn't measured here; if that turns out to be the next bottleneck,
  it is a question of its own.
