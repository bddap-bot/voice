// A canvas holds sRGB and encodes nothing.
fn displayed(color: vec3<f32>) -> vec3<f32> {
    let light = saturate(color);
    return select(1.055 * pow(light, vec3<f32>(1.0 / 2.4)) - 0.055, light * 12.92, light <= vec3<f32>(0.0031308));
}
