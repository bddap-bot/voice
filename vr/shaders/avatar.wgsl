struct Draw {
    outline: u32,
    eye: u32,
    // The joint whose space Unity draws the renderer in.
    root: u32,
}

struct Eye {
    view_projection: mat4x4<f32>,
    camera: vec3<f32>,
    focal: f32,
}

struct Frame {
    eyes: array<Eye, 2>,
    // The rotation, a quaternion, from the space the figure is placed in back to its model space.
    model: vec4<f32>,
    outline_scale: f32,
    seconds: f32,
}

@group(0) @binding(0) var base_texture: texture_2d<f32>;
@group(0) @binding(1) var shade_texture: texture_2d<f32>;
@group(0) @binding(2) var texture_sampler: sampler;
@group(0) @binding(3) var outline_width_texture: texture_2d<f32>;
@group(0) @binding(8) var matcap_textures: texture_2d_array<f32>;
@group(0) @binding(9) var cubes: texture_2d_array<f32>;
@group(0) @binding(10) var edge_sampler: sampler;

struct Vertex {
    @location(0) position: vec3<f32>,
    @location(1) normal: vec3<f32>,
    @location(2) uv: vec2<f32>,
    @location(3) joints: vec4<u32>,
    @location(4) weights: vec4<f32>,
    // vrm::Vertex::frame.
    @location(5) frame: u32,
}

struct Varying {
    @builtin(position) @invariant clip: vec4<f32>,
    @location(0) normal: vec3<f32>,
    @location(1) uv: vec2<f32>,
    // Zero where the mesh has none.
    @location(2) tangent: vec4<f32>,
    @location(3) world: vec3<f32>,
}

// Compiled with it, a shader's code of every feature its material does not draw folds away, and with it the registers it
// would hold, which bound how many pixels the GPU shades at once.
override outline_kind: u32;
override base_textured: bool;
override shade_textured: bool;

fn tangent_of(packed: u32) -> vec4<f32> {
    if (packed & 1u) == 0u { return vec4<f32>(0.0); }
    let oct = vec2<f32>(f32((packed >> 2u) & 0xfffu), f32((packed >> 14u) & 0xfffu)) / 2047.5 - 1.0;
    var t = vec3<f32>(oct, 1.0 - abs(oct.x) - abs(oct.y));
    let under = max(-t.z, 0.0);
    t.x -= select(-under, under, t.x >= 0.0);
    t.y -= select(-under, under, t.y >= 0.0);
    return vec4<f32>(normalize(t), select(1.0, -1.0, (packed & 2u) != 0u));
}

const NOWHERE = 0x7fc00000u;

@vertex
fn vertex(input: Vertex) -> Varying {
    let skin = joint(input.joints.x) * input.weights.x + joint(input.joints.y) * input.weights.y + joint(input.joints.z) * input.weights.z + joint(input.joints.w) * input.weights.w;
    var position = (skin * vec4<f32>(input.position, 1.0)).xyz;
    let normal = normalize((skin * vec4<f32>(input.normal, 0.0)).xyz);
    let material = &drawn_material;
    var out: Varying;
    if draw.outline != 0u {
        let sampled = textureSampleLevel(outline_width_texture, texture_sampler, input.uv, 0.0);
        var width = (*material).outline_width * select(sampled.g, sampled.a, (*material).outline_layered > 0.5);
        if (*material).outline_screen > 0.5 {
            // A share of the view's height, which clip space holds as two.
            width *= 2.0 * (frame.eyes[drawn_eye()].view_projection * vec4<f32>(position, 1.0)).w / abs(frame.eyes[drawn_eye()].focal);
        } else {
            let hull = drawn_look.hull;
            let far = distance(frame.eyes[drawn_eye()].camera, position) / frame.outline_scale;
            width *= frame.outline_scale * mix(1.0, min(far, hull.reach), hull.fixed);
        }
        position += normal * width;
    }
    out.clip = frame.eyes[drawn_eye()].view_projection * vec4<f32>(position, 1.0);
    if draw.outline != 0u {
        // The hull sits a hair behind the surface it outlines.
        out.clip.z += 1e-6 * out.clip.w;
        // A layer's zero-width vertex drops its triangles, as lilToon deletes them, so no back face shows there.
        if (*material).outline_layered > 0.5 && ((*material).outline_width == 0.0 || textureSampleLevel(outline_width_texture, texture_sampler, input.uv, 0.0).a == 0.0) {
            out.clip = vec4<f32>(bitcast<f32>(NOWHERE));
        }
    }
    // The vertex's UV tile plus one, zero for none.
    let tile = input.frame >> 26u;
    if tile != 0u && ((drawn_look.dropped >> (tile - 1u)) & 1u) != 0u {
        out.clip = vec4<f32>(bitcast<f32>(NOWHERE));
    }
    out.normal = normal;
    out.uv = input.uv;
    out.tangent = vec4<f32>(0.0);
    if normal_mapped {
        let tangent = tangent_of(input.frame);
        out.tangent = vec4<f32>((skin * vec4<f32>(tangent.xyz, 0.0)).xyz, tangent.w);
    }
    out.world = position;
    return out;
}

// Where a texture of tiling and offset `st`, which act on Unity's V running up from the bottom, is read at `uv`.
fn placed(uv: vec2<f32>, st: vec4<f32>) -> vec2<f32> {
    return vec2<f32>(uv.x * st.x + st.z, 1.0 - ((1.0 - uv.y) * st.y + st.w));
}

fn panned(uv: vec2<f32>, st: vec4<f32>, by: vec2<f32>) -> vec2<f32> {
    return placed(uv, st + vec4<f32>(0.0, 0.0, by));
}

// Unity's _Time.x.
fn clock() -> f32 {
    return frame.seconds / 20.0;
}

// How far `normal` turns from shade to light towards `direction`.
fn toon(normal: vec3<f32>, direction: vec3<f32>) -> f32 {
    let material = &drawn_material;
    return saturate((dot(normal, direction) + (*material).toon_from) * (*material).toon_by);
}

// lilToon's toon step of `v` across `border`, `blur` wide and widened by `width` (v's screen derivative) so it never
// aliases; `reach` lowers its low end alone. The floor keeps an unblurred step on a flat surface from dividing by zero.
fn band(v: f32, width: f32, border: f32, blur: f32, reach: f32) -> f32 {
    let low = saturate(border - 0.5 * blur - reach);
    let high = saturate(border + 0.5 * blur);
    return saturate((v - low) / max(saturate(high - low + width), 1e-4));
}

// lilToon's Fresnel band: `turned`, how far the surface turns from the view, and `turned_width`, how far that moves
// across a pixel, raised to `power` and stepped across `border`, `blur` wide.
fn fresnel_band(turned: f32, turned_width: f32, power: f32, border: f32, blur: f32) -> f32 {
    return band(pow(turned, power), power * pow(turned, power - 1.0) * turned_width, border, blur, 0.0);
}

// The whole colour of a hue, a turn being one.
fn pure(hue: f32) -> vec3<f32> {
    return clamp(abs(fract(vec3<f32>(hue) + vec3<f32>(0.0, 2.0 / 3.0, 1.0 / 3.0)) * 6.0 - 3.0) - 1.0, vec3<f32>(0.0), vec3<f32>(1.0));
}

fn hue(color: vec3<f32>, settings: Hue) -> vec3<f32> {
    let shift = settings.shift + settings.speed * clock();
    if settings.space > 1.5 {
        let axis = vec3<f32>(0.57735026919);
        let sine = sin(shift);
        let cosine = cos(shift);
        return color * cosine + cross(axis, color) * sine + axis * dot(axis, color) * (1.0 - cosine);
    }
    if settings.space > 0.5 {
        let high = max(color.r, max(color.g, color.b));
        let low = min(color.r, min(color.g, color.b));
        let delta = high - low;
        if delta < 1e-7 { return color; }
        var angle = (color.g - color.b) / delta;
        if high == color.g { angle = (color.b - color.r) / delta + 2.0; }
        else if high == color.b { angle = (color.r - color.g) / delta + 4.0; }
        angle = fract(angle / 6.0 * settings.select + shift);
        return vec3<f32>(low) + pure(angle) * delta;
    }
    let lms = pow(max(vec3<f32>(
        dot(color, vec3<f32>(0.4122214708, 0.5363325363, 0.0514459929)),
        dot(color, vec3<f32>(0.2119034982, 0.6806995451, 0.1073969566)),
        dot(color, vec3<f32>(0.0883024619, 0.2817188376, 0.6299787005))), vec3<f32>(0.0)), vec3<f32>(1.0 / 3.0));
    let light = dot(lms, vec3<f32>(0.2104542553, 0.7936177850, -0.0040720468));
    var ab = vec2<f32>(dot(lms, vec3<f32>(1.9779984951, -2.4285922050, 0.4505937099)), dot(lms, vec3<f32>(0.0259040371, 0.7827717662, -0.8086757660)));
    if settings.select < 0.5 { ab = vec2<f32>(length(ab), 0.0); }
    let angle = shift * 6.28318530718;
    ab = vec2<f32>(cos(angle) * ab.x - sin(angle) * ab.y, sin(angle) * ab.x + cos(angle) * ab.y);
    let roots = vec3<f32>(light + 0.3963377774 * ab.x + 0.2158037573 * ab.y, light - 0.1055613458 * ab.x - 0.0638541728 * ab.y, light - 0.0894841775 * ab.x - 1.2914855480 * ab.y);
    let cubes = roots * roots * roots;
    return max(vec3<f32>(dot(cubes, vec3<f32>(4.0767416621, -3.3077115913, 0.2309699292)), dot(cubes, vec3<f32>(-1.2684380046, 2.6097574011, -0.3413193965)), dot(cubes, vec3<f32>(-0.0041960863, -0.7034186147, 1.7076147010))), vec3<f32>(0.0));
}

// `color` with its HSV saturation scaled by `scale` and clamped to 1, its hue and value kept, as lilToon's tone
// correction scales it.
fn scale_saturation(color: vec3<f32>, scale: f32) -> vec3<f32> {
    let high = max(color.r, max(color.g, color.b));
    let saturation = 1.0 - min(color.r, min(color.g, color.b)) / max(high, 1e-7);
    if saturation < 1e-7 { return color; }
    return vec3<f32>(high) - (vec3<f32>(high) - color) * (clamp(saturation * scale, 0.0, 1.0) / saturation);
}

// Unity's UnpackScaleNormal: x and y scaled, z rebuilt.
fn unpacked(texel: vec4<f32>, scale: f32) -> vec3<f32> {
    let xy = (texel.xy * 2.0 - 1.0) * scale;
    return vec3<f32>(xy, sqrt(1.0 - saturate(dot(xy, xy))));
}

// The colour adjustments in Poiyomi's order, each under its channel of the mask: hue (red), gamma (alpha), saturation
// (blue) and brightness (green); lilToon scales the saturation with the hue.
fn adjusted(color: vec3<f32>, mask: vec4<f32>) -> vec3<f32> {
    let l = &drawn_look;
    var result = color;
    if (*l).hued == 1u { result = mix(color, hue(color, (*l).hue), mask.r); }
    if (*l).hued == 2u {
        var offset = (*l).hue;
        offset.shift = fract(offset.shift + offset.speed * clock() - (1.0 - mask.r));
        offset.speed = 0.0;
        result = hue(color, offset);
    }
    if (*l).saturation != 1.0 { result = mix(result, scale_saturation(result, (*l).saturation), mask.r); }
    if (*l).gamma != 1.0 { result = mix(result, pow(abs(result), vec3<f32>((*l).gamma)), mask.a); }
    result = mix(result, vec3<f32>(dot(result, vec3<f32>(0.3, 0.59, 0.11))), (*l).greyed * mask.b);
    return clamp(mix(result, result * ((*l).brightness + 1.0), mask.g), vec3<f32>(0.0), vec3<f32>(1.0));
}

// A slot its material never draws reads nothing, so its texture takes none of the few units a browser gives a shader.
fn decal_texel(slot: u32, uv: vec2<f32>, dx: vec2<f32>, dy: vec2<f32>) -> vec4<f32> {
    switch slot {
        case 0u: { if (decal_slots & 1u) != 0u { return textureSampleGrad(decal0_map, texture_sampler, uv, dx, dy); } }
        case 1u: { if (decal_slots & 2u) != 0u { return textureSampleGrad(decal1_map, texture_sampler, uv, dx, dy); } }
        case 2u: { if (decal_slots & 4u) != 0u { return textureSampleGrad(decal2_map, texture_sampler, uv, dx, dy); } }
        default: { if (decal_slots & 8u) != 0u { return textureSampleGrad(decal3_map, texture_sampler, uv, dx, dy); } }
    }
    return vec4<f32>(0.0);
}

// `laid` over `base` by a look::ColorBlend.
fn blended(base: vec3<f32>, laid: vec3<f32>, mode: u32) -> vec3<f32> {
    switch mode {
        case BLEND_DARKEN: { return min(base, laid); }
        case BLEND_MULTIPLY: { return base * laid; }
        case BLEND_LIGHTEN: { return max(base, laid); }
        case BLEND_SCREEN: { return base + laid - base * laid; }
        case BLEND_SUBTRACT: { return max(base - laid, vec3<f32>(0.0)); }
        case BLEND_ADD: { return base + laid; }
        case BLEND_OVERLAY: { return select(1.0 - 2.0 * (1.0 - base) * (1.0 - laid), 2.0 * base * laid, base < vec3<f32>(0.5)); }
        case BLEND_MIXED: { return base + base * laid; }
        default: { return laid; }
    }
}

// How a decal sets the alpha under it, by Poiyomi's _DecalOverrideAlpha.
fn cut(alpha: f32, by: f32, mode: u32) -> f32 {
    switch mode {
        case 1u: { return by; }
        case 2u: { return saturate(alpha * by); }
        case 3u: { return saturate(alpha + by); }
        case 4u: { return saturate(alpha - by); }
        case 5u: { return min(alpha, by); }
        case 6u: { return max(alpha, by); }
        default: { return alpha; }
    }
}

// A surface before its view and its light: its colour, alpha and the light its layers add.
struct Dressed {
    color: vec3<f32>,
    alpha: f32,
    glow: vec3<f32>,
}

fn lay_decal(slot: u32, dressed: ptr<function, Dressed>, uv: vec2<f32>, mask: f32, front: bool) {
    let d = &drawn_look.decals[slot];
    let cuts = (cutting_slots & (1u << slot)) != 0u && (*d).cuts != 0u;
    if (*d).on == 0u || (!cuts && (*d).alpha <= 0.0 && (*d).emission <= 0.0) { return; }
    var at = vec2<f32>(uv.x, 1.0 - uv.y);
    if (*d).symmetry == 1u { at.x = abs(at.x - 0.5) + 0.5; }
    if (*d).symmetry == 2u && at.x < 0.5 { at.x += 0.5; }
    let angle = (*d).angle + frame.seconds * (*d).spin;
    let from_centre = at - (*d).centre;
    let turned = vec2<f32>(from_centre.x * cos(angle) - from_centre.y * sin(angle), from_centre.x * sin(angle) + from_centre.y * cos(angle)) + (*d).centre;
    let own = (turned - (*d).place.xy) / (*d).place.zw;
    let read = vec2<f32>(own.x * (*d).st.x + (*d).st.z, 1.0 - (own.y * (*d).st.y + (*d).st.w));
    let seam = any(fwidth(own) > vec2<f32>(0.5));
    let texel = decal_texel(slot, read, select(dpdx(read), vec2<f32>(0.001), seam), select(dpdy(read), vec2<f32>(0.001), seam));
    var color = texel.rgb * (*d).color.rgb;
    if (*d).hued != 0u { color = hue(color, (*d).hue); }
    let inside = all(own >= vec2<f32>(0.0)) && all(own <= vec2<f32>(1.0));
    let shown = !((*d).faces == 1u && !front || (*d).faces == 2u && front);
    let cover = select(0.0, select(texel.a, 1.0, (*d).opaque != 0u) * (*d).color.a * mask, shown && (inside || (*d).tiled != 0u));
    let alpha = cover * saturate((*d).alpha);
    if cuts && shown {
        let within = (*d).tiled != 0u || inside || (*d).cut_bounds == 0u || (*d).cut_bounds == 2u;
        let share = select(1.0, mask, (*d).cut_bounds >= 2u);
        if within { (*dressed).alpha = mix((*dressed).alpha, cut((*dressed).alpha, alpha, (*d).cuts), share); }
    }
    (*dressed).color = mix((*dressed).color, blended((*dressed).color, color, (*d).blend), saturate(alpha * (*d).intensity));
    (*dressed).glow += color * cover * max((*d).emission, 0.0);
}

// The place of pixel `at` in an 8 by 8 Bayer matrix, from 1/64 to 1.
fn bayer(at: vec2<u32>) -> f32 {
    let x = at.x;
    let y = at.x ^ at.y;
    let rank = ((y & 1u) << 5u) | ((x & 1u) << 4u) | ((y & 2u) << 2u) | ((x & 2u) << 1u) | ((y & 4u) >> 1u) | ((x & 4u) >> 2u);
    return f32(rank + 1u) / 64.0;
}

// Poiyomi's basic dissolve: past its noise, `amount` turns the surface to its dissolved colour, through an edge.
fn dissolve(dressed: ptr<function, Dressed>, uv: vec2<f32>, mask: f32) {
    let d = &drawn_look.dissolve;
    let dissolved = themed((*d).color, (*d).color_theme);
    let rim = themed((*d).edge, (*d).edge_theme).rgb;
    let noise_texel = dissolve_noise_map_at(panned(uv, (*d).noise_st, (*d).noise_pan * clock())).r;
    let detail_texel = dissolve_detail_map_at(panned(uv, (*d).detail_st, (*d).detail_pan * clock())).r;
    let coarse = select(noise_texel, 1.0 - noise_texel, (*d).noise_inverted != 0u);
    let fine = select(detail_texel, 1.0 - detail_texel, (*d).detail_inverted != 0u);
    var amount = saturate((*d).amount);
    if (*d).continuous != 0.0 { amount = sin(clock() * (*d).continuous) * 0.5 + 0.5; }
    let at = mix(-(*d).width, 1.0, amount * mask);
    let detail = saturate((*d).detail);
    let grain = detail * (1.0 - smoothstep(0.99, 1.0, at)) * mix(1.0, smoothstep(0.0, mix(0.01, 0.1, detail), at), (*d).smoothing);
    let noise = saturate(saturate(coarse - fine * grain) * 0.998 + 0.001);
    let gone = f32(at >= noise);
    let near = saturate((at + (*d).width - noise) / max((*d).width, 1e-5)) * (1.0 - gone);
    let edge = smoothstep(0.0, max(1.0 - (*d).hardness, 1e-5), near) * f32((*d).width > 0.0);
    (*dressed).alpha = mix((*dressed).alpha, dissolved.a, gone);
    (*dressed).color = mix(mix((*dressed).color, dissolved.rgb, gone), rim, edge);
    (*dressed).glow += dissolved.rgb * (*d).emission * gone + rim * (*d).edge_emission * edge;
}

fn distorted(uv: vec2<f32>) -> vec2<f32> {
    let d = &drawn_look.distortion;
    let first = flow_map_at(panned(uv, (*d).st, (*d).pan * clock())).rg * 2.0 - 1.0;
    let second = flow_map_at(panned(uv, (*d).second_st, (*d).second_pan * clock())).ba * 2.0 - 1.0;
    let by = (first * (*d).strengths.x + second * (*d).strengths.y) * 0.5 * part_masks_map_at(uv).g;
    return uv + vec2<f32>(by.x, -by.y);
}

fn dress(input: Varying, front: bool, mask: vec4<f32>) -> Dressed {
    let material = &drawn_material;
    let l = &drawn_look;
    var main = (*material).base;
    if base_textured {
        var uv = input.uv;
        if distorts { uv = distorted(uv); }
        main *= textureSample(base_texture, texture_sampler, placed(uv, (*l).st));
    }
    var dressed = Dressed(main.rgb, main.a, vec3<f32>(0.0));
    if adjusts { dressed.color = adjusted(main.rgb, mask); }
    if alpha_reached && (*l).alpha_mask != 0u {
        let texel = masks_map_at(input.uv).b;
        var by = saturate(texel * (*l).alpha_mask_strength + select((*l).alpha_mask_value, -(*l).alpha_mask_value, (*l).alpha_mask_inverted != 0u));
        by = select(by, 1.0 - by, (*l).alpha_mask_inverted != 0u);
        dressed.alpha = cut(dressed.alpha, by, (*l).alpha_mask);
    }
    dressed.alpha = coverage(dressed.alpha, (*material).alpha_add);
    if dissolves { dissolve(&dressed, input.uv, rim_masks_map_at(input.uv).b); }
    if decal_slots != 0u {
        let masks = decal_masks_map_at(input.uv);
        for (var slot = 0u; slot < 4u; slot++) {
            if (decal_slots & (1u << slot)) == 0u { continue; }
            lay_decal(slot, &dressed, input.uv, masks[slot], front);
        }
    }
    if alpha_reached && (*l).forced_opaque != 0u { dressed.alpha = 1.0; }
    if alpha_reached && (*l).dithered != 0u {
        let threshold = bayer(vec2<u32>(input.clip.xy));
        dressed.alpha = saturate(dressed.alpha - (threshold - (*l).dither_bias) * (1.0 - dressed.alpha) * (*l).dither_gradient);
    }
    return dressed;
}

fn adjust_mask(uv: vec2<f32>) -> vec4<f32> {
    if !adjusts { return vec4<f32>(1.0); }
    return adjust_map_at(placed(uv, drawn_look.adjust_st));
}

// The mesh's tangent and bitangent, turned with its normal on a back face; zero where the mesh has none.
struct Tangents {
    along: vec3<f32>,
    across: vec3<f32>,
}

fn given(tangents: Tangents) -> bool {
    return any(tangents.along != vec3<f32>(0.0));
}

// The normal a tangent-space `bump` turns `normal` to.
fn turned_by(bump: vec3<f32>, tangents: Tangents, normal: vec3<f32>) -> vec3<f32> {
    if !given(tangents) { return normal; }
    return normalize(tangents.along * bump.x + tangents.across * bump.y + normal * bump.z);
}

fn matcap_normal_texel(slot: u32, uv: vec2<f32>) -> vec4<f32> {
    switch slot {
        case 0u: { if (matcap_normal_slots & 1u) != 0u { return matcap0_normal_map_at(uv); } }
        case 1u: { if (matcap_normal_slots & 2u) != 0u { return matcap1_normal_map_at(uv); } }
        case 2u: { if (matcap_normal_slots & 4u) != 0u { return matcap2_normal_map_at(uv); } }
        default: { if (matcap_normal_slots & 8u) != 0u { return matcap3_normal_map_at(uv); } }
    }
    return vec4<f32>(0.5, 0.5, 1.0, 1.0);
}

// Poiyomi's matcaps over `dressed`, each sampled by the normal as seen from `view`; returns what they add to the light.
fn matcaps(dressed: ptr<function, Dressed>, uv: vec2<f32>, mesh_normal: vec3<f32>, normal: vec3<f32>, tangents: Tangents, view: vec3<f32>, lit: f32, levels: Levels) -> vec3<f32> {
    var glow = vec3<f32>(0.0);
    if matcap_slots == 0u { return glow; }
    let masks = matcap_masks_map_at(uv);
    let up = normalize(vec3<f32>(0.0, 1.0, 0.0) - view * dot(view, vec3<f32>(0.0, 1.0, 0.0)));
    let right = normalize(cross(up, view));
    for (var slot = 0u; slot < 4u; slot++) {
        if (matcap_slots & (1u << slot)) == 0u { continue; }
        let matcap = drawn_look.matcaps[slot];
        if matcap.on == 0u { continue; }
        var emission = matcap.emission;
        var intensity = matcap.intensity;
        var alpha = Term(vec2<f32>(0.0), 0u, 0u);
        if audio_link_reached {
            let heard = &drawn_look.heard;
            if (*heard).matcap_emission[slot].present != 0u { emission += term((*heard).matcap_emission[slot], levels); }
            if (*heard).matcap_intensity[slot].present != 0u { intensity = max(0.0, intensity + term((*heard).matcap_intensity[slot], levels)); }
            alpha = (*heard).matcap_alpha[slot];
        }
        var n = normalize(mix(mesh_normal, normal, matcap.normal));
        if (matcap_normal_slots & (1u << slot)) != 0u && matcap.own_normal != 0u {
            let texel = matcap_normal_texel(slot, panned(uv, matcap.normal_st, matcap.normal_pan * clock()));
            n = turned_by(unpacked(texel, matcap.normal_scale), tangents, n);
        }
        let reflected = reflect(-view, n);
        // A matcap image's first row is its top, where Unity's v of one samples it; Poiyomi reflects in Unity's axes,
        // these mirrored through X.
        var mapped = select(vec2<f32>(dot(right, n), dot(up, n)), vec2<f32>(-reflected.x, reflected.y), matcap.reflection != 0u) * matcap.border;
        if matcap.rotation != 0.0 {
            let turn = matcap.rotation * PI;
            mapped = vec2<f32>(cos(turn) * mapped.x + sin(turn) * mapped.y, cos(turn) * mapped.y - sin(turn) * mapped.x);
        }
        mapped = mapped * vec2<f32>(1.0, -1.0) + 0.5;
        let color = themed(matcap.color, matcap.theme);
        let sampled = select(vec4<f32>(1.0), textureSampleLevel(matcap_textures, texture_sampler, mapped, max(matcap.texture, 0), matcap.lod), matcap.texture >= 0) * color;
        var light = sampled.rgb * intensity;
        if matcap.lit != 0.0 { light *= mix(vec3<f32>(1.0), flat_light(), matcap.lit); }
        var mask = masks[slot] * mix(1.0, lit, matcap.light_mask);
        if matcap.circled != 0u {
            mask *= 1.0 - smoothstep(matcap.circle_border - 0.5 * matcap.circle_blur, matcap.circle_border + 0.5 * matcap.circle_blur, distance(mapped, vec2<f32>(0.5)));
        }
        let share = select(sampled.a, saturate(sampled.a + term(alpha, levels)), alpha.present != 0u);
        (*dressed).alpha *= mix(1.0, share, mask * matcap.alpha_override);
        let cover = share * mask;
        var colored = mix(light, light * (*dressed).color, matcap.base_mix);
        if matcap.hued != 0u { colored = hue(colored, matcap.hue); }
        (*dressed).color = blend((*dressed).color, colored, vec4<f32>(matcap.replace, matcap.multiply, matcap.add, matcap.screen) * cover, matcap.mixed * cover);
        glow += colored * (matcap.light_add + emission) * cover;
    }
    return glow;
}

// Poiyomi's matcap blends, by strength: replace, multiply, add and screen, then mixed.
fn blend(color: vec3<f32>, light: vec3<f32>, strengths: vec4<f32>, mixed: f32) -> vec3<f32> {
    var result = mix(color, light, strengths.x);
    result *= mix(vec3<f32>(1.0), light, strengths.y);
    result += light * strengths.z;
    result = mix(result, 1.0 - (1.0 - result) * (1.0 - light), strengths.w);
    return mix(result, result + result * light, mixed);
}

fn rim_texel(slot: u32, uv: vec2<f32>) -> vec4<f32> {
    if (rim_slots & 1u) != 0u && slot == 0u { return rim0_map_at(uv); }
    if (rim_slots & 2u) != 0u && slot == 1u { return rim1_map_at(uv); }
    return vec4<f32>(0.0);
}

// Poiyomi's and Toon Standard's rims over `color`; returns what they add to the light. `toward` is the half-Lambert term.
fn rims(dressed: ptr<function, Dressed>, uv: vec2<f32>, mesh_normal: vec3<f32>, normal: vec3<f32>, view: vec3<f32>, occlusion: f32, lit: f32, toward: f32) -> vec3<f32> {
    var glow = vec3<f32>(0.0);
    if rim_slots == 0u { return glow; }
    let masks = rim_masks_map_at(uv);
    for (var slot = 0u; slot < 2u; slot++) {
        if (rim_slots & (1u << slot)) == 0u { continue; }
        let rim = drawn_look.rims[slot];
        if rim.on == 0u { continue; }
        var texel = rim_texel(slot, placed(uv, rim.st)) * rim.color;
        if rim.hued != 0u { texel = vec4<f32>(hue(texel.rgb, rim.hue), texel.a); }
        let facing = saturate(abs(dot(view, mix(mesh_normal, normal, rim.normal))));
        let turned = pow(select(facing, 1.0 - facing, rim.inverted != 0u), rim.power) + (1.0 - toward) * 3.0 * rim.shadow_width;
        var shown = select(lit, toward, rim.shadow_stepped != 0u);
        if rim.shadow_inverted != 0u { shown = 1.0 - shown; }
        if rim.shadow_stepped != 0u { shown = stepped(rim.shadow_step.x, rim.shadow_step.y, shown); }
        // Poiyomi weighs the rim by its colour's alpha twice, once through the tinted texture.
        let cover = (1.0 - stepped(rim.low, rim.high, turned)) * rim.color.a * texel.a * masks[slot] * mix(1.0, shown, rim.shadow);
        if rim.legacy != 0u {
            (*dressed).color = mix((*dressed).color, mix((*dressed).color, texel.rgb, rim.strength) * (1.0 + rim.brightness), cover);
            glow += mix((*dressed).color, texel.rgb, rim.strength) * cover * rim.emission;
            continue;
        }
        let light = texel.rgb * mix(vec3<f32>(1.0), (*dressed).color, rim.base_mix) * rim.brightness;
        (*dressed).color = mix((*dressed).color, blended((*dressed).color, light, rim.blend), cover * rim.strength);
        glow += light * cover * rim.emission * select(vec3<f32>(1.0), KEY_COLOR + AMBIENT * occlusion, rim.environmental != 0u);
    }
    return glow;
}

// smoothstep, defined where its edges meet and where they fall.
fn stepped(start: f32, to: f32, at: f32) -> f32 {
    let t = saturate((at - start) / select(to - start, 1e-6, start == to));
    return t * t * (3.0 - 2.0 * t);
}

// The hashes Poiyomi's glitter took up in 9.2.80 differ in how they read this.
fn stirred(seed: vec2<f32>) -> vec3<f32> {
    let p = fract(seed.xyx * 0.1031);
    return p + dot(p, p.yzx + 33.33);
}

// The random place of the grain of glitter in `cell`, by the hash of Poiyomi's release.
fn scattered(cell: vec2<f32>, sineless: bool) -> vec2<f32> {
    if sineless {
        let p = stirred(cell);
        return fract((p.xx + p.yz) * p.zy);
    }
    return fract(sin(vec2<f32>(dot(cell, vec2<f32>(127.1, 311.7)), dot(cell, vec2<f32>(269.5, 183.3)))) * 43758.5453);
}

fn sine_hash(seed: vec2<f32>, by: vec2<f32>) -> f32 {
    return fract(sin(dot(seed, by)) * 43758.5453);
}

// How far, in degrees about each axis, the grain at `place` in its cell turns.
fn grain_turn(place: vec2<f32>, g: ptr<function, Glitter>) -> vec3<f32> {
    const BY = vec2<f32>(12.9898, 78.233);
    if (*g).sineless != 0u && (*g).speed <= 0.0 {
        let p = stirred(place);
        return (fract((p.xxy + p.yzz) * p.zyx) * 2.0 - 1.0) * (*g).turn;
    }
    let random = vec3<f32>(sine_hash(place, BY), sine_hash(place.yx, BY), sine_hash(vec2<f32>(place.x * place.y, place.y + place.x), BY)) * 2.0 - 1.0;
    if (*g).speed <= 0.0 { return random * (*g).turn; }
    return sin((clock() + random * PI) * (1.0 + (*g).speed)) * (*g).turn;
}

// `v` turned by `degrees` about Z, then Y, then X, in Unity's axes, which these mirror through X.
fn turned_about(v: vec3<f32>, degrees: vec3<f32>) -> vec3<f32> {
    let c = cos(radians(degrees));
    let s = sin(radians(degrees));
    var out = vec3<f32>(-v.x * c.z - v.y * s.z, -v.x * s.z + v.y * c.z, v.z);
    out = vec3<f32>(out.x * c.y + out.z * s.y, out.y, out.z * c.y - out.x * s.y);
    return vec3<f32>(-out.x, out.y * c.x - out.z * s.x, out.y * s.x + out.z * c.x);
}

fn grain_color(place: vec2<f32>, g: ptr<function, Glitter>) -> vec3<f32> {
    let sineless = (*g).sineless != 0u;
    let sum = place.x + place.y;
    let random = scattered(vec2<f32>(sum, select(sum, sum * 1.3, sineless)), sineless);
    let whole = random.x + random.y;
    let shade = scattered(vec2<f32>(whole, select(whole, whole * 1.3, sineless)), sineless).x;
    return mix((*g).values.x, (*g).values.y, random.y) * mix(vec3<f32>(1.0), pure(shade), mix((*g).saturations.x, (*g).saturations.y, random.x));
}

// A cell and those around it, from the nearest quarter's: two bits each way for each, less one.
const AROUND = vec2<u32>(9369u, 147621u);

// What Poiyomi's glitter adds to the light over the colour `base`.
fn glitter(uv: vec2<f32>, base: vec3<f32>, mesh_normal: vec3<f32>, normal: vec3<f32>, view: vec3<f32>, lit: f32) -> vec3<f32> {
    var g = drawn_look.glitter;
    let at = (vec2<f32>(uv.x, 1.0 - uv.y) + g.pan * clock()) * g.frequency;
    let cell = floor(at);
    let within = at - cell;
    let sineless = g.sineless != 0u;
    let over = themed(g.color, g.theme).rgb * mix(vec3<f32>(1.0), base, g.base_mix) * glitter_color_map_at(placed(uv, g.color_st)).rgb;
    let share = part_masks_map_at(uv).r * mix(1.0, lit, g.light_mask) * g.color.a * g.brightness;
    let brightest = share * max(over.r, max(over.g, over.b));
    let facing = normalize(mix(mesh_normal, normal, g.normal));
    let dx = dpdx(uv);
    let dy = dpdy(uv);
    var glow = vec3<f32>(0.0);
    // A grain no wider than its cell reaches a point from the four cells nearest it alone. Where a pixel spans most
    // of a cell, single grains no longer show, and one that repeats from cell to cell stands for them all.
    let coarse = min(length(dpdx(at)), length(dpdy(at))) > 0.6;
    let cells = select(select(4u, 9u, max(g.sizes.x, g.sizes.y) > 0.5), 1u, coarse);
    let toward = select(vec2<f32>(-1.0), vec2<f32>(1.0), within >= vec2<f32>(0.5));
    for (var layer = 0u; layer < g.layers; layer++) {
        var squared = 100.0;
        var place = vec2<f32>(0.0);
        var from_grain = vec2<f32>(0.0);
        for (var k = 0u; k < cells; k++) {
            let neighbour = (vec2<f32>(f32((AROUND.x >> (k * 2u)) & 3u), f32((AROUND.y >> (k * 2u)) & 3u)) - 1.0) * toward;
            let point = scattered(cell + neighbour + f32(layer) * 0.5141, sineless);
            var apart = neighbour + point - within;
            if coarse { apart -= round(apart); }
            let far = dot(apart, apart);
            if far < squared {
                squared = far;
                place = point;
                from_grain = apart;
            }
        }
        // Repeated grains never overlap as scattered ones do; this far off they cover as much, within a tenth.
        let nearest = sqrt(squared) * select(1.0, 1.0 + 0.5 * squared, coarse);
        let size = mix(g.sizes.x, g.sizes.y, select(sine_hash(place, vec2<f32>(12.9898, 78.2383)), sineless_share(place), sineless));
        let cover = saturate((size - nearest) / clamp(fwidth(nearest), 0.0001, 1.0));
        if cover <= 0.0 { continue; }
        let shine = g.least * cover * cover + pow(saturate(mix(dot(turned_about(facing, grain_turn(place, &g)), view), 1.0, g.bias)), g.contrast);
        if shine * brightest < 0.0002 { continue; }
        var color = over;
        var solid = 1.0;
        if glitter_grain_map_named {
            let grain = saturate(from_grain / (2.0 * size) + 0.5);
            let texel = textureSampleGrad(glitter_grain_map, edge_sampler, vec2<f32>(grain.x, 1.0 - grain.y), dx, dy);
            color *= texel.rgb;
            solid = texel.a;
        }
        if g.colored != 0u { color *= grain_color(place, &g); }
        glow += color * shine * cover * solid;
    }
    return glow * share;
}

fn sineless_share(place: vec2<f32>) -> f32 {
    let p = stirred(place);
    return fract((p.x + p.y) * p.z);
}

// Poiyomi's anisotropic highlight of the key light, which `lit` holds back in shadow.
fn anisotropy(base: vec3<f32>, normal: vec3<f32>, tangents: Tangents, view: vec3<f32>, lit: f32) -> vec3<f32> {
    if !given(tangents) { return vec3<f32>(0.0); }
    let a = drawn_look.anisotropy;
    let direct = flat_light();
    let half_way = normalize(KEY_DIRECTION + view);
    var shine = vec3<f32>(0.0);
    for (var at = 0u; at < 2u; at++) {
        let strand = a.strands[at];
        // Poiyomi builds both from the turned normal, each across the other's mesh direction.
        let run = mix(cross(normal, tangents.along), cross(tangents.across, normal), strand.along);
        let along = dot(normalize(run + strand.offset * normal), half_way);
        let high = mix(1.0, lit, a.light_mask) * saturate(smoothstep(-1.0, 0.0, along) * pow(sqrt(max(1.0 - along * along, 0.0)), strand.power * 1000.0) * strand.strength);
        shine += saturate(high * strand.color.rgb);
    }
    let light = mix(vec3<f32>(dot(direct, LUMINANCE)), direct, a.light_mix);
    return max(saturate(shine) * mix(vec3<f32>(1.0), base, a.base_mix) * light * a.add, vec3<f32>(0.0));
}

// `base` under Poiyomi's internal parallax, seen along `view`, the surface's tangents, bitangent and normal its axes.
fn parallax(uv: vec2<f32>, base: vec3<f32>, view: vec3<f32>) -> vec3<f32> {
    let p = drawn_look.parallax;
    let slope = -view.xy / select(view.z, 1e-4, abs(view.z) < 1e-4);
    let near = themed(p.near, p.near_theme).rgb;
    let far = themed(p.far, p.far_theme).rgb;
    var seen = vec3<f32>(0.0);
    for (var at = p.layers; at > 0u; at--) {
        let ratio = saturate(f32(at - 1u) / max(f32(p.layers) - 1.0, 1.0));
        let moved = mix(p.depths.x, p.depths.y, ratio) * slope + frame.seconds * (p.pan + ratio * p.pan_by);
        let layer = mix(near, far, ratio) * parallax_map_at(panned(uv, p.st, moved)).r * pow(mix(p.fades.x, p.fades.y, ratio), 2.2);
        seen = select(max(seen, layer), seen + layer, p.added != 0u);
    }
    return mix(base, blended(base, seen, p.blend), part_masks_map_at(uv).b);
}

fn subsurface(base: vec3<f32>, mesh_normal: vec3<f32>, view: vec3<f32>) -> vec3<f32> {
    let s = drawn_look.subsurface;
    let through = pow(saturate(-dot(view, KEY_DIRECTION + mesh_normal * s.distortion)), s.spread) * s.strength;
    return flat_light() * s.color.rgb * mix(vec3<f32>(1.0), base, s.base_mix) * through;
}

// A Poiyomi global theme colour moved by its offsets as Poiyomi's ModifyViaHSV moves it, and its exposure put back.
fn theme(slot: u32) -> vec3<f32> {
    let t = drawn_look.themes[slot];
    let h = fract(t.hsv.x + fract(t.hue + t.speed * clock()));
    let s = saturate(t.hsv.y + t.saturation);
    let v = saturate(t.hsv.z + t.value);
    return v * mix(vec3<f32>(1.0), pure(h), s) * t.hsv.w;
}

// `color`, or the theme colour that is `slot`, counted from one, under its alpha.
fn themed(color: vec4<f32>, slot: u32) -> vec4<f32> {
    if slot == 0u { return color; }
    return vec4<f32>(theme(slot - 1u), color.a);
}

// The levels a Poiyomi material reads: AudioLink's while a world sends it and its anim toggle is on, else its overrides
// while the toggle is on. Its emissions follow them only while `on`; its matcaps read silence otherwise.
struct Levels {
    at: array<f32, 5>,
    on: bool,
}

fn levels() -> Levels {
    var levels = Levels(array<f32, 5>(0.0, 0.0, 0.0, 0.0, 0.0), false);
    if !audio_link_reached { return levels; }
    let heard = &drawn_look.heard;
    if (*heard).toggle == 0.0 { return levels; }
    if audio_link_sent() {
        let bands = (*heard).bands;
        levels.at = array<f32, 5>(audio_link_texel(bands.x), audio_link_texel(bands.y), audio_link_texel(bands.z), audio_link_texel(bands.w), audio_link_texel((*heard).volume));
        levels.on = true;
    } else if (*heard).overridden != 0u {
        let overrides = (*heard).overrides;
        levels.at = array<f32, 5>(overrides.x, overrides.y, overrides.z, overrides.w, 0.0);
        levels.on = true;
    }
    return levels;
}

// avatar_core's Term::value, its lerp spelled out since `mix` rounds otherwise.
fn term(t: Term, levels: Levels) -> f32 {
    var at = levels.at;
    return t.range.x + (t.range.y - t.range.x) * at[t.band];
}

// avatar_core's CenterOut::value: the band's history laid across the surface by `n_dot_v`.
fn centre_out(c: CentreOut, n_dot_v: f32) -> f32 {
    let d = c.duration;
    let time = clamp(select(n_dot_v * n_dot_v * -d / (1.0 - d), (1.0 - n_dot_v) * d, d >= 0.0), 0.0, 1.0);
    let history = audio_link_texel(c.band * AUDIO_LINK_WIDTH + min(u32(time * f32(AUDIO_LINK_WIDTH)), AUDIO_LINK_WIDTH - 1u));
    let threshold = min(c.size, 0.9999);
    return c.range.x + (c.range.y - c.range.x) * clamp((history - threshold) / (1.0 - threshold), 0.0, 1.0);
}

// avatar_core's Terms::emission_strength of emission `slot` over `strength`.
fn heard_strength(slot: u32, strength: f32, n_dot_v: f32, levels: Levels) -> f32 {
    if !levels.on { return strength; }
    let heard = &drawn_look.heard;
    var heard_strength = strength;
    if (*heard).add[slot].present != 0u { heard_strength += term((*heard).add[slot], levels); }
    if (*heard).multiply[slot].present != 0u { heard_strength *= term((*heard).multiply[slot], levels); }
    if (*heard).centre_out[slot].present != 0u { heard_strength += centre_out((*heard).centre_out[slot], n_dot_v); }
    return heard_strength;
}

// The share of its strength a scrolling emission shows at `world`, by where that lies in the space Unity draws the
// renderer in, taken as scaled alike along its axes.
fn scrolled(e: ptr<function, Emission>, world: vec3<f32>) -> f32 {
    let root = joint(draw.root);
    let from_root = world - root[3].xyz;
    let place = vec3<f32>(dot(root[0].xyz, from_root), dot(root[1].xyz, from_root), dot(root[2].xyz, from_root)) / max(dot(root[0].xyz, root[0].xyz), 1e-12);
    let phase = fract(dot(place, (*e).scroll.xyz) - (frame.seconds + (*e).scroll_offset) * (*e).scroll.w);
    return (pow(phase, (*e).scroll_width) + pow(1.0 - phase, (*e).scroll_width * 4.0)) * 0.5;
}

fn emission_texel(slot: u32, uv: vec2<f32>) -> vec4<f32> {
    switch slot {
        case 0u: { if (emission_slots & 1u) != 0u { return emission0_map_at(uv); } }
        case 1u: { if (emission_slots & 2u) != 0u { return emission1_map_at(uv); } }
        case 2u: { if (emission_slots & 4u) != 0u { return emission2_map_at(uv); } }
        default: { if (emission_slots & 8u) != 0u { return emission3_map_at(uv); } }
    }
    return vec4<f32>(0.0);
}

// What the emissions add over the drawn colour `base`, those that take the lit colour's place also gathered in
// `replaced`.
fn emissions(uv: vec2<f32>, world: vec3<f32>, base: vec3<f32>, hue_mask: f32, n_dot_v: f32, levels: Levels, replaced: ptr<function, vec3<f32>>) -> vec3<f32> {
    var glow = vec3<f32>(0.0);
    if emission_slots == 0u { return glow; }
    let masks = emission_masks_map_at(uv);
    for (var slot = 0u; slot < 4u; slot++) {
        if (emission_slots & (1u << slot)) == 0u { continue; }
        var e = drawn_look.emissions[slot];
        if e.on == 0u { continue; }
        let ringed = (0.5 + n_dot_v * 0.5) * e.st.xy + clock() * e.centre_out_speed;
        let texel = emission_texel(slot, select(panned(uv, e.st, e.pan * clock()), vec2<f32>(ringed.x, 1.0 - ringed.y), e.centre_out != 0u));
        var strength = e.color.w;
        if audio_link_reached { strength = heard_strength(slot, strength, n_dot_v, levels); }
        strength *= sin((frame.seconds + e.blink.w) * e.blink.z) * (e.blink.y - e.blink.x) * 0.5 + (e.blink.x + e.blink.y) * 0.5;
        if scrolls && e.scrolls != 0u { strength *= scrolled(&e, world); }
        var color = themed(e.color, e.theme).rgb;
        color *= texel.rgb * mix(vec3<f32>(1.0), base, e.base_mix);
        if emission_answers_light {
            let direct = flat_light();
            strength *= mix(e.glows.x, e.glows.y, saturate(e.dark.x + e.dark.y * dot(direct, LUMINANCE)));
            color *= mix(vec3<f32>(1.0), saturate((1.0 - direct) * sqrt(direct)), e.fluorescence);
        }
        // Toon Standard's one mask covers every hue shift; Poiyomi masks none of an emission's.
        if e.hued != 0u { color = mix(color, hue(color, e.hue), select(1.0, hue_mask, lighting_kind == LIGHTING_TOON_STANDARD)); }
        let light = max(color * strength * select(texel.a, 1.0, e.opaque != 0u) * masks[slot], vec3<f32>(0.0));
        *replaced += light * e.replace;
        glow += light;
    }
    return glow;
}

const DIELECTRIC = 0.220916301;

fn pow5(x: f32) -> f32 {
    let square = x * x;
    return square * square * x;
}

const PI = 3.14159265359;

// Rows are clamped half a texel inside the level so filtering never reads its neighbour.
fn fallback_level(layer: i32, u: f32, v: f32, level: f32) -> vec3<f32> {
    let row = level * FALLBACK_LEVEL_HEIGHT + clamp(v * FALLBACK_LEVEL_HEIGHT, 0.5, FALLBACK_LEVEL_HEIGHT - 0.5);
    return textureSampleLevel(cubes, texture_sampler, vec2<f32>(u, row / (FALLBACK_LEVELS * FALLBACK_LEVEL_HEIGHT)), layer, 0.0).rgb;
}

fn fallback(layer: i32, direction: vec3<f32>, roughness: f32) -> vec3<f32> {
    if layer < 0 { return UNASSIGNED_REFLECTION; }
    let lod = clamp(roughness * (FALLBACK_LEVELS - 1.0), 0.0, FALLBACK_LEVELS - 1.0);
    // Straight up or down every longitude is the same texel, and atan2 of two zeros is none of them.
    let u = select(0.5 - atan2(direction.z, -direction.x) / (2.0 * PI), 0.0, abs(direction.y) > 0.999999);
    let v = acos(clamp(direction.y, -1.0, 1.0)) / PI;
    let low = floor(lod);
    let high = min(low + 1.0, FALLBACK_LEVELS - 1.0);
    return mix(fallback_level(layer, u, v, low), fallback_level(layer, u, v, high), lod - low);
}

// Filament's geometric specular antialiasing: a perceptual roughness widened by the normal's change across the pixel.
fn widened(perceptual: f32, gsaa: vec2<f32>, curvature: f32) -> f32 {
    let kernel = min(2.0 * gsaa.x * curvature, gsaa.y);
    return sqrt(sqrt(saturate(perceptual * perceptual * perceptual * perceptual + kernel)));
}

// The key light's highlight at `rough` with reflectance `f0` at normal incidence: Poiyomi's GGX term, lit by the light's
// angle to the surface.
fn key_highlight(normal: vec3<f32>, view: vec3<f32>, rough: f32, f0: vec3<f32>) -> vec3<f32> {
    let half_way = normalize(KEY_DIRECTION + view);
    let nl = saturate(dot(normal, KEY_DIRECTION));
    var nv = dot(normal, view);
    // Unity's Standard lights a surface leaning from the view as one leaning toward it.
    if keeps_back_normal { nv = abs(nv); }
    nv = saturate(nv);
    let nh = saturate(dot(normal, half_way));
    let lh = saturate(dot(KEY_DIRECTION, half_way));
    var ggx = 0.0;
    if nl > 0.0 {
        let r2 = rough * rough;
        let visible = 0.5 / (nl * (nv * (1.0 - rough) + rough) + nv * (nl * (1.0 - rough) + rough) + 1e-5);
        let d = (nh * r2 - nh) * nh + 1.0;
        ggx = visible * r2 / (d * d + 1e-7);
    }
    let fresnel = f0 + (1.0 - f0) * pow5(1.0 - lh);
    return driven(KEY_COLOR) * max(0.0, ggx * max(1e-5, nl)) * fresnel * nl;
}

// A world direction in the model's axes, where a figure standing as Unity's reference stands looks its cubes up.
fn in_model(direction: vec3<f32>) -> vec3<f32> {
    return direction + 2.0 * cross(frame.model.xyz, cross(frame.model.xyz, direction) + frame.model.w * direction);
}

// Poiyomi's exposure occlusion: a reflection at `rough` seen at a glance dims where the key light is below
// `exposure_occlusion`; 0 never dims it.
fn glance(nv: f32, rough: f32, exposure_occlusion: f32) -> f32 {
    if exposure_occlusion <= 0.0 { return 1.0; }
    let visibility = saturate(length(KEY_COLOR) / exposure_occlusion);
    return saturate(pow(nv + visibility, exp2(-16.0 * rough - 1.0)) - 1.0 + visibility);
}

// Unity's linear dielectric reflectance at normal incidence, and the share of the albedo a dielectric keeps.
const DIELECTRIC_LINEAR = 0.04;
const DIELECTRIC_KEPT = 0.96;

// Poiyomi's Reflections & Specular over `albedo`, or Unity's Standard surface: the key light's highlight and the cube's
// reflection, added to the light, and the share of the albedo's light a reflecting surface keeps. `white` is the light
// a white albedo takes, which a lit cube is lit by.
fn brdf(front: bool, uv: vec2<f32>, normal: vec3<f32>, curvature: f32, view: vec3<f32>, albedo: vec3<f32>, white: vec3<f32>, occlusion: f32) -> vec4<f32> {
    let layer = drawn_look.brdf;
    var levels = layer.levels * brdf_map_at(uv);
    levels = mix(levels, 1.0 - levels, layer.inverts);
    let specular = mix(vec3<f32>(DIELECTRIC_LINEAR), albedo, levels.x);
    let perceptual = 1.0 - levels.y;
    let widened = widened(perceptual, layer.gsaa, curvature);
    let rough = max(widened * widened, 0.002);
    let exposed = layer.form == BRDF_EXPOSED;
    let highlight = key_highlight(normal, view, rough, specular) * select(1.0, 1.0 / PI, exposed) * levels.w * themed(layer.specular_tint, layer.specular_theme).rgb * occlusion;
    var environment = fallback(layer.cube, in_model(reflect(-view, normal)), select(perceptual * (1.7 - 0.7 * perceptual), widened, exposed));
    if layer.lit_cube != 0u { environment *= white; }
    let nv = saturate(dot(normal, view));
    var grazing = mix(specular, specular + mix(specular, vec3<f32>(1.0), 0.5) * 0.5, pow5(1.0 - nv));
    if layer.form == BRDF_FRESNEL {
        let edge = saturate(levels.y + 1.0 - DIELECTRIC_KEPT * (1.0 - levels.x));
        grazing = mix(vec3<f32>(1.0), mix(specular, vec3<f32>(edge), pow5(1.0 - nv)), select(layer.fresnel.y, layer.fresnel.x, front));
    }
    if exposed { grazing *= glance(nv, rough, layer.exposure_occlusion); }
    let reflection = environment / (rough * rough + 1.0) * grazing * themed(layer.reflection_tint, layer.reflection_theme).rgb * levels.z * occlusion;
    return vec4<f32>(highlight + reflection, mix(1.0, DIELECTRIC_KEPT * (1.0 - levels.x), levels.z));
}

// Poiyomi's cube map: the colour it lays over the albedo and its share there, which `lit` dims by its light mask.
fn cube_map(masked: f32, mesh_normal: vec3<f32>, normal: vec3<f32>, view: vec3<f32>, lit: f32) -> vec4<f32> {
    let layer = drawn_look.cube_map;
    let direction = select(select(mix(mesh_normal, normal, layer.normal), reflect(-view, normal), layer.direction == 1u), -view, layer.direction == 0u);
    var sampled = UNASSIGNED_CUBE_MAP;
    if layer.cube >= 0 {
        sampled = vec4<f32>(fallback(layer.cube, in_model(direction), layer.lod / (FALLBACK_LEVELS - 1.0)), 1.0);
    }
    return vec4<f32>(sampled.rgb * themed(layer.color, layer.theme).rgb * layer.intensity, min(masked, mix(1.0, lit, layer.light_mask)) * sampled.a);
}

// Poiyomi's clear coat in a scene without a reflection probe, which the overlay's always is.
fn coat(uv: vec2<f32>, normal: vec3<f32>, curvature: f32, view: vec3<f32>, white: vec3<f32>, occlusion: f32) -> vec3<f32> {
    let layer = drawn_look.coat;
    var levels = layer.levels * coat_map_at(placed(uv, layer.st));
    levels = mix(levels, 1.0 - levels, layer.inverts);
    let perceptual = 1.0 - levels.y;
    let widened = widened(perceptual, layer.gsaa, curvature);
    let rough = max(widened * widened, 0.002);
    let nv = saturate(dot(normal, view));
    let highlight = key_highlight(normal, view, rough, vec3<f32>(DIELECTRIC)) * levels.w * layer.specular_tint.rgb * occlusion;
    var roughness = perceptual * (1.7 - 0.7 * perceptual);
    var mirror = mix(1.0, mix(DIELECTRIC, saturate(levels.y + 0.04), pow5(1.0 - nv)), layer.fresnel);
    // Poiyomi 9.2, whose reflection blurs by the widened roughness and so softens over a curved surface.
    if layer.grazing != 0u {
        roughness = widened;
        mirror = mix(DIELECTRIC, DIELECTRIC + mix(DIELECTRIC, 1.0, layer.fresnel) * 0.5, pow5(1.0 - nv));
        mirror *= glance(nv, rough, layer.exposure_occlusion);
    }
    var environment = fallback(layer.cube, in_model(reflect(-view, normal)), roughness);
    if layer.lit_cube != 0u { environment *= white; }
    let reflection = environment / (rough * rough + 1.0) * mirror * layer.reflection_tint.rgb * levels.z * occlusion;
    return saturate((highlight + reflection) * levels.x);
}

@fragment
fn fragment(input: Varying, @builtin(front_facing) front: bool) -> @location(0) vec4<f32> {
    let mask = adjust_mask(input.uv);
    return shaded(input, front, mask, dress(input, front, mask));
}

// An opaque surface lays its depth with no fragment shader.
@fragment
fn depth(input: Varying, @builtin(front_facing) front: bool) {
    if dress(input, front, vec4<f32>(1.0)).alpha < drawn_material.cutoff { discard; }
}

@fragment
fn cutout(input: Varying, @builtin(front_facing) front: bool) -> @location(0) vec4<f32> {
    let mask = adjust_mask(input.uv);
    let dressed = dress(input, front, mask);
    if dressed.alpha < drawn_material.cutoff { discard; }
    return shaded(input, front, mask, dressed);
}

fn coverage(alpha: f32, add: f32) -> f32 {
    return saturate(alpha + add);
}

const AMBIENT = 0.5 * (SKY + GROUND);
const LUMINANCE = vec3<f32>(0.299, 0.587, 0.114);

// The light a flat material takes whichever way it faces, as Unity's base pass hands it: the one main light's colour
// and the ambient light, between its floor and cap.
fn flat_light() -> vec3<f32> {
    let l = &drawn_look;
    var light = KEY_COLOR + AMBIENT;
    if (*l).weighed != 0u {
        // Poiyomi's own light colour weighs the ambient light and the whole by their luminance.
        let whole = vec2<f32>(dot(AMBIENT, LUMINANCE), dot(light, LUMINANCE));
        light = (AMBIENT + light) * dot(whole, whole) / max((whole.x + whole.y) * (whole.x + whole.y), 1e-8);
    }
    light = clamp(light, vec3<f32>((*l).light_floor), vec3<f32>((*l).light_cap));
    light = mix(light, vec3<f32>(dot(light, LUMINANCE)), (*l).monochrome);
    return driven(mix(light, vec3<f32>(1.0), (*l).unlit));
}

// `light` as the material's light multiplier and addition leave it.
fn driven(light: vec3<f32>) -> vec3<f32> {
    let p = &drawn_look.post;
    return max(max(light * (*p).light_scale, vec3<f32>(0.0)) + (*p).light_add, vec3<f32>(0.0));
}

fn linearized(color: vec3<f32>) -> vec3<f32> {
    return select(pow((max(color, vec3<f32>(0.0)) + 0.055) / 1.055, vec3<f32>(2.4)), color / 12.92, color <= vec3<f32>(0.04045));
}

// `color` under the material's post-processing.
fn post_processed_color(color: vec3<f32>) -> vec3<f32> {
    let p = drawn_look.post;
    var out = color;
    if p.hue.shift != 0.0 || p.hue.select != 1.0 { out = hue(out, p.hue); }
    out *= p.tint.rgb;
    out = mix(vec3<f32>(dot(out, vec3<f32>(0.3, 0.59, 0.11))), out, p.saturation);
    if p.hdr != 0.0 { out = mix(out, linearized(out), p.hdr); }
    return mix(vec3<f32>(0.5), out, p.contrast) * p.brightness + p.lightness;
}

fn layer_edge(v: f32, width: f32, border: f32, blur: f32, reach: f32, nonlinear: bool) -> f32 {
    if !nonlinear {
        return band(v, width, border, blur, reach);
    }
    let low = saturate(border - 0.5 * blur - reach) - width;
    // smoothstep is undefined where its edges meet: a border with no blur on a flat face.
    return smoothstep(low, max(saturate(border + 0.5 * blur) + width, low + 1e-6), v);
}

// The term the multilayer borders are drawn over, and its width.
fn eased(half_lambert: f32, half_width: f32) -> vec2<f32> {
    if drawn_look.multilayer.eased == 0u { return vec2<f32>(half_lambert, half_width); }
    return vec2<f32>(smoothstep(0.0, 1.0, half_lambert), half_width * 6.0 * half_lambert * (1.0 - half_lambert));
}

// How lit the first of the multilayer borders leaves the term and width `over`.
fn lit_border(over: vec2<f32>) -> f32 {
    let m = &drawn_look.multilayer;
    return layer_edge(over.x, over.y, (*m).borders.x, (*m).blurs.x, 0.0, (*m).nonlinear != 0u);
}

// How lit a material's light masks read the surface: Poiyomi's ramped light map, by its `LitMap`.
fn lit_map(normal: vec3<f32>, half_lambert: f32, half_width: f32) -> f32 {
    switch lit_map_kind {
        case LIT_WHOLE: { return 1.0; }
        case LIT_STEP: { return smoothstep(0.4, 0.6, half_lambert); }
        case LIT_ANGLE: { return saturate(dot(normal, KEY_DIRECTION)); }
        case LIT_BORDER: {
            return lit_border(eased(half_lambert, half_width));
        }
        default: { return toon(normal, KEY_DIRECTION); }
    }
}

fn multilayer(half_lambert: f32, half_width: f32, albedo: vec3<f32>) -> vec3<f32> {
    let m = drawn_look.multilayer;
    let direct = flat_light();
    let ambient = driven(min(AMBIENT, vec3<f32>(drawn_look.light_cap)));
    let over = eased(half_lambert, half_width);
    let toward = over.x;
    let width = over.y;
    let nonlinear = m.nonlinear != 0u;
    var tint = m.first.rgb;
    tint = mix(tint, m.second.rgb, m.second.a * (1.0 - layer_edge(toward, width, m.borders.y, m.blurs.y, 0.0, nonlinear)));
    tint = mix(tint, m.third.rgb, m.third.a * (1.0 - layer_edge(toward, width, m.borders.z, m.blurs.z, 0.0, nonlinear)));
    tint = mix(tint, tint * albedo, m.main);
    tint = mix(tint, vec3<f32>(1.0), layer_edge(toward, width, m.borders.x, m.blurs.x, m.edge_range, nonlinear) * m.edge.rgb);
    var shadow = tint * mix(ambient, direct, m.ignore_ambient);
    shadow = mix(shadow, direct, ambient * m.environment);
    shadow = mix(direct, shadow, m.strength);
    return mix(shadow, direct, lit_border(over)) * albedo;
}

// Poiyomi 6 and 7's ramp lighting, read across by the light map: the light's angle alone, in a flat ambient light.
fn ramped(half_lambert: f32, occlusion: f32, strength: f32, albedo: vec3<f32>) -> vec3<f32> {
    let r = drawn_look.ramp;
    let grey = drawn_look.monochrome;
    let lit = saturate(AMBIENT * occlusion + saturate(KEY_COLOR));
    var direct = saturate(mix(AMBIENT, lit, 1.0 - r.indirect));
    var indirect = saturate(AMBIENT);
    direct = mix(direct, vec3<f32>(dot(direct, LUMINANCE)), grey);
    indirect = mix(indirect, vec3<f32>(dot(indirect, LUMINANCE)), grey);
    if max(indirect.r, max(indirect.g, indirect.b)) <= r.dark.x { indirect = direct * r.dark.y; }
    let map = smoothstep(0.0, 1.0, half_lambert);
    let level = mix(vec3<f32>(1.0), textureSampleLevel(ramp_map, edge_sampler, vec2<f32>(map + r.offset, 0.5), 0.0).rgb, r.strength * strength);
    var light = mix(level * direct * occlusion, direct, level);
    if r.kind == 0u { light = mix(indirect * occlusion, direct, level); }
    if r.kind == 3u {
        light = mix(saturate(direct * r.start.rgb), saturate(indirect * r.end.rgb * occlusion), smoothstep(r.gradient.x, r.gradient.y, 1.0 - map));
    }
    return max(light, vec3<f32>(r.least)) * albedo;
}

fn lighting(normal: vec3<f32>, toward: f32, toward_width: f32, occlusion: f32, strength: f32, albedo: vec3<f32>, shade: vec3<f32>) -> vec3<f32> {
    switch lighting_kind {
        case LIGHTING_FLAT: { return flat_light() * albedo; }
        case LIGHTING_MULTILAYER: { return multilayer(toward, toward_width, albedo); }
        case LIGHTING_TOON_STANDARD: {
            // Its main light through its ramp, the shade lent the albedo by its tint, and the ambient, capped where it
            // limits brightness.
            let r = drawn_look.ramp;
            let bright = min(textureSampleLevel(ramp_map, edge_sampler, vec2<f32>(toward, 0.5), 0.0).rgb * occlusion + r.boost, vec3<f32>(1.0));
            let light = mix(albedo * r.tint, vec3<f32>(1.0), bright) * KEY_COLOR + AMBIENT * occlusion;
            return clamp(light, vec3<f32>(0.0), vec3<f32>(drawn_look.light_cap)) * albedo;
        }
        case LIGHTING_RAMP: { return ramped(toward, occlusion, strength, albedo); }
        case LIGHTING_LAMBERT: { return (driven(KEY_COLOR) * saturate(dot(normal, KEY_DIRECTION)) + driven(AMBIENT * occlusion)) * albedo; }
        default: {
            let material = &drawn_material;
            let direct = mix(shade, albedo, toon(normal, KEY_DIRECTION)) * KEY_COLOR + mix(shade, albedo, toon(normal, RIM_DIRECTION)) * RIM_COLOR;
            let hemisphere = mix(GROUND, SKY, 0.5 * normal.y + 0.5);
            return direct + mix(hemisphere, AMBIENT, (*material).equalization) * albedo;
        }
    }
}

// lilToon's shade of `albedo`: under its shade texture by the texture's alpha, tinted by the shade's colour, and by the
// albedo as far as `main` says.
fn lil_shade(albedo: vec3<f32>, texel: vec4<f32>, color: vec3<f32>, main: f32) -> vec3<f32> {
    let under = mix(albedo, texel.rgb, texel.a) * color;
    return mix(under, under * albedo, main);
}

fn shaded(input: Varying, front: bool, mask: vec4<f32>, dress: Dressed) -> vec4<f32> {
    let material = &drawn_material;
    if outline_kind == OUTLINE_UNLIT || outline_kind == OUTLINE_LAYERED { return outlined(input, vec3<f32>(1.0), dress); }
    let l = &drawn_look;
    let side = select(-1.0, 1.0, front || keeps_back_normal);
    let flat_normal = normalize(input.normal);
    let mesh_normal = flat_normal * side;
    var normal = mesh_normal;
    var tangents = Tangents(vec3<f32>(0.0), vec3<f32>(0.0));
    if (normal_mapped || matcap_normal_slots != 0u || anisotropy_reached || parallax_reached) && dot(input.tangent.xyz, input.tangent.xyz) > 1e-6 {
        let tangent = normalize(input.tangent.xyz);
        tangents = Tangents(tangent * side, cross(flat_normal, tangent) * input.tangent.w * side);
    }
    if normal_mapped {
        var uv = input.uv;
        if distorts_normal { uv = distorted(uv); }
        var bump = unpacked(normal_map_at(panned(uv, (*l).normal_st, (*l).normal_pan * clock())), (*l).normal_scale);
        if detail_normal_mapped {
            let cover = decal_masks_map_at(input.uv).r;
            let fine = unpacked(detail_normal_map_at(placed(input.uv, (*l).detail_normal_st)), (*l).detail_normal_scale * cover);
            bump = vec3<f32>(bump.xy + fine.xy, bump.z * fine.z);
        }
        normal = turned_by(bump, tangents, mesh_normal);
    }
    let view = normalize(frame.eyes[drawn_eye()].camera - input.world);
    let du = dpdx(normal);
    let dv = dpdy(normal);
    let curvature = dot(du, du) + dot(dv, dv);
    let toward = saturate(dot(KEY_DIRECTION, normal) * 0.5 + 0.5);
    let toward_width = fwidth(toward);
    let lit = lit_map(normal, toward, toward_width);
    // The cube map's mask, the ambient occlusion, the alpha mask and the shadow's strength.
    var masks = vec4<f32>(1.0);
    if shadowed || cube_map_reached || coat_reached || brdf_reached || lighting_kind == LIGHTING_TOON_STANDARD || lighting_kind == LIGHTING_RAMP || lighting_kind == LIGHTING_LAMBERT {
        masks = masks_map_at(input.uv);
    }
    var dressed = dress;
    var glow = dressed.glow;
    var added = vec3<f32>(0.0);
    if anisotropy_reached { added += anisotropy(dressed.color, normal, tangents, view, lit); }
    if cube_map_reached {
        let layer = (*l).cube_map;
        let cube = cube_map(masks.r, mesh_normal, normal, view, lit);
        dressed.color = mix(dressed.color, blended(dressed.color, cube.rgb, layer.blend), cube.a * layer.amount);
        glow += cube.rgb * layer.emission * cube.a;
    }
    let unshadowed = dressed.color;
    var shadowmix = 1.0;
    var light_mask = lit;
    if shadowed && (*l).shadow.on != 0u {
        let s = &(*l).shadow;
        let albedo = dressed.color;
        let turn = saturate(dot(KEY_DIRECTION, normalize(mix(mesh_normal, normal, (*s).normal))) * 0.5 + 0.5);
        let width = fwidth(turn);
        var dark = lil_shade(albedo, shade_map_at(placed(input.uv, (*s).st)), (*s).color.rgb, (*s).main);
        if second_shadowed {
            let second = lil_shade(albedo, second_shade_map_at(placed(input.uv, (*s).second_st)), (*s).second.rgb, (*s).main);
            dark = mix(dark, second, (*s).second.a * (1.0 - band(turn, width, (*s).second_border, (*s).second_blur, 0.0)));
        }
        shadowmix = band(turn, width, (*s).border, (*s).blur, 0.0);
        light_mask = shadowmix;
        dark = min(dark, albedo);
        dark = mix(dark, albedo, band(turn, width, (*s).border, (*s).blur, (*s).edge_range) * (*s).edge.rgb);
        dressed.color = mix(dark, albedo, mix(1.0, shadowmix, (*s).strength * masks.a));
    }
    if rim_shade_reached {
        let r = &(*l).lil_rim;
        let turned = max(1.0 - abs(dot(mix(mesh_normal, normal, (*r).shade_normal), view)), 1e-4);
        dressed.color *= mix(vec3<f32>(1.0), (*r).shade.rgb, fresnel_band(turned, fwidth(turned), (*r).shade_power, (*r).shade_border, (*r).shade_blur) * (*r).shade.a);
    }
    let levels = levels();
    glow += matcaps(&dressed, input.uv, mesh_normal, normal, tangents, view, light_mask, levels);
    glow += rims(&dressed, input.uv, mesh_normal, normal, view, masks.g, light_mask, toward);
    if glitters { glow += glitter(input.uv, dressed.color, mesh_normal, normal, view, lit); }
    if parallax_reached && (*l).parallax.layers != 0u {
        dressed.color = parallax(input.uv, dressed.color, vec3<f32>(dot(view, tangents.along), dot(view, tangents.across), dot(view, mesh_normal)));
    }
    if subsurface_reached && (*l).subsurface.strength != 0.0 { added += subsurface(dressed.color, mesh_normal, view); }
    var replaced = vec3<f32>(0.0);
    glow += emissions(input.uv, input.world, dressed.color, mask.r, abs(dot(mesh_normal, view)), levels, &replaced);
    glow = max(glow * (*l).emission_scale, vec3<f32>(0.0));
    var shade = (*material).shade;
    if shade_textured { shade *= textureSample(shade_texture, texture_sampler, placed(input.uv, (*l).st)).rgb; }
    var light = lighting(normal, toward, toward_width, masks.g, masks.a, dressed.color, shade);
    if emission_slots != 0u {
        // Poiyomi's emission replaces the lit colour by its own brightest channel.
        let by = max(replaced.r, max(replaced.g, replaced.b));
        light *= max(1.0 - by, 0.0);
        glow += saturate(replaced) * by;
    }
    if brdf_reached || coat_reached {
        let white = lighting(normal, toward, toward_width, masks.g, masks.a, vec3<f32>(1.0), (*material).shade);
        if brdf_reached {
            let shine = brdf(front, input.uv, normal, curvature, view, dressed.color, white, masks.g);
            light = light * shine.a + shine.rgb;
        }
        if coat_reached { light += coat(input.uv, normal, curvature, view, white, masks.g); }
    }
    if lil_rim_reached {
        let r = &(*l).lil_rim;
        let turned = max(1.0 - abs(dot(mix(mesh_normal, normal, (*r).normal), view)), 1e-4);
        let rim = fresnel_band(turned, fwidth(turned), (*r).power, (*r).border, (*r).blur) * mix(1.0, shadowmix, (*r).shadow_mask) * f32(front || (*r).backface != 0u);
        let color = rim0_map_at(placed(input.uv, (*r).st)) * (*r).color;
        light += color.rgb * color.a * mix(vec3<f32>(1.0), unshadowed, (*r).main) * mix(vec3<f32>(1.0), flat_light(), (*r).lit) * rim;
    }
    light = max((light + added) * (*l).post.color_scale, vec3<f32>(0.0));
    if post_processed { light = post_processed_color(light); }
    let color = light + glow + (*l).least_brightness * dress.color;
    if outline_kind == OUTLINE_LIT { return outlined(input, color, dress); }
    return mixed(color, dressed.alpha);
}

fn mixed(color: vec3<f32>, coverage: f32) -> vec4<f32> {
    let alpha = select(1.0, coverage, drawn_material.blend > 0.5);
    return vec4<f32>(color * select(1.0, alpha, drawn_look.premultiplied != 0u), alpha);
}

// An outline's `color` as its hue, saturation, value and gamma settings leave it.
fn toned(color: vec3<f32>) -> vec3<f32> {
    let hull = drawn_look.hull;
    if hull.toned == 0u { return color; }
    var out = hue(pow(abs(color), vec3<f32>(hull.gamma)), Hue(hull.shift, hull.speed, 1.0, 1.0));
    let high = max(out.r, max(out.g, out.b));
    let saturation = (high - min(out.r, min(out.g, out.b))) / max(high, 1e-10);
    out = vec3<f32>(high) + (out - high) * saturate(saturation * hull.saturation) / max(saturation, 1e-10);
    return out * saturate(high * hull.value) / max(high, 1e-10);
}

// An outline hull's colour over the surface's `lit` colour: a layer's own, tinted by the albedo and lit flat, or the
// material's, mixed toward `lit`.
fn outlined(input: Varying, lit: vec3<f32>, dress: Dressed) -> vec4<f32> {
    let material = &drawn_material;
    var color = (*material).outline_color * mix(vec3<f32>(1.0), lit, (*material).outline_lighting_mix);
    if outline_kind == OUTLINE_LAYERED {
        color = toned(textureSample(outline_width_texture, texture_sampler, input.uv).rgb * (*material).outline_color * mix(vec3<f32>(1.0), dress.color, (*material).outline_tint)) * flat_light();
    }
    return mixed(color, dress.alpha);
}
