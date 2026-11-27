# ShaderPaint (agent notes)

Photoshop-style image editor whose operations are HLSL shaders. Windows only: Rust, D3D12 through `windows` 0.62,
winit 0.30, egui 0.37 + egui_dock 0.22. The approved design and milestones (M0–M5) are in `Claude/DESIGN.md`
(tracked; the rest of `Claude/` is ignored). Status: **M0** done (window, swapchain, egui renderer, open,
zoom/pan/exposure, export); **M1** done (layers, effects, code editor, IntelliSense worker), **M2** done (undo history, canvas operations), **M3** done (selections, layer masks), **M4** done (brushes, pen pressure, shader
brush), **M5** done (GPU fault resilience: tiled dispatch, device-loss detection, recovery from CPU copies), **M6**
done (project files, crash-recovery autosave). Auto-update from GitHub releases + the release pipeline: below
(**Releases**). UI cleanup done (Lucide icons, tool strip + options bar, Layers / Effect / History / status bar
reworked, Image tab removed; `Claude/DESIGN.md` **UI**, `Claude/ui-review/`).

## Layout

- `crates/shaderpaint-core` (no window; tests run it on WARP):
  - `gpu.rs`: `Gpu` = factory, device, direct queue, one fence, the shader-visible CBV/SRV/UAV heap
    (`descriptors`, 4096 slots, free list; unused slots hold null SRVs), `submit(label, record)` (a pooled
    allocator + list, named `label` for DRED/PIX with a PIX event, run without waiting; returns its fence value),
    `immediate()` (`submit` + wait: uploads/readbacks/tests; may run while the frame list records),
    `record_upload` / `read_texture` (256-byte row pitch handled), `transition()` (borrows the resource, no AddRef).
    Deferred release: `retire_resource` / `retire_object` (pipelines, root signatures) / `retire_descriptor`
    go to a pending list that `signal_frame()` tags with
    that frame's fence value; `collect_garbage()` frees what has completed. Only `signal_frame` tags (an
    `immediate` in mid-recording must not free what the open frame list uses). `execute` serialises WARP
    submissions process-wide (`WARP_SUBMIT`): WARP crashes when lists that run pipelines for the first time (its
    JIT) execute on two WARP devices at once, which parallel tests (one device each) did.
    Faults: `wait` times out after `WAIT_TIMEOUT_MS` (10 s) and checks `GetDeviceRemovedReason`;
    `check_removed()` / timeouts give a `DeviceLost` error (reason, culprit = DRED's unfinished list name else the
    oldest submission past the last fence value seen, DRED details). DRED (breadcrumbs, page faults, contexts) is
    forced on before any device; on WARP it reports nothing, the fence fallback names the culprit.
    `simulate_loss()` (`ID3D12Device5::RemoveDevice`) snapshots the fence, lets queued work finish (a removed
    WARP device keeps running it while the app frees its resources), then removes. D3D12 gives ONE device per
    adapter and process: a removed device is everyone's until every reference is gone, so recovery releases
    everything first (`create_device` retries while the old one lingers) and loss tests run serialised.
  - `dxc.rs`: DXC loaded at runtime (adapted from ShaderCalc's `warp_device.rs`): `SHADERPAINT_DXC_DIR`, else
    `<exe>/dxc`, the exe folder, then the repo's `third_party/dxc` (compile-time path, for dev builds).
    `compile(hlsl, entry, target)` → signed DXIL, `-HV 2021 -O3`.
  - `pipeline.rs`: `GraphicsPipeline` (VS+PS, one target, no depth). The root signature comes from the VS's
    `[RootSignature(...)]` attribute: each shader declares its own.
  - `egui_renderer.rs` + `shaders/egui.hlsl`: paint jobs → one vertex + one index upload buffer per frame slot,
    scissor per primitive, textures RGBA8 UNORM holding egui's sRGB-encoded premultiplied colours, blended in
    gamma space (egui's expectation; the back buffer is UNORM, not `_SRGB`). Four static samplers cover egui's
    min/mag filter combinations; wrap modes are clamp only. `register_user_texture(srv)` for caller-owned SRVs.
    `CallbackFn::shape(rect, |ctx| ...)` is the paint callback: viewport = callback rect, scissor = clip rect; the
    renderer rebinds its state afterwards. `render` takes `TexturesDelta` by value and clears it (egui 0.37
    asserts if a delta is dropped unapplied).
  - `texture.rs`: `Texture` (resource + SRV slot + optional UAV slot), `upload_image` / `download_image`,
    `read_pixel`, `storage()` for kernel outputs, `record_*` variants that record into an open list. Between
    command lists a texture always rests in `SHADER_RESOURCE_STATE`; a kernel writing it goes to UAV and back.
  - `compute.rs`: `Kernel` = cs_6_6 compute pipeline with `KERNEL_ROOT_SIGNATURE` (heap directly indexed, root
    CBVs b0/b1, s0 linear clamp, s1 point clamp). Textures are bindless: `ResourceDescriptorHeap[slot]`.
    `record()` uploads both constant buffers (a retired upload buffer per dispatch) and dispatches 8×8 groups;
    `record_size()` dispatches over a sub-rectangle's size (the kernel adds its own origin).
  - `effect.rs`: `Effect` = typed `Param` table + Common code + `Pass`es (body of `main` only, size = canvas ×
    scale or fixed, RGBA16F/32F; the last pass is the layer, canvas-sized). `validate` (names, reserved words,
    duplicates across params and passes, ranges, enums, sizes) gives `Problem`s per row; nothing compiles while
    there are some. `generate(effect, pass)`: prelude (one `Image` struct type with `.Sample/.SamplePoint/.Load/
    .Size/.TexelSize`, params as `static` globals unpacked from `uint4 __Values[]` in `__Init()`, `Input` + image
    params + earlier passes as `static Image`s from `__Images[]`), Common, `__PassMain(pixel, uv)` holding the
    body, the `__Kernel` entry (one thread per pixel of the tile in `__Tile` = origin, size). `Image` methods
    clamp `Load` and return 0 for a slot past the heap; `validate` rejects `__` identifiers in Common and pass
    code (comments skipped), so user code can't reach `__Slot` / `__Values`. `#line 1 "<tab>"` before Common and the body, so DXC's `tab:line:col` messages
    land in the tab (`parse_diagnostics`). `presets` = the Add buttons' starting effects.
  - `layers.rs`: `LayerStack` (bottom first): pixel / shader / generator layers, `BlendMode` ×9, opacity,
    visibility. `composite(gpu, budget)` runs only what changed: each layer's result and composite carry a key
    (hash of what they read); `dispatches` counts kernel runs (tiles). Every effect pass and blend runs in
    `tile_size` tiles (`DISPATCH_TILE` 512), one `submit` each (label `effect <id> '<name>' pass <i> '<pass>' tile
    x,y` / `blend …`); at most `budget` tiles per call: out of budget, `pending` is set and the effect's / blend's
    progress (key, next job) resumes next call (the canvas fills progressively). `culprit_effect(label)` parses a
    label back to (layer, pass). `EffectLayer::hang` (set by `disable_after_hang`) skips the effect until `edited`
    (code/table change) or `reenable`. `CpuStack` (public fields: `CpuLayer`s with `CpuContent::Pixel(Arc image)`
    / `Effect(EffectData)` = effect + values + image bindings + hang, masks, selection) is THE CPU form of a
    document: `snapshot()` (cheap, shares the images: saves, autosaves), `into_cpu()` (device loss) and
    `LayerStack::from_cpu(gpu, cpu)` (effects then compile). `release(self, gpu)` retires everything, kernels
    included: a GPU object dropped while a submitted frame still uses it removes the device (it did, on the
    RTX, 2026-11-27); an effect's replaced kernels are retired too. Pixel and generator layers composite W3C "over" (straight
    alpha); shader layers act like adjustment layers: `lerp(below, blend(below, effect), opacity)` alpha included
    (`shaders/blend.hlsl`). Effects compile on the `Compiler` thread after `COMPILE_DEBOUNCE`
    (`request_compiles` / `apply_compiles`; `compile_now` for tests); the last good kernels keep rendering, a
    failed compile only replaces `diagnostics`. Image params read a layer below (`ImageSource::Layer`) or a file.
  - `project.rs`: project files (`.shaderpaint`, `FORMAT_VERSION` 2): a zip of `project.json` (`ProjectJson`:
    `format` id + `version` read first, newer refused with an "update ShaderPaint" message; canvas, layers bottom
    first with blend/opacity/visibility/mask, effects whole = `Effect` + values + image bindings + `disabled`,
    selection, selected layer, edit_mask, `files`, `history`) + `layers/<id>.exr` (RGBA half, exact) +
    `masks/<id>.exr` / `selection.exr` (f32 `Y`, exact for u16) + `files/<hash>.<ext>` (image inputs' original
    bytes, once per content hash) + the undo history: `HistoryJson` (cursor, dropped count, `current`, entries
    = label + budget bytes + `ChangeJson`; layer ids as `(id, entry)` pairs because serde can't take integer
    object keys back through the tagged enum) with tile snapshots packed in `history/tiles.bin` (u16 LE words,
    deflate level 1, (offset, count) per side) and its images in `history/images|masks/<n>.exr`. The writer
    stores each image once by `Arc` identity (layers, masks made from the selection, history entries share
    entries; the JSON names whichever entry holds it) and the reader shares them back. Version 1 still loads:
    no history (a new one starts), bare-path image inputs read from disk when present, else missing.
    `describe` (the document model), `write` / `read` (any Write+Seek / Read+Seek), `save` / `load`,
    `write_atomically` (temp file in the same folder, sync, rename). Recovery files (`.shaderpaint-recovery`) are
    project files with `recovery_of` (document, name, pid, time) in `recovery_dir()` (`SHADERPAINT_RECOVERY_DIR`,
    else `%LOCALAPPDATA%\ShaderPaint\Recovery`); `find_recoveries` skips running instances' files and deletes
    ones older than their document; `Autosaver` = a thread writing `CpuStack` + `HistoryData` snapshots (both
    share their data: ~0.02 ms; newest pending wins, deletes ordered with saves).
  - `history.rs`: undo. Entries hold `Arc<Change>` (immutable; the merge path copies on write), so `History`
    clones cheaply; `data()` / `from_data()` = `HistoryData` (`EntryData` label + bytes + change, cursor,
    dropped, `current`) for project files (loaded entries never merge). `revision()` bumps on every recorded /
    merged / undone / redone change (dirty flag).
    `observe(stack)` after every UI frame diffs `DocState` (the document minus pixels) against
    the last one: a change becomes a labelled step; the same edit within `MERGE_GAP` merges (typing in one tab,
    dragging one slider: `MergeKey`). Pixel layers present on one side only travel with the step as
    `Arc<LinearImage>` (removed ones via `LayerStack::removed_pixels`). Pixel edits: `LayerStack::write_pixels`
    returns the touched 256×256 `TileChange`s for `push_tiles`. Canvas ops: `apply_canvas_op` stores every pixel
    layer's image before and after. `undo` / `redo` / `jump_to` restore by id (`restore_state`); the oldest steps
    go past `budget` (512 MB). Pixel layers keep a CPU copy (`PixelLayer::image`, shared with steps).
  - `canvas_ops.rs`: `CanvasOp` on whole images: crop, resize (nearest/bilinear/Catmull-Rom/Lanczos3, separable,
    premultiplied), canvas size (anchor + fill), quarter turns and flips (exact), free rotation (bilinear, canvas
    grows). CPU code; effect layers aren't resampled (canvas-relative passes follow the size, fixed ones don't).
  - `mask.rs`: `MaskImage` (u16 per pixel, R16_UNORM on the GPU), `Shape` (rectangle, ellipse, polygon for the
    lassos) rasterised with 4×4 supersampling, `feather` (separable Gaussian, sigma = radius / 2), `combine` per
    `SelectionMode` (replace, add = max, subtract = a·(1−b), intersect = min), `bounds`. CPU code: undo needs the
    CPU copy anyway. Canvas ops run on masks through `to_image` / `from_image` (~11-bit on the way back).
  - Masks in `LayerStack`: `selection: MaskSlot` (always there; `selection_active` false = everything applies),
    `Layer::mask: Option<LayerMask>` (enabled flag; `mask_version` keys only the composite, so a mask edit doesn't
    re-run the effect). `MaskSlot::preview_srv` reads the mask as grey (swizzled SRV) for thumbnails and the mask
    view. The blend kernel multiplies the opacity by the mask for every layer kind (shader layers: how much the
    effect replaces the image below). Tile edits are generic: `write_region(TileTarget, …)` (raw words: f16 bits
    ×4 for pixels, u16 for masks), `replace_mask` records only the changed rectangle's tiles, `apply_tiles`.
    Pixel and mask textures have UAVs (brushes write them); `target_texture`, `mark_edited` (version bump after a
    direct GPU write), `commit_region` (read-back words into the CPU copy, unchanged tiles dropped),
    `restore_region`, `run_effect_on` (an effect layer's kernels on another input: the shader brush).
  - `brush.rs` + `shaders/brush.hlsl`: `BrushSettings` (size = diameter, hardness, opacity = the stroke's cap,
    flow = per dab, spacing = fraction of the diameter, linear colour, pressure → size / → flow), `Spacer` (dabs
    along the path, distance carried across points), `falloff` (smoothstep over `radius·(1−hardness)`, ≥ 1 px).
    `Stroke` (target `TileTarget::Pixels|Mask`, `BrushMode::{Paint, Erase, Shader}`): `record(gpu, stack)`
    submits its own lists; the first copies
    the target (`original`), clears an R32F coverage texture and, for the shader brush, runs the effect on the
    pre-stroke pixels; each `record` adds the pending dabs (≤256 per dispatch, order-independent
    `1−(1−c)·Π(1−f·flow)`) and rewrites the dab rectangle from `original`: premultiplied lerp toward the source by
    coverage·opacity·selection (weight 0 = bit-exact). `finish` reads the dirty rect back →
    `commit_region` → tiles for `History::push_tiles`: one step per stroke. `cancel` restores the GPU copy. Brush
    kernels compile on first use (`LayerStack::brush_kernels`, `Rc`).
  - `language.rs`: IntelliSense client + JSON-lines protocol (`Request`/`Response`). The worker is this exe with
    `--worker`; a request past `DEADLINE` or a dead worker kills it (its own `Child` handle only) and the next
    request starts a new one (`restarts` counts them).
  - `intellisense/`: literal Rust port of HLSL-LSP's DXC IntelliSense code (KStocky/HLSL-LSP @ `bb71964b`, MIT:
    provenance header in `mod.rs`, `LICENSE-HLSL-LSP.txt`), hand-written `dxcisense.h` bindings (`bindings.rs`;
    the `GetRangeAt` slot is renamed so it can't be called: it access-violates). `Intellisense::parse` /
    `TranslationUnit::{reparse, diagnostics, complete, hover_at, signatures_at}`, 1-based lines, UTF-8 byte columns;
    not `Send` (worker thread only). DXC never lists intrinsics in completions (the worker adds
    `code_editor::INTRINSICS`), and `signatures_at` wants the callee name's position (the editor counts commas
    for the active parameter). Source copy for reference: `Claude/hlsl-lsp-source/` (ignored).
  - `image_io.rs`: files ↔ `LinearImage` (RGBA `f16`). 8/16-bit PNG/JPEG/TGA are sRGB-decoded on open; HDR
    (Radiance) and EXR are linear. Export: PNG 8/16 (sRGB-encoded, clamped), EXR half/float (exact). Alpha is
    straight and stored as the file has it: no premultiply conversion for EXR yet (decide in M1). Grayscale EXRs
    (no R/G/B channels) are rejected by the `exr` crate's RGBA reader. `load_bytes(bytes, name)` decodes from
    memory (EXR by extension or magic, else by content, TGA by the extension). Image inputs are
    `ImageSource::File(FileImage)` (`layers.rs`): original bytes (`Arc`), `content_hash` (FNV-1a 64 + length,
    stable across builds), path as information; textures are cached by hash and decoded from the bytes, so a
    moved or deleted source changes nothing; Reload (Effect panel) reads the path again.
  - `update.rs`: the updater, ported from MatterLess (`H:\Dev\MatterLess`, `matterless-view/src/update.rs`).
    `ENDPOINT` = `https://github.com/gaetan-deturche/ShaderPaint/releases/latest/download/latest.json`, `PUBKEY` =
    the release key's public half (base64 of minisign's `.pub` text). `Manifest` (`version`, `notes`,
    `platforms["windows-x86_64"]` = `url` + `signature` = base64 of the `.sig` file), `newer` (semver, forwards
    only, unparseable = no), `offered`, `verified` (minisign-verify), `kind_of` (MZ = NSIS, compound file = MSI),
    `fetch` (blocking `ureq` GET), `look(ours)`, `download(offer)` (fetch, verify, only then write
    `%TEMP%\ShaderPaint-<v>-update.exe`), `run_installer` (`ShellExecuteW` with `/P /UPDATE /R /ARGS`). `asks()`:
    release builds; a debug build only with `SHADERPAINT_UPDATE_MANIFEST` (a local path or URL; with it,
    `fetch` reads local files, `SHADERPAINT_UPDATE_PUBKEY` replaces the key and `run_installer` only says what it
    would run). Release builds ignore both variables.
- `crates/shaderpaint-release` (port of MatterLess's `matterless-release`): `shaderpaint-release --installer
  <setup.exe> --tag v<x.y.z> --url <asset url> --notes-file <txt> --out latest.json` signs the installer with
  `SHADERPAINT_SIGNING_KEY` (the secret key file's text, or that base64'd) + `SHADERPAINT_SIGNING_KEY_PASSWORD`
  (from the environment only) and writes the manifest. Examples: `a_throwaway_key` (rehearsal pair, printed),
  `new_key <folder>` (the real key: writes `shaderpaint.key`, `password.txt`, `shaderpaint.pub`, never overwrites,
  prints only the public key in `PUBKEY`'s spelling).
- `packaging/shaderpaint.nsi` (port of `matterless.nsi`): per-user install in `%LOCALAPPDATA%\Programs\ShaderPaint`
  (no UAC), the exe + `dxcompiler.dll` + `dxil.dll` + `DXC-LICENSE-MS.txt` + `LUCIDE-LICENSE.txt` (from
  `crates/shaderpaint/assets/LUCIDE-LICENSE`) side by side, Start-menu shortcut, HKCU
  uninstall entry; reads `/P /UPDATE /R /ARGS` by hand, waits up to 30 s for the old exe to let go. `makensis
  /DVERSION=… /DPAYLOAD=…\shaderpaint.exe /DDXC=…\third_party\dxc /DOUTFILE=… packaging\shaderpaint.nsi`
  (from PowerShell: Git Bash rewrites `/D…` into paths).
- `.github/workflows/ci.yml` (fmt, clippy `-D warnings`, fetch DXC, tests on WARP; windows-latest) and
  `release.yml` (on a `v*` tag: tag = crate version, release build, fetch DXC, NSIS, notes from the annotated tag,
  sign + `latest.json`, the `what_update` example must say SIGNED for the files about to be published, publish;
  not marked latest when a newer version is out). `crates/shaderpaint/examples/what_update.rs`: the app's reader
  (`--manifest`, `--installer`, `--pubkey`, `--verify`; without `--manifest` it reads the real endpoint).
- `crates/shaderpaint` (the app, bin `shaderpaint`):
  - The icon: `assets/shaderpaint.ico` (16, 20, 24, 32, 40, 48, 64, 256; PNG entries), generated by
    `Claude/icon/make_icon.py` (shapes per size, small ones thickened and pixel-snapped; previews in
    `Claude/icon/previews/`). `build.rs` turns it into a `.res` (RT_ICON per image + RT_GROUP_ICON id 1, no
    resource compiler or crate) that the MSVC linker embeds (`cargo:rustc-link-arg-bins`); `main.rs`'s `app_icon`
    loads it back for the window (`SM_CXSMICON`) and the taskbar (`SM_CXICON`) with winit's
    `Icon::from_resource(1, …)`. `Claude/icon/check_exe_icon.py <exe> <ico>` reads the exe's icon back and
    compares it byte for byte.
  - `icons.rs`: the interface's icons = Lucide (as MatterLess), `lucide_icons::Icon` (current names and old
    aliases, compiler-checked) + the crate's `LUCIDE_FONT_BYTES` (~1 MB), registered by `install` (called in
    `gpu_parts`, so a recovered device's fresh context gets it too) as the `lucide` family and as a fallback after
    the Proportional / Monospace fonts (an icon can sit inline in any label). `text(icon)`, `labelled(icon, words)`,
    `button` / `button_enabled` / `toggle` (icon + tooltip). ISC + MIT (Feather): `assets/LUCIDE-LICENSE` ships
    next to the exe, Help → About says so. Pick icons on lucide.dev; the crate maps any current name.
  - `main.rs`: winit `ApplicationHandler`; one `Session` (window, swapchain, renderer, egui-winit state, editor,
    dock). Frame: `begin` → finished compiles → brush stroke and `composite` submissions (before the frame list
    executes, same queue) → UI pass (shows that composite) → egui render → present → hover pixel readback →
    `Action`s (open/new/add layer/export/…, `None` paths show an `rfd` dialog). `TileBudget`: tiles per frame,
    doubled while the GPU finishes within 12 ms, halved past 40 ms, nothing new while the last frame's tiles run.
    `App::gpu` is an `Option`: a frame error that is a `DeviceLost` (or `check_removed` says so) → `recover`:
    disable the culprit effect, drop the stroke in progress, take the session apart (`Document::into_cpu`, editor
    `release_gpu`), drop the old `Gpu`, then a new device + `gpu_parts` (swapchain, egui renderer, canvas
    pipeline, a fresh egui context so the font atlas is resent) + `Document::from_cpu` (effects recompiled); the
    editor's `alert` window says what happened. Actions that leave the document (`Open`, `New`, `Close`,
    `Quit` = window close too, `RestoreRecovery`) ask about unsaved changes first (`editor.confirm`: Save →
    `SaveThen`, Don't save → `Proceed`); a document that goes away deletes its recovery file. Each frame a dirty
    document autosaves (`Document::autosave_due`: 2 s quiet, 30 s at most) through `Autosaver`; a clean one
    deletes its recovery file; a clean exit deletes it too. Startup offers `find_recoveries` (Restore / Discard).
    Args: `[image|project] [--warp] [--script <file> [--check]] [--worker]` (`--check`: parse the script, exit). Drag-and-drop opens.
    Updates: `Updates` runs `update::look` at start-up (when `asks()`) and on Help → Check for updates, and
    `download` on "Update and restart", each on its own thread (an `UpdateEvent` on a channel + an
    `EventLoopProxy` wake; `updated` applies it). The offer window (`editor.update_window`, bottom right: version,
    "What's new", Update / Later) downloads only on the user's yes; a verified download pushes
    `Action::InstallUpdate`, which leaves the document (the unsaved-changes question: Save / Don't save / Cancel),
    sets `App::install` and exits the loop: `run` then does the normal clean exit (recovery file deleted,
    autosaver finished, IntelliSense worker stopped) and only then runs the installer, which waits for the exe's
    file and restarts the new build. `VERSION` (the crate's) is what the manifest is compared with.
  - `document.rs`: `Document` = path + `LayerStack` + selected layer + history; `dirty()` (history revision vs
    `saved_revision`), `save` (project), `open` (image or project), `restore` (a recovery file: unsaved, keeps
    the file), `project_path` (where Save writes without asking), `recovery_file`, `into_cpu` / `from_cpu`.
  - `layers_ui.rs`: the Layers panel. Top: the selected layer's blend combo + opacity slider. List (top first, a
    `layer_row` each): eye toggle, kind icon (image / blend = shader / sparkles = generator), name (click selects,
    double-click renames in place: the rename id lives in egui temp data, and the effect's name follows the
    layer's), red warning icon (errors or a GPU hang), mask thumbnail (click = edit the mask, Alt+click = view it
    alone, right-click = `mask_menu`); right-click on the name = Rename / Delete / mask menu. Footer (a bottom
    panel): + menu (`add_menu`: Shader, Generator, Blur, Image…), mask menu (add reveal / hide / from selection,
    or enabled / invert / view / delete / apply), up, down, delete. `hang_notice` under the top row.
  - `effect_ui.rs`: the Effect panel. Header: function icon + layer name + `compile_status` (icon: check /
    spinner / warning + count; the sentence is the tooltip) + reset values / parameter table / generated HLSL
    icons (`EffectUiState::show_table`, `show_generated`). A resizable left panel holds the values or the table
    (headers with tooltips, trash / + icons); the rest = pass tabs (error count as a red badge) + `+` + a gear
    popover (`pass_settings_ui`: name, size, format, move, remove; `CloseOnClickOutside` so its combos work),
    pass problems under the tabs, the code editor, and the effect's messages in a bottom strip (click = go to the
    tab). A pixel layer shows "Pixel layer" + a "+ Shader layer" button.
  - `code_editor.rs`: `TextEdit` + highlighting layouter + gutter + squiggles. `code_assist.rs`: completion popup
    (filtered client-side, `__` names hidden, ↑/↓/Enter/Tab/Esc, Ctrl+Space), signature help on `(`/`,`, hover
    after 400 ms; positions map into the generated pass HLSL via `effect::tab_first_line`.
  - `history_ui.rs` (undo / redo icons, step count and memory in the info icon's tooltip; click a row to jump),
    `image_ops_ui.rs` (Image menu, resize / canvas size / rotate dialogs, crop tool: primary-drag on the canvas,
    `crop_options` = x y w h + check / x in the options bar, Enter applies, Esc cancels). Ctrl+Z / Ctrl+Y / Ctrl+Shift+Z are the
    document's unless a text field has focus (its own undo). Exports compile pending effects first.
  - `selection_ui.rs`: tools (`Tool`: label for scripts, `icon`, `tooltip` with its key, `for_key`: H, M
    rectangle/ellipse, L lasso/polygon, C, B brush/shader brush, E; `ToolState::strip` = the vertical tool strip,
    `choose`), selection options (`ToolState::mode` = replace / add / subtract / intersect icons, Shift / Alt
    override while held and light up their icon; feather), and the selection-limited operations (Fill / Clear on the selected layer's pixels or, when
    its mask is the edit target, its mask; Copy / Paste as a layer; Crop to selection; mask add / toggle / invert
    / delete / apply). Selection changes are one history step each (`History::set_selection`: tiles + active
    flag). The canvas shader draws marching ants where the selection crosses 50% (t1) and the mask view.
    Layers panel: mask thumbnails (canvas pipeline callbacks), click = edit the mask, Alt+click = view it alone.
  - `brush_ui.rs`: tools Brush / Eraser / Shader brush (`Tool`), the options (size, hardness, opacity, flow with
    tooltips, colour, a pen menu "Pressure → size / → flow" (`pressure_opacity` scales flow), a "…" popover with
    spacing, the shader brush's Effect combo whose last entry "New brush effect" adds a hidden shader layer), the
    cursor outline. A press on the canvas starts `Document::stroke` (target: the selected layer's mask
    when `edit_mask`, else its pixels); `PointerMoved` events add points with the pen's force (egui-winit's
    `Event::Touch` at the same position, else 1 = mouse); release sets `stroke_done`. `main.rs` records the
    stroke into each frame before the composite and `Document::settle_stroke` commits it after present (forced
    when other actions are queued, e.g. Ctrl+Z mid-stroke). Pen: winit 0.30 already turns `WM_POINTER` pen input
    into `Touch` events with pressure; the eraser end comes from `GetPointerPenInfo` (`PEN_FLAG_ERASER |
    INVERTED`) on `Touch` start. Select menu: Fill with the brush colour.
  - `worker.rs`: the `--worker` loop (one translation unit per document key, reparsed when its text changes).
  - `swapchain.rs`: flip-discard, 2 buffers, `R8G8B8A8_UNORM`, one allocator per back buffer, waits on that
    buffer's fence value in `begin`. `end(capture)` can copy the back buffer out (test captures).
  - `canvas.rs` + `shaders/canvas.hlsl`: `CanvasView` (zoom = screen pixels per image pixel, offset in render-target
    pixels, so 100% is 1:1 at any DPI; `zoom_around` keeps the point under the cursor; 4 wheel notches = 2×). The
    canvas is a paint callback: full-viewport triangle, `Load` when zoom ≥ 1 (origin rounded to whole pixels),
    bilinear `SampleLevel` below; × 2^EV, over a checkerboard by alpha, NaN = magenta, sRGB-encoded in the shader.
  - `editor.rs`: menus (Help: Check for updates, About), status bar (pixel readout, the last message with the
    document's path / size / source / layers in its tooltip (`document_info`; messages name files, not paths), EV
    exposure field, zoom %, GPU icon with the adapter name), dock tabs (Canvas, Layers, Effect, History; the Image
    tab is gone). The Canvas tab: `canvas_ui` = a left panel (tool strip, `TOOL_STRIP_WIDTH`) + a top panel of
    fixed height (`options_bar`, `OPTIONS_BAR_HEIGHT`: selection / brush / crop options, so the canvas never
    moves) + the canvas. Tool keys (no modifier, no text field focused) go through `Tool::for_key`. Canvas input:
    wheel zooms at the cursor, primary or middle drag pans, Ctrl+0 fit, Ctrl+1 100%, Ctrl+O open (egui's
    `zoom_with_keyboard` is off so Ctrl+0 is ours). The pixel readout is a GPU readback of the composite (one
    frame late).
  - `script.rs`: `--script` test automation (below).

Conventions: explicit types on `let` bindings, `rustfmt.toml` (max_width 120), `cargo clippy --workspace
--all-targets` clean.

## Build / test

- `scripts/fetch-dxc.ps1` once (or copy `dxcompiler.dll` + `dxil.dll` into `third_party/dxc`; ShaderCalc's are the
  same 1.9.2602 release). `.cargo/config.toml` sets `SHADERPAINT_DXC_DIR` for `cargo run` / `cargo test`.
- `cargo test --workspace`: `tests/round_trip.rs` (open → RGBA16F on WARP → read back → export → reopen: EXR
  half/float bit-exact, PNG8 exact over all 256 levels, PNG16 within 13 codes = f16 rounding; JPEG/TGA/HDR open),
  `tests/egui_render.rs` (egui frame on WARP: opaque + translucent meshes, font-atlas text, callback viewport),
  canvas view unit tests, `tests/layers.rs` (WARP: every blend mode against a CPU reference, cache dispatch
  counts, shader/generator layers, two-pass blur against a CPU reference, half-size intermediates, layer and file
  image inputs, tab/line error mapping with the last good version still rendering, table validation, codegen),
  `tests/intellisense.rs` (the port on the real dxcompiler.dll), and in the app `tests/worker.rs` (the worker
  through the client: completion/hover/signatures, kill and restart on crash and on hang), `tests/history.rs`
  (WARP: every kind of document change and every canvas op, undo then redo bit-identical; tile snapshots;
  merging; budget), `tests/masks.rs` (WARP: shape areas, feather against a direct 2D Gaussian, selection modes
  and the GPU copy, mask compositing for pixel / shader / generator layers against a CPU reference, undo/redo of
  selection and mask edits bit-identical), `tests/brushes.rs` (WARP: strokes against a CPU reference of
  spacing/falloff/flow/opacity over translucent pixels, selection clipping bit-exact outside, one undo step with
  only the touched tiles and undo/redo bit-identical on CPU and GPU, mask painting + mask and pixel eraser, the
  shader brush reading the pre-stroke pixels), `tests/resilience.rs` (WARP, serialised: 512 tiles and a
  7-tiles-per-call progressive composite bit-identical to one dispatch, paint/mask/selection then a simulated loss
  then `into_cpu`/`from_cpu` on a new device bit-identical with the undo history still working, the effect running
  at the loss named and disabled then re-enabled by a code edit, repeated losses with a slow tile in flight, `__`
  identifiers rejected; `a_real_hang_is_detected_and_recovered` is `#[ignore]` + `SHADERPAINT_REAL_HANG=1`:
  it TDRs the real GPU and resets the display driver, so it runs only by hand with the user's OK),
  `tests/project.rs` (WARP: every layer kind / masks / multi-pass effect with layer and file image params / odd
  blends / hidden and disabled effects / HDR and negative values / selection round-trip bit-identically, JSON
  model equal; broken, truncated, foreign and newer files fail with clear messages; an interrupted save keeps
  the previous file; autosaves found, newest wins, stale and running-instance files handled, restore identical),
  `tests/project_history.rs` (WARP: a 16-step history of every entry kind saved part-way and reloaded undoes to
  the start and redoes to the end matching the original session's pixels and `DocState` at every step; image
  inputs deduplicated, stored byte-exact, rendering with their sources deleted; a version-1 file loads; history
  snapshots share entries and autosave restores them; an image shared by a mask and the selection written once;
  `report_sizes` is `#[ignore]`: a 2048×1536 document with 38 steps = 7.8 MB without history, 168 MB with,
  saved in 1.9 s, loaded in 1.1 s, release build).
  `SHADERPAINT_D3D12_DEBUG=1` enables the D3D12 debug layer. Updates: `update.rs` unit tests (manifest parsing,
  version order, accept / tampered / other key / unsigned, installer kinds, dev builds don't ask) and
  `shaderpaint-release`'s (sign then verify with minisign-verify, tampered, other key, either key spelling, no
  passphrase, wrong password, manifest fields, flags).
- CI's `dtolnay/rust-toolchain@stable` is newer than the local default (1.100 vs 1.97 on 2026-11-27): check with
  `cargo +1.100.0 clippy --workspace --all-targets -- -D warnings` (installed as a separate toolchain, use
  `CARGO_TARGET_DIR=target/clippy-1.100` so the two don't rebuild each other). 1.100 added
  `chunks_exact_to_as_chunks` (use `as_chunks::<N>().0`).

## Releases

- Key: minisign, made with `new_key`, kept OUTSIDE every repository in `%USERPROFILE%\.shaderpaint\signing\`
  (`shaderpaint.key`, `password.txt`, `shaderpaint.pub`); repository secrets `SHADERPAINT_SIGNING_KEY` (the key
  file's text) and `SHADERPAINT_SIGNING_KEY_PASSWORD`. Never print them or put them in the tree or a log. A new key
  means a new `update::PUBKEY`, and installs built with the old one refuse every later release.
- Procedure: bump `version` in `crates/shaderpaint/Cargo.toml` (the release workflow refuses a tag that doesn't
  match it; `Cargo.lock` follows on the next build), commit, then an ANNOTATED tag whose message is the release
  notes the update offer shows, and push both:
  `git tag -a v0.2.0 -m "- what changed"` then `git push origin main v0.2.0`. A lightweight tag falls back to the
  commit subjects since the last tag. Re-run a tag's build with the workflow's `workflow_dispatch` (input `tag`).
- Rehearse locally (nothing published): build the exe, makensis as above into `Claude/release-dryrun/`, sign with
  the env set from the key folder (`SHADERPAINT_SIGNING_KEY="$(cat …/shaderpaint.key)"`, same for the password)
  or a throwaway key, then `target/debug/examples/what_update.exe --manifest latest.json --installer <setup>`
  (`--pubkey` for a throwaway key) must print SIGNED.

## GUI testing (never steal the user's focus)

- Hidden desktop only (shared memory `no-focus-steal-gui-testing`). Tooling in `Claude/gui-test/` (ignored):
  `run-hidden.ps1 -Script <file> [-Exe <exe>] [-Desktop <name>]` creates a hidden desktop (default
  `ShaderPaintTest`; parallel runs each name their own), starts the exe (default `target/debug/shaderpaint.exe`)
  with `--script <file>` there (PID recorded at launch) and watches the user's desktop: a window or the foreground
  owned by that PID kills it. `UiNative.cs` is ShaderCalc's. `make_images.py` writes the test PNGs into `data/`.
- Scripts (`script.rs` doc comment): `open`, `export`, `move`, `wheel`, `drag`, `key`, `exposure`, `wait`, `state`,
  `capture`, `quit`; M1: `new`, `add-layer`, `select`, `layer`, `param`, `add-param`, `code`, `wait-compile`,
  `layers`, `cursor`, `type`, `completions`; M2: `undo`, `redo`, `history`, `click-history`, `crop`, `crop-tool`,
  `rotate`, `flip`, `resize`, `canvas-size`; M3: `tool`, `modifiers`, `select-rect`, `select-ellipse`,
  `select-lasso`, `select-all`, `deselect`, `invert-selection`, `fill`, `clear`, `copy`, `paste`,
  `crop-to-selection`, `mask`, `mask-view`, `edit-mask`; M4: `tool brush|eraser|shader-brush`, `brush <setting>
  <values>`, `pen <x0> <y0> <x1> <y1> <p0> <p1> [frames]` (Touch events with force + emulated pointer events, as
  egui-winit sends a pen), `pen-eraser`; M5: `lose-device [layer]` (`simulate_loss` now, or once that layer's
  tile is the oldest unfinished submission: the app recovers), `reenable <layer>`; M6: `save`, `save-as <path>`,
  `close`, `answer <save|discard|cancel>`, `recovery <restore|discard>`, `wait-autosave`, `document`, `crash`
  (exit at once, the recovery file stays), `image-input <param> <path>` (the selected layer's image parameter
  reads the file); updates: `check-updates`, `wait-update <offered|ready|failed>`, `update
  <download|install|later>`. Input is injected as egui events (the path egui-winit feeds), pointer coordinates in points
  from the canvas's top-left. `state` logs zoom/offset/exposure/canvas rect/hovered pixel to `<script>.log`;
  `capture` saves the back buffer as PNG (readable with the Read tool). Exit code 1 = a logged `error` line.
  Condition waits (each fails the script after `WAIT_LIMIT`, 120 s): `settle` (at least one frame, then until no
  action is queued and nothing compiles, composites (`Editor::busy`, set by the app each frame), paints, fits the
  view or waits to lose the device), `wait-assist` (IntelliSense answered: `AssistState::answered`),
  `wait-checks <n>` (n update checks answered), `wait-compile`, `wait-autosave`, `wait-update`. Scenarios use
  them instead of `wait <frames>`, which stays only where nothing observable marks the moment: `wait 2` before
  capturing an egui window or popup (its first frame is a sizing pass: m1_editor's completion and signature,
  m6_project's question, m6_recovery_b's offer, the update windows) and after `cursor` (a focus request). The
  frame-wait originals are in `scripts/frame_waits/` (`convert_waits.py` made the new ones).
  `scripts/scenario.txt` covers M0, `m1_layers.txt` layers/effects/errors, `m1_editor.txt` typing with completion, `m2_history.txt` edits + crop tool + rotations +
  History clicks + undo to the start, `m3_selection.txt` tool selections + masked shader layer + mask invert/view +
  fill + copy/paste + crop to selection + undo to the start, `m4_brushes.txt` mouse and pen strokes + a stroke
  in a selection + mask painting + eraser + shader brush + the pen eraser end + undo to the start,
  `m5_gpu_loss.txt` (run with `-ExtraArguments '--warp'`, never a simulated loss on the real GPU) paint + shader
  layer + selection, loss → identical export, a slow effect at the loss → disabled, code edit, undo to the
  start, `m6_project.txt` paint + masked shader layer with an image input → save as → close → reopen →
  identical export, the unsaved-changes question (cancel, don't save), then four strokes, two undone, save,
  reopen, undo to the start and redo all, each end's export equal to the one before saving, `m6_recovery_a.txt` then `m6_recovery_b.txt` (unsaved work,
  autosave, crash; the next start offers it, restore → identical export, clean exit deletes it) (compare the
  PNG16 exports: the `exr` writer's bytes vary run to run). Updates (set `$env:SHADERPAINT_UPDATE_MANIFEST` to a
  manifest under `out/update/`, made by the rehearsal above with the url pointing at the local setup):
  `update_offer.txt` (dirty saved document, offer, download + verify, the question: Cancel keeps the app, Don't
  save exits; the log ends with `update test manifest: would run …` and the recovery folder is empty),
  `update_refused.txt` (tampered installer → failed, app carries on, Later, Check for updates offers again),
  `update_none.txt` (same version: no offer, "is the newest version"). Delete
  `%TEMP%\ShaderPaint-<v>-update.exe` afterwards.
- Run scenarios with `-ExtraArguments '--warp'` and `$env:SHADERPAINT_RECOVERY_DIR` set to a folder under
  `Claude/gui-test/out`: an app bug can remove the real GPU's device (it did once, 2026-11-27), and recovery
  files must not land in the user's `%LOCALAPPDATA%`. A scripted run never looks for updates unless given a test
  manifest (debug builds only), so tests never ask the real endpoint.
- The hidden desktop runs at the user's 200% DPI (window 1280×800 points); `--ui-scale <s>` (any build) makes the
  window 1280×800 points at s pixels per point whatever the monitor (`egui` zoom factor = s / monitor scale, set in
  `gpu_parts`). Script coordinates are points, so they hit the same widgets; image pixels under a point are the
  same after a fit (Ctrl+0), but not at the open's 1:1 view (100% = one screen pixel per image pixel): m2_history's
  crop drag is 185 × 91 at 200% and 120 × 82 at 1 (both inside the image, the checks are unchanged).
- Gates: `Claude/gui-test/gate.sh` (fmt + clippy `-D warnings` on the local toolchain and on 1.100.0, build, all
  tests; logs in `out/gate/`) and `run-all.ps1 [-Jobs n] [-UiScale s] [-Exe <exe>] [-Only names]`: builds the
  release exe in `target/gui-test-release` (never the user's `target/release`) and the debug one (the update
  scenarios need its test manifest), or refuses an `-Exe` older than the sources; runs every scenario above on
  WARP at `--ui-scale 1`, up to half the logical cores at once, each in its own job (process), hidden desktop
  (`ShaderPaintTest-<name>`), recovery folder (`out/gate/recovery/<name>`) and update manifest
  (`m6_recovery_a` → `m6_recovery_b` share one job and folder); checks each exit code (`scenario.txt` logs 2
  errors on purpose and exits 1, `m6_recovery_a.txt` exits 3) and error lines, the export pairs that must be
  byte-identical, update_offer's "would run" line, no recovery file left; a job that breaks fails the run; prints
  the wall time and PASS / FAIL (exit 1). ~22 s (was ~456 s sequential, debug, 200%, frame waits; 2026-11-27).
  The old runner is `run-all-sequential.ps1`. `make_ui_review.py <n>` writes `scripts/ui_review_after_<n>.txt`
  (screenshots of the main states into `Claude/ui-review/after_<n>/`), run with `run-hidden.ps1` and no
  `--ui-scale`: at the user's 200%, as they see it.
- Script clicks (`drag primary x y x y` with the same point) press and release in one frame, which egui does
  not take as a click: drive menus and buttons through editor state, not clicks.
- `run-hidden.ps1 -SnapshotAfterSeconds <s> -SnapshotPath <png>` captures the whole window, title bar included
  (`snap-window.ps1` started on the hidden desktop: windows are only enumerable from their own desktop);
  `scripts/icon_window.txt` keeps a window open for it.

## Limits

- Minified views alias (no mips). No undo, no settings persistence (window size, dock layout), no DXC embedded in
  the exe (it must find `third_party/dxc` or a `dxc` folder next to it). `#include` in Common needs a DXC include
  handler (not wired). Every layer is canvas-sized. Brushes: a stroke allocates a canvas-sized R32F coverage
  and a copy of the target (fine for now, large on 8K canvases); the shader brush's image parameters can't read
  layers; real pen hardware untested here (pressure path = winit `Touch` force). Recovery: the CPU copies of
  pixel layers (8 bytes/pixel, RGBA16F) and masks (2 bytes/pixel) cost as much system RAM as their VRAM (they
  existed since M2 for undo); a brush stroke in progress at a loss is lost; a real TDR path is untested
  (manual test only). Projects: the history makes files large (a 376 MB in-memory history ≈ 168 MB on disk)
  and every autosave rewrites all of it on the autosave thread (≈ 2 s per write on that document, release); one
  recovery file per open document, offered only once the instance that wrote it has exited. Updates: the first
  CI and release runs (WARP and SM 6.6 on the windows-latest runner, NSIS install, `gh release create`) are
  untested until the first push / tag; the real install + restart path (`ShellExecuteW`, NSIS `/UPDATE /R`) only
  runs from a release build against a published release; a second running instance holds the exe and makes the
  installer fail after 30 s; the installer is not Authenticode-signed (SmartScreen may warn on a manual install).
