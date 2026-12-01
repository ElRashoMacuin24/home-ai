struct Viewport {
    extent: vec2f,
    scale: f32,
    padding: f32,
    offset: vec2f,
    padding2: vec2f,
}

@group(0) @binding(0) var<uniform> viewport: Viewport;
@group(0) @binding(1) var atlas: texture_2d<f32>;
@group(0) @binding(2) var atlas_sampler: sampler;

struct Vertex {
    @builtin(position) position: vec4f,
    @location(0) uv: vec2f,
    @location(1) color: vec4f,
}

@vertex
fn terminal_vertex(@location(0) position: vec2f, @location(1) uv: vec2f, @location(2) color: vec4f) -> Vertex {
    let screen = (position * viewport.scale + viewport.offset) / viewport.extent;
    return Vertex(vec4f(screen * vec2f(2.0, -2.0) + vec2f(-1.0, 1.0), 0.0, 1.0), uv, color);
}

@fragment
fn terminal_fragment(vertex: Vertex) -> @location(0) vec4f {
    var opacity = vertex.color.a;
    if vertex.uv.x >= 0.0 {
        opacity *= textureSampleLevel(atlas, atlas_sampler, vertex.uv, 0.0).r;
    }
    return vec4f(vertex.color.rgb, opacity);
}
