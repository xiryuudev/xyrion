//! Holographic orb: custom WGSL shader via `egui_wgpu::CallbackTrait`, with a
//! hand-painted egui fallback when wgpu/pipeline creation is unavailable.
//!
//! The shader itself lives in `orb.wgsl` next to this file. It is compiled into
//! the pipeline stored in `renderer.callback_resources` once at startup; each
//! frame a lightweight [`OrbCallback`] carries the animation uniforms, which
//! `prepare` uploads to a uniform buffer and `paint` draws as a fullscreen
//! triangle inside the orb's viewport (with a scissor clipped to the callback
//! rect).

use std::borrow::Cow;
use std::num::NonZeroU64;
use std::panic::AssertUnwindSafe;

use eframe::egui::{Color32, PaintCallbackInfo, Pos2, Rect, Shape, Stroke, Ui};
use eframe::egui_wgpu::{self, CallbackTrait, RenderState, ScreenDescriptor};
use wgpu::util::DeviceExt as _;

use crate::state::AssistantState;

use super::theme::{self, Theme};

const ORB_WGSL: &str = include_str!("orb.wgsl");

/// Concrete [u8; 4] preset id used by the shader.
pub fn preset_id(name: &str) -> u32 {
    match name.trim().to_ascii_lowercase().as_str() {
        "reactor" => 1,
        "particles" | "particle" => 2,
        _ => 0,
    }
}

/// Per-frame inputs for the orb. `time` is seconds since the app started.
#[derive(Clone, Copy, Debug)]
pub struct OrbFrame {
    pub time: f32,
    pub state: AssistantState,
    pub preset: u32,
    pub level: f32,
    pub intensity: f32,
    pub accent: [f32; 3],
}

impl OrbFrame {
    pub fn new(
        time: f32,
        state: AssistantState,
        preset: u32,
        level: f32,
        intensity: f32,
        accent: [f32; 3],
    ) -> Self {
        Self {
            time,
            state,
            preset,
            level: level.clamp(0.0, 1.0),
            intensity,
            accent,
        }
    }
}

/// Uniform block shared with the WGSL shader. Keep in sync with `OrbUniforms`
/// in `orb.wgsl`; the size is asserted to be 80 bytes.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, bytemuck::Pod, bytemuck::Zeroable)]
struct OrbUniforms {
    time: f32,
    state: u32,
    preset: u32,
    level: f32,
    intensity: f32,
    pad0: f32,
    pad1: f32,
    pad2: f32,
    accent: [f32; 3],
    pad3: f32,
    rect_origin: [f32; 2],
    rect_size: [f32; 2],
    pixels_per_point: f32,
    pad4: f32,
    pad5: f32,
    pad6: f32,
}

const _: () = assert!(std::mem::size_of::<OrbUniforms>() == 80);
const _: () = assert!(std::mem::align_of::<OrbUniforms>() == 4);

/// GPU resources stored in `egui_wgpu::Renderer::callback_resources`.
struct OrbResources {
    pipeline: wgpu::RenderPipeline,
    uniform_buffer: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
}

/// Owned orb renderer state, created once in `App::new`.
pub struct Orb {
    gpu: bool,
    /// Reason the painted fallback is being used (for logs / tooltips).
    pub fallback_reason: Option<String>,
}

impl Orb {
    /// Try to build the wgpu orb pipeline. Never panics: any failure falls back
    /// to the egui-painted orb.
    pub fn new(render_state: Option<&RenderState>) -> Self {
        let force_fallback = std::env::var("XYRION_UI_ORB_FALLBACK")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
        if force_fallback {
            return Self {
                gpu: false,
                fallback_reason: Some("XYRION_UI_ORB_FALLBACK is set".into()),
            };
        }
        let Some(rs) = render_state else {
            return Self {
                gpu: false,
                fallback_reason: Some("no wgpu render state available".into()),
            };
        };
        match std::panic::catch_unwind(AssertUnwindSafe(|| Self::build(rs))) {
            Ok(Ok(())) => Self {
                gpu: true,
                fallback_reason: None,
            },
            Ok(Err(e)) => {
                eprintln!("xyrion ui: orb shader unavailable ({e}); using painted fallback");
                Self {
                    gpu: false,
                    fallback_reason: Some(e),
                }
            }
            Err(_) => {
                eprintln!("xyrion ui: orb pipeline panicked; using painted fallback");
                Self {
                    gpu: false,
                    fallback_reason: Some("orb pipeline creation panicked".into()),
                }
            }
        }
    }

    fn build(rs: &RenderState) -> Result<(), String> {
        let device = &rs.device;
        let target_format = rs.target_format;

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("xyrion_orb_shader"),
            source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(ORB_WGSL)),
        });

        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("xyrion_orb_bind_group_layout"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: NonZeroU64::new(std::mem::size_of::<OrbUniforms>() as u64),
                },
                count: None,
            }],
        });

        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("xyrion_orb_pipeline_layout"),
            bind_group_layouts: &[Some(&bind_group_layout)],
            immediate_size: 0,
        });

        let uniform_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("xyrion_orb_uniforms"),
            contents: bytemuck::bytes_of(&OrbUniforms::default()),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        });

        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("xyrion_orb_bind_group"),
            layout: &bind_group_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                    buffer: &uniform_buffer,
                    offset: 0,
                    size: None,
                }),
            }],
        });

        let fragment_entry = if target_format.is_srgb() {
            "fs_main_linear"
        } else {
            "fs_main_gamma"
        };

        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("xyrion_orb_pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                buffers: &[],
            },
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                strip_index_format: None,
                front_face: wgpu::FrontFace::Ccw,
                cull_mode: None,
                unclipped_depth: false,
                polygon_mode: wgpu::PolygonMode::Fill,
                conservative: false,
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState {
                count: 1,
                mask: !0,
                alpha_to_coverage_enabled: false,
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some(fragment_entry),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: target_format,
                    // Straight alpha blending so the rect can fade into the window
                    // background at its edges. The shader writes a full dark base
                    // plus glow and an alpha ramp near r = 1.
                    blend: Some(wgpu::BlendState {
                        color: wgpu::BlendComponent {
                            src_factor: wgpu::BlendFactor::SrcAlpha,
                            dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
                            operation: wgpu::BlendOperation::Add,
                        },
                        alpha: wgpu::BlendComponent {
                            src_factor: wgpu::BlendFactor::One,
                            dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
                            operation: wgpu::BlendOperation::Add,
                        },
                    }),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });

        {
            let mut renderer = rs.renderer.write();
            renderer.callback_resources.insert(OrbResources {
                pipeline,
                uniform_buffer,
                bind_group,
            });
        }
        Ok(())
    }

    /// Whether the GPU shader is active (false = egui-painted fallback).
    pub fn is_gpu(&self) -> bool {
        self.gpu
    }
}

/// Draw the orb inside `rect` (already allocated by the caller).
pub fn paint(ui: &mut Ui, rect: Rect, orb: &Orb, frame: OrbFrame, theme: &Theme) {
    if !ui.is_rect_visible(rect) || rect.width() < 2.0 || rect.height() < 2.0 {
        return;
    }
    if !orb.gpu {
        paint_fallback(ui, rect, frame, theme);
        return;
    }

    // Physical-pixel rect, rounded exactly like egui-wgpu's `ViewportInPixels`.
    let ppp = ui.ctx().pixels_per_point();
    let left = (ppp * rect.min.x).round();
    let top = (ppp * rect.min.y).round();
    let right = (ppp * rect.max.x).round();
    let bottom = (ppp * rect.max.y).round();
    let rect_origin = [left, top];
    let rect_size = [(right - left).max(1.0), (bottom - top).max(1.0)];

    let cb = OrbCallback {
        time: frame.time,
        state: frame.state.shader_id(),
        preset: frame.preset,
        level: frame.level,
        intensity: frame.intensity,
        accent: frame.accent,
        rect_origin,
        rect_size,
        pixels_per_point: ppp,
    };
    ui.painter()
        .add(egui_wgpu::Callback::new_paint_callback(rect, cb));
}

struct OrbCallback {
    time: f32,
    state: u32,
    preset: u32,
    level: f32,
    intensity: f32,
    accent: [f32; 3],
    rect_origin: [f32; 2],
    rect_size: [f32; 2],
    pixels_per_point: f32,
}

impl CallbackTrait for OrbCallback {
    fn prepare(
        &self,
        _device: &wgpu::Device,
        queue: &wgpu::Queue,
        _screen_descriptor: &ScreenDescriptor,
        _egui_encoder: &mut wgpu::CommandEncoder,
        callback_resources: &mut egui_wgpu::CallbackResources,
    ) -> Vec<wgpu::CommandBuffer> {
        if let Some(res) = callback_resources.get::<OrbResources>() {
            let uniforms = OrbUniforms {
                time: self.time,
                state: self.state,
                preset: self.preset,
                level: self.level,
                intensity: self.intensity,
                pad0: 0.0,
                pad1: 0.0,
                pad2: 0.0,
                accent: self.accent,
                pad3: 0.0,
                rect_origin: self.rect_origin,
                rect_size: self.rect_size,
                pixels_per_point: self.pixels_per_point,
                pad4: 0.0,
                pad5: 0.0,
                pad6: 0.0,
            };
            queue.write_buffer(&res.uniform_buffer, 0, bytemuck::bytes_of(&uniforms));
        }
        Vec::new()
    }

    fn paint(
        &self,
        info: PaintCallbackInfo,
        render_pass: &mut wgpu::RenderPass<'static>,
        callback_resources: &egui_wgpu::CallbackResources,
    ) {
        let Some(res) = callback_resources.get::<OrbResources>() else {
            return;
        };
        // Scissor = clip rect ∩ callback rect, in physical pixels.
        let clip = info.clip_rect_in_pixels();
        let vp = info.viewport_in_pixels();
        let left = clip.left_px.max(vp.left_px).max(0);
        let top = clip.top_px.max(vp.top_px).max(0);
        let right = (clip.left_px + clip.width_px).min(vp.left_px + vp.width_px);
        let bottom = (clip.top_px + clip.height_px).min(vp.top_px + vp.height_px);
        let width = right - left;
        let height = bottom - top;
        if width <= 0 || height <= 0 {
            return;
        }
        render_pass.set_scissor_rect(left as u32, top as u32, width as u32, height as u32);
        render_pass.set_pipeline(&res.pipeline);
        render_pass.set_bind_group(0, &res.bind_group, &[]);
        render_pass.draw(0..3, 0..1);
    }
}

// ───────────────────────────── painted fallback ─────────────────────────────

fn arc_points(c: Pos2, radius: f32, start: f32, span: f32, segments: usize) -> Vec<Pos2> {
    let mut pts = Vec::with_capacity(segments + 1);
    for i in 0..=segments {
        let a = start + span * (i as f32 / segments as f32);
        pts.push(Pos2::new(c.x + radius * a.cos(), c.y + radius * a.sin()));
    }
    pts
}

/// A decent Jarvis-style orb using only egui shapes, used when the WGSL shader
/// cannot be created (no wgpu state, forced fallback, or pipeline failure).
fn paint_fallback(ui: &mut Ui, rect: Rect, frame: OrbFrame, theme: &Theme) {
    let p = ui.painter().with_clip_rect(rect);
    let c = rect.center();
    let rad = rect.width().min(rect.height()) * 0.5;
    let t = frame.time;
    let lvl = frame.level.clamp(0.0, 1.0);
    let state = frame.state;
    let col = theme.state_color(state);
    let white = Color32::from_rgb(240, 252, 255);
    let breath = 0.5 + 0.5 * (t * 0.9).sin();
    let energy = lvl * (0.6 + 0.4 * frame.intensity.clamp(0.3, 2.0));
    let dim = matches!(state, AssistantState::Offline);
    let flicker = if dim {
        0.55 + 0.25 * ((t * 7.0).sin() * 0.5 + 0.5)
    } else {
        1.0
    };

    // Dark plate so the orb reads as a portal on any panel background.
    p.circle_filled(c, rad * 0.98, theme.bg);

    // Halo: stacked soft circles from the outside in.
    for i in 0..12 {
        let k = i as f32 / 11.0;
        let rr = rad * (0.86 - 0.62 * k);
        let cc = theme::mix(col, theme.bg, (0.92 - 0.58 * k) / 1.0);
        p.circle_filled(c, rr, cc);
    }
    // Bright core glow.
    let pulse = 0.75 + 0.25 * breath + 0.35 * energy;
    p.circle_filled(
        c,
        rad * (0.40 + 0.04 * energy),
        theme::mix(col, theme.bg, 0.42 * flicker),
    );
    p.circle_filled(
        c,
        rad * (0.29 + 0.04 * energy),
        theme::mix(col, white, 0.35),
    );
    p.circle_filled(
        c,
        rad * (0.17 + 0.03 * energy) * (0.85 + 0.15 * pulse),
        theme::mix(col, white, 0.72 * flicker),
    );
    p.circle_filled(c, rad * 0.085, theme::mix(white, col, 0.25));

    // Orbiting motes.
    for i in 0..14 {
        let fi = i as f32;
        let seed = (fi * 7.13 + 0.7).sin().abs().fract();
        let seed2 = (fi * 3.77 + 1.1).sin().abs().fract();
        let orbit = rad * (0.60 + 0.36 * seed2);
        let a = fi * 2.399963 + t * (0.10 + 0.32 * seed);
        let pos = Pos2::new(c.x + orbit * a.cos(), c.y + orbit * a.sin());
        let tw = 0.5 + 0.5 * (t * (1.2 + 2.5 * seed) + fi * 2.1).sin();
        let rr = 1.1 + 0.9 * seed2;
        p.circle_filled(
            pos,
            rr,
            theme::with_alpha(theme::mix(col, white, 0.45), 0.25 + 0.55 * tw),
        );
    }

    // HUD: outer rings.
    let ring_col = theme::with_alpha(col, 0.55 * flicker);
    let ring_col_hi = theme::with_alpha(theme::mix(col, white, 0.25), 0.85 * flicker);
    p.circle_stroke(c, rad * 0.86, Stroke::new(1.0, ring_col));
    // Ticks: 60 around, longer every 5th.
    for i in 0..60 {
        let a = i as f32 / 60.0 * std::f32::consts::TAU + t * 0.06;
        let major = i % 5 == 0;
        let r0 = rad * 0.875;
        let r1 = rad * if major { 0.915 } else { 0.895 };
        let (s, e) = (
            Pos2::new(c.x + r0 * a.cos(), c.y + r0 * a.sin()),
            Pos2::new(c.x + r1 * a.cos(), c.y + r1 * a.sin()),
        );
        p.line_segment([s, e], Stroke::new(if major { 1.4 } else { 1.0 }, ring_col));
    }
    // Rotating arcs at 0.74.
    let spin = t * (0.35 + 0.40 * (0.6 + energy));
    let arcs = [
        (spin * 1.15, 2.30, 1.8, ring_col_hi),
        (-spin * 0.75 + 2.70, 1.50, 1.5, ring_col),
        (spin * 1.70 + 4.40, 0.90, 1.3, ring_col),
    ];
    for (start, span, w, color) in arcs {
        let pts = arc_points(c, rad * 0.74, start, span, 28);
        p.add(Shape::line(pts, Stroke::new(w, color)));
    }
    // Fine dashed ring at 0.80.
    for i in 0..24 {
        let a0 = i as f32 / 24.0 * std::f32::consts::TAU - spin * 0.4;
        let pts = arc_points(c, rad * 0.80, a0, 0.14, 4);
        p.add(Shape::line(
            pts,
            Stroke::new(1.1, theme::with_alpha(col, 0.55)),
        ));
    }

    // Preset-specific flourishes.
    if frame.preset == 1 {
        // Reactor: bright cross flare + segmented heavy ring.
        let flare = theme::with_alpha(theme::mix(col, white, 0.55), 0.42 + 0.25 * energy);
        p.line_segment(
            [
                Pos2::new(c.x - rad * 0.62, c.y),
                Pos2::new(c.x + rad * 0.62, c.y),
            ],
            Stroke::new(1.6, flare),
        );
        p.line_segment(
            [
                Pos2::new(c.x, c.y - rad * 0.62),
                Pos2::new(c.x, c.y + rad * 0.62),
            ],
            Stroke::new(1.6, flare),
        );
        for i in 0..6 {
            let a0 = i as f32 / 6.0 * std::f32::consts::TAU - spin * 1.2;
            let pts = arc_points(c, rad * 0.68, a0, 0.62, 12);
            p.add(Shape::line(
                pts,
                Stroke::new(4.2, theme::with_alpha(col, 0.88)),
            ));
        }
    } else if frame.preset == 2 {
        // Particles: dotted wireframe sphere.
        for lat in 0..6 {
            let fy = lat as f32 / 5.0 - 0.5;
            let ring_r = (1.0 - fy * fy * 4.0).max(0.0).sqrt();
            let yy = fy * rad * 0.60;
            for lon in 0..16 {
                let a = lon as f32 / 16.0 * std::f32::consts::TAU + spin * 0.8;
                let tw = 0.55 + 0.45 * (t * 2.0 + lat as f32 * 0.7 + lon as f32 * 0.5).sin();
                let pos = Pos2::new(c.x + rad * 0.62 * ring_r * a.cos(), c.y + yy);
                p.circle_filled(
                    pos,
                    1.6,
                    theme::with_alpha(theme::mix(col, white, 0.35), 0.25 + 0.55 * tw),
                );
            }
        }
    }

    // State flourishes.
    match state {
        AssistantState::Listening => {
            for k in 0..2 {
                let ph = (t * 0.55 + k as f32 * 0.5).fract();
                let rr = rad * (0.60 + ph * 0.30);
                let a = (1.0 - ph) * (0.35 + 0.65 * energy) * 0.8;
                p.circle_stroke(
                    c,
                    rr,
                    Stroke::new(2.0, theme::with_alpha(theme::mix(col, white, 0.4), a)),
                );
            }
        }
        AssistantState::Executing => {
            for i in 0..8 {
                let a0 = i as f32 / 8.0 * std::f32::consts::TAU + spin * 2.2;
                let pts = arc_points(c, rad * 0.80, a0, 0.34, 6);
                p.add(Shape::line(
                    pts,
                    Stroke::new(3.0, theme::with_alpha(col, 0.95)),
                ));
            }
        }
        AssistantState::AwaitingConfirm | AssistantState::AwaitingInput => {
            let pul = 0.5 + 0.5 * (t * 4.0).sin();
            let rr = rad * (0.80 + 0.05 * pul);
            p.circle_stroke(
                c,
                rr,
                Stroke::new(2.6, theme::with_alpha(col, 0.45 + 0.5 * pul)),
            );
        }
        AssistantState::Speaking => {
            let rr = rad * (0.74 + 0.03 * (t * 9.0).sin());
            p.circle_stroke(
                c,
                rr,
                Stroke::new(
                    2.4,
                    theme::with_alpha(theme::mix(col, white, 0.4), 0.55 + 0.35 * energy),
                ),
            );
        }
        AssistantState::Error => {
            for i in 0..9 {
                let a0 = i as f32 / 9.0 * std::f32::consts::TAU + t * 3.0;
                if i % 2 == 0 {
                    let pts = arc_points(c, rad * 0.78, a0, 0.32, 5);
                    p.add(Shape::line(
                        pts,
                        Stroke::new(2.2, theme::with_alpha(col, 0.9)),
                    ));
                }
            }
        }
        _ => {}
    }
}
