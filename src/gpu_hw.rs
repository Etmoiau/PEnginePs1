// src/gpu_hw.rs
// Renderizador GPU real via wgpu (DX12 / Vulkan) com resolução interna 1x/2x/4x/6x
// e shaders WGSL para rasterização, decodificação 15/24 bits, filtros e CRT.

#[cfg(target_os = "windows")]
use std::ffi::c_void;
#[cfg(target_os = "windows")]
use std::num::NonZeroIsize;
#[cfg(target_os = "windows")]
use std::ptr::null_mut;

use bytemuck::{Pod, Zeroable};

use crate::gpu::{Gpu, InternalResolution, ShaderEffect, VRAM_HEIGHT, VRAM_WIDTH};
use crate::hub::AspectMode;

/// Vértice de polígono enviado à GPU para rasterização em alta resolução (1x/2x/4x/6x).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct HwVertex {
    /// Posição em coordenadas VRAM (0..1024, 0..512) com precisão subpixel (PGXP).
    pub pos: [f32; 2],
    /// Cor RGB normalizada (0.0..1.0).
    pub color: [f32; 3],
    /// Coordenada de textura dentro da page (0..255).
    pub uv: [f32; 2],
    /// Fator 1/w para correção de perspectiva PGXP (1.0 se desativado).
    pub inv_w: f32,
    /// Base da page de textura na VRAM (x, y).
    pub page: [u32; 2],
    /// Base da CLUT na VRAM (x, y).
    pub clut: [u32; 2],
    /// Flags empacotadas:
    /// bit 0: textured, bit 1: raw_tex, bit 2: semi_transparent,
    /// bits 3..4: tex_depth (0=4bit, 1=8bit, 2=15bit),
    /// bit 5: bilinear_filter
    pub flags: u32,
    pub clip: [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct PresentUniforms {
    /// x, y, w, h da área visível na VRAM em texels (0..1024, 0..512)
    disp_rect: [f32; 4],
    /// x0, y0, x1, y1 na tela (0..1) considerando 4:3 ou 16:9
    screen_rect: [f32; 4],
    /// x: shader_mode (0=None,1=Bilinear,2=CRT,3=BilinearCRT,4=RF)
    /// y: is_24bit (0 ou 1)
    /// z: frame_seed (para RF noise)
    /// w: internal_scale (1.0, 2.0, 4.0 ou 6.0)
    params: [f32; 4],
    /// x: aa_mode (0=Desativado, 1=FXAA Suave, 2=SSAA+FXAA Max)
    extra: [f32; 4],
}

const VRAM_BLIT_WGSL: &str = r#"
@group(0) @binding(0) var vram_tex: texture_2d<u32>;
@group(0) @binding(1) var native_layer: texture_2d<u32>;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) idx: u32) -> VsOut {
    var out: VsOut;
    let x = f32((idx << 1u) & 2u);
    let y = f32(idx & 2u);
    out.uv = vec2<f32>(x, y);
    out.pos = vec4<f32>(x * 2.0 - 1.0, 1.0 - y * 2.0, 0.0, 1.0);
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let tx = clamp(i32(in.uv.x * 1024.0), 0, 1023);
    let ty = clamp(i32(in.uv.y * 512.0), 0, 511);
    let pix = textureLoad(native_layer, vec2<i32>(tx, ty), 0).r;
    if (pix == 0u) { discard; }
    let r = f32(pix & 0x1Fu) / 31.0;
    let g = f32((pix >> 5u) & 0x1Fu) / 31.0;
    let b = f32((pix >> 10u) & 0x1Fu) / 31.0;
    // Alpha marks scaled triangles so the native filter skips their edges.
    return vec4<f32>(r, g, b, 0.0);
}
"#;

const POLY_WGSL: &str = r#"
@group(0) @binding(0) var vram_tex: texture_2d<u32>;
@group(0) @binding(1) var native_layer: texture_2d<u32>;

struct VsIn {
    @location(0) pos: vec2<f32>,
    @location(1) color: vec3<f32>,
    @location(2) uv: vec2<f32>,
    @location(3) inv_w: f32,
    @location(4) page: vec2<u32>,
    @location(5) clut: vec2<u32>,
    @location(6) flags: u32,
    @location(7) clip: vec4<u32>,
    @builtin(vertex_index) index: u32,
};

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) color: vec3<f32>,
    @location(1) uv_w: vec2<f32>,
    @location(2) inv_w: f32,
    @location(3) @interpolate(flat) page: vec2<u32>,
    @location(4) @interpolate(flat) clut: vec2<u32>,
    @location(5) @interpolate(flat) flags: u32,
    @location(6) @interpolate(flat) clip: vec4<u32>,
    @location(7) @interpolate(flat) sequence: u32,
    @location(8) native_pos: vec2<f32>,
};

@vertex
fn vs_main(in: VsIn) -> VsOut {
    var out: VsOut;
    let ndc_x = (in.pos.x / 1024.0) * 2.0 - 1.0;
    let ndc_y = 1.0 - (in.pos.y / 512.0) * 2.0;
    out.pos = vec4<f32>(ndc_x, ndc_y, 0.0, 1.0);
    out.color = in.color;
    let w = max(in.inv_w, 0.000001);
    out.uv_w = in.uv * w;
    out.inv_w = w;
    out.page = in.page;
    out.clut = in.clut;
    out.flags = in.flags;
    out.clip = in.clip;
    out.sequence = in.index / 3u + 1u;
    out.native_pos = in.pos;
    return out;
}

fn read_vram(x: i32, y: i32) -> u32 {
    let cx = x & 1023;
    let cy = y & 511;
    return textureLoad(vram_tex, vec2<i32>(cx, cy), 0).r;
}

fn sample_ps1(u_i: i32, v_i: i32, page: vec2<u32>, clut: vec2<u32>, depth: u32) -> u32 {
    let u = u_i & 255;
    let v = v_i & 255;
    let px = i32(page.x);
    let py = i32(page.y);
    let cx = i32(clut.x);
    let cy = i32(clut.y);
    if (depth == 0u) {
        let word = read_vram(px + (u / 4), py + v);
        let shift = u32((u & 3) * 4);
        let idx = i32((word >> shift) & 0xFu);
        return read_vram(cx + idx, cy);
    } else if (depth == 1u) {
        let word = read_vram(px + (u / 2), py + v);
        let shift = u32((u & 1) * 8);
        let idx = i32((word >> shift) & 0xFFu);
        return read_vram(cx + idx, cy);
    } else {
        return read_vram(px + u, py + v);
    }
}

fn unpack_rgb(c: u32) -> vec3<f32> {
    return vec3<f32>(
        f32(c & 0x1Fu) / 31.0,
        f32((c >> 5u) & 0x1Fu) / 31.0,
        f32((c >> 10u) & 0x1Fu) / 31.0
    );
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let pixel = vec2<u32>(in.native_pos);
    if (any(pixel < in.clip.xy) || any(pixel > in.clip.zw)) { discard; }
    let first = textureLoad(native_layer, vec2<i32>(pixel), 0).r >> 16u;
    if (in.sequence < first) { discard; }
    let textured = (in.flags & 1u) != 0u;
    let raw_tex = (in.flags & 2u) != 0u;
    let depth = (in.flags >> 3u) & 3u;
    let bilinear = (in.flags & 32u) != 0u;

    if (!textured) {
        return vec4<f32>(clamp(in.color, vec3<f32>(0.0), vec3<f32>(1.0)), 1.0);
    }

    let uv = in.uv_w / max(in.inv_w, 0.000001);
    var tex_rgb: vec3<f32>;

    if (bilinear) {
        let u0 = i32(floor(uv.x));
        let v0 = i32(floor(uv.y));
        let fx = fract(uv.x);
        let fy = fract(uv.y);
        let c00 = sample_ps1(u0, v0, in.page, in.clut, depth);
        let c10 = sample_ps1(u0 + 1, v0, in.page, in.clut, depth);
        let c01 = sample_ps1(u0, v0 + 1, in.page, in.clut, depth);
        let c11 = sample_ps1(u0 + 1, v0 + 1, in.page, in.clut, depth);
        let weights = vec4<f32>((1.0-fx)*(1.0-fy), fx*(1.0-fy), (1.0-fx)*fy, fx*fy);
        let valid = vec4<u32>(c00,c10,c01,c11) != vec4<u32>(0u);
        let w = select(vec4<f32>(0.0), weights, valid);
        let coverage = dot(w, vec4<f32>(1.0));
        if (coverage < 0.5) { discard; }
        tex_rgb = (unpack_rgb(c00)*w.x + unpack_rgb(c10)*w.y +
                   unpack_rgb(c01)*w.z + unpack_rgb(c11)*w.w) / coverage;
    } else {
        let c = sample_ps1(i32(uv.x), i32(uv.y), in.page, in.clut, depth);
        if (c == 0u) {
            discard;
        }
        tex_rgb = unpack_rgb(c);
    }

    if (raw_tex) {
        return vec4<f32>(tex_rgb, 1.0);
    } else {
        // Modulação PS1: cor neutra é 128 (0.5), então multiplica por 2.0
        let mod_rgb = clamp(tex_rgb * in.color * (255.0 / 128.0), vec3<f32>(0.0), vec3<f32>(1.0));
        return vec4<f32>(mod_rgb, 1.0);
    }
}
"#;

const PRESENT_WGSL: &str = r#"
struct Uniforms {
    disp_rect: vec4<f32>,
    screen_rect: vec4<f32>,
    params: vec4<f32>,
    extra: vec4<f32>,
};

@group(0) @binding(0) var rt_tex: texture_2d<f32>;
@group(0) @binding(1) var vram_tex: texture_2d<u32>;
@group(0) @binding(2) var rt_sampler: sampler;
@group(0) @binding(3) var<uniform> u: Uniforms;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) idx: u32) -> VsOut {
    var out: VsOut;
    let x = f32((idx << 1u) & 2u);
    let y = f32(idx & 2u);
    out.uv = vec2<f32>(x, y);
    out.pos = vec4<f32>(x * 2.0 - 1.0, 1.0 - y * 2.0, 0.0, 1.0);
    return out;
}

fn read_vram24(vx: i32, vy: i32, px: i32) -> vec3<f32> {
    let hw_idx = vx + (px * 3) / 2;
    let hw0 = textureLoad(vram_tex, vec2<i32>(hw_idx & 1023, vy & 511), 0).r;
    let hw1 = textureLoad(vram_tex, vec2<i32>((hw_idx + 1) & 1023, vy & 511), 0).r;
    if ((px & 1) == 0) {
        return vec3<f32>(
            f32(hw0 & 0xFFu) / 255.0,
            f32((hw0 >> 8u) & 0xFFu) / 255.0,
            f32(hw1 & 0xFFu) / 255.0
        );
    } else {
        return vec3<f32>(
            f32((hw0 >> 8u) & 0xFFu) / 255.0,
            f32(hw1 & 0xFFu) / 255.0,
            f32((hw1 >> 8u) & 0xFFu) / 255.0
        );
    }
}

fn sample_screen(uv: vec2<f32>) -> vec4<f32> {
    let size = vec2<f32>(1024.0, 512.0);
    let pad = vec2<f32>(0.5 / u.params.w);
    let bounded = clamp(uv, (u.disp_rect.xy + pad) / size,
                       (u.disp_rect.xy + u.disp_rect.zw - pad) / size);
    return textureSampleLevel(rt_tex, rt_sampler, bounded, 0.0);
}

fn hash21(p: vec2<f32>, seed: f32) -> f32 {
    let h = dot(p + seed, vec2<f32>(127.1, 311.7));
    return fract(sin(h) * 43758.5453);
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let sr = u.screen_rect;
    if (in.uv.x < sr.x || in.uv.x > sr.z || in.uv.y < sr.y || in.uv.y > sr.w) {
        return vec4<f32>(0.024, 0.035, 0.055, 1.0);
    }

    let local_uv = vec2<f32>(
        (in.uv.x - sr.x) / max(sr.z - sr.x, 0.0001),
        (in.uv.y - sr.y) / max(sr.w - sr.y, 0.0001)
    );

    let mode = i32(u.params.x);
    let is_24bit = u.params.y > 0.5;
    var rgb: vec3<f32>;

    if (is_24bit) {
        let px = i32(local_uv.x * u.disp_rect.z);
        let py = i32(local_uv.y * u.disp_rect.w);
        rgb = read_vram24(i32(u.disp_rect.x), i32(u.disp_rect.y) + py, px);
    } else {
        let vram_uv = vec2<f32>(
            (u.disp_rect.x + local_uv.x * u.disp_rect.z) / 1024.0,
            (u.disp_rect.y + local_uv.y * u.disp_rect.w) / 512.0
        );
        let aa_mode = i32(u.extra.x);
        // Usa sampler linear + FXAA conforme o ajuste ANTI-SERRILHADO do usuario
        if (mode == 1 || mode == 3 || aa_mode > 0) {
            let tex_sz = vec2<f32>(textureDimensions(rt_tex));
            let texel = vec2<f32>(1.0 / tex_sz.x, 1.0 / tex_sz.y);
            let center = sample_screen(vram_uv);
            var c_m = center.rgb;
            let footprint = u.disp_rect.zw / (max(u.extra.yz, vec2<f32>(1.0)) * vec2<f32>(1024.0, 512.0));
            if (aa_mode >= 2) {
                let delta = max(footprint, texel) * 0.25;
                let cross_delta = vec2<f32>(delta.x, -delta.y);
                c_m = 0.25 * (sample_screen(vram_uv + delta).rgb + sample_screen(vram_uv - delta).rgb
                    + sample_screen(vram_uv + cross_delta).rgb + sample_screen(vram_uv - cross_delta).rgb);
            }
            if (aa_mode > 0) {
                let spread = max(footprint / texel, vec2<f32>(1.0));
                let c_nw = sample_screen(vram_uv + vec2<f32>(-texel.x, -texel.y) * spread).rgb;
                let c_ne = sample_screen(vram_uv + vec2<f32>(texel.x, -texel.y) * spread).rgb;
                let c_sw = sample_screen(vram_uv + vec2<f32>(-texel.x, texel.y) * spread).rgb;
                let c_se = sample_screen(vram_uv + vec2<f32>(texel.x, texel.y) * spread).rgb;

                let luma_w = vec3<f32>(0.299, 0.587, 0.114);
                let l_nw = dot(c_nw, luma_w);
                let l_ne = dot(c_ne, luma_w);
                let l_sw = dot(c_sw, luma_w);
                let l_se = dot(c_se, luma_w);
                let l_m  = dot(c_m,  luma_w);

                let l_min = min(l_m, min(min(l_nw, l_ne), min(l_sw, l_se)));
                let l_max = max(l_m, max(max(l_nw, l_ne), max(l_sw, l_se)));
                let contrast = l_max - l_min;
                let thresh = select(0.06, 0.03, aa_mode >= 2);

                if (contrast > thresh) {
                    var dir = vec2<f32>(
                        -((l_nw + l_ne) - (l_sw + l_se)),
                        (l_nw + l_sw) - (l_ne + l_se)
                    );
                    let dir_reduce = max((l_nw + l_ne + l_sw + l_se) * 0.03125, 0.0078125);
                    let rcp_dir = 1.0 / (min(abs(dir.x), abs(dir.y)) + dir_reduce);
                    let max_span = select(4.0, 6.0, aa_mode >= 2);
                    dir = clamp(dir * rcp_dir, vec2<f32>(-max_span), vec2<f32>(max_span)) * texel;

                    let rgb_a = 0.5 * (
                        sample_screen(vram_uv + dir * (-0.1667)).rgb +
                        sample_screen(vram_uv + dir * ( 0.1667)).rgb
                    );
                    let rgb_b = rgb_a * 0.5 + 0.25 * (
                        sample_screen(vram_uv + dir * (-0.5)).rgb +
                        sample_screen(vram_uv + dir * ( 0.5)).rgb
                    );
                    let l_b = dot(rgb_b, luma_w);
                    rgb = mix(c_m, select(rgb_b, rgb_a, l_b < l_min || l_b > l_max), 0.75);
                } else {
                    rgb = c_m;
                }
            } else {
                rgb = c_m;
            }
            // Reconstruct native layers at their original texel spacing.
            // Do not interpolate across a high-resolution silhouette.
            if (center.a == 0.0 && u.params.w > 1.0) {
                let step_uv = vec2<f32>(1.0 / 1024.0, 1.0 / 512.0);
                let xy = vram_uv / step_uv - vec2<f32>(0.5);
                let base = (floor(xy) + vec2<f32>(0.5)) * step_uv;
                let f = fract(xy);
                let a = sample_screen(base);
                let b = sample_screen(base + vec2<f32>(step_uv.x, 0.0));
                let c = sample_screen(base + vec2<f32>(0.0, step_uv.y));
                let d = sample_screen(base + step_uv);
                if (a.a + b.a + c.a + d.a == 0.0) {
                    let smooth_rgb = mix(mix(a.rgb,b.rgb,f.x), mix(c.rgb,d.rgb,f.x), f.y);
                    let amount = select(0.65, 1.0, mode == 1 || mode == 3 || aa_mode >= 2);
                    rgb = mix(rgb, smooth_rgb, amount);
                }
            }
        } else {
            let dims = vec2<f32>(textureDimensions(rt_tex));
            let tc = clamp(vec2<i32>(vram_uv * dims), vec2<i32>(0), vec2<i32>(dims) - vec2<i32>(1));
            rgb = textureLoad(rt_tex, tc, 0).rgb;
        }
    }

    // CRT Scanlines
    if (mode == 2 || mode == 3) {
        let scan_y = floor(local_uv.y * u.disp_rect.w);
        if ((i32(scan_y) & 1) != 0) {
            rgb *= 0.72;
        }
    } else if (mode == 4) {
        let n = (hash21(in.pos.xy, u.params.z) - 0.5) * 0.06;
        let scan_y = floor(local_uv.y * u.disp_rect.w);
        let sl = select(0.0, -0.05, (i32(scan_y) & 1) != 0);
        rgb = clamp(rgb + vec3<f32>(n + sl), vec3<f32>(0.0), vec3<f32>(1.0));
    }

    return vec4<f32>(rgb, 1.0);
}
"#;

#[cfg(target_os = "windows")]
mod win_child {
    use super::*;

    #[repr(C)]
    pub struct Rect {
        pub left: i32,
        pub top: i32,
        pub right: i32,
        pub bottom: i32,
    }

    pub const WS_CHILD: u32 = 0x4000_0000;
    pub const WS_VISIBLE: u32 = 0x1000_0000;
    pub const WS_DISABLED: u32 = 0x0800_0000;
    pub const SW_SHOW: i32 = 5;
    pub const SW_HIDE: i32 = 0;

    extern "system" {
        pub fn GetClientRect(hwnd: *mut c_void, lp_rect: *mut Rect) -> i32;
        pub fn CreateWindowExA(
            dw_ex_style: u32,
            lp_class_name: *const u8,
            lp_window_name: *const u8,
            dw_style: u32,
            x: i32,
            y: i32,
            n_width: i32,
            n_height: i32,
            hwnd_parent: *mut c_void,
            h_menu: *mut c_void,
            h_instance: *mut c_void,
            lp_param: *mut c_void,
        ) -> *mut c_void;
        pub fn MoveWindow(hwnd: *mut c_void, x: i32, y: i32, w: i32, h: i32, repaint: i32) -> i32;
        pub fn ShowWindow(hwnd: *mut c_void, n_cmd_show: i32) -> i32;
        pub fn DestroyWindow(hwnd: *mut c_void) -> i32;
        pub fn GetModuleHandleA(lp_module_name: *const u8) -> *mut c_void;
    }

    pub fn create_child_hwnd(parent: *mut c_void) -> (*mut c_void, u32, u32) {
        unsafe {
            let mut rc = Rect { left: 0, top: 0, right: 512, bottom: 288 };
            GetClientRect(parent, &mut rc);
            let w = (rc.right - rc.left).max(1);
            let h = (rc.bottom - rc.top).max(1);
            let hinst = GetModuleHandleA(null_mut());
            let class_name = b"STATIC\0";
            let title = b"PEnginePs1GpuSurface\0";
            // WS_DISABLED permite que teclado/mouse continuem indo direto ao minifb (janela pai)
            let hwnd = CreateWindowExA(
                0,
                class_name.as_ptr(),
                title.as_ptr(),
                WS_CHILD | WS_DISABLED,
                0,
                0,
                w,
                h,
                parent,
                null_mut(),
                hinst,
                null_mut(),
            );
            (hwnd, w as u32, h as u32)
        }
    }

    pub fn client_size(parent: *mut c_void) -> (u32, u32) {
        unsafe {
            let mut rc = Rect { left: 0, top: 0, right: 512, bottom: 288 };
            GetClientRect(parent, &mut rc);
            ((rc.right - rc.left).max(1) as u32, (rc.bottom - rc.top).max(1) as u32)
        }
    }
}

pub struct HwRenderer {
    #[cfg(target_os = "windows")]
    parent_hwnd: *mut c_void,
    #[cfg(target_os = "windows")]
    child_hwnd: *mut c_void,
    visible: bool,

    device: wgpu::Device,
    queue: wgpu::Queue,
    surface: wgpu::Surface<'static>,
    surface_config: wgpu::SurfaceConfiguration,

    vram_tex: wgpu::Texture,
    vram_view: wgpu::TextureView,

    internal_scale: u32,
    rt_tex: wgpu::Texture,
    rt_view: wgpu::TextureView,

    blit_pipeline: wgpu::RenderPipeline,
    blit_bind_group: wgpu::BindGroup,

    poly_pipeline: wgpu::RenderPipeline,
    poly_bind_group: wgpu::BindGroup,
    vertex_buf: wgpu::Buffer,
    vertex_cap: usize,

    present_pipeline: wgpu::RenderPipeline,
    present_bgl: wgpu::BindGroupLayout,
    present_bind_group: wgpu::BindGroup,
    linear_sampler: wgpu::Sampler,
    uniform_buf: wgpu::Buffer,

    native_layer: wgpu::Texture,
    frame_seed: f32,
}

impl HwRenderer {
    #[cfg(target_os = "windows")]
    pub fn new(parent_hwnd: *mut c_void, initial_res: InternalResolution) -> Option<Self> {
        if parent_hwnd.is_null() {
            return None;
        }
        let (child_hwnd, width, height) = win_child::create_child_hwnd(parent_hwnd);
        if child_hwnd.is_null() {
            return None;
        }

        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
            backends: wgpu::Backends::PRIMARY,
            ..Default::default()
        });

        let raw_window = raw_window_handle::RawWindowHandle::Win32(
            raw_window_handle::Win32WindowHandle::new(NonZeroIsize::new(child_hwnd as isize)?),
        );
        let raw_display = raw_window_handle::RawDisplayHandle::Windows(
            raw_window_handle::WindowsDisplayHandle::new(),
        );

        let surface = unsafe {
            instance
                .create_surface_unsafe(wgpu::SurfaceTargetUnsafe::RawHandle {
                    raw_display_handle: raw_display,
                    raw_window_handle: raw_window,
                })
                .ok()?
        };

        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: Some(&surface),
            force_fallback_adapter: false,
        }))?;

        let info = adapter.get_info();
        println!("GPU Ativa         : {} ({:?})", info.name, info.backend);

        let (device, queue) = pollster::block_on(adapter.request_device(
            &wgpu::DeviceDescriptor {
                label: Some("PEnginePs1 Device"),
                required_features: wgpu::Features::empty(),
                required_limits: wgpu::Limits::downlevel_defaults().using_resolution(adapter.limits()),
                memory_hints: wgpu::MemoryHints::Performance,
            },
            None,
        ))
        .ok()?;

        let caps = surface.get_capabilities(&adapter);
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| !f.is_srgb())
            .unwrap_or(caps.formats[0]);

        let present_mode = if caps.present_modes.contains(&wgpu::PresentMode::Mailbox) {
            wgpu::PresentMode::Mailbox
        } else if caps.present_modes.contains(&wgpu::PresentMode::Immediate) {
            wgpu::PresentMode::Immediate
        } else {
            wgpu::PresentMode::AutoNoVsync
        };

        let surface_config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width,
            height,
            present_mode,
            alpha_mode: caps.alpha_modes[0],
            view_formats: vec![],
            desired_maximum_frame_latency: 2,
        };
        surface.configure(&device, &surface_config);

        // Textura VRAM nativa 1024x512 (R16Uint = upload direto de 1MB sem loop de conversão!)
        let vram_tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("PS1 VRAM R16Uint"),
            size: wgpu::Extent3d {
                width: VRAM_WIDTH as u32,
                height: VRAM_HEIGHT as u32,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::R16Uint,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let vram_view = vram_tex.create_view(&wgpu::TextureViewDescriptor::default());

        let max_scale = (device.limits().max_texture_dimension_2d / (VRAM_WIDTH as u32)).max(1);
        let internal_scale = (initial_res as u32).min(max_scale);
        let (rt_tex, rt_view) = create_internal_rt(&device, internal_scale);

        // Bind group layout para leitura da VRAM (usado no blit e no poly shader)
        let native_layer = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("Native pixels and draw order"),
            size: vram_tex.size(),
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::R32Uint,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let native_view = native_layer.create_view(&Default::default());
        let vram_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("VRAM BGL"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    multisampled: false,
                    view_dimension: wgpu::TextureViewDimension::D2,
                    sample_type: wgpu::TextureSampleType::Uint,
                },
                count: None,
            }, wgpu::BindGroupLayoutEntry {
                binding: 1,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    multisampled: false,
                    view_dimension: wgpu::TextureViewDimension::D2,
                    sample_type: wgpu::TextureSampleType::Uint,
                },
                count: None,
            }],
        });

        let blit_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("Blit BG"),
            layout: &vram_bgl,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&vram_view),
            }, wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::TextureView(&native_view),
            }],
        });

        let poly_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("Poly BG"),
            layout: &vram_bgl,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&vram_view),
            }, wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::TextureView(&native_view),
            }],
        });

        let blit_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("VRAM Blit Shader"),
            source: wgpu::ShaderSource::Wgsl(VRAM_BLIT_WGSL.into()),
        });
        let blit_pl_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("Blit Layout"),
            bind_group_layouts: &[&vram_bgl],
            push_constant_ranges: &[],
        });
        let blit_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("VRAM Blit Pipeline"),
            layout: Some(&blit_pl_layout),
            vertex: wgpu::VertexState {
                module: &blit_shader,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &blit_shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: wgpu::TextureFormat::Rgba8Unorm,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
            cache: None,
        });

        // Pipeline de polígonos 3D em alta resolução na GPU
        let poly_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("Poly Shader"),
            source: wgpu::ShaderSource::Wgsl(POLY_WGSL.into()),
        });
        let poly_pl_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("Poly Layout"),
            bind_group_layouts: &[&vram_bgl],
            push_constant_ranges: &[],
        });
        let vertex_attrs = wgpu::vertex_attr_array![
            0 => Float32x2, // pos
            1 => Float32x3, // color
            2 => Float32x2, // uv
            3 => Float32,   // inv_w
            4 => Uint32x2,  // page
            5 => Uint32x2,  // clut
            6 => Uint32,    // flags
            7 => Uint32x4,  // clip
        ];
        let poly_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("Poly Pipeline"),
            layout: Some(&poly_pl_layout),
            vertex: wgpu::VertexState {
                module: &poly_shader,
                entry_point: Some("vs_main"),
                buffers: &[wgpu::VertexBufferLayout {
                    array_stride: std::mem::size_of::<HwVertex>() as u64,
                    step_mode: wgpu::VertexStepMode::Vertex,
                    attributes: &vertex_attrs,
                }],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &poly_shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: wgpu::TextureFormat::Rgba8Unorm,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
            cache: None,
        });

        let vertex_cap = 16_384;
        let vertex_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("PS1 HW Vertex Buffer"),
            size: (vertex_cap * std::mem::size_of::<HwVertex>()) as u64,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        // Pipeline de apresentação final na tela (com filtros / scanlines / aspect ratio)
        let present_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("Present BGL"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        multisampled: false,
                        view_dimension: wgpu::TextureViewDimension::D2,
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        multisampled: false,
                        view_dimension: wgpu::TextureViewDimension::D2,
                        sample_type: wgpu::TextureSampleType::Uint,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });

        let linear_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("Linear Sampler"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            ..Default::default()
        });

        let uniform_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("Present Uniforms"),
            size: std::mem::size_of::<PresentUniforms>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let present_bind_group = create_present_bg(
            &device,
            &present_bgl,
            &rt_view,
            &vram_view,
            &linear_sampler,
            &uniform_buf,
        );

        let present_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("Present Shader"),
            source: wgpu::ShaderSource::Wgsl(PRESENT_WGSL.into()),
        });
        let present_pl_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("Present Layout"),
            bind_group_layouts: &[&present_bgl],
            push_constant_ranges: &[],
        });
        let present_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("Present Pipeline"),
            layout: Some(&present_pl_layout),
            vertex: wgpu::VertexState {
                module: &present_shader,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &present_shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
            cache: None,
        });

        Some(Self {
            parent_hwnd,
            child_hwnd,
            visible: false,
            device,
            queue,
            surface,
            surface_config,
            vram_tex,
            vram_view,
            internal_scale,
            rt_tex,
            rt_view,
            blit_pipeline,
            blit_bind_group,
            poly_pipeline,
            poly_bind_group,
            vertex_buf,
            vertex_cap,
            present_pipeline,
            present_bgl,
            present_bind_group,
            linear_sampler,
            uniform_buf,
            native_layer,
            frame_seed: 0.0,
        })
    }

    pub fn set_visible(&mut self, show: bool) {
        if self.visible == show {
            return;
        }
        self.visible = show;
        #[cfg(target_os = "windows")]
        unsafe {
            win_child::ShowWindow(
                self.child_hwnd,
                if show { win_child::SW_SHOW } else { win_child::SW_HIDE },
            );
        }
    }

    fn sync_size(&mut self) {
        #[cfg(target_os = "windows")]
        {
            let (w, h) = win_child::client_size(self.parent_hwnd);
            if w != self.surface_config.width || h != self.surface_config.height {
                unsafe {
                    win_child::MoveWindow(self.child_hwnd, 0, 0, w as i32, h as i32, 0);
                }
                self.surface_config.width = w;
                self.surface_config.height = h;
                self.surface.configure(&self.device, &self.surface_config);
            }
        }
    }

    fn ensure_internal_scale(&mut self, res: InternalResolution) {
        let max_scale = (self.device.limits().max_texture_dimension_2d / (VRAM_WIDTH as u32)).max(1);
        let target_scale = (res as u32).min(max_scale);
        if target_scale == self.internal_scale {
            return;
        }
        self.internal_scale = target_scale;
        let (rt_tex, rt_view) = create_internal_rt(&self.device, target_scale);
        self.rt_tex = rt_tex;
        self.rt_view = rt_view;
        self.present_bind_group = create_present_bg(
            &self.device,
            &self.present_bgl,
            &self.rt_view,
            &self.vram_view,
            &self.linear_sampler,
            &self.uniform_buf,
        );
    }

    /// Renderiza o frame atual diretamente na GPU em resolução 1x/2x/4x/6x e apresenta na tela.
    pub fn render_frame(&mut self, gpu: &mut Gpu, aspect: AspectMode) -> bool {
        self.set_visible(true);
        self.sync_size();
        let previous_scale = self.internal_scale;
        self.ensure_internal_scale(gpu.config.internal_res);
        if previous_scale != self.internal_scale {
            gpu.native_rows = 0..VRAM_HEIGHT;
            for (base, &pixel) in gpu.hw_base.iter_mut().zip(gpu.vram.iter()) {
                if *base == 0 {
                    *base = (1 << 16) | pixel as u32;
                }
            }
        }

        if gpu.display_depth_24 || !gpu.hw_vertices.is_empty() {
        // 1. Upload direto da VRAM 16-bit (1 MB) sem loop de conversão na CPU
        self.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &self.vram_tex,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            bytemuck::cast_slice(&gpu.vram[..]),
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some((VRAM_WIDTH * 2) as u32),
                rows_per_image: Some(VRAM_HEIGHT as u32),
            },
            wgpu::Extent3d {
                width: VRAM_WIDTH as u32,
                height: VRAM_HEIGHT as u32,
                depth_or_array_layers: 1,
            },
        );

        }
        // Retain all pages in the scaled texture, including frames without draws.
        if !gpu.native_rows.is_empty() || !gpu.hw_vertices.is_empty() {
        self.queue.write_texture(
            self.native_layer.as_image_copy(),
            bytemuck::cast_slice(&gpu.hw_base),
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some((VRAM_WIDTH * 4) as u32),
                rows_per_image: Some(VRAM_HEIGHT as u32),
            },
            self.native_layer.size(),
        );
        }
        let active_verts = &gpu.hw_vertices;
        let num_verts = active_verts.len();
        if num_verts > 0 {
            if num_verts > self.vertex_cap {
                self.vertex_cap = num_verts.next_power_of_two();
                self.vertex_buf = self.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("PS1 HW Vertex Buffer"),
                    size: (self.vertex_cap * std::mem::size_of::<HwVertex>()) as u64,
                    usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                });
            }
            self.queue.write_buffer(
                &self.vertex_buf,
                0,
                bytemuck::cast_slice(active_verts),
            );
        }

        // 3. Calcula área visível e aspect ratio (4:3 / 16:9)
        let hres_bits = (gpu.status >> 17) & 3;
        let hres_2 = (gpu.status >> 16) & 1;
        let disp_w = if hres_2 != 0 {
            368.0
        } else {
            match hres_bits {
                0 => 256.0,
                1 => 320.0,
                2 => 512.0,
                _ => 640.0,
            }
        };
        let disp_h = if (gpu.status & (1 << 19)) != 0 { 480.0 } else { 240.0 };

        let screen_rect = match aspect {
            AspectMode::Classic4x3 => {
                let win_aspect = self.surface_config.width as f32 / self.surface_config.height.max(1) as f32;
                let target = 4.0 / 3.0;
                if win_aspect > target {
                    let frac_w = target / win_aspect;
                    let pad = (1.0 - frac_w) * 0.5;
                    [pad, 0.0, 1.0 - pad, 1.0]
                } else {
                    let frac_h = win_aspect / target;
                    let pad = (1.0 - frac_h) * 0.5;
                    [0.0, pad, 1.0, 1.0 - pad]
                }
            }
            AspectMode::WidescreenHack | AspectMode::WidescreenStretch => [0.0, 0.0, 1.0, 1.0],
        };

        let shader_mode = match gpu.config.shader {
            ShaderEffect::None => 0.0,
            ShaderEffect::Bilinear => 1.0,
            ShaderEffect::CrtScanlines => 2.0,
            ShaderEffect::BilinearCrt => 3.0,
            ShaderEffect::RfNoise => 4.0,
        };
        self.frame_seed = (self.frame_seed + 1.37) % 1000.0;

        let uniforms = PresentUniforms {
            disp_rect: [
                gpu.display_vram_x as f32,
                gpu.display_vram_y as f32,
                disp_w,
                disp_h,
            ],
            screen_rect,
            params: [
                shader_mode,
                if gpu.display_depth_24 { 1.0 } else { 0.0 },
                self.frame_seed,
                self.internal_scale as f32,
            ],
            extra: [
                gpu.config.aa_mode as f32,
                self.surface_config.width as f32 * (screen_rect[2] - screen_rect[0]),
                self.surface_config.height as f32 * (screen_rect[3] - screen_rect[1]),
                0.0,
            ],
        };
        self.queue.write_buffer(&self.uniform_buf, 0, bytemuck::bytes_of(&uniforms));

        // 4. Adquire framebuffer do swapchain
        let output = match self.surface.get_current_texture() {
            Ok(tex) => tex,
            Err(wgpu::SurfaceError::Lost | wgpu::SurfaceError::Outdated) => {
                self.surface.configure(&self.device, &self.surface_config);
                return false;
            }
            Err(_) => return false,
        };
        let view = output.texture.create_view(&wgpu::TextureViewDescriptor::default());

        let mut encoder = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("PS1 Frame Encoder"),
        });

        // Pass 1: Copia VRAM base para o RT de alta resolução e redesenha polígonos 3D em 1x/2x/4x/6x
        if !gpu.native_rows.is_empty() || num_verts != 0 {
            let mut rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("PS1 Internal RT Pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &self.rt_view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                occlusion_query_set: None,
                timestamp_writes: None,
            });

            if !gpu.native_rows.is_empty() {
                let scale = self.internal_scale;
                rpass.set_scissor_rect(0, gpu.native_rows.start as u32 * scale,
                    VRAM_WIDTH as u32 * scale, gpu.native_rows.len() as u32 * scale);
                rpass.set_pipeline(&self.blit_pipeline);
                rpass.set_bind_group(0, &self.blit_bind_group, &[]);
                rpass.draw(0..3, 0..1);
                rpass.set_scissor_rect(0, 0, self.rt_tex.width(), self.rt_tex.height());
            }
            if num_verts != 0 {
                    rpass.set_pipeline(&self.poly_pipeline);
                    rpass.set_bind_group(0, &self.poly_bind_group, &[]);
                    rpass.set_vertex_buffer(0, self.vertex_buf.slice(..));
                    rpass.draw(0..num_verts as u32, 0..1);
            }
        }

        // Pass 2: Apresenta direto na janela via GPU (com CRT/bilinear/RF e aspect ratio)
        {
            let mut rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("PS1 Present Pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                occlusion_query_set: None,
                timestamp_writes: None,
            });

            if !gpu.display_disabled {
                rpass.set_pipeline(&self.present_pipeline);
                rpass.set_bind_group(0, &self.present_bind_group, &[]);
                rpass.draw(0..3, 0..1);
            }
        }

        self.queue.submit(std::iter::once(encoder.finish()));
        gpu.hw_vertices.clear();
        if !gpu.native_rows.is_empty() {
            gpu.hw_base[gpu.native_rows.start * VRAM_WIDTH..gpu.native_rows.end * VRAM_WIDTH].fill(0);
            gpu.native_rows = VRAM_HEIGHT..0;
        }
        output.present();
        true
    }
}

#[cfg(target_os = "windows")]
impl Drop for HwRenderer {
    fn drop(&mut self) {
        if !self.child_hwnd.is_null() {
            unsafe {
                win_child::DestroyWindow(self.child_hwnd);
            }
            self.child_hwnd = null_mut();
        }
    }
}

fn create_internal_rt(device: &wgpu::Device, scale: u32) -> (wgpu::Texture, wgpu::TextureView) {
    let w = (VRAM_WIDTH as u32) * scale;
    let h = (VRAM_HEIGHT as u32) * scale;
    let tex = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("PS1 Internal High-Res RT"),
        size: wgpu::Extent3d {
            width: w,
            height: h,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
    });
    let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
    (tex, view)
}

fn create_present_bg(
    device: &wgpu::Device,
    bgl: &wgpu::BindGroupLayout,
    rt_view: &wgpu::TextureView,
    vram_view: &wgpu::TextureView,
    sampler: &wgpu::Sampler,
    uniform_buf: &wgpu::Buffer,
) -> wgpu::BindGroup {
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("Present BG"),
        layout: bgl,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(rt_view),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::TextureView(vram_view),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: wgpu::BindingResource::Sampler(sampler),
            },
            wgpu::BindGroupEntry {
                binding: 3,
                resource: uniform_buf.as_entire_binding(),
            },
        ],
    })
}
