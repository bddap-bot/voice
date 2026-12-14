use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use glam::Vec3;

use crate::board::Board;
use crate::placement::{facing, Pose};
use crate::openvr::{Overlay, Runtime};
use crate::relay::{Relay, Token};
use crate::render::{eye_projection, Lights, Renderer, PAGE_HEIGHT};
use crate::settings::Settings;
use crate::vrm::expressions::{Control, Kind};
use crate::vulkan::{Flat, Gpu};
use crate::{load, operate, Puppet, FLOOR, HEIGHT, QUAD};

const SETTLE: usize = 90;
const DELTA: f32 = 0.011_111;
const MOVED: u8 = 8;

pub fn run(token: &Token, state: &Path, args: &[String]) -> Result<(), String> {
    let usage = "usage: voice-vr menu <out-dir> [--eye <x> <y> <z>] [<catalog id>...]";
    let (out, mut ids) = args.split_first().ok_or(usage)?;
    let mut head = [0.0, -FLOOR + 0.12, 0.5];
    if ids.first().is_some_and(|arg| arg == "--eye") {
        for (coordinate, arg) in head.iter_mut().zip(ids.get(1..4).ok_or(usage)?) {
            *coordinate = arg.parse::<f32>().map_err(|_| usage)?;
            if !coordinate.is_finite() { return Err(usage.into()); }
        }
        if head[0] * head[0] + head[2] * head[2] < 0.0001 { return Err("the camera must be outside the avatar's vertical axis".into()); }
        ids = &ids[4..];
    }
    let out = PathBuf::from(out);
    std::fs::create_dir_all(&out).map_err(|error| format!("{}: {error}", out.display()))?;
    let cache = state.join("assets");
    let mut relay = Relay::connect(token, &cache)?;
    let catalog = relay.catalog()?;
    let gpu = std::rc::Rc::new(Gpu::new(Some(Runtime::init()?))?);
    let runtime = gpu.vr.as_ref().unwrap();
    let mut figure = runtime.create_overlay("voice.menu-check.figure", "Avatar menu check", QUAD, true)?;
    let mut board = runtime.create_overlay("voice.menu-check.board", "Avatar menu", crate::board::WIDTH, false)?;
    for (overlay, x) in [(&figure, 0.0), (&board, -0.25)] {
        overlay.place_on(0, &Pose::from_axes([1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0], [x, 0.0, -0.5]));
    }
    let mut board_image = Flat::new(gpu.clone());
    let mut renderer = Renderer::for_window(gpu.clone(), QUAD, HEIGHT / PAGE_HEIGHT)?;
    let mut lines = Vec::new();
    for avatar in catalog.avatars.iter().filter(|avatar| ids.is_empty() || ids.contains(&avatar.id)) {
        let pictures = out.join(&avatar.id);
        std::fs::create_dir_all(&pictures).map_err(|error| format!("{}: {error}", pictures.display()))?;
        let mut settings = Settings::read(&pictures);
        let configuration = settings.of(&avatar.id);
        let mut puppet = load(&mut relay, &avatar.id, &mut renderer, &configuration)?;
        let Some(menu) = puppet.parameters().map(|(menu, _)| menu.to_vec()) else {
            println!("{}: no menu", avatar.id);
            continue;
        };
        board_pages(&menu, &mut Vec::new(), &puppet, &pictures, &mut board, &mut board_image)?;
        let mut controls = Vec::new();
        flatten(&menu, "", &mut controls);
        for (number, (path, control)) in controls.iter().enumerate() {
            puppet.restore(&configuration);
            let (_, controller) = puppet.parameters().ok_or("the menu went away")?;
            if control.kind == Kind::Toggle && control.value == 0.0 {
                if let Some((_, alternative)) = controls.iter().find(|(_, candidate)| candidate.parameter == control.parameter && candidate.value != control.value) {
                    controller.set(&control.parameter, alternative.value);
                }
            }
            if matches!(control.kind, Kind::Radial | Kind::TwoAxis | Kind::FourAxis) {
                operate(controller, control, if control.kind == Kind::Radial { [0.0, 0.0] } else { [0.5, 0.5] });
            }
            let before = still(&mut puppet, &mut renderer, &mut figure, runtime, head)?;
            operate(puppet.parameters().ok_or("the menu went away")?.1, control, if control.kind == Kind::Radial { [0.5, 0.5] } else { [1.0, 1.0] });
            let after = still(&mut puppet, &mut renderer, &mut figure, runtime, head)?;
            let difference = changed(&before, &after);
            let picture = pictures.join(format!("{number:03}.png"));
            pair(&before, &after, &picture)?;
            let line = serde_json::json!({"avatar": avatar.id, "control": path, "kind": format!("{:?}", control.kind), "changed": difference, "picture": picture});
            println!("{line}");
            lines.push(line.to_string());
            if matches!(control.kind, Kind::Toggle | Kind::Radial | Kind::TwoAxis | Kind::FourAxis) {
                settings.keep(&avatar.id, puppet.configuration().ok_or("the menu went away")?)?;
                let values = puppet.settings();
                let mut again = load(&mut relay, &avatar.id, &mut renderer, &Settings::read(&pictures).of(&avatar.id))?;
                let worn = still(&mut again, &mut renderer, &mut figure, runtime, head)?;
                let differs = changed(&after, &worn);
                let kept = again.settings();
                let mut parameters: Vec<_> = values.iter().filter(|&(name, before)| kept.get(name) != Some(before)).map(|(name, before)| serde_json::json!({"name": name, "before": before, "after": kept.get(name)})).collect();
                parameters.sort_by_key(|parameter| parameter["name"].to_string());
                let line = serde_json::json!({"avatar": avatar.id, "rewear": path, "differs": differs, "parametersChanged": parameters, "hiddenBefore": puppet.drawn.hidden, "hiddenAfter": again.drawn.hidden});
                println!("{line}");
                lines.push(line.to_string());
                pair(&after, &worn, &pictures.join(format!("rewear-{number:03}.png")))?;
            }
        }
        let mut kept = load(&mut relay, &avatar.id, &mut renderer, &Settings::read(&pictures).of(&avatar.id))?;
        let before = still(&mut kept, &mut renderer, &mut figure, runtime, head)?;
        kept.defaults();
        settings.forget(&avatar.id)?;
        let after = still(&mut kept, &mut renderer, &mut figure, runtime, head)?;
        let worn = still(&mut load(&mut relay, &avatar.id, &mut renderer, &Settings::read(&pictures).of(&avatar.id))?, &mut renderer, &mut figure, runtime, head)?;
        let picture = pictures.join("defaults.png");
        pair(&before, &after, &picture)?;
        let line = serde_json::json!({"avatar": avatar.id, "defaults": picture, "changed": changed(&before, &after), "rewearDiffers": changed(&after, &worn)});
        println!("{line}");
        lines.push(line.to_string());
    }
    let file = out.join("menu.jsonl");
    std::fs::write(&file, lines.join("\n") + "\n").map_err(|error| format!("{}: {error}", file.display()))
}

fn flatten<'a>(controls: &'a [Control], prefix: &str, out: &mut Vec<(String, &'a Control)>) {
    for control in controls {
        let path = if prefix.is_empty() { control.name.clone() } else { format!("{prefix} / {}", control.name) };
        if control.kind == Kind::Submenu {
            flatten(&control.controls, &path, out);
        } else {
            out.push((path, control));
        }
    }
}

fn board_pages(controls: &[Control], path: &mut Vec<usize>, puppet: &Puppet, out: &Path, overlay: &mut Overlay, texture: &mut Flat) -> Result<(), String> {
    let mut board = Board::new(1, 0);
    board.wear(puppet.menu(), puppet.settings());
    board.toggle_menu();
    for &at in path.iter() {
        board.control(at);
    }
    let canvas = board.take_image().ok_or("the board drew nothing")?;
    overlay.texture(&mut texture.upload(&canvas)?)?;
    overlay.show();
    let name = if path.is_empty() { "board.png".to_owned() } else { format!("board-{}.png", path.iter().map(usize::to_string).collect::<Vec<_>>().join("-")) };
    let image = image::RgbaImage::from_raw(canvas.width, canvas.height, canvas.pixels).ok_or("the board's pixels do not fit its size")?;
    image.save(out.join(&name)).map_err(|error| format!("{name}: {error}"))?;
    for (index, control) in controls.iter().enumerate().filter(|(_, control)| control.kind == Kind::Submenu) {
        path.push(index);
        board_pages(&control.controls, path, puppet, out, overlay, texture)?;
        path.pop();
    }
    Ok(())
}

fn still(puppet: &mut Puppet, renderer: &mut Renderer, overlay: &mut Overlay, runtime: &Runtime, head: [f32; 3]) -> Result<Vec<u8>, String> {
    let eyes = posed(puppet, head, SETTLE);
    overlay.texture(&mut renderer.render(&puppet.drawn, eyes, glam::Mat4::IDENTITY, renderer.eye[0])?.drawn()?)?;
    overlay.show();
    runtime.wait_frame();
    left(renderer)
}

fn left(renderer: &Renderer) -> Result<Vec<u8>, String> {
    let stereo = renderer.read()?;
    let eye = renderer.eye[0];
    Ok((0..eye).flat_map(|y| (0..eye).map(move |x| ((y * 2 * eye + x) * 4) as usize)).flat_map(|at| stereo[at..at + 4].to_vec()).collect())
}

/// Steps the puppet's menu `settle` frames and draws it standing, seen from `head`; the eyes to render it for.
fn posed(puppet: &mut Puppet, head: [f32; 3], settle: usize) -> [Option<glam::Mat4>; 2] {
    let stand = Pose::from_axes([1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0], [0.0; 3]);
    let (worlds, body) = if puppet.core.is_some() {
        // The evaluator poses what the animator plays: a still one, so two stills differ only by what the menu moved.
        puppet.animator = crate::motion::Animator::new(HashMap::new(), Vec::new(), crate::motion::Random(0));
        let mut pointing = crate::point::Pointing::default();
        let mut stepped = None;
        for _ in 0..settle.max(1) {
            stepped = Some(puppet.step(DELTA, |_| stand, 1.0, head, &[], 0.0, &mut pointing, std::time::Instant::now(), |_| None));
        }
        let (worlds, body, _) = stepped.expect("a still settles at least a frame");
        (worlds, body)
    } else {
        let mut pose = puppet.model.pose(&puppet.standing);
        puppet.express(&mut pose, settle, DELTA);
        let worlds = puppet.model.worlds(&pose);
        let body = stand.mat4() * puppet.fit.placement(&puppet.model, &worlds, 0.0);
        puppet.changed = puppet.skinned.morph(&pose.weights);
        (worlds, body)
    };
    let quad = facing(stand.apply([0.0, -FLOOR, 0.0]), head);
    let local = quad.inverse();
    puppet.draw(&worlds, local.mat4() * body);
    let eye = local.apply(head);
    [-0.032, 0.032].map(|x| eye_projection([eye[0] + x, eye[1], eye[2]].into(), QUAD / 2.0, QUAD / 2.0))
}

/// Frames of each named control worked off any headset: the avatar in a file as the overlay draws it on the left, the board with the
/// tip's dot on the right. A fingertip presses a radial near its start, slides along it to its end and draws back; a toggle or button
/// is off, then on, then off again in real time while the figure sways side to side, so what springs on it swings or holds still.
pub fn sweep(args: &[String]) -> Result<(), String> {
    let usage = "usage: voice-vr sweep <out-dir> <avatar.vrm> <radial, toggle or button name>...";
    let [out, file, names @ ..] = args else { return Err(usage.into()) };
    if names.is_empty() { return Err(usage.into()); }
    let gpu = std::rc::Rc::new(Gpu::new(None)?);
    let mut renderer = Renderer::for_window(gpu, QUAD, HEIGHT / PAGE_HEIGHT)?;
    let bytes = std::fs::read(file).map_err(|error| format!("{file}: {error}"))?;
    let (model, core) = crate::vrm::Model::worn(&bytes)?;
    let mut puppet = crate::dressed(crate::Fetched { model, clips: Default::default(), core }, file, &mut renderer, &Default::default())?;
    let menu = puppet.parameters().map(|(menu, _)| menu.to_vec()).ok_or("the avatar has no menu")?;
    let head = [0.0, -FLOOR + 0.12, 0.5];
    for name in names {
        let path = find(&menu, name).ok_or(format!("no radial, toggle or button named {name}"))?;
        let frames = PathBuf::from(out).join(name.replace('/', "-"));
        std::fs::create_dir_all(&frames).map_err(|error| format!("{}: {error}", frames.display()))?;
        let mut board = Board::new(1, 0);
        board.wear(puppet.menu(), puppet.settings());
        board.toggle_menu();
        for &at in &path[..path.len() - 1] {
            board.control(at);
        }
        let index = *path.last().unwrap();
        let control = board.control(index).ok_or("the control left the page")?;
        if control.kind != Kind::Radial {
            worked(&mut puppet, &control, &mut board, index, &mut renderer, head, &frames)?;
            println!("{name}: {}", frames.display());
            continue;
        }
        let mut tips: Vec<(f32, f32)> = (0..10).map(|step| (0.05, 0.05 - 0.005 * step as f32)).collect();
        tips.extend((0..=SWEEP).map(|step| (0.05 + 0.9 * step as f32 / SWEEP as f32, -0.01)));
        tips.extend((0..10).map(|step| (0.95, -0.01 + 0.006 * step as f32)));
        for (number, (share, depth)) in tips.into_iter().enumerate() {
            let [x, y] = board.spot(index, [share, 0.5]).ok_or("the radial left the page")?;
            let touch = board.touch(Some([x, y, depth]));
            let (_, controller) = puppet.parameters().ok_or("the menu went away")?;
            if let (Some(crate::board::Press::Control(pressed)), Some(crossing)) = (touch.press, touch.crossing) {
                if let Some(control) = board.control(pressed) {
                    operate(controller, &control, board.place_on(pressed, crossing));
                }
            }
            if let Some((control, at)) = &touch.slide {
                operate(controller, control, *at);
            }
            board.set_values(puppet.settings());
            let eyes = posed(&mut puppet, head, 2);
            renderer.render(&puppet.drawn, eyes, glam::Mat4::IDENTITY, renderer.eye[0])?;
            let figure = left(&renderer)?;
            let canvas = board.picture();
            let tip = board.pixel_of([x, y]);
            frame(&figure, &canvas, tip, depth <= 0.0, &frames.join(format!("{number:04}.png")))?;
        }
        println!("{name}: {}", frames.display());
    }
    Ok(())
}

/// Frames of an avatar in a file walking the bundled clip in place for `WALKED` seconds at the overlay's frame rate, seen
/// from `--eye` in the hand-held puppet's frame, with each kept frame's humanoid and spring-joint places and the joints
/// sitting deepest in the colliders that push them.
pub fn walk(args: &[String]) -> Result<(), String> {
    let usage = "usage: voice-vr walk <out-dir> <avatar.vrm> [--eye <x> <y> <z>]";
    let (head, [out, file]) = match args {
        [out, file] => ([0.0, -FLOOR + 0.12, 0.5], [out, file]),
        [out, file, flag, x, y, z] if flag == "--eye" => {
            let eye = [x, y, z].map(|arg| arg.parse::<f32>().ok().filter(|value| value.is_finite()));
            let [Some(x), Some(y), Some(z)] = eye else { return Err(usage.into()) };
            if x * x + z * z < 0.0001 { return Err("the camera must be outside the avatar's vertical axis".into()); }
            ([x, y, z], [out, file])
        }
        _ => return Err(usage.into()),
    };
    let frames = PathBuf::from(out);
    std::fs::create_dir_all(&frames).map_err(|error| format!("{}: {error}", frames.display()))?;
    let gpu = std::rc::Rc::new(Gpu::new(None)?);
    let mut renderer = Renderer::for_window(gpu, QUAD, HEIGHT / PAGE_HEIGHT)?;
    let bytes = std::fs::read(file).map_err(|error| format!("{file}: {error}"))?;
    let (model, core) = crate::vrm::Model::worn(&bytes)?;
    let mut puppet = crate::dressed(crate::Fetched { model, clips: Default::default(), core }, file, &mut renderer, &Default::default())?;
    let mut pointing = crate::point::Pointing::default();
    let stand = Pose::from_axes([1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0], [0.0; 3]);
    let local = facing(stand.apply([0.0, -FLOOR, 0.0]), head).inverse();
    let eye = local.apply(head);
    let eyes = [-0.032, 0.032].map(|x| eye_projection([eye[0] + x, eye[1], eye[2]].into(), QUAD / 2.0, QUAD / 2.0));
    puppet.animator.walk(true);
    let create = |name: &str| std::fs::File::create(frames.join(name)).map(std::io::BufWriter::new).map_err(|error| format!("{}: {error}", frames.join(name).display()));
    let (mut points, mut depth_log) = (create("points.tsv")?, create("depths.tsv")?);
    let steps = (WALKED / DELTA).round() as usize;
    for number in 0..steps {
        let (worlds, body, _) = puppet.step(DELTA, |_| stand, 1.0, head, &[], 0.0, &mut pointing, std::time::Instant::now(), |_| None);
        if number % 3 != 0 {
            continue;
        }
        let springs = puppet.model.spring_motion(&worlds).into_iter().map(|(_, name, _, at)| (name, at));
        for (name, at) in puppet.model.humanoid_points(&worlds, &WALKERS).into_iter().map(|(name, at)| (name.to_owned(), at)).chain(springs) {
            writeln!(points, "{}\t{name}\t{}\t{}\t{}", number / 3, at.x, at.y, at.z).map_err(|error| format!("points.tsv: {error}"))?;
        }
        let depths = puppet.model.collider_depths(&worlds);
        let deepest = depths.iter().take(4).map(|(name, depth)| format!("\t{name}={depth:.4}")).collect::<String>();
        writeln!(depth_log, "{}{deepest}", number / 3).map_err(|error| format!("depths.tsv: {error}"))?;
        puppet.draw(&worlds, local.mat4() * body);
        renderer.render(&puppet.drawn, eyes, glam::Mat4::IDENTITY, renderer.eye[0])?;
        let figure = left(&renderer)?;
        let side = ((figure.len() / 4) as f64).sqrt() as u32;
        let path = frames.join(format!("{:04}.png", number / 3));
        image::RgbaImage::from_raw(side, side, figure).ok_or("the eye's image is not square")?.save(&path).map_err(|error| format!("{}: {error}", path.display()))?;
    }
    points.flush().and(depth_log.flush()).map_err(|error| format!("{}: {error}", frames.display()))?;
    println!("{file}: {} frames at 30 a second in {}", steps.div_ceil(3), frames.display());
    Ok(())
}

/// The humanoid bones whose places `walk` records, enough to pose the legs and hips elsewhere.
const WALKERS: [&str; 13] = ["hips", "spine", "chest", "leftUpperLeg", "leftLowerLeg", "leftFoot", "leftToes", "rightUpperLeg", "rightLowerLeg", "rightFoot", "rightToes", "head", "neck"];

/// Seconds walked: past the walk's fade in and two strides.
const WALKED: f32 = 4.0;

const SWEEP: usize = 120;
const CLOCK: f32 = 1.0 / 30.0;
/// Seconds off, on and off again.
const WORKED: [f32; 3] = [1.5, 3.0, 1.5];
const SWAY: f32 = 0.05;
const SWAY_PERIOD: f32 = 1.2;

/// Steps the puppet as the overlay does, a frame each `CLOCK`, through a toggle or button turned off, on and off again.
fn worked(puppet: &mut Puppet, control: &Control, board: &mut Board, index: usize, renderer: &mut Renderer, head: [f32; 3], frames: &Path) -> Result<(), String> {
    let [x, y] = board.spot(index, [0.5, 0.5]).ok_or("the control left the page")?;
    let [off, on, _] = WORKED.map(|seconds| (seconds / CLOCK).round() as usize);
    let mut pointing = crate::point::Pointing::default();
    puppet.springs.reset();
    for number in 0..(WORKED.iter().sum::<f32>() / CLOCK).round() as usize {
        let (_, controller) = puppet.parameters().ok_or("the menu went away")?;
        let pressed = number == off || number == off + on;
        if pressed && (control.kind == Kind::Toggle || number == off) {
            operate(controller, control, [0.5, 0.5]);
        } else if pressed {
            controller.set(&control.parameter, 0.0);
        }
        board.set_values(puppet.settings());
        let sway = SWAY * (std::f32::consts::TAU * number as f32 * CLOCK / SWAY_PERIOD).sin();
        let stand = Pose::from_axes([1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0], [sway, 0.0, 0.0]);
        let (worlds, body, _) = puppet.step(CLOCK, |_| stand, 1.0, head, &[], 0.0, &mut pointing, std::time::Instant::now(), |_| None);
        let local = facing(stand.apply([0.0, -FLOOR, 0.0]), head).inverse();
        puppet.draw(&worlds, local.mat4() * body);
        let eye = local.apply(head);
        let eyes = [-0.032, 0.032].map(|x| eye_projection([eye[0] + x, eye[1], eye[2]].into(), QUAD / 2.0, QUAD / 2.0));
        renderer.render(&puppet.drawn, eyes, glam::Mat4::IDENTITY, renderer.eye[0])?;
        frame(&left(renderer)?, &board.picture(), board.pixel_of([x, y]), pressed, &frames.join(format!("{number:04}.png")))?;
    }
    Ok(())
}

fn find(controls: &[Control], name: &str) -> Option<Vec<usize>> {
    controls.iter().enumerate().find_map(|(at, control)| match control.kind {
        Kind::Radial | Kind::Toggle | Kind::Button if control.name == name => Some(vec![at]),
        Kind::Submenu => find(&control.controls, name).map(|mut path| { path.insert(0, at); path }),
        _ => None,
    })
}

fn frame(figure: &[u8], board: &crate::board::Canvas, tip: [u32; 2], through: bool, path: &Path) -> Result<(), String> {
    let eye = ((figure.len() / 4) as f64).sqrt() as u32;
    let scale = (eye / board.height).max(1);
    let width = eye + board.width * scale;
    let height = eye.max(board.height * scale);
    let image = image::RgbImage::from_fn(width, height, |x, y| {
        if x < eye {
            if y >= eye { return image::Rgb([30, 30, 30]); }
            let at = ((y * eye + x) * 4) as usize;
            let alpha = figure[at + 3] as f32 / 255.0;
            return image::Rgb([0, 1, 2].map(|channel| ((figure[at + channel] as f32 / 255.0 + 0.12 * (1.0 - alpha)).clamp(0.0, 1.0) * 255.0).round() as u8));
        }
        let (bx, by) = ((x - eye) / scale, y / scale);
        if by >= board.height { return image::Rgb([30, 30, 30]); }
        let near = bx.abs_diff(tip[0]).pow(2) + by.abs_diff(tip[1]).pow(2) <= 25;
        if near { return if through { image::Rgb([255, 214, 90]) } else { image::Rgb([240, 240, 240]) }; }
        let at = ((by * board.width + bx) * 4) as usize;
        image::Rgb([0, 1, 2].map(|channel| board.pixels[at + channel].saturating_add(30 - (30 * board.pixels[at + 3] as u32 / 255) as u8)))
    });
    image.save(path).map_err(|error| format!("{}: {error}", path.display()))
}

fn changed(before: &[u8], after: &[u8]) -> f64 {
    let (mut covered, mut moved) = (0usize, 0usize);
    for (a, b) in before.chunks_exact(4).zip(after.chunks_exact(4)) {
        if a[3] == 0 && b[3] == 0 {
            continue;
        }
        covered += 1;
        moved += a.iter().zip(b).any(|(x, y)| x.abs_diff(*y) > MOVED) as usize;
    }
    if covered == 0 { 0.0 } else { moved as f64 / covered as f64 }
}

fn pair(before: &[u8], after: &[u8], path: &Path) -> Result<(), String> {
    let eye = ((before.len() / 4) as f64).sqrt() as u32;
    let image = image::RgbImage::from_fn(2 * eye, eye, |x, y| {
        let (picture, x) = if x < eye { (before, x) } else { (after, x - eye) };
        let at = ((y * eye + x) * 4) as usize;
        let alpha = picture[at + 3] as f32 / 255.0;
        image::Rgb([0, 1, 2].map(|channel| ((picture[at + channel] as f32 / 255.0 + 0.12 * (1.0 - alpha)).clamp(0.0, 1.0) * 255.0).round() as u8))
    });
    image.save(path).map_err(|error| format!("{}: {error}", path.display()))
}

const RECORDED_DELTA: f32 = 1.0 / 60.0;
/// The tip VRChat adds past a chain's last bone, which a converted file carries as that bone's only child.
const LEAF_TIP: &str = "VRCLeafTipBone";

/// Replays a reference recording of an avatar against the overlay's own runtime, off any headset: the root's motion, each
/// step's parameters at its start frame, the springs' tips and the recording's camera views.
pub fn reference(args: &[String]) -> Result<(), String> {
    let usage = "usage: voice-vr reference <recording-dir> <avatar.vrm> <out-dir>";
    let [recording, file, out] = args else { return Err(usage.into()) };
    let out = PathBuf::from(out);
    std::fs::create_dir_all(out.join("render")).map_err(|error| format!("{}: {error}", out.display()))?;
    let mut meta = serde_json::json!({"runtime": "voice-vr", "avatar": file, "matched": [], "unmatched": [], "notes": []});
    let result = replay_reference(Path::new(recording), file, &out, &mut meta);
    if let Err(error) = &result {
        meta["error"] = error.as_str().into();
    }
    let path = out.join("meta.json");
    std::fs::write(&path, serde_json::to_string_pretty(&meta).unwrap() + "\n").map_err(|error| format!("{}: {error}", path.display()))?;
    result
}

fn replay_reference(recording: &Path, file: &str, out: &Path, meta: &mut serde_json::Value) -> Result<(), String> {
    let table = |name: &str| -> Result<Vec<Vec<String>>, String> {
        let path = recording.join(name);
        let text = std::fs::read_to_string(&path).map_err(|error| format!("{}: {error}", path.display()))?;
        Ok(text.lines().filter(|line| !line.is_empty()).map(|line| line.split('\t').map(str::to_owned).collect()).collect())
    };
    let number = |field: &str| field.trim().parse::<f32>().map_err(|_| format!("not a number: {field}"));
    let frame_of = |field: &str| field.trim().parse::<i64>().map_err(|_| format!("not a frame: {field}"));
    let mut track = Vec::new();
    for row in table("track.tsv")?.iter().skip(1) {
        let transform = |column: usize, name: &str| -> Result<glam::Mat4, String> {
            let values = row.get(column).ok_or(format!("track.tsv: a row without a {name}"))?.split(',').map(number).collect::<Result<Vec<_>, _>>()?;
            let &[x, y, z, qx, qy, qz, qw] = &values[..] else { return Err(format!("track.tsv: {name} {values:?} is not a position and rotation")) };
            Ok(from_unity(Vec3::new(x, y, z), glam::Quat::from_xyzw(qx, qy, qz, qw)))
        };
        track.push((frame_of(&row[0])?, transform(1, "root")?));
    }
    let mut steps: HashMap<i64, Vec<(String, f32)>> = HashMap::new();
    let mut window = (i64::MAX, i64::MIN);
    for row in table("steps.tsv")? {
        let [_, start, frames, _, label, rest @ ..] = &row[..] else { return Err(format!("steps.tsv: short row {row:?}")) };
        let (start, frames) = (frame_of(start)?, frame_of(frames)?);
        match label.as_str() {
            "motion" => window.0 = start,
            "settle" => window.1 = start + frames,
            _ => {}
        }
        for assignment in rest.first().map_or("", String::as_str).split(',').filter(|assignment| !assignment.is_empty()) {
            let (name, value) = assignment.rsplit_once('=').ok_or(format!("steps.tsv: assignment {assignment} has no value"))?;
            steps.entry(start).or_default().push((name.to_owned(), number(value)?));
        }
    }
    let mut renders: HashMap<i64, Vec<String>> = HashMap::new();
    for row in table("renders.tsv")? {
        let [name, frame, ..] = &row[..] else { return Err(format!("renders.tsv: short row {row:?}")) };
        renders.entry(frame_of(frame)?).or_default().push(name.clone());
    }
    let camera: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(recording.join("camera.json")).map_err(|error| format!("camera.json: {error}"))?).map_err(|error| format!("camera.json: {error}"))?;
    let Camera { view, lights, width, height, background } = reference_camera(&camera)?;
    let bytes = std::fs::read(file).map_err(|error| format!("{file}: {error}"))?;
    let model = crate::vrm::Model::parse(&bytes)?;
    let mut core = if model.exporter { Some(Core::new(&bytes, recording)?) } else { None };
    let mut moves: Vec<(i64, String, glam::Mat4)> = Vec::new();
    if core.is_none() {
        let mut humanoid = HashMap::new();
        for row in table("drivers.tsv")?.iter().skip(1) {
            let [path, roles, ..] = &row[..] else { continue };
            for role in roles.split(',').filter_map(|role| role.strip_prefix("humanoid:")) {
                let mut letters = role.chars();
                let first = letters.next().map(|letter| letter.to_ascii_lowercase()).into_iter();
                humanoid.insert(path.clone(), crate::vrm::bone_one(&first.chain(letters).collect::<String>()));
            }
        }
        for row in table("poses.tsv")? {
            let [frame, space, path, values, ..] = &row[..] else { continue };
            let Some(bone) = humanoid.get(path).filter(|_| space == "root") else { continue };
            let values = values.split(',').map(number).collect::<Result<Vec<_>, _>>()?;
            let &[x, y, z, qx, qy, qz, qw, ..] = &values[..] else { return Err(format!("poses.tsv: {values:?} is not a position and rotation")) };
            moves.push((frame_of(frame)?, bone.clone(), from_unity(Vec3::new(x, y, z), glam::Quat::from_xyzw(qx, qy, qz, qw))));
        }
        moves.sort_by_key(|&(frame, ..)| frame);
        let posed: std::collections::HashSet<&str> = moves.iter().map(|(_, bone, _)| bone.as_str()).collect();
        meta["notes"].as_array_mut().unwrap().push(format!("humanoid bones placed as recorded: {}", posed.len()).into());
    }

    let side = height.max(width);
    let gpu = std::rc::Rc::new(Gpu::new(None)?);
    let mut renderer = Renderer::with_lights(gpu, [side; 2], 1.0, lights)?;
    let mut puppet = crate::dressed(crate::Fetched { model, clips: Default::default(), core: None }, file, &mut renderer, &Default::default())?;
    let names: HashMap<String, usize> = (0..puppet.model.nodes()).rev().filter_map(|node| Some((normalized(puppet.model.name(node)?), node))).collect();
    let mut tips = Vec::new();
    for row in table("chains.tsv")?.iter().skip(1) {
        let id = row[0].clone();
        let mut path = id.rsplit(['|', '/']).map(unnumbered);
        let (leaf, parent) = (path.next().unwrap_or_default(), path.next().unwrap_or_default());
        let only_child = || {
            let parent = *names.get(&normalized(parent))?;
            let mut children = (0..puppet.model.nodes()).filter(|&node| puppet.model.parent(node) == Some(parent));
            children.next().filter(|_| children.next().is_none())
        };
        let named = || names.get(&normalized(leaf)).copied();
        let tip = match &core {
            Some(core) => core.tips.iter().find(|tip| tip.name == avatar_core::replay::canonical(&id)).map(|tip| (tip.node, Vec3::from_array(tip.at.to_array()))),
            None => if leaf == LEAF_TIP { only_child().or_else(named) } else { named() }.map(|node| (node, Vec3::ZERO)),
        };
        match tip {
            Some(tip) => {
                meta["matched"].as_array_mut().unwrap().push(id.as_str().into());
                tips.push((id, tip));
            }
            None => meta["unmatched"].as_array_mut().unwrap().push(id.into()),
        }
    }
    let mut listing = String::new();
    if let Some(controls) = puppet.model.controls.as_ref().map(|controls| &controls.menu).or(puppet.model.menu.as_ref().map(|menu| &menu.menu)) {
        list(controls, "", &mut listing);
    }
    let path = out.join("menu.tsv");
    std::fs::write(&path, listing).map_err(|error| format!("{}: {error}", path.display()))?;
    match &puppet.model.menu {
        _ if core.is_some() => meta["notes"].as_array_mut().unwrap().push("driven by avatar-core's evaluator".into()),
        Some(menu) => {
            let defined: Vec<&str> = menu.parameters.iter().map(|parameter| parameter.name.as_str()).collect();
            let renamed = own_build_numbers(&defined, steps.values().flatten().map(|(name, _)| name.as_str()));
            for (name, _) in steps.values_mut().flatten() {
                if let Some(defined) = renamed.get(name.as_str()) {
                    *name = defined.clone();
                }
            }
            meta["notes"].as_array_mut().unwrap().push(format!("stepped parameters set under the avatar's own build number: {}", renamed.len()).into());
            let mut unknown: Vec<&str> = steps.values().flatten().map(|(name, _)| name.as_str()).filter(|name| !defined.contains(name)).collect();
            unknown.sort();
            unknown.dedup();
            if !unknown.is_empty() {
                meta["notes"].as_array_mut().unwrap().push(format!("parameters the avatar's menu lacks, ignored: {}", unknown.join(", ")).into());
            }
        }
        None => meta["notes"].as_array_mut().unwrap().push("no expression menu: assignments ignored".into()),
    }

    let to_root = glam::Mat4::from_quat(puppet.model.facing());
    let mut held: HashMap<String, glam::Mat4> = HashMap::new();
    let mut moved = moves.into_iter().peekable();
    let mut written = String::new();
    let mut track = track.into_iter();
    let mut drew = vec![false; puppet.particles.len()];
    loop {
        let (frame, pose) = match core.as_mut() {
            Some(core) => match core.step(&puppet.model, &mut puppet.drawn.hidden)? {
                Some((frame, pose, moved)) => {
                    puppet.drawn.rematerial(&moved);
                    if !puppet.particles.is_empty() {
                        crate::evaluated::drive_particles(&core.evaluator, &mut puppet.particles);
                        puppet.particles.step(&puppet.model.worlds(&pose), to_root, RECORDED_DELTA);
                    }
                    (frame, pose)
                }
                None => break,
            },
            None => {
                let Some((frame, root)) = track.next() else { break };
                if let Some(controller) = puppet.controller.as_mut() {
                    for (name, value) in steps.get(&frame).into_iter().flatten() {
                        controller.set(name, *value);
                    }
                }
                while let Some((_, bone, at)) = moved.next_if(|&(at, ..)| at <= frame) {
                    held.insert(bone, at);
                }
                let bones: Vec<(&str, glam::Mat4)> = held.iter().map(|(bone, at)| (bone.as_str(), *at)).collect();
                let mut pose = puppet.model.pose(&puppet.standing);
                let idle = puppet.express(&mut pose, 1, RECORDED_DELTA);
                place_recorded(&puppet.model, &mut pose, &bones);
                puppet.settle(&mut pose, root * to_root, &[], RECORDED_DELTA, &idle);
                (frame, pose)
            }
        };
        for (at, drew) in drew.iter_mut().enumerate() {
            *drew |= puppet.particles.shown(at);
        }
        let worlds = puppet.model.worlds(&pose);
        if (window.0..window.1).contains(&frame) {
            for (id, (node, offset)) in &tips {
                let at = to_root.transform_point3(worlds[*node].transform_point3(*offset));
                written.push_str(&format!("{frame}\t{id}\t{}\t{}\t{}\n", -at.x, at.y, at.z));
            }
        }
        let Some(names) = renders.get(&frame) else { continue };
        puppet.changed = puppet.skinned.morph(&pose.weights);
        puppet.draw(&worlds, to_root);
        renderer.render(&puppet.drawn, [Some(view), None], glam::Mat4::IDENTITY, side)?;
        let picture = left(&renderer)?;
        let (left_edge, top) = ((side - width) / 2, (side - height) / 2);
        let image = image::RgbImage::from_fn(width, height, |x, y| {
            let at = (((y + top) * side + x + left_edge) * 4) as usize;
            let cover = picture[at + 3] as f32 / 255.0;
            image::Rgb([0, 1, 2].map(|channel| (picture[at + channel] as f32 + background[channel] * 255.0 * (1.0 - cover)).round().min(255.0) as u8))
        });
        for name in names {
            let path = out.join(name);
            image.save(&path).map_err(|error| format!("{}: {error}", path.display()))?;
        }
    }
    let drawn: Vec<&str> = drew.iter().enumerate().filter(|&(_, &drew)| drew).map(|(at, _)| puppet.model.name(puppet.particles.system(at).node).unwrap_or_default()).collect();
    meta["particles"] = serde_json::json!({"systems": drew.len(), "drawn": drawn});
    let path = out.join("tips.tsv");
    std::fs::write(&path, written).map_err(|error| format!("{}: {error}", path.display()))
}

fn own_build_numbers<'a>(defined: &[&str], stepped: impl Iterator<Item = &'a str>) -> HashMap<String, String> {
    let rest = |name: &str| -> Option<String> {
        let (number, rest) = name.strip_prefix("VF")?.split_once('_')?;
        digits(number).then(|| rest.to_owned())
    };
    let mut by_rest: HashMap<String, Option<&str>> = HashMap::new();
    for &name in defined {
        if let Some(rest) = rest(name) {
            by_rest.entry(rest).and_modify(|only| *only = None).or_insert(Some(name));
        }
    }
    stepped.filter(|name| !defined.contains(name)).filter_map(|name| Some((name.to_owned(), by_rest.get(&rest(name)?).copied().flatten()?.to_owned()))).collect()
}

/// An exporter file replayed through the core: its evaluator fed the recording's script as the core's own `run` feeds it,
/// its output laid over the figure as the overlay lays a live evaluator's.
struct Core {
    replay: avatar_core::replay::Replay,
    evaluator: avatar_core::evaluate::Evaluator,
    targets: crate::evaluated::Targets,
    tips: Vec<avatar_core::replay::Tip>,
}

impl Core {
    fn new(bytes: &[u8], recording: &Path) -> Result<Core, String> {
        Core::with(bytes, |name| std::fs::read_to_string(recording.join(name)).map_err(|error| format!("{name}: {error}")))
    }

    fn with(bytes: &[u8], file: impl Fn(&str) -> Result<String, String>) -> Result<Core, String> {
        let avatar = avatar_core::read(bytes).map_err(|error| format!("{}: {error}", crate::vrm::EXPORTER))?;
        let mut evaluator = avatar_core::evaluate::Evaluator::new(&avatar).map_err(|error| format!("{error:?}"))?;
        let replay = avatar_core::replay::Replay::new(&avatar, &mut evaluator, file)?;
        let nodes = avatar_core::physbones::Nodes::read(&avatar).map_err(|error| format!("{error:?}"))?;
        let tips = avatar_core::replay::tips(&avatar, &nodes, &avatar_core::replay::paths(&avatar, &nodes), &evaluator);
        let targets = crate::evaluated::Targets::new(&avatar, &evaluator, &crate::vrm::material_records::at_rest(&avatar));
        Ok(Core { replay, evaluator, targets, tips })
    }

    /// The next frame's pose, and the materials its clips move; None once the script has ended.
    #[allow(clippy::type_complexity)]
    fn step(&mut self, model: &crate::vrm::Model, hidden: &mut std::collections::HashSet<usize>) -> Result<Option<(i64, crate::vrm::Pose, Vec<(usize, crate::vrm::Material)>)>, String> {
        let Some(frame) = self.replay.step(&mut self.evaluator)? else { return Ok(None) };
        let mut pose = model.rest();
        let moved = self.targets.apply(&self.evaluator, &model.materials, &mut pose, hidden);
        Ok(Some((frame as i64, pose, moved)))
    }
}

struct Camera {
    view: glam::Mat4,
    lights: Lights,
    width: u32,
    height: u32,
    background: [f32; 3],
}

fn camera_floats<const N: usize>(camera: &serde_json::Value, pointer: &str) -> Result<[f32; N], String> {
    let values = camera.pointer(pointer).and_then(serde_json::Value::as_array).ok_or(format!("camera.json: no {pointer}"))?;
    let values: Vec<f32> = values.iter().map(|value| value.as_f64().map(|value| value as f32).filter(|value| value.is_finite()).ok_or(format!("camera.json: {pointer} is not finite numbers"))).collect::<Result<_, _>>()?;
    values.try_into().map_err(|_| format!("camera.json: {pointer} is not {N} numbers"))
}

fn reference_camera(camera: &serde_json::Value) -> Result<Camera, String> {
    let turn = |pointer: &str| -> Result<glam::Quat, String> {
        let [ex, ey, ez] = camera_floats(camera, pointer)?;
        Ok(glam::Quat::from_euler(glam::EulerRot::YXZ, ey.to_radians(), ex.to_radians(), ez.to_radians()))
    };
    let background = camera_floats(camera, "/background")?;
    let (width, height) = (camera["width"].as_u64().ok_or("camera.json: no width")? as u32, camera["height"].as_u64().ok_or("camera.json: no height")? as u32);
    let field = (camera["fov_vertical"].as_f64().ok_or("camera.json: no fov_vertical")? as f32).to_radians();
    let viewer = from_unity(Vec3::from(camera_floats(camera, "/position")?), turn("/rotation_euler")?);
    let (eye, ahead, up) = (viewer.transform_point3(Vec3::ZERO), viewer.transform_vector3(Vec3::Z), viewer.transform_vector3(Vec3::Y));
    let half = (field / 2.0).tan();
    let view = eye_projection(Vec3::Z, half, half).unwrap() * glam::Mat4::from_translation(Vec3::Z) * glam::Mat4::look_to_rh(eye, ahead, up);
    let constant = |name: &str| camera_floats::<4>(camera, &format!("/lighting/ambient_sh/{name}")).map(|[.., constant]| constant);
    let ambient = Vec3::new(constant("unity_SHAr")?, constant("unity_SHAg")?, constant("unity_SHAb")?);
    let lights = Lights { key_direction: -from_unity(Vec3::ZERO, turn("/light_euler")?).transform_vector3(Vec3::Z), key_color: Vec3::from(camera_floats(camera, "/lighting/light_color")?), rim_direction: Vec3::Y, rim_color: Vec3::ZERO, sky: ambient, ground: ambient };
    Ok(Camera { view, lights, width, height, background })
}

/// A VRM 0 figure faces -Z, so a Unity bone's frame reaches its node turned by the figure's facing.
fn place_recorded(model: &crate::vrm::Model, pose: &mut crate::vrm::Pose, recorded: &[(&str, glam::Mat4)]) {
    let facing = glam::Mat4::from_quat(model.facing());
    let placed: Vec<(&str, glam::Mat4)> = recorded.iter().map(|&(bone, from_root)| (bone, facing.inverse() * from_root * facing)).collect();
    model.set_bone_worlds(pose, &placed);
}

/// A transform in Unity's left-handed axes, as the same transform in the overlay's right-handed ones.
fn from_unity(position: Vec3, rotation: glam::Quat) -> glam::Mat4 {
    glam::Mat4::from_rotation_translation(glam::Quat::from_xyzw(rotation.x, -rotation.y, -rotation.z, rotation.w), Vec3::new(-position.x, position.y, position.z))
}

/// Each control's name path, its names joined by `/`, and kind, a submenu before what it holds.
fn list(controls: &[Control], prefix: &str, out: &mut String) {
    for control in controls {
        let path = if prefix.is_empty() { control.name.clone() } else { format!("{prefix}/{}", control.name) };
        out.push_str(&format!("{path}\t{:?}\n", control.kind));
        list(&control.controls, &path, out);
    }
}

/// A recorded path segment without the `#<n>` that tells a later sibling of the same name apart.
fn unnumbered(segment: &str) -> &str {
    segment.rsplit_once('#').filter(|(_, number)| digits(number)).map_or(segment, |(name, _)| name)
}

fn digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|digit| digit.is_ascii_digit())
}

fn normalized(name: &str) -> String {
    name.chars().filter(char::is_ascii_alphanumeric).map(|letter| letter.to_ascii_lowercase()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vrm::tests::Builder;
    use crate::vrm::{Model, Version};
    use glam::{Mat4, Quat, Vec2};

    #[test]
    fn a_own_build_numbers_parameter_reaches_the_one_its_rest_names_once() {
        let defined = ["VF3_Alpha", "VF4_Beta", "VF5_Beta", "Gamma", "VF6_Delta"];
        let renamed = own_build_numbers(&defined, ["VF90_Alpha", "VF91_Beta", "VF92_Gamma", "VF6_Delta", "VF93_Epsilon", "VF_Alpha", "VFx_Alpha"].into_iter());
        assert_eq!(renamed, HashMap::from([("VF90_Alpha".to_owned(), "VF3_Alpha".to_owned())]));
    }

    fn figure(version: Version) -> Model {
        let mut builder = Builder::new(match version {
            Version::One => serde_json::json!({ "VRMC_vrm": { "humanoid": { "humanBones": { "hips": { "node": 1 }, "spine": { "node": 2 }, "head": { "node": 3 } } } } }),
            Version::Zero => serde_json::json!({ "VRM": { "humanoid": { "humanBones": [{ "bone": "hips", "node": 1 }, { "bone": "spine", "node": 2 }, { "bone": "head", "node": 3 }] } } }),
        });
        let position = builder.accessor("VEC3", &[0.0, 0.0, 0.0, 0.1, 0.0, 0.0, 0.0, 0.1, 0.0]);
        builder.set("nodes", serde_json::json!([
            { "mesh": 0, "children": [1] },
            { "translation": [0.0, 0.9, 0.05], "children": [2] },
            { "translation": [0.0, 0.3, 0.0], "rotation": [0.2, 0.1, 0.05, 0.97], "children": [3] },
            { "translation": [0.02, 0.35, -0.04], "rotation": [-0.1, 0.0, 0.08, 0.99] },
        ]));
        builder.set("meshes", serde_json::json!([{ "primitives": [{ "attributes": { "POSITION": position } }] }]));
        Model::parse(&builder.glb()).unwrap()
    }

    /// Unity's pinhole: a left-handed camera looking down its +Z, its euler applied Z, then X, then Y.
    fn unity_pixel(camera: &serde_json::Value, point: Vec3) -> Vec2 {
        let number = |key: &str, index: usize| camera[key][index].as_f64().unwrap() as f32;
        let turn = Quat::from_euler(glam::EulerRot::YXZ, number("rotation_euler", 1).to_radians(), number("rotation_euler", 0).to_radians(), number("rotation_euler", 2).to_radians());
        let local = turn.inverse() * (point - Vec3::new(number("position", 0), number("position", 1), number("position", 2)));
        let focal = camera["height"].as_f64().unwrap() as f32 / 2.0 / (camera["fov_vertical"].as_f64().unwrap() as f32 / 2.0).to_radians().tan();
        let (width, height) = (camera["width"].as_f64().unwrap() as f32, camera["height"].as_f64().unwrap() as f32);
        Vec2::new(width / 2.0 + focal * local.x / local.z, height / 2.0 - focal * local.y / local.z)
    }

    fn replay_pixel(camera: &Camera, point: Vec3) -> Vec2 {
        let side = camera.width.max(camera.height) as f32;
        let at = camera.view.project_point3(point);
        Vec2::new((at.x + 1.0) / 2.0 * side - (side - camera.width as f32) / 2.0, (at.y + 1.0) / 2.0 * side - (side - camera.height as f32) / 2.0)
    }

    fn lighting() -> serde_json::Value {
        let flat = |constant: f32| serde_json::json!([0.0, 0.0, 0.0, constant]);
        serde_json::json!({ "light_color": [1, 1, 1], "ambient_sh": { "unity_SHAr": flat(0.1), "unity_SHAg": flat(0.1), "unity_SHAb": flat(0.1), "unity_SHBr": flat(0.0), "unity_SHBg": flat(0.0), "unity_SHBb": flat(0.0), "unity_SHC": [0, 0, 0, 1] }, "environment": "environment.exr" })
    }

    #[test]
    fn a_camera_records_ambient_light_as_its_probes_constant_term() {
        let mut camera = serde_json::json!({ "position": [0.0, 1.5, 1.36], "rotation_euler": [0, 180, 0], "fov_vertical": 12, "width": 512, "height": 512, "background": [0.5, 0.5, 0.5], "light_euler": [40, 160, 0], "lighting": lighting() });
        camera["lighting"]["ambient_sh"]["unity_SHAg"] = serde_json::json!([0.0, 0.0, 0.0, 0.3]);
        camera["lighting"]["light_color"] = serde_json::json!([2.0, 1.0, 0.5]);
        let lights = reference_camera(&camera).unwrap().lights;
        assert_eq!((lights.sky, lights.ground, lights.key_color), (Vec3::new(0.1, 0.3, 0.1), Vec3::new(0.1, 0.3, 0.1), Vec3::new(2.0, 1.0, 0.5)));
        camera["lighting"]["ambient_sh"]["unity_SHAb"] = serde_json::json!([0.1]);
        assert_eq!(reference_camera(&camera).err().as_deref(), Some("camera.json: /lighting/ambient_sh/unity_SHAb is not 4 numbers"));
    }

    #[test]
    fn a_camera_field_of_any_length_but_three_is_refused_by_name() {
        let camera = serde_json::json!({ "position": [0.0, 1.5, 1.36], "rotation_euler": [0, 180, 0], "fov_vertical": 12, "width": 512, "height": 512, "background": [0.5, 0.5, 0.5], "light_euler": [40, 160, 0], "lighting": lighting() });
        assert!(reference_camera(&camera).is_ok());
        for field in ["/background", "/position", "/rotation_euler", "/light_euler", "/lighting/light_color"] {
            for length in [0, 1, 2, 4] {
                let mut short = camera.clone();
                *short.pointer_mut(field).unwrap() = serde_json::json!(vec![0.5; length]);
                let error = reference_camera(&short).err().unwrap_or_else(|| panic!("{field} of {length} numbers was accepted"));
                assert_eq!(error, format!("camera.json: {field} is not 3 numbers"), "{field} of {length} numbers");
            }
        }
    }

    #[test]
    fn a_replayed_head_is_drawn_where_unitys_camera_drew_the_recorded_one() {
        let mirror = Vec3::new(-1.0, 1.0, 1.0);
        let (head_at, head_turn) = (Vec3::new(0.012, 1.46, -0.016), Quat::from_euler(glam::EulerRot::XYZ, 0.06, -0.12, 0.03));
        let hips = from_unity(Vec3::new(0.0, 0.76, 0.037), Quat::from_rotation_x(-0.02));
        for (camera, version) in [
            (serde_json::json!({ "position": [0.0, 1.5, 1.36], "rotation_euler": [0, 180, 0], "fov_vertical": 12, "width": 512, "height": 512, "background": [0.5, 0.5, 0.5], "light_euler": [40, 160, 0], "lighting": lighting() }), Version::One),
            (serde_json::json!({ "position": [0.4, 1.3, 1.1], "rotation_euler": [4, 200, 2], "fov_vertical": 30, "width": 384, "height": 640, "background": [0.5, 0.5, 0.5], "light_euler": [40, 160, 0], "lighting": lighting() }), Version::Zero),
        ] {
            let model = figure(version);
            let mut pose = model.pose(&model.standing());
            place_recorded(&model, &mut pose, &[("head", from_unity(head_at, head_turn)), ("hips", hips)]);
            let head = model.worlds(&pose)[3];
            let drawn = Mat4::from_quat(model.facing()) * head;
            let replay = reference_camera(&camera).unwrap();
            for offset in [Vec3::ZERO, Vec3::new(0.032, 0.05, 0.07), Vec3::new(-0.032, 0.05, 0.07), Vec3::new(0.0, -0.06, 0.06)] {
                let replayed = replay_pixel(&replay, drawn.transform_point3(model.facing() * (offset * mirror)));
                let unity = unity_pixel(&camera, head_at + head_turn * offset);
                assert!(replayed.distance(unity) < 0.05, "{version:?}: a point {offset} on the head drawn at {replayed}, Unity drew it at {unity}");
            }
        }
    }

    #[test]
    fn an_exporter_file_replays_as_the_core_evaluates_it() {
        let fixture = PathBuf::from(std::env::var("VOICE_VR_EXPORTER_FIXTURE").expect("VOICE_VR_EXPORTER_FIXTURE names avatar-core's synthetic fixture; the Nix check sets it"));
        let fixtures = fixture.parent().unwrap();
        let bytes = std::fs::read(fixtures.join("unity-synthetic.glb")).unwrap();
        let recording = fixtures.join("reference/fixture-animator");
        let file = |name: &str| -> Result<String, String> {
            let gz = std::fs::File::open(recording.join(format!("{name}.gz"))).map_err(|error| format!("{name}: {error}"))?;
            let mut text = String::new();
            std::io::Read::read_to_string(&mut flate2::read::GzDecoder::new(gz), &mut text).map_err(|error| format!("{name}: {error}"))?;
            Ok(text)
        };
        let model = Model::parse(&bytes).unwrap();
        let mut core = Core::with(&bytes, file).unwrap();
        let mut hidden = model.hidden_at_rest();
        let (mut frames, mut first, mut moved) = (0, None, false);
        while frames < 1200 {
            let Some((_, pose, _)) = core.step(&model, &mut hidden).unwrap() else { break };
            frames += 1;
            let worlds = model.worlds(&pose);
            let output = core.evaluator.output();
            for (node, space) in output.space.iter().enumerate() {
                let at = Vec3::from_array(space.translation.to_array());
                assert!((worlds[node].w_axis.truncate() - at).length() < 1e-4, "frame {frames}: node {node} is drawn at {} where the evaluator holds it at {at}", worlds[node].w_axis);
            }
            for (at, &node) in core.evaluator.renderer_nodes().iter().enumerate() {
                assert_eq!(hidden.contains(&(node as usize)), !core.evaluator.shown(at), "frame {frames}: renderer {at}");
            }
            assert!(core.targets.all_reached(), "every blendshape the animator binds reaches a morph target");
            let first = first.get_or_insert_with(|| worlds.clone());
            moved |= first.iter().zip(&worlds).any(|(a, b)| (a.w_axis - b.w_axis).length() > 1e-3);
        }
        assert_eq!(frames, 1200);
        assert!(moved, "the evaluator moves the drawn nodes");
    }
}
