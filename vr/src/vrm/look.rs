//! What a material's record draws, as the avatar shader reads it, whose declarations are written from the same source.

/// A type both sides lay out alike in a storage buffer.
trait Shared {
    const ALIGN: usize;
    fn wgsl() -> String;
}

macro_rules! scalars {
    ($($ty:ty: $align:literal $name:literal),*) => {$(
        impl Shared for $ty {
            const ALIGN: usize = $align;
            fn wgsl() -> String { $name.to_owned() }
        }
    )*};
}
scalars!(f32: 4 "f32", u32: 4 "u32", i32: 4 "i32", [f32; 2]: 8 "vec2<f32>", [f32; 3]: 16 "vec3<f32>", [f32; 4]: 16 "vec4<f32>", [u32; 2]: 8 "vec2<u32>", [u32; 4]: 16 "vec4<u32>");

macro_rules! shared {
    ($($(#[$about:meta])* struct $name:ident { $($(#[$note:meta])* $field:ident: $ty:ty,)* })*) => {
        $(
            $(#[$about])*
            #[repr(C)]
            #[derive(Clone, Copy, Debug, Default, PartialEq)]
            pub struct $name { $($(#[$note])* pub $field: $ty,)* }

            const _: () = {
                assert!(std::mem::size_of::<$name>() % 16 == 0, stringify!($name));
                $(assert!(std::mem::offset_of!($name, $field) % <$ty as Shared>::ALIGN == 0, stringify!($field));)*
            };

            impl Shared for $name {
                const ALIGN: usize = 16;
                fn wgsl() -> String { stringify!($name).to_owned() }
            }
            impl Shared for [$name; 2] {
                const ALIGN: usize = 16;
                fn wgsl() -> String { format!("array<{}, 2>", stringify!($name)) }
            }
            impl Shared for [$name; 4] {
                const ALIGN: usize = 16;
                fn wgsl() -> String { format!("array<{}, 4>", stringify!($name)) }
            }
        )*

        fn structs() -> String {
            [$(format!("struct {} {{\n{}}}\n", stringify!($name), [$(format!("    {}: {},\n", stringify!($field), <$ty as Shared>::wgsl())),*].concat())),*].concat()
        }
    };
}

shared! {
    struct MaterialData {
        base: [f32; 4],
        shade: [f32; 3],
        blend: f32,
        toon_from: f32,
        toon_by: f32,
        cutoff: f32,
        equalization: f32,
        outline_color: [f32; 3],
        outline_lighting_mix: f32,
        outline_width: f32,
        outline_screen: f32,
        outline_layered: f32,
        outline_tint: f32,
        alpha_add: f32,
        pad: f32,
        ends: [f32; 2],
    }

    /// Turns a colour's hue by `shift` and by `speed` turns every twenty seconds, in OKLab, HSV or about the grey axis
    /// (`space` 0, 1, 2); `select` 0 sets the hue instead, but not about the grey axis.
    struct Hue {
        shift: f32,
        speed: f32,
        space: f32,
        select: f32,
    }

    /// What Poiyomi does to a surface's light, and then to its lit colour, its glow apart.
    struct Post {
        light_scale: f32,
        light_add: f32,
        color_scale: f32,
        hdr: f32,
        hue: Hue,
        tint: [f32; 4],
        saturation: f32,
        contrast: f32,
        brightness: f32,
        lightness: f32,
    }

    /// How a Poiyomi outline's colour is toned and how its width follows the viewer.
    struct Hull {
        toned: u32,
        shift: f32,
        speed: f32,
        saturation: f32,
        value: f32,
        gamma: f32,
        /// The share of its width scaled by the viewer's distance in metres, and the distance past which it grows no wider.
        fixed: f32,
        reach: f32,
    }

    /// A layer over the albedo: a Poiyomi decal, a lilToon 2nd or 3rd main texture or a Toon Standard detail map.
    struct Decal {
        color: [f32; 4],
        /// Tiling and offset of its texture within it.
        st: [f32; 4],
        /// Its low corner and its extent in the material's Unity UV.
        place: [f32; 4],
        centre: [f32; 2],
        angle: f32,
        spin: f32,
        hue: Hue,
        on: u32,
        hued: u32,
        /// `ColorBlend`.
        blend: u32,
        /// Whether it draws outside its bounds.
        tiled: u32,
        /// Whether its mask alone covers, whatever its texture's alpha.
        opaque: u32,
        /// 1 on front faces alone, 2 on back faces alone.
        faces: u32,
        symmetry: u32,
        /// Poiyomi's alpha override: how it sets the material's alpha, and where.
        cuts: u32,
        cut_bounds: u32,
        alpha: f32,
        intensity: f32,
        emission: f32,
    }

    struct Matcap {
        color: [f32; 4],
        hue: Hue,
        /// Its layer of the matcaps, -1 for white.
        texture: i32,
        /// Whether the reflected view maps it, not the normal.
        reflection: u32,
        on: u32,
        hued: u32,
        border: f32,
        intensity: f32,
        base_mix: f32,
        light_mask: f32,
        replace: f32,
        multiply: f32,
        add: f32,
        screen: f32,
        mixed: f32,
        light_add: f32,
        emission: f32,
        circled: u32,
        circle_border: f32,
        circle_blur: f32,
        /// Which of `Look::themes`, counted from one, its colour is; 0 for its own.
        theme: u32,
        /// How far it turns from the mesh's normal to the normal map's.
        normal: f32,
        rotation: f32,
        lod: f32,
        alpha_override: f32,
        /// Whether a normal map of its own turns it, over the mesh's normal, or the normal map's where `normal` is 1.
        own_normal: u32,
        normal_st: [f32; 4],
        normal_pan: [f32; 2],
        normal_scale: f32,
        /// How far the light's colour tints it.
        lit: f32,
    }

    /// Poiyomi's rim light, or Toon Standard's: `color` below the smooth step from `low` to `high` of how far the
    /// surface faces the view, raised to `power`.
    struct Rim {
        color: [f32; 4],
        st: [f32; 4],
        low: f32,
        high: f32,
        power: f32,
        inverted: u32,
        /// `ColorBlend`.
        blend: u32,
        strength: f32,
        base_mix: f32,
        brightness: f32,
        emission: f32,
        normal: f32,
        on: u32,
        /// Whether it takes the scene's light.
        environmental: u32,
        /// Poiyomi 6 and 7's: `strength` leans the albedo toward its colour and `brightness` brightens it.
        legacy: u32,
        hued: u32,
        /// Whether the half-Lambert term stepped from the first of `shadow_step` to the second holds it back in shadow, not
        /// the lit map, and how far either does.
        shadow_stepped: u32,
        shadow: f32,
        hue: Hue,
        shadow_step: [f32; 2],
        /// How far the shadow narrows it.
        shadow_width: f32,
        /// Whether it is held back in light instead.
        shadow_inverted: u32,
    }

    struct Emission {
        /// Its colour and its strength.
        color: [f32; 4],
        st: [f32; 4],
        /// Its blink's least and greatest strength, speed and offset.
        blink: [f32; 4],
        hue: Hue,
        /// Its map's pan, in UV every twenty seconds.
        pan: [f32; 2],
        base_mix: f32,
        /// How far it takes the lit colour's place.
        replace: f32,
        centre_out: u32,
        centre_out_speed: f32,
        hued: u32,
        on: u32,
        theme: u32,
        /// Whether its map's alpha is ignored.
        opaque: u32,
        /// How far it glows by the light it lacks.
        fluorescence: f32,
        scrolls: u32,
        /// The bands that scroll over it: what the model's position is measured along, in bands, and how many pass a second.
        scroll: [f32; 4],
        scroll_offset: f32,
        scroll_width: f32,
        /// Its share in light of the luminance zero, and what each more of it adds, before the clamp.
        dark: [f32; 2],
        /// Its strength where that share is none, and where it is whole.
        glows: [f32; 2],
        ends: [u32; 2],
    }

    /// Poiyomi's glitter: grains scattered one to a cell, each a mirror turned at random.
    struct Glitter {
        color: [f32; 4],
        color_st: [f32; 4],
        pan: [f32; 2],
        /// A grain's least and greatest size where they differ.
        sizes: [f32; 2],
        saturations: [f32; 2],
        values: [f32; 2],
        frequency: f32,
        layers: u32,
        /// How far a grain turns, in degrees, and how fast.
        turn: f32,
        speed: f32,
        bias: f32,
        contrast: f32,
        least: f32,
        brightness: f32,
        base_mix: f32,
        light_mask: f32,
        normal: f32,
        /// Whether each grain has a colour of its own.
        colored: u32,
        /// Whether its grains lie where Poiyomi 9.2.80 and later scatter them.
        sineless: u32,
        theme: u32,
        ends: [u32; 2],
    }

    /// One of Poiyomi's two anisotropic highlights.
    struct Strand {
        color: [f32; 4],
        offset: f32,
        power: f32,
        strength: f32,
        /// How far it runs along the tangent, not the binormal.
        along: f32,
    }

    struct Anisotropy {
        strands: [Strand; 2],
        add: f32,
        base_mix: f32,
        light_mix: f32,
        light_mask: f32,
    }

    /// Poiyomi's parallax below the surface: layers of one height map, `near` and `far` the first and the last one's colour.
    struct Parallax {
        near: [f32; 4],
        far: [f32; 4],
        st: [f32; 4],
        /// UV a second, and how much more the last layer pans.
        pan: [f32; 2],
        pan_by: [f32; 2],
        depths: [f32; 2],
        fades: [f32; 2],
        layers: u32,
        /// Whether its layers add up; else the brightest shows.
        added: u32,
        /// `ColorBlend`.
        blend: u32,
        near_theme: u32,
        far_theme: u32,
        pad: u32,
        ends: [u32; 2],
    }

    /// Poiyomi's flow distortion of the UV: two flow maps, each panning and with a strength.
    struct Distortion {
        st: [f32; 4],
        second_st: [f32; 4],
        pan: [f32; 2],
        second_pan: [f32; 2],
        strengths: [f32; 2],
        ends: [f32; 2],
    }

    /// Light scattered through the surface from behind.
    struct Subsurface {
        color: [f32; 4],
        distortion: f32,
        spread: f32,
        strength: f32,
        base_mix: f32,
    }

    /// A Poiyomi global theme colour: its hue, saturation and value in linear light below its exposure, and what moves
    /// them, the hue also turning `speed` times every twenty seconds.
    struct Theme {
        hsv: [f32; 4],
        hue: f32,
        saturation: f32,
        value: f32,
        speed: f32,
    }

    /// lilToon's shadow: past `border` of the half-Lambert term the albedo turns to its shade.
    struct Shadow {
        color: [f32; 4],
        second: [f32; 4],
        edge: [f32; 4],
        st: [f32; 4],
        second_st: [f32; 4],
        border: f32,
        blur: f32,
        strength: f32,
        main: f32,
        second_border: f32,
        second_blur: f32,
        edge_range: f32,
        normal: f32,
        on: u32,
        pad: u32,
        ends: [u32; 2],
    }

    /// Poiyomi's Multilayer Math: each layer's tint and weight, and the borders, over the half-Lambert term, they turn
    /// at.
    struct Multilayer {
        first: [f32; 4],
        second: [f32; 4],
        third: [f32; 4],
        edge: [f32; 4],
        borders: [f32; 4],
        blurs: [f32; 4],
        edge_range: f32,
        main: f32,
        strength: f32,
        ignore_ambient: f32,
        environment: f32,
        nonlinear: u32,
        eased: u32,
        pad: u32,
    }

    /// A light ramp: VRChat Toon Standard's over the half-Lambert term, its shade lent the albedo by `tint` and `boost`
    /// added; or Poiyomi 6 and 7's, by `kind`, its `_LightingType`: 0 turns to the indirect light, 3 to its own colours, any
    /// other to its shade.
    struct Ramp {
        start: [f32; 4],
        end: [f32; 4],
        offset: f32,
        strength: f32,
        indirect: f32,
        least: f32,
        /// Below the first of these the indirect light is the direct light times the second.
        dark: [f32; 2],
        gradient: [f32; 2],
        kind: u32,
        tint: f32,
        boost: f32,
        pad: u32,
    }

    /// lilToon's rim light and rim shade, each as strong as its colour's alpha.
    struct LilRim {
        color: [f32; 4],
        st: [f32; 4],
        main: f32,
        border: f32,
        blur: f32,
        power: f32,
        lit: f32,
        shadow_mask: f32,
        backface: u32,
        normal: f32,
        shade: [f32; 4],
        shade_border: f32,
        shade_blur: f32,
        shade_power: f32,
        shade_normal: f32,
    }

    /// Poiyomi's clear coat: `levels` are its strength, smoothness, reflection and specular.
    struct Coat {
        levels: [f32; 4],
        inverts: [f32; 4],
        st: [f32; 4],
        specular_tint: [f32; 4],
        reflection_tint: [f32; 4],
        gsaa: [f32; 2],
        cube: i32,
        lit_cube: u32,
        fresnel: f32,
        /// Whether `fresnel` is Poiyomi 9.2's, whose reflection blurs by the roughness its antialiasing widens.
        grazing: u32,
        /// The light below which the reflection dims at a glance; 0 never dims it.
        exposure_occlusion: f32,
        pad: u32,
    }

    /// Poiyomi's Reflections & Specular, or Unity's Standard surface: `levels` are its metallic, smoothness,
    /// reflection and specular.
    struct Brdf {
        levels: [f32; 4],
        inverts: [f32; 4],
        specular_tint: [f32; 4],
        reflection_tint: [f32; 4],
        gsaa: [f32; 2],
        /// The front and back faces' share of `BrdfForm::Fresnel`'s Fresnel.
        fresnel: [f32; 2],
        lit_cube: u32,
        cube: i32,
        /// `BrdfForm`.
        form: u32,
        exposure_occlusion: f32,
        /// The themes its tints are, as `Matcap::theme`.
        specular_theme: u32,
        reflection_theme: u32,
        ends: [u32; 2],
    }

    /// Poiyomi's cube map, its `direction` 0 along the view, 1 its reflection, 2 the normal.
    struct CubeMap {
        color: [f32; 4],
        lod: f32,
        direction: u32,
        /// `ColorBlend`.
        blend: u32,
        amount: f32,
        emission: f32,
        light_mask: f32,
        cube: i32,
        normal: f32,
        intensity: f32,
        theme: u32,
        ends: [u32; 2],
    }

    /// Poiyomi's basic dissolve.
    struct Dissolve {
        /// The colour it dissolves to, and the edge's, in linear light.
        color: [f32; 4],
        edge: [f32; 4],
        noise_st: [f32; 4],
        detail_st: [f32; 4],
        noise_pan: [f32; 2],
        detail_pan: [f32; 2],
        amount: f32,
        detail: f32,
        smoothing: f32,
        width: f32,
        hardness: f32,
        emission: f32,
        edge_emission: f32,
        /// How fast it dissolves and returns on its own.
        continuous: f32,
        noise_inverted: u32,
        detail_inverted: u32,
        color_theme: u32,
        edge_theme: u32,
    }

    struct Term {
        range: [f32; 2],
        band: u32,
        present: u32,
    }

    struct CentreOut {
        range: [f32; 2],
        size: f32,
        duration: f32,
        band: u32,
        present: u32,
        ends: [u32; 2],
    }

    /// What a Poiyomi material does with AudioLink: the texels its bands and volume are read at, the levels it reads in
    /// their place while no world sends any, and its terms.
    struct Heard {
        bands: [u32; 4],
        overrides: [f32; 4],
        volume: u32,
        toggle: f32,
        overridden: u32,
        pad: u32,
        /// Each emission's.
        add: [Term; 4],
        multiply: [Term; 4],
        centre_out: [CentreOut; 4],
        matcap_alpha: [Term; 4],
        matcap_emission: [Term; 4],
        matcap_intensity: [Term; 4],
    }

    struct Look {
        st: [f32; 4],
        adjust_st: [f32; 4],
        normal_st: [f32; 4],
        detail_normal_st: [f32; 4],
        hue: Hue,
        /// The gamma, the share of the colour greyed (lilToon and Poiyomi count it apart), and the brightness added.
        gamma: f32,
        saturation: f32,
        greyed: f32,
        brightness: f32,
        /// 0 none, 1 replace, 2 multiply, 3 add, 4 subtract.
        alpha_mask: u32,
        alpha_mask_strength: f32,
        alpha_mask_value: f32,
        alpha_mask_inverted: u32,
        dithered: u32,
        dither_gradient: f32,
        dither_bias: f32,
        /// 0 off, 1 mixed in by the mask, 2 offset by it.
        hued: u32,
        normal_scale: f32,
        detail_normal_scale: f32,
        /// The light's floor and cap, its share greyed, and its share raised to white.
        light_floor: f32,
        light_cap: f32,
        monochrome: f32,
        unlit: f32,
        /// Whether the ambient light is weighed into the key light's by luminance, as Poiyomi's own light colour is.
        weighed: u32,
        emission_scale: f32,
        /// Whether its colour is scaled by its alpha before the blend.
        premultiplied: u32,
        /// A bit per UV tile whose vertices are dropped.
        dropped: u32,
        least_brightness: f32,
        /// Whether it is opaque whatever its layers cut from it.
        forced_opaque: u32,
        normal_pan: [f32; 2],
        ends: [u32; 2],
        decals: [Decal; 4],
        matcaps: [Matcap; 4],
        rims: [Rim; 2],
        emissions: [Emission; 4],
        themes: [Theme; 4],
        shadow: Shadow,
        multilayer: Multilayer,
        ramp: Ramp,
        lil_rim: LilRim,
        coat: Coat,
        brdf: Brdf,
        cube_map: CubeMap,
        dissolve: Dissolve,
        heard: Heard,
        post: Post,
        hull: Hull,
        glitter: Glitter,
        anisotropy: Anisotropy,
        parallax: Parallax,
        distortion: Distortion,
        subsurface: Subsurface,
    }
}

macro_rules! numbered {
    ($($(#[$about:meta])* enum $name:ident { $($(#[$note:meta])* $variant:ident $(= $value:literal)? => $constant:literal,)* })*) => {
        $(
            $(#[$about])*
            #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
            pub enum $name { $($(#[$note])* $variant $(= $value)?,)* }
        )*

        fn numbers() -> String {
            [$($(format!("const {} = {}u;\n", $constant, $name::$variant as u32)),*),*].concat()
        }
    };
}

numbered! {
/// What an outline hull's colour takes.
#[derive(Default)]
enum Outlined {
    /// The surface itself, no hull.
    #[default]
    None => "OUTLINE_NONE",
    /// The material's outline colour mixed toward the surface's lit one.
    Lit => "OUTLINE_LIT",
    /// That colour alone.
    Unlit => "OUTLINE_UNLIT",
    /// A layer's own.
    Layered => "OUTLINE_LAYERED",
}

/// How the shader lights a material.
#[derive(Default)]
enum Lighting {
    /// By the angle to the key and rim lights, from its shade to its albedo.
    #[default]
    Lit => "LIGHTING_LIT",
    /// By the lights' colour alone.
    Flat => "LIGHTING_FLAT",
    Multilayer => "LIGHTING_MULTILAYER",
    /// VRChat Toon Standard's.
    ToonStandard => "LIGHTING_TOON_STANDARD",
    /// Poiyomi 6 and 7's ramp.
    Ramp => "LIGHTING_RAMP",
    /// By the angle to the key light alone.
    Lambert => "LIGHTING_LAMBERT",
}

/// What a material's light masks read as lit.
#[derive(Default)]
enum LitMap {
    /// Its toon step toward the key light.
    #[default]
    Toon => "LIT_TOON",
    /// All of it.
    Whole => "LIT_WHOLE",
    /// The half-Lambert term, stepped from 0.4 to 0.6.
    Step => "LIT_STEP",
    /// The angle to the key light.
    Angle => "LIT_ANGLE",
    /// The first border of `Multilayer`.
    Border => "LIT_BORDER",
}

/// How a layer's colour lies over the one under it, numbered as Poiyomi's `_DecalBlendType`.
enum ColorBlend {
    Replace = 0 => "BLEND_REPLACE",
    Darken = 1 => "BLEND_DARKEN",
    Multiply = 2 => "BLEND_MULTIPLY",
    Lighten = 5 => "BLEND_LIGHTEN",
    Screen = 6 => "BLEND_SCREEN",
    Subtract = 7 => "BLEND_SUBTRACT",
    Add = 8 => "BLEND_ADD",
    Overlay = 9 => "BLEND_OVERLAY",
    Mixed = 20 => "BLEND_MIXED",
}

/// Which of Poiyomi's Reflections & Specular a shader draws, told apart by the properties it declares.
enum BrdfForm {
    /// Up to 9.1: the reflection's Fresnel rises toward the smoothness at a glance, taken as far as `Brdf::fresnel` says.
    Fresnel => "BRDF_FRESNEL",
    /// 9.2 without exposure occlusion, and Unity's Standard surface: the Fresnel rises at a glance.
    Grazing => "BRDF_GRAZING",
    /// 9.2 with exposure occlusion, and later: as `Grazing`, with a highlight π dimmer, the reflection blurred by the
    /// roughness its antialiasing widens, and dimmed at a glance below `Brdf::exposure_occlusion`'s light.
    Exposed => "BRDF_EXPOSED",
}
}

macro_rules! textures {
    ($(#[$about:meta])* enum $name:ident { $($(#[$note:meta])* $variant:ident => $texture:literal,)* }) => {
        $(#[$about])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum $name { $($(#[$note])* $variant,)* }

        impl $name {
            pub const ALL: &'static [$name] = &[$($name::$variant),*];

            fn texture(self) -> &'static str {
                match self { $($name::$variant => $texture,)* }
            }
        }
    };
}

textures! {
/// The textures a material's own bindings hold.
enum Map {
    /// Where the hue (red), brightness (green), saturation (blue) and gamma (alpha) are adjusted.
    Adjust => "adjust_map",
    Normal => "normal_map",
    DetailNormal => "detail_normal_map",
    Decal0 => "decal0_map",
    Decal1 => "decal1_map",
    Decal2 => "decal2_map",
    Decal3 => "decal3_map",
    /// Each decal's cover in its own channel; the first also covers the detail normal map.
    DecalMasks => "decal_masks_map",
    Emission0 => "emission0_map",
    Emission1 => "emission1_map",
    Emission2 => "emission2_map",
    Emission3 => "emission3_map",
    EmissionMasks => "emission_masks_map",
    MatcapMasks => "matcap_masks_map",
    /// Metallic, smoothness, reflection and specular.
    Brdf => "brdf_map",
    /// The cube map's mask, the ambient occlusion, the alpha mask and the shadow's strength.
    Masks => "masks_map",
    /// Each rim's mask, then the dissolve's.
    RimMasks => "rim_masks_map",
    Rim0 => "rim0_map",
    Rim1 => "rim1_map",
    Shade => "shade_map",
    SecondShade => "second_shade_map",
    Ramp => "ramp_map",
    Coat => "coat_map",
    DissolveNoise => "dissolve_noise_map",
    DissolveDetail => "dissolve_detail_map",
    MatcapNormal0 => "matcap0_normal_map",
    MatcapNormal1 => "matcap1_normal_map",
    MatcapNormal2 => "matcap2_normal_map",
    MatcapNormal3 => "matcap3_normal_map",
    GlitterColor => "glitter_color_map",
    /// What each grain of glitter looks like.
    GlitterGrain => "glitter_grain_map",
    /// The first flow map in red and green, the second in blue and alpha.
    Flow => "flow_map",
    Parallax => "parallax_map",
    /// The masks of the glitter, the distortion and the parallax.
    PartMasks => "part_masks_map",
}
}

pub const MAPS: usize = Map::ALL.len();

impl Map {
    /// Its place among the figure shader's bindings, past those the shader declares itself.
    pub const fn binding(self) -> u32 {
        11 + self as u32
    }

    /// Its texture, and `<texture>_at`, which reads it, or white where the shader is compiled for materials that name none.
    fn declarations() -> String {
        Map::ALL.iter().map(|map| {
            let (binding, texture) = (map.binding(), map.texture());
            format!("@group(0) @binding({binding}) var {texture}: texture_2d<f32>;\noverride {texture}_named: bool = true;\nfn {texture}_at(uv: vec2<f32>) -> vec4<f32> {{\n    if {texture}_named {{ return textureSample({texture}, texture_sampler, uv); }}\n    return vec4<f32>(1.0);\n}}\n")
        }).collect()
    }

    /// The override constants that compile out those `named` is false of.
    pub fn constants(named: &[bool; MAPS]) -> impl Iterator<Item = (String, f64)> + '_ {
        Map::ALL.iter().map(|&map| (format!("{}_named", map.texture()), named[map as usize] as u8 as f64))
    }
}

/// A cube is held as `FALLBACK_LEVELS` blur levels, latitude-longitude images stacked top to bottom.
pub const FALLBACK_WIDTH: u32 = 256;
pub const FALLBACK_LEVEL_HEIGHT: u32 = 128;
pub const FALLBACK_LEVELS: u32 = 7;
/// The light of a whole RGBM texel.
pub const FALLBACK_RANGE: f32 = 128.0;

impl ColorBlend {
    /// Poiyomi's decal Color Blend Mode of that number; it draws any other black.
    pub fn of_decal(number: u32) -> Option<ColorBlend> {
        use ColorBlend::*;
        [Replace, Darken, Multiply, Lighten, Screen, Subtract, Add, Overlay, Mixed].into_iter().find(|mode| *mode as u32 == number)
    }
}

/// A feature's setting: a switch, or a bit per slot drawn.
trait Setting: Copy {
    const WGSL: &'static str;
    fn value(self) -> f64;
}

impl Setting for bool {
    const WGSL: &'static str = "bool";
    fn value(self) -> f64 {
        self as u8 as f64
    }
}

impl Setting for u32 {
    const WGSL: &'static str = "u32";
    fn value(self) -> f64 {
        self as f64
    }
}

macro_rules! features {
    ($($field:ident: $ty:ty => $constant:literal,)*) => {
        /// What a pipeline compiles in; the code of every feature its material never draws folds away.
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
        pub struct Features {
            pub lighting: Lighting,
            pub lit_map: LitMap,
            $(pub $field: $ty,)*
        }

        impl Features {
            /// The shader's override constants.
            pub fn constants(self) -> impl Iterator<Item = (&'static str, f64)> {
                [("lighting_kind", self.lighting as u32 as f64), ("lit_map_kind", self.lit_map as u32 as f64), $(($constant, self.$field.value())),*].into_iter()
            }
        }

        impl std::ops::BitOr for Features {
            type Output = Features;

            fn bitor(self, other: Features) -> Features {
                Features { lighting: self.lighting, lit_map: self.lit_map, $($field: self.$field | other.$field,)* }
            }
        }

        fn overrides() -> String {
            ["override lighting_kind: u32;\noverride lit_map_kind: u32;\n".to_owned(), $(format!("override {}: {};\n", $constant, <$ty as Setting>::WGSL)),*].concat()
        }
    };
}

features! {
    decals: u32 => "decal_slots",
    cutting: u32 => "cutting_slots",
    matcaps: u32 => "matcap_slots",
    rims: u32 => "rim_slots",
    emissions: u32 => "emission_slots",
    adjust: bool => "adjusts",
    normal: bool => "normal_mapped",
    detail_normal: bool => "detail_normal_mapped",
    shadow: bool => "shadowed",
    second_shadow: bool => "second_shadowed",
    lil_rim: bool => "lil_rim_reached",
    rim_shade: bool => "rim_shade_reached",
    audio_link: bool => "audio_link_reached",
    brdf: bool => "brdf_reached",
    cube_map: bool => "cube_map_reached",
    coat: bool => "coat_reached",
    dissolve: bool => "dissolves",
    alpha: bool => "alpha_reached",
    post: bool => "post_processed",
    matcap_normals: u32 => "matcap_normal_slots",
    scroll: bool => "scrolls",
    light_emission: bool => "emission_answers_light",
    glitter: bool => "glitters",
    anisotropy: bool => "anisotropy_reached",
    parallax: bool => "parallax_reached",
    distortion: bool => "distorts",
    distorted_normal: bool => "distorts_normal",
    subsurface: bool => "subsurface_reached",
    keeps_back_normal: bool => "keeps_back_normal",
}

impl Features {
    #[cfg(test)]
    pub fn every() -> Features {
        Features { lighting: Lighting::Lit, lit_map: LitMap::Border, decals: 0b1111, cutting: 0b1111, matcaps: 0b1111, rims: 0b11, emissions: 0b1111, adjust: true, normal: true, detail_normal: true, shadow: true, second_shadow: true, lil_rim: true, rim_shade: true, audio_link: true, brdf: true, cube_map: true, coat: true, dissolve: true, alpha: true, post: true, matcap_normals: 0b1111, scroll: true, light_emission: true, glitter: true, anisotropy: true, parallax: true, distortion: true, distorted_normal: true, subsurface: true, keeps_back_normal: true }
    }

    /// Whether anything it draws turns with the mesh's tangents.
    pub fn tangents(self) -> bool {
        self.normal || self.matcap_normals != 0 || self.anisotropy || self.parallax
    }

    /// Those a surface's alpha comes from: of its decals, the ones that set it.
    pub fn covering(self) -> Features {
        Features { decals: self.cutting, cutting: self.cutting, dissolve: self.dissolve, alpha: self.alpha, distortion: self.distortion, ..Features::default() }
    }
}

/// The shader's structs, override constants and numbers.
pub fn declarations() -> String {
    use avatar_core::audio_link::{TEXELS, WIDTH};
    let sizes = format!("const FALLBACK_LEVELS = {FALLBACK_LEVELS}.0;\nconst FALLBACK_LEVEL_HEIGHT = {FALLBACK_LEVEL_HEIGHT}.0;\nconst AUDIO_LINK_WIDTH = {WIDTH}u;\nconst AUDIO_LINK_TEXELS = {TEXELS}u;\n");
    structs() + &overrides() + &numbers() + &Map::declarations() + &sizes
}

pub const PLAIN_ST: [f32; 4] = [1.0, 1.0, 0.0, 0.0];

impl Look {
    /// A look that draws its base colour and texture alone.
    pub fn plain() -> Look {
        let matcap = Matcap { color: [1.0; 4], texture: -1, border: 0.5, intensity: 1.0, normal_st: PLAIN_ST, normal_scale: 1.0, ..Matcap::default() };
        let emission = Emission { color: [1.0, 1.0, 1.0, 0.0], st: PLAIN_ST, blink: [1.0, 1.0, 0.0, 0.0], glows: [1.0; 2], ..Emission::default() };
        Look {
            st: PLAIN_ST,
            adjust_st: PLAIN_ST,
            normal_st: PLAIN_ST,
            detail_normal_st: PLAIN_ST,
            gamma: 1.0,
            saturation: 1.0,
            normal_scale: 1.0,
            detail_normal_scale: 1.0,
            light_cap: f32::MAX,
            emission_scale: 1.0,
            post: Post { light_scale: 1.0, color_scale: 1.0, hue: Hue { select: 1.0, ..Hue::default() }, tint: [1.0; 4], saturation: 1.0, contrast: 1.0, brightness: 1.0, ..Post::default() },
            matcaps: [matcap; 4],
            emissions: [emission; 4],
            coat: Coat { cube: -1, ..Coat::default() },
            brdf: Brdf { cube: -1, ..Brdf::default() },
            cube_map: CubeMap { cube: -1, ..CubeMap::default() },
            ..Look::default()
        }
    }

    /// A decal that lays its texture over the whole material.
    pub fn decal() -> Decal {
        Decal { color: [1.0; 4], st: PLAIN_ST, place: [0.0, 0.0, 1.0, 1.0], centre: [0.5; 2], on: 1, alpha: 1.0, intensity: 1.0, ..Decal::default() }
    }
}
