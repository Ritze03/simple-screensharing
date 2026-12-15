// A pass that only exists to tell wgpu "these images are used as storage here". wgpu tracks an image's layout from its
// usages and puts storage images in GENERAL, which is what the frame-generation library (recorded raw, right after
// this pass) requires; and after the pass wgpu's own idea of the layout is GENERAL again, so its next transition (to
// the shader-read layout for display) starts from the right layout. The stores never run: a texture has no size 0.
@group(0) @binding(0) var t0: texture_storage_2d<rgba8unorm, write>;
@group(0) @binding(1) var t1: texture_storage_2d<rgba8unorm, write>;
@group(0) @binding(2) var t2: texture_storage_2d<rgba8unorm, write>;
@group(0) @binding(3) var t3: texture_storage_2d<rgba8unorm, write>;

@compute @workgroup_size(1)
fn cs_main() {
    if textureDimensions(t0).x == 0u {
        textureStore(t0, vec2<i32>(0, 0), vec4<f32>(0.0));
        textureStore(t1, vec2<i32>(0, 0), vec4<f32>(0.0));
        textureStore(t2, vec2<i32>(0, 0), vec4<f32>(0.0));
        textureStore(t3, vec2<i32>(0, 0), vec4<f32>(0.0));
    }
}
