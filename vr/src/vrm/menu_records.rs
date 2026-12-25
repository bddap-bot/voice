//! An exporter file's expression menu as the overlay's board offers it.

use avatar_core::model::{ControlKind, Menu};

use super::expressions::{Control, Kind};
use super::Image;

/// A row of the board, in its pixels.
pub const ROW_PIXELS: u32 = 44;

/// The menu's controls and the icons they name by index.
pub struct Controls {
    pub menu: Vec<Control>,
    pub icons: Vec<Image>,
}

/// `menu`'s controls, each icon decoded by `icon` from its texture once however many controls show it, scaled to fit
/// a row and its colour premultiplied by its alpha as the board draws it; a control whose icon does not decode
/// shows its name alone.
pub fn read(menu: &Menu, icon: &dyn Fn(u32) -> Option<Image>) -> Controls {
    let mut icons = Vec::new();
    let mut decoded = std::collections::HashMap::new();
    let menu = convert(menu, &mut |texture| {
        *decoded.entry(texture).or_insert_with(|| {
            icon(texture).map(|image| {
                icons.push(fitted(image, ROW_PIXELS));
                icons.len() - 1
            })
        })
    });
    Controls { menu, icons }
}

fn convert(menu: &Menu, icon: &mut dyn FnMut(u32) -> Option<usize>) -> Vec<Control> {
    menu.controls
        .iter()
        .map(|control| {
            let named = |parameter: &Option<String>| parameter.clone().unwrap_or_default();
            let (kind, parameter, value, axes, controls) = match &control.kind {
                ControlKind::Button { parameter, value } => (Kind::Button, named(parameter), *value, Vec::new(), Vec::new()),
                ControlKind::Toggle { parameter, value } => (Kind::Toggle, named(parameter), *value, Vec::new(), Vec::new()),
                ControlKind::SubMenu { parameter, value, sub_menu } => (Kind::Submenu, named(parameter), *value, Vec::new(), sub_menu.as_ref().map_or_else(Vec::new, |menu| convert(menu, icon))),
                ControlKind::TwoAxisPuppet { parameter, value, sub_parameters, .. } => (Kind::TwoAxis, named(parameter), *value, sub_parameters.iter().map(named).collect(), Vec::new()),
                ControlKind::FourAxisPuppet { parameter, value, sub_parameters, .. } => (Kind::FourAxis, named(parameter), *value, sub_parameters.iter().map(named).collect(), Vec::new()),
                ControlKind::RadialPuppet { parameter, value, sub_parameter } => (Kind::Radial, named(parameter), *value, vec![named(sub_parameter)], Vec::new()),
            };
            Control { name: control.name.clone(), kind, parameter, value, axes, controls, icon: control.icon.and_then(|texture| icon(texture.0)) }
        })
        .collect()
}

fn fitted(image: Image, side: u32) -> Image {
    let scale = (side as f32 / image.width.max(image.height) as f32).min(1.0);
    let (width, height) = (((image.width as f32 * scale).round() as u32).max(1), ((image.height as f32 * scale).round() as u32).max(1));
    let mut rgba = match image::RgbaImage::from_raw(image.width, image.height, image.rgba) {
        Some(full) if (width, height) != full.dimensions() => image::imageops::resize(&full, width, height, image::imageops::FilterType::Triangle).into_raw(),
        Some(full) => full.into_raw(),
        None => return Image { width: 0, height: 0, rgba: Vec::new() },
    };
    for pixel in rgba.chunks_exact_mut(4) {
        for channel in 0..3 {
            pixel[channel] = (pixel[channel] as u32 * pixel[3] as u32 / 255) as u8;
        }
    }
    Image { width, height, rgba }
}

#[cfg(test)]
mod tests {
    use super::*;
    use avatar_core::model::{Control as Record, Label, TextureIndex};

    fn control(name: &str, icon: Option<u32>, kind: ControlKind) -> Record {
        Record { name: name.into(), icon: icon.map(TextureIndex), kind }
    }

    #[test]
    fn each_kind_reaches_the_board_with_its_parameters_and_each_icon_is_decoded_once_and_fitted() {
        let label = || Label { name: String::new(), icon: None };
        let named = |name: &str| Some(name.to_owned());
        let inner = Menu { controls: vec![control("Spin", Some(7), ControlKind::RadialPuppet { parameter: None, value: 1.0, sub_parameter: named("Hue") })] };
        let menu = Menu {
            controls: vec![
                control("Hat", Some(7), ControlKind::Toggle { parameter: named("Hat"), value: 1.0 }),
                control("Wave", None, ControlKind::Button { parameter: named("Wave"), value: 3.0 }),
                control("More", Some(2), ControlKind::SubMenu { parameter: None, value: 1.0, sub_menu: Some(inner) }),
                control("Lean", None, ControlKind::TwoAxisPuppet { parameter: named("Open"), value: 1.0, sub_parameters: [named("X"), None], labels: [label(), label(), label(), label()] }),
                control("Look", None, ControlKind::FourAxisPuppet { parameter: None, value: 1.0, sub_parameters: [named("U"), named("R"), named("D"), named("L")], labels: [label(), label(), label(), label()] }),
            ],
        };
        let reads = std::cell::Cell::new(0);
        let controls = read(&menu, &|texture| {
            reads.set(reads.get() + 1);
            (texture == 7).then(|| Image { width: 2 * ROW_PIXELS, height: ROW_PIXELS, rgba: [255, 255, 255, 128].repeat(2 * (ROW_PIXELS * ROW_PIXELS) as usize) })
        });
        assert_eq!(reads.get(), 2, "texture 7 is decoded once for both controls showing it");
        assert_eq!(controls.icons.len(), 1);
        assert_eq!((controls.icons[0].width, controls.icons[0].height), (ROW_PIXELS, ROW_PIXELS / 2), "fitted to a row, keeping its aspect");
        assert_eq!(&controls.icons[0].rgba[..4], &[128, 128, 128, 128], "premultiplied");
        let shape: Vec<_> = controls.menu.iter().map(|control| (control.name.as_str(), control.kind, control.parameter.as_str(), control.value, control.axes.clone(), control.icon)).collect();
        assert_eq!(
            shape,
            [
                ("Hat", Kind::Toggle, "Hat", 1.0, vec![], Some(0)),
                ("Wave", Kind::Button, "Wave", 3.0, vec![], None),
                ("More", Kind::Submenu, "", 1.0, vec![], None),
                ("Lean", Kind::TwoAxis, "Open", 1.0, vec!["X".to_owned(), String::new()], None),
                ("Look", Kind::FourAxis, "", 1.0, ["U", "R", "D", "L"].map(str::to_owned).to_vec(), None),
            ]
        );
        let spin = &controls.menu[2].controls[0];
        assert_eq!((spin.kind, spin.axes.as_slice(), spin.icon), (Kind::Radial, &["Hue".to_owned()][..], Some(0)));
    }
}
