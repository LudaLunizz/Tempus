// Copyright © 2026 LudaLunizz
// SPDX-License-Identifier: GPL-3.0-or-later

//! The dashboard's backdrop: a slowly drifting Milky Way, drawn by a small fragment shader
//! behind the cards (glow paint callback). Everything is generated; there is no image file.

use eframe::egui;
use eframe::egui_glow;
use eframe::glow::{self, HasContext as _};
use serde::{Deserialize, Serialize};
use std::cell::Cell;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// What is behind the cards (Settings → Background).
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Background {
    /// The Milky Way, drifting, with twinkling stars and now and then a shooting star.
    #[default]
    MilkyWay,
    /// The same sky as a still picture (nothing is redrawn while idle).
    MilkyWayStill,
    /// The plain dark background.
    Plain,
}

impl Background {
    pub const ALL: [Background; 3] = [
        Background::MilkyWay,
        Background::MilkyWayStill,
        Background::Plain,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Background::MilkyWay => "Milky Way (moving)",
            Background::MilkyWayStill => "Milky Way (still)",
            Background::Plain => "Plain",
        }
    }
}

/// Frames per second of the moving sky: slow drift needs no more.
const FPS: u64 = 30;

/// Seconds between two renders of the cloud layer. The clouds drift a few pixels per
/// second and the stars pass corrects for pan and roll, so a few renders a second are plenty.
const CLOUD_STEP: f64 = 0.2;

/// The cloud layer is rendered at 1/CLOUD_DIV of the window size per axis (it is soft).
const CLOUD_DIV: i32 = 2;

const VERT: &str = r"
void main() {
    // one triangle that covers the whole viewport
    vec2 p = vec2(float((gl_VertexID << 1) & 2), float(gl_VertexID & 2));
    gl_Position = vec4(p * 2.0 - 1.0, 0.0, 1.0);
}
";

/// Shared by all three fragment programs (each gets its own `#define` in front).
const COMMON: &str = r"
#ifdef GL_ES
precision highp float;
#endif
uniform vec2 u_res;   // viewport size in pixels
uniform vec2 u_org;   // viewport origin in pixels
uniform float u_t;    // seconds, wrapped: twinkle and shooting stars
uniform vec4 u_ph;    // slow phases in radians: pan x, pan y, roll, cloud flow
out vec4 o_col;

float h21(vec2 p) {
    p = fract(p * vec2(123.34, 456.21));
    p += dot(p, p + 45.32);
    return fract(p.x * p.y);
}
float vn(vec2 p) {
    vec2 i = floor(p), f = fract(p);
    f = f * f * (3.0 - 2.0 * f);
    return mix(mix(h21(i), h21(i + vec2(1.0, 0.0)), f.x),
               mix(h21(i + vec2(0.0, 1.0)), h21(i + vec2(1.0, 1.0)), f.x), f.y);
}
float fbm(vec2 p) {
    float a = 0.5, s = 0.0;
    mat2 m = mat2(1.6, 1.2, -1.2, 1.6);
    for (int i = 0; i < 5; i++) { s += a * vn(p); p = m * p; a *= 0.5; }
    return s;
}
float fbm3(vec2 p) {
    float a = 0.5, s = 0.0;
    mat2 m = mat2(1.6, 1.2, -1.2, 1.6);
    for (int i = 0; i < 3; i++) { s += a * vn(p); p = m * p; a *= 0.5; }
    return s;
}

// screen position (height = 1, centre = 0) of a pixel of the full-size viewport
vec2 to_p(vec2 frag) {
    return frag / u_res.y - vec2(0.5 * u_res.x / u_res.y, 0.5);
}
// the whole sky sways slowly: pan and a little roll, all periodic
void frame(vec4 ph, out mat2 R, out vec2 pan) {
    pan = vec2(0.16 * sin(ph.x), 0.07 * sin(ph.y));
    float roll = -0.50 + 0.06 * sin(ph.z);
    R = mat2(cos(roll), sin(roll), -sin(roll), cos(roll));
}
// the band of the galaxy runs along q.x; the core sits right of the middle
void band_at(vec2 q, out float v, out float w, out float band) {
    v = q.y + 0.05 * sin(q.x * 1.7 + 0.6);
    float du = q.x - 0.28;
    w = 0.115 + 0.10 * exp(-du * du / 0.10);
    band = exp(-v * v / (w * w));
}

// The expensive part (21 noise lookups): haze and glow of the band in rgb, dust in alpha.
vec4 clouds(vec2 q, float flow_ph) {
    float v, w, band;
    band_at(q, v, w, band);
    float du = q.x - 0.28;
    float core = exp(-(du * du / 0.16 + v * v / 0.022));

    vec2 flow = 0.10 * vec2(cos(flow_ph), sin(flow_ph));
    float warp = fbm3(q * 2.1 + flow + 3.7);
    float cloud = fbm(q * 3.4 + vec2(warp * 1.3, -warp * 0.9) + 11.0);
    float lane = fbm(vec2(q.x * 2.6, v * 7.5) + warp * 1.6 + 41.0 - flow);
    float dust = smoothstep(0.42, 0.70, lane) * exp(-v * v / (w * w * 0.34));

    // a faint large haze so the deep sky is never flat
    vec3 col = vec3(0.020, 0.030, 0.070) * fbm3(q * 1.2 + 80.0) * (0.4 + band);

    // glow of the band: blue-violet arms, warm core
    vec3 arm = mix(vec3(0.30, 0.38, 0.78), vec3(0.62, 0.48, 0.80), cloud);
    vec3 warm = vec3(1.00, 0.80, 0.56);
    vec3 glow = arm * band * (0.10 + 0.55 * cloud * cloud * 2.0);
    glow += warm * core * (0.35 + 0.75 * cloud);
    // pink emission patches along the band
    float neb = smoothstep(0.60, 0.82, fbm(q * 5.2 + 131.0 + flow * 2.0));
    glow += vec3(0.85, 0.25, 0.48) * neb * band * 0.30;
    glow *= 1.25 * (1.0 - 0.88 * dust);
    return vec4(col + glow, dust);
}

#ifdef PASS_STILL
#ifdef GL_ES
precision highp sampler2D;
#endif
uniform sampler2D u_cloud;   // here: the still copy of the composed sky
void main() {
    // the copy was drawn on the same pixels: every pixel as it is
    o_col = texelFetch(u_cloud, ivec2(gl_FragCoord.xy), 0);
}
#elif defined(PASS_CLOUD)
uniform vec2 u_tex;   // size of the cloud texture in pixels
void main() {
    // this pass runs on the small texture: map its pixel back to the full viewport
    vec2 p = to_p(gl_FragCoord.xy * (u_res / u_tex));
    mat2 R; vec2 pan;
    frame(u_ph, R, pan);
    o_col = clouds(R * p + pan, u_ph.w);
}
#else

// One layer of stars: a grid, at most one star per cell. `dens` = share of cells with a star.
vec3 stars(vec2 p, float scale, float dens, float seed, float big) {
    p *= scale;
    vec2 id = floor(p);
    vec2 f = fract(p) - 0.5;
    float n = h21(id + seed);
    if (n > dens) return vec3(0.0);
    vec2 off = vec2(h21(id + seed + 11.7), h21(id + seed + 23.9)) - 0.5;
    float d = length(f - off * 0.6);
    float mag = pow(h21(id + seed + 3.3), 5.0);
    float r = mix(0.028, 0.062, mag) * big;
    // u_t wraps every 3600 s: round each speed to whole turns per hour, else every star
    // jumps at the same moment when the clock wraps
    float tf = floor((0.8 + 3.5 * h21(id + 9.1)) * 572.958) / 572.958;
    float tw = 0.72 + 0.28 * sin(u_t * tf + 6.283 * h21(id + 5.5));
    float core = exp(-d * d / (r * r));
    float halo = mag * 0.22 * exp(-d * d / (r * r * 7.0));
    vec3 tint = mix(vec3(1.0, 0.78, 0.58), vec3(0.72, 0.84, 1.0), h21(id + seed + 7.7));
    tint = mix(vec3(1.0), tint, 0.75);
    return tint * (core + halo) * (0.45 + 1.9 * mag) * tw;
}

// A shooting star now and then, in screen space.
float meteor(vec2 p, float asp) {
    float T = 9.0;
    float k = floor(u_t / T);
    float lt = u_t - k * T;
    if (h21(vec2(k, 3.1)) > 0.55 || lt > 1.1) return 0.0;
    vec2 a = vec2((h21(vec2(k, 7.7)) - 0.5) * asp * 0.9, 0.12 + 0.34 * h21(vec2(k, 1.3)));
    float ang = -0.45 - 0.5 * h21(vec2(k, 5.9));
    vec2 dir = vec2(cos(ang), sin(ang));
    if (h21(vec2(k, 2.2)) > 0.5) dir.x = -dir.x;
    vec2 head = a + dir * lt * 0.55;
    float len = 0.16;
    vec2 pa = p - head;
    float h = clamp(dot(pa, -dir) / len, 0.0, 1.0);
    float d = length(pa + dir * h * len);
    // edge0 < edge1 always: GLSL leaves smoothstep(1.1, 0.55, x) undefined
    float fade = smoothstep(0.0, 0.12, lt) * (1.0 - smoothstep(0.55, 1.1, lt));
    return exp(-d * d * 260000.0) * (1.0 - h) * (1.0 - h) * fade;
}

#ifdef PASS_COMPOSE
uniform vec4 u_phc;          // the phases the cloud texture was rendered with
uniform sampler2D u_cloud;   // the cloud texture
#endif

void main() {
    vec2 frag = gl_FragCoord.xy - u_org;
    float asp = u_res.x / u_res.y;
    vec2 p = to_p(frag);
    mat2 R; vec2 pan;
    frame(u_ph, R, pan);
    vec2 q = R * p + pan;
    float v, w, band;
    band_at(q, v, w, band);

#ifdef PASS_COMPOSE
    // where this point of the sky was when the clouds were rendered (undoes pan and roll)
    mat2 Rc; vec2 panc;
    frame(u_phc, Rc, panc);
    vec2 pc = transpose(Rc) * (q - panc);
    vec4 cl = texture(u_cloud, (pc + vec2(0.5 * asp, 0.5)) * u_res.y / u_res);
#else
    vec4 cl = clouds(q, u_ph.w);
#endif
    float dust = cl.a;

    // deep sky, then the clouds
    vec3 col = mix(vec3(0.010, 0.014, 0.034), vec3(0.030, 0.020, 0.052), clamp(p.y + 0.5, 0.0, 1.0));
    col += cl.rgb;

    // stars: three depths that pan a little differently, plus fine star dust in the band
    float thick = 1.0 - 0.75 * dust;
    vec3 st = vec3(0.0);
    st += stars(R * p + pan * 1.00, 26.0, 0.10 + 0.10 * band, 1.0, 1.25);
    st += stars(R * p + pan * 0.85, 55.0, 0.16 + 0.22 * band, 31.0, 1.0) * 0.8;
    st += stars(R * p + pan * 0.70, 110.0, 0.20 + 0.45 * band, 67.0, 1.0) * 0.55;
    st += stars(q, 210.0, 0.75 * band, 97.0, 1.3) * 0.40 * vec3(1.0, 0.93, 0.85);
    col += st * thick;

    col += vec3(0.85, 0.93, 1.0) * meteor(p, asp) * 1.6;

    // soft clip, vignette, and a little noise against banding
    col = 1.0 - exp(-col * 1.55);
    col *= 1.0 - 0.38 * dot(p, p);
    col += (h21(gl_FragCoord.xy) - 0.5) / 255.0;
    o_col = vec4(max(col, 0.0), 1.0);
}
#endif
";

/// One linked program and its uniforms (a missing uniform is `None` and simply skipped).
struct Prog {
    program: glow::Program,
    u_res: Option<glow::UniformLocation>,
    u_org: Option<glow::UniformLocation>,
    u_t: Option<glow::UniformLocation>,
    u_ph: Option<glow::UniformLocation>,
    u_phc: Option<glow::UniformLocation>,
    u_tex: Option<glow::UniformLocation>,
    u_cloud: Option<glow::UniformLocation>,
}

/// The cheap path: clouds in a small texture, re-rendered a few times a second.
struct Split {
    cloud: Prog,
    compose: Prog,
    fbo: glow::Framebuffer,
    tex: glow::Texture,
    /// A sky that stands still (frozen, or the still mode) is composed once into this and
    /// then only copied; `None` when this GL cannot (then it is composed every frame).
    still: Option<Still>,
    state: Mutex<CacheState>,
}

/// The finished sky at full size, for a picture that does not change.
struct Still {
    copy: Prog,
    fbo: glow::Framebuffer,
    tex: glow::Texture,
}

struct CacheState {
    /// Size of the texture in pixels, and of the viewport it was made for.
    tex: [i32; 2],
    view: [i32; 2],
    /// Time and phases of the last cloud render (`None` = not rendered yet).
    at: Option<f64>,
    phc: [f32; 4],
    /// Size of the still copy's texture, and what is in it: the viewport
    /// (left, bottom, width, height) and the sky clock (`None` = nothing usable).
    still_tex: [i32; 2],
    still_of: Option<([i32; 4], u64)>,
}

struct Gl {
    vao: glow::VertexArray,
    /// Everything in one pass, per pixel and per frame: used when the cache cannot work.
    direct: Prog,
    split: Option<Split>,
}

/// The sky renderer; `None` inside when the GL here cannot run the shader (then: plain).
pub struct Sky {
    gl: Option<Arc<Gl>>,
    start: Instant,
    /// While frozen: when the freeze began. The sky's clock stands still meanwhile.
    frozen_at: Cell<Option<Instant>>,
    /// Time spent frozen so far (taken off the clock, so it goes on where it stopped).
    frozen_total: Cell<Duration>,
}

/// The slow phases at time `t`, wrapped in f64 so the picture stays sharp after days of uptime.
fn phases(t: f64) -> [f32; 4] {
    let ph = |period: f64, at0: f64| ((t / period + at0).fract() * std::f64::consts::TAU) as f32;
    [ph(210.0, 0.0), ph(290.0, 0.15), ph(380.0, 0.0), ph(170.0, 0.0)]
}

/// Size of the cloud texture for a viewport.
fn tex_size(w: i32, h: i32) -> [i32; 2] {
    [((w + CLOUD_DIV - 1) / CLOUD_DIV).max(1), ((h + CLOUD_DIV - 1) / CLOUD_DIV).max(1)]
}

/// Whether the cloud texture must be rendered again for this frame.
fn needs_cloud(st: &CacheState, view: [i32; 2], t: f64) -> bool {
    st.view != view || st.at.is_none_or(|at| (t - at).abs() >= CLOUD_STEP)
}

/// Size of the still copy for a viewport: it is drawn on the same pixels as the window
/// (the dither depends on them), so it reaches from the corner to the viewport's far edge.
/// `None` for a viewport partly off the bottom-left corner.
fn still_size(at: [i32; 4]) -> Option<[i32; 2]> {
    let [l, b, w, h] = at;
    (l >= 0 && b >= 0 && w > 0 && h > 0).then(|| [l + w, b + h])
}

impl Sky {
    pub fn new(gl: Option<&glow::Context>) -> Self {
        // SAFETY: eframe hands us its context on the GL thread, with the context current.
        let res = gl.map(|gl| unsafe { build(gl) });
        if let Some(Err(e)) = &res {
            eprintln!("tempus: no sky background ({e})");
        }
        Self {
            gl: res.and_then(Result::ok).map(Arc::new),
            start: Instant::now(),
            frozen_at: Cell::new(None),
            frozen_total: Cell::new(Duration::ZERO),
        }
    }

    /// The shader works here (else every mode looks like `Plain`).
    pub fn available(&self) -> bool {
        self.gl.is_some()
    }

    /// Seconds on the sky's own clock: it does not run while the sky is frozen.
    fn clock(&self, frozen: bool) -> f64 {
        let now = Instant::now();
        match (frozen, self.frozen_at.get()) {
            (true, None) => self.frozen_at.set(Some(now)),
            (false, Some(at)) => {
                self.frozen_total.set(self.frozen_total.get() + now.duration_since(at));
                self.frozen_at.set(None);
            }
            _ => {}
        }
        let until = self.frozen_at.get().unwrap_or(now);
        until
            .duration_since(self.start)
            .saturating_sub(self.frozen_total.get())
            .as_secs_f64()
    }

    /// Draw the sky over `rect` on the background layer. Returns false when there is no
    /// shader: the caller paints the plain colour instead. `frozen`: keep the picture exactly
    /// as it is and ask for no further frames (the moving mode only).
    pub fn paint(&self, ctx: &egui::Context, rect: egui::Rect, moving: bool, frozen: bool) -> bool {
        let Some(gl) = self.gl.clone() else {
            return false;
        };
        let frozen = frozen && moving;
        let t = if moving { self.clock(frozen) } else { 0.0 };
        let ph = phases(t);
        let secs = (t % 3600.0) as f32;
        // the picture does not change: compose it once, then only copy it
        let hold = frozen || !moving;
        let callback = egui_glow::CallbackFn::new(move |info, painter| {
            let vp = info.viewport_in_pixels();
            let g = painter.gl();
            // SAFETY: called by egui_glow on the GL thread with its context current; the GL
            // objects were made by this context. egui restores its own state afterwards.
            unsafe {
                g.bind_vertex_array(Some(gl.vao));
                let Some(split) = &gl.split else {
                    gl.direct.set(g, &vp, secs, &ph);
                    g.draw_arrays(glow::TRIANGLES, 0, 3);
                    return;
                };
                let view = [vp.width_px, vp.height_px];
                let mut st = split.state.lock().unwrap_or_else(|e| e.into_inner());
                if needs_cloud(&st, view, t) {
                    let size = tex_size(view[0], view[1]);
                    if size != st.tex {
                        g.bind_texture(glow::TEXTURE_2D, Some(split.tex));
                        alloc_tex(g, size);
                        st.tex = size;
                    }
                    g.bind_framebuffer(glow::FRAMEBUFFER, Some(split.fbo));
                    g.viewport(0, 0, size[0], size[1]);
                    g.disable(glow::SCISSOR_TEST);
                    g.disable(glow::BLEND);
                    split.cloud.set(g, &vp, secs, &ph);
                    g.uniform_2_f32(split.cloud.u_tex.as_ref(), size[0] as f32, size[1] as f32);
                    g.draw_arrays(glow::TRIANGLES, 0, 3);
                    g.bind_framebuffer(glow::FRAMEBUFFER, painter.intermediate_fbo());
                    g.viewport(vp.left_px, vp.from_bottom_px, vp.width_px, vp.height_px);
                    g.enable(glow::SCISSOR_TEST);
                    g.enable(glow::BLEND);
                    st.view = view;
                    st.at = Some(t);
                    st.phc = ph;
                }
                let at = [vp.left_px, vp.from_bottom_px, vp.width_px, vp.height_px];
                if hold
                    && let Some(still) = &split.still
                    && let Some(size) = still_size(at)
                {
                    let key = (at, t.to_bits());
                    if st.still_of != Some(key) {
                        // compose on the copy's same pixels, the whole viewport (no clip)
                        g.bind_texture(glow::TEXTURE_2D, Some(still.tex));
                        if size != st.still_tex {
                            alloc_still(g, size);
                            st.still_tex = size;
                        }
                        g.bind_framebuffer(glow::FRAMEBUFFER, Some(still.fbo));
                        g.disable(glow::SCISSOR_TEST);
                        g.disable(glow::BLEND);
                        split.compose.set(g, &vp, secs, &ph);
                        g.uniform_4_f32_slice(split.compose.u_phc.as_ref(), &st.phc);
                        g.active_texture(glow::TEXTURE0);
                        g.bind_texture(glow::TEXTURE_2D, Some(split.tex));
                        g.uniform_1_i32(split.compose.u_cloud.as_ref(), 0);
                        g.draw_arrays(glow::TRIANGLES, 0, 3);
                        g.bind_framebuffer(glow::FRAMEBUFFER, painter.intermediate_fbo());
                        g.enable(glow::SCISSOR_TEST);
                        g.enable(glow::BLEND);
                        st.still_of = Some(key);
                    }
                    still.copy.set(g, &vp, secs, &ph);
                    g.active_texture(glow::TEXTURE0);
                    g.bind_texture(glow::TEXTURE_2D, Some(still.tex));
                    g.uniform_1_i32(still.copy.u_cloud.as_ref(), 0);
                    g.draw_arrays(glow::TRIANGLES, 0, 3);
                    return;
                }
                st.still_of = None;
                split.compose.set(g, &vp, secs, &ph);
                g.uniform_4_f32_slice(split.compose.u_phc.as_ref(), &st.phc);
                g.active_texture(glow::TEXTURE0);
                g.bind_texture(glow::TEXTURE_2D, Some(split.tex));
                g.uniform_1_i32(split.compose.u_cloud.as_ref(), 0);
                g.draw_arrays(glow::TRIANGLES, 0, 3);
            }
        });
        ctx.layer_painter(egui::LayerId::background())
            .add(egui::PaintCallback {
                rect,
                callback: Arc::new(callback),
            });
        if moving && !frozen {
            ctx.request_repaint_after(Duration::from_millis(1000 / FPS));
        }
        true
    }

    pub fn destroy(&mut self, gl: &glow::Context) {
        if let Some(g) = self.gl.take() {
            // SAFETY: on the GL thread at exit; the objects were made by this context.
            unsafe {
                gl.delete_program(g.direct.program);
                if let Some(s) = &g.split {
                    gl.delete_program(s.cloud.program);
                    gl.delete_program(s.compose.program);
                    gl.delete_framebuffer(s.fbo);
                    gl.delete_texture(s.tex);
                    if let Some(c) = &s.still {
                        gl.delete_program(c.copy.program);
                        gl.delete_framebuffer(c.fbo);
                        gl.delete_texture(c.tex);
                    }
                }
                gl.delete_vertex_array(g.vao);
            }
        }
    }
}

impl Prog {
    /// Use the program and set the uniforms every pass has.
    unsafe fn set(&self, g: &glow::Context, vp: &egui::epaint::ViewportInPixels, secs: f32, ph: &[f32; 4]) {
        // SAFETY: see the callback in `Sky::paint`.
        unsafe {
            g.use_program(Some(self.program));
            g.uniform_2_f32(self.u_res.as_ref(), vp.width_px as f32, vp.height_px as f32);
            g.uniform_2_f32(self.u_org.as_ref(), vp.left_px as f32, vp.from_bottom_px as f32);
            g.uniform_1_f32(self.u_t.as_ref(), secs);
            g.uniform_4_f32_slice(self.u_ph.as_ref(), ph);
        }
    }
}

/// (Re)allocate the bound cloud texture. Half floats: the dark gradients band in 8 bits.
unsafe fn alloc_tex(gl: &glow::Context, [w, h]: [i32; 2]) {
    // SAFETY: plain GL calls on the context's thread, with the texture bound.
    unsafe {
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            glow::RGBA16F as i32,
            w,
            h,
            0,
            glow::RGBA,
            glow::HALF_FLOAT,
            glow::PixelUnpackData::Slice(None),
        );
    }
}

/// (Re)allocate the bound still-copy texture: 8 bits like the window, so a copied pixel
/// is the pixel the compose pass would have written there.
unsafe fn alloc_still(gl: &glow::Context, [w, h]: [i32; 2]) {
    // SAFETY: plain GL calls on the context's thread, with the texture bound.
    unsafe {
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            glow::RGBA8 as i32,
            w,
            h,
            0,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            glow::PixelUnpackData::Slice(None),
        );
    }
}

/// The still copy's program, texture and framebuffer, or why they cannot be made here.
unsafe fn build_still(gl: &glow::Context, version: &str) -> Result<Still, String> {
    // SAFETY: plain GL object creation on the thread that owns the context; everything
    // made here is deleted again on failure, and the old bindings are put back.
    unsafe {
        let copy = compile(gl, version, "#define PASS_STILL\n")?;
        let tex = match gl.create_texture() {
            Ok(t) => t,
            Err(e) => {
                gl.delete_program(copy.program);
                return Err(e);
            }
        };
        let fbo = match gl.create_framebuffer() {
            Ok(f) => f,
            Err(e) => {
                gl.delete_program(copy.program);
                gl.delete_texture(tex);
                return Err(e);
            }
        };
        let old_tex = gl.get_parameter_texture(glow::TEXTURE_BINDING_2D);
        let old_fbo = gl.get_parameter_framebuffer(glow::FRAMEBUFFER_BINDING);
        gl.bind_texture(glow::TEXTURE_2D, Some(tex));
        for (k, v) in [
            (glow::TEXTURE_MIN_FILTER, glow::NEAREST),
            (glow::TEXTURE_MAG_FILTER, glow::NEAREST),
            (glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE),
            (glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE),
        ] {
            gl.tex_parameter_i32(glow::TEXTURE_2D, k, v as i32);
        }
        // tiny until a sky stands still: no full-size copy for a sky that always moves
        alloc_still(gl, [1, 1]);
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
        gl.framebuffer_texture_2d(
            glow::FRAMEBUFFER,
            glow::COLOR_ATTACHMENT0,
            glow::TEXTURE_2D,
            Some(tex),
            0,
        );
        let status = gl.check_framebuffer_status(glow::FRAMEBUFFER);
        gl.bind_framebuffer(glow::FRAMEBUFFER, old_fbo);
        gl.bind_texture(glow::TEXTURE_2D, old_tex);
        if status != glow::FRAMEBUFFER_COMPLETE {
            gl.delete_program(copy.program);
            gl.delete_framebuffer(fbo);
            gl.delete_texture(tex);
            return Err(format!("framebuffer status {status:#x}"));
        }
        Ok(Still { copy, fbo, tex })
    }
}

unsafe fn compile(gl: &glow::Context, version: &str, define: &str) -> Result<Prog, String> {
    // SAFETY: plain GL object creation on the thread that owns the context.
    unsafe {
        let program = gl.create_program()?;
        let mut shaders = Vec::new();
        let mut failed = None;
        let frag = format!("{version}{define}{COMMON}");
        let vert = format!("{version}{VERT}");
        for (kind, src) in [(glow::VERTEX_SHADER, &vert), (glow::FRAGMENT_SHADER, &frag)] {
            let sh = match gl.create_shader(kind) {
                Ok(sh) => sh,
                Err(e) => {
                    // free the program and the shaders made so far
                    for sh in shaders {
                        gl.detach_shader(program, sh);
                        gl.delete_shader(sh);
                    }
                    gl.delete_program(program);
                    return Err(e);
                }
            };
            gl.shader_source(sh, src);
            gl.compile_shader(sh);
            if !gl.get_shader_compile_status(sh) {
                failed = Some(gl.get_shader_info_log(sh));
            }
            gl.attach_shader(program, sh);
            shaders.push(sh);
        }
        if failed.is_none() {
            gl.link_program(program);
            if !gl.get_program_link_status(program) {
                failed = Some(gl.get_program_info_log(program));
            }
        }
        for sh in shaders {
            gl.detach_shader(program, sh);
            gl.delete_shader(sh);
        }
        if let Some(log) = failed {
            gl.delete_program(program);
            return Err(format!("shader: {}", log.trim()));
        }
        let loc = |name: &str| gl.get_uniform_location(program, name);
        Ok(Prog {
            u_res: loc("u_res"),
            u_org: loc("u_org"),
            u_t: loc("u_t"),
            u_ph: loc("u_ph"),
            u_phc: loc("u_phc"),
            u_tex: loc("u_tex"),
            u_cloud: loc("u_cloud"),
            program,
        })
    }
}

/// The cached path, or an error when this GL cannot render to a half-float texture.
unsafe fn build_split(gl: &glow::Context, version: &str) -> Result<Split, String> {
    // SAFETY: plain GL object creation on the thread that owns the context; everything
    // made here is deleted again on failure, and the old bindings are put back.
    unsafe {
        let cloud = compile(gl, version, "#define PASS_CLOUD\n")?;
        let compose = match compile(gl, version, "#define PASS_COMPOSE\n") {
            Ok(p) => p,
            Err(e) => {
                gl.delete_program(cloud.program);
                return Err(e);
            }
        };
        let cleanup = |tex: Option<glow::Texture>, fbo: Option<glow::Framebuffer>| {
            gl.delete_program(cloud.program);
            gl.delete_program(compose.program);
            if let Some(t) = tex {
                gl.delete_texture(t);
            }
            if let Some(f) = fbo {
                gl.delete_framebuffer(f);
            }
        };
        let tex = match gl.create_texture() {
            Ok(t) => t,
            Err(e) => {
                cleanup(None, None);
                return Err(e);
            }
        };
        let fbo = match gl.create_framebuffer() {
            Ok(f) => f,
            Err(e) => {
                cleanup(Some(tex), None);
                return Err(e);
            }
        };
        let old_tex = gl.get_parameter_texture(glow::TEXTURE_BINDING_2D);
        let old_fbo = gl.get_parameter_framebuffer(glow::FRAMEBUFFER_BINDING);
        gl.bind_texture(glow::TEXTURE_2D, Some(tex));
        for (k, v) in [
            (glow::TEXTURE_MIN_FILTER, glow::LINEAR),
            (glow::TEXTURE_MAG_FILTER, glow::LINEAR),
            (glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE),
            (glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE),
        ] {
            gl.tex_parameter_i32(glow::TEXTURE_2D, k, v as i32);
        }
        let size = [4, 4];
        alloc_tex(gl, size);
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
        gl.framebuffer_texture_2d(
            glow::FRAMEBUFFER,
            glow::COLOR_ATTACHMENT0,
            glow::TEXTURE_2D,
            Some(tex),
            0,
        );
        let status = gl.check_framebuffer_status(glow::FRAMEBUFFER);
        gl.bind_framebuffer(glow::FRAMEBUFFER, old_fbo);
        gl.bind_texture(glow::TEXTURE_2D, old_tex);
        if status != glow::FRAMEBUFFER_COMPLETE {
            cleanup(Some(tex), Some(fbo));
            return Err(format!("framebuffer status {status:#x}"));
        }
        let still = match build_still(gl, version) {
            Ok(s) => Some(s),
            Err(e) => {
                eprintln!("tempus: a still sky is composed every frame ({e})");
                None
            }
        };
        Ok(Split {
            cloud,
            compose,
            fbo,
            tex,
            still,
            state: Mutex::new(CacheState {
                tex: size,
                view: [0, 0],
                at: None,
                phc: [0.0; 4],
                still_tex: [1, 1],
                still_of: None,
            }),
        })
    }
}

unsafe fn build(gl: &glow::Context) -> Result<Gl, String> {
    let version = egui_glow::ShaderVersion::get(gl);
    if !version.is_new_shader_interface() {
        return Err("the graphics driver is too old for the shader".into());
    }
    let version = version.version_declaration();
    // SAFETY: plain GL object creation on the thread that owns the context.
    unsafe {
        let direct = compile(gl, version, "")?;
        let vao = match gl.create_vertex_array() {
            Ok(v) => v,
            Err(e) => {
                gl.delete_program(direct.program);
                return Err(e);
            }
        };
        let split = match build_split(gl, version) {
            Ok(s) => Some(s),
            Err(e) => {
                eprintln!("tempus: sky without the cloud cache ({e})");
                None
            }
        };
        Ok(Gl { vao, direct, split })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn still_copy_covers_the_viewport_from_the_corner() {
        assert_eq!(still_size([0, 0, 1920, 1080]), Some([1920, 1080]));
        assert_eq!(still_size([10, 20, 100, 50]), Some([110, 70]));
        assert_eq!(still_size([-5, 0, 100, 50]), None);
        assert_eq!(still_size([0, 0, 0, 50]), None);
    }

    #[test]
    fn every_program_has_its_pass() {
        // the still copy is its own branch of the shared source, before the others
        let still = COMMON.find("#ifdef PASS_STILL").unwrap();
        let cloud = COMMON.find("#elif defined(PASS_CLOUD)").unwrap();
        assert!(still < cloud);
        assert!(COMMON[still..cloud].contains("texelFetch"));
    }

    #[test]
    fn background_default_and_roundtrip() {
        assert_eq!(Background::default(), Background::MilkyWay);
        for b in Background::ALL {
            let s = serde_json::to_string(&b).unwrap();
            assert_eq!(serde_json::from_str::<Background>(&s).unwrap(), b);
        }
    }
}
