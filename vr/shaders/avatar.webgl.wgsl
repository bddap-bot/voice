// WebGL 2 has no storage buffers: a draw is bound the one material it takes, as number 0, and the palette is a texture of
// four texels a joint.
@group(0) @binding(4) var palette: texture_2d<f32>;
@group(0) @binding(5) var<uniform> materials: array<MaterialData, 1>;
@group(0) @binding(6) var<uniform> looks: array<Look, 1>;
@group(0) @binding(100) var<uniform> frame: Frame;
@group(0) @binding(101) var<uniform> draw: Draw;

fn drawn() -> u32 { return 0u; }
fn drawn_eye() -> u32 { return 0u; }

fn joint(at: u32) -> mat4x4<f32> {
    let row = at / PALETTE_JOINTS;
    let column = 4u * (at % PALETTE_JOINTS);
    return mat4x4<f32>(textureLoad(palette, vec2(column, row), 0), textureLoad(palette, vec2(column + 1u, row), 0), textureLoad(palette, vec2(column + 2u, row), 0), textureLoad(palette, vec2(column + 3u, row), 0));
}

// The page stands in no world, so nothing sends it AudioLink.
fn audio_link_sent() -> bool { return false; }
fn audio_link_texel(at: u32) -> f32 { return 0.0; }
