# frame-gen-ritz (vendored)

Source: the `frame-gen-ritz` repository, branch `dev`, commit `99e993d`, directory `gpu/`. MIT licence, see `LICENSE`.
Used for frame generation (Linux client only): the V3.5 motion estimate, the Fluidity blend and the synthesis, plus `pacing.h`.

## What is here

| Path | Content |
|---|---|
| `framegen.h`, `framegen.cpp`, `pacing.h` | the library, kept whole (all motion versions stay in the file; only V3.5 is used) |
| `shaders/*.comp, *.glsl` | all shader sources except Learned (`ml_*`) and the debug views (`debug_*`) |
| `spv/*.h` | the compiled SPIR-V, COMMITTED, so a build needs only a C++17 compiler. Regenerate: `./regen-spirv.sh` (needs `glslangValidator`) |
| `tools/cmp.cpp` | the driver that proved our copy produces byte-identical frames to the original library (see below) |
| `../vulkan-headers/` | the Vulkan core headers the library includes (libvulkan is not linked: the library takes function pointers) |

Built variants: Rgba8 (the viewer) and Nv12 (the sender's estimate). Not built, and refused by the library at init with a reason: Learned, Rgb10, F16, P010, debug views.
The library finds them with `__has_include`, so leaving them out needs no source change.

## Our changes (all marked "ritz addition" in the code)

1. `shaders/v3_export.comp`, `shaders/v3_import.comp`: pack the level-0 block field of V3.5 for a host buffer, and replace V3.5's search and regularisation by such a field.
2. `framegen.cpp` / `framegen.h`: `Interpolator::motionFieldLayout`, `recordEstimateExport(cb, prev, curr, dst, off, estimateOnly)`,
   `recordEstimateImport(cb, prev, curr, src, off)` (layout of the field documented in `framegen.h`, "Motion field export / import"),
   two pipelines created with the V3.5 ones, and small hooks in `recordEstimate`.
3. `regen-spirv.sh` replaces the meson build (same glslang flags and variants as upstream `meson.build` for the built set).
4. CrosshairV2 over the whole frame, found on one machine and applied on another: `shaders/ui_v2_export.comp`, `shaders/ui_v2_import.comp`;
   `Interpolator::uiPlaneBytes`, `recordUiExport`, `recordUiImport`, `forgetUi`, `setUiExplicit` (documented in `framegen.h`). `motionFieldLayout` accepts an
   active CrosshairV2 without the estimate fill. `shaders/ui_v2_update.comp`: `pc.track == 2` (set by `recordUiExport` for Nv12 only) tests the brightness alone.

With the new functions unused the output is identical to the original library: `tools/cmp.cpp`, built once against the original sources
(SPIR-V from the original shaders with the same script) and once against this copy, printed identical hashes of the generated frames (V1 and V3 defaults,
V3.5 at flowScale 4 / 2, t = 0.5 and 0.25, 1080p) for 5 real footage pairs.

## Updating from upstream

Copy the three files and the shaders again, re-apply the "ritz addition" hunks (`git diff` against the commit above shows them), run `./regen-spirv.sh`,
and re-run `tools/cmp.cpp` against the upstream sources.
