# ShaderPaint — design (approved 2026-11-26)

A Photoshop-style image editor where the editing operations are **HLSL shaders**. Windows only.
Not a viewer with a filter: a layered, non-destructive editor (layers, masks, selections, brushes, canvas ops, undo).

## Core idea: shaders are layers

The document is a stack of layers composited bottom-up in **linear float**.

| Layer kind | What it is |
|---|---|
| **Pixel** | Its own RGBA16F texture, paintable |
| **Shader** (adjustment) | An HLSL effect. Gets the composite of everything below as `Input`, plus any bound layers/files. Non-destructive: edit code, change params, toggle or reorder at any time |
| **Generator** | A shader layer with no input (noise, gradients, patterns) |

Every layer: opacity, blend mode (one composite shader), optional mask (R16 texture).
Each layer's result is cached; a layer only re-runs when its input, params or code change.

## Effects (revised 2026-11-26)

**The user writes no HLSL boilerplate.** No texture/sampler declarations, no cbuffer, no `[numthreads]`,
no `SV_DispatchThreadID`, no entry-point signature, no output write: the app generates all of it.

An effect, as shown in the UI:

```
┌ Effect: Blur ───────────────────────────────────────────────┐
│ Parameters (table, not code)                                │
│   Radius  float   slider  0..64   default 8                 │
│   Tint    float3  color           default (1,1,1)           │
│   Detail  image   input           (layer or file picker)    │
├ [Common] [BlurH] [BlurV] [Output] [+] ──────────────────────┤
│ BlurH   size: canvas × 0.5   format: RGBA16F                │
│                                                             │
│   float4 sum = 0;                                           │
│   for (int offset = -Radius; offset <= Radius; ++offset)    │
│       sum += Input.Sample(uv + float2(offset, 0) * Input.TexelSize);│
│   return sum / (2 * Radius + 1);                            │
└─────────────────────────────────────────────────────────────┘
```

- **Parameters are a typed table, not code or comments**: name, type, widget (slider, colour, checkbox, enum,
  image input), default, range. Validated as the user types: invalid/duplicate name, clash with a pass name,
  min > max, default of the wrong type. The app generates the cbuffer and image bindings from it.
- **Passes are tabs** (not necessarily separate files on disk). Each tab holds only the **body of `main`**, with
  `uv`, `pixel` and `Input` (composite below the layer) in scope, returning `float4`. Size (canvas × scale or
  fixed) and format are settings of the pass (its gear popover next to the tabs). Earlier passes are visible by name as images
  (`BlurH.Sample(uv)`); the last tab is the layer output. A **Common** tab holds helper functions shared by all
  passes (`#include` allowed).
- **Images** (`Input`, image params, pass outputs) are generated wrappers: `.Sample(uv)`, `.Load(pixel)`, `.Size`,
  `.TexelSize`.
- Generated per pass: prelude (cbuffer, textures, samplers, image wrappers, Common) + compute kernel
  (`[numthreads(8,8,1)]`, bounds check, pixel→uv, user body, `RWTexture2D` write). `#line` directives map DXC
  errors back to the user's tab and line. The generated HLSL is viewable on demand, never edited.
- **On disk**: no standalone effect file. An effect (parameter table + every pass tab's code) is saved inside
  the project file, like an adjustment layer in a `.psd`. Reuse across projects = copy/paste the layer between
  open documents; an effect library / presets may come later if wanted.
- Compute shaders, **SM 6.x via DXC** (reuse ShaderCalc's DXC + D3D12 code, `H:\Dev\ShaderCalc`, crate
  `shadercalc-core`; `scripts/fetch-dxc.ps1`).
- Edits recompile live (debounced). On error the last good version keeps rendering; errors show as squiggles
  in the editor and in a panel.

## Code editor (in-app, pure egui)

- Written in egui: HLSL highlighting, selection, undo, completion popup, signature help, hover, error squiggles.
- **Autocompletion is a must.** Source = **HLSL-LSP's code, ported to Rust** (https://github.com/KStocky/HLSL-LSP,
  MIT, C++23). Not used as a binary or library, and no LSP protocol. Literal translation of the C++, never a
  re-derivation; keep a provenance note (repo + commit) and the MIT notice.
  - Port: from `src/dxc/intellisense.cpp` the parse / `Reparse` / diagnostics / `CodeCompleteAt` completion /
    hover / signature-help paths and their cursor, BSTR and location helpers (~1,500–2,000 of its 4,751 lines),
    plus `text_position.cpp` (UTF-16 ↔ UTF-8, 174 lines). Optional later: definitions, inlay hints.
  - Skip: the LSP server, JSON-RPC, their worker/scheduler, the include resolver (each pass is one
    self-contained virtual document), the shadertoolsconfig handling, FXC.
  - DXC API = stock `dxcisense.h` (`IDxcIntelliSense`, `IDxcIndex`, `IDxcTranslationUnit`, `IDxcCursor`,
    `IDxcCodeCompleteResults`...) on **Microsoft's standard `dxcompiler.dll`**; KStocky's DXC fork only fixes a
    Linux crash and a false `##__VA_ARGS__` error (upstream PR #8949, in the next stock release). The `windows`
    crate likely covers only `dxcapi.h`, so hand-write the `dxcisense.h` COM bindings.
  - Never call `IDxcDiagnostic::GetRangeAt` (access violation whenever ranges exist).
- **Runs in ShaderPaint's own worker process** (same exe, started with a flag; small message protocol over
  stdin/stdout, no LSP). DXC IntelliSense has no cancel and can crash or hang; in a worker that costs only a
  moment of completion: the app kills the worker on a deadline or crash and restarts it. Calls on one
  translation unit are serialised in the worker.
- One **virtual document per pass** = generated prelude + `main` wrapper + the user's body; editor positions
  are offset into it and results mapped back. Params, images and pass names complete for free because they
  are real declarations in the prelude.
- Shader compiles for rendering stay in the main process (plain `IDxcCompiler3::Compile`, far more stable).

## Editing features

- **Selections**: rect / ellipse / lasso, rasterised on the GPU into a mask. A selection limits painting and shader layers, and can become a layer mask.
- **Brushes**: stamp-based GPU dabs with pen pressure. **Shader brush**: paints a shader effect's result where the user strokes.
- **Canvas ops**: crop, resize, rotate — applied to all layers.
- **Undo/redo**: command list. Pixel edits save only the touched 256×256 tiles; param edits are small entries.
- **Files**:
  - Open: PNG (8/16-bit), JPEG, TGA, HDR, EXR.
  - Export flattened: PNG (8/16-bit), EXR (half/float).
  - Project (`.shaderpaint`, format version 2): one zip = JSON description (layers, blend modes, masks, effects
    with their parameters and pass code) + each pixel layer / mask / selection as EXR. Only the app reads it, so it
    need not diff cleanly. Newer versions are refused; version 1 still loads (empty history, image inputs from disk).
  - **Undo history** is saved: every step (tiles, layer/effect/value/code changes, selection, canvas ops), the undo
    position and the redo steps. Tile snapshots packed in `history/tiles.bin`, each image stored once. Can make
    the file large (up to the 512 MB history budget).
  - **Image inputs** bound to a file are embedded: the file's original bytes, once per distinct content, never
    re-encoded; the path is kept for information and a "Reload" button re-reads it.
  - Saves are atomic (temp file + rename). Crash-recovery autosave (history included) goes to
    `%LOCALAPPDATA%\ShaderPaint\Recovery`, offered at the next start, deleted on a clean save/close.
- **HDR viewing**: exposure control on the view only; image data is never clamped.

## Compositing keeps values (added 2026-12-18)

The composite is straight-alpha linear RGBA16F. Values are kept wherever nothing mixes them, so an image goes
open → composite → float export (DDS / EXR half or float) bit-exact, whatever it holds: RGB under alpha 0 or
negative alpha, alpha outside [0, 1], negative or above-1 colour.

- **Nothing below** (the bottom visible layer, any kind, any blend mode): the result is the layer's own RGB, alpha
  × opacity × mask, nothing clamped. At 100% unmasked that is a copy. (W3C "over" onto an empty background gives the
  same colour for alpha in (0, 1]; it lost the colour at alpha 0 and clamped alpha.)
- **Shader layers** (adjustments): `lerp(below, blend(below, effect), opacity × mask)`, but exactly
  `blend(below, effect)` at 1 and exactly `below` at 0 (a float lerp's ends aren't exact). At Normal, 100%,
  unmasked, the composite is the effect's output as-is, so a pass-through effect keeps every value.
- **Everything else** composites as before: W3C "over" with the blend modes, the layer's and the below's alpha
  clamped to [0, 1] inside the mixing (`saturate`), straight alpha out.
- What clamps on purpose: the canvas display (alpha saturated, colour encoded for the screen), PNG exports, masks
  (unorm), brush strokes on what they paint (pre-stroke pixels outside the dab stay bit-exact).
- Visible change for existing documents: none for pixel / generator stacks (display clamps alpha; layers above
  weight the composite below by its clamped alpha). A shader layer's effect now READS the composite below with
  its colour under alpha 0 and its alpha unclamped: an effect that mixes neighbours (blur) picks up that hidden
  colour at transparent edges instead of black, and one that reads `.a` sees values above 1 or below 0.

## GPU fault resilience (added 2026-11-27)

User-written shaders can hang the GPU (infinite loop, a pass too heavy for the canvas) and trip the 2 s TDR, or
fault; the D3D12 device is then lost. The app must survive it without losing work.

- **Prevent**: shader-layer dispatches split into tiles (e.g. 512×512, one submit each) so a slow but finite effect
  never holds the GPU 2 s; the canvas fills progressively. Image wrappers clamp `Load`, bindless indices are
  validated, so a user bug cannot page-fault. An infinite loop cannot be prevented without rewriting user code:
  it is handled by recovery.
- **Detect**: every fence wait has a timeout; any `DXGI_ERROR_DEVICE_REMOVED` / `HUNG` / `RESET` goes through
  `GetDeviceRemovedReason`. DRED on (auto-breadcrumbs + page fault), one marker per layer and pass, so the app
  knows which layer/pass was running.
- **Recover**: pixel layers and masks keep an authoritative CPU copy, updated per stroke through the tile path the
  undo history already reads back, so a lost device loses no paint (cost: system RAM = layer VRAM). On loss:
  recreate device, swapchain and egui renderer, re-upload layers, recompile effects; the culprit layer/pass is
  marked "disabled: GPU hang" and not run again until its code changes.
- **Test**: WARP tests simulate loss with `ID3D12Device5::RemoveDevice()` (paint, lose, recover, pixels
  identical). A real hang (`while (true)` effect) resets the user's display driver, so it never runs
  automatically: manual only, with the user's OK.

## Stack

- Window: **winit**. Graphics: **D3D12** through the `windows` crate (as ShaderCalc).
- UI: **egui** + **egui_dock** panels, Lucide icons (see **UI**). egui has no D3D12 renderer: write one (~400
  lines).
- Canvas: composite shown inside egui as a user texture (SRV), with zoom/pan (point sampling when zoomed in).
- Conventions (same as ShaderCalc): explicit types on `let` bindings, rustfmt max_width 120, clippy clean.
- Tests: headless layer/effect output checked on **WARP** against reference images. GUI tests on a hidden desktop (never steal the user's focus).

## UI (revised 2026-11-27, display controls 2026-12-18)

Fewer words, icons with tooltips (proposal: `Claude/ui-review/PROPOSAL.md`, screenshots `before/`, `after_N/`).

- **Icons**: Lucide (as MatterLess), the `lucide-icons` crate's font, registered as an egui font family and as a
  fallback after the text fonts (an icon can sit inline in any label). ISC + MIT for the Feather-derived icons:
  `LUCIDE-LICENSE.txt` ships next to the exe (NSIS) and Help → About says so.
- **Canvas tab**: a vertical **tool strip** (icons; keys H hand, M rectangle/ellipse, L lasso/polygon, C crop,
  B brush/shader brush, E eraser; a second press of M, L or B switches within the pair) and a **fixed-height
  options bar** (the canvas never moves when the tool changes): selection mode icons (replace / add / subtract /
  intersect; Shift / Alt still override) + feather, brush size / hardness / opacity / flow / colour + pen pressure
  menu + spacing popover + the shader brush's effect combo, crop x y w h + apply / cancel. The tool strip's
  buttons are square (32 pt) with equal margins, the highlight inside the strip's separator.
- **Display controls** (view only, always shown whatever the tool): their own group at the right end of the
  options bar; the tool options take what is left and clip, never overlap. Exposure (sun icon + "EV", the field;
  right-click or View → Reset exposure resets), **channel toggles** R G B A, zoom % + Fit + 1:1 (Ctrl+0 / Ctrl+1).
  Channels: from all, clicking one shows only it; clicking the only one again shows all; otherwise a click adds or
  removes it (Ctrl+3..6 = R G B A clicks, Ctrl+2 / View → Show all channels = all). One colour channel shows as
  grey (after exposure), alpha alone as unencoded grey (0.5 = half grey), several colours in colour with the rest
  0; alpha off = opaque, alpha on with colours = over the checkerboard. Per window, kept across documents, not
  saved; the pixel readout keeps all four values. It filters the composite, which has no colour where alpha is 0.
- **Layers**: blend + opacity of the selected layer above the list; rows = eye, kind icon (image = pixel, blend =
  shader, sparkles = generator), name (double-click renames; one name: the effect's follows the layer's),
  warning icon, mask thumbnail (click edits it, Alt+click views it alone, right-click = mask menu); footer =
  add menu, mask menu, up, down, delete.
- **Effect**: header = name + compile status icon (tooltip in words) + reset / parameter table / generated HLSL
  toggles; values (or the table) on the left, pass tabs (error badges) + gear popover (name, size, format, order,
  remove) + code on the right; the effect's messages in a strip under the code (click = go to the tab).
- **File → New… (Ctrl+N)**: width × height and "Start with": Generator (default; a generator layer, selected, its
  Output code open: `return float4(uv, 0.0, 1.0);`), Empty pixel layer, Nothing. Enter accepts; the last values are
  kept in `settings.json` in the settings folder. Without a visible layer the canvas still shows the document's
  area (checkerboard) and every document gets an outline. Empty Layers panel: Generator / Shader / Pixel layer /
  Image… buttons; empty Effect panel: a Generator layer button. The Layers + menu has "Pixel layer" (transparent).
- **File → Open Recent**: the last 10 files opened (images, DDS, projects) or saved as projects, newest first,
  numbered, path in the tooltip; a missing file shows disabled with "(missing)"; Clear Recent; an entry opens like
  File → Open (unsaved-changes question included). Restoring a recovery file doesn't count. Stored in
  `recent.json` in the settings folder (`SHADERPAINT_SETTINGS_DIR`, else `%LOCALAPPDATA%\ShaderPaint`), written
  atomically; unreadable = empty. Paths compare after `std::path::absolute`, case-insensitively.
- **History**: undo / redo icons; step count and memory in a tooltip. **Status bar**: pixel readout, short
  message (the document's path, size, source in its tooltip), GPU icon (adapter name).
- The **Image tab is gone** (crop → options bar; exposure, zoom → options bar's display controls; pixel → status
  bar; file info → tooltip).
- **Docking kept** (the user's choice): the canvas stays a dock tab with the document name; the proposal's
  "canvas as the central area, not a dock tab" was left out.

## Milestones

1. **M0 skeleton**: window, D3D12 device/swapchain, egui D3D12 renderer, open an image, zoom/pan, export PNG/EXR.
2. **M1 shader layers**: parameter table, pass tabs, prelude/kernel generation, DXC compile, live recompile,
   layer stack + blend modes, multi-pass + image inputs, egui code editor with completion from the Rust port
   of HLSL-LSP's IntelliSense code running in a worker process.
3. **M2**: undo history + canvas ops.
4. **M3**: selections and masks.
5. **M4**: brushes, pen pressure, shader brushes.
6. **M5**: GPU fault resilience (tiled dispatch, device-loss detection with DRED, recovery from CPU copies).
7. **M6**: project file save/load, plus crash-recovery autosave.
8. **UI cleanup** (2026-11-27): Lucide icons, tool strip + options bar, Layers / Effect / History / status bar
   reworked, Image tab removed (see **UI**).

## Risks

- **Pen pressure**: winit's pen support on Windows is thin — likely need raw `WM_POINTER` handling.
- **VRAM**: an 8K RGBA16F layer is 512 MB; big documents will need RGBA8 pixel layers or tiled textures later.
- **egui D3D12 renderer**: the main piece of new plumbing.
- **egui code editor**: second big piece; egui's `TextEdit` is not enough for completion/squiggles.
- **DXC IntelliSense stability**: no cancel, known access violations, hangs; contained by the worker process.
- **GPU hangs from user shaders**: TDR / device removal; see GPU fault resilience (M5).
