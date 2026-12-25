//! `voice-vr poses FIGURE ROWS OUT`: the pose the overlay draws `FIGURE` in at each of ROWS, the frames the page steps
//! by (`mover::Row`), a fingertip on the overlay's board doing what a row does to the figure's menu, for
//! `scripts/pose-parity.mjs` to hold the page's beside. OUT holds little-endian f32s, frame by frame: each node's
//! transform by columns, each blendshape's weight, 1 for each node whose renderer is hidden, and each parameter.

use crate::board::{Board, Press};
use crate::menu::{shown, Act};
use crate::mover::{Mover, Row};
use crate::vrm::Model;

/// How far the fingertip is from the board's face, in front of it and through it.
const AWAY: f32 = 0.05;
const THROUGH: f32 = -0.01;

pub fn run(args: &[String]) -> Result<(), String> {
    let [figure, rows, out] = args else { return Err("usage: voice-vr poses FIGURE ROWS OUT".into()) };
    let read = |path: &str| std::fs::read(path).map_err(|error| format!("{path}: {error}"));
    let (model, core) = Model::worn(&read(figure)?)?;
    let mut mover = Mover::new(model, core.ok_or("no figure the core's evaluator moves")?, crate::render::PAGE_HEIGHT)?;
    let mut board = Board::new(1, 0);
    let menu = mover.model.controls.as_ref().map(|controls| controls.menu.clone()).unwrap_or_default();
    board.wear(Some((menu.clone(), Vec::new(), Default::default())), Default::default());
    let mut held = Press::Menu;
    let mut tip = [0.0, 0.0, AWAY];
    let faces = mover.model.faces();
    let rows: Vec<f32> = read(rows)?.chunks_exact(4).map(|bytes| f32::from_le_bytes(bytes.try_into().unwrap())).collect();
    let mut hidden = mover.model.hidden_at_rest();
    let mut poses: Vec<u8> = Vec::new();
    for (frame, row) in rows.chunks_exact(Row::width(faces.len())).map(Row).enumerate() {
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
        let (worlds, body) = row.step(&mut mover, &faces, &mut hidden);
        let switched = (0..worlds.len()).map(|node| hidden.contains(&node) as u8 as f32);
        let values = worlds.iter().flat_map(|world| (body * *world).to_cols_array()).chain(mover.pose.weights.values().iter().copied()).chain(switched).chain(mover.core.parameters());
        poses.extend(values.flat_map(f32::to_le_bytes));
    }
    std::fs::write(out, poses).map_err(|error| format!("{out}: {error}"))
}
