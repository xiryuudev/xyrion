// Xyrion holographic orb — port of the `reactor` preset from src/ui/orb.wgsl
// to Qt Quick ShaderEffect (Vulkan GLSL -> .qsb via qt6-shadertools `qsb`).
//
// Qt 6.12 requires precompiled .qsb shaders for ShaderEffect. Build with:
//   ./build_shaders.sh        (uses /usr/lib/qt6/bin/qsb or `qsb` on PATH)
// The compiled result `orb.frag.qsb` ships next to this file; OrbVisual.qml
// falls back to a Canvas ring renderer if the shader is missing or fails.
//
// Uniform block layout (std140, binding 0):
//   0   mat4  qt_Matrix     (Qt built-in)
//   64  float qt_Opacity    (Qt built-in)
//   68  float uTime         seconds
//   72  float uState        orb state index (0..8, see mapping in OrbVisual.qml)
//   76  float uLevel        audio/energy level 0..1
//   80  vec4  uAccent       accent colour (rgb)
//   96  float uIntensity    0.3..2.0
#version 440

layout(location = 0) in vec2 qt_TexCoord0;
layout(location = 0) out vec4 fragColor;

layout(std140, binding = 0) uniform qt_ShaderEffect {
    layout(offset = 0) mat4 qt_Matrix;
    layout(offset = 64) float qt_Opacity;
    layout(offset = 68) float uTime;
    layout(offset = 72) float uState;
    layout(offset = 76) float uLevel;
    layout(offset = 80) vec4 uAccent;
    layout(offset = 96) float uIntensity;
};

const float PI = 3.14159265359;
const float TAU = 6.28318530718;

// ────────────────────────────── hashes & noise ──────────────────────────────

float hash21(vec2 p) {
    vec3 p3 = fract(vec3(p.x, p.y, p.x) * 0.1031);
    p3 = p3 + dot(p3, vec3(p3.y, p3.z, p3.x) + 33.33);
    return fract((p3.x + p3.y) * p3.z);
}

float noise2(vec2 p) {
    vec2 i = floor(p);
    vec2 f = fract(p);
    vec2 w = f * f * (3.0 - 2.0 * f);
    float a = hash21(i);
    float b = hash21(i + vec2(1.0, 0.0));
    float c = hash21(i + vec2(0.0, 1.0));
    float d = hash21(i + vec2(1.0, 1.0));
    return mix(mix(a, b, w.x), mix(c, d, w.x), w.y);
}

float fbm2(vec2 p0) {
    vec2 p = p0;
    float a = 0.5;
    float s = 0.0;
    for (int i = 0; i < 4; i++) {
        s = s + a * noise2(p);
        p = p * 2.03 + vec2(11.7, 5.3);
        a = a * 0.5;
    }
    return s;
}

// ──────────────────────────────── 2D helpers ────────────────────────────────

float ring(float r, float radius, float width) {
    return 1.0 - smoothstep(width * 0.25, width, abs(r - radius));
}

float dash(float ang, float count, float phase, float duty) {
    float a = fract((ang + phase) / TAU * count + 0.5);
    float d = abs(a - 0.5);
    return 1.0 - smoothstep(duty - 0.07, duty, d);
}

float arc(float ang, float start, float span) {
    float a = fract((ang - start) / TAU + 1.0);
    float s = span / TAU;
    return smoothstep(0.0, 0.02, a) * (1.0 - smoothstep(s - 0.02, s, a));
}

// ────────────────────────────── state palette ───────────────────────────────

struct Mood {
    vec3 col;
    float glow;
    float speed;
    float reactive;
};

Mood mood_for(float t, float lvl, int state, vec3 accent) {
    Mood m;
    if (state == 2) {
        // Listening
        m.col = accent * 1.05 + vec3(0.05, 0.09, 0.10);
        m.glow = 0.98 + 0.24 * lvl;
        m.speed = 1.15;
        m.reactive = 1.15;
    } else if (state == 3) {
        // Thinking
        m.col = mix(vec3(0.63, 0.46, 1.0), vec3(0.95, 0.90, 1.0), 0.35);
        m.glow = 1.02 + 0.14 * sin(t * 3.1);
        m.speed = 2.0;
        m.reactive = 0.55;
    } else if (state == 4) {
        // Executing
        m.col = vec3(1.0, 0.70, 0.22);
        m.glow = 0.98;
        m.speed = 1.7;
        m.reactive = 0.5;
    } else if (state == 5) {
        // Speaking
        m.col = mix(accent, vec3(0.93, 0.99, 1.0), 0.68);
        m.glow = 1.12 + 0.32 * lvl;
        m.speed = 1.55;
        m.reactive = 1.6;
    } else if (state == 6) {
        // Awaiting confirmation
        m.col = vec3(1.0, 0.68, 0.20);
        m.glow = 0.84 + 0.24 * (0.5 + 0.5 * sin(t * 4.2));
        m.speed = 0.9;
        m.reactive = 0.3;
    } else if (state == 7) {
        // Error
        m.col = vec3(1.0, 0.24, 0.28);
        m.glow = 0.78 + 0.22 * hash21(vec2(floor(t * 14.0), 3.0));
        m.speed = 2.3;
        m.reactive = 0.45;
    } else if (state == 8) {
        // Offline
        m.col = accent * 0.32;
        m.glow = 0.36 + 0.16 * hash21(vec2(floor(t * 3.0), 9.0));
        m.speed = 0.35;
        m.reactive = 0.1;
    } else {
        // Idle / arriving
        m.col = accent * 0.74;
        m.glow = 0.72 + 0.10 * sin(t * 0.9);
        m.speed = 0.6;
        m.reactive = 0.35;
    }
    return m;
}

// ──────────────────────────── HUD rings (2D) ────────────────────────────────

vec3 hud(vec2 p, float r, float ang, float t, float energy, Mood m, int st) {
    float spin = t * (0.35 + 0.40 * m.speed);
    vec3 c = m.col;
    vec3 white = vec3(0.96, 0.99, 1.0);
    vec3 acc = vec3(0.0);

    // Outer guide ring.
    acc += c * ring(r, 0.86, 0.007) * 0.55;

    // Ticks: 60 small ones with 12 major marks, slowly drifting.
    float tick_small = dash(ang + spin * 0.25, 60.0, 0.0, 0.16);
    float tick_major = dash(ang + spin * 0.25, 12.0, 0.0, 0.14);
    acc += c * tick_small * smoothstep(0.870, 0.876, r) * (1.0 - smoothstep(0.892, 0.900, r)) * 0.58;
    acc += c * tick_major * smoothstep(0.870, 0.876, r) * (1.0 - smoothstep(0.906, 0.918, r)) * 0.95;

    // Rotating arcs at 0.74.
    float a1 = arc(ang, spin * 1.15, 2.30);
    float a2 = arc(ang, -spin * 0.75 + 2.70, 1.50);
    float a3 = arc(ang, spin * 1.70 + 4.40, 0.90);
    float arcs = a1 + a2 * 0.75 + a3 * 0.55;
    acc += c * ring(r, 0.74, 0.006) * arcs * 0.95;
    acc += c * (1.0 - smoothstep(0.0, 0.055, abs(r - 0.74))) * arcs * 0.15;

    // Fine dashed ring at 0.80.
    float d1 = dash(ang - spin * 0.9, 24.0, 0.0, 0.20);
    acc += mix(c, white, 0.2) * ring(r, 0.80, 0.005) * d1 * 0.62;

    // Radial energy rays between the orb and the arcs.
    float rays = pow(max(0.0, sin(ang * 20.0 + spin * 1.4 + r * 3.0)), 26.0);
    float ray_mask = smoothstep(0.60, 0.68, r) * (1.0 - smoothstep(0.72, 0.745, r));
    acc += c * rays * ray_mask * (0.22 + 0.42 * energy);

    if (st == 2) {
        // Listening: expanding ripples.
        float ph = fract(t * 0.55);
        float rip = ring(r, 0.62 + ph * 0.30, 0.013) * (1.0 - ph) * (0.35 + 0.65 * energy);
        float ph2 = fract(t * 0.55 + 0.5);
        float rip2 = ring(r, 0.62 + ph2 * 0.30, 0.013) * (1.0 - ph2) * (0.35 + 0.65 * energy);
        acc += mix(c, white, 0.35) * (rip + rip2) * 0.95;
    } else if (st == 3) {
        // Thinking: fast violet swirl bands.
        float sw = 0.5 + 0.5 * sin(ang * 4.0 + t * 5.0 - r * 22.0);
        float band = smoothstep(0.655, 0.695, r) * (1.0 - smoothstep(0.745, 0.790, r));
        acc += mix(c, white, 0.4) * band * pow(sw, 3.0) * 0.72;
        acc += c * ring(r, 0.70 + 0.02 * sin(t * 6.0), 0.012) * 0.60;
    } else if (st == 4) {
        // Executing: heavy rotating amber segments + spokes.
        float seg = dash(ang + spin * 2.3, 8.0, 0.0, 0.30);
        acc += c * ring(r, 0.80, 0.020) * seg * 1.30;
        acc += c * ring(r, 0.80, 0.070) * seg * 0.28;
        float spokes = pow(max(0.0, sin(ang * 6.0 - spin * 4.0)), 22.0);
        float spoke_mask = smoothstep(0.60, 0.68, r) * (1.0 - smoothstep(0.72, 0.80, r));
        acc += mix(c, white, 0.2) * spokes * spoke_mask * (0.45 + 0.55 * energy);
    } else if (st == 5) {
        // Speaking: rings pulse with the voice level.
        float pul = 0.5 + 0.5 * sin(t * 9.0);
        acc += mix(c, white, 0.4) * ring(r, 0.74 + 0.025 * pul, 0.012) * (0.5 + 0.7 * energy);
        acc += c * ring(r, 0.86, 0.012) * (0.4 + 0.6 * energy);
    } else if (st == 6) {
        // Awaiting: pulsing ring.
        float pul = 0.5 + 0.5 * sin(t * 4.0);
        float pr = 0.78 + 0.04 * pul;
        acc += c * ring(r, pr, 0.016) * (0.7 + 0.7 * pul);
        acc += c * (1.0 - smoothstep(0.0, 0.085, abs(r - pr))) * (0.16 + 0.26 * pul);
    } else if (st == 7) {
        // Error: broken red arcs with flicker.
        float flick = 0.5 + 0.5 * hash21(vec2(floor(t * 16.0), 5.0));
        float broken = dash(ang + spin * 3.0, 9.0, 0.0, 0.17);
        acc += c * ring(r, 0.78, 0.016) * broken * (0.6 + 0.9 * flick);
        acc += c * ring(r, 0.86, 0.010) * flick * 0.8;
        acc += c * ring(r, 0.70, 0.012) * (1.0 - broken) * 0.5 * flick;
    } else if (st == 8) {
        // Offline: dim flicker.
        float fl = 0.40 + 0.35 * hash21(vec2(floor(t * 2.5), 1.0));
        acc *= fl;
    } else if (st == 0) {
        // Booting: sweeping arc.
        float sweep = arc(ang, t * 2.6, 1.40) + arc(ang, t * 2.6 + 2.20, 0.60) * 0.6;
        acc += mix(c, white, 0.45) * ring(r, 0.80, 0.018) * sweep * 1.4;
        acc += mix(c, white, 0.30) * (1.0 - smoothstep(0.0, 0.085, abs(r - 0.80))) * sweep * 0.32;
    } else if (st == 1) {
        // Idle: gentle breathing.
        float br = 0.5 + 0.5 * sin(t * 0.9);
        acc *= 0.72 + 0.20 * br;
    }
    return acc;
}

// ──────────────────────────────── reactor ───────────────────────────────────

vec3 reactor(vec2 p, float r, float ang, float t, float energy, Mood m, int st) {
    vec3 c = m.col;
    vec3 white = vec3(1.0, 0.98, 0.94);
    float spin = t * (0.45 + 0.42 * m.speed);
    vec3 acc = vec3(0.0);

    // Bright core.
    float core = exp(-r * r * 46.0);
    float core2 = exp(-r * r * 12.0);
    float core3 = exp(-r * r * 3.2);
    acc += mix(c, white, 0.70) * core * (1.5 + 0.9 * energy);
    acc += c * core2 * (0.85 + 0.60 * energy);
    acc += c * core3 * 0.26;

    // Plasma corona: a noisy ring hugging the core.
    float rn = fbm2(p * 3.4 + vec2(t * 0.55, -t * 0.42));
    float halo_r = 0.27 + 0.06 * (rn - 0.45) + 0.025 * sin(t * 2.2 + ang * 3.0);
    float halo = 1.0 - smoothstep(0.0, 0.075, abs(r - halo_r));
    acc += mix(c, white, 0.40) * halo * (0.85 + 0.65 * energy);
    acc += c * (1.0 - smoothstep(0.0, 0.20, abs(r - halo_r))) * 0.22;

    // Heavy rotating segments at 0.68.
    float seg1 = dash(ang - spin * 1.15, 6.0, 0.0, 0.27);
    float r1 = 0.68 + 0.012 * sin(t * 1.6);
    acc += c * ring(r, r1, 0.020) * seg1 * 1.25;
    acc += c * (1.0 - smoothstep(0.0, 0.070, abs(r - r1))) * seg1 * 0.24;

    // Counter-rotating fine dashes at 0.78.
    float seg2 = dash(ang + spin * 1.9, 30.0, 0.0, 0.20);
    acc += mix(c, white, 0.30) * ring(r, 0.78, 0.007) * seg2 * 0.68;

    // Thin outer ring.
    acc += c * ring(r, 0.84, 0.006) * 0.50;

    // Anamorphic cross flare.
    float fx = exp(-abs(p.y) * 60.0) * exp(-abs(p.x) * 3.2);
    float fy = exp(-abs(p.x) * 60.0) * exp(-abs(p.y) * 3.2);
    acc += mix(c, white, 0.55) * (fx + fy) * (0.28 + 0.38 * energy);

    // Energy spokes between core and ring.
    float spokes = pow(max(0.0, sin(ang * 3.0 - spin * 3.2)), 20.0);
    float spoke_mask = smoothstep(0.24, 0.40, r) * (1.0 - smoothstep(0.52, 0.66, r));
    acc += c * spokes * spoke_mask * (0.35 + 0.55 * energy);

    // State-specific touches.
    if (st == 2) {
        float ph = fract(t * 0.6);
        acc += mix(c, white, 0.40) * ring(r, 0.34 + ph * 0.46, 0.018) * (1.0 - ph) * (0.35 + 0.65 * energy);
    } else if (st == 3) {
        acc += mix(c, white, 0.50) * ring(r, 0.55 + 0.03 * sin(t * 5.0), 0.022) * (0.40 + 0.35 * sin(t * 7.0 + ang * 2.0));
    } else if (st == 6) {
        float pul = 0.5 + 0.5 * sin(t * 4.0);
        acc += c * ring(r, 0.88, 0.018) * (0.35 + 0.60 * pul);
        acc += c * (1.0 - smoothstep(0.0, 0.08, abs(r - 0.88))) * (0.06 + 0.14 * pul);
    } else if (st == 7) {
        float flick = 0.5 + 0.5 * hash21(vec2(floor(t * 15.0), 2.0));
        float broken = dash(ang + spin * 3.0, 9.0, 0.0, 0.17);
        acc *= 0.55 + 0.60 * flick;
        acc += c * ring(r, 0.84, 0.016) * (1.0 - broken) * 0.70 * flick;
    }
    return acc;
}

// ──────────────────────────────── dust / motes ──────────────────────────────

vec3 dust(vec2 p, float t, Mood m) {
    vec3 acc = vec3(0.0);
    for (int i = 0; i < 16; i++) {
        float fi = float(i);
        float seed = hash21(vec2(fi * 7.13 + 0.7, 2.71));
        float seed2 = hash21(vec2(fi * 3.77 + 1.1, 9.13));
        float orbit_r = 0.60 + 0.36 * seed2;
        float speed = (0.10 + 0.32 * seed) * (0.6 + 0.55 * m.speed);
        float a = fi * 2.399963 + t * speed * (0.8 + 0.6 * seed);
        float tw = 0.55 + 0.45 * sin(t * (1.2 + 2.5 * seed) + fi * 2.1);
        vec2 cpos = vec2(cos(a), sin(a)) * orbit_r;
        float d = length(p - cpos);
        float spark = exp(-d * d * 1600.0) * tw * (0.35 + 0.65 * seed);
        acc += mix(m.col, vec3(1.0, 1.0, 1.0), 0.42) * spark;
    }
    return acc;
}

// ─────────────────────────────── main shading ───────────────────────────────

void main() {
    float t = uTime;
    float lvl = clamp(uLevel, 0.0, 1.0);
    float inten = clamp(uIntensity, 0.3, 2.0);
    int st = int(uState + 0.5);
    vec3 accent = uAccent.rgb;

    vec2 p = qt_TexCoord0 * 2.0 - 1.0;
    float r = length(p);
    float ang = atan(p.y, p.x);

    Mood m = mood_for(t, lvl, st, accent);
    float energy = clamp(lvl * m.reactive, 0.0, 1.0);
    float bright = (0.74 + 0.36 * inten) * m.glow;

    vec3 rgb = vec3(0.0);
    rgb += reactor(p, r, ang, t, energy, m, st);
    rgb += hud(p, r, ang, t, energy, m, st) * 0.30;
    rgb += dust(p, t, m) * (0.55 + 0.35 * inten);

    // Subtle CRT scanlines + a slow sweeping scan band.
    float scan = 0.93 + 0.07 * sin(p.y * 46.0 + t * 5.0);
    rgb *= scan;
    float band_y = fract(t * 0.07) * 2.0 - 1.0;
    float band = exp(-pow((p.y - band_y) / 0.09, 2.0));
    rgb += m.col * band * 0.035;

    // Film grain.
    float gt = floor(t * 24.0);
    float grain = (hash21(gl_FragCoord.xy * 0.73 + vec2(gt * 11.3, gt * 7.9)) - 0.5) * 0.030;
    rgb += vec3(grain);

    rgb *= bright;

    // Fade the rect edges so the orb blends into the scene.
    float alpha = 1.0 - smoothstep(0.92, 1.0, r);
    alpha *= qt_Opacity;

    // Premultiplied output (Qt Quick scene graph blending).
    rgb = clamp(rgb, vec3(0.0), vec3(2.4));
    fragColor = vec4(rgb * alpha, alpha);
}
