// Converts decoded I420 planes into the sRGB the compositor samples.

struct Transform {
    rows: array<vec4<f32>, 3>,
    offset: vec4<f32>,
};

@group(0) @binding(0) var luma_plane: texture_2d<f32>;
@group(0) @binding(1) var chroma_u_plane: texture_2d<f32>;
@group(0) @binding(2) var chroma_v_plane: texture_2d<f32>;
@group(0) @binding(3) var plane_sampler: sampler;
@group(0) @binding(4) var<uniform> transform: Transform;

struct VertexOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> VertexOutput {
    // One oversized triangle covering the target: UV (0,0) is the top-left
    // corner, so clip (-1,1), and UV 2 is one target width past the right edge.
    let corner = vec2<f32>(f32((index << 1u) & 2u), f32(index & 2u));
    var out: VertexOutput;
    out.position = vec4<f32>(corner.x * 2.0 - 1.0, 1.0 - corner.y * 2.0, 0.0, 1.0);
    out.uv = corner;
    return out;
}

// The image format is sRGB, so the shader writes linear light.
fn to_linear(srgb: vec3<f32>) -> vec3<f32> {
    let low = srgb / 12.92;
    let high = pow((srgb + 0.055) / 1.055, vec3<f32>(2.4));
    return select(low, high, srgb > vec3<f32>(0.04045));
}

@fragment
fn fs_main(in: VertexOutput) -> @location(0) vec4<f32> {
    // Chroma shares the luma UV; bilinear sampling covers the half-resolution
    // planes and doubles as the downscale when the target is smaller.
    let sample = vec3<f32>(
        textureSample(luma_plane, plane_sampler, in.uv).r,
        textureSample(chroma_u_plane, plane_sampler, in.uv).r,
        textureSample(chroma_v_plane, plane_sampler, in.uv).r,
    );
    let rgb = clamp(
        vec3<f32>(
            dot(transform.rows[0].xyz, sample) + transform.offset.x,
            dot(transform.rows[1].xyz, sample) + transform.offset.y,
            dot(transform.rows[2].xyz, sample) + transform.offset.z,
        ),
        vec3<f32>(0.0),
        vec3<f32>(1.0),
    );
    return vec4<f32>(to_linear(rgb), 1.0);
}
