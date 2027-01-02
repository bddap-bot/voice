use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use glam::Vec3;

use crate::board::{Board, Press};
use crate::menu::{operate, release};
use crate::placement::{facing, Pose};
use crate::openvr::{Overlay, Runtime};
use crate::relay::{Relay, Token};
use crate::render::{eye_projection, Lights, Renderer, PAGE_HEIGHT};
use crate::settings::Settings;
use crate::vrm::expressions::{Control, Kind};
use crate::vulkan::{Flat, Gpu};
use crate::{load, Puppet, DELTA, FLOOR, HEIGHT, QUAD, SETTLE};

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
    let catalog = Relay::connect(token, &cache)?.catalog()?;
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
        let mut puppet = load(&mut Relay::connect(token, &cache)?, &avatar.id, &mut renderer, &configuration)?;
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
                settings.keep(&avatar.id, puppet.mover.kept(&[]).ok_or("the menu went away")?)?;
                let values = puppet.settings();
                let mut again = load(&mut Relay::connect(token, &cache)?, &avatar.id, &mut renderer, &Settings::read(&pictures).of(&avatar.id))?;
                let worn = still(&mut again, &mut renderer, &mut figure, runtime, head)?;
                let differs = changed(&after, &worn);
                let kept = again.settings();
                let mut parameters: Vec<_> = values.iter().filter(|&(name, before)| kept.get(name) != Some(before)).map(|(name, before)| serde_json::json!({"name": name, "before": before, "after": kept.get(name)})).collect();
                parameters.sort_by_key(|parameter| parameter["name"].to_string());
                let line = serde_json::json!({"avatar": avatar.id, "rewear": path, "differs": differs, "parametersChanged": parameters, "hiddenBefore": puppet.drawn.scene.hidden, "hiddenAfter": again.drawn.scene.hidden});
                println!("{line}");
                lines.push(line.to_string());
                pair(&after, &worn, &pictures.join(format!("rewear-{number:03}.png")))?;
            }
        }
        let mut kept = load(&mut Relay::connect(token, &cache)?, &avatar.id, &mut renderer, &Settings::read(&pictures).of(&avatar.id))?;
        let before = still(&mut kept, &mut renderer, &mut figure, runtime, head)?;
        kept.parameters().ok_or("the menu went away")?.1.reset();
        settings.forget(&avatar.id)?;
        let after = still(&mut kept, &mut renderer, &mut figure, runtime, head)?;
        let worn = still(&mut load(&mut Relay::connect(token, &cache)?, &avatar.id, &mut renderer, &Settings::read(&pictures).of(&avatar.id))?, &mut renderer, &mut figure, runtime, head)?;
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
        board.enter(at);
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
    // The evaluator poses what the animator plays: a still one, so two stills differ only by what the menu moved.
    puppet.animator = crate::motion::Animator::new(HashMap::new(), Vec::new(), crate::motion::Random(0));
    let mut pointing = crate::point::Pointing::default();
    let mut stepped = None;
    for _ in 0..settle.max(1) {
        stepped = Some(puppet.step(DELTA, |_| stand, 1.0, head, &[], Default::default(), &mut pointing, std::time::Instant::now(), |_| None));
    }
    let (worlds, body, _) = stepped.expect("a still settles at least a frame");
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
    let mut puppet = crate::worn(&bytes, file, &mut renderer)?;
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
            board.enter(at);
        }
        let index = *path.last().unwrap();
        let control = board.enter(index).ok_or("the control left the page")?;
        if control.kind != Kind::Radial {
            worked(&mut puppet, &control, &mut board, index, &mut renderer, head, &frames)?;
            println!("{name}: {}", frames.display());
            continue;
        }
        let mut tips: Vec<(f32, f32)> = (0..10).map(|step| (0.05, 0.05 - 0.005 * step as f32)).collect();
        tips.extend((0..=SWEEP).map(|step| (0.05 + 0.9 * step as f32 / SWEEP as f32, -0.01)));
        tips.extend((0..10).map(|step| (0.95, -0.01 + 0.006 * step as f32)));
        for (number, (share, depth)) in tips.into_iter().enumerate() {
            let [x, y] = board.spot(Press::Control(index), [share, 0.5]).ok_or("the radial left the page")?;
            let touch = board.touch(Some([x, y, depth]));
            board.work(&touch, &mut puppet.mover.core);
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
/// from `--eye` in the hand-held puppet's frame, with each kept frame's humanoid bone and PhysBone tip places.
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
    let mut puppet = crate::worn(&bytes, file, &mut renderer)?;
    let mut pointing = crate::point::Pointing::default();
    let stand = Pose::from_axes([1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0], [0.0; 3]);
    let local = facing(stand.apply([0.0, -FLOOR, 0.0]), head).inverse();
    let eye = local.apply(head);
    let eyes = [-0.032, 0.032].map(|x| eye_projection([eye[0] + x, eye[1], eye[2]].into(), QUAD / 2.0, QUAD / 2.0));
    puppet.animator.walk(true);
    let create = |name: &str| std::fs::File::create(frames.join(name)).map(std::io::BufWriter::new).map_err(|error| format!("{}: {error}", frames.join(name).display()));
    let mut points = create("points.tsv")?;
    let steps = (WALKED / DELTA).round() as usize;
    for number in 0..steps {
        let (worlds, body, _) = puppet.step(DELTA, |_| stand, 1.0, head, &[], Default::default(), &mut pointing, std::time::Instant::now(), |_| None);
        if number % 3 != 0 {
            continue;
        }
        let springs = puppet.spring_motion(&worlds).into_iter().map(|(_, name, _, at)| (name, at));
        for (name, at) in puppet.mover.model.humanoid_points(&worlds, &WALKERS).into_iter().map(|(name, at)| (name.to_owned(), at)).chain(springs) {
            writeln!(points, "{}\t{name}\t{}\t{}\t{}", number / 3, at.x, at.y, at.z).map_err(|error| format!("points.tsv: {error}"))?;
        }
        puppet.draw(&worlds, local.mat4() * body);
        renderer.render(&puppet.drawn, eyes, glam::Mat4::IDENTITY, renderer.eye[0])?;
        let figure = left(&renderer)?;
        let side = ((figure.len() / 4) as f64).sqrt() as u32;
        let path = frames.join(format!("{:04}.png", number / 3));
        image::RgbaImage::from_raw(side, side, figure).ok_or("the eye's image is not square")?.save(&path).map_err(|error| format!("{}: {error}", path.display()))?;
    }
    points.flush().map_err(|error| format!("{}: {error}", frames.display()))?;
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
    let [x, y] = board.spot(Press::Control(index), [0.5, 0.5]).ok_or("the control left the page")?;
    let [off, on, _] = WORKED.map(|seconds| (seconds / CLOCK).round() as usize);
    let mut pointing = crate::point::Pointing::default();
    for number in 0..(WORKED.iter().sum::<f32>() / CLOCK).round() as usize {
        let (_, controller) = puppet.parameters().ok_or("the menu went away")?;
        let pressed = number == off || number == off + on;
        if pressed && (control.kind == Kind::Toggle || number == off) {
            operate(controller, control, [0.5, 0.5]);
        } else if pressed {
            release(controller, control);
        }
        board.set_values(puppet.settings());
        let sway = SWAY * (std::f32::consts::TAU * number as f32 * CLOCK / SWAY_PERIOD).sin();
        let stand = Pose::from_axes([1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0], [sway, 0.0, 0.0]);
        let (worlds, body, _) = puppet.step(CLOCK, |_| stand, 1.0, head, &[], Default::default(), &mut pointing, std::time::Instant::now(), |_| None);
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

/// Replays a reference recording of an avatar against the overlay's own runtime, off any headset: the root's motion, each
/// frame's parameters, the springs' tips and the recording's camera views.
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
    let frame_of = |field: &str| field.trim().parse::<i64>().map_err(|_| format!("not a frame: {field}"));
    let mut window = (i64::MAX, i64::MIN);
    for row in table("steps.tsv")? {
        let [_, start, frames, _, label, ..] = &row[..] else { return Err(format!("steps.tsv: short row {row:?}")) };
        let (start, frames) = (frame_of(start)?, frame_of(frames)?);
        match label.as_str() {
            "motion" => window.0 = start,
            "settle" => window.1 = start + frames,
            _ => {}
        }
    }
    // Each rendered frame's pictures and what Unity's clock read then.
    let mut renders: HashMap<i64, (f64, Vec<String>)> = HashMap::new();
    for row in table("renders.tsv")? {
        let [name, frame, _, _, _, seconds, ..] = &row[..] else { return Err(format!("renders.tsv: short row {row:?}")) };
        let seconds = seconds.trim().parse().map_err(|_| format!("renders.tsv: not a time: {seconds}"))?;
        renders.entry(frame_of(frame)?).or_insert((seconds, Vec::new())).1.push(name.clone());
    }
    let camera: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(recording.join("camera.json")).map_err(|error| format!("camera.json: {error}"))?).map_err(|error| format!("camera.json: {error}"))?;
    let Camera { view, lights, width, height, background, scene_cube } = reference_camera(&camera)?;
    let bytes = std::fs::read(file).map_err(|error| format!("{file}: {error}"))?;
    let mut core = Core::new(&bytes, recording)?;
    let side = height.max(width);
    let gpu = std::rc::Rc::new(Gpu::new(None)?);
    let mut renderer = Renderer::of_recording(gpu, [side; 2], 1.0, lights)?;
    let mut puppet = crate::worn(&bytes, file, &mut renderer)?;
    drop(bytes);
    // Poiyomi reflects the scene's cube where it holds two texels or more and the material is not forced to its own.
    if let Some(material) = puppet.mover.model.looks.reflects_scene.filter(|_| scene_cube[0] * scene_cube[1] >= 2) {
        return Err(format!("the scene's reflection cube is {}x{} texels, which Poiyomi reflects on material {material} in place of its own, and the overlay draws only its own", scene_cube[0], scene_cube[1]));
    }
    let mut tips = Vec::new();
    for row in table("chains.tsv")?.iter().skip(1) {
        let id = row[0].clone();
        let tip = core.tips.iter().find(|tip| tip.name == avatar_core::replay::canonical(&id)).map(|tip| (tip.node, Vec3::from_array(tip.at.to_array())));
        match tip {
            Some(tip) => {
                meta["matched"].as_array_mut().unwrap().push(id.as_str().into());
                tips.push((id, tip));
            }
            None => meta["unmatched"].as_array_mut().unwrap().push(id.into()),
        }
    }
    let mut listing = String::new();
    if let Some(controls) = puppet.mover.model.controls.as_ref().map(|controls| &controls.menu) {
        list(controls, "", &mut listing);
    }
    let path = out.join("menu.tsv");
    std::fs::write(&path, listing).map_err(|error| format!("{}: {error}", path.display()))?;
    meta["notes"].as_array_mut().unwrap().push("driven by avatar-core's evaluator".into());

    let mut written = String::new();
    let mut drew = vec![false; puppet.mover.particles.systems().len()];
    loop {
        let Some((frame, pose)) = core.step(&puppet.mover.model, &mut puppet.mover.core.targets, &mut puppet.drawn.scene.hidden)? else { break };
        puppet.drawn.rematerial(&mut puppet.mover.core.targets.shown);
        puppet.mover.particles.take(&core.evaluator);
        for shown in &puppet.mover.particles.shown {
            drew[shown.system] = true;
        }
        let worlds = puppet.mover.model.worlds(&pose);
        if (window.0..window.1).contains(&frame) {
            for (id, (node, offset)) in &tips {
                let at = worlds[*node].transform_point3(*offset);
                written.push_str(&format!("{frame}\t{id}\t{}\t{}\t{}\n", -at.x, at.y, at.z));
            }
        }
        let Some((seconds, names)) = renders.get(&frame) else { continue };
        puppet.drawn.scene.seconds = *seconds;
        let mover = &mut puppet.mover;
        mover.changed = mover.bends.morph(&mut mover.skinned, &pose.weights, &core.evaluator, &worlds);
        puppet.draw(&worlds, glam::Mat4::IDENTITY);
        renderer.render(&puppet.drawn, [Some(view), None], glam::Mat4::IDENTITY, side)?;
        let picture = left(&renderer)?;
        let (left_edge, top) = ((side - width) / 2, (side - height) / 2);
        let image = image::RgbImage::from_fn(width, height, |x, y| {
            let at = (((y + top) * side + x + left_edge) * 4) as usize;
            image::Rgb(over_backdrop(picture[at..at + 4].try_into().unwrap(), background))
        });
        for name in names {
            let path = out.join(name);
            image.save(&path).map_err(|error| format!("{}: {error}", path.display()))?;
        }
    }
    let drawn: Vec<&str> = drew.iter().enumerate().filter(|&(_, &drew)| drew).map(|(at, _)| puppet.mover.model.name(puppet.mover.particles.systems()[at].node).unwrap_or_default()).collect();
    meta["particles"] = serde_json::json!({"systems": drew.len(), "drawn": drawn});
    let path = out.join("tips.tsv");
    std::fs::write(&path, written).map_err(|error| format!("{}: {error}", path.display()))
}

/// A texel of premultiplied light over `background`, both encoded in sRGB, laid over it in linear light as Unity blends.
fn over_backdrop([red, green, blue, cover]: [u8; 4], background: [f32; 3]) -> [u8; 3] {
    use avatar_core::srgb::{decode, encode};
    let light = [red, green, blue];
    [0, 1, 2].map(|channel| (encode(decode(light[channel] as f32 / 255.0) + decode(background[channel]) * (1.0 - cover as f32 / 255.0)).min(1.0) * 255.0).round() as u8)
}

/// An exporter file replayed through the core: its evaluator fed the recording's script as the core's own `run` feeds it,
/// its output laid over the figure by the live evaluator's targets.
struct Core {
    replay: avatar_core::replay::Replay,
    evaluator: avatar_core::evaluate::Evaluator,
    tips: Vec<avatar_core::replay::Tip>,
}

impl Core {
    fn new(bytes: &[u8], recording: &Path) -> Result<Core, String> {
        Core::with(bytes, |name| std::fs::read_to_string(recording.join(name)).map_err(|error| format!("{name}: {error}")))
    }

    fn with(bytes: &[u8], file: impl Fn(&str) -> Result<String, String>) -> Result<Core, String> {
        let avatar = crate::vrm::core_avatar(bytes)?;
        let mut evaluator = avatar_core::evaluate::Evaluator::new(&avatar).map_err(|error| format!("{error:?}"))?;
        let replay = avatar_core::replay::Replay::new(&avatar, &mut evaluator, file)?;
        let nodes = avatar_core::physbones::Nodes::read(&avatar).map_err(|error| format!("{error:?}"))?;
        let tips = avatar_core::replay::tips(&avatar, &nodes, &avatar_core::replay::paths(&avatar, &nodes), &evaluator);
        Ok(Core { replay, evaluator, tips })
    }

    /// The next frame and its pose, laid over the figure by `targets`; None once the script has ended.
    fn step(&mut self, model: &crate::vrm::Model, targets: &mut crate::evaluated::Targets, hidden: &mut std::collections::HashSet<usize>) -> Result<Option<(i64, crate::vrm::Pose)>, String> {
        let Some(frame) = self.replay.step(&mut self.evaluator)? else { return Ok(None) };
        let mut pose = model.rest();
        targets.apply(&self.evaluator, &mut pose, hidden);
        Ok(Some((frame as i64, pose)))
    }
}

struct Camera {
    view: glam::Mat4,
    lights: Lights,
    width: u32,
    height: u32,
    background: [f32; 3],
    /// The texels across and down each face of the reflection cube the scene hands the figure's materials.
    scene_cube: [u64; 2],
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
    let size = camera.pointer("/lighting/reflection/size").and_then(serde_json::Value::as_array).ok_or("camera.json: no /lighting/reflection/size")?;
    let scene_cube: [u64; 2] = size.iter().map(serde_json::Value::as_u64).collect::<Option<Vec<_>>>().and_then(|size| size.try_into().ok()).ok_or("camera.json: /lighting/reflection/size is not 2 whole numbers")?;
    // A recording older than its record draws what the reference's probe recorded.
    let (unassigned_reflection, unassigned_cube_map) = match camera.pointer("/lighting/unassigned_cube") {
        None => (Lights::PAGE.unassigned_reflection, Lights::PAGE.unassigned_cube_map),
        Some(_) => (Vec3::from(camera_floats(camera, "/lighting/unassigned_cube/decoded")?), glam::Vec4::from(camera_floats(camera, "/lighting/unassigned_cube/sampled")?)),
    };
    let lights = Lights {
        key_direction: -from_unity(Vec3::ZERO, turn("/light_euler")?).transform_vector3(Vec3::Z),
        key_color: Vec3::from(camera_floats(camera, "/lighting/light_color")?),
        rim_direction: Vec3::Y,
        rim_color: Vec3::ZERO,
        sky: ambient,
        ground: ambient,
        unassigned_reflection,
        unassigned_cube_map,
    };
    Ok(Camera { view, lights, width, height, background, scene_cube })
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vrm::Model;

    fn lighting() -> serde_json::Value {
        let flat = |constant: f32| serde_json::json!([0.0, 0.0, 0.0, constant]);
        serde_json::json!({ "light_color": [1, 1, 1], "ambient_sh": { "unity_SHAr": flat(0.1), "unity_SHAg": flat(0.1), "unity_SHAb": flat(0.1), "unity_SHBr": flat(0.0), "unity_SHBg": flat(0.0), "unity_SHBb": flat(0.0), "unity_SHC": [0, 0, 0, 1] }, "environment": "environment.exr", "reflection": { "size": [1, 1], "levels": ["environment.exr"] } })
    }

    #[test]
    fn a_see_through_texel_lies_over_the_backdrop_in_linear_light() {
        assert_eq!(over_backdrop([0, 0, 0, 0], [0.5, 0.25, 0.0]), [128, 64, 0], "nothing drawn leaves the backdrop");
        assert_eq!(over_backdrop([10, 20, 30, 255], [0.5; 3]), [10, 20, 30], "an opaque texel hides it");
        // 0.5 is 0.2140 linear; half of it encodes to 0.3625, and with the light of 188, 0.5029 linear, to 0.8023.
        assert_eq!(over_backdrop([0, 188, 255, 128], [0.5; 3]), [92, 205, 255]);
    }

    #[test]
    fn a_camera_records_the_scene_reflection_cube_size_in_whole_texels() {
        let mut camera = serde_json::json!({ "position": [0.0, 1.5, 1.36], "rotation_euler": [0, 180, 0], "fov_vertical": 12, "width": 512, "height": 512, "background": [0.5, 0.5, 0.5], "light_euler": [40, 160, 0], "lighting": lighting() });
        assert_eq!(reference_camera(&camera).unwrap().scene_cube, [1, 1]);
        for size in [serde_json::json!([0.5, 3]), serde_json::json!([-1, 4]), serde_json::json!([2])] {
            camera["lighting"]["reflection"]["size"] = size.clone();
            assert_eq!(reference_camera(&camera).err().as_deref(), Some("camera.json: /lighting/reflection/size is not 2 whole numbers"), "{size}");
        }
        camera["lighting"].as_object_mut().unwrap().remove("reflection");
        assert_eq!(reference_camera(&camera).err().as_deref(), Some("camera.json: no /lighting/reflection/size"));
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
    fn a_camera_records_what_poiyomi_reads_from_a_cube_a_material_names_none_of() {
        let mut camera = serde_json::json!({ "position": [0.0, 1.5, 1.36], "rotation_euler": [0, 180, 0], "fov_vertical": 12, "width": 512, "height": 512, "background": [0.5, 0.5, 0.5], "light_euler": [40, 160, 0], "lighting": lighting() });
        let lights = reference_camera(&camera).unwrap().lights;
        assert_eq!((lights.unassigned_reflection, lights.unassigned_cube_map), (Lights::PAGE.unassigned_reflection, Lights::PAGE.unassigned_cube_map), "a recording without the record reads what the probe recorded");
        camera["lighting"]["unassigned_cube"] = serde_json::json!({ "size": [1, 1], "mip_levels": 1, "hdr": [1, 1, 0, 0], "sampled": [0.1, 0.2, 0.3, 0.4], "decoded": [0.5, 0.6, 0.7] });
        let lights = reference_camera(&camera).unwrap().lights;
        assert_eq!((lights.unassigned_reflection, lights.unassigned_cube_map), (Vec3::new(0.5, 0.6, 0.7), glam::Vec4::new(0.1, 0.2, 0.3, 0.4)));
        camera["lighting"]["unassigned_cube"]["sampled"] = serde_json::json!([0.1, 0.2, 0.3]);
        assert_eq!(reference_camera(&camera).err().as_deref(), Some("camera.json: /lighting/unassigned_cube/sampled is not 4 numbers"));
        camera["lighting"]["unassigned_cube"].as_object_mut().unwrap().remove("decoded");
        assert_eq!(reference_camera(&camera).err().as_deref(), Some("camera.json: no /lighting/unassigned_cube/decoded"));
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
    fn an_exporter_file_replays_as_the_core_evaluates_it() {
        let fixture = crate::vrm::tests::fixture_path();
        let fixtures = fixture.parent().unwrap();
        let bytes = crate::vrm::tests::unity_fixture();
        let recording = fixtures.join("reference/fixture-animator");
        let file = |name: &str| -> Result<String, String> {
            let gz = std::fs::File::open(recording.join(format!("{name}.gz"))).map_err(|error| format!("{name}: {error}"))?;
            let mut text = String::new();
            std::io::Read::read_to_string(&mut flate2::read::GzDecoder::new(gz), &mut text).map_err(|error| format!("{name}: {error}"))?;
            Ok(text)
        };
        let (model, live) = Model::worn(&bytes).unwrap();
        let mut core = Core::with(&bytes, file).unwrap();
        let avatar = crate::vrm::core_avatar(&bytes).unwrap();
        let mut targets = live.unwrap().targets;
        assert!(targets.all_reached(), "every blendshape the animator binds reaches a morph target");
        // What Unity held each material property a clip moves, and each material slot, at, by frame.
        let values = file("values.tsv").unwrap();
        let mut recorded: std::collections::HashMap<i64, Vec<(&str, &str, &str)>> = std::collections::HashMap::new();
        for line in values.lines() {
            let mut cells = line.split('\t');
            let (Some(frame), Some(name), Some(value)) = (cells.next(), cells.next(), cells.next()) else { continue };
            let Some((kind, rest)) = name.split_once(':').filter(|(kind, _)| matches!(*kind, "mat" | "slot")) else { continue };
            recorded.entry(frame.parse().unwrap()).or_default().push((kind, rest, value));
        }
        let node = |path: &str| avatar.model.renderers.iter().map(|renderer| renderer.node.0 as usize).find(|&node| avatar.gltf["nodes"][node]["name"] == path.rsplit('/').next().unwrap()).unwrap();
        // Past every colour the recording's radial sweeps and the slot it swaps and swaps back.
        const FRAMES: usize = 2100;
        let mut held = std::collections::BTreeMap::new();
        let (mut colours, mut filled) = (std::collections::HashSet::new(), std::collections::HashSet::new());
        let mut hidden = model.hidden_at_rest();
        let (mut frames, mut first, mut moved) = (0, None, false);
        while frames < FRAMES {
            let Some((frame, pose)) = core.step(&model, &mut targets, &mut hidden).unwrap() else { break };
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
            for (kind, name, value) in recorded.remove(&frame).into_iter().flatten() {
                held.insert((kind, name), value);
            }
            for (&(kind, name), &value) in &held {
                let (path, last) = name.rsplit_once(':').unwrap();
                let node = node(path);
                let slots = &avatar.model.renderers.iter().find(|renderer| renderer.node.0 as usize == node).unwrap().materials;
                let of = |slot: usize| targets.shown.slots.get(&(node, slot)).copied().unwrap_or(slots[slot].0 as usize);
                if kind == "slot" {
                    filled.insert((name, value));
                    assert_eq!(avatar.gltf["materials"][of(last.parse().unwrap())]["name"], value, "frame {frame}: slot {name}");
                    continue;
                }
                assert_eq!(last, "_Color", "the fixture's clips move a colour alone");
                let expected: Vec<f32> = value.split(',').map(|value| value.parse().unwrap()).collect();
                colours.insert([0, 1, 2].map(|k| (expected[k] * 100.0).round() as i32));
                for slot in 0..slots.len() {
                    let drawn = targets.shown.materials.iter().find(|(at, _)| *at == of(slot)).expect("a moved material is shown").1.base;
                    let expected = [0, 1, 2].map(|k| crate::vrm::srgb_to_linear(expected[k])).into_iter().chain([expected[3]]);
                    assert!(drawn.iter().zip(expected).all(|(a, b)| (a - b).abs() < 1e-3 * b.abs().max(1.0)), "frame {frame}: slot {slot} draws {drawn:?} where Unity held {value}");
                }
            }
            let first = first.get_or_insert_with(|| worlds.clone());
            moved |= first.iter().zip(&worlds).any(|(a, b)| (a.w_axis - b.w_axis).length() > 1e-3);
        }
        assert_eq!(frames, FRAMES);
        assert!(moved, "the evaluator moves the drawn nodes");
        assert_eq!((colours.len(), filled.iter().filter(|(name, _)| *name == "Body:0").count()), (4, 2), "the colours and the materials the recording's clips give the body");
    }
}
