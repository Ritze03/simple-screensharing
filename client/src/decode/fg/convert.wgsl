// NV12 -> RGBA8 (gamma-encoded R'G'B', not linear) for frame generation: the same maths as `decode/render.wgsl`
// (the affine rows fold in the matrix and the range expansion, `render::yuv_to_rgb_rows`), evaluated once per pixel
// at 1:1 with the same bilinear chroma sampling, into the image the frame-generation library reads.

struct Params {
    r: vec4<f32>,
    g: vec4<f32>,
    b: vec4<f32>,
    // xy: luma->chroma texture coordinate scale (odd sizes), zw unused
    extra: vec4<f32>,
};

@group(0) @binding(0) var y_tex: texture_2d<f32>;
@group(0) @binding(1) var uv_tex: texture_2d<f32>;
@group(0) @binding(2) var samp: sampler;
@group(0) @binding(3) var<uniform> params: Params;
@group(0) @binding(4) var out_tex: texture_storage_2d<rgba8unorm, write>;

@compute @workgroup_size(8, 8)
fn cs_main(@builtin(global_invocation_id) id: vec3<u32>) {
    let dims = textureDimensions(out_tex);
    if id.x >= dims.x || id.y >= dims.y {
        return;
    }
    let tc = (vec2<f32>(id.xy) + vec2<f32>(0.5)) / vec2<f32>(dims);
    let luma = textureSampleLevel(y_tex, samp, tc, 0.0).r;
    let chroma = textureSampleLevel(uv_tex, samp, tc * params.extra.xy, 0.0).rg;
    let v = vec4<f32>(luma, chroma.x, chroma.y, 1.0);
    let rgb = clamp(vec3<f32>(dot(params.r, v), dot(params.g, v), dot(params.b, v)), vec3<f32>(0.0), vec3<f32>(1.0));
    textureStore(out_tex, vec2<i32>(id.xy), vec4<f32>(rgb, 1.0));
}
