// The system drawn is bound alone, and the curves are a texture.
@group(0) @binding(0) var<uniform> system_data: System;
@group(0) @binding(1) var curves: texture_2d<f32>;
@group(0) @binding(101) var<uniform> draw: Draw;

fn drawn_system() -> System { return system_data; }
fn curve(at: u32) -> vec4<f32> { return textureLoad(curves, vec2(at % CURVE_TEXELS, at / CURVE_TEXELS), 0); }
