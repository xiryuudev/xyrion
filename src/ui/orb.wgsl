// Xyrion holographic orb shader.
//
// Rendered by `egui_wgpu::CallbackTrait` inside the rect allocated for the orb.
// Three presets:
//   0 = plasma orb  (raymarched SDF sphere with fbm displacement + HUD rings)
//   1 = reactor     (bright core, rotating segmented rings, cross flare)
//   2 = particles   (wireframe / particle sphere with noise jitter)
// State-driven palette:
//   0 booting, 1 idle, 2 listening, 3 thinking, 4 executing, 5 speaking,
//   6 awaiting-confirm, 7 error, 8 offline.
//
// The render pipeline is chosen per target format: `fs_main_gamma` writes
// gamma-space colours for the usual Rgba8Unorm/Bgra8Unorm surface, while
// `fs_main_linear` converts to linear for sRGB surfaces.
//
// Uniform layout (80 bytes, matches `OrbUniforms` in orb.rs):
//   0  time: f32          4  state: u32         8  preset: u32
//   12 level: f32         16 intensity: f32     20..32 pads
//   32 accent: vec3<f32>  44 pad                48 rect_origin: vec2<f32>
//   56 rect_size: vec2<f32> 64 pixels_per_point: f32, 68..80 pads

struct OrbUniforms {
    time: f32,
    state: u32,
    preset: u32,
    level: f32,
    intensity: f32,
    pad0: f32,
    pad1: f32,
    pad2: f32,
    accent: vec3<f32>,
    pad3: f32,
    rect_origin: vec2<f32>,
    rect_size: vec2<f32>,
    pixels_per_point: f32,
    pad4: f32,
    pad5: f32,
    pad6: f32,
};

@group(0) @binding(0) var<uniform> u: OrbUniforms;

const PI: f32 = 3.14159265359;
const TAU: f32 = 6.28318530718;

// ────────────────────────────── hashes & noise ──────────────────────────────

fn hash21(p: vec2<f32>) -> f32 {
    var p3 = fract(vec3<f32>(p.x, p.y, p.x) * 0.1031);
    p3 = p3 + dot(p3, vec3<f32>(p3.y, p3.z, p3.x) + 33.33);
    return fract((p3.x + p3.y) * p3.z);
}

fn hash31(p: vec3<f32>) -> f32 {
    var p3 = fract(p * 0.1031);
    p3 = p3 + dot(p3, vec3<f32>(p3.y, p3.z, p3.x) + 33.33);
    return fract((p3.x + p3.y) * p3.z);
}

fn noise2(p: vec2<f32>) -> f32 {
    let i = floor(p);
    let f = fract(p);
    let w = f * f * (3.0 - 2.0 * f);
    let a = hash21(i);
    let b = hash21(i + vec2<f32>(1.0, 0.0));
    let c = hash21(i + vec2<f32>(0.0, 1.0));
    let d = hash21(i + vec2<f32>(1.0, 1.0));
    return mix(mix(a, b, w.x), mix(c, d, w.x), w.y);
}

fn noise3(p: vec3<f32>) -> f32 {
    let i = floor(p);
    let f = fract(p);
    let w = f * f * (3.0 - 2.0 * f);
    let n000 = hash31(i + vec3<f32>(0.0, 0.0, 0.0));
    let n100 = hash31(i + vec3<f32>(1.0, 0.0, 0.0));
    let n010 = hash31(i + vec3<f32>(0.0, 1.0, 0.0));
    let n110 = hash31(i + vec3<f32>(1.0, 1.0, 0.0));
    let n001 = hash31(i + vec3<f32>(0.0, 0.0, 1.0));
    let n101 = hash31(i + vec3<f32>(1.0, 0.0, 1.0));
    let n011 = hash31(i + vec3<f32>(0.0, 1.0, 1.0));
    let n111 = hash31(i + vec3<f32>(1.0, 1.0, 1.0));
    let x00 = mix(n000, n100, w.x);
    let x10 = mix(n010, n110, w.x);
    let x01 = mix(n001, n101, w.x);
    let x11 = mix(n011, n111, w.x);
    return mix(mix(x00, x10, w.y), mix(x01, x11, w.y), w.z);
}

fn fbm2(p0: vec2<f32>) -> f32 {
    var p = p0;
    var a = 0.5;
    var s = 0.0;
    for (var i: i32 = 0; i < 4; i = i + 1) {
        s = s + a * noise2(p);
        p = p * 2.03 + vec2<f32>(11.7, 5.3);
        a = a * 0.5;
    }
    return s;
}

fn fbm3(p0: vec3<f32>) -> f32 {
    var p = p0;
    var a = 0.55;
    var s = 0.0;
    for (var i: i32 = 0; i < 2; i = i + 1) {
        s = s + a * noise3(p);
        p = p * 2.07 + vec3<f32>(5.1, 3.3, 7.7);
        a = a * 0.5;
    }
    return s;
}

// ──────────────────────────────── 2D helpers ────────────────────────────────

// Soft ring: 1 at `radius`, falling to 0 at `radius ± width`.
fn ring(r: f32, radius: f32, width: f32) -> f32 {
    return 1.0 - smoothstep(width * 0.25, width, abs(r - radius));
}

// Dashes around a circle. `phase` is in radians, `duty` in (0, 0.5).
fn dash(ang: f32, count: f32, phase: f32, duty: f32) -> f32 {
    let a = fract((ang + phase) / TAU * count + 0.5);
    let d = abs(a - 0.5);
    return 1.0 - smoothstep(duty - 0.07, duty, d);
}

// Arc starting at `start` radians with angular length `span` radians.
fn arc(ang: f32, start: f32, span: f32) -> f32 {
    let a = fract((ang - start) / TAU + 1.0);
    let s = span / TAU;
    return smoothstep(0.0, 0.02, a) * (1.0 - smoothstep(s - 0.02, s, a));
}

fn seg_dist(p: vec2<f32>, a: vec2<f32>, b: vec2<f32>) -> f32 {
    let pa = p - a;
    let ba = b - a;
    let h = clamp(dot(pa, ba) / max(dot(ba, ba), 0.000001), 0.0, 1.0);
    return length(pa - ba * h);
}

// ────────────────────────────── state palette ───────────────────────────────

struct Mood {
    col: vec3<f32>,
    glow: f32,
    speed: f32,
    reactive: f32,
};

fn mood_for(t: f32, lvl: f32, state: u32, accent: vec3<f32>) -> Mood {
    var m: Mood;
    if (state == 0u) {
        // Booting
        m.col = accent * 0.85 + vec3<f32>(0.02, 0.04, 0.05);
        m.glow = 0.74 + 0.20 * sin(t * 2.2);
        m.speed = 1.25;
        m.reactive = 0.35;
    } else if (state == 2u) {
        // Listening
        m.col = accent * 1.05 + vec3<f32>(0.05, 0.09, 0.10);
        m.glow = 0.98 + 0.24 * lvl;
        m.speed = 1.15;
        m.reactive = 1.15;
    } else if (state == 3u) {
        // Thinking
        m.col = mix(vec3<f32>(0.63, 0.46, 1.0), vec3<f32>(0.95, 0.90, 1.0), 0.35);
        m.glow = 1.02 + 0.14 * sin(t * 3.1);
        m.speed = 2.0;
        m.reactive = 0.55;
    } else if (state == 4u) {
        // Executing
        m.col = vec3<f32>(1.0, 0.70, 0.22);
        m.glow = 0.98;
        m.speed = 1.7;
        m.reactive = 0.5;
    } else if (state == 5u) {
        // Speaking
        m.col = mix(accent, vec3<f32>(0.93, 0.99, 1.0), 0.68);
        m.glow = 1.12 + 0.32 * lvl;
        m.speed = 1.55;
        m.reactive = 1.6;
    } else if (state == 6u) {
        // Awaiting confirmation
        m.col = vec3<f32>(1.0, 0.68, 0.20);
        m.glow = 0.84 + 0.24 * (0.5 + 0.5 * sin(t * 4.2));
        m.speed = 0.9;
        m.reactive = 0.3;
    } else if (state == 7u) {
        // Error
        m.col = vec3<f32>(1.0, 0.24, 0.28);
        m.glow = 0.78 + 0.22 * hash21(vec2<f32>(floor(t * 14.0), 3.0));
        m.speed = 2.3;
        m.reactive = 0.45;
    } else if (state == 8u) {
        // Offline
        m.col = accent * 0.32;
        m.glow = 0.36 + 0.16 * hash21(vec2<f32>(floor(t * 3.0), 9.0));
        m.speed = 0.35;
        m.reactive = 0.1;
    } else {
        // Idle
        m.col = accent * 0.74;
        m.glow = 0.72 + 0.10 * sin(t * 0.9);
        m.speed = 0.6;
        m.reactive = 0.35;
    }
    return m;
}

// ─────────────────────────────── plasma orb ─────────────────────────────────

fn orb_sdf(q: vec3<f32>, t: f32, energy: f32) -> f32 {
    let amp = 0.070 + 0.085 * energy;
    let w = q * 2.45 + vec3<f32>(0.0, t * 0.24, t * 0.17);
    let n = fbm3(w);
    let d = (n - 0.41) * 2.25;
    return length(q) - (0.57 + d * amp);
}

fn orb_normal(pos: vec3<f32>, t: f32, energy: f32) -> vec3<f32> {
    let e = 0.013;
    let k1 = vec3<f32>(1.0, -1.0, -1.0);
    let k2 = vec3<f32>(-1.0, -1.0, 1.0);
    let k3 = vec3<f32>(-1.0, 1.0, -1.0);
    let k4 = vec3<f32>(1.0, 1.0, 1.0);
    let d1 = orb_sdf(pos + k1 * e, t, energy);
    let d2 = orb_sdf(pos + k2 * e, t, energy);
    let d3 = orb_sdf(pos + k3 * e, t, energy);
    let d4 = orb_sdf(pos + k4 * e, t, energy);
    return normalize(k1 * d1 + k2 * d2 + k3 * d3 + k4 * d4);
}

// Returns premultiplied emission in rgb and occlusion in a.
fn plasma_orb(p: vec2<f32>, t: f32, energy: f32, m: Mood) -> vec4<f32> {
    let ro = vec3<f32>(0.0, 0.0, -2.35);
    let rd = normalize(vec3<f32>(p.x, p.y, 1.55));
    var tt = 0.85;
    var hit = false;
    var min_d = 1.0;
    for (var i: i32 = 0; i < 36; i = i + 1) {
        let q = ro + rd * tt;
        let d = orb_sdf(q, t, energy);
        min_d = min(min_d, d);
        if (d < 0.0022) {
            hit = true;
            break;
        }
        tt = tt + max(d * 0.60, 0.016);
        if (tt > 3.4) {
            break;
        }
    }
    if (!hit) {
        let edge = 1.0 - smoothstep(0.0, 0.060, min_d);
        return vec4<f32>(m.col * edge * 0.42, edge * 0.38);
    }

    let pos = ro + rd * tt;
    let n = orb_normal(pos, t, energy);
    let v = -rd;
    let ndv = clamp(dot(n, v), 0.0, 1.0);
    let fresnel = pow(1.0 - ndv, 3.0);

    // Domain-warped plasma on the surface.
    let sw = pos * 2.7 + vec3<f32>(t * 0.32, -t * 0.26, t * 0.20);
    let w1 = fbm2(sw.xy * 1.3 + vec2<f32>(sw.z * 0.9, t * 0.25));
    let w2 = fbm2(sw.yz * 1.5 + vec2<f32>(sw.x * 1.1, -t * 0.22));
    let plasma = fbm2(sw.xy * 1.7 + vec2<f32>(w1 * 2.2, w2 * 2.2) + vec2<f32>(t * 0.35, 0.0));
    let veins = pow(clamp(1.0 - abs(plasma * 2.0 - 1.0) * 2.6, 0.0, 1.0), 3.0);
    let filament = pow(clamp(1.0 - abs(w2 * 2.0 - 1.0) * 2.8, 0.0, 1.0), 5.0);

    let ldir = normalize(vec3<f32>(-0.42, 0.66, -0.62));
    let diff = clamp(dot(n, ldir), 0.0, 1.0);
    let rim = pow(1.0 - ndv, 2.4);
    let core = pow(ndv, 3.0);
    let white = vec3<f32>(1.0, 0.985, 0.96);

    var c = m.col * (0.08 + 0.40 * diff);
    c += m.col * veins * (0.55 + 0.85 * energy);
    c += mix(m.col, white, 0.65) * pow(veins, 2.0) * (0.35 + 0.60 * energy);
    c += white * filament * (0.22 + 0.45 * energy) * (0.35 + 0.65 * ndv);
    c += mix(m.col, white, 0.5) * core * (0.55 + 0.65 * energy);
    c += m.col * fresnel * 2.6 * (0.75 + 0.5 * m.glow);
    c += m.col * rim * 0.5;
    return vec4<f32>(c * 0.92, 1.0);
}

// ──────────────────────────── HUD rings (2D) ────────────────────────────────

fn hud(p: vec2<f32>, r: f32, ang: f32, t: f32, energy: f32, m: Mood, st: u32) -> vec3<f32> {
    let spin = t * (0.35 + 0.40 * m.speed);
    let c = m.col;
    let white = vec3<f32>(0.96, 0.99, 1.0);
    var acc = vec3<f32>(0.0);

    // Outer guide ring.
    acc += c * ring(r, 0.86, 0.007) * 0.55;

    // Ticks: 60 small ones with 12 major marks, slowly drifting.
    let tick_small = dash(ang + spin * 0.25, 60.0, 0.0, 0.16);
    let tick_major = dash(ang + spin * 0.25, 12.0, 0.0, 0.14);
    acc += c * tick_small * smoothstep(0.870, 0.876, r) * (1.0 - smoothstep(0.892, 0.900, r)) * 0.58;
    acc += c * tick_major * smoothstep(0.870, 0.876, r) * (1.0 - smoothstep(0.906, 0.918, r)) * 0.95;

    // Rotating arcs at 0.74.
    let a1 = arc(ang, spin * 1.15, 2.30);
    let a2 = arc(ang, -spin * 0.75 + 2.70, 1.50);
    let a3 = arc(ang, spin * 1.70 + 4.40, 0.90);
    let arcs = a1 + a2 * 0.75 + a3 * 0.55;
    acc += c * ring(r, 0.74, 0.006) * arcs * 0.95;
    acc += c * (1.0 - smoothstep(0.0, 0.055, abs(r - 0.74))) * arcs * 0.15;

    // Fine dashed ring at 0.80.
    let d1 = dash(ang - spin * 0.9, 24.0, 0.0, 0.20);
    acc += mix(c, white, 0.2) * ring(r, 0.80, 0.005) * d1 * 0.62;

    // Radial energy rays between the orb and the arcs.
    let rays = pow(max(0.0, sin(ang * 20.0 + spin * 1.4 + r * 3.0)), 26.0);
    let ray_mask = smoothstep(0.60, 0.68, r) * (1.0 - smoothstep(0.72, 0.745, r));
    acc += c * rays * ray_mask * (0.22 + 0.42 * energy);

    // State-specific ring behaviour.
    if (st == 2u) {
        // Listening: expanding ripples.
        let ph = fract(t * 0.55);
        let rip = ring(r, 0.62 + ph * 0.30, 0.013) * (1.0 - ph) * (0.35 + 0.65 * energy);
        let ph2 = fract(t * 0.55 + 0.5);
        let rip2 = ring(r, 0.62 + ph2 * 0.30, 0.013) * (1.0 - ph2) * (0.35 + 0.65 * energy);
        acc += mix(c, white, 0.35) * (rip + rip2) * 0.95;
    } else if (st == 3u) {
        // Thinking: fast violet swirl bands.
        let sw = 0.5 + 0.5 * sin(ang * 4.0 + t * 5.0 - r * 22.0);
        let band = smoothstep(0.655, 0.695, r) * (1.0 - smoothstep(0.745, 0.790, r));
        acc += mix(c, white, 0.4) * band * pow(sw, 3.0) * 0.72;
        acc += c * ring(r, 0.70 + 0.02 * sin(t * 6.0), 0.012) * 0.60;
    } else if (st == 4u) {
        // Executing: heavy rotating amber segments + spokes.
        let seg = dash(ang + spin * 2.3, 8.0, 0.0, 0.30);
        acc += c * ring(r, 0.80, 0.020) * seg * 1.30;
        acc += c * ring(r, 0.80, 0.070) * seg * 0.28;
        let spokes = pow(max(0.0, sin(ang * 6.0 - spin * 4.0)), 22.0);
        let spoke_mask = smoothstep(0.60, 0.68, r) * (1.0 - smoothstep(0.72, 0.80, r));
        acc += mix(c, white, 0.2) * spokes * spoke_mask * (0.45 + 0.55 * energy);
    } else if (st == 5u) {
        // Speaking: rings pulse with the voice level.
        let pul = 0.5 + 0.5 * sin(t * 9.0);
        acc += mix(c, white, 0.4) * ring(r, 0.74 + 0.025 * pul, 0.012) * (0.5 + 0.7 * energy);
        acc += c * ring(r, 0.86, 0.012) * (0.4 + 0.6 * energy);
    } else if (st == 6u) {
        // Awaiting confirmation: pulsing ring.
        let pul = 0.5 + 0.5 * sin(t * 4.0);
        let pr = 0.78 + 0.04 * pul;
        acc += c * ring(r, pr, 0.016) * (0.7 + 0.7 * pul);
        acc += c * (1.0 - smoothstep(0.0, 0.085, abs(r - pr))) * (0.16 + 0.26 * pul);
    } else if (st == 7u) {
        // Error: broken red arcs with flicker.
        let flick = 0.5 + 0.5 * hash21(vec2<f32>(floor(t * 16.0), 5.0));
        let broken = dash(ang + spin * 3.0, 9.0, 0.0, 0.17);
        acc += c * ring(r, 0.78, 0.016) * broken * (0.6 + 0.9 * flick);
        acc += c * ring(r, 0.86, 0.010) * flick * 0.8;
        acc += c * ring(r, 0.70, 0.012) * (1.0 - broken) * 0.5 * flick;
    } else if (st == 8u) {
        // Offline: dim flicker.
        let fl = 0.40 + 0.35 * hash21(vec2<f32>(floor(t * 2.5), 1.0));
        acc *= fl;
    } else if (st == 0u) {
        // Booting: sweeping arc.
        let sweep = arc(ang, t * 2.6, 1.40) + arc(ang, t * 2.6 + 2.20, 0.60) * 0.6;
        acc += mix(c, white, 0.45) * ring(r, 0.80, 0.018) * sweep * 1.4;
        acc += mix(c, white, 0.30) * (1.0 - smoothstep(0.0, 0.085, abs(r - 0.80))) * sweep * 0.32;
    } else if (st == 1u) {
        // Idle: gentle breathing.
        let br = 0.5 + 0.5 * sin(t * 0.9);
        acc *= 0.72 + 0.20 * br;
    }
    return acc;
}

// ──────────────────────────────── reactor ───────────────────────────────────

fn reactor(p: vec2<f32>, r: f32, ang: f32, t: f32, energy: f32, m: Mood, st: u32) -> vec3<f32> {
    let c = m.col;
    let white = vec3<f32>(1.0, 0.98, 0.94);
    let spin = t * (0.45 + 0.42 * m.speed);
    var acc = vec3<f32>(0.0);

    // Bright core.
    let core = exp(-r * r * 46.0);
    let core2 = exp(-r * r * 12.0);
    let core3 = exp(-r * r * 3.2);
    acc += mix(c, white, 0.70) * core * (1.5 + 0.9 * energy);
    acc += c * core2 * (0.85 + 0.60 * energy);
    acc += c * core3 * 0.26;

    // Plasma corona: a noisy ring hugging the core.
    let rn = fbm2(p * 3.4 + vec2<f32>(t * 0.55, -t * 0.42));
    let halo_r = 0.27 + 0.06 * (rn - 0.45) + 0.025 * sin(t * 2.2 + ang * 3.0);
    let halo = 1.0 - smoothstep(0.0, 0.075, abs(r - halo_r));
    acc += mix(c, white, 0.40) * halo * (0.85 + 0.65 * energy);
    acc += c * (1.0 - smoothstep(0.0, 0.20, abs(r - halo_r))) * 0.22;

    // Heavy rotating segments at 0.68.
    let seg1 = dash(ang - spin * 1.15, 6.0, 0.0, 0.27);
    let r1 = 0.68 + 0.012 * sin(t * 1.6);
    acc += c * ring(r, r1, 0.020) * seg1 * 1.25;
    acc += c * (1.0 - smoothstep(0.0, 0.070, abs(r - r1))) * seg1 * 0.24;

    // Counter-rotating fine dashes at 0.78.
    let seg2 = dash(ang + spin * 1.9, 30.0, 0.0, 0.20);
    acc += mix(c, white, 0.30) * ring(r, 0.78, 0.007) * seg2 * 0.68;

    // Thin outer ring.
    acc += c * ring(r, 0.84, 0.006) * 0.50;

    // Anamorphic cross flare.
    let fx = exp(-abs(p.y) * 60.0) * exp(-abs(p.x) * 3.2);
    let fy = exp(-abs(p.x) * 60.0) * exp(-abs(p.y) * 3.2);
    acc += mix(c, white, 0.55) * (fx + fy) * (0.28 + 0.38 * energy);

    // Energy spokes between core and ring.
    let spokes = pow(max(0.0, sin(ang * 3.0 - spin * 3.2)), 20.0);
    let spoke_mask = smoothstep(0.24, 0.40, r) * (1.0 - smoothstep(0.52, 0.66, r));
    acc += c * spokes * spoke_mask * (0.35 + 0.55 * energy);

    // State-specific touches.
    if (st == 2u) {
        let ph = fract(t * 0.6);
        acc += mix(c, white, 0.40) * ring(r, 0.34 + ph * 0.46, 0.018) * (1.0 - ph) * (0.35 + 0.65 * energy);
    } else if (st == 3u) {
        acc += mix(c, white, 0.50) * ring(r, 0.55 + 0.03 * sin(t * 5.0), 0.022) * (0.40 + 0.35 * sin(t * 7.0 + ang * 2.0));
    } else if (st == 6u) {
        let pul = 0.5 + 0.5 * sin(t * 4.0);
        acc += c * ring(r, 0.88, 0.018) * (0.35 + 0.60 * pul);
        acc += c * (1.0 - smoothstep(0.0, 0.08, abs(r - 0.88))) * (0.06 + 0.14 * pul);
    } else if (st == 7u) {
        let flick = 0.5 + 0.5 * hash21(vec2<f32>(floor(t * 15.0), 2.0));
        let broken = dash(ang + spin * 3.0, 9.0, 0.0, 0.17);
        acc *= 0.55 + 0.60 * flick;
        acc += c * ring(r, 0.84, 0.016) * (1.0 - broken) * 0.70 * flick;
    }
    return acc;
}

// ──────────────────────────────── particles ─────────────────────────────────

fn particles(p: vec2<f32>, r: f32, ang: f32, t: f32, energy: f32, m: Mood, st: u32) -> vec3<f32> {
    let c = m.col;
    let white = vec3<f32>(0.94, 0.98, 1.0);
    let spin = t * (0.35 + 0.28 * m.speed);
    let tilt = 0.40 + 0.08 * sin(t * 0.45);
    let scale = 0.66 + 0.06 * energy + 0.02 * sin(t * 1.8);
    let ct = cos(tilt);
    let stl = sin(tilt);
    let cy = cos(spin);
    let sy = sin(spin);
    var acc = vec3<f32>(0.0);

    // Soft inner glow so the sphere reads as a volume.
    let core = exp(-r * r * 20.0);
    acc += mix(c, white, 0.45) * core * (0.14 + 0.20 * energy);

    let lat_n = 6.0;
    let lon_n = 20.0;
    for (var i: i32 = 0; i < 7; i = i + 1) {
        let fi = f32(i);
        let lat = (fi / lat_n - 0.5) * PI * 0.92;
        let rad = cos(lat);
        let y0 = sin(lat);
        for (var j: i32 = 0; j < 20; j = j + 1) {
            let fj = f32(j);
            let lon = fj / lon_n * TAU;

            // Per-vertex jitter, stronger with audio energy.
            let j1 = hash21(vec2<f32>(fi * 3.17 + 1.3, fj * 1.73 + 2.1)) - 0.5;
            let j2 = 0.5 * sin(t * 1.1 + fi * 0.8 + fj * 0.55);
            let rr = rad * (1.0 + (j1 + 0.12 * j2) * (0.08 + 0.26 * energy));
            let yy = y0 + j1 * 0.10 * (0.25 + energy);

            let x0 = cos(lon) * rr;
            let z0 = sin(lon) * rr;
            let qx = x0 * cy + z0 * sy;
            let qz = -x0 * sy + z0 * cy;
            let qy = yy * ct - qz * stl;
            let qz2 = yy * stl + qz * ct;
            let p3 = vec3<f32>(qx, qy, qz2);
            let persp = 1.0 / (1.0 + p3.z * 0.30);
            let sp = p3.xy * scale * persp;
            let depth = clamp(0.5 - 0.5 * p3.z, 0.0, 1.0);

            let dd = length(p - sp);
            let glow = exp(-dd * dd * 5200.0);
            acc += mix(c, white, 0.25 + 0.45 * depth) * glow * (0.30 + 0.85 * depth) * (0.65 + 0.55 * energy);

            // Wire to the next longitude vertex on the same latitude.
            let fj2 = fj + 1.0;
            let w1 = hash21(vec2<f32>(fi * 3.17 + 1.3, fj2 * 1.73 + 2.1)) - 0.5;
            let w2 = 0.5 * sin(t * 1.1 + fi * 0.8 + fj2 * 0.55);
            let rr2 = rad * (1.0 + (w1 + 0.12 * w2) * (0.08 + 0.26 * energy));
            let lon2 = lon + TAU / lon_n;
            let x1 = cos(lon2) * rr2;
            let z1 = sin(lon2) * rr2;
            let ax = x1 * cy + z1 * sy;
            let az = -x1 * sy + z1 * cy;
            let ay = yy * ct - az * stl;
            let az2 = yy * stl + az * ct;
            let sp2 = vec3<f32>(ax, ay, az2).xy * scale * (1.0 / (1.0 + az2 * 0.30));
            let ld = seg_dist(p, sp, sp2);
            let line = exp(-ld * ld * 9000.0);
            acc += mix(c, white, 0.2 + 0.3 * depth) * line * (0.09 + 0.22 * depth) * (0.55 + 0.60 * energy);

            // Wire to the next latitude vertex on the same longitude.
            let lat2 = ((fi + 1.0) / lat_n - 0.5) * PI * 0.92;
            let rad3 = cos(lat2);
            let y3 = sin(lat2);
            let j3 = hash21(vec2<f32>((fi + 1.0) * 3.17 + 1.3, fj * 1.73 + 2.1)) - 0.5;
            let j4 = 0.5 * sin(t * 1.1 + (fi + 1.0) * 0.8 + fj * 0.55);
            let rr3 = rad3 * (1.0 + (j3 + 0.12 * j4) * (0.08 + 0.26 * energy));
            let yy3 = y3 + j3 * 0.10 * (0.25 + energy);
            let x2 = cos(lon) * rr3;
            let z2 = sin(lon) * rr3;
            let bx = x2 * cy + z2 * sy;
            let bz = -x2 * sy + z2 * cy;
            let by = yy3 * ct - bz * stl;
            let bz2 = yy3 * stl + bz * ct;
            let sp3 = vec3<f32>(bx, by, bz2).xy * scale * (1.0 / (1.0 + bz2 * 0.30));
            let ld2 = seg_dist(p, sp, sp3);
            let line2 = exp(-ld2 * ld2 * 9000.0);
            acc += mix(c, white, 0.15 + 0.25 * depth) * line2 * (0.07 + 0.18 * depth) * (0.55 + 0.60 * energy);
        }
    }

    // State-specific touches.
    if (st == 2u) {
        let ph = fract(t * 0.55);
        acc += mix(c, white, 0.4) * ring(r, 0.60 + ph * 0.28, 0.012) * (1.0 - ph) * (0.35 + 0.65 * energy);
    } else if (st == 4u) {
        let seg = dash(ang + spin * 2.4, 8.0, 0.0, 0.30);
        acc += c * ring(r, 0.80, 0.018) * seg * 1.0;
        acc += c * (1.0 - smoothstep(0.0, 0.065, abs(r - 0.80))) * seg * 0.22;
    } else if (st == 6u) {
        let pul = 0.5 + 0.5 * sin(t * 4.0);
        acc += c * ring(r, 0.80 + 0.035 * pul, 0.016) * (0.55 + 0.65 * pul);
    } else if (st == 7u) {
        let flick = 0.5 + 0.5 * hash21(vec2<f32>(floor(t * 15.0), 4.0));
        acc *= 0.55 + 0.60 * flick;
    }
    return acc;
}

// ──────────────────────────────── dust / motes ──────────────────────────────

fn dust(p: vec2<f32>, t: f32, m: Mood) -> vec3<f32> {
    var acc = vec3<f32>(0.0);
    for (var i: i32 = 0; i < 16; i = i + 1) {
        let fi = f32(i);
        let seed = hash21(vec2<f32>(fi * 7.13 + 0.7, 2.71));
        let seed2 = hash21(vec2<f32>(fi * 3.77 + 1.1, 9.13));
        let orbit_r = 0.60 + 0.36 * seed2;
        let speed = (0.10 + 0.32 * seed) * (0.6 + 0.55 * m.speed);
        let a = fi * 2.399963 + t * speed * (0.8 + 0.6 * seed);
        let tw = 0.55 + 0.45 * sin(t * (1.2 + 2.5 * seed) + fi * 2.1);
        let cpos = vec2<f32>(cos(a), sin(a)) * orbit_r;
        let d = length(p - cpos);
        let spark = exp(-d * d * 1600.0) * tw * (0.35 + 0.65 * seed);
        acc += mix(m.col, vec3<f32>(1.0, 1.0, 1.0), 0.42) * spark;
    }
    return acc;
}

// ─────────────────────────────── main shading ───────────────────────────────

fn orb_pixel(frag: vec2<f32>) -> vec4<f32> {
    let t = u.time;
    let lvl = clamp(u.level, 0.0, 1.0);
    let inten = clamp(u.intensity, 0.3, 2.0);
    let size = max(u.rect_size, vec2<f32>(1.0, 1.0));
    let half_min = min(size.x, size.y) * 0.5;
    let p = (frag - u.rect_origin - size * 0.5) / half_min;
    let r = length(p);
    let ang = atan2(p.y, p.x);
    let m = mood_for(t, lvl, u.state, u.accent);
    let energy = clamp(lvl * m.reactive, 0.0, 1.0);
    let bright = (0.74 + 0.36 * inten) * m.glow;

    // Base matches the app background (#05090f in gamma space).
    var rgb = vec3<f32>(0.0196, 0.0353, 0.0588);

    if (u.preset == 0u) {
        // Soft halo behind the plasma orb.
        let halo = exp(-dot(p, p) * 2.6) * (0.16 + 0.30 * energy);
        rgb += m.col * halo * 0.55;
        let body = plasma_orb(p, t, energy, m);
        rgb = rgb * (1.0 - body.a) + body.rgb;
        rgb += hud(p, r, ang, t, energy, m, u.state);
    } else if (u.preset == 1u) {
        rgb += reactor(p, r, ang, t, energy, m, u.state);
        rgb += hud(p, r, ang, t, energy, m, u.state) * 0.30;
    } else {
        rgb += particles(p, r, ang, t, energy, m, u.state);
        rgb += hud(p, r, ang, t, energy, m, u.state) * 0.55;
    }

    rgb += dust(p, t, m) * (0.55 + 0.35 * inten);

    // Subtle CRT scanlines + a slow sweeping scan band.
    let scan = 0.93 + 0.07 * sin(frag.y * 1.35 + t * 5.0);
    rgb *= scan;
    let band_y = fract(t * 0.07) * size.y;
    let band = exp(-pow((frag.y - band_y) / (size.y * 0.045), 2.0));
    rgb += m.col * band * 0.035;

    // Film grain.
    let gt = floor(t * 24.0);
    let grain = (hash21(frag.xy * 0.73 + vec2<f32>(gt * 11.3, gt * 7.9)) - 0.5) * 0.030;
    rgb += vec3<f32>(grain);

    rgb *= bright;

    // Fade the rect edges so the orb blends into the window background.
    let alpha = 1.0 - smoothstep(0.92, 1.0, r);
    return vec4<f32>(clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0)), alpha);
}

// ─────────────────────────────── entry points ───────────────────────────────

struct VOut {
    @builtin(position) pos: vec4<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) vi: u32) -> VOut {
    var pts = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -1.0),
        vec2<f32>(3.0, -1.0),
        vec2<f32>(-1.0, 3.0),
    );
    return VOut(vec4<f32>(pts[vi], 0.0, 1.0));
}

struct FIn {
    @builtin(position) pos: vec4<f32>,
};

fn linear_from_gamma(c: vec3<f32>) -> vec3<f32> {
    let cutoff = c < vec3<f32>(0.04045);
    let lower = c / vec3<f32>(12.92);
    let higher = pow((c + vec3<f32>(0.055)) / vec3<f32>(1.055), vec3<f32>(2.4));
    return select(higher, lower, cutoff);
}

// For the usual non-sRGB Rgba8Unorm / Bgra8Unorm surfaces.
@fragment
fn fs_main_gamma(in: FIn) -> @location(0) vec4<f32> {
    return orb_pixel(in.pos.xy);
}

// For sRGB surfaces: the shader works in gamma space, so convert before writing.
@fragment
fn fs_main_linear(in: FIn) -> @location(0) vec4<f32> {
    let c = orb_pixel(in.pos.xy);
    return vec4<f32>(linear_from_gamma(c.rgb), c.a);
}
