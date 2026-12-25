var<push_constant> draw: Draw;
@group(0) @binding(0) var<storage, read> systems: array<System>;
@group(0) @binding(1) var<storage, read> curves: array<vec4<f32>>;

fn drawn_system() -> System { return systems[draw.system]; }
fn curve(at: u32) -> vec4<f32> { return curves[at]; }

// The image drawn to encodes what it is given.
fn displayed(color: vec3<f32>) -> vec3<f32> { return color; }
