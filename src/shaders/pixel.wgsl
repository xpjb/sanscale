// Pixel shader: per-pixel analytic coverage by integrating curves in
// horizontal and vertical bands. Lengyel 2017, "Slug".

struct Params {
    matrix: mat4x4f,
    // x = stem_darken / contrast strength
    // y = filter_sharpness (1.0 = exact 1px box)
    // z = gamma_mode (0.0 = linear, 1.0 = legacy cov^2, 2.0 = polarity-aware DirectWrite gamma, 3.0 = exact sRGB-space blend match)
    // w = kernel_mode (0 = 1-tap Slug +, 1 = exact 2x2 quadrants, 2 = 4-row H-integral, 3 = exact 4x4 2D area)
    quality: vec4f,
}

@group(0) @binding(0) var<uniform> params: Params;
@group(1) @binding(0) var curve_texture: texture_2d<f32>;
@group(1) @binding(1) var band_texture: texture_2d<u32>;

fn calc_root_code(y1: f32, y2: f32, y3: f32) -> u32 {
    let i1 = (bitcast<u32>(y1) >> 31u);
    let i2 = (bitcast<u32>(y2) >> 30u);
    let i3 = (bitcast<u32>(y3) >> 29u);
    var shift = (i2 & 2u) | (i1 & ~2u);
    shift = (i3 & 4u) | (shift & ~4u);
    return (0x2E74u >> shift) & 0x0101u;
}

fn solve_horiz_poly(p12: vec4f, p3: vec2f) -> vec2f {
    let a = p12.xy - p12.zw * 2.0 + p3;
    let b = p12.xy - p12.zw;
    let ra = 1.0 / a.y;
    let rb = 0.5 / b.y;
    let d = sqrt(max(b.y * b.y - a.y * p12.y, 0.0));
    var t1 = (b.y - d) * ra;
    var t2 = (b.y + d) * ra;
    if abs(a.y) < 1.0 / 65536.0 {
        t1 = p12.y * rb;
        t2 = p12.y * rb;
    }
    return vec2f(
        (a.x * t1 - b.x * 2.0) * t1 + p12.x,
        (a.x * t2 - b.x * 2.0) * t2 + p12.x,
    );
}

fn solve_vert_poly(p12: vec4f, p3: vec2f) -> vec2f {
    let a = p12.xy - p12.zw * 2.0 + p3;
    let b = p12.xy - p12.zw;
    let ra = 1.0 / a.x;
    let rb = 0.5 / b.x;
    let d = sqrt(max(b.x * b.x - a.x * p12.x, 0.0));
    var t1 = (b.x - d) * ra;
    var t2 = (b.x + d) * ra;
    if abs(a.x) < 1.0 / 65536.0 {
        t1 = p12.x * rb;
        t2 = p12.x * rb;
    }
    return vec2f(
        (a.y * t1 - b.y * 2.0) * t1 + p12.y,
        (a.y * t2 - b.y * 2.0) * t2 + p12.y,
    );
}

fn calc_band_loc(glyph_loc: vec2i, offset: u32) -> vec2i {
    let total = u32(glyph_loc.x) + offset;
    let col = i32(total % 4096u);
    let row_delta = i32(total / 4096u);
    return vec2i(col, glyph_loc.y + row_delta);
}

fn fetch_curve(curve_tex: texture_2d<f32>, loc: vec2i, off: i32) -> vec4f {
    let total = loc.x + off;
    let col = total & 4095;
    let row_delta = total >> 12;
    return textureLoad(curve_tex, vec2i(col, loc.y + row_delta), 0);
}

fn calc_coverage(xcov: f32, ycov: f32, xwgt: f32, ywgt: f32) -> f32 {
    let coverage = max(
        abs(xcov * xwgt + ycov * ywgt) / max(xwgt + ywgt, 1.0 / 65536.0),
        min(abs(xcov), abs(ycov)),
    );
    return clamp(coverage, 0.0, 1.0);
}

fn slug_sample(
    render_coord: vec2f,
    pixels_per_em: vec2f,
    band_transform: vec4f,
    glyph_data: vec4i,
) -> f32 {
    var band_max = glyph_data.zw;
    band_max.y = band_max.y & 0x00FF;

    let band_index = clamp(
        vec2i(
            i32(render_coord.x * band_transform.x + band_transform.z),
            i32(render_coord.y * band_transform.y + band_transform.w),
        ),
        vec2i(0, 0),
        band_max,
    );
    let glyph_loc = glyph_data.xy;

    var xcov = 0.0;
    var xwgt = 0.0;
    let hband_data = textureLoad(band_texture, vec2i(glyph_loc.x + band_index.y, glyph_loc.y), 0).xy;
    let hband_loc = calc_band_loc(glyph_loc, hband_data.y);

    for (var i: i32 = 0; i < i32(hband_data.x); i = i + 1) {
        let curve_loc_v = textureLoad(band_texture, vec2i(hband_loc.x + i, hband_loc.y), 0);
        let curve_loc = vec2i(i32(curve_loc_v.x), i32(curve_loc_v.y));
        let t0 = fetch_curve(curve_texture, curve_loc, 0);
        let t1 = fetch_curve(curve_texture, curve_loc, 1).xy;
        let p1 = t0.xy - render_coord;
        let p2 = t0.zw - render_coord;
        let p3 = t1 - render_coord;
        let p12 = vec4f(p1.x, p1.y, p2.x, p2.y);
        if max(max(p12.x, p12.z), p3.x) * pixels_per_em.x < -0.5 { break; }
        let code = calc_root_code(p12.y, p12.w, p3.y);
        if code != 0u {
            let r = solve_horiz_poly(p12, p3) * pixels_per_em.x;
            if (code & 1u) != 0u {
                xcov = xcov + clamp(r.x + 0.5, 0.0, 1.0);
                xwgt = max(xwgt, clamp(1.0 - abs(r.x) * 2.0, 0.0, 1.0));
            }
            if code > 1u {
                xcov = xcov - clamp(r.y + 0.5, 0.0, 1.0);
                xwgt = max(xwgt, clamp(1.0 - abs(r.y) * 2.0, 0.0, 1.0));
            }
        }
    }

    var ycov = 0.0;
    var ywgt = 0.0;
    let vband_data = textureLoad(
        band_texture,
        vec2i(glyph_loc.x + band_max.y + 1 + band_index.x, glyph_loc.y),
        0,
    ).xy;
    let vband_loc = calc_band_loc(glyph_loc, vband_data.y);

    for (var i: i32 = 0; i < i32(vband_data.x); i = i + 1) {
        let curve_loc_v = textureLoad(band_texture, vec2i(vband_loc.x + i, vband_loc.y), 0);
        let curve_loc = vec2i(i32(curve_loc_v.x), i32(curve_loc_v.y));
        let t0 = fetch_curve(curve_texture, curve_loc, 0);
        let t1 = fetch_curve(curve_texture, curve_loc, 1).xy;
        let p1 = t0.xy - render_coord;
        let p2 = t0.zw - render_coord;
        let p3 = t1 - render_coord;
        let p12 = vec4f(p1.x, p1.y, p2.x, p2.y);
        if max(max(p12.y, p12.w), p3.y) * pixels_per_em.y < -0.5 { break; }
        let code = calc_root_code(p12.x, p12.z, p3.x);
        if code != 0u {
            let r = solve_vert_poly(p12, p3) * pixels_per_em.y;
            if (code & 1u) != 0u {
                ycov = ycov - clamp(r.x + 0.5, 0.0, 1.0);
                ywgt = max(ywgt, clamp(1.0 - abs(r.x) * 2.0, 0.0, 1.0));
            }
            if code > 1u {
                ycov = ycov + clamp(r.y + 0.5, 0.0, 1.0);
                ywgt = max(ywgt, clamp(1.0 - abs(r.y) * 2.0, 0.0, 1.0));
            }
        }
    }

    return calc_coverage(xcov, ycov, xwgt, ywgt);
}

fn slug_horiz_cov(
    render_coord: vec2f,
    pixels_per_em_x: f32,
    band_transform: vec4f,
    glyph_data: vec4i,
) -> f32 {
    var band_max = glyph_data.zw;
    band_max.y = band_max.y & 0x00FF;
    let band_y = clamp(
        i32(render_coord.y * band_transform.y + band_transform.w),
        0,
        band_max.y,
    );
    let glyph_loc = glyph_data.xy;
    var xcov = 0.0;
    let hband_data = textureLoad(band_texture, vec2i(glyph_loc.x + band_y, glyph_loc.y), 0).xy;
    let hband_loc = calc_band_loc(glyph_loc, hband_data.y);
    for (var i: i32 = 0; i < i32(hband_data.x); i = i + 1) {
        let curve_loc_v = textureLoad(band_texture, vec2i(hband_loc.x + i, hband_loc.y), 0);
        let curve_loc = vec2i(i32(curve_loc_v.x), i32(curve_loc_v.y));
        let t0 = fetch_curve(curve_texture, curve_loc, 0);
        let t1 = fetch_curve(curve_texture, curve_loc, 1).xy;
        let p1 = t0.xy - render_coord;
        let p2 = t0.zw - render_coord;
        let p3 = t1 - render_coord;
        let p12 = vec4f(p1.x, p1.y, p2.x, p2.y);
        if max(max(p12.x, p12.z), p3.x) * pixels_per_em_x < -0.5 { break; }
        let code = calc_root_code(p12.y, p12.w, p3.y);
        if code != 0u {
            let r = solve_horiz_poly(p12, p3) * pixels_per_em_x;
            if (code & 1u) != 0u {
                xcov = xcov + clamp(r.x + 0.5, 0.0, 1.0);
            }
            if code > 1u {
                xcov = xcov - clamp(r.y + 0.5, 0.0, 1.0);
            }
        }
    }
    return clamp(abs(xcov), 0.0, 1.0);
}

struct FsIn {
    @builtin(position) position: vec4f,
    @location(0) color: vec4f,
    @location(1) texcoord: vec2f,
    @location(2) @interpolate(flat) banding: vec4f,
    @location(3) @interpolate(flat) glyph: vec4i,
}

@fragment
fn main(input: FsIn) -> @location(0) vec4f {
    let ems_per_pixel = fwidth(input.texcoord);
    let pixels_per_em = 1.0 / max(ems_per_pixel, vec2f(1e-6, 1e-6));
    let smallness = clamp((28.0 - pixels_per_em.y) / 16.0, 0.0, 1.0);
    let sharpness = mix(1.0, max(params.quality.y, 1.0), smallness);
    let eff_ppm = pixels_per_em * sharpness;
    let kernel = i32(round(params.quality.w));

    var cov: f32;
    if kernel == 1 {
        // Exact non-overlapping 2x2 quadrants over [-0.5, +0.5]^2.
        let q_ppm = eff_ppm * 2.0;
        let s0 = slug_sample(input.texcoord + ems_per_pixel * vec2f(-0.25, -0.25), q_ppm, input.banding, input.glyph);
        let s1 = slug_sample(input.texcoord + ems_per_pixel * vec2f( 0.25, -0.25), q_ppm, input.banding, input.glyph);
        let s2 = slug_sample(input.texcoord + ems_per_pixel * vec2f(-0.25,  0.25), q_ppm, input.banding, input.glyph);
        let s3 = slug_sample(input.texcoord + ems_per_pixel * vec2f( 0.25,  0.25), q_ppm, input.banding, input.glyph);
        cov = (s0 + s1 + s2 + s3) * 0.25;
    } else if kernel == 2 {
        // 4-row analytic horizontal scanline integral over y in [-0.5, +0.5].
        let r0 = slug_horiz_cov(input.texcoord + vec2f(0.0, -0.375 * ems_per_pixel.y), eff_ppm.x, input.banding, input.glyph);
        let r1 = slug_horiz_cov(input.texcoord + vec2f(0.0, -0.125 * ems_per_pixel.y), eff_ppm.x, input.banding, input.glyph);
        let r2 = slug_horiz_cov(input.texcoord + vec2f(0.0,  0.125 * ems_per_pixel.y), eff_ppm.x, input.banding, input.glyph);
        let r3 = slug_horiz_cov(input.texcoord + vec2f(0.0,  0.375 * ems_per_pixel.y), eff_ppm.x, input.banding, input.glyph);
        cov = (r0 + r1 + r2 + r3) * 0.25;
    } else if kernel == 3 {
        // Exact 4x4 non-overlapping 2D pixel area (16 sub-squares over [-0.5, +0.5]^2).
        let q_ppm = eff_ppm * 4.0;
        var sum = 0.0;
        for (var j: i32 = 0; j < 4; j = j + 1) {
            let oy = (f32(j) - 1.5) * 0.25 * ems_per_pixel.y;
            for (var i: i32 = 0; i < 4; i = i + 1) {
                let ox = (f32(i) - 1.5) * 0.25 * ems_per_pixel.x;
                sum = sum + slug_sample(input.texcoord + vec2f(ox, oy), q_ppm, input.banding, input.glyph);
            }
        }
        cov = sum / 16.0;
    } else {
        cov = slug_sample(input.texcoord, eff_ppm, input.banding, input.glyph);
    }

    if params.quality.z >= 2.5 {
        // DirectWrite / sRGB perceptual gamma (~1.9): matches sRGB-space blending on
        // Rgba8UnormSrgb surfaces for both dark-on-light and light-on-dark UI themes.
        let fg_luma = dot(input.color.rgb, vec3f(0.2126, 0.7152, 0.0722));
        let is_dark_ink = clamp(1.0 - fg_luma * 2.5, 0.0, 1.0);
        let g = 1.9;
        let cov_dark = 1.0 - pow(max(1.0 - cov, 0.0), g);
        let cov_light = select(0.0, pow(cov, g), cov > 0.0);
        cov = mix(cov_light, cov_dark, is_dark_ink);
    } else if params.quality.z >= 1.5 {
        // DirectWrite gamma 1.8 with optional contrast boost (stem_darken).
        let fg_luma = dot(input.color.rgb, vec3f(0.2126, 0.7152, 0.0722));
        let is_dark_ink = clamp(1.0 - fg_luma * 2.5, 0.0, 1.0);
        let g = mix(1.0, 1.8, smallness);
        let cov_dark = 1.0 - pow(max(1.0 - cov, 0.0), g + params.quality.x * smallness);
        let cov_light = select(0.0, pow(cov, max(g - params.quality.x * smallness, 1.0)), cov > 0.0);
        cov = mix(cov_light, cov_dark, is_dark_ink);
    } else if params.quality.x > 0.0 && cov > 0.0 {
        cov = pow(cov, 1.0 / (1.0 + params.quality.x * smallness));
    }

    let a = input.color.a * cov;
    if params.quality.z >= 0.5 && params.quality.z < 1.5 {
        return input.color * cov;
    }
    return vec4f(input.color.rgb * a, a);
}
