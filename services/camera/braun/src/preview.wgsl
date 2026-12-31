// Vulkan compute preview ISP for braun: reads raw 10-bit Bayer frames
// (Qualcomm packed MIPI RAW10 or MediaTek unpacked 16-bit LE S*14 >> 4),
// applies lens shading, white balance, digital gain lift, clipped-light
// highlight rolloff, CCM + look, filmic tone LUT, rotation/mirror, and
// gathers AE/AWB statistics in a single pass.

struct Params {
    // [width, height, out_width, out_height]
    dims0: vec4<u32>,
    // [stride, first_x, first_y, step]
    dims1: vec4<u32>,
    // [cells_x, cells_y, rotation, flags]
    // flags: bit 0 = mirror, bit 1 = is_mtk, bit 2 = has_shading
    dims2: vec4<u32>,
    // Bayer cell offsets for [R, G1, G2, B]
    cell_dx: vec4<u32>,
    cell_dy: vec4<u32>,
    // [black, scale, clip, knee]
    levels: vec4<f32>,
    // [wb_r, wb_g, wb_b, digital]
    wb_dig: vec4<f32>,
    // 3x3 colour correction matrix (rows)
    ccm0: vec4<f32>,
    ccm1: vec4<f32>,
    ccm2: vec4<f32>,
    // 17x13 = 221 lens shading nodes [r, g, b, 0]
    shading: array<vec4<f32>, 221>,
    // 90 hue divisions: [hue shift degrees, sat scale, val scale, 0]
    huesat: array<vec4<f32>, 90>,
}

@group(0) @binding(0) var<storage, read> raw_words: array<u32>;
@group(0) @binding(1) var<storage, read_write> out_bgra: array<u32>;
// stats layout (1028 u32s):
//   [0..256]: 256-bin highlight histogram
//   [256..1024]: 16x12 zones, 4 u32s each: [r_q16, g_q16, b_q16, count]
//   [1024]: total luminance scaled by 512
@group(0) @binding(2) var<storage, read_write> stats: array<atomic<u32>>;
@group(0) @binding(3) var<storage, read> tone_lut: array<u32>;
@group(0) @binding(4) var<uniform> params: Params;
// Full DNG ProfileHueSatMap (90 hue x 80 sat x 2 val cells, val -> sat -> hue).
@group(0) @binding(5) var<storage, read> huesat3d: array<vec4<f32>>;

// 16x16 transpose tile (+1 padding column avoids bank conflicts).
var<workgroup> tile: array<u32, 272>;

const ZONES_X: u32 = 16u;
const ZONES_Y: u32 = 12u;
const SHADING_COLS: u32 = 17u;
const SHADING_ROWS: u32 = 13u;
const CLIP_RAMP: f32 = 120.0;
const NEUTRAL_FROM: f32 = 0.2;
const NEUTRAL_TO: f32 = 0.4;
const TONE_RANGE: f32 = 4.0;
const TONE_BIT_BASE: u32 = 0x39000000u;
const TONE_BIT_SHIFT: u32 = 16u;

fn read_byte(off: u32) -> u32 {
    return (raw_words[off >> 2u] >> ((off & 3u) * 8u)) & 0xffu;
}

fn read_sample_qcom(row_off: u32, x: u32) -> f32 {
    let group = row_off + (x >> 2u) * 5u;
    let sub = x & 3u;
    let hi = read_byte(group + sub);
    let lo = (read_byte(group + 4u) >> (sub * 2u)) & 3u;
    return f32((hi << 2u) | lo);
}

fn pick4(p00: f32, p10: f32, p01: f32, p11: f32, dx: u32, dy: u32) -> f32 {
    let top = select(p00, p10, dx != 0u);
    let bot = select(p01, p11, dx != 0u);
    return select(top, bot, dy != 0u);
}

// Quad Bayer helpers: one sample per 2x2 block, laid out as a standard Bayer
// grid of blocks (R, two greens, B in the same positions as params.cell_*).
fn raw_block(stride: u32, is_mtk: bool, bx: u32, by: u32) -> vec2<f32> {
    let left = bx * 2u;
    let top = by * 2u;
    let row0 = top * stride;
    let row1 = (top + 1u) * stride;
    var p00: f32;
    var p10: f32;
    var p01: f32;
    var p11: f32;
    if is_mtk {
        let w0 = raw_words[(row0 + left * 2u) >> 2u];
        let w1 = raw_words[(row1 + left * 2u) >> 2u];
        p00 = f32(min((w0 & 0xffffu) >> 4u, 1023u));
        p10 = f32(min((w0 >> 20u), 1023u));
        p01 = f32(min((w1 & 0xffffu) >> 4u, 1023u));
        p11 = f32(min((w1 >> 20u), 1023u));
    } else {
        p00 = read_sample_qcom(row0, left);
        p10 = read_sample_qcom(row0, left + 1u);
        p01 = read_sample_qcom(row1, left);
        p11 = read_sample_qcom(row1, left + 1u);
    }
    let mean = (p00 + p10 + p01 + p11) * 0.25;
    return vec2<f32>(mean, max(max(p00, p10), max(p01, p11)));
}

fn block_channel(bx: u32, by: u32) -> u32 {
    let px = bx & 1u;
    let py = by & 1u;
    if px == params.cell_dx.x && py == params.cell_dy.x {
        return 0u;
    }
    if px == params.cell_dx.w && py == params.cell_dy.w {
        return 2u;
    }
    return 1u;
}

fn block_mean_clamped(stride: u32, is_mtk: bool, cells_x: u32, cells_y: u32, bx: i32, by: i32) -> f32 {
    let cx = u32(clamp(bx, 0, i32(cells_x) - 1));
    let cy = u32(clamp(by, 0, i32(cells_y) - 1));
    return raw_block(stride, is_mtk, cx, cy).x;
}

// Returns [r, g, b, brightest raw sample in the block].
fn quad_sample(stride: u32, is_mtk: bool, cells_x: u32, cells_y: u32, bx: u32, by: u32) -> vec4<f32> {
    let own = raw_block(stride, is_mtk, bx, by);
    let c = block_channel(bx, by);
    let x = i32(bx);
    let y = i32(by);
    let left = block_mean_clamped(stride, is_mtk, cells_x, cells_y, x - 1, y);
    let right = block_mean_clamped(stride, is_mtk, cells_x, cells_y, x + 1, y);
    let up = block_mean_clamped(stride, is_mtk, cells_x, cells_y, x, y - 1);
    let down = block_mean_clamped(stride, is_mtk, cells_x, cells_y, x, y + 1);
    let ul = block_mean_clamped(stride, is_mtk, cells_x, cells_y, x - 1, y - 1);
    let ur = block_mean_clamped(stride, is_mtk, cells_x, cells_y, x + 1, y - 1);
    let dl = block_mean_clamped(stride, is_mtk, cells_x, cells_y, x - 1, y + 1);
    let dr = block_mean_clamped(stride, is_mtk, cells_x, cells_y, x + 1, y + 1);
    let centre = own.x;
    var r = centre;
    var g = centre;
    var b = centre;
    if c == 0u {
        g = (left + right + up + down) * 0.25;
        b = (ul + ur + dl + dr) * 0.25;
    } else if c == 2u {
        g = (left + right + up + down) * 0.25;
        r = (ul + ur + dl + dr) * 0.25;
    } else if block_channel(bx + 1u, by) == 0u {
        r = (left + right) * 0.5;
        b = (up + down) * 0.5;
    } else {
        b = (left + right) * 0.5;
        r = (up + down) * 0.5;
    }
    return vec4<f32>(r, g, b, own.y);
}

fn shading_at(cell_x: u32, cell_y: u32, cells_x: u32, cells_y: u32) -> vec3<f32> {
    let u = (f32(cell_x) + 0.5) / f32(cells_x) * f32(SHADING_COLS - 1u);
    let v = (f32(cell_y) + 0.5) / f32(cells_y) * f32(SHADING_ROWS - 1u);
    let lx = min(u32(u), SHADING_COLS - 2u);
    let ty = min(u32(v), SHADING_ROWS - 2u);
    let fx = u - f32(lx);
    let fy = v - f32(ty);
    let i00 = ty * SHADING_COLS + lx;
    let i10 = i00 + 1u;
    let i01 = i00 + SHADING_COLS;
    let i11 = i01 + 1u;
    let top = mix(params.shading[i00].xyz, params.shading[i10].xyz, fx);
    let bot = mix(params.shading[i01].xyz, params.shading[i11].xyz, fx);
    return mix(top, bot, fy);
}

fn lift_rgb(v: vec3<f32>, digital: f32) -> vec3<f32> {
    return v * digital / (vec3<f32>(1.0) + (digital - 1.0) * max(v, vec3<f32>(0.0)));
}

fn rgb_to_hsv(rgb: vec3<f32>) -> vec3<f32> {
    let maxv = max(max(rgb.x, rgb.y), rgb.z);
    let minv = min(min(rgb.x, rgb.y), rgb.z);
    let d = maxv - minv;
    var h = 0.0;
    if d > 1e-9 {
        if maxv == rgb.x {
            h = (rgb.y - rgb.z) / d;
        } else if maxv == rgb.y {
            h = (rgb.z - rgb.x) / d + 2.0;
        } else {
            h = (rgb.x - rgb.y) / d + 4.0;
        }
        h = h / 6.0;
        h = fract(h);
    }
    let s = select(0.0, d / maxv, maxv > 1e-9);
    return vec3<f32>(h, s, maxv);
}

fn hsv_to_rgb(hsv: vec3<f32>) -> vec3<f32> {
    let h6 = fract(hsv.x) * 6.0;
    let c = hsv.z * hsv.y;
    let x = c * (1.0 - abs((h6 - 2.0 * floor(h6 / 2.0)) - 1.0));
    var rgb = vec3<f32>(c, 0.0, 0.0);
    if h6 < 1.0 {
        rgb = vec3<f32>(c, x, 0.0);
    } else if h6 < 2.0 {
        rgb = vec3<f32>(x, c, 0.0);
    } else if h6 < 3.0 {
        rgb = vec3<f32>(0.0, c, x);
    } else if h6 < 4.0 {
        rgb = vec3<f32>(0.0, x, c);
    } else if h6 < 5.0 {
        rgb = vec3<f32>(x, 0.0, c);
    }
    let m = hsv.z - c;
    return rgb + vec3<f32>(m);
}

fn huesat3d_cell(h: u32, s: u32, v: u32) -> vec3<f32> {
    return huesat3d[(v * 80u + s) * 90u + h].xyz;
}

fn apply_huesat(rgb: vec3<f32>) -> vec3<f32> {
    let hsv = rgb_to_hsv(rgb);
    if hsv.y <= 1e-6 || hsv.z <= 1e-9 {
        return rgb;
    }
    let flags = params.dims2.w;
    var d: vec3<f32>;
    if (flags & 32u) != 0u {
        let hpos = hsv.x * 90.0;
        let h0 = u32(hpos) % 90u;
        let h1 = (h0 + 1u) % 90u;
        let fh = fract(hpos);
        let spos = clamp(hsv.y, 0.0, 1.0) * 79.0;
        let s0 = min(u32(spos), 79u);
        let s1 = min(s0 + 1u, 79u);
        let fs = select(spos - floor(spos), 0.0, s0 == s1);
        let fv = clamp(hsv.z, 0.0, 1.0);
        let a = mix(huesat3d_cell(h0, s0, 0u), huesat3d_cell(h1, s0, 0u), fh);
        let b = mix(huesat3d_cell(h0, s1, 0u), huesat3d_cell(h1, s1, 0u), fh);
        let c = mix(huesat3d_cell(h0, s0, 1u), huesat3d_cell(h1, s0, 1u), fh);
        let e = mix(huesat3d_cell(h0, s1, 1u), huesat3d_cell(h1, s1, 1u), fh);
        d = mix(mix(a, b, fs), mix(c, e, fs), fv);
    } else {
        let pos = hsv.x * 90.0;
        let i0 = u32(pos) % 90u;
        let i1 = (i0 + 1u) % 90u;
        let f = fract(pos);
        d = mix(params.huesat[i0], params.huesat[i1], f).xyz;
    }
    return hsv_to_rgb(vec3<f32>(hsv.x + d.x / 360.0, max(hsv.y * d.y, 0.0), max(hsv.z * d.z, 0.0)));
}

fn tone_lookup(v: f32) -> u32 {
    if !(v > 0.0) {
        return tone_lut[0u];
    }
    let bits = bitcast<u32>(min(v, TONE_RANGE));
    if bits <= TONE_BIT_BASE {
        return tone_lut[0u];
    }
    let idx = min((bits - TONE_BIT_BASE) >> TONE_BIT_SHIFT, 1920u);
    return tone_lut[idx];
}

// Dispatched in input (x, y) 16x16 tiles so raw reads are always coalesced
// along sensor rows; 90/270-degree rotations transpose through shared memory
// so output BGRA writes are also contiguous cache lines.
@compute @workgroup_size(16, 16, 1)
fn main(
    @builtin(workgroup_id) wid: vec3<u32>,
    @builtin(local_invocation_id) lid: vec3<u32>,
) {
    let width = params.dims0.x;
    let height = params.dims0.y;
    let out_width = params.dims0.z;
    let rotation = params.dims2.z;
    let flags = params.dims2.w;
    let mirror = (flags & 1u) != 0u;
    let is_mtk = (flags & 2u) != 0u;
    let has_shading = (flags & 4u) != 0u;

    let x = wid.x * 16u + lid.x;
    let y = wid.y * 16u + lid.y;
    var pixel: u32 = 0xff000000u;

    if x < width && y < height {
        let stride = params.dims1.x;
        let first_x = params.dims1.y;
        let first_y = params.dims1.z;
        let step = params.dims1.w;
        let cells_x = params.dims2.x;
        let cells_y = params.dims2.y;

        let cell_x = first_x + x * step;
        let cell_y = first_y + y * step;

        let black = params.levels.x;
        let scale = params.levels.y;
        let clip = params.levels.z;
        let knee = params.levels.w;

        var shade = vec3<f32>(1.0);
        if has_shading {
            shade = shading_at(cell_x, cell_y, cells_x, cells_y);
        }

        var brightest: f32;
        var r: f32;
        var g: f32;
        var b: f32;
        var cr: bool;
        var cg: bool;
        var cb: bool;
        if (flags & 16u) != 0u {
            let q = quad_sample(stride, is_mtk, cells_x, cells_y, cell_x, cell_y);
            let own = block_channel(cell_x, cell_y);
            brightest = q.w;
            r = max(q.x - black, 0.0) * scale * shade.x;
            g = max(q.y - black, 0.0) * scale * shade.y;
            b = max(q.z - black, 0.0) * scale * shade.z;
            cr = own == 0u && brightest >= knee;
            cg = own == 1u && brightest >= knee;
            cb = own == 2u && brightest >= knee;
        } else {
            let left = cell_x * 2u;
            let top = cell_y * 2u;
            let row0 = top * stride;
            let row1 = (top + 1u) * stride;
            var r0: f32;
            var g1: f32;
            var g2: f32;
            var b0: f32;
            if is_mtk {
                let w0 = raw_words[(row0 + left * 2u) >> 2u];
                let w1 = raw_words[(row1 + left * 2u) >> 2u];
                let p00 = f32(min((w0 & 0xffffu) >> 4u, 1023u));
                let p10 = f32(min((w0 >> 20u), 1023u));
                let p01 = f32(min((w1 & 0xffffu) >> 4u, 1023u));
                let p11 = f32(min((w1 >> 20u), 1023u));
                r0 = pick4(p00, p10, p01, p11, params.cell_dx.x, params.cell_dy.x);
                g1 = pick4(p00, p10, p01, p11, params.cell_dx.y, params.cell_dy.y);
                g2 = pick4(p00, p10, p01, p11, params.cell_dx.z, params.cell_dy.z);
                b0 = pick4(p00, p10, p01, p11, params.cell_dx.w, params.cell_dy.w);
            } else {
                let r_row = select(row0, row1, params.cell_dy.x != 0u);
                let g1_row = select(row0, row1, params.cell_dy.y != 0u);
                let g2_row = select(row0, row1, params.cell_dy.z != 0u);
                let b_row = select(row0, row1, params.cell_dy.w != 0u);
                r0 = read_sample_qcom(r_row, left + params.cell_dx.x);
                g1 = read_sample_qcom(g1_row, left + params.cell_dx.y);
                g2 = read_sample_qcom(g2_row, left + params.cell_dx.z);
                b0 = read_sample_qcom(b_row, left + params.cell_dx.w);
            }
            brightest = max(max(r0, g1), max(g2, b0));
            r = max(r0 - black, 0.0) * scale * shade.x;
            g = max((g1 + g2) * 0.5 - black, 0.0) * scale * shade.y;
            b = max(b0 - black, 0.0) * scale * shade.z;
            cr = r0 >= knee;
            cg = g1 >= knee || g2 >= knee;
            cb = b0 >= knee;
        }

        let wb = params.wb_dig.xyz;
        let digital = params.wb_dig.w;
        var rgb = lift_rgb(vec3<f32>(r, g, b) * wb, digital);

        // Sample AE/AWB statistics on a 4x4 grid (~15k-32k cells per frame).
        if ((x & 3u) == 0u) && ((y & 3u) == 0u) {
            let luma = 0.2126 * rgb.x + 0.7152 * rgb.y + 0.0722 * rgb.z;
            atomicAdd(&stats[1024u], u32(clamp(luma, 0.0, TONE_RANGE) * 512.0 + 0.5));
            let hbin = min(u32(max(brightest - black, 0.0) * scale * 255.0), 255u);
            atomicAdd(&stats[hbin], 1u);
            if brightest < clip {
                let zx = x * ZONES_X / width;
                let zy = y * ZONES_Y / height;
                let base = 256u + (zy * ZONES_X + zx) * 4u;
                atomicAdd(&stats[base + 0u], u32(r * 65536.0 + 0.5));
                atomicAdd(&stats[base + 1u], u32(g * 65536.0 + 0.5));
                atomicAdd(&stats[base + 2u], u32(b * 65536.0 + 0.5));
                atomicAdd(&stats[base + 3u], 1u);
            }
        }

        if brightest > knee {
            let clipping = clamp((brightest - knee) / CLIP_RAMP, 0.0, 1.0);
            var held = 0.0;
            if !cr { held = max(held, rgb.x); }
            if !cg { held = max(held, rgb.y); }
            if !cb { held = max(held, rgb.z); }
            if cr { rgb.x = max(rgb.x, held); }
            if cg { rgb.y = max(rgb.y, held); }
            if cb { rgb.z = max(rgb.z, held); }
            let strongest = max(max(rgb.x, rgb.y), rgb.z);
            let weakest = min(min(rgb.x, rgb.y), rgb.z);
            let grey = clamp((weakest / max(strongest, 1e-6) - NEUTRAL_FROM) / (NEUTRAL_TO - NEUTRAL_FROM), 0.0, 1.0);
            let white = clipping * grey * grey * (3.0 - 2.0 * grey);
            rgb = rgb + (vec3<f32>(TONE_RANGE) - rgb) * white;
        }

        var linear = vec3<f32>(dot(params.ccm0.xyz, rgb), dot(params.ccm1.xyz, rgb), dot(params.ccm2.xyz, rgb));
        if (flags & 40u) != 0u {
            linear = apply_huesat(linear);
        }
        let red = tone_lookup(linear.x);
        let green = tone_lookup(linear.y);
        let blue = tone_lookup(linear.z);

        pixel = (0xffu << 24u) | (red << 16u) | (green << 8u) | blue;
    }

    if rotation == 90u || rotation == 270u {
        tile[lid.y * 17u + lid.x] = pixel;
        workgroupBarrier();
        let tx = wid.x * 16u + lid.y;
        let ty = wid.y * 16u + lid.x;
        if tx < width && ty < height {
            var ox = select(ty, height - 1u - ty, rotation == 90u);
            let oy = select(width - 1u - tx, tx, rotation == 90u);
            if mirror {
                ox = out_width - 1u - ox;
            }
            out_bgra[oy * out_width + ox] = tile[lid.x * 17u + lid.y];
        }
    } else if x < width && y < height {
        var ox = select(x, width - 1u - x, rotation == 180u);
        let oy = select(y, height - 1u - y, rotation == 180u);
        if mirror {
            ox = out_width - 1u - ox;
        }
        out_bgra[oy * out_width + ox] = pixel;
    }
}
