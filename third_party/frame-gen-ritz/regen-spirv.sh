#!/usr/bin/env bash
# Regenerates spv/*.h (the committed SPIR-V headers) from shaders/*.comp with glslangValidator.
# The variant set mirrors the upstream gpu/meson.build for what we build: the plain (Rgba8) shaders, their -D variants
# (wide search, colour window, V3.5, detail split, learned blend) and the Nv12 colour variants (the sender's format).
# Not built (framegen.cpp probes them with __has_include and refuses them at init): Learned (ml_*), debug views,
# Rgb10 / F16 / P010. Usage: ./regen-spirv.sh   (needs glslangValidator; run from anywhere)
set -euo pipefail
cd "$(dirname "$0")"
command -v glslangValidator >/dev/null || { echo "glslangValidator not found" >&2; exit 1; }
rm -rf spv.new && mkdir spv.new
declare -a jobs
gen() { # name suffix src [defines...]
  local out=$1 vn=$2 src=$3; shift 3
  jobs+=("glslangValidator -V --target-env vulkan1.2 --quiet $* --vn ${vn} -o spv.new/${out}.h shaders/${src}.comp")
}
plain="luma down medhist search median3 subpix pixfield error resolve fallback lookup
 ui_detect ui_box_update ui_box_mask ui_mask ui_inpaint ui_patch ui_v2_update ui_v2_mask ui_v2_lumafill
 blur_lookup blur_error blur_resolve
 v2_medhist v2_search v2_clean v2_morph v2_repick v2_qfield v2_qown v2_qcov v2_qmorph v2_static v2_enclose v2_morph_s v2_qmorph_s
 v3_synth v3_planes v3_pyr v3_hist v3_search v3_search_top v3_dense v3_wide v3_stats
 v3_occl v3_fill v3_project v3_enclose v3_decide v3_anchor v3_guard v35_reg v35_stats v35_rgn
 v3_export v3_import ui_v2_export ui_v2_import"
for s in $plain; do gen ${s}_spv ${s}_spv $s; done
for s in search v2_search; do gen ${s}_wide_spv ${s}_wide_spv $s -DFG_MAXR=12; done
for s in medhist v2_medhist v2_qown v2_qcov; do gen ${s}_wide_spv ${s}_wide_spv $s -DFG_WIDE=1; done
for s in v3_search v3_search_top v3_dense; do gen ${s}_j_spv ${s}_j_spv $s -DV3J=1; done
for s in v3_dense v3_search; do gen ${s}_35_spv ${s}_35_spv $s -DV35=1; done
gen v3_synth_l_spv v3_synth_l_spv v3_synth -DV3L=1
gen v3_synth_b_spv v3_synth_b_spv v3_synth -DV3B=1
colour="luma error resolve fallback ui_detect ui_box_update ui_inpaint ui_patch ui_v2_update ui_v2_lumafill blur_error blur_resolve
 v2_morph v2_morph_s v2_qmorph v2_qmorph_s v3_planes v3_synth ui_inpaint_chroma ui_patch_chroma"
for s in $colour; do gen ${s}_nv12_spv ${s}_nv12_spv $s -DFG_FORMAT_NV12=1; done
gen v3_synth_l_nv12_spv v3_synth_l_nv12_spv v3_synth -DFG_FORMAT_NV12=1 -DV3L=1
printf '%s\n' "${jobs[@]}" | xargs -P "$(nproc)" -I{} sh -c '{}'
# the generated array is declared `unsigned int NAME[]`; upstream's meson output is the same
rm -rf spv && mv spv.new spv
echo "wrote $(ls spv | wc -l) headers"
