struct Screen {
    extent: vec2f,
    seconds: f32,
    decay: f32,
    background: vec4f,
    tint: vec4f,
    scanlines: f32,
    glow: f32,
    bloom: f32,
    curvature: f32,
    vignette: f32,
    flicker: f32,
    grain: f32,
    fringing: f32,
    roll: f32,
    signal_loss: f32,
    use_history: f32,
    padding: f32,
}

@group(0) @binding(0) var current: texture_2d<f32>;
@group(0) @binding(1) var previous: texture_2d<f32>;
@group(0) @binding(2) var screen_sampler: sampler;
@group(0) @binding(3) var<uniform> screen: Screen;

@vertex
fn fullscreen_vertex(@builtin(vertex_index) index: u32) -> @builtin(position) vec4f {
    let positions = array(vec2f(-1.0, -1.0), vec2f(3.0, -1.0), vec2f(-1.0, 3.0));
    return vec4f(positions[index], 0.0, 1.0);
}

@fragment
fn phosphor_history(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let pixel = vec2i(position.xy);
    let live = textureLoad(current, pixel, 0).rgb;
    if screen.decay <= 0.0 { return vec4f(live, 1.0); }
    let old = textureLoad(previous, pixel, 0).rgb;
    return vec4f(live + max(old - live, vec3f(0.0)) * screen.decay, 1.0);
}

fn phosphor(uv: vec2f) -> vec3f {
    if screen.use_history > 0.0 {
        return textureSampleLevel(previous, screen_sampler, uv, 0.0).rgb;
    }
    return textureSampleLevel(current, screen_sampler, uv, 0.0).rgb;
}

fn noise(pixel: vec2f, frame: f32) -> f32 {
    var p = fract(vec3f(pixel.xyx) * vec3f(0.1031, 0.1030, 0.0973) + frame * 0.013);
    p += dot(p, p.yxz + 33.33);
    return fract((p.x + p.y) * p.z);
}

@fragment
fn crt_composite(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let pixel = position.xy;
    let texel = 1.0 / screen.extent;
    let display_uv = pixel * texel;
    let centered = display_uv * 2.0 - 1.0;
    let radius_squared = dot(centered, centered);
    var uv = display_uv + centered * radius_squared * (screen.curvature * 0.074);

    let roll_phase = fract(screen.seconds * 0.126);
    let sweep = smoothstep(0.87, 0.91, roll_phase) * (1.0 - smoothstep(0.95, 1.0, roll_phase));
    let band = max(0.0, 1.0 - abs(display_uv.y - fract(screen.seconds * 0.68)) * 17.0);
    uv.x += sweep * band * screen.roll * 0.05;
    if screen.signal_loss > 0.0 {
        let slip = noise(vec2f(floor(pixel.y / 3.0), 5.0), floor(screen.seconds * 90.0));
        uv.x += (slip - 0.5) * screen.signal_loss * 0.11;
        uv.y = fract(uv.y + band * screen.signal_loss * 0.025);
    }

    if any(uv < vec2f(0.0)) || any(uv > vec2f(1.0)) {
        return vec4f(screen.background.rgb * 0.40, 1.0);
    }
    var color = phosphor(uv);
    if screen.fringing > 0.0 {
        let shift = vec2f(screen.fringing * texel.x * 2.6, 0.0);
        color.r = phosphor(uv + shift).r;
        color.b = phosphor(uv - shift).b;
    }
    if screen.glow > 0.0 {
        let offset = texel * 1.85;
        let hot = phosphor(uv + vec2f(offset.x, 0.0)) + phosphor(uv - vec2f(offset.x, 0.0))
            + phosphor(uv + vec2f(0.0, offset.y)) + phosphor(uv - vec2f(0.0, offset.y));
        color += max(hot * 0.25 - vec3f(0.11), vec3f(0.0)) * screen.glow * 0.23;
    }
    if screen.bloom > 0.0 {
        let offset = texel * 5.5;
        let hot = phosphor(uv + offset) + phosphor(uv - offset)
            + phosphor(uv + vec2f(offset.x, -offset.y)) + phosphor(uv + vec2f(-offset.x, offset.y));
        color += max(hot * 0.25 - vec3f(0.34), vec3f(0.0)) * screen.bloom * 0.31;
    }

    let scanline = 0.5 + 0.5 * cos(pixel.y * 2.094395);
    color *= 1.0 - scanline * screen.scanlines * 0.23;
    color *= 1.0 - smoothstep(0.28, 1.95, radius_squared) * screen.vignette * 0.51;
    color *= 1.0 - (0.5 + 0.5 * sin(screen.seconds * 176.0)) * screen.flicker * 0.07;
    color += band * sweep * screen.roll * screen.tint.rgb * 0.19;

    if screen.grain > 0.0 || screen.signal_loss > 0.0 {
        let snow = noise(floor(pixel), floor(screen.seconds * 60.0));
        color += (snow - 0.42) * screen.grain * 0.020 * screen.tint.rgb;
        let line = noise(vec2f(0.0, floor(pixel.y * 0.72)), floor(screen.seconds * 30.0));
        let static_color = screen.tint.rgb * (0.014 + 0.22 * pow(snow, 2.3) + line * 0.085 + band * 0.08);
        color = mix(color, static_color, screen.signal_loss * 0.82);
    }
    return vec4f(max(color, vec3f(0.0)), 1.0);
}
