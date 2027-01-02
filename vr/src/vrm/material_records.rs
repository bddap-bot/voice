//! An exporter file's material records as the overlay draws them. `Style` reads a record's numbers from its shader
//! family's own properties, as often as a clip moves one; its textures load once, each with the masks that cover alike
//! packed into one image's channels.

use super::look::*;
use super::{srgb_to_linear, Alpha, Image, Material, Outline, OutlineWidth, Stencil};
use avatar_core::model::{material_channel, BlendFactor, CompareFunction, Material as Record, MaterialProperty, ShaderFamily};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;

/// The widest a material's maps are carried at, its main texture aside.
const LAYER: u32 = 1024;
/// The side each matcap is carried at.
const MATCAP: u32 = 256;

/// The textures the looks draw, each once: `images` by `Material::maps`, `matcaps` by `Matcap::texture`, and `cubes`,
/// each a cubemap's `FALLBACK_LEVELS` blur levels, latitude-longitude `FALLBACK_WIDTH` x `FALLBACK_LEVEL_HEIGHT` images
/// of RGBM texels (linear light as colour times alpha times `FALLBACK_RANGE`) stacked top to bottom.
#[derive(Clone, Debug, Default)]
pub struct Looks {
    pub images: Vec<MapImage>,
    pub matcaps: Vec<Image>,
    pub cubes: Vec<Image>,
    /// The first material whose reflection is of the scene's own cube, where that holds two texels or more.
    pub reflects_scene: Option<usize>,
}

#[derive(Clone, Debug)]
pub struct MapImage {
    pub image: Image,
    pub srgb: bool,
}

/// Where a record's textures are read from: an image by glTF texture, whether Unity holds it sRGB-encoded where the
/// export says, and a cubemap.
pub struct Sources<'a> {
    pub image: &'a dyn Fn(u32) -> Option<Image>,
    pub srgb: &'a dyn Fn(u32) -> Option<bool>,
    pub cube: &'a dyn Fn(u32) -> Option<avatar_core::CubeTexture>,
}

/// Gives renderers that share a material, in a slot or by a clip that puts it there, but whose clips move its properties
/// apart a copy each: Unity sets an animated property on the renderer, leaving the material as others draw it.
pub fn part_shared(avatar: &mut avatar_core::Avatar) {
    use avatar_core::model::{AnimationCurve, AwAvatar, Binding, MaterialIndex};
    let swapped: Vec<(usize, u32)> = swaps(avatar).map(|(node, _, material)| (node, material as u32)).collect();
    let AwAvatar { clips, renderers, materials, .. } = &mut avatar.model;
    let mut listed = avatar.gltf.get_mut("materials").and_then(serde_json::Value::as_array_mut);
    let mut moved: HashMap<u32, Vec<(usize, &str, &AnimationCurve)>> = HashMap::new();
    for (clip, record) in clips.iter().enumerate() {
        for curve in &record.curves {
            if let Binding::MaterialProperty { node, property } = &curve.binding {
                moved.entry(node.0).or_default().push((clip, property, &curve.curve));
            }
        }
    }
    let mut held: HashMap<u32, Vec<(Vec<_>, u32)>> = HashMap::new();
    let mut parted: HashMap<(u32, u32), u32> = HashMap::new();
    for renderer in renderers.iter() {
        let node = renderer.node.0;
        let moves: Vec<_> = moved.get(&node).into_iter().flatten().map(|&(clip, property, curve)| (clip, property, curve, authored(renderer, materials, property))).collect();
        for shared in renderer.materials.iter().map(|material| material.0).chain(swapped.iter().filter(|(at, _)| *at == node as usize).map(|(_, material)| *material)) {
            let Some(mut record) = materials.get(shared as usize).cloned() else { continue };
            if parted.contains_key(&(node, shared)) {
                continue;
            }
            let moves: Vec<_> = moves.iter().filter(|(_, property, _, _)| live_component(&mut record, property).is_some()).cloned().collect();
            let holders = held.entry(shared).or_default();
            let own = match holders.iter().find(|(others, _)| *others == moves) {
                Some((_, own)) => *own,
                None => {
                    let own = if holders.is_empty() { shared } else { materials.len() as u32 };
                    if own != shared {
                        materials.push(record);
                        if let Some(listed) = &mut listed {
                            listed.push(listed[shared as usize].clone());
                        }
                    }
                    holders.push((moves, own));
                    own
                }
            };
            parted.insert((node, shared), own);
        }
    }
    let part = |node: u32, material: &mut MaterialIndex| material.0 = parted.get(&(node, material.0)).copied().unwrap_or(material.0);
    for renderer in renderers {
        renderer.materials.iter_mut().for_each(|material| part(renderer.node.0, material));
    }
    for curve in clips.iter_mut().flat_map(|clip| &mut clip.slot_curves) {
        curve.keys.iter_mut().for_each(|key| part(curve.renderer.0, &mut key.material));
    }
}

/// The component of `record`'s property a clip names as `bound`, as its shader declares it.
enum Component<'a> {
    Float(&'a mut f32),
    Int(&'a mut i32),
}

fn component<'a>(record: &'a mut Record, bound: &str) -> Option<Component<'a>> {
    let (name, component) = material_channel(bound);
    if record.declared.contains_key(name) {
        return match (record.declared.get_mut(name)?, component) {
            (MaterialProperty::Color(vector) | MaterialProperty::Vector(vector), Some(at)) => vector.get_mut(at).map(Component::Float),
            (MaterialProperty::Float(value), None) => Some(Component::Float(value)),
            (MaterialProperty::Int(value), None) => Some(Component::Int(value)),
            _ => None,
        };
    }
    match (record.declared.get_mut(name.strip_suffix("_ST")?)?, component?) {
        (MaterialProperty::Texture(texture), at @ 0..=1) => Some(Component::Float(&mut texture.tiling[at])),
        (MaterialProperty::Texture(texture), at) => texture.offset.get_mut(at - 2).map(Component::Float),
        _ => None,
    }
}

/// `component`, where the shader reads the property from the material: no animated value reaches a locked shader's constant.
fn live_component<'a>(record: &'a mut Record, bound: &str) -> Option<Component<'a>> {
    record.reads(material_channel(bound).0).then(|| component(record, bound))?
}

/// Sets the component of `record`'s property a clip names; says whether that changed what its shader reads.
pub fn set(record: &mut Record, bound: &str, value: f32) -> bool {
    match live_component(record, bound) {
        Some(Component::Float(held)) => std::mem::replace(held, value) != value,
        Some(Component::Int(held)) => {
            let value = value.round() as i32;
            std::mem::replace(held, value) != value
        }
        None => false,
    }
}

/// What `renderer` holds a property at while no clip writes it: what the first of its materials that declares it does,
/// and 0 where none does.
fn authored(renderer: &avatar_core::model::Renderer, records: &mut [Record], bound: &str) -> f32 {
    renderer.materials.iter().find_map(|material| match component(records.get_mut(material.0 as usize)?, bound)? {
        Component::Float(held) => Some(*held),
        Component::Int(held) => Some(*held as f32),
    }).unwrap_or(0.0)
}

/// The avatar's material records with the values its animator holds their properties at on its first frame, for
/// the renderers that draw them and the shaders that declare them: Unity draws a material at rest as its default
/// animation state sets it. With them, the nodes whose renderers no runtime draws.
pub fn at_rest(avatar: &avatar_core::Avatar) -> (Vec<Record>, Vec<usize>) {
    use avatar_core::evaluate::{Evaluator, Input};
    let mut records = avatar.model.materials.clone();
    let mut evaluator = match Evaluator::new(avatar) {
        Ok(evaluator) => evaluator,
        Err(error) => {
            tracing::warn!("materials at rest: {error:?}; drawn as saved");
            return (records, Vec::new());
        }
    };
    let output = evaluator.evaluate(&Input { dt: 1.0 / 90.0, root: avatar_core::physbones::Transform::IDENTITY, poses: &[], held: &[], senders: &[], hands: &[], sockets: &[] });
    for (node, bound, value) in &output.materials {
        for material in slots(avatar, *node) {
            if let Some(record) = records.get_mut(material) {
                set(record, bound, *value);
            }
        }
    }
    let undrawn = evaluator.markers().map(|at| evaluator.renderer_nodes()[at] as usize).collect();
    (records, undrawn)
}

/// The materials the renderer at `node` draws, or a clip gives one of its slots.
pub fn slots(avatar: &avatar_core::Avatar, node: u32) -> impl Iterator<Item = usize> + '_ {
    let drawn = avatar.model.renderers.iter().filter(move |renderer| renderer.node.0 == node).flat_map(|renderer| renderer.materials.iter().map(|material| material.0 as usize));
    let mut every: Vec<usize> = drawn.chain(swaps(avatar).filter(move |&(at, _, _)| at == node as usize).map(|(_, _, material)| material)).collect();
    every.sort_unstable();
    every.dedup();
    every.into_iter()
}

/// Each material a clip puts in a renderer's slot, by the renderer's node and the slot.
pub fn swaps(avatar: &avatar_core::Avatar) -> impl Iterator<Item = (usize, usize, usize)> + '_ {
    avatar.model.clips.iter().flat_map(|clip| &clip.slot_curves).flat_map(|curve| curve.keys.iter().map(|key| (curve.renderer.0 as usize, curve.slot as usize, key.material.0 as usize)))
}

/// What clips hold each material's properties at that might turn a feature of it on, by material: a property's least,
/// greatest and whole values alone, and all of them that one clip moves, or any does, at their least and at their
/// greatest.
fn moves(avatar: &avatar_core::Avatar) -> HashMap<usize, Vec<Vec<(&str, f32)>>> {
    use avatar_core::model::Binding;
    let mut moves: HashMap<usize, Vec<Vec<(&str, f32)>>> = HashMap::new();
    let mut drawn: HashMap<u32, Vec<usize>> = HashMap::new();
    let mut known = std::collections::HashSet::new();
    let mut ever: BTreeMap<usize, [BTreeMap<&str, f32>; 2]> = BTreeMap::new();
    for clip in &avatar.model.clips {
        let mut together: BTreeMap<usize, [Vec<(&str, f32)>; 2]> = BTreeMap::new();
        for curve in &clip.curves {
            let Binding::MaterialProperty { node, property } = &curve.binding else { continue };
            let values: Vec<f32> = curve.curve.keys.iter().map(|key| key.value).filter(|value| value.is_finite()).collect();
            let Some((low, high)) = values.iter().copied().map(|value| (value, value)).reduce(|(low, high), (value, _)| (low.min(value), high.max(value))) else { continue };
            for &material in drawn.entry(node.0).or_insert_with(|| slots(avatar, node.0).collect()).iter() {
                for value in values.iter().copied().filter(|&value| value == low || value == high || value.fract() == 0.0) {
                    if known.insert((material, property.as_str(), value.to_bits())) {
                        moves.entry(material).or_default().push(vec![(property, value)]);
                    }
                }
                let [lows, highs] = together.entry(material).or_default();
                lows.push((property, low));
                highs.push((property, high));
                let [lows, highs] = ever.entry(material).or_default();
                lows.entry(property).and_modify(|value| *value = value.min(low)).or_insert(low);
                highs.entry(property).and_modify(|value| *value = value.max(high)).or_insert(high);
            }
        }
        for (material, ends) in together {
            moves.entry(material).or_default().extend(ends.into_iter().filter(|end| end.len() > 1));
        }
    }
    for (material, ends) in ever {
        moves.entry(material).or_default().extend(ends.map(|end| end.into_iter().collect()));
    }
    moves
}

/// Every property clips move on each material, at what its renderer holds it at while none writes it.
fn unwritten(avatar: &avatar_core::Avatar) -> HashMap<usize, Vec<(&str, f32)>> {
    use avatar_core::model::Binding;
    let mut records = avatar.model.materials.clone();
    let bound: std::collections::BTreeSet<(u32, &str)> = avatar.model.clips.iter().flat_map(|clip| &clip.curves).filter_map(|curve| match &curve.binding {
        Binding::MaterialProperty { node, property } => Some((node.0, property.as_str())),
        _ => None,
    }).collect();
    let mut held: HashMap<usize, Vec<(&str, f32)>> = HashMap::new();
    for renderer in &avatar.model.renderers {
        let node = renderer.node.0;
        let materials: Vec<usize> = slots(avatar, node).collect();
        for &(_, property) in bound.range((node, "")..).take_while(|(at, _)| *at == node) {
            let value = authored(renderer, &mut records, property);
            for &material in &materials {
                held.entry(material).or_default().push((property, value));
            }
        }
    }
    held
}

/// The parts of a Poiyomi look that read properties of their own, a slot's past the first counted on from it.
#[derive(Clone, Copy)]
enum Part {
    Glitter,
    Anisotropy,
    Parallax,
    Distortion,
    Subsurface,
    Post,
    Hull,
    Multilayer,
    CubeMap,
    Coat,
    Dissolve,
    Brdf,
    Heard,
    Decal,
    Matcap = Part::Decal as isize + 4,
    Emission = Part::Matcap as isize + 4,
    Theme = Part::Emission as isize + 4,
    Rim = Part::Theme as isize + 4,
}

impl Part {
    fn bit(self, slot: usize) -> u32 {
        1 << (self as usize + slot)
    }
}

/// What a style's last look read, for a clip rebuilds its material every frame, and a record's own maps hold thousands
/// of names.
#[derive(Clone)]
struct Known {
    /// Properties by the names read, each with the parts that read it.
    properties: RefCell<HashMap<String, (Option<MaterialProperty>, u32)>>,
    look: RefCell<Look>,
    /// The part being read.
    part: Cell<u32>,
    /// The parts a property has moved since `look`.
    stale: Cell<u32>,
}

impl Default for Known {
    fn default() -> Known {
        Known { properties: RefCell::default(), look: RefCell::new(Look::plain()), part: Cell::new(0), stale: Cell::new(u32::MAX) }
    }
}

impl Known {
    fn forget(&mut self, name: &str) {
        if let Some((_, parts)) = self.properties.get_mut().remove(name) {
            *self.stale.get_mut() |= parts;
        }
    }
}

/// A record as its material is drawn, whose properties a clip may move.
#[derive(Clone)]
pub struct Style {
    record: Record,
    renamed: BTreeMap<String, String>,
    normal: NormalMap,
    known: Known,
    /// The material with its textures, pipeline state and features, which no property moves.
    still: Material,
}

impl Style {
    pub fn material(&self) -> Material {
        Properties { record: &self.record, renamed: &self.renamed, normal: self.normal, known: Some(&self.known) }.material(self.still.clone())
    }

    /// Whether a clip moves what it draws by the property named `bound`.
    pub fn takes(&mut self, bound: &str) -> bool {
        live_component(&mut self.record, bound).is_some()
    }

    /// Sets the property a clip names as `bound`; says whether that moved it.
    pub fn set(&mut self, bound: &str, value: f32) -> bool {
        let moved = set(&mut self.record, bound, value);
        if moved {
            let (name, _) = material_channel(bound);
            let known = &mut self.known;
            for read in std::iter::once(name).chain(name.strip_suffix("_ST")) {
                known.forget(read);
                // A renamed property is read under its name up to one of its underscores.
                for (end, _) in read.match_indices('_') {
                    known.forget(&read[..end]);
                }
            }
            // AudioLink's terms are read past `Properties`.
            if name.contains("AL") || name.contains("AudioLink") {
                *known.stale.get_mut() |= Part::Heard.bit(0);
            }
        }
        moved
    }
}

/// The family whose properties `record` draws by: an avatar tool's rebuild of a Poiyomi shader declares Poiyomi's under
/// a name of the tool's.
fn family(record: &Record) -> ShaderFamily {
    let declares = |name: &str| record.declared.contains_key(name) || record.renamed().contains_key(name);
    if record.shader == ShaderFamily::Unknown && declares("_LightingMode") && declares("_MainColorAdjustToggle") { ShaderFamily::Poiyomi } else { record.shader }
}

/// Every record as it is drawn, in record order, from the glTF materials `still` read of them, and the textures they
/// draw. A pipeline compiles in what any clip turns on.
pub fn read(avatar: &avatar_core::Avatar, mut records: Vec<Record>, still: impl IntoIterator<Item = Material>, sources: &Sources) -> (Looks, Vec<Style>) {
    let mut textures = Textures { sources, decoded: RefCell::default(), looks: Looks::default(), known: HashMap::new(), matcaps: HashMap::new(), cubes: HashMap::new() };
    let mut readers: HashMap<u32, usize> = HashMap::new();
    for texture in records.iter().flat_map(named) {
        *readers.entry(texture).or_default() += 1;
    }
    let (moves, unwritten) = (moves(avatar), unwritten(avatar));
    records.iter_mut().for_each(|record| record.shader = family(record));
    textures.looks.reflects_scene = records.iter().position(|record| {
        let properties = Properties { record, renamed: &record.renamed(), normal: NormalMap::BUMP, known: None };
        properties.poiyomi() && !properties.on("_MochieForceFallback") && properties.brdf().is_some_and(|brdf| brdf.levels[2] != 0.0)
    });
    let styles = records
        .into_iter()
        .zip(still)
        .enumerate()
        .map(|(at, (record, mut still))| {
            let renamed = record.renamed();
            let normal = NormalMap::of(&record, &renamed);
            let drawn = Properties { record: &record, renamed: &renamed, normal, known: None };
            let mut features = drawn.features();
            let wide = |state: &Properties| state.outline().is_some_and(|(width, ..)| width > 0.0);
            let mut hulled = wide(&drawn);
            still.discards |= drawn.cutoff(still.alpha) > 0.0;
            // A state that leaves a property to its default shows it as it was saved.
            let over = |base: &Record, held: &Vec<(&str, f32)>| {
                let mut moved = base.clone();
                held.iter().fold(false, |any, (property, value)| set(&mut moved, property, *value) | any).then_some(moved)
            };
            let left = unwritten.get(&at).and_then(|held| over(&record, held));
            let states = std::iter::once(&record).chain(&left).flat_map(|base| moves.get(&at).into_iter().flatten().filter_map(|held| over(base, held)));
            for state in states.chain(left.clone()).chain(avatar.model.materials.get(at).map(|saved| Record { shader: record.shader, ..saved.clone() })) {
                let state = Properties { record: &state, renamed: &renamed, normal, known: None };
                features = features | state.features();
                hulled |= wide(&state);
                still.discards |= state.cutoff(still.alpha) > 0.0;
            }
            still.features = features;
            still.stencil = drawn.stencil("_Stencil");
            textures.load(&drawn, &mut still);
            if hulled {
                textures.outline(&drawn, &mut still);
            }
            for texture in named(&record) {
                let left = readers.get_mut(&texture).expect("every named texture is counted");
                *left -= 1;
                // Dropped after the last record that names it, so the records' textures are never all held at once.
                if *left == 0 {
                    textures.decoded.borrow_mut().remove(&texture);
                }
            }
            Style { record, renamed, normal, known: Known::default(), still }
        })
        .collect();
    (textures.looks, styles)
}

/// The textures a record's properties name, each once.
fn named(record: &Record) -> std::collections::BTreeSet<u32> {
    record.properties.values().chain(record.declared.values()).filter_map(|property| match property {
        MaterialProperty::Texture(texture) => Some(texture.texture?.0),
        _ => None,
    }).collect()
}

/// A texture a property samples, with its tiling and offset in Unity's UV.
#[derive(Clone)]
struct Slot {
    image: Rc<Image>,
    st: [f32; 4],
    srgb: bool,
}

/// Poiyomi declares these HDR without a Gamma flag, so its locker bakes their saved values in unconverted.
const UNCONVERTED: [&str; 9] = ["_PPTint", "_EmissionColor", "_EmissionColor1", "_EmissionColor2", "_EmissionColor3", "_GlobalThemeColor0", "_GlobalThemeColor1", "_GlobalThemeColor2", "_GlobalThemeColor3"];
const MATCAPS: [&str; 4] = ["_Matcap", "_Matcap2", "_Matcap3", "_Matcap4"];

/// Poiyomi numbers a slot's properties past its first.
fn suffix(slot: usize) -> String {
    if slot == 0 { String::new() } else { slot.to_string() }
}

/// The properties that name a material's normal map and its scale.
#[derive(Clone, Copy)]
struct NormalMap {
    map: &'static str,
    scale: &'static str,
    uv: &'static str,
}

impl NormalMap {
    const BUMP: NormalMap = NormalMap { map: "_BumpMap", scale: "_BumpScale", uv: "_BumpMapUV" };

    /// Poiyomi's mask of colours, naming no texture, covers all of the surface, so the last of its normal maps takes the
    /// first one's place.
    fn of(record: &Record, renamed: &BTreeMap<String, String>) -> NormalMap {
        let m = Properties { record, renamed, normal: NormalMap::BUMP, known: None };
        if !m.poiyomi() || !m.compiled("VIGNETTE", "_RGBMaskEnabled") || m.count("_RGBMaskType", 0) != 0 || m.texture("_RGBMask").is_some() {
            return NormalMap::BUMP;
        }
        let colors = [("_RgbNormalA", "_RgbNormalAScale", "_RgbNormalAUV", "Alpha"), ("_RgbNormalB", "_RgbNormalBScale", "_RgbNormalBUV", "Blue"), ("_RgbNormalG", "_RgbNormalGScale", "_RgbNormalGUV", "Green"), ("_RgbNormalR", "_RgbNormalRScale", "_RgbNormalRUV", "Red")];
        let shown = colors.into_iter().find(|(map, scale, _, color)| {
            // Poiyomi switches the four on together, and from 9 on each with its colour.
            let own = format!("_RGBA{color}Enable");
            let on = m.on(if m.number(&own).is_some() { &own } else { "_RgbNormalsEnabled" });
            on && m.texture(map).is_some() && m.float(scale, 0.0) > 0.0 && !m.on(&format!("_RgbNormal{color}BlendMode"))
        });
        shown.map_or(NormalMap::BUMP, |(map, scale, uv, _)| NormalMap { map, scale, uv })
    }
}

/// A record's numbers as its shader reads them.
#[derive(Clone, Copy)]
struct Properties<'a> {
    record: &'a Record,
    renamed: &'a BTreeMap<String, String>,
    /// The one it rests with, whose texture is the one loaded.
    normal: NormalMap,
    known: Option<&'a Known>,
}

impl<'a> Properties<'a> {
    /// As `Record::resolve`, whose search for a renamed property is `renamed`'s once.
    fn property(&self, name: &str) -> Option<MaterialProperty> {
        let read = || {
            self.record.declared.get(self.read_under(name)).or_else(|| self.record.properties.get(name)).cloned()
        };
        let Some(known) = self.known else { return read() };
        let mut properties = known.properties.borrow_mut();
        if let Some((property, parts)) = properties.get_mut(name) {
            *parts |= known.part.get();
            return property.clone();
        }
        let property = read();
        properties.insert(name.to_owned(), (property.clone(), known.part.get()));
        property
    }

    /// `read`'s value, or the last look's where no property that part of it read has moved since.
    fn part<T>(&self, part: Part, slot: usize, last: impl FnOnce(&Look) -> T, read: impl FnOnce() -> T) -> T {
        let Some(known) = self.known else { return read() };
        if known.stale.get() & part.bit(slot) == 0 {
            return last(&known.look.borrow());
        }
        known.part.set(part.bit(slot));
        let value = read();
        known.part.set(0);
        value
    }

    fn read_under<'n>(&'n self, name: &'n str) -> &'n str {
        self.renamed.get(name).map_or(name, String::as_str)
    }

    fn declares(&self, name: &str) -> bool {
        self.record.declared.contains_key(name) || self.renamed.contains_key(name)
    }

    fn number(&self, name: &str) -> Option<f32> {
        match self.property(name)? {
            MaterialProperty::Float(value) => Some(value),
            MaterialProperty::Int(value) => Some(value as f32),
            _ => None,
        }
    }

    fn float(&self, name: &str, otherwise: f32) -> f32 {
        self.number(name).unwrap_or(otherwise)
    }

    fn count(&self, name: &str, otherwise: u32) -> u32 {
        self.number(name).map_or(otherwise, |value| value.max(0.0) as u32)
    }

    fn on(&self, name: &str) -> bool {
        self.float(name, 0.0) != 0.0
    }

    fn vector(&self, name: &str, otherwise: [f32; 4]) -> [f32; 4] {
        match self.property(name) {
            Some(MaterialProperty::Color(vector) | MaterialProperty::Vector(vector)) => vector,
            _ => otherwise,
        }
    }

    /// A colour property as the shader reads it, in a linear-light project.
    fn color(&self, name: &str, otherwise: [f32; 4]) -> [f32; 4] {
        let [r, g, b, a] = self.vector(name, otherwise);
        if self.poiyomi() && UNCONVERTED.contains(&name) && !self.record.reads(self.read_under(name)) {
            return [r, g, b, a];
        }
        [srgb_to_linear(r), srgb_to_linear(g), srgb_to_linear(b), a]
    }

    fn texture(&self, name: &str) -> Option<(u32, [f32; 4])> {
        match self.property(name)? {
            MaterialProperty::Texture(texture) => Some((texture.texture?.0, st(&texture))),
            _ => None,
        }
    }

    fn st(&self, name: &str) -> [f32; 4] {
        match self.property(name) {
            Some(MaterialProperty::Texture(texture)) => st(&texture),
            _ => PLAIN_ST,
        }
    }

    fn cubemap(&self, name: &str) -> Option<u32> {
        match self.property(name)? {
            MaterialProperty::Texture(texture) => Some(texture.cubemap?.0),
            _ => None,
        }
    }

    fn keyword(&self, keyword: &str) -> bool {
        self.record.keywords.iter().any(|known| known == keyword)
    }

    /// Whether Poiyomi compiles in the feature `keyword` names, which `toggle` sets: Unity drops a locked shader's own
    /// keywords from its material.
    fn compiled(&self, keyword: &str, toggle: &str) -> bool {
        self.keyword(keyword) || self.float(toggle, 0.0) == 1.0
    }

    /// Whether lilToon compiles the feature `keyword` gates: its Multi shader under the keyword, every other always.
    fn lil_compiled(&self, keyword: &str) -> bool {
        !self.record.shader_name.contains("Multi") || self.keyword(keyword)
    }

    fn poiyomi(&self) -> bool {
        self.record.shader == ShaderFamily::Poiyomi
    }

    fn liltoon(&self) -> bool {
        self.record.shader == ShaderFamily::Liltoon
    }

    fn standard(&self) -> bool {
        self.record.shader == ShaderFamily::Standard
    }

    /// Whether it is Unity's shader for transparent UI, which takes no light.
    fn transparent_ui(&self) -> bool {
        matches!(&*self.record.shader_name, "UI/Default" | "UI/Unlit/Transparent")
    }

    fn toon_standard(&self) -> bool {
        self.record.shader_name == "VRChat/Mobile/Toon Standard"
    }

    /// Whether Poiyomi 6 or 7 saved it, whose records name `_LightingType` and no `_LightingMode`.
    fn legacy(&self) -> bool {
        self.poiyomi() && self.number("_LightingType").is_some() && self.number("_LightingMode").is_none()
    }

    /// The alpha below which its shader discards.
    fn cutoff(&self, alpha: Alpha) -> f32 {
        let transparent = self.liltoon() && (["Transparent", "Cutout", "Fur", "Overlay"].iter().any(|kind| self.record.shader_name.contains(kind)) || self.record.shader_name.contains("Multi") && matches!(self.count("_TransparentMode", 0), 1 | 2));
        // Poiyomi 6 names it `_Clip`.
        let name = if self.poiyomi() && self.declares("_Clip") { "_Clip" } else { "_Cutoff" };
        match alpha {
            Alpha::Cutout => self.float(name, 0.5),
            Alpha::Blend if self.poiyomi() || transparent || self.keyword("_ALPHATEST_ON") => self.float(name, 0.0),
            _ => 0.0,
        }
    }

    /// `still` as the record's numbers now draw it.
    fn material(&self, mut still: Material) -> Material {
        // A locked Poiyomi shader holds what it does not declare as a constant.
        if let Some(MaterialProperty::Color(_)) = if self.poiyomi() { self.property("_Color") } else { self.record.declared.get("_Color").cloned() } {
            still.base = self.color("_Color", [1.0; 4]);
        }
        still.cutoff = self.cutoff(still.alpha);
        if self.poiyomi() {
            still.alpha_add = self.float("_AlphaMod", 0.0);
        }
        if let (Some(outline), Some((width, color, tint))) = (&mut still.outline, self.outline()) {
            (outline.factor, outline.color, outline.tint) = (width, color, tint);
        }
        if self.record.shader == ShaderFamily::Mtoon {
            return super::mtoon(self.record, still);
        }
        let placed = *still.look;
        let mut look = self.look();
        for (to, from) in look.matcaps.iter_mut().zip(placed.matcaps) {
            to.texture = from.texture;
        }
        (look.coat.cube, look.brdf.cube, look.cube_map.cube) = (placed.coat.cube, placed.brdf.cube, placed.cube_map.cube);
        *still.look = look;
        still
    }

    fn features(&self) -> Features {
        if self.record.shader == ShaderFamily::Mtoon {
            return Features::default();
        }
        let look = self.look();
        let slots = |on: &mut dyn Iterator<Item = bool>| on.enumerate().fold(0, |bits, (slot, on)| bits | (on as u32) << slot);
        let matcaps = slots(&mut look.matcaps.iter().map(|matcap| matcap.on != 0));
        let rims = slots(&mut look.rims.iter().map(|rim| rim.on != 0));
        let lighting = self.lighting();
        let brdf = self.brdf().is_some();
        let lil_rim = self.lil_rim();
        let normal = self.texture(self.normal.map).is_some() && (!self.toon_standard() || self.keyword("USE_NORMAL_MAPS")) && (!self.liltoon() || self.lil_normal());
        let anisotropy = self.anisotropy().is_some();
        let lit_map = self.lit_map();
        let masked_by_light = look.glitter.light_mask != 0.0 && lit_map != LitMap::Whole;
        let [distortion, distorted_normal] = self.distorted();
        Features {
            lighting,
            lit_map,
            decals: slots(&mut look.decals.iter().map(|decal| decal.on != 0)),
            cutting: slots(&mut look.decals.iter().map(|decal| decal.on != 0 && decal.cuts != 0)),
            matcaps,
            rims,
            emissions: slots(&mut look.emissions.iter().map(|emission| emission.on != 0)),
            adjust: look.hued != 0 || look.gamma != 1.0 || look.saturation != 1.0 || look.greyed != 0.0 || look.brightness != 0.0 || self.toon_standard() && look.emissions[0].hued != 0,
            // What a flat light alone draws does not turn with the normal.
            normal: normal && (lighting != Lighting::Flat || anisotropy || look.glitter.normal != 0.0 || masked_by_light || matcaps != 0 || rims != 0 || brdf || lil_rim || self.lil_shadow() || self.compiled("_CUBEMAP", "_CubeMapEnabled")),
            detail_normal: normal && self.toon_standard() && self.keyword("USE_DETAIL_MAPS") && self.count("_DetailUV", 0) == 0 && self.texture("_DetailNormalMap").is_some(),
            shadow: self.lil_shadow(),
            second_shadow: self.lil_shadow() && look.shadow.second[3] != 0.0,
            lil_rim,
            rim_shade: self.lil_rim_shade(),
            audio_link: look.heard.centre_out.iter().any(|term| term.present != 0) || look.heard.add.iter().chain(&look.heard.multiply).chain(&look.heard.matcap_alpha).chain(&look.heard.matcap_emission).chain(&look.heard.matcap_intensity).fold(0, |any, term| any | term.present) != 0,
            brdf,
            cube_map: self.cube_map().is_some(),
            coat: self.coat().is_some(),
            dissolve: self.dissolve().is_some(),
            post: look.post != Post { light_scale: look.post.light_scale, light_add: look.post.light_add, color_scale: look.post.color_scale, ..Look::plain().post },
            alpha: look.alpha_mask != 0 || look.dithered != 0 || look.forced_opaque != 0,
            matcap_normals: slots(&mut look.matcaps.iter().map(|matcap| matcap.on != 0 && matcap.own_normal != 0)),
            scroll: look.emissions.iter().any(|emission| emission.on != 0 && emission.scrolls != 0),
            light_emission: look.emissions.iter().any(|emission| emission.on != 0 && (emission.fluorescence != 0.0 || emission.glows != [1.0; 2])),
            glitter: look.glitter.layers != 0,
            anisotropy,
            parallax: look.parallax.layers != 0,
            distortion,
            distorted_normal,
            subsurface: look.subsurface.strength != 0.0,
            // Unity's Standard has no culling setting, so a two-sided record of that name is a glTF material's, whose
            // back faces glTF turns to the viewer.
            keeps_back_normal: self.standard() && self.record.shader_name != "Standard",
        }
    }

    fn lighting(&self) -> Lighting {
        if self.legacy() {
            return if self.count("_LightingType", 1) == 2 { Lighting::Lambert } else { Lighting::Ramp };
        }
        if self.poiyomi() {
            return match self.count("_LightingMode", 5) {
                5 => Lighting::Flat,
                6 => Lighting::Lambert,
                _ if self.float("_ShadowStrength", 1.0) == 0.0 && !self.declares("_ShadowStrength") => Lighting::Flat,
                _ => Lighting::Multilayer,
            };
        }
        if self.toon_standard() {
            return Lighting::ToonStandard;
        }
        if self.liltoon() || self.transparent_ui() || self.record.shader_name == "VRChat/Mobile/Toon Lit" {
            return Lighting::Flat;
        }
        Lighting::Lambert
    }

    fn lit_map(&self) -> LitMap {
        match self.count("_LightingMode", 5) {
            _ if !self.poiyomi() || self.legacy() => LitMap::Toon,
            5 => match self.number("_ForceFlatRampedLightmap") {
                Some(0.0) => LitMap::Whole,
                Some(_) => LitMap::Step,
                None => LitMap::Angle,
            },
            0 | 1 | 4 => LitMap::Border,
            _ => LitMap::Angle,
        }
    }

    fn look(&self) -> Look {
        let mut look = Look::plain();
        look.st = self.st("_MainTex");
        look.normal_st = self.st(self.normal.map);
        look.normal_scale = self.float(self.normal.scale, 1.0);
        // A material that blends its colour whole scales it by its alpha itself.
        look.premultiplied = self.record.blend.as_ref().is_some_and(|blend| blend.src_color == BlendFactor::One && blend.dst_color == BlendFactor::OneMinusSrcAlpha) as u32;
        if self.poiyomi() {
            self.poiyomi_look(&mut look);
        } else if self.liltoon() {
            self.lil_look(&mut look);
        } else if self.toon_standard() {
            self.toon_standard_look(&mut look);
        } else if self.transparent_ui() {
            look.unlit = 1.0;
        } else if self.standard() && self.keyword("_EMISSION") {
            let [r, g, b, _] = self.color("_EmissionColor", [0.0; 4]);
            look.emissions[0] = Emission { color: [r, g, b, 1.0], st: look.st, on: 1, opaque: 1, ..look.emissions[0] };
        }
        look.brdf = self.part(Part::Brdf, 0, |last| last.brdf, || self.brdf().unwrap_or(look.brdf));
        if let Some(known) = self.known {
            *known.look.borrow_mut() = look;
            known.stale.set(0);
        }
        look
    }

    fn pair(&self, name: &str, otherwise: [f32; 2]) -> [f32; 2] {
        let [x, y, ..] = self.vector(name, [otherwise[0], otherwise[1], 0.0, 0.0]);
        [x, y]
    }

    /// How a texture pans, in UV every twenty seconds.
    fn pan(&self, name: &str) -> [f32; 2] {
        self.pair(&format!("{name}Pan"), [0.0; 2])
    }

    fn poiyomi_look(&self, look: &mut Look) {
        look.normal_pan = self.pan(self.normal.map);
        look.glitter = self.part(Part::Glitter, 0, |last| last.glitter, || self.glitter().unwrap_or_default());
        look.anisotropy = self.part(Part::Anisotropy, 0, |last| last.anisotropy, || self.anisotropy().unwrap_or_default());
        look.parallax = self.part(Part::Parallax, 0, |last| last.parallax, || self.parallax().unwrap_or_default());
        look.distortion = self.part(Part::Distortion, 0, |last| last.distortion, || self.distortion().unwrap_or_default());
        look.subsurface = self.part(Part::Subsurface, 0, |last| last.subsurface, || self.subsurface().unwrap_or_default());
        look.light_floor = self.float("_LightingMinLightBrightness", 0.0);
        look.light_cap = if self.float("_LightingCapEnabled", 1.0) != 0.0 { self.float("_LightingCap", 1.0) } else { f32::MAX };
        look.monochrome = self.float("_LightingMonochromatic", 0.0);
        look.weighed = (!self.legacy() && self.count("_LightingColorMode", 0) == 0) as u32;
        look.emission_scale = self.float("_PPEmissionMultiplier", 1.0);
        look.post = self.part(Part::Post, 0, |last| last.post, || self.post());
        look.hull = self.part(Part::Hull, 0, |last| last.hull, || self.hull());
        if self.on("_MainColorAdjustToggle") {
            look.adjust_st = self.st("_MainColorAdjustTexture");
            if self.on("_MainHueShiftToggle") {
                look.hued = if self.float("_MainHueShiftReplace", 1.0) != 0.0 { 1 } else { 2 };
                look.hue = self.hue("_MainHueShift", "_MainHueShiftSelectOrShift", "");
            }
            look.gamma = self.float("_MainGamma", 1.0);
            look.greyed = -self.float("_Saturation", 0.0);
            look.brightness = self.float("_MainBrightness", 0.0);
        }
        let mode = self.count("_MainAlphaMaskMode", 0);
        let (strength, value, inverted) = (self.float("_AlphaMaskBlendStrength", 1.0), self.float("_AlphaMaskValue", 0.0), self.on("_AlphaMaskInvert"));
        if mode != 0 && self.count("_AlphaMaskUV", 0) == 0 && (self.texture("_AlphaMask").is_some() || mode != 2 || strength != 1.0 || value != 0.0 || inverted) {
            (look.alpha_mask, look.alpha_mask_strength, look.alpha_mask_value, look.alpha_mask_inverted) = (mode, strength, value, inverted as u32);
        }
        (look.dithered, look.dither_gradient, look.dither_bias) = (self.on("_AlphaDithering") as u32, self.float("_AlphaDitherGradient", 0.1), self.float("_AlphaDitherBias", 0.0));
        look.forced_opaque = self.on("_AlphaForceOpaque") as u32;
        if self.on("_EnableUDIMDiscardOptions") && self.count("_UDIMDiscardUV", 0) == 1 {
            look.dropped = (0..16).fold(0, |bits, tile| bits | (self.on(&format!("_UDIMDiscardRow{}_{}", tile / 4, tile % 4)) as u32) << tile);
        }
        for slot in 0..4 {
            look.decals[slot] = self.part(Part::Decal, slot, |last| last.decals[slot], || self.decal(slot).unwrap_or_default());
            look.matcaps[slot] = self.part(Part::Matcap, slot, |last| last.matcaps[slot], || self.matcap(slot).unwrap_or(look.matcaps[slot]));
            look.emissions[slot] = self.part(Part::Emission, slot, |last| last.emissions[slot], || self.emission(slot).unwrap_or(look.emissions[slot]));
            look.themes[slot] = self.part(Part::Theme, slot, |last| last.themes[slot], || self.theme(slot));
        }
        for slot in 0..2 {
            look.rims[slot] = self.part(Part::Rim, slot, |last| last.rims[slot], || self.rim(slot).unwrap_or_default());
        }
        look.multilayer = self.part(Part::Multilayer, 0, |last| last.multilayer, || self.multilayer());
        look.ramp = Ramp {
            start: self.color("_LightingStartColor", [1.0; 4]),
            end: self.color("_LightingEndColor", [1.0; 4]),
            offset: self.float("_ShadowOffset", 0.0),
            strength: self.float("_ShadowStrength", 1.0),
            indirect: self.float("_LightingIndirectContribution", 0.2),
            least: look.light_floor,
            dark: [self.float("_LightingNoIndirectThreshold", 0.01), self.float("_LightingNoIndirectMultiplier", 0.5)],
            gradient: [self.float("_LightingGradientStart", 0.0), self.float("_LightingGradientEnd", 0.5)],
            kind: self.count("_LightingType", 1),
            ..Ramp::default()
        };
        look.cube_map = self.part(Part::CubeMap, 0, |last| last.cube_map, || self.cube_map().unwrap_or(look.cube_map));
        look.coat = self.part(Part::Coat, 0, |last| last.coat, || self.coat().unwrap_or(look.coat));
        look.dissolve = self.part(Part::Dissolve, 0, |last| last.dissolve, || self.dissolve().unwrap_or_default());
        if let Some(known) = self.known {
            // It holds the terms of the slots drawn alone.
            let slots = 0xf * (Part::Matcap.bit(0) | Part::Emission.bit(0));
            if known.stale.get() & slots != 0 {
                known.stale.set(known.stale.get() | Part::Heard.bit(0));
            }
        }
        look.heard = self.part(Part::Heard, 0, |last| last.heard, || self.heard(look).unwrap_or_default());
    }

    fn hull(&self) -> Hull {
        // Poiyomi 8.0 only shifts the hue, and 8.1 and 9.0 name one vector.
        let [shift, saturation, value, gamma] = self.vector("_OutlineTexHSVG", [self.float("_OutlineHueOffset", 0.0), 1.0, 1.0, 1.0]);
        Hull {
            toned: self.on("_OutlineHueShift") as u32,
            shift: self.float("_OutlineHue", shift),
            speed: self.float("_OutlineHueOffsetSpeed", 0.0),
            saturation: self.float("_OutlineSaturation", saturation),
            value: self.float("_OutlineValue", value),
            gamma: self.float("_OutlineGamma", gamma),
            fixed: if self.on("_OutlineFixedSize") { self.float("_OutlineFixWidth", 1.0) } else { 0.0 },
            reach: self.float("_OutlinesMaxDistance", 1.0),
        }
    }

    fn post(&self) -> Post {
        let scales = Post {
            light_scale: self.float("_PPLightingMultiplier", 1.0),
            light_add: self.float("_PPLightingAddition", 0.0),
            color_scale: self.float("_PPFinalColorMultiplier", 1.0),
            ..Look::plain().post
        };
        if !self.compiled("POSTPROCESS", "_PostProcess") {
            return scales;
        }
        let hue = Hue { shift: self.float("_PPHue", 0.0), speed: 0.0, space: self.float("_PPHueShiftColorSpace", 1.0), select: self.float("_ppHueSelectOrShift", 1.0) };
        let (tint, scale) = (self.color("_PPTint", [1.0; 4]), self.vector("_PPRGB", [1.0; 4]));
        Post {
            hdr: self.float("_PPHDR", 0.0),
            // A hue that turns nothing is left as it is.
            hue: if hue.shift == 0.0 && hue.select == 1.0 { scales.hue } else { hue },
            tint: [tint[0] * scale[0], tint[1] * scale[1], tint[2] * scale[2], 1.0],
            saturation: self.float("_PPSaturation", 1.0),
            contrast: self.float("_PPContrast", 1.0),
            brightness: self.float("_PPBrightness", 1.0),
            lightness: self.float("_PPLightness", 0.0),
            ..scales
        }
    }

    /// The hue shift `name`, whose settings carry `n` past their names, `select` choosing whether it shifts.
    fn hue(&self, name: &str, select: &str, n: &str) -> Hue {
        Hue {
            shift: self.float(&format!("{name}{n}"), 0.0),
            speed: self.float(&format!("{name}Speed{n}"), 0.0),
            // Poiyomi 8 has no colour space to choose and turns its hues in HSV.
            space: self.float(&format!("{name}ColorSpace{n}"), 1.0),
            select: self.float(&format!("{select}{n}"), 1.0),
        }
    }

    /// Which global theme colour the property names, counted from one, 0 for none.
    fn themed(&self, name: &str) -> u32 {
        Some(self.count(name, 0)).filter(|theme| *theme <= 4).unwrap_or(0)
    }

    fn theme(&self, slot: usize) -> Theme {
        let [r, g, b, _] = self.color(&format!("_GlobalThemeColor{slot}"), [1.0; 4]);
        let exposure = r.max(g).max(b).max(1.0);
        let [h, s, v] = hsv([r / exposure, g / exposure, b / exposure]);
        let offset = |name: &str| self.float(&format!("_GlobalTheme{name}{slot}"), 0.0);
        Theme { hsv: [h, s, v, exposure], hue: offset("Hue"), saturation: offset("Saturation"), value: offset("Value"), speed: offset("HueSpeed") }
    }

    /// Poiyomi decal `slot` where it lies over the first UV.
    fn decal(&self, slot: usize) -> Option<Decal> {
        let n = suffix(slot);
        let keyword = ["GEOM_TYPE_BRANCH", "GEOM_TYPE_BRANCH_DETAIL", "GEOM_TYPE_FROND", "DEPTH_OF_FIELD_COC_VIEW"][slot];
        let blend = ColorBlend::of_decal(self.count(&format!("_DecalBlendType{n}"), 0))? as u32;
        if !self.compiled(keyword, &format!("_DecalEnabled{n}")) || self.count(&format!("_DecalTexture{n}UV"), 0) != 0 {
            return None;
        }
        let float = |name: &str, otherwise: f32| self.float(&format!("{name}{n}"), otherwise);
        let [x, y, ..] = self.vector(&format!("_DecalPosition{n}"), [0.5, 0.5, 0.0, 0.0]);
        let [width, height, ..] = self.vector(&format!("_DecalScale{n}"), [1.0, 1.0, 1.0, 0.0]);
        let [left, right, down, up] = self.vector(&format!("_DecalSideOffset{n}"), [0.0; 4]);
        let (low, high) = ([x - width * 0.5 - left, y - height * 0.5 - down], [x + width * 0.5 + right, y + height * 0.5 + up]);
        Some(Decal {
            color: self.color(&format!("_DecalColor{n}"), [1.0; 4]),
            st: self.st(&format!("_DecalTexture{n}")),
            place: [low[0], low[1], high[0] - low[0], high[1] - low[1]],
            centre: [x + (right - left) * 0.5, y + (up - down) * 0.5],
            angle: float("_DecalRotation", 0.0).to_radians(),
            // Unity's _Time.z is seconds times two.
            spin: 2.0 * float("_DecalRotationSpeed", 0.0).to_radians(),
            hue: self.hue("_DecalHueShift", "_DecalHueShiftSelectOrShift", &n),
            hued: (float("_DecalHueShiftEnabled", 0.0) != 0.0) as u32,
            blend,
            tiled: (float("_DecalTiled", 0.0) != 0.0) as u32,
            faces: self.count(&format!("_Decal{slot}FaceMask"), 0),
            symmetry: self.count(&format!("_DecalSymmetryMode{n}"), 0),
            cuts: self.count(&format!("_DecalOverrideAlpha{n}"), 0),
            cut_bounds: self.count(&format!("_Decal{slot}OverrideAlphaMode"), 0),
            alpha: float("_DecalBlendAlpha", 1.0),
            intensity: float("_DecalAlphaIntensity", 1.0),
            emission: float("_DecalEmissionStrength", 0.0),
            ..Look::decal()
        })
    }

    /// Poiyomi matcap `slot` where a view the overlay draws maps it.
    fn matcap(&self, slot: usize) -> Option<Matcap> {
        let p = MATCAPS[slot];
        let keyword = ["POI_MATCAP0", "COLOR_GRADING_HDR_3D", "POI_MATCAP2", "POI_MATCAP3"][slot];
        let mode = self.count(&format!("{p}UVMode"), 1);
        if !self.compiled(keyword, &format!("{p}Enable")) || mode > 2 {
            return None;
        }
        let float = |name: &str, otherwise: f32| self.float(&format!("{p}{name}"), otherwise);
        let circle = format!("_Matcap{}CircleMask", if slot == 0 { 0 } else { slot + 1 });
        let own_normal = format!("_Matcap{slot}NormalMap");
        Some(Matcap {
            color: self.color(&format!("{p}Color"), [1.0; 4]),
            hue: self.hue(&format!("{p}HueShift"), &format!("{p}HueSelectOrShift"), ""),
            texture: -1,
            reflection: (mode == 2) as u32,
            on: 1,
            hued: (float("HueShiftEnabled", 0.0) != 0.0) as u32,
            border: float("Border", 0.43),
            intensity: float("Intensity", 1.0),
            base_mix: float("BaseColorMix", 0.0),
            light_mask: float("LightMask", 0.0),
            replace: float("Replace", if slot == 0 { 1.0 } else { 0.0 }),
            multiply: float("Multiply", 0.0),
            add: float("Add", 0.0),
            screen: float("Screen", 0.0),
            mixed: float("Mixed", 0.0),
            light_add: float("AddToLight", 0.0),
            emission: float("EmissionStrength", 0.0),
            circled: self.on(&format!("{circle}Enabled")) as u32,
            circle_border: self.float(&format!("{circle}Border"), 0.45),
            circle_blur: self.float(&format!("{circle}Blur"), 0.1),
            theme: self.themed(&format!("{p}ColorThemeIndex")),
            normal: float("Normal", 1.0),
            rotation: float("Rotation", 0.0),
            lod: (1.0 - float("Smoothness", 1.0)) * MATCAP.ilog2() as f32,
            alpha_override: float("AlphaOverride", 0.0),
            // Naming no map, it keeps the surface's normal.
            own_normal: (self.on(&format!("_Matcap{slot}CustomNormal")) && self.texture(&own_normal).is_some() && !self.on(&format!("{own_normal}UV"))) as u32,
            normal_st: self.st(&own_normal),
            normal_pan: self.pan(&own_normal),
            normal_scale: self.float(&format!("{own_normal}Scale"), 1.0),
            lit: float("LightColorMix", 0.0),
        })
    }

    /// Poiyomi's rim light `slot` in its own style.
    fn rim(&self, slot: usize) -> Option<Rim> {
        let p = ["_Rim", "_Rim2"][slot];
        if !self.on(["_EnableRimLighting", "_EnableRim2Lighting"][slot]) || self.on(&format!("{p}Style")) {
            return None;
        }
        let float = |name: &str, otherwise: f32| self.float(&format!("{p}{name}"), otherwise);
        let (width, sharpness, hued) = (float("Width", 0.8), float("Sharpness", 0.25), float("HueShiftEnabled", 0.0) != 0.0);
        let rim = Rim { color: self.color(&format!("{p}LightColor"), [1.0; 4]), st: self.st(&format!("{p}Tex")), inverted: (float("LightingInvert", 0.0) != 0.0) as u32, emission: float("Strength", 0.0), hue: if hued { self.hue(&format!("{p}HueShift"), &format!("{p}HueSelectOrShift"), "") } else { Hue::default() }, hued: hued as u32, on: 1, ..Rim::default() };
        if self.legacy() {
            // An unbound noise texture is black, which widens the edge.
            let high = width + if self.texture(&format!("{p}WidthNoiseTexture")).is_none() { 0.5 * float("WidthNoiseStrength", 0.1) } else { 0.0 };
            return Some(Rim { low: sharpness.min(high), high, power: 1.0, legacy: 1, strength: float("LightColorBias", 0.0), brightness: float("Brighten", 0.0), normal: float("LightNormal", 1.0), ..rim });
        }
        let high = -0.05 + 1.05 * width;
        let shadowed = float("ShadowToggle", 0.0) != 0.0;
        Some(Rim {
            shadow_stepped: self.on(&format!("{p}ShadowMaskRampType")) as u32,
            shadow: if shadowed { float("ShadowMaskStrength", 1.0) } else { 0.0 },
            shadow_step: self.pair(&format!("{p}ShadowAlpha"), [0.0; 2]),
            shadow_inverted: self.on(&format!("{p}ShadowMaskInvert")) as u32,
            shadow_width: if shadowed { float("ShadowWidth", 0.0) } else { 0.0 },
            low: sharpness.min(high),
            high,
            power: float("Power", 1.0),
            blend: [ColorBlend::Add, ColorBlend::Replace, ColorBlend::Multiply, ColorBlend::Mixed, ColorBlend::Screen][self.count(["_RimPoiBlendMode", "_RimPoi2BlendMode"][slot], 0).min(4) as usize] as u32,
            strength: float("BlendStrength", 1.0),
            base_mix: float("BaseColorMix", 0.0),
            brightness: float("Brightness", 1.0),
            normal: self.float(["_Is_NormalMapToRimLight", "_Is_NormalMapToRim2Light"][slot], 1.0),
            ..rim
        })
    }

    /// Poiyomi emission `slot` where it lies over the first UV, and scrolls by the model's position if at all.
    fn emission(&self, slot: usize) -> Option<Emission> {
        let n = suffix(slot);
        let keyword = ["_EMISSION", "POI_EMISSION_1", "POI_EMISSION_2", "POI_EMISSION_3"][slot];
        if !self.compiled(keyword, &format!("_EnableEmission{n}")) || [format!("_EmissionMap{n}UV"), format!("_EmissionMask{n}UV")].iter().any(|name| self.on(name)) {
            return None;
        }
        let scrolls = self.on(&format!("_ScrollingEmission{n}"));
        if scrolls && ["_EmissionScrollingUseCurve", "_EmissionScrollingVertexColor"].iter().any(|name| self.on(&format!("{name}{n}"))) {
            return None;
        }
        let float = |name: &str, otherwise: f32| self.float(&format!("{name}{n}"), otherwise);
        let [r, g, b, _] = self.color(&format!("_EmissionColor{n}"), [1.0; 4]);
        let [x, y, z, _] = self.vector(&format!("_EmissiveScroll_Direction{n}"), [0.0, -10.0, 0.0, 0.0]);
        let (interval, velocity) = (float("_EmissiveScroll_Interval", 20.0), float("_EmissiveScroll_Velocity", 10.0));
        let (dim, bright) = (float("_GITDEMinLight", 0.0), float("_GITDEMaxLight", 1.0));
        let per_light = 1.0 / if bright == dim { 1e-6 } else { bright - dim };
        let in_dark = float("_EnableGITDEmission", 0.0) != 0.0;
        Some(Emission {
            color: [r, g, b, float("_EmissionStrength", 0.0)],
            st: self.st(&format!("_EmissionMap{n}")),
            blink: if float("_EmissionBlinkingEnabled", 0.0) != 0.0 { [float("_EmissiveBlink_Min", 0.0), float("_EmissiveBlink_Max", 1.0), float("_EmissiveBlink_Velocity", 4.0), float("_EmissionBlinkingOffset", 0.0)] } else { [1.0, 1.0, 0.0, 0.0] },
            hue: self.hue("_EmissionHueShift", "_EmissionHueSelectOrShift", &n),
            pan: self.pan(&format!("_EmissionMap{n}")),
            base_mix: float("_EmissionBaseColorAsMap", 0.0),
            replace: self.float(&format!("_EmissionReplace{slot}"), 0.0),
            centre_out: (float("_EmissionCenterOutEnabled", 0.0) != 0.0) as u32,
            centre_out_speed: float("_EmissionCenterOutSpeed", 5.0),
            hued: (float("_EmissionHueShiftEnabled", 0.0) != 0.0) as u32,
            on: 1,
            theme: self.themed(&format!("_EmissionColor{n}ThemeIndex")),
            fluorescence: if self.declares(&format!("_EmissionFluorescence{n}")) { float("_EmissionFluorescence", 0.0) } else { 0.0 },
            scrolls: (scrolls && interval != 0.0) as u32,
            // Unity's X mirrors the overlay's.
            scroll: if interval != 0.0 { [-x, y, z, velocity].map(|along| along / interval) } else { [0.0; 4] },
            scroll_offset: float("_EmissionScrollingOffset", 0.0),
            scroll_width: float("_EmissiveScroll_Width", 10.0).max(0.0),
            dark: if in_dark { [-dim * per_light, per_light] } else { [0.0; 2] },
            glows: if in_dark { [float("_GITDEMinEmissionMultiplier", 1.0), float("_GITDEMaxEmissionMultiplier", 0.0)] } else { [1.0; 2] },
            ..Emission::default()
        })
    }

    /// Poiyomi's glitter of round grains that reflect the view, added to the light, over the first UV.
    fn glitter(&self) -> Option<Glitter> {
        let other = ["_GlitterMode", "_GlitterShape", "_GlitterBlendType", "_GlitterUV", "_GlitterMaskUV", "_GlitterColorMapUV", "_GlitterScaleWithLighting", "_GlitterTextureRotation", "_GlitterRandomRotation", "_GlitterHueShiftEnabled"];
        let still = self.pair("_GlitterRandomRotationSpeed", [0.0; 2]) == [0.0; 2];
        if !self.poiyomi() || !self.compiled("_SUNDISK_SIMPLE", "_GlitterEnable") || !still || other.iter().any(|name| self.on(name)) || self.float("_GlitterRandomLocation", 1.0) != 1.0 {
            return None;
        }
        let size = self.float("_GlitterSize", 0.3);
        Some(Glitter {
            color: self.color("_GlitterColor", [1.0; 4]),
            color_st: self.st("_GlitterColorMap"),
            pan: self.pair("_GlitterUVPanning", [0.0; 2]),
            sizes: if self.on("_GlitterRandomSize") { self.pair("_GlitterMinMaxSize", [0.1, 0.5]) } else { [size; 2] },
            saturations: self.pair("_GlitterMinMaxSaturation", [0.8, 1.0]),
            values: self.pair("_GlitterMinMaxBrightness", [0.8, 1.0]),
            frequency: self.float("_GlitterFrequency", 300.0),
            layers: self.count("_GlitterLayers", 2).min(4),
            turn: self.float("_GlitterAngleRange", 90.0),
            speed: self.float("_GlitterSpeed", 10.0),
            bias: self.float("_GlitterBias", 0.8),
            contrast: self.float("_GlitterContrast", 300.0),
            least: self.float("_GlitterMinBrightness", 0.0),
            brightness: self.float("_GlitterBrightness", 3.0),
            base_mix: self.float("_GlitterUseSurfaceColor", 0.0),
            light_mask: self.float("_GlitterHideInShadow", 0.0),
            normal: self.float("_GlitterUseNormals", 0.0),
            colored: self.on("_GlitterRandomColors") as u32,
            // 9.2.80 brought both.
            sineless: self.declares("_UzumoreEnabled") as u32,
            theme: self.themed("_GlitterColorThemeIndex"),
            ends: [0; 2],
        })
    }

    /// Poiyomi's anisotropic highlights, neither stepped nor replacing the colour.
    fn anisotropy(&self) -> Option<Anisotropy> {
        let other = ["_AnisoReplace", "_Aniso0ToonMode", "_Aniso1ToonMode", "_AnisoGlobalMask"];
        if !self.poiyomi() || !self.compiled("POI_ANISOTROPICS", "_EnableAniso") || self.texture("_AnisoColorMap").is_some() || other.iter().any(|name| self.on(name)) {
            return None;
        }
        let strand = |at: usize| {
            let float = |name: &str, otherwise: f32| self.float(&format!("_Aniso{at}{name}"), otherwise);
            Strand { color: self.color(&format!("_Aniso{at}Tint"), [1.0; 4]), offset: float("Offset", 0.0), power: float("Power", [0.0, 0.1][at]), strength: float("Strength", 1.0), along: float("SwitchDirection", 0.0) }
        };
        Some(Anisotropy {
            strands: [strand(0), strand(1)],
            add: self.float("_AnisoAdd", 1.0),
            base_mix: self.float("_AnisoUseBaseColor", 0.0),
            light_mix: self.float("_AnisoUseLightColor", 1.0),
            light_mask: self.float("_AnisoHideInShadow", 1.0),
        })
    }

    /// Poiyomi's internal parallax, by its height map's red.
    fn parallax(&self) -> Option<Parallax> {
        let other = ["_ParallaxInternalHeightmapMode", "_ParallaxInternalHeightFromAlpha", "_ParallaxInternalHueShiftEnabled", "_ParallaxInternalMapMaskUV"];
        if !self.poiyomi() || !self.compiled("POI_INTERNALPARALLAX", "_PoiInternalParallax") || self.texture("_ParallaxInternalMap").is_none() || other.iter().any(|name| self.on(name)) {
            return None;
        }
        Some(Parallax {
            near: self.color("_ParallaxInternalMinColor", [1.0; 4]),
            far: self.color("_ParallaxInternalMaxColor", [1.0; 4]),
            st: self.st("_ParallaxInternalMap"),
            pan: self.pan("_ParallaxInternalMap"),
            pan_by: self.pair("_ParallaxInternalPanDepthSpeed", [0.0; 2]),
            depths: [self.float("_ParallaxInternalMinDepth", 0.0), self.float("_ParallaxInternalMaxDepth", 0.1)],
            fades: [self.float("_ParallaxInternalMinFade", 1.0), self.float("_ParallaxInternalMaxFade", 0.1)],
            layers: self.count("_ParallaxInternalIterations", 4).min(50),
            added: (self.count("_ParallaxInternalBlendMode", 0) == 0) as u32,
            blend: ColorBlend::of_decal(self.count("_ParallaxInternalSurfaceBlendMode", 8))? as u32,
            near_theme: self.themed("_ParallaxInternalMinColorThemeIndex"),
            far_theme: self.themed("_ParallaxInternalMaxColorThemeIndex"),
            ..Parallax::default()
        })
    }

    /// Whether its colour and its normal map are read under Poiyomi's distortion of the first UV.
    fn distorted(&self) -> [bool; 2] {
        const DISTORTED: u32 = 7;
        let other = ["_DistortionUvToDistort", "_DistortionFlowTextureUV", "_DistortionFlowTexture1UV", "_DistortionMaskUV"];
        let on = self.poiyomi() && self.compiled("USER_LUT", "_EnableDistortion") && !other.iter().any(|name| self.on(name));
        ["_MainTexUV", self.normal.uv].map(|name| on && self.count(name, 0) == DISTORTED)
    }

    fn distortion(&self) -> Option<Distortion> {
        self.distorted().contains(&true).then(|| Distortion {
            st: self.st("_DistortionFlowTexture"),
            second_st: self.st("_DistortionFlowTexture1"),
            pan: self.pan("_DistortionFlowTexture"),
            second_pan: self.pan("_DistortionFlowTexture1"),
            strengths: [self.float("_DistortionStrength", 0.5), self.float("_DistortionStrength1", 0.5)],
            ..Distortion::default()
        })
    }

    /// Poiyomi's subsurface scattering, evenly thick.
    fn subsurface(&self) -> Option<Subsurface> {
        if !self.poiyomi() || !self.compiled("POI_SUBSURFACESCATTERING", "_SubsurfaceScattering") || self.texture("_SSSThicknessMap").is_some() {
            return None;
        }
        Some(Subsurface {
            color: self.color("_SSSColor", [1.0, 0.0, 0.0, 1.0]),
            distortion: self.float("_SSSDistortion", 1.0),
            spread: self.float("_SSSSpread", 5.0),
            strength: self.float("_SSSStrength", 0.25) * (1.0 - self.float("_SSSThicknessMod", -1.0)).clamp(0.0, 1.0),
            base_mix: self.float("_SSSBaseColorMix", 0.0),
        })
    }

    /// Poiyomi's Multilayer Math, or for its other shadowed modes the nearest: one band in their shade's colour.
    fn multilayer(&self) -> Multilayer {
        let strength = self.float("_ShadowStrength", 1.0);
        let mode = self.count("_LightingMode", 5);
        if mode != 1 {
            let shade = self.color(if mode == 4 { "_1st_ShadeColor" } else { "_LightingShadowColor" }, [1.0; 4]);
            return Multilayer { first: shade, borders: [0.5, 0.0, 0.0, 0.0], blurs: [0.2, 0.0, 0.0, 0.0], strength, ignore_ambient: 1.0, ..Multilayer::default() };
        }
        let first = self.color("_ShadowColor", [0.7, 0.75, 0.85, 1.0]);
        let [r, g, b, a] = self.color("_ShadowBorderColor", [1.0, 0.0, 0.0, 1.0]);
        Multilayer {
            first: if first[3] > 0.0 { first } else { [1.0; 4] },
            second: self.color("_Shadow2ndColor", [0.0; 4]),
            third: self.color("_Shadow3rdColor", [0.0; 4]),
            edge: [r * a, g * a, b * a, 0.0],
            borders: [self.float("_ShadowBorder", 0.5), self.float("_Shadow2ndBorder", 0.5), self.float("_Shadow3rdBorder", 0.25), 0.0],
            blurs: [self.float("_ShadowBlur", 0.1), self.float("_Shadow2ndBlur", 0.3), self.float("_Shadow3rdBlur", 0.1), 0.0],
            edge_range: self.float("_ShadowBorderRange", 0.0),
            main: self.float("_ShadowMainStrength", 0.0),
            strength,
            ignore_ambient: self.float("_LightingIgnoreAmbientColor", 1.0),
            environment: self.float("_ShadowEnvStrength", 0.0),
            nonlinear: (self.float("_LightingMulitlayerNonLinear", 1.0) != 0.0) as u32,
            // A shader that blends no layer's normal steps its borders over its light map, which under an even ambient
            // light is the half-Lambert term eased in and out.
            eased: (!self.declares("_ShadowNormalStrength") && self.count("_LightingMapMode", 0) == 0) as u32,
            pad: 0,
        }
    }

    /// Poiyomi's cube map where nothing turns it.
    fn cube_map(&self) -> Option<CubeMap> {
        let blend = *[ColorBlend::Replace, ColorBlend::Multiply, ColorBlend::Add].get(self.count("_CubemapBlendType", 0) as usize)? as u32;
        let turned = ["_CubeMapRotation", "_CubeMapRotationPan"].iter().any(|name| self.vector(name, [0.0; 4])[..3] != [0.0; 3]);
        if turned || !self.poiyomi() || !self.compiled("_CUBEMAP", "_CubeMapEnabled") || self.count("_CubeMapMaskUV", 0) != 0 {
            return None;
        }
        let rough = 1.0 - self.float("_CubeMapSmoothness", 1.0);
        Some(CubeMap {
            color: self.color("_CubeMapColor", [1.0; 4]),
            intensity: self.float("_CubeMapIntensity", 1.0),
            theme: self.themed("_CubeMapColorThemeIndex"),
            lod: rough * rough * 8.0,
            direction: self.count("_CubeMapUVMode", 1).min(2),
            blend,
            amount: self.float("_CubeMapBlendAmount", 1.0),
            emission: self.float("_CubeMapEmissionStrength", 0.0),
            light_mask: self.float("_CubeMapLightMask", 0.0),
            cube: -1,
            normal: self.float("_CubeMapWorldNormalsStrength", 1.0),
            ends: [0; 2],
        })
    }

    fn coat(&self) -> Option<Coat> {
        if !self.poiyomi() || !self.compiled("POI_CLEARCOAT", "_ClearCoatBRDF") {
            return None;
        }
        let grazing = self.property("_ClearcoatFresnelStrength").is_some();
        Some(Coat {
            levels: [self.float("_ClearCoatStrength", 1.0), self.float("_ClearCoatSmoothness", 1.0), self.float("_ClearCoatReflectionStrength", 1.0), self.float("_ClearCoatSpecularStrength", 1.0)],
            inverts: ["_ClearCoatMaskInvert", "_ClearCoatSmoothnessMapInvert", "_ClearCoatReflectionMaskInvert", "_ClearCoatSpecularMaskInvert"].map(|name| self.on(name) as u32 as f32),
            st: self.st("_ClearCoatMaps"),
            specular_tint: self.color("_ClearCoatSpecularTint", [1.0; 4]),
            reflection_tint: self.color("_ClearCoatReflectionTint", [1.0; 4]),
            gsaa: if self.float("_ClearCoatGSAAEnabled", 1.0) != 0.0 { [self.float("_ClearCoatGSAAVariance", 0.15), self.float("_ClearCoatGSAAThreshold", 0.1)] } else { [0.0; 2] },
            cube: -1,
            lit_cube: (self.float("_ClearCoatLitFallback", 1.0) != 0.0) as u32,
            fresnel: if grazing { self.float("_ClearcoatFresnelStrength", 0.5) } else { self.float("_ClearCoatFresnel", 1.0) },
            grazing: grazing as u32,
            exposure_occlusion: self.float("_ClearcoatExposureOcclusion", 0.0),
            pad: 0,
        })
    }

    /// Poiyomi's Reflections & Specular over the first UV, or Unity's Standard surface.
    fn brdf(&self) -> Option<Brdf> {
        let white = [1.0; 4];
        if self.standard() {
            return Some(Brdf {
                levels: [self.float("_Metallic", 0.0), self.float("_Glossiness", 0.5), 1.0, 1.0],
                specular_tint: white,
                // The scene its reflections would show is not the overlay's to know.
                reflection_tint: [0.0; 4],
                form: BrdfForm::Grazing as u32,
                cube: -1,
                ..Brdf::default()
            });
        }
        if !self.poiyomi() || !self.compiled("MOCHIE_PBR", "_MochieBRDF") || self.on("_MochieMetallicMapsUV") {
            return None;
        }
        let form = if self.declares("_SFExposureOcclusion") {
            BrdfForm::Exposed
        } else if self.declares("_RefSpecFresnel") {
            BrdfForm::Fresnel
        } else {
            BrdfForm::Grazing
        };
        Some(Brdf {
            levels: [self.float("_MochieMetallicMultiplier", 0.0), self.float("_MochieRoughnessMultiplier", 1.0), self.float("_MochieReflectionStrength", 1.0), self.float("_MochieSpecularStrength", 1.0)],
            inverts: ["_MochieMetallicMapInvert", "_MochieRoughnessMapInvert", "_MochieReflectionMaskInvert", "_MochieSpecularMaskInvert"].map(|name| self.on(name) as u32 as f32),
            specular_tint: self.color("_MochieSpecularTint", [1.0; 4]),
            reflection_tint: self.color("_MochieReflectionTint", [1.0; 4]),
            specular_theme: self.themed("_MochieSpecularTintThemeIndex"),
            reflection_theme: self.themed("_MochieReflectionTintThemeIndex"),
            ends: [0; 2],
            gsaa: if self.float("_MochieGSAAEnabled", 1.0) != 0.0 { [self.float("_PoiGSAAVariance", 0.15), self.float("_PoiGSAAThreshold", 0.1)] } else { [0.0; 2] },
            fresnel: [self.float("_RefSpecFresnel", 1.0), self.float("_RefSpecFresnelBack", 1.0)],
            lit_cube: (self.float("_MochieLitFallback", 1.0) != 0.0) as u32,
            cube: -1,
            form: form as u32,
            exposure_occlusion: self.float("_SFExposureOcclusion", 0.0),
        })
    }

    /// Poiyomi's dissolve by its noise.
    fn dissolve(&self) -> Option<Dissolve> {
        if !self.poiyomi() || !self.compiled("DISTORT", "_EnableDissolve") || self.count("_DissolveType", 1) != 1 {
            return None;
        }
        Some(Dissolve {
            color: self.color("_DissolveTextureColor", [1.0; 4]),
            edge: self.color("_DissolveEdgeColor", [1.0; 4]),
            color_theme: self.themed("_DissolveTextureColorThemeIndex"),
            edge_theme: self.themed("_DissolveEdgeColorThemeIndex"),
            noise_st: self.st("_DissolveNoiseTexture"),
            detail_st: self.st("_DissolveDetailNoise"),
            noise_pan: self.pan("_DissolveNoiseTexture"),
            detail_pan: self.pan("_DissolveDetailNoise"),
            amount: self.float("_DissolveAlpha", 0.0) + (0..10).map(|at| self.float(&format!("_DissolveAlpha{at}"), 0.0)).sum::<f32>(),
            // An unbound detail noise is black.
            detail: if self.texture("_DissolveDetailNoise").is_some() { self.float("_DissolveDetailStrength", 0.1) } else { 0.0 },
            smoothing: self.float("_DissolveDetailEdgeSmoothing", 0.0),
            width: self.float("_DissolveEdgeWidth", 0.025),
            hardness: self.float("_DissolveEdgeHardness", 0.5),
            emission: self.float("_DissolveToEmissionStrength", 0.0),
            edge_emission: self.float("_DissolveEdgeEmission", 0.0),
            continuous: self.float("_ContinuousDissolve", 0.0),
            noise_inverted: self.on("_DissolveInvertNoise") as u32,
            detail_inverted: self.on("_DissolveInvertDetailNoise") as u32,
        })
    }

    /// The AudioLink terms of the emissions and matcaps `look` draws.
    fn heard(&self, look: &Look) -> Option<Heard> {
        let mut terms = avatar_core::audio_link::poiyomi::terms(self.record)?;
        for (terms, emission) in terms.emissions.iter_mut().zip(&look.emissions) {
            *terms = terms.take().filter(|_| emission.on != 0);
        }
        for (terms, matcap) in terms.matcaps.iter_mut().zip(&look.matcaps) {
            *terms = terms.take().filter(|_| matcap.on != 0);
        }
        Some(heard(&terms))
    }

    fn lil_normal(&self) -> bool {
        self.on("_UseBumpMap") && self.lil_compiled("_NORMALMAP")
    }

    fn lil_shadow(&self) -> bool {
        self.liltoon() && self.on("_UseShadow") && self.lil_compiled("_REQUIRE_UV2")
    }

    fn lil_rim(&self) -> bool {
        self.liltoon() && self.on("_UseRim") && self.lil_compiled("_METALLICGLOSSMAP") && self.float("_RimBlendMode", 1.0) == 1.0
    }

    fn lil_rim_shade(&self) -> bool {
        let gem = self.record.shader_name.contains("Gem") || self.record.shader_name.contains("Multi") && self.count("_TransparentMode", 0) == 6;
        self.liltoon() && self.on("_UseRimShade") && self.lil_compiled("AUTO_KEY_VALUE") && self.texture("_RimShadeMask").is_none() && !gem
    }

    fn lil_look(&self, look: &mut Look) {
        look.light_floor = self.float("_LightMinLimit", 0.05);
        look.light_cap = self.float("_LightMaxLimit", 1.0);
        look.monochrome = self.float("_MonochromeLighting", 0.0);
        look.unlit = self.float("_AsUnlit", 0.0);
        if !self.lil_normal() {
            look.normal_scale = 0.0;
        }
        let [turn, saturation, value, gamma] = self.vector("_MainTexHSVG", [0.0, 1.0, 1.0, 1.0]);
        if [turn, saturation, value, gamma] != [0.0, 1.0, 1.0, 1.0] {
            look.hued = 1;
            look.hue = Hue { shift: turn, speed: 0.0, space: 1.0, select: 1.0 };
            (look.saturation, look.brightness, look.gamma) = (saturation, value - 1.0, gamma);
        }
        let mode = self.count("_AlphaMaskMode", 0);
        if mode != 0 {
            (look.alpha_mask, look.alpha_mask_strength, look.alpha_mask_value) = (mode, self.float("_AlphaMaskScale", 1.0), self.float("_AlphaMaskValue", 0.0));
        }
        for (slot, n, keyword) in [(0, "2nd", "_COLORADDSUBDIFF_ON"), (1, "3rd", "_COLORCOLOR_ON")] {
            look.decals[slot] = self.lil_layer(n, keyword).unwrap_or_default();
        }
        for (slot, n, keyword) in [(0, "", "_MAPPING_6_FRAMES_LAYOUT"), (1, "2nd", "_SUNDISK_HIGH_QUALITY")] {
            look.matcaps[slot] = self.lil_matcap(n, keyword).unwrap_or(look.matcaps[slot]);
        }
        if self.on("_UseEmission") && self.lil_compiled("_EMISSION") && self.float("_EmissionBlendMode", 1.0) == 1.0 && !self.on("_EmissionMap_UVMode") {
            let [r, g, b, a] = self.color("_EmissionColor", [1.0; 4]);
            look.emissions[0] = Emission { color: [r * a, g * a, b * a, self.float("_EmissionBlend", 1.0)], st: self.st("_EmissionMap"), base_mix: self.float("_EmissionMainStrength", 0.0), on: 1, ..look.emissions[0] };
        }
        let [r, g, b, _] = self.color("_ShadowBorderColor", [1.0, 0.1, 0.0, 1.0]);
        look.shadow = Shadow {
            color: self.color("_ShadowColor", [0.82, 0.76, 0.85, 1.0]),
            second: self.color("_Shadow2ndColor", [0.68, 0.66, 0.79, 1.0]),
            edge: [r, g, b, 0.0],
            st: look.st,
            second_st: look.st,
            border: self.float("_ShadowBorder", 0.5),
            blur: self.float("_ShadowBlur", 0.1),
            strength: self.float("_ShadowStrength", 1.0),
            main: self.float("_ShadowMainStrength", 0.0),
            second_border: self.float("_Shadow2ndBorder", 0.15),
            second_blur: self.float("_Shadow2ndBlur", 0.1),
            edge_range: self.float("_ShadowBorderRange", 0.08),
            normal: self.float("_ShadowNormalStrength", 1.0),
            on: self.lil_shadow() as u32,
            ..Shadow::default()
        };
        let faded = |on: bool, [r, g, b, a]: [f32; 4]| [r, g, b, if on { a } else { 0.0 }];
        look.lil_rim = LilRim {
            color: faded(self.lil_rim(), self.color("_RimColor", [0.66, 0.5, 0.48, 1.0])),
            st: look.st,
            main: self.float("_RimMainStrength", 0.0),
            border: self.float("_RimBorder", 0.5),
            blur: self.float("_RimBlur", 0.65),
            power: self.float("_RimFresnelPower", 3.5),
            lit: self.float("_RimEnableLighting", 1.0),
            shadow_mask: self.float("_RimShadowMask", 0.5),
            backface: (self.float("_RimBackfaceMask", 1.0) <= 0.0) as u32,
            normal: self.float("_RimNormalStrength", 1.0),
            shade: faded(self.lil_rim_shade(), self.color("_RimShadeColor", [0.5, 0.5, 0.5, 1.0])),
            shade_border: self.float("_RimShadeBorder", 0.5),
            shade_blur: self.float("_RimShadeBlur", 1.0),
            shade_power: self.float("_RimShadeFresnelPower", 1.0),
            shade_normal: self.float("_RimShadeNormalStrength", 1.0),
        };
    }

    /// lilToon's 2nd or 3rd main texture where it lies over the first UV as a plain layer.
    fn lil_layer(&self, n: &str, keyword: &str) -> Option<Decal> {
        let p = format!("_Main{n}Tex");
        let plain = ["_UVMode", "Angle", "ShouldCopy", "ShouldFlipCopy", "IsLeftOnly", "IsRightOnly", "ShouldFlipMirror", "IsMSDF"].iter().all(|name| !self.on(&format!("{p}{name}")));
        if !self.on(&format!("_UseMain{n}Tex")) || !self.lil_compiled(keyword) || !plain {
            return None;
        }
        let [x, y, right, up] = self.st(&p);
        Some(Decal {
            color: self.color(&format!("_Color{n}"), [1.0; 4]),
            place: [-right / x, -up / y, 1.0 / x, 1.0 / y],
            blend: *[ColorBlend::Replace, ColorBlend::Add, ColorBlend::Screen, ColorBlend::Multiply].get(self.count(&format!("{p}BlendMode"), 0) as usize)? as u32,
            tiled: !self.on(&format!("{p}IsDecal")) as u32,
            faces: self.count(&format!("{p}_Cull"), 0),
            ..Look::decal()
        })
    }

    fn lil_matcap(&self, n: &str, keyword: &str) -> Option<Matcap> {
        let p = format!("_MatCap{n}");
        if !self.on(&format!("_UseMatCap{n}")) || !self.lil_compiled(keyword) || self.texture(&format!("{p}Tex")).is_none() {
            return None;
        }
        let float = |name: &str, otherwise: f32| self.float(&format!("{p}{name}"), otherwise);
        let (mode, blend, lit) = (self.count(&format!("{p}BlendMode"), 1), float("Blend", 1.0), float("EnableLighting", 1.0));
        let share = |at: u32| if mode == at { blend } else { 0.0 };
        Some(Matcap {
            color: self.color(&format!("{p}Color"), [1.0; 4]),
            border: 0.5,
            intensity: 1.0,
            base_mix: float("MainStrength", 0.0),
            light_mask: float("ShadowMask", 0.0),
            replace: share(0),
            add: share(1) * lit,
            emission: share(1) * (1.0 - lit),
            screen: share(2),
            multiply: share(3),
            normal: float("NormalStrength", 1.0),
            lod: float("Lod", 0.0),
            on: 1,
            ..Look::plain().matcaps[0]
        })
    }

    fn toon_standard_look(&self, look: &mut Look) {
        look.light_cap = if self.float("_LimitBrightness", 1.0) != 0.0 { 1.0 } else { f32::MAX };
        look.least_brightness = self.float("_MinBrightness", 0.0);
        look.ramp = Ramp { tint: self.float("_ShadowAlbedo", 0.5), boost: self.float("_ShadowBoost", 0.0), ..Ramp::default() };
        let hues = self.keyword("USE_HUE_SHIFT");
        let turned = |name: &str| Hue { shift: self.float(name, 0.0), speed: 0.0, space: 2.0, select: 1.0 };
        if hues {
            (look.hued, look.hue) = (1, turned("_HueShift"));
        }
        if self.keyword("USE_DETAIL_MAPS") && self.count("_DetailUV", 0) == 0 {
            look.detail_normal_st = self.st("_DetailNormalMap");
            look.detail_normal_scale = self.float("_DetailNormalMapScale", 1.0);
            if self.texture("_DetailAlbedoMap").is_some() {
                let mode = self.count("_DetailMode", 0);
                // Unity's linear-space unity_ColorSpaceDouble.
                let double = if mode == 3 { 4.594_793_8 } else { 1.0 };
                look.decals[0] = Decal { color: [double, double, double, 1.0], st: self.st("_DetailAlbedoMap"), hue: turned("_DetailHueShift"), hued: (hues && self.on("_DetailHueShift")) as u32, blend: [ColorBlend::Replace, ColorBlend::Add, ColorBlend::Multiply, ColorBlend::Multiply][mode.min(3) as usize] as u32, tiled: 1, opaque: (mode != 0) as u32, ..Look::decal() };
            }
        }
        if self.keyword("USE_MATCAP") {
            let strength = self.float("_MatcapStrength", 1.0);
            let multiplies = self.on("_MatcapType");
            look.matcaps[0] = Matcap { on: 1, normal: 1.0, add: if multiplies { 0.0 } else { strength }, multiply: if multiplies { strength } else { 0.0 }, ..look.matcaps[0] };
        }
        if self.keyword("USE_RIMLIGHT") {
            let (range, sharpness) = (self.float("_RimRange", 0.3), self.float("_RimSharpness", 0.1));
            let [r, g, b, _] = self.color("_RimColor", [1.0; 4]);
            look.rims[0] = Rim { color: [r, g, b, 1.0], st: PLAIN_ST, low: range - sharpness, high: range + sharpness, power: 1.0, base_mix: self.float("_RimAlbedoTint", 0.0), brightness: self.float("_RimIntensity", 0.5), emission: 1.0, normal: 1.0, on: 1, environmental: self.on("_RimEnvironmental") as u32, ..Rim::default() };
        }
        let [r, g, b, _] = self.color("_EmissionColor", [0.0; 4]);
        if self.count("_EmissionUV", 0) == 0 && (r + g + b != 0.0 || self.declares("_EmissionColor")) {
            look.emissions[0] = Emission { color: [r, g, b, self.float("_EmissionStrength", 1.0)], st: self.st("_EmissionMap"), hue: turned("_EmissionHueShift"), hued: hues as u32, opaque: 1, on: 1, ..look.emissions[0] };
        }
    }

    /// Whether its Poiyomi shader holds the outline pass: up to 8 those named for it, from 9 every one.
    fn outlines(&self) -> bool {
        let name = &self.record.shader_name;
        let old = || {
            let old = |release: &str| release.split('.').next().and_then(|major| major.parse::<u32>().ok()).is_some_and(|major| major < 9);
            self.record.version.as_deref().map_or_else(|| name.split('/').any(|part| old(part.trim_start_matches("Poiyomi "))), old)
        };
        // A locked shader need not declare all that its material saved.
        name.contains("Outline") || self.declares("_EnableOutlines") || name.starts_with("Hidden/Locked/") && !old() && self.property("_EnableOutlines").is_some()
    }

    /// The stencil state saved under `prefix`, None where it neither tests nor writes. A partial mask is
    /// read as a whole one; a state for each side, what a failed test does, and operations but Replace are ignored.
    fn stencil(&self, prefix: &str) -> Option<Stencil> {
        let [compare, drawn, hidden] = match self.record.shader {
            ShaderFamily::Poiyomi => ["CompareFunction", "PassOp", "ZFailOp"],
            ShaderFamily::Liltoon => ["Comp", "Pass", "ZFail"],
            _ => return None,
        };
        let count = |name: &str, otherwise: u32| self.count(&format!("{prefix}{name}"), otherwise);
        if count("Type", 0) == 1 {
            return None;
        }
        let compare = match count(compare, 8) {
            1 => CompareFunction::Never,
            2 => CompareFunction::Less,
            3 => CompareFunction::Equal,
            4 => CompareFunction::LessEqual,
            5 => CompareFunction::Greater,
            6 => CompareFunction::NotEqual,
            7 => CompareFunction::GreaterEqual,
            _ => CompareFunction::Always,
        };
        const REPLACE: u32 = 2;
        let [replaces_drawn, replaces_hidden] = [drawn, hidden].map(|operation| count("WriteMask", 255) != 0 && count(operation, 0) == REPLACE);
        (compare != CompareFunction::Always || replaces_drawn || replaces_hidden).then(|| Stencil { reference: count("Ref", 0).min(255) as u8, compare, replaces_drawn, replaces_hidden })
    }

    /// The outline pass's width in the model's units, its colour and how far the albedo tints it.
    fn outline(&self) -> Option<(f32, [f32; 3], f32)> {
        if self.liltoon() {
            let [r, g, b, _] = self.color("_OutlineColor", [0.6, 0.56, 0.73, 1.0]);
            return self.record.shader_name.contains("Outline").then(|| (self.float("_OutlineWidth", 0.08) / 100.0, [r, g, b], 0.0));
        }
        if !self.poiyomi() || !self.outlines() || self.on("_OutlineMaskUV") || self.on("_OutlineTextureUV") {
            return None;
        }
        let old = self.record.shader_name.contains(".poiyomi/Toon/");
        // A rim-light, directional or drop-shadow outline is not drawn.
        let enabled = if self.count("_OutlineExpansionMode", 1) > 1 { 0.0 } else { self.float("_EnableOutlines", if self.property("_EnableOutlines").is_some() { 0.0 } else { 1.0 }) };
        let [r, g, b, _] = self.color("_LineColor", [1.0; 4]);
        Some((self.float("_LineWidth", if old { 0.0 } else { 1.0 }) / 100.0 * enabled, [r, g, b], if old { 0.0 } else { self.float("_OutlineTintMix", 0.0) }))
    }
}

pub fn st(texture: &avatar_core::model::TextureProperty) -> [f32; 4] {
    [texture.tiling[0], texture.tiling[1], texture.offset[0], texture.offset[1]]
}

/// What fills one channel of a packed mask, over the material's UV.
struct Cover {
    slot: Option<Slot>,
    read: Read,
    /// The global mask blended into it: its texture and channel, and how it blends.
    global: Option<(Option<Slot>, usize, usize)>,
    /// Whether it is inverted under its global mask too.
    inverted: bool,
}

enum Read {
    Whole,
    Channel(usize),
    Inverted(usize),
    /// The least of the channels, each as strong as this says.
    Occlusion([f32; 4]),
}

impl Cover {
    fn bytes(&self, size: (u32, u32)) -> Vec<u8> {
        let global = self.global.as_ref().map(|(slot, channel, blend)| (over(size, slot.as_ref()), *channel, *blend));
        over(size, self.slot.as_ref())
            .iter()
            .enumerate()
            .map(|(at, texel)| {
                let own = match self.read {
                    Read::Whole => 1.0,
                    Read::Channel(channel) => texel[channel],
                    Read::Inverted(channel) => 1.0 - texel[channel],
                    Read::Occlusion(strengths) => (0..4).fold(1.0, |least: f32, at| least.min(1.0 + (texel[at] - 1.0) * strengths[at])),
                };
                let share = global.as_ref().map_or(own, |(global, channel, blend)| mask_blend(own, global[at][*channel], *blend));
                byte(if self.inverted { 1.0 - share } else { share })
            })
            .collect()
    }
}

/// The records' textures as they are loaded.
struct Textures<'a> {
    sources: &'a Sources<'a>,
    decoded: RefCell<HashMap<u32, Option<Rc<Image>>>>,
    looks: Looks,
    /// Each unpacked map's place in `looks.images`, by texture and encoding.
    known: HashMap<(u32, bool), usize>,
    matcaps: HashMap<u32, i32>,
    cubes: HashMap<u32, i32>,
}

impl Textures<'_> {
    fn image(&self, texture: u32) -> Option<Rc<Image>> {
        self.decoded.borrow_mut().entry(texture).or_insert_with(|| (self.sources.image)(texture).filter(|image| image.width > 0 && image.height > 0).map(Rc::new)).clone()
    }

    fn slot(&self, m: &Properties, name: &str) -> Option<Slot> {
        let (texture, st) = m.texture(name)?;
        Some(Slot { image: self.image(texture)?, st, srgb: (self.sources.srgb)(texture).unwrap_or(false) })
    }

    /// The map `name` samples whole, `color` where an export that does not say how it is encoded holds a colour in it.
    fn whole(&mut self, m: &Properties, name: &str, color: bool) -> Option<usize> {
        let (texture, _) = m.texture(name)?;
        let srgb = color && (self.sources.srgb)(texture).unwrap_or(true) || !color && !name.contains("Normal") && name != "_BumpMap" && (self.sources.srgb)(texture).unwrap_or(false);
        if let Some(&at) = self.known.get(&(texture, srgb)) {
            return Some(at);
        }
        let image = self.image(texture)?;
        self.looks.images.push(MapImage { image: at_most(&image, LAYER), srgb });
        self.known.insert((texture, srgb), self.looks.images.len() - 1);
        Some(self.looks.images.len() - 1)
    }

    /// The covers as one image's channels, at the size of the largest texture they read, white where one is none; None
    /// where all are.
    fn packed(&mut self, covers: [Option<Cover>; 4]) -> Option<usize> {
        if covers.iter().all(Option::is_none) {
            return None;
        }
        let size = size(covers.iter().flatten().flat_map(|cover| cover.slot.iter().chain(cover.global.iter().flat_map(|(slot, ..)| slot))));
        let channels = covers.map(|cover| cover.map(|cover| cover.bytes(size)));
        let rgba = (0..(size.0 * size.1) as usize).flat_map(|texel| channels.each_ref().map(|channel| channel.as_ref().map_or(255, |channel| channel[texel]))).collect();
        self.looks.images.push(MapImage { image: Image { width: size.0, height: size.1, rgba }, srgb: false });
        Some(self.looks.images.len() - 1)
    }

    /// The global mask `property` names, counted from one, blended as `blend` says.
    fn global(&self, m: &Properties, property: &str, blend: &str) -> Option<(Option<Slot>, usize, usize)> {
        let at = m.count(property, 0).checked_sub(1)? as usize;
        let slot = m.compiled("POI_GLOBALMASK_TEXTURES", "_GlobalMaskTexturesEnable").then(|| self.slot(m, &format!("_GlobalMaskTexture{}", at / 4))).flatten();
        Some((slot, at % 4, m.count(blend, 2) as usize))
    }

    /// The mask `property`'s cover, None where it covers all: its channel, past the fourth none of them, inverted where
    /// it says, under the global mask `global` names.
    fn mask(&self, m: &Properties, property: &str, channel: usize, inverted: bool, global: &str) -> Option<Cover> {
        let read = match channel {
            4.. => Read::Whole,
            _ if inverted => Read::Inverted(channel),
            _ => Read::Channel(channel),
        };
        let cover = Cover { slot: self.slot(m, property), read, global: self.global(m, global, &format!("{global}BlendType")), inverted: false };
        (cover.slot.is_some() || cover.global.is_some() || inverted).then_some(cover)
    }

    /// The occlusion `name`'s texture gives, each channel at its strength.
    fn occlusion(&self, m: &Properties, name: &str, strengths: [f32; 4]) -> Option<Cover> {
        Some(Cover { slot: Some(self.slot(m, name)?), read: Read::Occlusion(strengths), global: None, inverted: false })
    }

    fn load(&mut self, m: &Properties, still: &mut Material) {
        if m.record.shader == ShaderFamily::Mtoon {
            return;
        }
        let features = still.features;
        let mut maps = [None; MAPS];
        if features.normal {
            maps[Map::Normal as usize] = self.whole(m, m.normal.map, false);
        }
        if features.detail_normal {
            maps[Map::DetailNormal as usize] = self.whole(m, "_DetailNormalMap", false);
        }
        let look = still.look.as_mut();
        let matcap_of = |textures: &mut Self, name: &str| -> i32 {
            let Some((texture, _)) = m.texture(name) else { return -1 };
            if let Some(&at) = textures.matcaps.get(&texture) {
                return at;
            }
            let Some(image) = textures.image(texture) else { return -1 };
            textures.looks.matcaps.push(resized(&image, MATCAP, MATCAP));
            textures.matcaps.insert(texture, textures.looks.matcaps.len() as i32 - 1);
            textures.looks.matcaps.len() as i32 - 1
        };
        if m.poiyomi() {
            if features.adjust {
                maps[Map::Adjust as usize] = self.whole(m, "_MainColorAdjustTexture", false);
            }
            for slot in 0..4 {
                let n = suffix(slot);
                if features.decals >> slot & 1 != 0 {
                    maps[Map::Decal0 as usize + slot] = self.whole(m, &format!("_DecalTexture{n}"), true);
                }
                if features.emissions >> slot & 1 != 0 {
                    maps[Map::Emission0 as usize + slot] = self.whole(m, &format!("_EmissionMap{n}"), true);
                }
                if features.matcaps >> slot & 1 != 0 {
                    look.matcaps[slot].texture = matcap_of(self, MATCAPS[slot]);
                }
                if features.matcap_normals >> slot & 1 != 0 {
                    maps[Map::MatcapNormal0 as usize + slot] = self.whole(m, &format!("_Matcap{slot}NormalMap"), false);
                }
            }
            for (slot, name) in ["_RimTex", "_Rim2Tex"].iter().enumerate() {
                if features.rims >> slot & 1 != 0 {
                    maps[Map::Rim0 as usize + slot] = self.whole(m, name, true);
                }
            }
            if features.lighting == Lighting::Ramp {
                maps[Map::Ramp as usize] = self.whole(m, "_ToonRamp", true);
            }
            if features.dissolve {
                maps[Map::DissolveNoise as usize] = self.whole(m, "_DissolveNoiseTexture", false);
                maps[Map::DissolveDetail as usize] = self.whole(m, "_DissolveDetailNoise", false);
            }
            if features.glitter {
                maps[Map::GlitterColor as usize] = self.whole(m, "_GlitterColorMap", true);
                maps[Map::GlitterGrain as usize] = self.whole(m, "_GlitterTexture", true);
            }
            if features.parallax {
                maps[Map::Parallax as usize] = self.whole(m, "_ParallaxInternalMap", false);
            }
            self.poiyomi_masks(m, features, &mut maps);
            look.brdf.cube = if features.brdf { self.cube(m, "_MochieReflCube") } else { -1 };
            look.cube_map.cube = if features.cube_map { self.cube(m, "_CubeMap") } else { -1 };
            look.coat.cube = if features.coat { self.cube(m, "_ClearCoatFallback") } else { -1 };
        } else if m.liltoon() {
            for (slot, n) in ["2nd", "3rd"].iter().enumerate() {
                if features.decals >> slot & 1 != 0 {
                    maps[Map::Decal0 as usize + slot] = self.whole(m, &format!("_Main{n}Tex"), true);
                }
            }
            for (slot, n) in ["", "2nd"].iter().enumerate() {
                if features.matcaps >> slot & 1 != 0 {
                    look.matcaps[slot].texture = matcap_of(self, &format!("_MatCap{n}Tex"));
                }
            }
            if features.emissions != 0 {
                maps[Map::Emission0 as usize] = self.whole(m, "_EmissionMap", true);
            }
            if features.shadow {
                // An unbound shade texture leaves the albedo, as one of no alpha does.
                maps[Map::Shade as usize] = Some(self.whole(m, "_ShadowColorTex", true).unwrap_or_else(|| self.clear()));
                maps[Map::SecondShade as usize] = Some(self.whole(m, "_Shadow2ndColorTex", true).unwrap_or_else(|| self.clear()));
            }
            if features.lil_rim {
                maps[Map::Rim0 as usize] = self.whole(m, "_RimColorTex", true);
            }
            self.lil_masks(m, features, &mut maps);
        } else if m.toon_standard() {
            maps[Map::Ramp as usize] = self.whole(m, "_Ramp", false);
            if features.decals != 0 {
                maps[Map::Decal0 as usize] = self.whole(m, "_DetailAlbedoMap", true);
            }
            if features.emissions != 0 {
                maps[Map::Emission0 as usize] = self.whole(m, "_EmissionMap", true);
            }
            if features.matcaps != 0 {
                look.matcaps[0].texture = matcap_of(self, "_Matcap");
            }
            let mask = |textures: &Self, on: bool, name: &str, otherwise: u32| on.then(|| textures.mask(m, name, m.count(&format!("{name}Channel"), otherwise).min(3) as usize, false, "")).flatten();
            maps[Map::Adjust as usize] = self.packed([mask(self, features.adjust, "_HueShiftMask", 1), None, None, None]);
            maps[Map::DecalMasks as usize] = self.packed([mask(self, features.decals != 0 || features.detail_normal, "_DetailMask", 3), None, None, None]);
            maps[Map::MatcapMasks as usize] = self.packed([mask(self, features.matcaps != 0, "_MatcapMask", 0), None, None, None]);
            let occlusion = m.keyword("USE_OCCLUSION_MAP").then(|| self.occlusion(m, "_OcclusionMap", only(m.count("_OcclusionMapChannel", 1), m.float("_OcclusionStrength", 1.0)))).flatten();
            maps[Map::Masks as usize] = self.packed([None, occlusion, None, None]);
        } else if m.standard() {
            if features.emissions != 0 {
                maps[Map::Emission0 as usize] = self.whole(m, "_EmissionMap", true);
            }
            maps[Map::Masks as usize] = self.packed([None, self.occlusion(m, "_OcclusionMap", only(1, m.float("_OcclusionStrength", 1.0))), None, None]);
        }
        still.maps = maps;
    }

    fn poiyomi_masks(&mut self, m: &Properties, features: Features, maps: &mut [Option<usize>; MAPS]) {
        let channel = |name: &str, otherwise: usize| m.count(name, otherwise as u32).min(3) as usize;
        let decals = std::array::from_fn(|slot| {
            let mask = || self.mask(m, "_DecalMask", channel(&format!("_Decal{slot}MaskChannel"), slot), false, &format!("_Decal{slot}GlobalMask"));
            (features.decals >> slot & 1 != 0).then(mask).flatten()
        });
        maps[Map::DecalMasks as usize] = self.packed(decals);
        let emissions = std::array::from_fn(|slot| {
            let n = suffix(slot);
            let mask = || self.mask(m, &format!("_EmissionMask{n}"), channel(&format!("_EmissionMask{n}Channel"), 0), m.on(&format!("_EmissionMaskInvert{n}")), &format!("_EmissionMask{slot}GlobalMask"));
            (features.emissions >> slot & 1 != 0).then(mask).flatten()
        });
        maps[Map::EmissionMasks as usize] = self.packed(emissions);
        let of = |on: bool, name: &str, inverts: bool| on.then(|| self.mask(m, name, channel(&format!("{name}Channel"), 0), inverts && m.on(&format!("{name}Invert")), &format!("{name}GlobalMask"))).flatten();
        let matcaps = std::array::from_fn(|slot| of(features.matcaps >> slot & 1 != 0, &format!("{}Mask", MATCAPS[slot]), true));
        let rims = ["_RimMask", "_Rim2Mask"].map(|name| of(features.rims & if name == "_RimMask" { 1 } else { 2 } != 0, name, !m.legacy()));
        // Poiyomi inverts the cube map's mask after blending in the global mask, the others' before.
        let inverted = m.on("_CubeMapMaskInvert");
        let cube = features.cube_map.then(|| of(true, "_CubeMapMask", false).or(inverted.then_some(Cover { slot: None, read: Read::Whole, global: None, inverted: false }))).flatten();
        let cube = cube.map(|cover| Cover { inverted, ..cover });
        let occlusion = if m.legacy() {
            (features.lighting == Lighting::Ramp).then(|| self.occlusion(m, "_LightingAOTex", only(0, m.float("_AOStrength", 1.0)))).flatten()
        } else if (features.brdf || features.coat) && !m.on("_LightingAOMapsUV") {
            let strengths = ["R", "G", "B", "A"].map(|channel| m.float(&format!("_LightDataAOStrength{channel}"), if channel == "R" { 1.0 } else { 0.0 }));
            let global = self.global(m, "_LightDataAOGlobalMaskR", "_LightDataAOGlobalMaskBlendTypeR");
            let cover = Cover { slot: self.slot(m, "_LightingAOMaps"), read: Read::Occlusion(strengths), global, inverted: false };
            (cover.slot.is_some() || cover.global.is_some()).then_some(cover)
        } else {
            None
        };
        let red = |on: bool, name: &str| on.then(|| self.mask(m, name, 0, false, "")).flatten();
        let masks = [cube, occlusion, red(features.alpha, "_AlphaMask"), red(features.lighting == Lighting::Ramp, "_LightingShadowMask")];
        let dissolve = features.dissolve.then(|| self.mask(m, "_DissolveMask", 0, m.on("_DissolveMaskInvert"), "_DissolveMaskGlobalMask")).flatten();
        let levels = |on: bool, map: &str, named: [(&str, &str); 4]| {
            let mut at = 0;
            named.map(|(name, global)| {
                at += 1;
                on.then(|| self.mask(m, map, m.count(&format!("{map}{name}Channel"), at - 1) as usize, false, global)).flatten()
            })
        };
        let brdf = levels(features.brdf, "_MochieMetallicMaps", [("Metallic", "_MochieMetallicGlobalMask"), ("Roughness", "_MochieSmoothnessGlobalMask"), ("ReflectionMask", "_MochieReflectionStrengthGlobalMask"), ("SpecularMask", "_MochieSpecularStrengthGlobalMask")]);
        let mut coat = levels(features.coat, "_ClearCoatMaps", [("ClearCoatMask", "_ClearCoatGlobalMask"), ("Roughness", "_ClearCoatSmoothnessGlobalMask"), ("ReflectionMask", "_ClearCoatReflectionStrengthGlobalMask"), ("SpecularMask", "_ClearCoatSpecularStrengthGlobalMask")]);
        // The coat's are sampled under their map's own tiling.
        coat.iter_mut().flatten().filter_map(|cover| cover.slot.as_mut()).for_each(|slot| slot.st = PLAIN_ST);
        let distorts = features.distortion || features.distorted_normal;
        let parts = [
            of(features.glitter, "_GlitterMask", true),
            of(distorts, "_DistortionMask", false),
            of(features.parallax, "_ParallaxInternalMapMask", false),
            None,
        ];
        // Each flow map is sampled under a tiling of its own; one that names no texture reads black.
        let flow = |name: &str, channel: usize| {
            let slot = self.slot(m, name).map(|slot| Slot { st: PLAIN_ST, ..slot });
            distorts.then(|| Cover { read: if slot.is_some() { Read::Channel(channel) } else { Read::Inverted(channel) }, slot, global: None, inverted: false })
        };
        let flows = [flow("_DistortionFlowTexture", 0), flow("_DistortionFlowTexture", 1), flow("_DistortionFlowTexture1", 0), flow("_DistortionFlowTexture1", 1)];
        maps[Map::MatcapMasks as usize] = self.packed(matcaps);
        maps[Map::Masks as usize] = self.packed(masks);
        let [first, second] = rims;
        maps[Map::RimMasks as usize] = self.packed([first, second, dissolve, None]);
        maps[Map::PartMasks as usize] = self.packed(parts);
        maps[Map::Flow as usize] = self.packed(flows);
        maps[Map::Brdf as usize] = self.packed(brdf);
        maps[Map::Coat as usize] = self.packed(coat);
    }

    fn lil_masks(&mut self, m: &Properties, features: Features, maps: &mut [Option<usize>; MAPS]) {
        let mask = |t: &Self, on: bool, name: &str| on.then(|| t.mask(m, name, 0, false, "")).flatten();
        maps[Map::DecalMasks as usize] = self.packed([mask(self, features.decals & 1 != 0, "_Main2ndBlendMask"), mask(self, features.decals & 2 != 0, "_Main3rdBlendMask"), None, None]);
        maps[Map::MatcapMasks as usize] = self.packed([mask(self, features.matcaps & 1 != 0, "_MatCapBlendMask"), mask(self, features.matcaps & 2 != 0, "_MatCap2ndBlendMask"), None, None]);
        maps[Map::EmissionMasks as usize] = self.packed([mask(self, features.emissions != 0, "_EmissionBlendMask"), None, None, None]);
        maps[Map::Masks as usize] = self.packed([None, None, mask(self, features.alpha, "_AlphaMask"), mask(self, features.shadow, "_ShadowStrengthMask")]);
        maps[Map::Adjust as usize] = self.packed([(); 4].map(|_| mask(self, features.adjust, "_MainColorAdjustMask")));
    }

    /// A one-texel image of no colour and no alpha.
    fn clear(&mut self) -> usize {
        self.looks.images.push(MapImage { image: Image { width: 1, height: 1, rgba: vec![0; 4] }, srgb: true });
        self.looks.images.len() - 1
    }

    /// The outline pass's texture with its width's share in alpha, over the material's UV.
    fn outline(&mut self, m: &Properties, still: &mut Material) {
        let Some((width, color, tint)) = m.outline() else { return };
        let (texture, mask) = if m.liltoon() { ("_OutlineTex", "_OutlineWidthMask") } else { ("_OutlineTexture", "_OutlineMask") };
        let (texture, mask) = (self.slot(m, texture), self.slot(m, mask));
        let size = size(texture.iter().chain(&mask));
        let raw = |slot: Option<Slot>| slot.map(|slot| Slot { srgb: false, ..slot });
        let whole = m.poiyomi() && (m.record.shader_name.contains(".poiyomi/Toon/") || m.record.shader_name.contains(".poiyomi/Poiyomi 8.0/"));
        let channel = if m.poiyomi() { m.count("_OutlineMaskChannel", 0).min(3) as usize } else { 0 };
        let rgba = over(size, raw(texture).as_ref()).iter().zip(over(size, mask.as_ref())).flat_map(|(texel, mask)| {
            let share = if whole { mask[0].max(mask[1]).max(mask[2]) } else { mask[channel] };
            [texel[0], texel[1], texel[2], share].map(byte)
        }).collect();
        self.looks.images.push(MapImage { image: Image { width: size.0, height: size.1, rgba }, srgb: true });
        still.outline = Some(Outline { width: OutlineWidth::World, factor: width, width_image: None, layer: Some(self.looks.images.len() - 1), color, lighting_mix: 0.0, tint, stencil: m.stencil("_OutlineStencil") });
    }

    fn cube(&mut self, m: &Properties, name: &str) -> i32 {
        let Some(index) = m.cubemap(name) else { return -1 };
        if let Some(&at) = self.cubes.get(&index) {
            return at;
        }
        let at = match (self.sources.cube)(index) {
            Some(texture) => {
                self.looks.cubes.push(latitude_longitude(&texture));
                self.looks.cubes.len() as i32 - 1
            }
            None => {
                tracing::warn!("cubemap {index} does not decode; its materials draw as if they named none");
                -1
            }
        };
        self.cubes.insert(index, at);
        at
    }
}

/// The strength of `channel` alone.
fn only(channel: u32, strength: f32) -> [f32; 4] {
    std::array::from_fn(|at| if at as u32 == channel.min(3) { strength } else { 0.0 })
}

/// The size of the largest of `slots`, no more than `LAYER` across.
fn size<'s>(slots: impl Iterator<Item = &'s Slot>) -> (u32, u32) {
    let (width, height) = slots.fold((1, 1), |(width, height), slot| (width.max(slot.image.width), height.max(slot.image.height)));
    let scale = (LAYER as f32 / width.max(height) as f32).min(1.0);
    (((width as f32 * scale) as u32).max(1), ((height as f32 * scale) as u32).max(1))
}

fn byte(share: f32) -> u8 {
    (share.clamp(0.0, 1.0) * 255.0).round() as u8
}

pub fn heard(terms: &avatar_core::audio_link::poiyomi::Terms) -> Heard {
    use avatar_core::audio_link::poiyomi::{Band, CenterOut, Emission, Matcap, Term as Heeded};
    let term = |term: Option<&Heeded>| term.map_or_else(Term::default, |term| Term { range: term.range, band: term.band as u32, present: 1 });
    let matcaps = |part: fn(&Matcap) -> Option<&Heeded>| std::array::from_fn(|slot| term(terms.matcaps[slot].as_ref().and_then(part)));
    let emissions = |part: fn(&Emission) -> Option<&Heeded>| std::array::from_fn(|slot| term(terms.emissions[slot].as_ref().and_then(part)));
    Heard {
        bands: std::array::from_fn(|band| terms.texels[band] as u32),
        overrides: terms.overrides.unwrap_or_default(),
        volume: terms.texels[Band::Volume as usize] as u32,
        toggle: terms.anim_toggle,
        overridden: terms.overrides.is_some() as u32,
        pad: 0,
        add: emissions(|emission| emission.add.as_ref()),
        multiply: emissions(|emission| emission.multiply.as_ref()),
        centre_out: terms.emissions.each_ref().map(|emission| emission.as_ref().and_then(|emission| emission.center_out.as_ref()).map_or_else(CentreOut::default, |centre: &CenterOut| CentreOut { range: centre.range, size: centre.size, duration: centre.duration, band: centre.band as u32, present: 1, ends: [0; 2] })),
        matcap_alpha: matcaps(|matcap| matcap.alpha_add.as_ref()),
        matcap_emission: matcaps(|matcap| matcap.emission_add.as_ref()),
        matcap_intensity: matcaps(|matcap| matcap.intensity_add.as_ref()),
    }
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
/// with wrapping, each channel as the shader samples it.
fn over(size: (u32, u32), slot: Option<&Slot>) -> Vec<[f32; 4]> {
    let Some(slot) = slot else { return vec![[1.0; 4]; (size.0 * size.1) as usize] };
    let level: [f32; 256] = std::array::from_fn(|byte| if slot.srgb { srgb_to_linear(byte as f32 / 255.0) } else { byte as f32 / 255.0 });
    let texel = |at: usize| {
        let texel = &slot.image.rgba[at * 4..][..4];
        [level[texel[0] as usize], level[texel[1] as usize], level[texel[2] as usize], texel[3] as f32 / 255.0]
    };
    let (width, height) = (slot.image.width as i64, slot.image.height as i64);
    if slot.st == PLAIN_ST && (slot.image.width, slot.image.height) == size {
        return (0..(width * height) as usize).map(texel).collect();
    }
    let mut out = Vec::with_capacity((size.0 * size.1) as usize);
    for y in 0..size.1 {
        for x in 0..size.0 {
            // Unity's tiling and offset act on its V, which runs up from glTF's bottom.
            let u = (x as f32 + 0.5) / size.0 as f32 * slot.st[0] + slot.st[2];
            let v = 1.0 - ((1.0 - (y as f32 + 0.5) / size.1 as f32) * slot.st[1] + slot.st[3]);
            let (x, y) = (u * width as f32 - 0.5, v * height as f32 - 0.5);
            let (fx, fy) = (x - x.floor(), y - y.floor());
            let read = |dx: i64, dy: i64| texel(((y.floor() as i64 + dy).rem_euclid(height) * width + (x.floor() as i64 + dx).rem_euclid(width)) as usize);
            let (a, b, c, d) = (read(0, 0), read(1, 0), read(0, 1), read(1, 1));
            out.push([0, 1, 2, 3].map(|at| (a[at] + (b[at] - a[at]) * fx) * (1.0 - fy) + (c[at] + (d[at] - c[at]) * fx) * fy));
        }
    }
    out
}

/// `image` no wider or taller than `side`.
fn at_most(image: &Image, side: u32) -> Image {
    let scale = side as f32 / image.width.max(image.height) as f32;
    if scale >= 1.0 {
        return image.clone();
    }
    resized(image, ((image.width as f32 * scale) as u32).max(1), ((image.height as f32 * scale) as u32).max(1))
}

/// `image` at `width` by `height` texels, filtered over the area each texel covers.
fn resized(image: &Image, width: u32, height: u32) -> Image {
    let source: image::ImageBuffer<image::Rgba<u8>, &[u8]> = image::ImageBuffer::from_raw(image.width, image.height, &image.rgba[..]).expect("an image holds its pixels");
    Image { width, height, rgba: image::imageops::resize(&source, width, height, image::imageops::FilterType::Triangle).into_raw() }
}

/// A cubemap as `Looks::cubes` holds one: each of its `FALLBACK_LEVELS` levels a latitude-longitude image of the
/// cube's mip level of that number, or the sharpest whose faces the image's texels still sample without skipping any.
fn latitude_longitude(cube: &avatar_core::CubeTexture) -> Image {
    let count = if cube.mipmaps { (u32::BITS - cube.width.leading_zeros()) as usize } else { 1 };
    let side = |level: usize| (cube.width >> level).max(1) as usize;
    let starts: Vec<usize> = (0..count).scan(0, |at, level| {
        let start = *at;
        *at += side(level) * side(level) * 8;
        Some(start)
    }).collect();
    let sharpest = (0..count).find(|&level| side(level) <= 2 * (FALLBACK_WIDTH as usize / 4)).unwrap_or(count - 1);
    let (width, height) = (FALLBACK_WIDTH as usize, FALLBACK_LEVEL_HEIGHT as usize);
    let mut rgba = Vec::with_capacity(width * height * FALLBACK_LEVELS as usize * 4);
    for level in 0..FALLBACK_LEVELS as usize {
        let mip = level.max(sharpest).min(count - 1);
        let n = side(mip);
        let texel = |face: usize, x: usize, y: usize| {
            let at = starts[mip] + (y * n + x) * 8;
            let bytes = &cube.faces[face][at..at + 8];
            [0, 1, 2].map(|channel| half_to_f32(u16::from_le_bytes([bytes[channel * 2], bytes[channel * 2 + 1]])))
        };
        for y in 0..height {
            for x in 0..width {
                let theta = (y as f32 + 0.5) / height as f32 * std::f32::consts::PI;
                let phi = (0.5 - (x as f32 + 0.5) / width as f32) * std::f32::consts::TAU;
                // Unity's axes: glTF's with X negated.
                let unity = [theta.sin() * phi.cos(), theta.cos(), theta.sin() * phi.sin()];
                let (face, s, t) = cube_face(unity);
                let (fx, fy) = ((s * n as f32 - 0.5).clamp(0.0, n as f32 - 1.0), (t * n as f32 - 0.5).clamp(0.0, n as f32 - 1.0));
                let (x0, y0) = (fx.floor() as usize, fy.floor() as usize);
                let (x1, y1) = ((x0 + 1).min(n - 1), (y0 + 1).min(n - 1));
                let (ax, ay) = (fx - x0 as f32, fy - y0 as f32);
                let (a, b, c, d) = (texel(face, x0, y0), texel(face, x1, y0), texel(face, x0, y1), texel(face, x1, y1));
                let colour = [0, 1, 2].map(|at| (a[at] + (b[at] - a[at]) * ax) * (1.0 - ay) + (c[at] + (d[at] - c[at]) * ax) * ay);
                rgba.extend(rgbm(colour));
            }
        }
    }
    Image { width: FALLBACK_WIDTH, height: FALLBACK_LEVELS * FALLBACK_LEVEL_HEIGHT, rgba }
}

/// The cube face a direction in the cube's axes meets, in Unity's order (+X, -X, +Y, -Y, +Z, -Z), and where across and
/// down it, from 0 to 1, the first row nearest +Y on a side face.
fn cube_face([x, y, z]: [f32; 3]) -> (usize, f32, f32) {
    let (ax, ay, az) = (x.abs(), y.abs(), z.abs());
    let (face, sc, tc, major) = if ax >= ay && ax >= az {
        if x > 0.0 { (0, -z, -y, ax) } else { (1, z, -y, ax) }
    } else if ay >= az {
        if y > 0.0 { (2, x, z, ay) } else { (3, x, -z, ay) }
    } else if z > 0.0 {
        (4, x, -y, az)
    } else {
        (5, -x, -y, az)
    };
    (face, (sc / major + 1.0) * 0.5, (tc / major + 1.0) * 0.5)
}

/// Linear light as an RGBM texel: colour over its multiplier, the multiplier in alpha as a share of FALLBACK_RANGE.
fn rgbm(colour: [f32; 3]) -> [u8; 4] {
    let peak = colour.iter().fold(0.0f32, |peak, &channel| peak.max(channel)).min(FALLBACK_RANGE);
    let alpha = ((peak / FALLBACK_RANGE * 255.0).ceil() as u8).max(1);
    let scale = alpha as f32 / 255.0 * FALLBACK_RANGE;
    let [r, g, b] = colour.map(|channel| ((channel / scale).clamp(0.0, 1.0) * 255.0).round() as u8);
    [r, g, b, alpha]
}

fn half_to_f32(bits: u16) -> f32 {
    let sign = if bits & 0x8000 != 0 { -1.0 } else { 1.0 };
    let exponent = (bits >> 10) & 0x1f;
    let fraction = (bits & 0x3ff) as f32;
    sign * match exponent {
        0 => fraction * (-24f32).exp2(),
        31 => if fraction == 0.0 { f32::INFINITY } else { f32::NAN },
        _ => (1.0 + fraction / 1024.0) * (exponent as f32 - 15.0).exp2(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renderers_share_a_material_only_while_their_clips_hold_it_alike() {
        use avatar_core::model::{Binding, Curve, MaterialIndex};
        let mut avatar = avatar_core::read(&crate::vrm::tests::unity_fixture()).unwrap();
        let model = &mut avatar.model;
        let recoloured = |curve: &Curve| match &curve.binding {
            Binding::MaterialProperty { node, property } if property.starts_with("_Color.") => Some(node.0),
            _ => None,
        };
        let (clip, node) = model.clips.iter().enumerate().find_map(|(at, clip)| Some((at, clip.curves.iter().find_map(recoloured)?))).expect("the fixture's clips recolour a renderer");
        let body = model.renderers.iter().position(|renderer| renderer.node.0 == node).unwrap();
        let [skin, cloth] = model.renderers[body].materials[..] else { panic!("the body draws two materials") };
        assert_ne!(model.materials[skin.0 as usize].declared["_Color"], model.materials[cloth.0 as usize].declared["_Color"]);
        let mut others = (0..model.renderers.len()).filter(|&at| at != body);
        let [still, first, second, alike, cut] = std::array::from_fn(|_| others.next().unwrap());
        for (at, material) in [(still, skin), (first, skin), (second, skin), (alike, cloth), (cut, skin)] {
            model.renderers[at].materials = vec![material];
        }
        let curves: Vec<Vec<Curve>> = model.clips.iter().map(|clip| clip.curves.iter().filter(|curve| recoloured(curve) == Some(node)).cloned().collect()).collect();
        let onto = |curve: &Curve, at: usize, to: Option<&str>| {
            let Binding::MaterialProperty { property, .. } = &curve.binding else { unreachable!() };
            Curve { binding: Binding::MaterialProperty { node: model.renderers[at].node, property: to.unwrap_or(property).to_owned() }, curve: curve.curve.clone() }
        };
        let colour = curves[clip][0].clone();
        let mut added: Vec<(usize, Curve)> = curves.iter().enumerate().flat_map(|(at, curves)| curves.iter().map(move |curve| (at, curve))).map(|(at, curve)| (at, onto(curve, alike, None))).collect();
        for at in [first, second] {
            added.push((clip, onto(&colour, at, None)));
        }
        added.push((clip, onto(&colour, cut, Some("_Cutoff"))));
        for (clip, curve) in added {
            model.clips[clip].curves.push(curve);
        }
        let swap = model.clips.iter().position(|clip| !clip.slot_curves.is_empty()).expect("the fixture's clips swap a slot");
        for material in [skin, cloth] {
            let mut curve = model.clips[swap].slot_curves[0].clone();
            curve.renderer = model.renderers[first].node;
            curve.keys.iter_mut().for_each(|key| key.material = material);
            model.clips[swap].slot_curves.push(curve);
        }
        let before = avatar.model.materials.len();
        part_shared(&mut avatar);
        let of = |at: usize| avatar.model.renderers[at].materials[0];
        assert_eq!(of(first), of(second), "renderers whose clips move it alike share it");
        let [.., own, swapped] = &avatar.model.clips[swap].slot_curves[..] else { unreachable!() };
        let [own, swapped] = [own, swapped].map(|curve| curve.keys[0].material);
        assert_eq!(own, of(first), "a clip gives a renderer's slot the renderer's own copy");
        assert!(![cloth, of(alike)].contains(&swapped), "as it does of one the renderer draws only then");
        let parted = [avatar.model.renderers[body].materials[0], of(still), of(first), of(cut)];
        assert!((0..4).all(|a| (0..a).all(|b| parted[a] != parted[b])), "each held otherwise has its own: {parted:?}");
        assert_ne!(avatar.model.renderers[body].materials[1], of(alike), "the same curves over another authored colour hold another");
        assert_eq!(avatar.model.materials.len(), before + 5);
        for (own, shared) in parted.iter().map(|&own| (own, skin)).chain([(of(alike), cloth), (swapped, cloth)]) {
            let [MaterialIndex(own), MaterialIndex(shared)] = [own, shared];
            assert_eq!(avatar.model.materials[own as usize], avatar.model.materials[shared as usize]);
            assert_eq!(avatar.gltf["materials"][own as usize], avatar.gltf["materials"][shared as usize]);
        }
    }

    #[test]
    fn renderers_whose_clips_tile_a_shared_texture_apart_have_a_material_each() {
        use avatar_core::model::Binding;
        let mut avatar = avatar_core::read(&crate::vrm::tests::unity_fixture()).unwrap();
        let model = &mut avatar.model;
        let textured = model.materials.iter().position(|record| matches!(record.declared.get("_MainTex"), Some(MaterialProperty::Texture(_)))).unwrap() as u32;
        let (clip, mut curve) = model.clips.iter().enumerate().find_map(|(at, clip)| Some((at, clip.curves.first()?.clone()))).unwrap();
        for clip in &mut model.clips {
            clip.curves.retain(|curve| !matches!(curve.binding, Binding::MaterialProperty { .. }));
        }
        for renderer in &mut model.renderers[..2] {
            renderer.materials = vec![avatar_core::model::MaterialIndex(textured)];
        }
        curve.binding = Binding::MaterialProperty { node: model.renderers[0].node, property: "_MainTex_ST.x".into() };
        model.clips[clip].curves.push(curve);
        part_shared(&mut avatar);
        assert_ne!(avatar.model.renderers[0].materials, avatar.model.renderers[1].materials);
    }

    #[test]
    fn a_clip_sets_a_property_its_shader_declares_by_name_and_component() {
        use avatar_core::model::{MaterialProperty as Property, TextureProperty};
        let avatar = avatar_core::read(&crate::vrm::tests::unity_fixture()).unwrap();
        let mut record = avatar.model.materials[0].clone();
        let texture = TextureProperty { texture: None, cubemap: None, tiling: [1.0; 2], offset: [0.0; 2] };
        record.declared = [("_Level", Property::Float(0.5)), ("_Mode", Property::Int(1)), ("_Tint", Property::Color([1.0; 4])), ("_Map", Property::Texture(texture))].map(|(name, property)| (name.to_owned(), property)).into_iter().collect();
        record.properties = [("_Saved".to_owned(), Property::Float(0.5))].into_iter().collect();
        for (bound, value) in [("_Level", 0.75), ("_Mode", 2.75), ("_Tint.b", 0.25), ("_Map_ST.x", 2.0), ("_Map_ST.w", 0.5)] {
            assert!(set(&mut record, bound, value) && !set(&mut record, bound, value), "{bound} moves, and holds there");
        }
        assert_eq!(record.declared["_Level"], Property::Float(0.75));
        assert_eq!(record.declared["_Mode"], Property::Int(3));
        assert_eq!(record.declared["_Tint"], Property::Color([1.0, 1.0, 0.25, 1.0]));
        let Property::Texture(TextureProperty { tiling, offset, .. }) = record.declared["_Map"] else { panic!("a texture") };
        assert_eq!((tiling, offset), ([2.0, 1.0], [0.0, 0.5]));
        assert!(["_Saved", "_Level.x", "_Tint", "_Other"].into_iter().all(|bound| !set(&mut record, bound, 9.0)), "one the shader does not declare as named reaches nothing");
        record.live = Some(["_Mode", "_Map"].map(str::to_owned).into());
        assert!(["_Level", "_Tint.b", "_Map_ST.x"].into_iter().all(|bound| !set(&mut record, bound, 9.0)), "nor does one a locked shader holds as a constant, a tiling among them");
        assert!(set(&mut record, "_Mode", 9.0));
    }

    /// The fixture's Poiyomi record, holding `declared` alone.
    fn poiyomi(declared: &[(&str, MaterialProperty)]) -> Record {
        let mut record = avatar_core::read(&crate::vrm::tests::exporter_fixture()).unwrap().model.materials.into_iter().find(|record| record.shader == ShaderFamily::Poiyomi).unwrap();
        (record.properties, record.keywords) = Default::default();
        record.shader_name = ".poiyomi/Poiyomi Toon".into();
        record.declared = declared.iter().map(|(name, value)| ((*name).to_owned(), value.clone())).collect();
        record
    }

    fn read<T>(record: &Record, reads: impl FnOnce(&Properties) -> T) -> T {
        let renamed = record.renamed();
        reads(&Properties { record, renamed: &renamed, normal: NormalMap::of(record, &renamed), known: None })
    }

    #[test]
    fn post_processing_reads_its_scales_always_and_its_colour_where_it_is_enabled() {
        use MaterialProperty::{Color, Float, Vector};
        let mut declared = vec![
            ("_PPLightingMultiplier", Float(0.5)), ("_PPLightingAddition", Float(0.25)), ("_PPFinalColorMultiplier", Float(3.0)), ("_PPEmissionMultiplier", Float(4.0)),
            ("_PPHue", Float(0.1)), ("_ppHueSelectOrShift", Float(0.0)), ("_PPHueShiftColorSpace", Float(0.0)), ("_PPTint", Color([1.0, 0.0, 1.0, 1.0])), ("_PPRGB", Vector([0.5, 1.0, 2.0, 0.0])),
            ("_PPSaturation", Float(0.6)), ("_PPHDR", Float(0.7)), ("_PPContrast", Float(0.8)), ("_PPBrightness", Float(0.9)), ("_PPLightness", Float(0.95)), ("_PostProcess", Float(0.0)),
        ];
        let scales = Post { light_scale: 0.5, light_add: 0.25, color_scale: 3.0, ..Look::plain().post };
        let off = poiyomi(&declared);
        read(&off, |m| {
            assert_eq!((m.look().post, m.look().emission_scale), (scales, 4.0));
            assert!(!m.features().post, "a scale alone compiles no post-processing");
        });
        declared.last_mut().unwrap().1 = Float(1.0);
        read(&poiyomi(&declared), |m| {
            let hue = Hue { shift: 0.1, speed: 0.0, space: 0.0, select: 0.0 };
            assert_eq!(m.look().post, Post { hue, tint: [0.5, 0.0, 2.0, 1.0], saturation: 0.6, hdr: 0.7, contrast: 0.8, brightness: 0.9, lightness: 0.95, ..scales });
            assert!(m.features().post);
        });
        let mut locked = poiyomi(&[("_PostProcess", Float(1.0))]);
        locked.live = Some(Default::default());
        locked.properties = [("_PPTint".to_owned(), Color([0.5; 4]))].into_iter().collect();
        read(&locked, |m| assert_eq!(m.look().post.tint[0], 0.5, "a locked shader holds its tint unconverted"));
        read(&poiyomi(&[("_PostProcess", Float(1.0)), ("_PPHueShiftColorSpace", Float(0.0))]), |m| assert!(!m.features().post, "nor does one that changes nothing"));
        read(&poiyomi(&[("_PostProcess", Float(1.0)), ("_PPHue", Float(0.5))]), |m| assert_eq!(m.look().post.hue.space, 1.0, "Poiyomi 8 turns its hues in HSV"));
    }

    #[test]
    fn a_locked_shaders_constant_keeps_its_saved_colour_and_a_live_one_is_linear() {
        use MaterialProperty::{Color, Float};
        let glow = |live: &[&str], names: &[&str]| {
            let mut record = poiyomi(&[("_EnableEmission", Float(1.0)), ("_EmissionStrength", Float(1.0))]);
            record.declared.extend(names.iter().map(|name| ((*name).to_owned(), Color([0.5, 0.0, 0.0, 1.0]))));
            record.live = Some(live.iter().map(|name| (*name).to_owned()).collect());
            record
        };
        let red = |record: &Record| read(record, |m| m.color("_EmissionColor", [1.0; 4])[0]);
        let held = glow(&[], &["_EmissionColor"]);
        assert_eq!(red(&held), 0.5, "declared, but written into its code");
        let kept = glow(&["_EmissionColor"], &["_EmissionColor"]);
        assert_eq!(red(&kept), srgb_to_linear(0.5));
        let mirrored = glow(&["_EmissionColor_ab1"], &["_EmissionColor", "_EmissionColor_ab1"]);
        assert_eq!(red(&mirrored), srgb_to_linear(0.5), "read under the name the lock copied it to");
        for (mut record, bound, moves) in [(held, "_EmissionColor.r", false), (kept, "_EmissionColor.r", true), (mirrored.clone(), "_EmissionColor.r", false), (mirrored, "_EmissionColor_ab1.r", true)] {
            let before = red(&record);
            assert_eq!((set(&mut record, bound, 1.0), red(&record) != before), (moves, moves), "{bound}");
        }
    }

    #[test]
    fn a_rims_hue_shift_is_read_for_the_rim_it_names() {
        use MaterialProperty::Float;
        let record = poiyomi(&[("_EnableRimLighting", Float(1.0)), ("_EnableRim2Lighting", Float(1.0)), ("_LightingMode", Float(5.0)), ("_Rim2HueShiftEnabled", Float(1.0)), ("_Rim2HueShift", Float(0.25)), ("_Rim2HueShiftSpeed", Float(2.0)), ("_Rim2HueShiftColorSpace", Float(0.0)), ("_Rim2HueSelectOrShift", Float(0.0))]);
        read(&record, |m| {
            let [first, second] = m.look().rims;
            assert_eq!((first.hued, second.hued, second.hue), (0, 1, Hue { shift: 0.25, speed: 2.0, space: 0.0, select: 0.0 }));
        });
        read(&poiyomi(&[("_EnableRimLighting", Float(1.0)), ("_LightingMode", Float(5.0)), ("_RimHueShiftEnabled", Float(1.0))]), |m| assert_eq!(m.look().rims[0].hue.space, 1.0, "Poiyomi 8 turns every hue in HSV"));
    }

    fn named(texture: Option<u32>, tiling: [f32; 2]) -> MaterialProperty {
        MaterialProperty::Texture(avatar_core::model::TextureProperty { texture: texture.map(avatar_core::model::TextureIndex), cubemap: None, tiling, offset: [0.0; 2] })
    }

    #[test]
    fn an_emission_reads_its_scroll_its_glow_in_the_dark_and_its_fluorescence() {
        use MaterialProperty::{Float, Vector};
        let on = [("_EnableEmission", Float(1.0)), ("_EmissionStrength", Float(1.0)), ("_LightingMode", Float(5.0))];
        let with = |more: &[(&'static str, MaterialProperty)]| poiyomi(&[&on[..], more].concat());
        read(&with(&[]), |m| {
            let [first, ..] = m.look().emissions;
            assert_eq!((first.on, first.scrolls, first.fluorescence, first.dark, first.glows), (1, 0, 0.0, [0.0; 2], [1.0; 2]));
            assert!(!m.features().scroll && !m.features().light_emission);
        });
        let scrolling = [("_ScrollingEmission", Float(1.0)), ("_EmissiveScroll_Direction", Vector([1.0, -2.0, 3.0, 0.0])), ("_EmissiveScroll_Interval", Float(4.0)), ("_EmissiveScroll_Velocity", Float(6.0)), ("_EmissiveScroll_Width", Float(7.0)), ("_EmissionScrollingOffset", Float(8.0))];
        read(&with(&scrolling), |m| {
            let [first, ..] = m.look().emissions;
            assert_eq!((first.scrolls, first.scroll, first.scroll_width, first.scroll_offset), (1, [-0.25, -0.5, 0.75, 1.5], 7.0, 8.0));
            assert!(m.features().scroll);
        });
        for name in ["_EmissionScrollingUseCurve", "_EmissionScrollingVertexColor"] {
            read(&with(&[&scrolling[..], &[(name, Float(1.0))]].concat()), |m| assert_eq!(m.look().emissions[0].on, 0, "{name} is not drawn"));
            read(&with(&[(name, Float(1.0))]), |m| assert_eq!(m.look().emissions[0].on, 1, "{name} counts only where it scrolls"));
        }
        read(&with(&[("_EnableGITDEmission", Float(1.0)), ("_GITDEMinLight", Float(0.25)), ("_GITDEMaxLight", Float(0.75)), ("_GITDEMinEmissionMultiplier", Float(2.0)), ("_GITDEMaxEmissionMultiplier", Float(0.5)), ("_EmissionFluorescence", Float(0.4))]), |m| {
            let [first, ..] = m.look().emissions;
            assert_eq!((first.dark, first.glows, first.fluorescence), ([-0.5, 2.0], [2.0, 0.5], 0.4));
            assert!(m.features().light_emission);
        });
    }

    #[test]
    fn a_material_reads_the_light_map_its_lighting_steps() {
        use MaterialProperty::Float;
        let mode = |mode: f32, more: &[(&'static str, MaterialProperty)]| read(&poiyomi(&[&[("_LightingMode", Float(mode))], more].concat()), |m| m.features().lit_map);
        for (forced, map) in [(0.0, LitMap::Whole), (1.0, LitMap::Step)] {
            assert_eq!(mode(5.0, &[("_ForceFlatRampedLightmap", Float(forced))]), map);
        }
        assert_eq!(mode(5.0, &[]), LitMap::Angle, "Poiyomi 8.1 names no such setting");
        assert_eq!([0.0, 1.0, 4.0].map(|at| mode(at, &[])), [LitMap::Border; 3]);
        assert_eq!(mode(6.0, &[]), LitMap::Angle);
    }

    #[test]
    fn a_mask_of_colours_with_no_texture_shows_the_last_of_its_normal_maps() {
        use MaterialProperty::{Float, Vector};
        let on = [("_RGBMaskEnabled", Float(1.0)), ("_RgbNormalsEnabled", Float(1.0)), ("_BumpMap", named(Some(0), [1.0; 2])), ("_BumpScale", Float(0.5)), ("_RgbNormalR", named(Some(1), [2.0; 2])), ("_RgbNormalRScale", Float(0.75)), ("_RgbNormalRPan", Vector([0.0, 10.0, 0.0, 0.0]))];
        read(&poiyomi(&on), |m| {
            let look = m.look();
            assert_eq!((m.normal.map, look.normal_scale, look.normal_st, look.normal_pan), ("_RgbNormalR", 0.75, [2.0, 2.0, 0.0, 0.0], [0.0, 10.0]));
        });
        let blue = [("_RgbNormalB", named(Some(2), [1.0; 2])), ("_RgbNormalBScale", Float(1.0))];
        read(&poiyomi(&[&on[..], &blue].concat()), |m| assert_eq!(m.normal.map, "_RgbNormalB"));
        for (uv, distorts) in [("_BumpMapUV", false), ("_RgbNormalRUV", true)] {
            read(&poiyomi(&[&on[..], &[("_EnableDistortion", Float(1.0)), (uv, Float(7.0))]].concat()), |m| assert_eq!(m.distorted(), [false, distorts], "{uv}"));
        }
        for (more, why) in [(("_RGBMask", named(Some(3), [1.0; 2])), "under a mask of its own"), (("_RgbNormalsEnabled", Float(0.0)), "its normals off"), (("_RgbNormalRScale", Float(0.0)), "of no scale"), (("_RgbNormalRedBlendMode", Float(1.0)), "blended over it")] {
            read(&poiyomi(&[&on[..], &[more]].concat()), |m| assert_eq!(m.normal.map, "_BumpMap", "{why}"));
        }
        for (own, map) in [(0.0, "_BumpMap"), (1.0, "_RgbNormalR")] {
            read(&poiyomi(&[&on[..], &[("_RGBARedEnable", Float(own))]].concat()), |m| assert_eq!(m.normal.map, map, "a release that switches each colour alone"));
        }
        let (rested, moved) = (poiyomi(&on), poiyomi(&[&on[..], &[("_RgbNormalRScale", Float(0.0))]].concat()));
        let renamed = rested.renamed();
        let moved = Properties { record: &moved, renamed: &renamed, normal: NormalMap::of(&rested, &renamed), known: None }.look();
        assert_eq!((moved.normal_scale, moved.normal_st), (0.0, [2.0, 2.0, 0.0, 0.0]), "a clip leaves it the map it rests with, whose texture is loaded");
    }

    #[test]
    fn the_smaller_parts_of_a_poiyomi_material_are_read_where_they_are_on() {
        use MaterialProperty::{Float, Vector};
        let read_with = |more: &[(&'static str, MaterialProperty)]| {
            let record = poiyomi(&[&[("_LightingMode", Float(5.0))], more].concat());
            read(&record, |m| (m.look(), m.features()))
        };
        let features = read_with(&[]).1;
        assert!(!(features.glitter || features.anisotropy || features.parallax || features.distortion || features.subsurface));

        let glitter = [("_GlitterEnable", Float(1.0)), ("_GlitterSize", Float(0.2)), ("_GlitterFrequency", Float(50.0)), ("_GlitterMinMaxSize", Vector([0.1, 0.4, 0.0, 0.0])), ("_GlitterUVPanning", Vector([1.0, 2.0, 0.0, 0.0]))];
        let (look, features) = read_with(&glitter);
        assert_eq!((features.glitter, look.glitter.sizes, look.glitter.frequency, look.glitter.pan, look.glitter.sineless), (true, [0.2; 2], 50.0, [1.0, 2.0], 0));
        let (look, _) = read_with(&[&glitter[..], &[("_GlitterRandomSize", Float(1.0)), ("_UzumoreEnabled", Float(0.0))]].concat());
        assert_eq!((look.glitter.sizes, look.glitter.sineless), ([0.1, 0.4], 1), "sizes at random, scattered as 9.2.80 does");
        assert!(!read_with(&[&glitter[..], &[("_GlitterMode", Float(1.0))]].concat()).1.glitter, "another mode is not drawn");
        let bumped = [&glitter[..], &[("_BumpMap", named(Some(0), [1.0; 2]))]].concat();
        assert!(!read_with(&bumped).1.normal, "nothing turns with the normal");
        for name in ["_GlitterUseNormals", "_GlitterHideInShadow"] {
            assert!(read_with(&[&bumped[..], &[(name, Float(1.0))]].concat()).1.normal, "{name}");
        }

        let (look, features) = read_with(&[("_EnableAniso", Float(1.0)), ("_Aniso1Power", Float(0.3)), ("_Aniso1SwitchDirection", Float(1.0)), ("_AnisoAdd", Float(0.6))]);
        assert_eq!((features.anisotropy, look.anisotropy.strands[1].power, look.anisotropy.strands[1].along, look.anisotropy.add), (true, 0.3, 1.0, 0.6));
        assert!(!read_with(&[("_EnableAniso", Float(1.0)), ("_AnisoReplace", Float(1.0))]).1.anisotropy);

        let parallax = [("_PoiInternalParallax", Float(1.0)), ("_ParallaxInternalMap", named(Some(0), [3.0; 2])), ("_ParallaxInternalIterations", Float(5.0)), ("_ParallaxInternalMapPan", Vector([0.1, 0.2, 0.0, 0.0])), ("_ParallaxInternalMinDepth", Float(0.3)), ("_ParallaxInternalMaxDepth", Float(0.4))];
        let (look, features) = read_with(&parallax);
        assert_eq!((features.parallax, look.parallax.st, look.parallax.layers, look.parallax.pan, look.parallax.depths, look.parallax.added), (true, [3.0, 3.0, 0.0, 0.0], 5, [0.1, 0.2], [0.3, 0.4], 1));
        assert!(!read_with(&[&parallax[..], &[("_ParallaxInternalHeightmapMode", Float(1.0))]].concat()).1.parallax);

        let distortion = [("_EnableDistortion", Float(1.0)), ("_DistortionStrength", Float(0.1)), ("_DistortionStrength1", Float(0.2)), ("_DistortionFlowTexturePan", Vector([5.0, 6.0, 0.0, 0.0]))];
        assert!(!read_with(&distortion).1.distortion, "nothing is read under it");
        let (look, features) = read_with(&[&distortion[..], &[("_MainTexUV", Float(7.0))]].concat());
        assert_eq!((features.distortion, features.distorted_normal, look.distortion.strengths, look.distortion.pan), (true, false, [0.1, 0.2], [5.0, 6.0]));
        assert!(read_with(&[&distortion[..], &[("_BumpMapUV", Float(7.0))]].concat()).1.distorted_normal);

        let (look, features) = read_with(&[("_SubsurfaceScattering", Float(1.0)), ("_SSSStrength", Float(0.5)), ("_SSSThicknessMod", Float(0.25)), ("_SSSSpread", Float(4.0))]);
        assert_eq!((features.subsurface, look.subsurface.strength, look.subsurface.spread), (true, 0.375, 4.0));
    }

    #[test]
    fn a_matcap_and_a_rim_read_their_light_and_shadow() {
        use MaterialProperty::{Float, Vector};
        let matcap = [("_LightingMode", Float(5.0)), ("_MatcapEnable", Float(1.0)), ("_MatcapLightColorMix", Float(0.3)), ("_Matcap0CustomNormal", Float(1.0))];
        read(&poiyomi(&matcap), |m| {
            let [first, ..] = m.look().matcaps;
            assert_eq!((first.lit, first.own_normal), (0.3, 0), "naming no map, it keeps the surface's normal");
        });
        read(&poiyomi(&[&matcap[..], &[("_Matcap0NormalMap", named(Some(0), [2.0; 2])), ("_Matcap0NormalMapScale", Float(0.6)), ("_Matcap0NormalMapPan", Vector([1.0, 2.0, 0.0, 0.0]))]].concat()), |m| {
            let [first, ..] = m.look().matcaps;
            assert_eq!((first.own_normal, first.normal_scale, first.normal_st, first.normal_pan, m.features().matcap_normals), (1, 0.6, [2.0, 2.0, 0.0, 0.0], [1.0, 2.0], 1));
        });
        let rim = [("_LightingMode", Float(5.0)), ("_EnableRimLighting", Float(1.0)), ("_RimShadowMaskStrength", Float(0.4)), ("_RimShadowWidth", Float(0.2)), ("_RimShadowAlpha", Vector([0.1, 0.9, 0.0, 1.0]))];
        let shadow = |more: &[(&'static str, MaterialProperty)]| read(&poiyomi(&[&rim[..], more].concat()), |m| { let [first, _] = m.look().rims; (first.shadow, first.shadow_width, first.shadow_step, first.shadow_stepped, first.shadow_inverted) });
        assert_eq!(shadow(&[]), (0.0, 0.0, [0.1, 0.9], 0, 0));
        assert_eq!(shadow(&[("_RimShadowToggle", Float(1.0))]), (0.4, 0.2, [0.1, 0.9], 0, 0));
        assert_eq!(shadow(&[("_RimShadowToggle", Float(1.0)), ("_RimShadowMaskRampType", Float(1.0)), ("_RimShadowMaskInvert", Float(1.0))]), (0.4, 0.2, [0.1, 0.9], 1, 1));
    }

    #[test]
    fn a_poiyomi_outline_is_read_where_its_toggle_is_on_whatever_the_shader_is_called() {
        use MaterialProperty::{Float, Vector};
        let on = [("_EnableOutlines", Float(1.0)), ("_LineWidth", Float(0.05)), ("_OutlineTintMix", Float(1.0))];
        read(&poiyomi(&on), |m| assert_eq!(m.outline(), Some((0.05 / 100.0, [1.0; 3], 1.0))));
        read(&poiyomi(&[("_EnableOutlines", Float(0.0)), ("_LineWidth", Float(0.05))]), |m| assert_eq!(m.outline().unwrap().0, 0.0));
        read(&poiyomi(&[("_LineWidth", Float(0.05))]), |m| assert_eq!(m.outline(), None, "a shader with neither the toggle nor the name holds no pass"));
        read(&poiyomi(&[on[0].clone(), on[1].clone(), ("_OutlineExpansionMode", Float(4.0))]), |m| assert_eq!(m.outline().unwrap().0, 0.0, "a drop shadow is no outline"));
        let mut saved = poiyomi(&[]);
        saved.version = None;
        saved.properties = on.iter().map(|(name, value)| ((*name).to_owned(), value.clone())).collect();
        for (name, holds) in [(".poiyomi/Poiyomi Toon", false), ("Hidden/Locked/.poiyomi/Poiyomi Toon/8a", true), ("Hidden/Locked/.poiyomi/Old Versions/9.1/Poiyomi Toon/8a", true), ("Hidden/Locked/.poiyomi/Old Versions/8.1/Poiyomi Toon/8a", false), ("Hidden/Locked/.poiyomi/Poiyomi 8.0/Poiyomi Toon/8a", false), ("Hidden/Locked/.poiyomi/Old Versions/8.1/Poiyomi Toon Outline/8a", true)] {
            saved.shader_name = name.into();
            read(&saved, |m| assert_eq!(m.outline().is_some(), holds, "{name} by what its material saved"));
        }
        for (version, holds) in [("6.1", false), ("8.1.167", false), ("9.0.57", true), ("10.0.0", true)] {
            (saved.shader_name, saved.version) = ("Hidden/Locked/.poiyomi/Toon/Opaque/8a".into(), Some(version.into()));
            read(&saved, |m| assert_eq!(m.outline().is_some(), holds, "{version}"));
        }
        let toned = [("_OutlineHueShift", Float(1.0)), ("_OutlineHue", Float(0.1)), ("_OutlineHueOffsetSpeed", Float(0.2)), ("_OutlineSaturation", Float(0.3)), ("_OutlineValue", Float(0.4)), ("_OutlineGamma", Float(0.5)), ("_OutlineFixedSize", Float(1.0)), ("_OutlineFixWidth", Float(0.6)), ("_OutlinesMaxDistance", Float(0.7))];
        let hull = Hull { toned: 1, shift: 0.1, speed: 0.2, saturation: 0.3, value: 0.4, gamma: 0.5, fixed: 0.6, reach: 0.7 };
        read(&poiyomi(&toned), |m| assert_eq!(m.look().hull, hull));
        read(&poiyomi(&[("_OutlineHueShift", Float(1.0)), ("_OutlineTexHSVG", Vector([0.1, 0.3, 0.4, 0.5]))]), |m| assert_eq!(m.look().hull, Hull { speed: 0.0, fixed: 0.0, reach: 1.0, ..hull }, "Poiyomi 9.0 names one vector"));
        read(&poiyomi(&[("_OutlineHueShift", Float(1.0)), ("_OutlineHueOffset", Float(0.1))]), |m| assert_eq!(m.look().hull.shift, 0.1, "Poiyomi 8.0 its hue alone"));
    }

    #[test]
    fn a_style_a_clip_moves_draws_as_its_record_then_reads_under_every_name() {
        use MaterialProperty::{Color, Float};
        let texture = MaterialProperty::Texture(avatar_core::model::TextureProperty { texture: None, cubemap: None, tiling: [1.0; 2], offset: [0.0; 2] });
        let record = poiyomi(&[("_LightingMode", Float(5.0)), ("_MainColorAdjustToggle", Float(1.0)), ("_MainBrightness_ab1", Float(0.5)), ("_Color", Color([1.0; 4])), ("_MainTex", texture)]);
        assert_eq!(record.renamed()["_MainBrightness"], "_MainBrightness_ab1");
        let still = Material { outline: None, ..crate::vrm::Model::worn(&crate::vrm::tests::exporter_fixture()).unwrap().0.materials[0].clone() };
        let mut style = Style { renamed: record.renamed(), record, normal: NormalMap::BUMP, known: Known::default(), still };
        let mut before = style.material();
        for bound in ["_MainBrightness_ab1", "_Color.r", "_MainTex_ST.x"] {
            assert!(style.set(bound, 0.25));
            let drawn = style.material();
            let fresh = Style { known: Known::default(), ..style.clone() }.material();
            assert!(*drawn.look == *fresh.look && drawn.base == fresh.base, "{bound}");
            assert!(*drawn.look != *before.look || drawn.base != before.base, "{bound} moves what is drawn");
            before = drawn;
        }
        let toggles = ["_EnableEmission", "_EnableEmission2", "_MatcapEnable", "_Matcap2Enable", "_EnableRimLighting", "_GlitterEnable", "_EnableAniso", "_SubsurfaceScattering", "_PostProcess", "_OutlineHueShift", "_DecalEnabled", "_DecalEnabled1", "_EnableAudioLink", "_EmissionAL0Enabled", "_Matcap0ALEnabled", "_EnableDistortion", "_CubeMapEnabled"];
        let numbers = ["_EmissionStrength", "_EmissionStrength2", "_MatcapIntensity", "_Matcap2Intensity", "_RimLightingInvert", "_GlitterSize", "_Aniso0Power", "_SSSStrength", "_PPSaturation", "_OutlineHue", "_DecalRotation", "_DecalRotation1", "_AudioLinkAnimToggle", "_DistortionStrength", "_ShadowStrength", "_CubeMapIntensity", "_LightingCap"];
        let declared: Vec<(&str, MaterialProperty)> = [("_LightingMode", Float(5.0)), ("_MainTexUV", Float(7.0))].into_iter().chain(toggles.map(|name| (name, Float(1.0)))).chain(numbers.map(|name| (name, Float(0.5)))).collect();
        let record = poiyomi(&declared);
        let mut style = Style { renamed: record.renamed(), record, ..style };
        style.known = Known::default();
        style.material();
        for bound in numbers.into_iter().chain(toggles).chain(toggles).chain(numbers) {
            let held = style.record.declared[bound] == Float(0.0);
            assert!(style.set(bound, held as u32 as f32));
            let fresh = Style { known: Known::default(), ..style.clone() }.material();
            assert!(*style.material().look == *fresh.look, "{bound}");
        }
    }

    #[test]
    fn a_shader_no_family_names_that_keeps_poiyomis_properties_draws_as_poiyomi() {
        use MaterialProperty::Float;
        let mut record = poiyomi(&[("_LightingMode", Float(5.0)), ("_MainColorAdjustToggle", Float(1.0)), ("_MainBrightness", Float(0.5))]);
        record.shader = ShaderFamily::Unknown;
        assert_eq!(family(&record), ShaderFamily::Poiyomi);
        let mode = record.declared.remove_entry("_LightingMode").unwrap();
        record.properties.extend([mode]);
        assert_eq!(family(&record), ShaderFamily::Unknown, "one that only saved them does not");
        record.shader = ShaderFamily::VrchatMobile;
        record.declared.insert("_LightingMode".into(), Float(5.0));
        assert_eq!(family(&record), ShaderFamily::VrchatMobile, "nor one of another family, which keeps what its last shader saved");
    }

    #[test]
    fn a_global_mask_covers_at_its_own_size_where_a_slot_has_no_mask_of_its_own() {
        let mask = |texture: u32| MaterialProperty::Texture(avatar_core::model::TextureProperty { texture: Some(avatar_core::model::TextureIndex(texture)), cubemap: None, tiling: [1.0; 2], offset: [0.0; 2] });
        let mut record = avatar_core::read(&crate::vrm::tests::exporter_fixture()).unwrap().model.materials.into_iter().find(|record| record.shader == ShaderFamily::Poiyomi).unwrap();
        record.properties = [("_GlobalMaskTexturesEnable", MaterialProperty::Float(1.0)), ("_GlobalMaskTexture0", mask(0)), ("_EmissionMask0GlobalMask", MaterialProperty::Float(2.0)), ("_EmissionMask1", mask(1)), ("_EmissionMask1GlobalMask", MaterialProperty::Float(1.0))].map(|(name, property)| (name.to_owned(), property)).into_iter().collect();
        let image = |texture: u32| Some(if texture == 0 { Image { width: 2, height: 1, rgba: vec![255, 0, 9, 9, 0, 255, 9, 9] } } else { Image { width: 1, height: 1, rgba: vec![128, 0, 0, 0] } });
        let sources = Sources { image: &image, srgb: &|_| None, cube: &|_| None };
        let mut textures = Textures { sources: &sources, decoded: RefCell::default(), looks: Looks::default(), known: HashMap::new(), matcaps: HashMap::new(), cubes: HashMap::new() };
        let mut maps = [None; MAPS];
        textures.poiyomi_masks(&Properties { record: &record, renamed: &record.renamed(), normal: NormalMap::BUMP, known: None }, Features { emissions: 0b11, ..Features::default() }, &mut maps);
        let packed = &textures.looks.images[maps[Map::EmissionMasks as usize].unwrap()].image;
        assert_eq!((packed.width, packed.height, &packed.rgba[..]), (2, 1, &[0, 128, 255, 255, 255, 0, 255, 255][..]), "the first emission under the mask's green, the second its own mask times the red");
    }

    #[test]
    fn a_distortions_two_flows_are_packed_in_one_map() {
        let record = poiyomi(&[("_DistortionFlowTexture", named(Some(0), [1.0; 2])), ("_DistortionFlowTexture1", named(Some(1), [1.0; 2]))]);
        let image = |texture: u32| Some(Image { width: 1, height: 1, rgba: if texture == 0 { vec![10, 20, 0, 0] } else { vec![30, 40, 0, 0] } });
        let sources = Sources { image: &image, srgb: &|_| None, cube: &|_| None };
        let mut textures = Textures { sources: &sources, decoded: RefCell::default(), looks: Looks::default(), known: HashMap::new(), matcaps: HashMap::new(), cubes: HashMap::new() };
        let mut maps = [None; MAPS];
        textures.poiyomi_masks(&Properties { record: &record, renamed: &record.renamed(), normal: NormalMap::BUMP, known: None }, Features { distorted_normal: true, ..Features::default() }, &mut maps);
        assert_eq!(textures.looks.images[maps[Map::Flow as usize].unwrap()].image.rgba, [10, 20, 30, 40]);
    }

    #[test]
    fn a_cube_lies_over_its_latitude_longitude_image_as_its_faces_lie_in_unitys_axes() {
        let halves = |red: f32, green: f32| [red, green, 0.0, 1.0].map(|value: f32| match value {
            0.0 => 0u16,
            _ => ((value.log2() as i32 + 15) as u16) << 10,
        });
        let face = |red: f32, greens: [f32; 2]| greens.iter().flat_map(|&green| std::iter::repeat_n(halves(red, green), 2)).flat_map(|texel| texel.into_iter().flat_map(u16::to_le_bytes)).collect::<Vec<u8>>();
        let reds = [0.25, 0.5, 1.0, 2.0, 4.0, 8.0];
        let faces: [Vec<u8>; 6] = std::array::from_fn(|at| face(reds[at], if at == 4 { [1.0, 0.0] } else { [0.0, 0.0] }));
        let image = latitude_longitude(&avatar_core::CubeTexture { width: 2, mipmaps: false, faces });
        let at = |x: u32, y: u32| {
            let texel = &image.rgba[((y * FALLBACK_WIDTH + x) * 4) as usize..][..4];
            let range = texel[3] as f32 / 255.0 * FALLBACK_RANGE;
            [texel[0] as f32 / 255.0 * range, texel[1] as f32 / 255.0 * range]
        };
        let close = |[red, green]: [f32; 2], expected: [f32; 2], why: &str| assert!((red - expected[0]).abs() <= 0.02 * expected[0].max(0.1) && (green - expected[1]).abs() <= 0.02, "{why}: {red} {green}, expected {expected:?}");
        close(at(0, 64), [0.5, 0.0], "glTF +X is Unity's -X face");
        close(at(128, 64), [0.25, 0.0], "glTF -X is Unity's +X face");
        close(at(63, 0), [1.0, 0.0], "straight up is +Y");
        close(at(63, 127), [2.0, 0.0], "straight down is -Y");
        close(at(63, 42), [4.0, 1.0], "above the horizon toward +Z is the +Z face's first row");
        close(at(63, 85), [4.0, 0.0], "below it, its last");
        close(at(192, 64), [8.0, 0.0], "-Z is the last face");
        let level = (FALLBACK_LEVEL_HEIGHT * FALLBACK_WIDTH * 4) as usize;
        assert_eq!(image.rgba[..level], image.rgba[6 * level..], "a cube of one level draws it at every blur level");
    }
}
