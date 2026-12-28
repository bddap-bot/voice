struct Draw {
    view_projection: mat4x4<f32>,
    eye: vec3<f32>,
    system: u32,
    right: vec3<f32>,
    pad: u32,
    up: vec3<f32>,
    focal: f32,
}

struct System {
    tint: vec4<f32>,
    emission: vec3<f32>,
    cutoff: f32,
    uv: vec4<f32>,
    pivot: vec3<f32>,
    length_scale: f32,
    speed_scale: f32,
    max_size: f32,
    form: u32,
    blend: u32,
    untinted: u32,
}

@group(0) @binding(2) var image: texture_2d<f32>;
@group(0) @binding(3) var image_sampler: sampler;

// drawing::Form.
const FACING = 1u;
const TURNED = 2u;
const STRETCHED = 3u;
const HORIZONTAL = 4u;
const VERTICAL = 5u;
const MESH = 6u;

struct Corner {
    @location(0) position: vec3<f32>,
    @location(1) uv: vec2<f32>,
}

// particles::Instance.
struct Instance {
    @location(2) place: vec4<f32>,
    @location(3) size: vec4<f32>,
    @location(4) rotation: vec4<f32>,
    @location(5) color: vec4<f32>,
    @location(6) velocity: vec4<f32>,
}

struct Varying {
    @builtin(position) clip: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) color: vec4<f32>,
}

fn rotated(by: vec4<f32>, v: vec3<f32>) -> vec3<f32> {
    return v + 2.0 * cross(by.xyz, cross(by.xyz, v) + by.w * v);
}

@vertex
fn vertex(corner: Corner, particle: Instance) -> Varying {
    let system = drawn_system();
    var out: Varying;
    out.uv = corner.uv;
    out.color = particle.color;
    let at = particle.place.xyz;
    let to_eye = draw.eye - at;
    let eye_way = normalize(to_eye);
    var size = particle.size.xyz;
    if system.form != MESH {
        // Unity holds a quad to its share of the view's height at the particle's distance.
        size = min(size, vec3<f32>(system.max_size * 2.0 * length(to_eye) / draw.focal));
    }
    let velocity = particle.velocity.xyz;
    let sideways = velocity - dot(velocity, eye_way) * eye_way;
    let flat = corner.position.xy;
    let c = cos(particle.place.w);
    let s = sin(particle.place.w);
    let turned = mat2x2<f32>(vec2<f32>(c, s), vec2<f32>(-s, c)) * (flat * size.xy);
    var world = at + draw.right * turned.x + draw.up * turned.y;
    if system.form == MESH {
        world = at + rotated(particle.rotation, (corner.position - system.pivot) * size);
    } else if system.form == TURNED {
        world = at + rotated(particle.rotation, vec3<f32>(flat * size.xy, 0.0));
    } else if system.form == STRETCHED && length(sideways) > 1e-6 {
        let along = normalize(sideways);
        let across = normalize(cross(along, eye_way));
        let stretch = size.x * system.length_scale + length(velocity) * system.speed_scale;
        world = at + across * flat.x * size.x + along * (flat.y - 0.5) * stretch;
    } else if system.form == HORIZONTAL {
        world = at + vec3<f32>(turned.x, 0.0, -turned.y);
    } else if system.form == VERTICAL || system.form == FACING {
        let right = select(vec3<f32>(1.0, 0.0, 0.0), normalize(vec3<f32>(to_eye.z, 0.0, -to_eye.x)), length(to_eye.xz) > 1e-6);
        world = at + right * turned.x + select(cross(eye_way, right), vec3<f32>(0.0, 1.0, 0.0), system.form == VERTICAL) * turned.y;
    }
    out.clip = draw.view_projection * vec4<f32>(world, 1.0);
    return out;
}

// Blends as particles::Blend orders them, into the premultiplied image the compositor takes.
@fragment
fn fragment(input: Varying) -> @location(0) vec4<f32> {
    let system = drawn_system();
    let unity = vec2<f32>(input.uv.x, 1.0 - input.uv.y) * system.uv.xy + system.uv.zw;
    let texel = textureSample(image, image_sampler, vec2<f32>(unity.x, 1.0 - unity.y));
    let particle = select(input.color, vec4<f32>(1.0), system.untinted != 0u);
    let lit = particle * system.tint * texel;
    let c = vec4<f32>(lit.rgb + system.emission, lit.a);
    switch system.blend {
        case 0u: { return vec4<f32>(c.rgb, 1.0); }
        case 1u: {
            if c.a < system.cutoff { discard; }
            return vec4<f32>(c.rgb, 1.0);
        }
        case 2u: { return vec4<f32>(c.rgb * c.a, c.a); }
        case 3u: { return vec4<f32>(c.rgb * c.a, 0.0); }
        case 5u: { return vec4<f32>(mix(vec3<f32>(1.0), c.rgb, c.a), c.a); }
        default: { return c; }
    }
}
