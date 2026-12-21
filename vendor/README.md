# Vendored GPUI (Windows RTL glyph-order fix)

Two crates copied from `zed-industries/zed` at the rev Fern pins (see
adaptation 6 for the one declared non-verbatim trim),
with one upstream fix applied on top. Wired in through `[patch]` in the root
`Cargo.toml`; every other Zed crate still comes from git at the same rev.

**Delete this directory and the `[patch]` section when Fern raises its GPUI
pin to a rev that includes the fix.**

## Source

- Upstream: https://github.com/zed-industries/zed
- Pinned rev: `56934ec0560bce8929025497411de7f5322fb6ca` (October 2026)
- Copied: `crates/gpui` → `vendor/gpui`, `crates/gpui_windows` →
  `vendor/gpui_windows`, including each crate's `LICENSE-APACHE`
  (Apache-2.0, unchanged).
- Fix: zed PR #67281, "gpui_windows: Fix reversed RTL text in DirectWrite
  glyph runs", merge commit `4a587c2f844b5c17722844412e7441d64ca085f4`
  (3 Dec 2026). https://github.com/zed-industries/zed/pull/67281

## Why

At the pinned rev, `DrawGlyphRun` in `gpui_windows` ignored
`baselineOriginX`/`bidiLevel` and painted every glyph run left-to-right, so
Arabic/Hebrew text on Windows rendered reversed with disconnected letter
forms (verified on a real Windows machine, Dec 2026). The upstream fix
places RTL glyphs from the baseline origin, orders runs split by style
boundaries visually, replaces the forward-only `ClusterAnalyzer` with
`glyph_utf16_start_indices`, makes `StringIndexConverter` order-independent,
and stops `LineLayout::split_at` assuming glyph byte indices ascend.

Upstream files touched by the PR: `crates/gpui/src/platform.rs`,
`crates/gpui/src/text_system/line.rs`,
`crates/gpui/src/text_system/line_layout.rs`,
`crates/gpui_apple/src/text_system.rs`,
`crates/gpui_web/src/run_replacements.rs`,
`crates/gpui_wgpu/src/cosmic_text_system.rs`,
`crates/gpui_windows/src/direct_write.rs` (739 insertions, 277 deletions).

## Adaptations (deviations from the upstream diff)

1. **`ShapedRun::glyphs` stays `Vec<ShapedGlyph>`.** Upstream changed the
   field to a new `ShapedGlyphs` wrapper type, which also required touching
   `gpui_apple`, `gpui_wgpu`, and `gpui_web`. Those crates still come from
   git at the pinned rev here and construct `glyphs: vec![...]`, so adopting
   the wrapper would break macOS/Linux/WASM builds or force vendoring three
   more crates. Instead the same split algorithm lives in
   `split_glyphs_at_index` in `line_layout.rs`, classifying index order by
   scanning instead of caching it in the wrapper. `platform.rs`,
   `gpui_apple`, `gpui_wgpu`, and `gpui_web` hunks are therefore not applied;
   their behavior is unchanged.
2. **Tab-glyph handling ported whole.** Upstream's base already had tab
   handling inside `DrawGlyphRun` (invisible space glyphs at
   `HitTestTextPosition` metrics, so `LineLayout` can map tab byte indices
   to caret positions) and the fix only repositioned it visually; the
   pinned rev has no tab handling at all, so the whole branch is ported
   here, adapted to the `Vec` glyphs type: `RendererContext` gains the
   `layout` reference the hit test needs, zero-glyph runs are inspected
   for tabs instead of returning early, and tab runs go through
   `push_run` with their visual left edge. Without this, tabs in mixed
   RTL text drop out of the layout (CI test
   `rtl_runs_are_laid_out_in_visual_order`, case `a\tאב\tb`). The same
   port includes upstream's incremental tab stop in `layout_line`: tabs
   advance to stops of four spaces in the initial font (cached per
   font/size in `tab_intervals`, applied via `SetIncrementalTabStop`),
   because DirectWrite's default stop inflated the same test case's layout
   width to 137.4px against the native 62px.
3. **`glyph_utf16_starts` is copied (`to_vec`)** before the glyph closure in
   `DrawGlyphRun`, because the scratch borrow and the index-converter borrow
   both go through `RendererContext` in this base. One small allocation per
   glyph run on Windows.
4. **Cargo.toml expansion.** `workspace = true` inheritance does not exist
   outside the Zed workspace, so both vendored manifests expand every
   workspace dependency to the exact definition from Zed's root `Cargo.toml`
   at the pinned rev. Internal Zed crates (`collections`, `gpui_macros`,
   `gpui_shared_string`, `gpui_util`, `http_client`, `scheduler`, `sum_tree`,
   `bench_metrics`, `refineable`, `util_macros`, `reqwest_client`) resolve
   from git at the pinned rev; `gpui` inside `gpui_windows` resolves to
   `../gpui`. `edition`/`publish` are inlined, the `[lints] workspace`
   section is dropped, and both crates are excluded from the Fern workspace
   members so their examples/benches/dev-dependencies stay out of Fern's
   `--all-targets` builds.
5. **Tests adapted, not dropped.** Upstream's DirectWrite tests
   (`test_cluster_map`, `splitting_an_rtl_run_preserves_visual_order`,
   `rtl_runs_are_laid_out_in_visual_order`,
   `test_cluster_map_handles_rtl_clusters`,
   `test_string_index_converter_handles_descending_utf16_indices`) are ported
   to this base's `DirectWriteTextSystem::new(None)` constructor; the split
   tests in `line.rs`/`line_layout.rs` are adapted to the `Vec` glyphs type.
   Because the vendored crates are excluded from the Fern workspace,
   `cargo test --workspace` does not run these tests; CI runs them in an
   explicit Windows step (`cargo test --manifest-path
   vendor/gpui_windows/Cargo.toml --locked`). `gpui_windows` therefore
   carries its own `Cargo.lock`, pruned from the Fern root lock so versions
   match the workspace build (a few macOS-only transitive versions differ;
   they are not built on Windows), plus the root manifest's `async-task`
   crates-io patch so standalone resolution matches. A real Windows
   machine remains the visual judge.
6. **`gpui` examples/benches/docs trimmed.** `vendor/gpui/examples`
   (5.0 MB, mostly a demo gif), `benches`, and `docs` are deleted, with
   their `[[example]]` manifest entries; `src`, `tests`, `resources`, and
   licenses are kept whole. Nothing in the Fern build uses them. This is
   the only non-verbatim part of the copy.
7. **`gpui_windows` depends on `gpui` with `default-features = false`.**
   The upstream workspace definition it expands did not enable gpui's
   default features; a plain path dependency would have, pulling in
   `windows-manifest` unintentionally. (`gpui_platform` enables
   `windows-manifest` explicitly on Windows, as upstream does.)

9. **RTL paragraph direction (local, not upstream).** The upstream fix
   orders glyphs within a line but leaves paragraph direction LTR: wrapped
   Arabic rows were cut from the logical end, painted in reverse row
   order, and clipped at the right edge (verified on Windows, 21 Dec
   2026). Local additions in `vendor/gpui`: `is_rtl_paragraph` (first
   strong character) in `text_system/line_layout.rs`; RTL wrapped lines
   choose segments in logical order and build a synthetic segment-major
   layout (`rtl_wrapped_layout`); `ShapedLine`/`WrappedLine` paint treats
   Left alignment as paragraph start, i.e. right for RTL paragraphs
   (`text_system/line.rs`); Hebrew/Arabic ranges added to
   `LineWrapper::is_word_char` so wrapping does not break mid-word.
   LTR paragraphs take the unchanged paths. Caret/click/selection
   geometry applies the same right-align offset paint uses
   (`WrappedLine::position_for_index_in_width` and friends in
   `text_system/line.rs`, wired through the Fern text editor and GPUI's
   text element); full bidi editing remains a known limit below.

## Known limits (upstream's own)

This fixes glyph **order**, not full bidirectional editing: caret movement,
selection, split widths, and decorations inside RTL spans can still be
wrong, and individual glyph origins can differ from DirectWrite's native
positions. Full Arabic/RTL remains separate V1 work.
8. **Standalone-test compile fixes.** The first CI run of the Windows
   test step failed to compile: `window.rs` implements
   `PlatformWindow::render_to_image` under `cfg(any(test,
   feature = "test-support"))`, but the trait method in vendored `gpui`
   is behind gpui's own `test-support` feature, which a standalone
   `gpui_windows` test build did not enable; and the ported DirectWrite
   test used `DWRITE_TEXT_METRICS`/`DWRITE_FONT_STRETCH_NORMAL` without
   importing them in `mod tests`. Fixes: a dev-dependency on the local
   `gpui` with `features = ["test-support"]` in
   `vendor/gpui_windows/Cargo.toml` (test builds only), and the two
   missing imports. No runtime behavior changes.

10. **Vendored `gpui` test fixtures adapted.** Trimming `examples/` (item 6)
    removed files three upstream tests referenced: the EXIF JPEG in
    `platform.rs` and the IBM Plex Sans / Lilex fonts in
    `svg_renderer.rs`. The EXIF case is now generated in-test (16x32 JPEG,
    EXIF orientation 3 spliced in); the SVG tests load Fern's bundled
    IBM Plex Sans / IBM Plex Serif from the repo `assets/fonts/` instead,
    with the two Lilex-specific assertions adapted (a Serif-only glyph for
    emoji-font selection, fallback-name assertion for monospace). No
    production code changes. CI runs the vendored `gpui` text/RTL unit
    tests in an explicit step (`cargo test --manifest-path
    vendor/gpui/Cargo.toml --locked --lib -- rtl paragraph`), since the
    workspace test run excludes the vendored crates.

11. **`TextAlign::PhysicalLeft` (local, not upstream).** Item 9 made
    `Left` mean paragraph start, so an Arabic task title in the task
    list painted at the right edge; the list must start at the left
    whatever the title's language, while the opened task's detail keeps
    paragraph-direction alignment. Smallest opt-in mechanism: a new
    `TextAlign::PhysicalLeft` variant (`style.rs`) plus
    `Styled::text_left_physical` (`styled.rs`); `paragraph_align` in
    `text_system/line.rs` leaves it untouched and paint treats it like
    `Left`, so existing `Left` callers (editor, detail, canvas) are
    unchanged. Caret/click/selection geometry gained align-aware
    variants (`WrappedLine::*_in_width_aligned`, old methods delegate
    with `Left`; `row_align_offset` now resolves Center/Right too), and
    the text element (`elements/text.rs`) stores the alignment captured
    at layout time so `TextLayout` hit-testing matches paint. Fern uses
    it only for task rows (`row_layout::title`, list title links, and
    the list's inline title editor via
    `TextInput::with_physical_left_alignment`). When the vendor
    directory is deleted, re-express those call sites with whatever
    upstream alignment API then exists.
12. **Trailing space hangs instead of wrapping (local, not upstream).**
    Typing a space at the end of a full editor row moved the last word
    to the next row (it looked like text disappearing), and typing the
    next letter moved it back, because both wrap paths treated the
    overflowing space glyph as the wrap trigger and broke at the last
    word's start. `compute_wrap_boundaries` and `rtl_wrapped_layout`
    in `text_system/line_layout.rs` now never break on a space glyph;
    the next word character triggers the boundary at its own start.
    Verified by unit tests for LTR, RTL, and mixed trailing spaces.
13. **Mixed-direction caret/click/selection geometry (local, not
    upstream).** Glyph direction is now read from logical neighbours in
    `line_layout.rs` (visual neighbours belong to the other segment at a
    direction boundary, which put the end caret of a Latin word in an
    Arabic-first line inside the word); `x_for_index` matches the glyph
    exactly instead of the first visual index `>=` it; closest-index is
    restricted to the clicked wrapped row; wrapped-row caret x is
    measured from the row's wrap-boundary glyph. `WrappedLine::
    selection_spans` (`line.rs`) returns one span per visual segment so
    a selection crossing a direction boundary does not paint one
    rectangle over unselected glyphs.
14. **RTL paragraph base direction on Windows + stable selection spans
    (local, not upstream).** `gpui_windows` never set DirectWrite's
    reading direction, so every line was an LTR paragraph: in an
    Arabic-first line a Latin word typed after the Arabic appeared to
    its right, as if typed before it. `layout_line` now sets
    `DWRITE_READING_DIRECTION_RIGHT_TO_LEFT` (with physical-left text
    alignment, so glyph x still starts at 0 in visual order) when
    `gpui::is_rtl_paragraph` — now public so both crates share the
    first-strong-character rule — says the paragraph is RTL, and
    normalizes a negative glyph origin back to 0.
    `WrappedLine::selection_spans` visits glyphs in visual order
    within each row regardless of run delivery order, so a selection
    cannot flicker or paint zero-width/wrong spans while dragging.
