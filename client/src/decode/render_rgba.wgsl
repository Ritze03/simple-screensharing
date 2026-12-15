// Display of an RGBA8 picture (a frame-generation ring slot or output) in the video rect: the second half of
// `render.wgsl` for pictures that are already converted.

struct Params {
    // z: 1.0 if the render target is an *Srgb format (output must be linear), as in render.wgsl.
    extra: vec4<f32>,
};

@group(0) @binding(0) var tex: texture_2d<f32>;
@group(0) @binding(1) var samp: sampler;
@group(0) @binding(2) var<uniform> params: Params;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) tc: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) i: u32) -> VsOut {
    let x = f32(i & 1u);
    let y = f32((i >> 1u) & 1u);
    // (built in one expression: a local `var` of this struct trips the Vulkan validation layer's spirv-val)
    return VsOut(vec4<f32>(x * 2.0 - 1.0, 1.0 - y * 2.0, 0.0, 1.0), vec2<f32>(x, y));
}

fn linear_from_srgb(c: vec3<f32>) -> vec3<f32> {
    let cutoff = c < vec3<f32>(0.04045);
    let lower = c / vec3<f32>(12.92);
    let higher = pow((c + vec3<f32>(0.055)) / vec3<f32>(1.055), vec3<f32>(2.4));
    return select(higher, lower, cutoff);
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    var rgb = textureSample(tex, samp, in.tc).rgb;
    if params.extra.z > 0.5 {
        rgb = linear_from_srgb(rgb);
    }
    return vec4<f32>(rgb, 1.0);
}
