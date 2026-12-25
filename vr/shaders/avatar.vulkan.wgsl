struct AudioLinkTexture {
    texels: array<f32, AUDIO_LINK_TEXELS>,
    sent: u32,
}

var<push_constant> draw: Draw;
@group(0) @binding(4) var<storage, read> palette: array<mat4x4<f32>>;
@group(0) @binding(5) var<storage, read> materials: array<MaterialData>;
// One for each of `materials`.
@group(0) @binding(6) var<storage, read> looks: array<Look>;
@group(0) @binding(7) var<storage, read> audio_link: AudioLinkTexture;
@group(1) @binding(0) var<uniform> frame: Frame;

fn drawn() -> u32 { return draw.material; }
fn drawn_eye() -> u32 { return draw.eye; }
fn joint(at: u32) -> mat4x4<f32> { return palette[at]; }
fn audio_link_sent() -> bool { return audio_link.sent != 0u; }
fn audio_link_texel(at: u32) -> f32 { return audio_link.texels[at]; }

// The image drawn to encodes what it is given.
fn displayed(color: vec3<f32>) -> vec3<f32> { return color; }
