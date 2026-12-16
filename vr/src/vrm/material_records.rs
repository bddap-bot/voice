//! An exporter file's material records as the overlay draws them: each material's looks (lighting, decals, matcaps,
//! emission, theme colours), its colour adjustment and outline, read from its shader family's own properties, in
//! place of the atlas regions a converter laid them in.

use super::expressions::{AudioLink, Circle, Decal, DecalBlend, Emission, HueShift, Lighting, Look, Looks, Mapping, Matcap, Rim, RimShade, SecondShadow, Shadow, ShadowEdge, Theme};
use super::{hue, linear_to_srgb, srgb_to_linear, Image};
use avatar_core::model::{Material as Record, MaterialProperty, ShaderFamily};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

/// The widest a layer baked from a material's textures (an emission map, a mask, a decal, an outline) is carried at.
const LAYER: u32 = 1024;
/// The side each matcap is carried at, as the converter carried them.
const MATCAP: u32 = 256;
/// The points a Toon Standard ramp is held at.
const RAMP: usize = 16;

/// What a material draws beyond its base colour, texture, alpha and render state.
#[derive(Default)]
pub struct Layers {
    /// Its entry in `Looks::materials`; none for a material lit by angle with no look.
    pub look: Option<usize>,
    /// Its emission map times its masks, sRGB, over the material's UV; white where it has neither.
    pub emission: Option<Image>,
    /// Each matcap slot's mask in its own channel, over the material's UV; white where none masks it.
    pub matcap_mask: Option<Image>,
    /// Its main texture tinted by its colour, with what its shader lays over the albedo before light (a detail map, a
    /// hue shift, a colour adjustment) laid in: its base colour is then white.
    pub base: Option<Image>,
    pub outline: Option<Outline>,
    /// lilToon's shade colours where its lighting has a toon shadow.
    pub shades: Option<Shades>,
}

/// lilToon's first shade colour over the material's UV, sRGB, its alpha the shadow's strength mask, and its second
/// where the shadow has a second band; both at the laid albedo's size.
#[derive(Clone, Debug)]
pub struct Shades {
    pub first: Image,
    pub second: Option<Image>,
}

/// A toon outline `width` wide in the model's units: its layer's RGB the hull's colour, its alpha the width's share
/// there.
pub struct Outline {
    pub width: f32,
    pub layer: Image,
}

/// The avatar's material records with the values its animator holds their properties at on its first frame, for
/// the renderers that draw them and the shaders that declare them: Unity draws a material at rest as its default
/// animation state sets it.
pub fn at_rest(avatar: &avatar_core::Avatar) -> Vec<Record> {
    use avatar_core::evaluate::{Evaluator, Input};
    let mut records = avatar.model.materials.clone();
    let mut evaluator = match Evaluator::new(avatar) {
        Ok(evaluator) => evaluator,
        Err(error) => {
            tracing::warn!("materials at rest: {error:?}; drawn as saved");
            return records;
        }
    };
    let output = evaluator.evaluate(&Input { dt: 1.0 / 90.0, root: avatar_core::physbones::Transform::IDENTITY, poses: &[], held: &[], senders: &[], hands: &[], sockets: &[] });
    for (node, bound, value) in &output.materials {
        let (name, component) = component(bound);
        for renderer in avatar.model.renderers.iter().filter(|renderer| renderer.node.0 == *node) {
            for material in &renderer.materials {
                let Some(record) = records.get_mut(material.0 as usize) else { continue };
                // A locked shader holds what it does not declare as a constant, which no animated value reaches.
                let Some(declared) = record.declared.get(name).cloned() else { continue };
                let mut set = declared;
                match (&mut set, component) {
                    (MaterialProperty::Color(vector) | MaterialProperty::Vector(vector), Some(at)) => vector[at] = *value,
                    (MaterialProperty::Int(held), None) => *held = value.round() as i32,
                    (MaterialProperty::Float(held), None) => *held = *value,
                    _ => continue,
                }
                record.properties.insert(name.to_owned(), set.clone());
                record.declared.insert(name.to_owned(), set);
            }
        }
    }
    records
}

/// A bound material property's name, and the component it binds of a colour or vector: `_Color.a` is `_Color`'s 3.
pub fn component(bound: &str) -> (&str, Option<usize>) {
    match bound.rsplit_once('.') {
        Some((name, axis)) if axis.len() == 1 && "xrygzbwa".contains(axis) => (name, "xrygzbwa".find(axis).map(|at| at / 2)),
        _ => (bound, None),
    }
}

/// Every record's layers, in record order, and the looks they name; `texture` decodes a glTF texture's image.
pub fn read(records: &[Record], texture: &dyn Fn(u32) -> Option<Image>) -> (Looks, Vec<Layers>) {
    let decoded = RefCell::new(HashMap::new());
    let mut looks = Looks { index: None, materials: Vec::new(), decals: Vec::new(), matcaps: Vec::new(), matcap_masks: None, emission: None, clearcoat_maps: Vec::new(), clearcoat_fallbacks: Vec::new(), shades: Vec::new(), rim_tint: None };
    let mut matcaps: Vec<u32> = Vec::new();
    // A decoded texture is dropped after the last record that names it, so the records' textures are never all held at once.
    let mut readers: HashMap<u32, usize> = HashMap::new();
    for record in records {
        for texture in textures(record) {
            *readers.entry(texture).or_default() += 1;
        }
    }
    let layers = records
        .iter()
        .map(|record| {
            let layers = (|| {
                let m = Properties { record, texture, decoded: &decoded };
                let mut layers = Layers { base: m.albedo(), outline: m.outline(), ..Layers::default() };
                let lighting = m.lighting();
                if let (Lighting::Flat { shadow: Some(shadow), .. }, Some(base)) = (&lighting, &layers.base) {
                    layers.shades = Some(Shades { first: m.liltoon_shade(base, false), second: shadow.second.as_ref().map(|_| m.liltoon_shade(base, true)) });
                }
                let decals = [0, 1, 2, 3].map(|slot| m.decal(slot, &mut looks.decals));
                let matcap = [0, 1, 2, 3].map(|slot| m.matcap(slot));
                let audio_link = m.audio_link();
                let emission = m.emission(audio_link.as_ref().is_some_and(|heard| heard.terms.emission.is_some()));
                if decals.iter().all(Option::is_none) && matcap.iter().all(Option::is_none) && emission.is_none() && matches!(lighting, Lighting::Lit { ramp: None, cap: None, .. }) {
                    return layers;
                }
                let mut themes: [Option<Theme>; 4] = Default::default();
                for slot in matcap.iter().flatten().filter_map(|(matcap, _, _)| matcap.theme).chain(emission.as_ref().and_then(|(emission, _, _)| emission.theme)) {
                    themes[slot] = Some(m.theme(slot));
                }
                let mut masks: Option<Vec<u8>> = None;
                let size = m.layer_size(&matcap.iter().flatten().filter_map(|(_, mask, _)| mask.as_ref()).map(|mask| mask.property).collect::<Vec<_>>());
                let matcaps_drawn = matcap.map(|slot_matcap| slot_matcap.map(|(mut matcap, mask, image)| {
                    if let Some(mask) = mask {
                        let cover = m.mask(&mask, size);
                        let channel = masks.get_or_insert_with(|| vec![255; (size.0 * size.1 * 4) as usize]);
                        let slot = mask.slot;
                        for (texel, value) in cover.into_iter().enumerate() {
                            channel[texel * 4 + slot] = value;
                        }
                    }
                    matcap.texture = image.map(|slot| {
                        let at = matcaps.iter().position(|&known| known == slot.texture).unwrap_or_else(|| {
                            matcaps.push(slot.texture);
                            looks.matcaps.push(resized(&slot.image, MATCAP));
                            matcaps.len() - 1
                        });
                        at as u32
                    });
                    matcap
                }));
                layers.matcap_mask = masks.map(|rgba| Image { width: size.0, height: size.1, rgba });
                let follows = emission.as_ref().is_some_and(|(_, _, follows)| *follows);
                let emission = emission.map(|(emission, map, _)| {
                    layers.emission = map;
                    emission
                });
                let audio_link = audio_link
                    .map(|mut heard| {
                        if !follows {
                            heard.terms.emission = None;
                        }
                        for (terms, drawn) in heard.terms.matcaps.iter_mut().zip(&matcaps_drawn) {
                            if drawn.is_none() {
                                *terms = None;
                            }
                        }
                        heard
                    })
                    .filter(|heard| heard.terms.emission.is_some() || heard.terms.matcaps.iter().any(Option::is_some));
                looks.materials.push(Look { rect: [0.0, 0.0, 1.0, 1.0], decals, matcaps: matcaps_drawn, emission, lighting, rim: m.rim(), rim_shade: m.rim_shade(), themes, clearcoat: None, audio_link });
                layers.look = Some(looks.materials.len() - 1);
                layers
            })();
            for texture in textures(record) {
                let left = readers.get_mut(&texture).expect("every named texture is counted");
                *left -= 1;
                if *left == 0 {
                    decoded.borrow_mut().remove(&texture);
                }
            }
            layers
        })
        .collect();
    (looks, layers)
}

/// The textures a record's properties name, each once.
fn textures(record: &Record) -> std::collections::BTreeSet<u32> {
    record.properties.values().chain(record.declared.values()).filter_map(|property| match property {
        MaterialProperty::Texture(texture) => Some(texture.texture?.0),
        _ => None,
    }).collect()
}

struct Properties<'a> {
    record: &'a Record,
    texture: &'a dyn Fn(u32) -> Option<Image>,
    decoded: &'a RefCell<HashMap<u32, Option<Rc<Image>>>>,
}

/// A texture a property samples, with its tiling and offset in Unity's UV.
#[derive(Clone)]
struct Slot {
    texture: u32,
    image: Rc<Image>,
    tiling: [f32; 2],
    offset: [f32; 2],
}

/// A Poiyomi mask: the texture property, its channel, its inversion and the global mask blended into it.
struct Mask {
    property: &'static str,
    channel: usize,
    invert: bool,
    global: Option<(Option<Slot>, usize)>,
    blend: usize,
    slot: usize,
}

fn number(property: Option<&MaterialProperty>) -> Option<f32> {
    match property? {
        MaterialProperty::Float(value) => Some(*value),
        MaterialProperty::Int(value) => Some(*value as f32),
        _ => None,
    }
}

impl<'a> Properties<'a> {
    fn property(&self, name: &str) -> Option<&'a MaterialProperty> {
        self.record.properties.get(name).or_else(|| self.record.declared.get(name))
    }

    fn float(&self, name: &str, otherwise: f32) -> f32 {
        number(self.property(name)).unwrap_or(otherwise)
    }

    /// The value of `name` under the name a locked shader declares it by: one it keeps animatable carries the
    /// material's suffix.
    fn saved(&self, name: &str, otherwise: f32) -> f32 {
        let prefix = format!("{name}_");
        self.record.declared.keys().filter(|declared| declared.starts_with(&prefix)).find_map(|declared| number(self.property(declared))).unwrap_or_else(|| self.float(name, otherwise))
    }

    /// Whether a locked shader keeps `name` animatable, so a clip moves it.
    fn animated(&self, name: &str) -> bool {
        let prefix = format!("{name}_");
        self.record.declared.keys().any(|declared| declared.starts_with(&prefix))
    }

    fn colour(&self, name: &str, otherwise: [f32; 4]) -> [f32; 4] {
        match self.property(name) {
            Some(MaterialProperty::Color(colour) | MaterialProperty::Vector(colour)) => *colour,
            _ => otherwise,
        }
    }

    /// A colour property as the shader reads it, in a linear-light project.
    fn linear(&self, name: &str, otherwise: [f32; 4]) -> [f32; 4] {
        let [r, g, b, a] = self.colour(name, otherwise);
        [srgb_to_linear(r), srgb_to_linear(g), srgb_to_linear(b), a]
    }

    fn slot(&self, name: &str) -> Option<Slot> {
        match self.property(name)? {
            MaterialProperty::Texture(texture) => Some(Slot { texture: texture.texture?.0, image: self.image(texture.texture?.0).filter(|image| image.width > 0 && image.height > 0)?, tiling: texture.tiling, offset: texture.offset }),
            _ => None,
        }
    }

    fn image(&self, texture: u32) -> Option<Rc<Image>> {
        self.decoded.borrow_mut().entry(texture).or_insert_with(|| (self.texture)(texture).map(Rc::new)).clone()
    }

    fn poiyomi(&self) -> bool {
        self.record.shader == ShaderFamily::Poiyomi
    }

    fn liltoon(&self) -> bool {
        self.record.shader == ShaderFamily::Liltoon
    }

    /// Whether the shader compiles the feature `keyword` gates: lilToon Multi under its keyword, every other always.
    fn compiled(&self, keyword: &str) -> bool {
        !self.record.shader_name.contains("Multi") || self.record.keywords.iter().any(|known| known == keyword)
    }

    fn rim(&self) -> Option<Rim> {
        if self.liltoon() { self.liltoon_rim() } else { None }
    }

    fn rim_shade(&self) -> Option<RimShade> {
        if self.liltoon() { self.liltoon_rim_shade() } else { None }
    }

    /// lilToon's rim light where it is on, adds and is untextured, shaped by the view alone.
    fn liltoon_rim(&self) -> Option<Rim> {
        if self.float("_UseRim", 0.0) == 0.0 || !self.compiled("_METALLICGLOSSMAP") || self.compiled("GEOM_TYPE_LEAF") && self.float("_RimDirStrength", 0.0) != 0.0 {
            return None;
        }
        if self.float("_RimBlendMode", 1.0) != 1.0 || self.slot("_RimColorTex").is_some() {
            return None;
        }
        let [r, g, b, a] = self.linear("_RimColor", [0.66, 0.5, 0.48, 1.0]);
        Some(Rim {
            color: [r, g, b],
            strength: a,
            main: self.float("_RimMainStrength", 0.0),
            border: self.float("_RimBorder", 0.5),
            blur: self.float("_RimBlur", 0.65),
            power: self.float("_RimFresnelPower", 3.5),
            lit: self.float("_RimEnableLighting", 1.0),
            shadow_mask: self.float("_RimShadowMask", 0.5),
            backface: self.float("_RimBackfaceMask", 1.0) <= 0.0,
        })
    }

    /// lilToon's rim shade where it is on and unmasked.
    fn liltoon_rim_shade(&self) -> Option<RimShade> {
        if self.float("_UseRimShade", 0.0) == 0.0 || !self.compiled("AUTO_KEY_VALUE") || self.slot("_RimShadeMask").is_some() {
            return None;
        }
        if self.record.shader_name.contains("Gem") || self.record.shader_name.contains("Multi") && self.float("_TransparentMode", 0.0) == 6.0 {
            return None;
        }
        let [r, g, b, a] = self.linear("_RimShadeColor", [0.5, 0.5, 0.5, 1.0]);
        Some(RimShade { color: [r, g, b], strength: a, border: self.float("_RimShadeBorder", 0.5), blur: self.float("_RimShadeBlur", 1.0), power: self.float("_RimShadeFresnelPower", 1.0) })
    }

    /// lilToon's outline pass: its colour times its texture, as wide as its width mask's red says.
    fn liltoon_outline(&self) -> Option<Outline> {
        let width = self.float("_OutlineWidth", 0.08) / 100.0;
        if !self.record.shader_name.contains("Outline") || width <= 0.0 {
            return None;
        }
        let colour = self.linear("_OutlineColor", [0.6, 0.56, 0.73, 1.0]);
        let size = self.layer_size(&["_MainTex", "_OutlineTex", "_OutlineWidthMask"]);
        let texture = over(size, self.slot("_OutlineTex").as_ref());
        let mask = over(size, self.slot("_OutlineWidthMask").as_ref());
        let rgba = texture.iter().zip(&mask).flat_map(|(texel, mask)| [0, 1, 2].map(|k| (linear_to_srgb((colour[k] * srgb_to_linear(texel[k])).clamp(0.0, 1.0)) * 255.0).round() as u8).into_iter().chain([(mask[0] * 255.0).round() as u8])).collect();
        Some(Outline { width, layer: Image { width: size.0, height: size.1, rgba } })
    }

    /// lilToon's first emission, added after light as its colour times its map and blend mask by its blend, where it
    /// is on and glows still over UV0.
    fn liltoon_emission(&self) -> Option<(Emission, Option<Image>, bool)> {
        if self.float("_UseEmission", 0.0) == 0.0 || !self.compiled("_EMISSION") {
            return None;
        }
        let spin = self.colour("_EmissionMap_ScrollRotate", [0.0; 4]);
        let blink = self.colour("_EmissionBlink", [0.0, 0.0, std::f32::consts::PI, 0.0]);
        let still = ["_EmissionMap_UVMode", "_EmissionUseGrad", "_EmissionParallaxDepth", "_EmissionFluorescence"].iter().all(|name| self.float(name, 0.0) == 0.0);
        if !still || spin != [0.0; 4] || blink[0] != 0.0 || self.float("_EmissionBlendMode", 1.0) != 1.0 {
            return None;
        }
        let [r, g, b, a] = self.linear("_EmissionColor", [1.0; 4]);
        let strength = self.float("_EmissionBlend", 1.0);
        if (r.max(g).max(b) * a == 0.0) || strength == 0.0 {
            return None;
        }
        let (map, mask) = (self.slot("_EmissionMap"), self.slot("_EmissionBlendMask"));
        let image = (map.is_some() || mask.is_some()).then(|| {
            let size = self.layer_size(&["_EmissionMap", "_EmissionBlendMask"]);
            let cover = over(size, mask.as_ref());
            let rgba = over(size, map.as_ref()).iter().zip(&cover).flat_map(|(texel, cover)| [0, 1, 2].map(|k| (linear_to_srgb(srgb_to_linear(texel[k]) * texel[3] * cover[0]) * 255.0).round() as u8).into_iter().chain([255])).collect();
            Image { width: size.0, height: size.1, rgba }
        });
        Some((Emission { color: [r * a, g * a, b * a], strength, hue: 0.0, shifts_hue: false, theme: None }, image, false))
    }

    /// lilToon's toon shadow where it is on and shaded by the light's angle against a border; None where it is off or
    /// masked, coloured or bordered in a way the shader does not draw.
    fn liltoon_shadow(&self) -> Option<Shadow> {
        if self.float("_UseShadow", 0.0) == 0.0 || !self.compiled("_REQUIRE_UV2") {
            return None;
        }
        let shift = self.colour("_ShadowAOShift", [1.0, 0.0, 1.0, 0.0]);
        if self.float("_ShadowMaskType", 0.0) != 0.0 || self.float("_ShadowColorType", 0.0) == 1.0 || shift[0] + shift[1] < 1.0 || self.slot("_ShadowBorderMask").is_some() || self.slot("_ShadowBlurMask").is_some() {
            return None;
        }
        let second = self.linear("_Shadow2ndColor", [0.68, 0.66, 0.79, 1.0]);
        let edge = self.linear("_ShadowBorderColor", [1.0, 0.1, 0.0, 1.0]);
        Some(Shadow {
            border: self.float("_ShadowBorder", 0.5),
            blur: self.float("_ShadowBlur", 0.1),
            strength: self.float("_ShadowStrength", 1.0),
            second: (second[3] != 0.0).then(|| SecondShadow { border: self.float("_Shadow2ndBorder", 0.15), blur: self.float("_Shadow2ndBlur", 0.1), weight: second[3] }),
            edge: (edge[0] + edge[1] + edge[2] != 0.0).then(|| ShadowEdge { color: [edge[0], edge[1], edge[2]], range: self.float("_ShadowBorderRange", 0.08) }),
        })
    }

    /// lilToon's first (or `second`) shade colour over `albedo`, the material's laid albedo: the albedo under the
    /// shadow colour texture by its alpha, tinted by the shadow colour and by the albedo as far as _ShadowMainStrength
    /// says, with _ShadowStrengthMask's red in the first's alpha.
    fn liltoon_shade(&self, albedo: &Image, second: bool) -> Image {
        let n = if second { "2nd" } else { "" };
        let size = (albedo.width, albedo.height);
        let laid = self.slot(&format!("_Shadow{n}ColorTex")).map(|slot| over(size, Some(&slot)));
        let strength = (!second).then(|| self.slot("_ShadowStrengthMask")).flatten().map(|slot| over(size, Some(&slot)));
        let colour = self.linear(&format!("_Shadow{n}Color"), if second { [0.68, 0.66, 0.79, 1.0] } else { [0.82, 0.76, 0.85, 1.0] });
        let main = self.float("_ShadowMainStrength", 0.0);
        let rgba = albedo
            .rgba
            .chunks_exact(4)
            .enumerate()
            .flat_map(|(at, texel)| {
                let rgb = [0, 1, 2].map(|k| {
                    let a = srgb_to_linear(texel[k] as f32 / 255.0);
                    let under = laid.as_ref().map_or(a, |laid| a + (srgb_to_linear(laid[at][k]) - a) * laid[at][3]);
                    let x = under * colour[k];
                    (linear_to_srgb((x + (x * a - x) * main).clamp(0.0, 1.0)) * 255.0).round() as u8
                });
                rgb.into_iter().chain([strength.as_ref().map_or(255, |strength| (strength[at][0] * 255.0).round() as u8)])
            })
            .collect();
        Image { width: albedo.width, height: albedo.height, rgba }
    }

    /// lilToon's 2nd or 3rd main texture where it lies over UV0 as a plain layer: its colour in linear light and blend
    /// mode (normal, add, screen, multiply), or None where it is off or placed in a way not laid here.
    fn liltoon_layer(&self, n: &str) -> Option<LayerTexture> {
        let p = format!("_Main{n}Tex");
        let keyword = if n == "2nd" { "_COLORADDSUBDIFF_ON" } else { "_COLORCOLOR_ON" };
        if self.float(&format!("_UseMain{n}Tex"), 0.0) == 0.0 || !self.compiled(keyword) {
            return None;
        }
        let plain = [format!("{p}_UVMode"), format!("{p}Angle"), format!("{p}ShouldCopy"), format!("{p}ShouldFlipCopy"), format!("{p}IsLeftOnly"), format!("{p}IsRightOnly"), format!("{p}ShouldFlipMirror"), format!("{p}IsMSDF"), format!("{p}_Cull")]
            .iter()
            .all(|name| self.float(name, 0.0) == 0.0);
        let mode = self.float(&format!("{p}BlendMode"), 0.0) as usize;
        let blend = [LayerBlend::Normal, LayerBlend::Add, LayerBlend::Screen, LayerBlend::Multiply].get(mode).copied().filter(|_| plain)?;
        Some(LayerTexture { colour: self.linear(&format!("_Color{n}"), [1.0; 4]), blend, decal: self.float(&format!("{p}IsDecal"), 0.0) != 0.0 })
    }

    /// lilToon's 2nd and 3rd main textures blended over the tinted albedo `c` at `size` in linear light, as lilToon lays
    /// them before light.
    fn liltoon_layers(&self, size: (u32, u32), c: &mut [[f32; 3]]) -> bool {
        let mut laid = false;
        for n in ["2nd", "3rd"] {
            let Some(LayerTexture { colour, blend, decal }) = self.liltoon_layer(n) else { continue };
            let slot = self.slot(&format!("_Main{n}Tex"));
            let layer = over(size, slot.as_ref());
            let mask = over(size, self.slot(&format!("_Main{n}BlendMask")).as_ref());
            let (tiling, offset) = slot.as_ref().map_or(([1.0; 2], [0.0; 2]), |slot| (slot.tiling, slot.offset));
            for (at, texel) in c.iter_mut().enumerate() {
                let (x, y) = (at as u32 % size.0, at as u32 / size.0);
                let (u, v) = ((x as f32 + 0.5) / size.0 as f32, 1.0 - (y as f32 + 0.5) / size.1 as f32);
                let (lu, lv) = (u * tiling[0] + offset[0], v * tiling[1] + offset[1]);
                if decal && !((0.0..=1.0).contains(&lu) && (0.0..=1.0).contains(&lv)) {
                    continue;
                }
                let alpha = layer[at][3] * colour[3] * mask[at][0];
                if alpha <= 0.0 {
                    continue;
                }
                *texel = [0, 1, 2].map(|k| {
                    let (d, s) = (texel[k], srgb_to_linear(layer[at][k]) * colour[k]);
                    let blended = match blend {
                        LayerBlend::Normal => s,
                        LayerBlend::Add => d + s,
                        LayerBlend::Screen => (d + s - d * s).max(d),
                        LayerBlend::Multiply => d * s,
                    };
                    d + (blended - d) * alpha
                });
                laid = true;
            }
        }
        laid
    }

    fn toon_standard(&self) -> bool {
        self.record.shader_name == "VRChat/Mobile/Toon Standard"
    }

    /// The size a layer over the material's UV is baked at: the largest of the textures it reads, at most LAYER.
    fn layer_size(&self, properties: &[&str]) -> (u32, u32) {
        let (width, height) = properties.iter().filter_map(|property| self.slot(property)).fold((1, 1), |(width, height), slot| (width.max(slot.image.width), height.max(slot.image.height)));
        let scale = (LAYER as f32 / width.max(height) as f32).min(1.0);
        (((width as f32 * scale) as u32).max(1), ((height as f32 * scale) as u32).max(1))
    }

    fn lighting(&self) -> Lighting {
        if self.poiyomi() && self.flat_poiyomi() {
            return Lighting::Flat { cap: self.capped().then(|| self.saved("_LightingCap", 1.0)), shadow: None };
        }
        if self.record.shader_name == "VRChat/Mobile/Toon Lit" {
            return Lighting::Flat { cap: None, shadow: None };
        }
        if self.liltoon() {
            return Lighting::Flat { cap: Some(self.float("_LightMaxLimit", 1.0)), shadow: self.liltoon_shadow() };
        }
        if self.toon_standard() {
            return Lighting::Lit { ramp: Some(self.ramp()), shadow_tint: self.saved("_ShadowAlbedo", 0.5), cap: (self.saved("_LimitBrightness", 1.0) != 0.0).then_some(1.0) };
        }
        Lighting::Lit { ramp: None, shadow_tint: 0.0, cap: None }
    }

    fn capped(&self) -> bool {
        self.saved("_LightingCapEnabled", 1.0) != 0.0
    }

    /// Whether Poiyomi lights the material as its Flat lighting does: Flat itself, or Multilayer Math or Skin, whose
    /// shade takes the place of the direct light only by Shadow Strength, where that is none or the shade keeps the
    /// light whole.
    fn flat_poiyomi(&self) -> bool {
        let mode = self.float("_LightingMode", 0.0);
        if mode == 5.0 {
            return true;
        }
        if mode != 1.0 && mode != 3.0 {
            return false;
        }
        if self.saved("_ShadowStrength", 1.0) == 0.0 {
            return true;
        }
        if mode == 1.0 { self.untinted() } else { self.skin_shade_covers_light() }
    }

    fn untinted(&self) -> bool {
        if self.saved("_LightingIgnoreAmbientColor", 1.0) != 1.0 || self.saved("_ShadowMainStrength", 0.0) != 0.0 {
            return false;
        }
        ["", "2nd", "3rd"].iter().all(|layer| {
            let tint = self.colour(&format!("_Shadow{layer}Color"), if layer.is_empty() { [0.7, 0.75, 0.85, 1.0] } else { [0.0; 4] });
            tint[3] <= 0.0 || tint[..3] == [1.0; 3] && self.slot(&format!("_Shadow{layer}ColorTex")).is_none()
        })
    }

    fn skin_shade_covers_light(&self) -> bool {
        if self.saved("_LightingIgnoreAmbientColor", 1.0) != 1.0 || !self.capped() || self.slot("_LightingAOMaps").is_some() || self.float("_LightDataAOGlobalMaskR", 0.0) != 0.0 {
            return false;
        }
        let cap = self.saved("_LightingCap", 1.0);
        self.colour("_LightingShadowColor", [1.0; 4])[..3].iter().all(|&channel| channel >= cap)
    }

    /// Toon Standard's ramp brightness across its texture's middle row, Shadow Boost added; white where it has none.
    /// A ramp is a lookup table its importer reads as linear data, so its bytes are its levels.
    fn ramp(&self) -> Vec<f32> {
        let boost = self.saved("_ShadowBoost", 0.0);
        (0..RAMP)
            .map(|at| {
                let level = self.slot("_Ramp").map_or(1.0, |slot| {
                    let x = (at as f32 * (slot.image.width - 1) as f32 / (RAMP - 1) as f32).round() as u32;
                    let texel = &slot.image.rgba[((slot.image.height / 2 * slot.image.width + x) * 4) as usize..][..3];
                    texel.iter().map(|&byte| byte as f32 / 255.0).sum::<f32>() / 3.0
                });
                (level + boost).min(1.0)
            })
            .collect()
    }

    /// Poiyomi global theme colour `slot` at rest.
    fn theme(&self, slot: usize) -> Theme {
        let [r, g, b, _] = self.linear(&format!("_GlobalThemeColor{slot}"), [1.0; 4]);
        let exposure = r.max(g).max(b).max(1.0);
        let offset = |name: &str| self.saved(&format!("_GlobalTheme{name}{slot}"), 0.0);
        Theme { hsv: hsv([r / exposure, g / exposure, b / exposure]), exposure, hue: offset("Hue"), saturation: offset("Saturation"), value: offset("Value"), speed: offset("HueSpeed") }
    }

    /// The global mask `index` names (from one), as its texture and channel; None where it is off (no blend), and
    /// Err where it reads a view the layers cannot bake.
    fn global_mask(&self, index: f32) -> Result<Option<(Option<Slot>, usize)>, ()> {
        let index = index as i32;
        if index <= 0 {
            return Ok(None);
        }
        if self.float("_GlobalMaskOptionsEnable", 0.0) != 0.0 || ["Backface", "Camera", "Distance", "Mirror"].iter().any(|kind| self.float(&format!("_GlobalMaskModifiers{kind}Enable"), 0.0) != 0.0) {
            return Err(());
        }
        let property = format!("_GlobalMaskTexture{}", (index - 1) / 4);
        if self.float("_GlobalMaskTexturesEnable", 0.0) == 0.0 || self.slot(&property).is_none() {
            return Ok(Some((None, 0)));
        }
        if self.float(&format!("{property}UV"), 0.0) != 0.0 || self.float(&format!("{property}Split"), 0.0) != 0.0 || self.colour(&format!("{property}Pan"), [0.0; 4]) != [0.0; 4] {
            return Err(());
        }
        Ok(Some((self.slot(&property), ((index - 1) % 4) as usize)))
    }

    /// The mask's cover at `size` texels over the material's UV, a byte a texel.
    fn mask(&self, mask: &Mask, size: (u32, u32)) -> Vec<u8> {
        let source = over(size, self.slot(mask.property).as_ref());
        let global = mask.global.as_ref().map(|(slot, channel)| (over(size, slot.as_ref()), *channel));
        source
            .iter()
            .enumerate()
            .map(|(texel, sampled)| {
                let own = if mask.invert { 1.0 - sampled[mask.channel] } else { sampled[mask.channel] };
                let value = match &global {
                    Some((global, channel)) => mask_blend(own, global[texel][*channel], mask.blend),
                    None => own,
                };
                (value.clamp(0.0, 1.0) * 255.0).round() as u8
            })
            .collect()
    }

    fn masked(&self, property: &'static str, channel: &str, invert: &str, global: &str, slot: usize) -> Result<Option<Mask>, ()> {
        let blend = self.float(&format!("{global}BlendType"), 2.0) as usize;
        let global = self.global_mask(self.float(global, 0.0))?;
        let invert = self.float(invert, 0.0) != 0.0;
        if self.slot(property).is_none() && !invert && global.is_none() {
            return Ok(None);
        }
        Ok(Some(Mask { property, channel: (self.float(channel, 0.0) as usize).min(3), invert, global, blend, slot }))
    }

    /// Poiyomi matcap `slot` at rest and its mask; None where it is off or maps by a view not drawn here.
    fn matcap(&self, slot: usize) -> Option<(Matcap, Option<Mask>, Option<Slot>)> {
        let p = ["_Matcap", "_Matcap2", "_Matcap3", "_Matcap4"][slot];
        if !self.poiyomi() || self.float(&format!("{p}Enable"), 0.0) == 0.0 {
            return None;
        }
        let mode = self.float(&format!("{p}UVMode"), 1.0);
        if ![0.0, 1.0, 2.0].contains(&mode) || self.float(&format!("{p}Rotation"), 0.0) != 0.0 || self.colour(&format!("{p}Pan"), [0.0; 4]) != [0.0; 4] {
            return None;
        }
        let mask_property: &'static str = ["_MatcapMask", "_Matcap2Mask", "_Matcap3Mask", "_Matcap4Mask"][slot];
        let mask = self.masked(mask_property, &format!("{mask_property}Channel"), &format!("{mask_property}Invert"), &format!("{mask_property}GlobalMask"), slot).ok()?;
        let theme = (self.float(&format!("{p}ColorThemeIndex"), 0.0) as i32 - 1).clamp(-1, 3);
        let image = self.slot(p);
        let matcap = Matcap {
            texture: None,
            mode: if mode == 2.0 { Mapping::Reflection } else { Mapping::Normal },
            border: self.float(&format!("{p}Border"), 0.43),
            color: self.linear(&format!("{p}Color"), [1.0; 4]),
            intensity: self.saved(&format!("{p}Intensity"), 1.0),
            base_mix: self.float(&format!("{p}BaseColorMix"), 0.0),
            replace: self.saved(&format!("{p}Replace"), 1.0),
            multiply: self.saved(&format!("{p}Multiply"), 0.0),
            add: self.saved(&format!("{p}Add"), 0.0),
            screen: self.saved(&format!("{p}Screen"), 0.0),
            mixed: self.saved(&format!("{p}Mixed"), 0.0),
            light_add: self.float(&format!("{p}AddToLight"), 0.0),
            emission: self.float(&format!("{p}EmissionStrength"), 0.0),
            light_mask: self.float(&format!("{p}LightMask"), 0.0),
            hue: (self.float(&format!("{p}HueShiftEnabled"), 0.0) != 0.0).then(|| HueShift { shift: self.saved(&format!("{p}HueShift"), 0.0), space: self.float(&format!("{p}HueShiftColorSpace"), 0.0), select: self.float(&format!("{p}HueSelectOrShift"), 1.0) }),
            circle: (slot == 0 && self.float("_Matcap0CircleMaskEnabled", 0.0) != 0.0).then(|| Circle { border: self.float("_Matcap0CircleMaskBorder", 0.5), blur: self.float("_Matcap0CircleMaskBlur", 0.0) }),
            theme: (theme >= 0).then_some(theme as usize),
        };
        Some((matcap, mask, image))
    }

    /// Poiyomi decal `slot` spanning the material's UV, its image added to `decals`; None where it is off or placed,
    /// turned or masked in a way the look cannot draw.
    fn decal(&self, slot: usize, decals: &mut Vec<Image>) -> Option<Decal> {
        let n = if slot == 0 { String::new() } else { slot.to_string() };
        if !self.poiyomi() || self.float(&format!("_DecalEnabled{n}"), 0.0) == 0.0 {
            return None;
        }
        let blend = DecalBlend::try_from(self.float(&format!("_DecalBlendType{n}"), 0.0) as u8).ok()?;
        let still = [format!("_DecalTexture{n}UV"), format!("_DecalRotation{n}"), format!("_DecalRotationSpeed{n}"), format!("_DecalTiled{n}"), format!("_DecalSymmetryMode{n}"), format!("_DecalMirroredUVMode{n}"), format!("_Decal{slot}GlobalMask"), format!("_DecalFaceMask{n}"), format!("_DecalDepth{n}")];
        if still.iter().any(|name| self.float(name, 0.0) != 0.0) {
            return None;
        }
        let override_alpha = self.float(&format!("_DecalOverrideAlpha{n}"), 0.0);
        if !(0.0..=6.0).contains(&override_alpha) || override_alpha.fract() != 0.0 || override_alpha != 0.0 && [2.0, 3.0].contains(&self.float(&format!("_Decal{slot}OverrideAlphaMode"), 0.0)) {
            return None;
        }
        let shifts = self.float(&format!("_DecalHueShiftEnabled{n}"), 0.0) != 0.0;
        if shifts && (self.float(&format!("_DecalHueShiftSpeed{n}"), 0.0) != 0.0 || self.float(&format!("_DecalHueAngleStrength{n}"), 0.0) != 0.0) {
            return None;
        }
        let position = self.colour(&format!("_DecalPosition{n}"), [0.0; 4]);
        let scale = self.colour(&format!("_DecalScale{n}"), [0.0; 4]);
        if (position[0] - 0.5).abs() > 1e-4 || (position[1] - 0.5).abs() > 1e-4 || (scale[0] - 1.0).abs() > 1e-4 || (scale[1] - 1.0).abs() > 1e-4 || self.colour(&format!("_DecalSideOffset{n}"), [0.0; 4]) != [0.0; 4] || self.colour(&format!("_DecalTexture{n}Pan"), [0.0; 4]) != [0.0; 4] {
            return None;
        }
        let turned = shifts && self.animated(&format!("_DecalHueShift{n}"));
        let hue_of = || HueShift { shift: self.saved(&format!("_DecalHueShift{n}"), 0.0), space: self.float(&format!("_DecalHueShiftColorSpace{n}"), 0.0), select: self.float(&format!("_DecalHueShiftSelectOrShift{n}"), 1.0) };
        let property = format!("_DecalTexture{n}");
        let size = self.layer_size(&[&property, "_DecalMask"]);
        let colour = over(size, self.slot(&property).as_ref());
        let mask = self.slot("_DecalMask");
        let cover = over(size, mask.as_ref());
        let channel = if mask.is_some() { (self.float(&format!("_Decal{slot}MaskChannel"), 0.0) as usize).min(3) } else { 3 };
        let tint = self.colour(&format!("_DecalColor{n}"), [1.0; 4]);
        let shift = (shifts && !turned).then(hue_of);
        let rgba = colour
            .iter()
            .zip(&cover)
            .flat_map(|(texel, covered)| {
                let mut rgb = [texel[0] * tint[0], texel[1] * tint[1], texel[2] * tint[2]].map(|channel| channel.min(1.0));
                if let Some(shift) = &shift {
                    let linear = hue(rgb.map(srgb_to_linear), [shift.shift, shift.space, shift.select, 1.0]);
                    rgb = linear.map(|channel| linear_to_srgb(channel.clamp(0.0, 1.0)));
                }
                let alpha = (texel[3] * tint[3] * covered[channel]).min(1.0);
                [rgb[0], rgb[1], rgb[2], alpha].map(|channel| (channel * 255.0).round() as u8)
            })
            .collect();
        let image = Image { width: size.0, height: size.1, rgba };
        let at = decals.iter().position(|known| known.width == image.width && known.height == image.height && known.rgba == image.rgba).unwrap_or_else(|| {
            decals.push(image);
            decals.len() - 1
        });
        Some(Decal { alpha: self.saved(&format!("_DecalBlendAlpha{n}"), 1.0), intensity: self.saved(&format!("_DecalAlphaIntensity{n}"), 1.0), color_blend: blend, image: at, hue: turned.then(hue_of) })
    }

    /// The emission drawn at rest, its map, and whether its strength follows AudioLink, or None where none glows:
    /// VRChat Toon Standard's, or Poiyomi's first where it glows, AudioLink moves its strength (`heard`) or no other
    /// glows, else its strongest, with those that glow alike folded into its map.
    fn emission(&self, heard: bool) -> Option<(Emission, Option<Image>, bool)> {
        if self.toon_standard() {
            if self.float("_EmissionUV", 0.0) != 0.0 {
                return None;
            }
            let [r, g, b, _] = self.linear("_EmissionColor", [0.0; 4]);
            if r + g + b == 0.0 {
                return None;
            }
            let map = self.slot("_EmissionMap").map(|slot| {
                let size = self.layer_size(&["_EmissionMap"]);
                let rgba = over(size, Some(&slot)).iter().flat_map(|texel| [texel[0], texel[1], texel[2], 1.0].map(|channel| (channel * 255.0).round() as u8)).collect();
                Image { width: size.0, height: size.1, rgba }
            });
            let shifts_hue = self.record.keywords.iter().any(|keyword| keyword == "USE_HUE_SHIFT");
            return Some((Emission { color: [r, g, b], strength: self.saved("_EmissionStrength", 1.0), hue: self.saved("_EmissionHueShift", 0.0), shifts_hue, theme: None }, map, false));
        }
        if self.liltoon() {
            return self.liltoon_emission();
        }
        if !self.poiyomi() {
            return None;
        }
        let glows = self.glows();
        let lit: Vec<&Glow> = glows.iter().filter(|glow| glow.strength > 0.0).collect();
        let drawn = match glows.first() {
            Some(first) if first.slot == 0 && (first.strength > 0.0 || heard || lit.is_empty()) => first,
            _ => *lit.iter().max_by(|a, b| a.strength.total_cmp(&b.strength))?,
        };
        let follows = heard && drawn.slot == 0;
        if drawn.strength == 0.0 && !follows || drawn.theme.is_none() && drawn.colour.iter().sum::<f32>() == 0.0 {
            return None;
        }
        // A strength AudioLink moves scales its own emission alone, so no other folds into its map.
        let folded: Vec<(&Glow, f32)> = if follows {
            vec![(drawn, 1.0)]
        } else {
            glows.iter().filter(|glow| glow.replace == drawn.replace && glow.strength > 0.0 && glow.theme == drawn.theme && (drawn.theme.is_some() || glow.colour == drawn.colour)).map(|glow| (glow, glow.strength / drawn.strength)).collect()
        };
        let size = self.layer_size(&folded.iter().flat_map(|(glow, _)| [glow.map.as_str(), glow.mask.as_ref().map_or("", |mask| mask.property)]).collect::<Vec<_>>());
        let textured = folded.iter().any(|(glow, _)| self.slot(&glow.map).is_some() || glow.mask.is_some());
        let (map, peak) = if textured {
            let mut sum = vec![[0.0f32; 3]; (size.0 * size.1) as usize];
            for (glow, weight) in &folded {
                let map = over(size, self.slot(&glow.map).as_ref());
                let cover = glow.mask.as_ref().map(|mask| self.mask(mask, size));
                for (texel, sampled) in map.iter().enumerate() {
                    let covered = cover.as_ref().map_or(1.0, |cover| cover[texel] as f32 / 255.0);
                    for channel in 0..3 {
                        sum[texel][channel] += srgb_to_linear(sampled[channel]) * covered * weight;
                    }
                }
            }
            let peak = sum.iter().flatten().copied().fold(1.0f32, f32::max);
            let rgba = sum.iter().flat_map(|texel| [texel[0], texel[1], texel[2]].map(|channel| (linear_to_srgb(channel / peak) * 255.0).round() as u8).into_iter().chain([255])).collect();
            (Some(Image { width: size.0, height: size.1, rgba }), peak)
        } else {
            (None, folded.iter().map(|(_, weight)| weight).sum::<f32>().max(1.0))
        };
        let color = match drawn.theme {
            Some(_) => [1.0; 3],
            None => drawn.colour,
        };
        Some((Emission { color, strength: drawn.strength * peak, hue: 0.0, shifts_hue: false, theme: drawn.theme }, map, follows))
    }

    /// Poiyomi's emissions the map can draw, in slot order.
    fn glows(&self) -> Vec<Glow> {
        (0..4)
            .filter_map(|slot| {
                let n = if slot == 0 { String::new() } else { slot.to_string() };
                if self.saved(&format!("_EnableEmission{n}"), 0.0) == 0.0 {
                    return None;
                }
                let still = [format!("_EmissionMap{n}UV"), format!("_EmissionMask{n}UV"), format!("_EmissionBaseColorAsMap{n}"), format!("_EmissionCenterOutEnabled{n}"), format!("_ScrollingEmission{n}"), format!("_EmissionBlinkingEnabled{n}"), format!("_EmissionHueShiftEnabled{n}"), format!("_EnableGITDEmission{n}")];
                if still.iter().any(|name| self.float(name, 0.0) != 0.0) {
                    return None;
                }
                let mask_property: &'static str = ["_EmissionMask", "_EmissionMask1", "_EmissionMask2", "_EmissionMask3"][slot];
                let mask = self.masked(mask_property, &format!("_EmissionMask{n}Channel"), &format!("_EmissionMaskInvert{n}"), &format!("_EmissionMask{slot}GlobalMask"), 0).ok()?;
                let theme = (self.float(&format!("_EmissionColor{n}ThemeIndex"), 0.0) as i32 - 1).clamp(-1, 3);
                let [r, g, b, _] = self.linear(&format!("_EmissionColor{n}"), [1.0; 4]);
                let strength = self.saved(&format!("_EmissionStrength{n}"), 0.0);
                Some(Glow { slot, strength, replace: self.saved(&format!("_EmissionReplace{slot}"), 0.0), theme: (theme >= 0).then_some(theme as usize), colour: [r, g, b], map: format!("_EmissionMap{n}"), mask })
            })
            .collect()
    }

    fn audio_link(&self) -> Option<AudioLink> {
        let terms = avatar_core::audio_link::poiyomi::terms(self.record)?;
        let overrides = (self.float("_AudioLinkBandOverridesEnabled", 0.0) != 0.0).then(|| self.colour("_AudioLinkBandOverrideSliders", [0.0; 4]));
        Some(AudioLink { terms, overrides })
    }

    /// The tinted main texture with what the shader lays over it before light, or None where it lays nothing: Toon
    /// Standard's detail map and hue shift, or Poiyomi's Color Adjust, in linear light under its mask's channels: hue
    /// (red), gamma (alpha), saturation (blue), then brightness (green).
    fn albedo(&self) -> Option<Image> {
        let Some(main) = self.slot("_MainTex") else {
            // A shade is made from the albedo, so a shadowed lilToon material without a texture lays its colour.
            let [r, g, b, _] = self.colour("_Color", [1.0; 4]);
            return (self.liltoon() && self.liltoon_shadow().is_some()).then(|| Image { width: 1, height: 1, rgba: [r, g, b].map(|channel| (channel.clamp(0.0, 1.0) * 255.0).round() as u8).into_iter().chain([255]).collect() });
        };
        let size = (main.image.width, main.image.height);
        let tint = self.linear("_Color", [1.0; 4]);
        let tinted = || main.image.rgba.chunks_exact(4).map(|texel| [0, 1, 2].map(|at| srgb_to_linear(texel[at] as f32 / 255.0) * tint[at])).collect::<Vec<_>>();
        let encode = |linear: Vec<[f32; 3]>| Image {
            width: size.0,
            height: size.1,
            rgba: linear.into_iter().zip(main.image.rgba.chunks_exact(4)).flat_map(|(rgb, texel)| rgb.map(|channel| (linear_to_srgb(channel.clamp(0.0, 1.0)) * 255.0).round() as u8).into_iter().chain([texel[3]])).collect(),
        };
        if self.toon_standard() {
            let keywords = |keyword: &str| self.record.keywords.iter().any(|known| known == keyword);
            let multiply = self.float("_DetailMode", 0.0) == 2.0;
            let detail = (keywords("USE_DETAIL_MAPS") && self.float("_DetailUV", 0.0) == 0.0 && [0.0, 2.0].contains(&self.float("_DetailMode", 0.0)) && !(keywords("USE_HUE_SHIFT") && self.saved("_DetailHueShift", 0.0) != 0.0)).then(|| self.slot("_DetailAlbedoMap")).flatten().map(|slot| {
                let layer = over(size, Some(&slot));
                let cover = over(size, self.slot("_DetailMask").as_ref());
                let channel = (self.float("_DetailMaskChannel", 3.0) as usize).min(3);
                layer.iter().zip(&cover).map(|(texel, cover)| (*texel, if multiply { cover[channel] } else { texel[3] * cover[channel] })).collect::<Vec<_>>()
            });
            let shift = if keywords("USE_HUE_SHIFT") { self.saved("_HueShift", 0.0) } else { 0.0 };
            if detail.is_none() && shift == 0.0 {
                return None;
            }
            let mut c = tinted();
            if let Some(detail) = &detail {
                for (texel, (laid, alpha)) in c.iter_mut().zip(detail) {
                    *texel = [0, 1, 2].map(|at| {
                        let over = if multiply { texel[at] * srgb_to_linear(laid[at]) } else { srgb_to_linear(laid[at]) };
                        texel[at] + (over - texel[at]) * alpha
                    });
                }
            }
            if shift != 0.0 {
                let mask = over(size, self.slot("_HueShiftMask").as_ref());
                let channel = (self.float("_HueShiftMaskChannel", 1.0) as usize).min(3);
                for (at, texel) in c.iter_mut().enumerate() {
                    // A blended detail lies over the shifted albedo, so it keeps its own hue.
                    let spared = detail.as_ref().filter(|_| !multiply).map_or(1.0, |detail| 1.0 - detail[at].1);
                    let cover = mask[at][channel] * spared;
                    let turned = hue(*texel, [shift, 2.0, 0.0, 1.0]);
                    *texel = [0, 1, 2].map(|k| texel[k] + (turned[k] - texel[k]) * cover);
                }
            }
            return Some(encode(c));
        }
        if self.liltoon() {
            let mut c = tinted();
            let laid = self.liltoon_layers(size, &mut c);
            return (laid || self.liltoon_shadow().is_some()).then(|| encode(c));
        }
        if !self.poiyomi() || self.float("_MainColorAdjustToggle", 0.0) == 0.0 {
            return None;
        }
        let shifted = self.float("_MainHueShiftToggle", 0.0) != 0.0 && self.float("_MainHueShiftSpeed", 0.0) == 0.0;
        let shift = if shifted { self.saved("_MainHueShift", 0.0) } else { 0.0 };
        let (gamma, saturation, brightness) = (self.saved("_MainGamma", 1.0), self.saved("_Saturation", 0.0), self.saved("_MainBrightness", 0.0));
        if !shifted && gamma == 1.0 && saturation == 0.0 && brightness == 0.0 {
            return None;
        }
        let masks = over(size, self.slot("_MainColorAdjustTexture").as_ref());
        let replace = self.float("_MainHueShiftReplace", 1.0) != 0.0;
        let turn = HueShift { shift, space: self.float("_MainHueShiftColorSpace", 0.0), select: self.float("_MainHueShiftSelectOrShift", 1.0) };
        let adjusted = tinted()
            .into_iter()
            .zip(&masks)
            .map(|(mut c, mask)| {
                if shifted {
                    c = if replace {
                        let turned = hue(c, [turn.shift, turn.space, turn.select, 1.0]);
                        [0, 1, 2].map(|at| c[at] + (turned[at] - c[at]) * mask[0])
                    } else {
                        hue(c, [(turn.shift - (1.0 - mask[0])).rem_euclid(1.0), turn.space, turn.select, 1.0])
                    };
                }
                c = [0, 1, 2].map(|at| c[at] + (c[at].abs().powf(gamma) - c[at]) * mask[3]);
                let grey = 0.3 * c[0] + 0.59 * c[1] + 0.11 * c[2];
                c = [0, 1, 2].map(|at| c[at] + (grey - c[at]) * -saturation * mask[2]);
                [0, 1, 2].map(|at| (c[at] + (c[at] * (brightness + 1.0) - c[at]) * mask[1]).clamp(0.0, 1.0))
            })
            .collect();
        Some(encode(adjusted))
    }

    /// Poiyomi's outline pass: its colour times its texture, tinted toward the albedo, and its mask's share of its
    /// width.
    fn outline(&self) -> Option<Outline> {
        if self.liltoon() {
            return self.liltoon_outline();
        }
        if !self.poiyomi() || !self.record.shader_name.contains("Outline") {
            return None;
        }
        let old = self.record.shader_name.starts_with(".poiyomi/Toon/");
        let enabled = if self.property("_EnableOutlines").is_some() { self.saved("_EnableOutlines", 0.0) } else { 1.0 };
        let width = self.saved("_LineWidth", if old { 0.0 } else { 1.0 }) / 100.0 * enabled;
        if width <= 0.0 || self.float("_OutlineMaskUV", 0.0) != 0.0 || self.float("_OutlineTextureUV", 0.0) != 0.0 {
            return None;
        }
        let colour = self.linear("_LineColor", [1.0; 4]);
        let tint = if old { 0.0 } else { self.saved("_OutlineTintMix", 0.0) };
        let channel = if old || self.record.shader_name.starts_with(".poiyomi/Poiyomi 8.0/") { None } else { Some((self.float("_OutlineMaskChannel", 0.0) as usize).min(3)) };
        let size = self.layer_size(&["_MainTex", "_OutlineTexture", "_OutlineMask"]);
        let albedo = over(size, self.slot("_MainTex").as_ref());
        let base = self.linear("_Color", [1.0; 4]);
        let texture = over(size, self.slot("_OutlineTexture").as_ref());
        let mask = self.slot("_OutlineMask").map(|slot| over(size, Some(&slot)));
        let rgba = (0..albedo.len())
            .flat_map(|texel| {
                let rgb = [0, 1, 2].map(|at| {
                    let under = srgb_to_linear(albedo[texel][at]) * base[at];
                    let tinted = colour[at] * srgb_to_linear(texture[texel][at]) * (1.0 + (under - 1.0) * tint);
                    (linear_to_srgb(tinted.clamp(0.0, 1.0)) * 255.0).round() as u8
                });
                let share = mask.as_ref().map_or(1.0, |mask| match channel {
                    Some(channel) => mask[texel][channel],
                    None => mask[texel][0].max(mask[texel][1]).max(mask[texel][2]),
                });
                [rgb[0], rgb[1], rgb[2], (share * 255.0).round() as u8]
            })
            .collect();
        Some(Outline { width, layer: Image { width: size.0, height: size.1, rgba } })
    }
}

/// A lilToon main texture layer: its colour in linear light, how it blends over the albedo, and whether it is a decal,
/// drawn only inside its texture's bounds.
struct LayerTexture {
    colour: [f32; 4],
    blend: LayerBlend,
    decal: bool,
}

#[derive(Clone, Copy)]
enum LayerBlend {
    Normal,
    Add,
    Screen,
    Multiply,
}

struct Glow {
    slot: usize,
    strength: f32,
    replace: f32,
    theme: Option<usize>,
    colour: [f32; 3],
    map: String,
    mask: Option<Mask>,
}

/// Poiyomi's `maskBlend`: replace, subtract, multiply, divide, min, max, average or add, as `kind` counts from 0.
fn mask_blend(mask: f32, value: f32, kind: usize) -> f32 {
    let blended = match kind.min(7) {
        0 => value,
        1 => mask - value,
        2 => mask * value,
        3 => mask / value.max(0.0001),
        4 => mask.min(value),
        5 => mask.max(value),
        6 => (mask + value) * 0.5,
        _ => mask + value,
    };
    blended.clamp(0.0, 1.0)
}

fn hsv([r, g, b]: [f32; 3]) -> [f32; 3] {
    let max = r.max(g).max(b);
    let delta = max - r.min(g).min(b);
    let hue = if delta == 0.0 {
        0.0
    } else if max == r {
        ((g - b) / delta).rem_euclid(6.0) / 6.0
    } else if max == g {
        ((b - r) / delta + 2.0) / 6.0
    } else {
        ((r - g) / delta + 4.0) / 6.0
    };
    [hue, if max == 0.0 { 0.0 } else { delta / max }, max]
}

/// `slot` (white where none) as it lies over the material's UV at `size` texels, read through its tiling and offset
/// with wrapping, each channel its raw byte over 255.
fn over(size: (u32, u32), slot: Option<&Slot>) -> Vec<[f32; 4]> {
    let Some(slot) = slot else { return vec![[1.0; 4]; (size.0 * size.1) as usize] };
    let plain = slot.tiling == [1.0, 1.0] && slot.offset == [0.0, 0.0];
    if plain && (slot.image.width, slot.image.height) == size {
        return slot.image.rgba.chunks_exact(4).map(|texel| [0, 1, 2, 3].map(|at| texel[at] as f32 / 255.0)).collect();
    }
    let mut out = Vec::with_capacity((size.0 * size.1) as usize);
    for y in 0..size.1 {
        for x in 0..size.0 {
            let u = (x as f32 + 0.5) / size.0 as f32;
            // Unity's tiling and offset act on its V, which runs up from glTF's bottom.
            let v_unity = 1.0 - (y as f32 + 0.5) / size.1 as f32;
            out.push(sample(&slot.image, [u * slot.tiling[0] + slot.offset[0], 1.0 - (v_unity * slot.tiling[1] + slot.offset[1])]));
        }
    }
    out
}

/// `image` at glTF UV `uv`, bilinear and wrapped.
fn sample(image: &Image, [u, v]: [f32; 2]) -> [f32; 4] {
    let (width, height) = (image.width as i64, image.height as i64);
    let (x, y) = (u * width as f32 - 0.5, v * height as f32 - 0.5);
    let (x0, y0) = (x.floor(), y.floor());
    let (fx, fy) = (x - x0, y - y0);
    let texel = |dx: i64, dy: i64| {
        let at = (((y0 as i64 + dy).rem_euclid(height)) * width + (x0 as i64 + dx).rem_euclid(width)) as usize * 4;
        [0, 1, 2, 3].map(|channel| image.rgba[at + channel] as f32 / 255.0)
    };
    let (a, b, c, d) = (texel(0, 0), texel(1, 0), texel(0, 1), texel(1, 1));
    [0, 1, 2, 3].map(|at| (a[at] + (b[at] - a[at]) * fx) + ((c[at] + (d[at] - c[at]) * fx) - (a[at] + (b[at] - a[at]) * fx)) * fy)
}

/// `image` at `side` texels square, filtered over the area each texel covers.
fn resized(image: &Image, side: u32) -> Image {
    let source = image::RgbaImage::from_raw(image.width, image.height, image.rgba.clone()).expect("an image holds its pixels");
    Image { width: side, height: side, rgba: image::imageops::resize(&source, side, side, image::imageops::FilterType::Triangle).into_raw() }
}
