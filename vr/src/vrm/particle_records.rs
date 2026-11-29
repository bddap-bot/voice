//! An exporter file's particle systems, read from their serialized Unity properties into the form `particles::parse`
//! reads: each module the overlay draws, its curves and gradients sampled, in glTF's axes (X mirrored) and at the
//! scale the system's node holds it at rest.

use std::collections::{BTreeMap, HashMap};

use avatar_core::model::{AwAvatar, Binding, Gradient, GradientMode, Material, MaterialProperty, Serialized, ShaderFamily};
use glam::{EulerRot, Mat3, Mat4, Quat, Vec3};
use serde_json::{json, Value};

use super::expressions::{End, ParticleEffect, ParticleField};
use super::particles::{Bindings, Bound, Slot, SAMPLES};

/// Unity's shape types by ParticleSystemShapeType, each with the share of its radius it emits from inward of the
/// surface that the legacy shell types fix at 0 (none where the module's own thickness holds).
const SHAPES: [(i64, &str, Option<f32>); 15] = [
    (0, "sphere", None),
    (1, "sphere", Some(0.0)),
    (2, "hemisphere", None),
    (3, "hemisphere", Some(0.0)),
    (4, "cone", None),
    (5, "box", None),
    (7, "cone", Some(0.0)),
    (8, "cone", None),
    (9, "cone", Some(0.0)),
    (10, "circle", None),
    (11, "circle", Some(0.0)),
    (12, "edge", None),
    (15, "box", None),
    (16, "box", None),
    (18, "box", None),
];
const MODES: [&str; 5] = ["billboard", "stretched", "horizontal", "vertical", "mesh"];
const ALIGNS: [&str; 5] = ["view", "world", "local", "facing", "velocity"];
/// A sub-emitter's inherited properties, in the order of Unity's ParticleSystemSubEmitterProperties bits.
const INHERITED: [&str; 4] = ["color", "size", "rotation", "lifetime"];
/// The ParticleSystem properties a clip may scale, by their module and curve, to the field each sets.
const FIELDS: [(&str, ParticleField); 6] = [
    ("EmissionModule.rateOverTime", ParticleField::Rate),
    ("EmissionModule.rateOverDistance", ParticleField::Distance),
    ("InitialModule.startSpeed", ParticleField::Speed),
    ("InitialModule.startSize", ParticleField::Size),
    ("InitialModule.startLifetime", ParticleField::Lifetime),
    ("InitialModule.gravityModifier", ParticleField::Gravity),
];

type Fields = BTreeMap<String, Serialized>;

fn module<'a>(fields: &'a Fields, key: &str) -> Option<&'a Fields> {
    match fields.get(key)? {
        Serialized::Struct(inner) => Some(inner),
        _ => None,
    }
}

fn number(fields: &Fields, key: &str, fallback: f32) -> f32 {
    match fields.get(key) {
        Some(Serialized::Float(value)) => *value,
        Some(Serialized::Int(value)) => *value as f32,
        Some(Serialized::Bool(value)) => *value as u8 as f32,
        Some(Serialized::Struct(inner)) => number(inner, "value", fallback),
        _ => fallback,
    }
}

fn int(fields: &Fields, key: &str, fallback: i64) -> i64 {
    match fields.get(key) {
        Some(Serialized::Int(value)) => *value,
        Some(Serialized::Bool(value)) => *value as i64,
        Some(Serialized::Float(value)) => *value as i64,
        _ => fallback,
    }
}

fn on<'a>(fields: &'a Fields, key: &str) -> Option<&'a Fields> {
    module(fields, key).filter(|m| int(m, "enabled", 0) == 1)
}

fn vector3(fields: &Fields, key: &str, fallback: Vec3) -> Vec3 {
    match fields.get(key) {
        Some(Serialized::Vector3(v)) => Vec3::from_array(*v),
        _ => fallback,
    }
}

fn mirrored(v: Vec3) -> Vec3 {
    Vec3::new(-v.x, v.y, v.z)
}

fn samples(curve: Option<&Serialized>) -> Vec<f32> {
    let Some(Serialized::Curve(curve)) = curve else { return vec![1.0] };
    if curve.keys.is_empty() {
        return vec![1.0];
    }
    let out: Vec<f32> = (0..SAMPLES).map(|i| curve.evaluate(i as f32 / (SAMPLES - 1) as f32)).collect();
    if out.iter().all(|&x| (x - out[0]).abs() < 1e-6) { vec![out[0]] } else { out }
}

/// A MinMaxCurve as `particles::parse` reads it, `by` times Unity's.
fn curve(value: Option<&Serialized>, by: f32) -> Value {
    let Some(Serialized::Struct(d)) = value else { return json!({"min": [1.0], "max": [1.0], "scale": [0.0, 0.0]}) };
    let scalar = number(d, "scalar", 0.0) * by;
    match int(d, "minMaxState", 0) {
        1 => {
            let s = samples(d.get("maxCurve"));
            json!({"min": s, "max": s, "scale": [scalar, scalar]})
        }
        2 => json!({"min": samples(d.get("minCurve")), "max": samples(d.get("maxCurve")), "scale": [scalar, scalar]}),
        3 => json!({"min": [1.0], "max": [1.0], "scale": [number(d, "minScalar", 0.0) * by, scalar]}),
        _ => json!({"min": [1.0], "max": [1.0], "scale": [scalar, scalar]}),
    }
}

fn mean(value: Option<&Serialized>) -> f32 {
    let c = curve(value, 1.0);
    let f = |v: &Value| v.as_f64().unwrap_or(0.0) as f32;
    0.5 * (f(&c["scale"][0]) * f(&c["min"][0]) + f(&c["scale"][1]) * f(&c["max"][0]))
}

fn colour(value: Option<&Serialized>) -> [f32; 4] {
    match value {
        Some(Serialized::Color(c)) => *c,
        _ => [1.0; 4],
    }
}

fn gradient_samples(value: Option<&Serialized>) -> Vec<[f32; 4]> {
    let Some(Serialized::Gradient(Gradient { mode, color_keys, alpha_keys })) = value else { return vec![[1.0; 4]] };
    let fixed = *mode == GradientMode::Fixed;
    let at = |keys: &[(f32, Vec<f32>)], t: f32| -> Vec<f32> {
        let Some(first) = keys.first() else { return vec![1.0; 3] };
        if t <= first.0 || keys.len() == 1 {
            return first.1.clone();
        }
        for k in 1..keys.len() {
            if t <= keys[k].0 {
                if fixed {
                    return keys[k].1.clone();
                }
                let span = keys[k].0 - keys[k - 1].0;
                let p = if span > 0.0 { (t - keys[k - 1].0) / span } else { 1.0 };
                return keys[k - 1].1.iter().zip(&keys[k].1).map(|(a, b)| a + (b - a) * p).collect();
            }
        }
        keys[keys.len() - 1].1.clone()
    };
    let colours: Vec<(f32, Vec<f32>)> = color_keys.iter().map(|k| (k.time, k.color.to_vec())).collect();
    let alphas: Vec<(f32, Vec<f32>)> = alpha_keys.iter().map(|k| (k.time, vec![k.alpha])).collect();
    let out: Vec<[f32; 4]> = (0..SAMPLES)
        .map(|i| {
            let t = i as f32 / (SAMPLES - 1) as f32;
            let c = at(&colours, t);
            let a = if alphas.is_empty() { 1.0 } else { at(&alphas, t)[0] };
            [c[0], c[1], c[2], a]
        })
        .collect();
    if out.iter().all(|c| c == &out[0]) { vec![out[0]] } else { out }
}

/// A MinMaxGradient: Unity's random colour picks a point of its gradient; its ends stand for it.
fn gradient(value: Option<&Serialized>) -> Value {
    let Some(Serialized::Struct(d)) = value else { return json!({"min": [[1.0, 1.0, 1.0, 1.0]], "max": [[1.0, 1.0, 1.0, 1.0]]}) };
    let lone = |key: &str| vec![colour(d.get(key))];
    match int(d, "minMaxState", 0) {
        1 => {
            let g = gradient_samples(d.get("maxGradient"));
            json!({"min": g, "max": g})
        }
        2 => json!({"min": lone("minColor"), "max": lone("maxColor")}),
        3 => json!({"min": gradient_samples(d.get("minGradient")), "max": gradient_samples(d.get("maxGradient"))}),
        4 => {
            let g = gradient_samples(d.get("maxGradient"));
            json!({"min": [g[0]], "max": [g[g.len() - 1]]})
        }
        _ => json!({"min": lone("maxColor"), "max": lone("maxColor")}),
    }
}

fn range(fields: &Fields, by: f32) -> Value {
    let v = match fields.get("range") {
        Some(Serialized::Vector2(v)) => *v,
        _ => [0.0, 1.0],
    };
    json!([v[0] * by, v[1] * by])
}

/// A Unity rotation by Euler degrees (applied Z, then X, then Y), in glTF's axes.
fn turn(degrees: Vec3) -> Quat {
    let r = degrees * std::f32::consts::PI / 180.0;
    let unity = Quat::from_euler(EulerRot::YXZ, r.y, r.x, r.z);
    Quat::from_xyzw(unity.x, -unity.y, -unity.z, unity.w).normalize()
}

fn shape(s: &Fields, scale: f32) -> Value {
    let kind = int(s, "type", 4);
    let (name, thickness) = SHAPES.iter().find(|(k, ..)| *k == kind).map_or(("point", None), |&(_, name, thickness)| (name, thickness));
    let rotation = turn(vector3(s, "m_Rotation", Vec3::ZERO));
    let place = Mat4::from_scale_rotation_translation(vector3(s, "m_Scale", Vec3::ONE) * scale, rotation, mirrored(vector3(s, "m_Position", Vec3::ZERO)) * scale);
    let mut out = json!({
        "type": name,
        "radius": number(s, "radius", 1.0),
        "thickness": thickness.unwrap_or_else(|| number(s, "radiusThickness", 1.0)),
        "angle": number(s, "angle", 25.0).to_radians(),
        "arc": number(s, "arc", 360.0).to_radians(),
        "matrix": place.to_cols_array(),
        "randomDirection": number(s, "randomDirectionAmount", 0.0),
        "spherical": number(s, "sphericalDirectionAmount", 0.0),
        "randomPosition": number(s, "randomPositionAmount", 0.0),
    });
    if matches!(kind, 8 | 9) {
        out["length"] = number(s, "length", 5.0).into();
    }
    out
}

fn declared_float(material: &Material, name: &str) -> Option<f32> {
    match material.declared.get(name)? {
        MaterialProperty::Float(value) => Some(*value),
        MaterialProperty::Int(value) => Some(*value as f32),
        _ => None,
    }
}

fn declared_colour(material: &Material, name: &str) -> Option<[f32; 4]> {
    match material.declared.get(name)? {
        MaterialProperty::Color(value) | MaterialProperty::Vector(value) => Some(*value),
        _ => None,
    }
}

/// The colour property a material tints by: a legacy particle shader's _TintColor, which it doubles, where it declares
/// no _Color.
fn tint_property(record: &Material) -> Option<&'static str> {
    ["_Color", "_TintColor", "_BaseColor"].into_iter().find(|name| declared_colour(record, name).is_some())
}

fn emits(record: &Material) -> bool {
    declared_float(record, "_EmissionEnabled") == Some(1.0) || record.keywords.iter().any(|k| k == "_EMISSION")
}

/// A particle material's texture, tint, emission and blend, blending by its _SrcBlend and _DstBlend
/// (UnityEngine.Rendering.BlendMode numbers): Unity's built-in particle materials resolve no blend state of their own.
fn material(record: &Material, texture_image: &dyn Fn(u32) -> Option<usize>) -> Value {
    let tint = tint_property(record);
    let colour = tint.and_then(|name| declared_colour(record, name)).unwrap_or([1.0; 4]);
    let factors = (declared_float(record, "_SrcBlend").map(|v| v as i64), declared_float(record, "_DstBlend").map(|v| v as i64));
    let cutout = (2450..2500).contains(&record.render_queue) || record.keywords.iter().any(|k| k == "_ALPHATEST_ON");
    let blend = match factors {
        (Some(5), Some(10)) => "alpha",
        (Some(1), Some(10)) => "premultiplied",
        (Some(5 | 1 | 4), Some(1)) => "add",
        (Some(2), Some(0)) | (Some(0), Some(3)) => "multiply",
        (Some(1), Some(0)) if cutout => "cutout",
        (Some(1), Some(0)) => "opaque",
        _ if record.blend.is_some() => "alpha",
        _ if cutout => "cutout",
        _ if record.render_queue >= 2500 => "alpha",
        _ => "opaque",
    };
    // A mesh shader reads no vertex colour, so the particle's own colour leaves it as it is.
    let untinted = matches!(record.shader, ShaderFamily::Poiyomi | ShaderFamily::Liltoon | ShaderFamily::Mtoon | ShaderFamily::Standard);
    let mut out = json!({"color": colour, "legacyTint": tint == Some("_TintColor"), "blend": blend, "untinted": untinted});
    if blend == "cutout" {
        out["cutoff"] = declared_float(record, "_Cutoff").unwrap_or(0.5).into();
    }
    if let Some(glow) = declared_colour(record, "_EmissionColor").filter(|_| emits(record)) {
        out["emission"] = json!([glow[0], glow[1], glow[2]]);
    }
    if let Some(MaterialProperty::Texture(texture)) = record.declared.get("_MainTex") {
        if let Some(image) = texture.texture.and_then(|t| texture_image(t.0)) {
            out["image"] = image.into();
            out["uv"] = json!([texture.tiling[0], texture.tiling[1], texture.offset[0], texture.offset[1]]);
        }
    }
    out
}

/// What import multiplied a system's fields by (its scale and simulation speed), which a clip's values take too.
struct Factors {
    size: f32,
    speed: f32,
    lifetime: f32,
    rate: f32,
    gravity: f32,
}

impl Factors {
    fn of(&self, field: ParticleField) -> f32 {
        match field {
            ParticleField::Size => self.size,
            ParticleField::Speed => self.speed,
            ParticleField::Lifetime => self.lifetime,
            ParticleField::Rate => self.rate,
            ParticleField::Gravity => self.gravity,
            _ => 1.0,
        }
    }
}

/// Reads `avatar`'s particle systems. `locals` is each node's rest local matrix and `parents` its parent, from which a
/// system's scale is read; `mesh` reads a glTF mesh as a mesh-mode renderer draws it and `texture_image` maps a glTF texture
/// to its image. Returns the extension `particles::parse`
/// reads and how the evaluator's outputs reach each system.
pub fn read(avatar: &AwAvatar, locals: &[Mat4], parents: &[Option<usize>], mesh: &dyn Fn(usize) -> Option<Value>, texture_image: &dyn Fn(u32) -> Option<usize>) -> (Value, Bindings) {
    let renderers: HashMap<u32, &avatar_core::model::Renderer> = avatar.renderers.iter().map(|r| (r.node.0, r)).collect();
    let by_node: HashMap<u32, usize> = avatar.particle_systems.iter().enumerate().map(|(at, s)| (s.node.0, at)).collect();
    let mut bindings = Bindings::default();
    let mut systems = Vec::new();
    let mut mesh_list: Vec<Value> = Vec::new();
    let mut mesh_of: HashMap<usize, Option<usize>> = HashMap::new();
    let mut swaps: HashMap<u32, Vec<u32>> = HashMap::new();
    for clip in &avatar.clips {
        for slot in clip.slot_curves.iter().filter(|slot| slot.slot == 0 && by_node.contains_key(&slot.renderer.0)) {
            let choices = swaps.entry(slot.renderer.0).or_default();
            for key in &slot.keys {
                if !choices.contains(&key.material.0) {
                    choices.push(key.material.0);
                }
            }
        }
    }
    let mut chosen = Vec::new();
    let mut factors = Vec::new();
    for (at, record) in avatar.particle_systems.iter().enumerate() {
        let node = record.node.0 as usize;
        let d = &record.system;
        let main = module(d, "InitialModule").cloned().unwrap_or_default();
        let mode = int(d, "scalingMode", 0);
        let world = int(d, "moveWithTransform", 0) == 1;
        let scale_of = |m: &Mat4| Mat3::from_mat4(*m).determinant().abs().cbrt();
        let lossy = if mode == 0 {
            std::iter::successors(Some(node), |&n| parents.get(n).copied().flatten()).map(|n| scale_of(&locals[n])).product()
        } else {
            scale_of(&locals[node])
        };
        let sized = if mode != 2 { lossy } else { 1.0 };
        let fast = number(d, "simulationSpeed", 1.0).max(0.001);
        let moving = if world { 1.0 } else { lossy } * fast;
        factors.push(Factors { size: sized, speed: moving, lifetime: 1.0 / fast, rate: fast, gravity: fast * fast });
        let mut out = json!({
            "node": node,
            "duration": number(d, "lengthInSec", 5.0) / fast,
            "loop": int(d, "looping", 1) == 1,
            "awake": int(d, "playOnAwake", 1) == 1,
            "world": world,
            "delay": mean(d.get("startDelay")) / fast,
            "max": int(&main, "maxNumParticles", 1000),
            "lifetime": curve(main.get("startLifetime"), 1.0 / fast),
            "speed": curve(main.get("startSpeed"), moving),
            "color": gradient(main.get("startColor")),
            "gravity": curve(main.get("gravityModifier"), fast * fast),
        });
        out["size"] = if int(&main, "size3D", 0) == 1 {
            json!([curve(main.get("startSize"), sized), curve(main.get("startSizeY"), sized), curve(main.get("startSizeZ"), sized)])
        } else {
            curve(main.get("startSize"), sized)
        };
        // Mirroring X turns rotations about Y and Z the other way.
        out["rotation"] = if int(&main, "rotation3D", 0) == 1 {
            json!([curve(main.get("startRotationX"), 1.0), curve(main.get("startRotationY"), -1.0), curve(main.get("startRotation"), -1.0)])
        } else {
            curve(main.get("startRotation"), -1.0)
        };
        if let Some(emission) = on(d, "EmissionModule") {
            out["rate"] = curve(emission.get("rateOverTime"), fast);
            out["distance"] = curve(emission.get("rateOverDistance"), 1.0);
            let bursts: Vec<Value> = match emission.get("m_Bursts") {
                Some(Serialized::Array(items)) => items
                    .iter()
                    .filter_map(|b| match b {
                        Serialized::Struct(b) => Some(json!({
                            "time": number(b, "time", 0.0) / fast,
                            "count": curve(b.get("countCurve"), 1.0),
                            "cycles": int(b, "cycleCount", 1),
                            "interval": number(b, "repeatInterval", 0.01) / fast,
                            "probability": number(b, "probability", 1.0),
                        })),
                        _ => None,
                    })
                    .collect(),
                _ => Vec::new(),
            };
            if !bursts.is_empty() {
                out["bursts"] = bursts.into();
            }
        }
        out["shape"] = match on(d, "ShapeModule") {
            Some(s) => shape(s, lossy),
            None => json!({"type": "point"}),
        };
        if let Some(v) = on(d, "VelocityModule") {
            out["velocity"] = json!({"x": curve(v.get("x"), -moving), "y": curve(v.get("y"), moving), "z": curve(v.get("z"), moving), "world": int(v, "inWorldSpace", 0) == 1});
        }
        if let Some(limit) = on(d, "ClampVelocityModule") {
            out["limit"] = json!({"speed": curve(limit.get("magnitude"), moving), "dampen": number(limit, "dampen", 1.0)});
        }
        if let Some(inherit) = on(d, "InheritVelocityModule") {
            out["inherit"] = curve(inherit.get("m_Curve"), 1.0);
        }
        if let Some(noise) = on(d, "NoiseModule") {
            out["noise"] = json!({"strength": curve(noise.get("strength"), moving), "frequency": number(noise, "frequency", 0.5) * fast});
        }
        if let Some(size) = on(d, "SizeModule") {
            out["sizeOverLife"] = if int(size, "separateAxes", 0) == 1 { json!([curve(size.get("curve"), 1.0), curve(size.get("y"), 1.0), curve(size.get("z"), 1.0)]) } else { curve(size.get("curve"), 1.0) };
        }
        if let Some(colour) = on(d, "ColorModule") {
            out["colorOverLife"] = gradient(colour.get("gradient"));
        }
        if let Some(spin) = on(d, "RotationModule") {
            out["spin"] = if int(spin, "separateAxes", 0) == 1 { json!([curve(spin.get("x"), fast), curve(spin.get("y"), -fast), curve(spin.get("curve"), -fast)]) } else { curve(spin.get("curve"), -fast) };
        }
        if let Some(by_speed) = on(d, "SizeBySpeedModule") {
            out["sizeBySpeed"] = json!({"size": curve(by_speed.get("curve"), 1.0), "range": range(by_speed, moving)});
        }
        if let Some(by_speed) = on(d, "ColorBySpeedModule") {
            out["colorBySpeed"] = json!({"color": gradient(by_speed.get("gradient")), "range": range(by_speed, moving)});
        }
        if let Some(subs) = on(d, "SubModule") {
            let list: Vec<Value> = match subs.get("subEmitters") {
                Some(Serialized::Array(items)) => items
                    .iter()
                    .filter_map(|s| {
                        let Serialized::Struct(s) = s else { return None };
                        let on = match int(s, "type", -1) {
                            0 => "birth",
                            2 => "death",
                            _ => return None,
                        };
                        let Some(Serialized::Node(emitter)) = s.get("emitter") else { return None };
                        let system = *by_node.get(&emitter.0)?;
                        let properties = int(s, "properties", 0);
                        let inherit: Vec<&str> = INHERITED.iter().enumerate().filter(|(bit, _)| properties & (1 << bit) != 0).map(|(_, p)| *p).collect();
                        Some(json!({"system": system, "on": on, "inherit": inherit}))
                    })
                    .collect(),
                _ => Vec::new(),
            };
            if !list.is_empty() {
                out["subEmitters"] = list.into();
            }
        }

        let r = &record.renderer;
        let renderer = renderers.get(&record.node.0);
        let mut choices: Vec<u32> = renderer.and_then(|r| r.materials.first()).map(|m| vec![m.0]).unwrap_or_default();
        for &swap in swaps.get(&record.node.0).into_iter().flatten() {
            if !choices.contains(&swap) {
                choices.push(swap);
            }
        }
        choices.retain(|&m| avatar.materials.get(m as usize).is_some());
        let materials: Vec<Value> = choices.iter().map(|&m| material(&avatar.materials[m as usize], texture_image)).collect();
        let pivot = mirrored(vector3(r, "m_Pivot", Vec3::ZERO));
        let render_mode = (int(r, "m_RenderMode", 0).clamp(0, MODES.len() as i64 - 1)) as usize;
        let mut renderer_out = json!({
            "draw": !materials.is_empty(),
            "mode": MODES[render_mode],
            "align": ALIGNS[(int(r, "m_RenderAlignment", 0).clamp(0, ALIGNS.len() as i64 - 1)) as usize],
            "pivot": pivot.to_array(),
            "length": number(r, "m_LengthScale", 2.0),
            "velocityScale": number(r, "m_VelocityScale", 0.0),
            "maxSize": number(r, "m_MaxParticleSize", 0.5),
            "materials": materials,
        });
        if MODES[render_mode] == "mesh" {
            let mesh = match r.get("m_Mesh") {
                Some(Serialized::Mesh(index)) => *mesh_of.entry(index.0 as usize).or_insert_with(|| {
                    let read = mesh(index.0 as usize)?;
                    mesh_list.push(read);
                    Some(mesh_list.len() - 1)
                }),
                _ => None,
            };
            match mesh {
                Some(mesh) => renderer_out["mesh"] = mesh.into(),
                None => renderer_out["draw"] = false.into(),
            }
        }
        out["renderer"] = renderer_out;
        systems.push(out);

        let active = std::iter::successors(Some(node), |&n| parents.get(n).copied().flatten()).all(|n| avatar.nodes.get(n).is_some_and(|record| record.active));
        bindings.rest.push((active, renderer.is_some_and(|r| r.enabled)));
        chosen.push(choices.iter().map(|&m| &avatar.materials[m as usize]).collect::<Vec<_>>());
        if choices.len() > 1 {
            bindings.slots.insert(record.node.0, Slot::new(at, choices));
        }
    }

    for clip in &avatar.clips {
        for c in &clip.curves {
            match &c.binding {
                Binding::ParticleSystem { node, property } => {
                    let Some(&at) = by_node.get(&node.0) else { continue };
                    if let Some(effect) = system_effect(&avatar.particle_systems[at].system, at, property) {
                        let by = factors[at].of(effect.field);
                        bindings.properties.entry(node.0).or_default().insert(property.clone(), Bound::new(effect, by, Vec::new()));
                    }
                }
                Binding::MaterialProperty { node, property } => {
                    let Some(&at) = by_node.get(&node.0) else { continue };
                    let Some((name, channel)) = property.rsplit_once('.') else { continue };
                    let Some(channel) = channel_of(channel) else { continue };
                    let (field, reads): (ParticleField, &dyn Fn(&Material) -> bool) = match name {
                        "_EmissionColor" if channel < 3 => (ParticleField::Emission, &|m| emits(m) && declared_colour(m, name).is_some()),
                        "_Color" | "_TintColor" | "_BaseColor" => (ParticleField::Tint, &|m| tint_property(m) == Some(name)),
                        _ => continue,
                    };
                    // Unity animates a property only on a material whose shader declares and uses it.
                    let materials: Vec<usize> = chosen[at].iter().enumerate().filter(|(_, m)| reads(m)).map(|(at, _)| at).collect();
                    if !materials.is_empty() {
                        let bound = Bound::new(ParticleEffect { system: at, field, end: End::Both, channel }, 1.0, materials);
                        bindings.properties.entry(node.0).or_default().insert(property.clone(), bound);
                    }
                }
                _ => {}
            }
        }
    }
    let extension = json!({"systems": systems, "meshes": mesh_list});
    (extension, bindings)
}

fn channel_of(name: &str) -> Option<usize> {
    ["r", "g", "b", "a"].iter().position(|channel| *channel == name)
}

/// The effect a clip curve on a ParticleSystem's serialized `property` has, or none for one the overlay does not draw:
/// which end of the value it sets follows from the MinMaxCurve or MinMaxGradient's mode (Unity's minMaxState).
fn system_effect(system: &Fields, at: usize, property: &str) -> Option<ParticleEffect> {
    let parts: Vec<&str> = property.split('.').collect();
    let state = |module: &str, name: &str| module_state(system, module, name);
    if let ["InitialModule", "startColor", end @ ("maxColor" | "minColor"), channel] = parts[..] {
        let channel = channel_of(channel)?;
        let end = match (state("InitialModule", "startColor")?, end) {
            (0, "maxColor") => End::Both,
            (2, "maxColor") => End::Max,
            (2, "minColor") => End::Min,
            _ => return None,
        };
        return Some(ParticleEffect { system: at, field: ParticleField::Color, end, channel });
    }
    let [owner, name, part] = parts[..] else { return None };
    let (_, field) = FIELDS.iter().find(|(key, _)| *key == format!("{owner}.{name}"))?;
    let main = module(system, "InitialModule")?;
    let shown = match field {
        ParticleField::Rate | ParticleField::Distance => on(system, "EmissionModule").is_some(),
        ParticleField::Size => int(main, "size3D", 0) != 1,
        _ => true,
    };
    if !shown {
        return None;
    }
    // Unity's scalar is a two-constant range's upper end, and every other mode's whole multiplier.
    let end = match (state(owner, name)?, part) {
        (3, "scalar") => End::Max,
        (3, "minScalar") => End::Min,
        (0..=2, "scalar") => End::Both,
        _ => return None,
    };
    Some(ParticleEffect { system: at, field: *field, end, channel: 0 })
}

fn module_state(system: &Fields, module_name: &str, name: &str) -> Option<i64> {
    Some(int(module(module(system, module_name)?, name)?, "minMaxState", 0))
}
