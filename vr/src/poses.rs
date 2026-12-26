//! `voice-vr poses FIGURE ROWS SCRIPT OUT`: the pose the overlay draws `FIGURE` in at each of ROWS, the frames the page
//! steps by (`mover::Row`), as its animator plays SCRIPT and a fingertip on the overlay's board does what a row does to the
//! figure's menu, for `scripts/pose-parity.mjs` to hold the page's beside. OUT holds little-endian f32s, frame by frame: each node's
//! transform by columns, each blendshape's weight, 1 for each node whose renderer is hidden, and each parameter.
//!
//! Where SCRIPT names a `picture`, that file takes the figure as the last row leaves it, drawn as the overlay draws it, for
//! `scripts/picture-parity.mjs` to hold the page's beside: premultiplied RGBA, the top row first.

use std::collections::HashMap;
use std::rc::Rc;

use glam::Mat4;
use serde::Deserialize;
use serde_json::value::RawValue;

use crate::board::{Board, Press};
use crate::menu::{shown, Act};
use crate::motion::{Animator, Clip, Random};
use crate::mover::{Mover, Row};
use crate::render::Renderer;
use crate::vrm::Model;
use crate::vulkan::Gpu;

/// The clips a figure plays, the seed its animator draws from, and what it is told before which frames.
#[derive(Deserialize)]
struct Script {
    clips: HashMap<String, Box<RawValue>>,
    seed: f64,
    cues: Vec<(usize, Cue)>,
    picture: Option<Picture>,
}

/// What is drawn: a square `size` pixels a side, seen by `view` as the page's `viewFrom` writes one.
#[derive(Deserialize)]
struct Picture {
    size: u32,
    view: [f32; 16],
    path: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Cue {
    Sit(bool),
    Sleep(bool),
    Gesture(String),
    Mood(Option<String>),
}

/// How far the fingertip is from the board's face, in front of it and through it.
const AWAY: f32 = 0.05;
const THROUGH: f32 = -0.01;

pub fn run(args: &[String]) -> Result<(), String> {
    let [figure, rows, script, out] = args else { return Err("usage: voice-vr poses FIGURE ROWS SCRIPT OUT".into()) };
    let read = |path: &str| std::fs::read(path).map_err(|error| format!("{path}: {error}"));
    let (model, core) = Model::worn(&read(figure)?)?;
    let mut mover = Mover::new(model, core.ok_or("no figure the core's evaluator moves")?, crate::render::PAGE_HEIGHT)?;
    let mut board = Board::new(1, 0);
    let menu = mover.model.controls.as_ref().map(|controls| controls.menu.clone()).unwrap_or_default();
    board.wear(Some((menu.clone(), Vec::new(), Default::default())), Default::default());
    let mut held = Press::Menu;
    let mut tip = [0.0, 0.0, AWAY];
    let script: Script = serde_json::from_slice(&read(script)?).map_err(|error| format!("{script}: {error}"))?;
    let clips = script.clips.iter().map(|(name, motion)| Ok((name.clone(), Clip::parse(motion.get().as_bytes(), mover.model.rest_hips())?))).collect::<Result<_, String>>()?;
    let mut animator = Animator::new(clips, mover.model.own_expressions(), Random::from_seed(script.seed));
    let rows: Vec<f32> = read(rows)?.chunks_exact(4).map(|bytes| f32::from_le_bytes(bytes.try_into().unwrap())).collect();
    let mut drawing = script.picture.as_ref().map(|picture| {
        let mut renderer = Renderer::new(Rc::new(Gpu::new(None)?), [picture.size; 2], 1.0)?;
        let drawn = renderer.appearance(&mover.model, &mover.skinned)?;
        Ok::<_, String>((renderer, drawn, picture))
    }).transpose()?;
    let mut hidden = mover.model.hidden_at_rest();
    let mut poses: Vec<u8> = Vec::new();
    for (frame, row) in rows.chunks_exact(Row::WIDTH).map(Row).enumerate() {
        for (_, cue) in script.cues.iter().filter(|(at, _)| *at == frame) {
            match cue {
                Cue::Sit(seated) => animator.sit(*seated),
                Cue::Sleep(asleep) => animator.sleep(*asleep),
                Cue::Gesture(name) if animator.gesture(name) => {}
                Cue::Gesture(name) => return Err(format!("frame {frame}: no {name}")),
                Cue::Mood(name) => animator.mood(name.as_deref()),
            }
        }
        let act = row.act();
        let pressed = match act {
            Some(Act::Open(_)) => Some((Press::Menu, [0.5; 2])),
            Some(Act::Back) => Some((Press::Back, [0.5; 2])),
            Some(Act::Defaults) => Some((Press::Defaults, [0.5; 2])),
            Some(Act::Press(index, at)) => Some((Press::Control(index), at)),
            Some(Act::Slide(_) | Act::LetGo) | None => None,
        };
        let spot = |board: &Board, press, at| board.spot(press, at).ok_or_else(|| format!("frame {frame}: the board shows no {press:?}"));
        if let Some((press, at)) = pressed {
            let [x, y] = spot(&board, press, at)?;
            // A press needs the tip drawn back from the last one first.
            let touch = board.touch(Some([x, y, AWAY]));
            board.work(&touch, &mut mover.core);
            (held, tip) = (press, [x, y, THROUGH]);
        } else if let Some(Act::Slide(at)) = act {
            let [x, y] = spot(&board, held, at)?;
            tip = [x, y, THROUGH];
        } else if act.is_some() {
            tip[2] = AWAY;
        }
        let touch = board.touch(Some(tip));
        if pressed.is_some_and(|(press, _)| touch.press != Some(press)) {
            return Err(format!("frame {frame}: the fingertip pressed {:?} in place of {pressed:?}", touch.press));
        }
        board.work(&touch, &mut mover.core);
        board.set_values(shown(&menu, &mover.core));
        let (worlds, body) = row.step(&mut mover, &mut animator, &mut hidden);
        if let Some((_, drawn, _)) = &mut drawing {
            drawn.scene.hidden.clone_from(&hidden);
            drawn.scene.seconds += row.0[0] as f64;
            drawn.rematerial(&mut mover.core.targets.shown);
            drawn.update(&mover.skinned, &worlds, body, &mover.changed);
            drawn.place_particles(&mut mover.particles, body);
        }
        let switched = (0..worlds.len()).map(|node| hidden.contains(&node) as u8 as f32);
        let values = worlds.iter().flat_map(|world| (body * *world).to_cols_array()).chain(mover.pose.weights.values().iter().copied()).chain(switched).chain(mover.core.parameters());
        poses.extend(values.flat_map(f32::to_le_bytes));
    }
    if let Some((mut renderer, drawn, picture)) = drawing {
        renderer.render(&drawn, [Some(Mat4::from_cols_array(&picture.view)), None], Mat4::IDENTITY, picture.size)?;
        std::fs::write(&picture.path, crate::render::left_eye(&renderer.read()?, picture.size)).map_err(|error| format!("{}: {error}", picture.path))?;
    }
    std::fs::write(out, poses).map_err(|error| format!("{out}: {error}"))
}
