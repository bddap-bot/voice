//! `voice-vr poses FIGURE ROWS OUT`: the pose the overlay draws `FIGURE` in at each of ROWS, the frames the page steps
//! by (`mover::Row`), for `scripts/pose-parity.mjs` to hold the page's beside. OUT holds little-endian f32s, frame by
//! frame: each node's transform by columns, each blendshape's weight, and 1 for each node whose renderer is hidden.

use crate::mover::{Mover, Row};
use crate::vrm::Model;

pub fn run(args: &[String]) -> Result<(), String> {
    let [figure, rows, out] = args else { return Err("usage: voice-vr poses FIGURE ROWS OUT".into()) };
    let read = |path: &str| std::fs::read(path).map_err(|error| format!("{path}: {error}"));
    let (model, core) = Model::worn(&read(figure)?)?;
    let mut mover = Mover::new(model, core.ok_or("no figure the core's evaluator moves")?, crate::render::PAGE_HEIGHT)?;
    let faces = mover.model.faces();
    let rows: Vec<f32> = read(rows)?.chunks_exact(4).map(|bytes| f32::from_le_bytes(bytes.try_into().unwrap())).collect();
    let mut hidden = mover.model.hidden_at_rest();
    let mut poses: Vec<u8> = Vec::new();
    for row in rows.chunks_exact(Row::width(faces.len())) {
        let (worlds, body) = Row(row).step(&mut mover, &faces, &mut hidden);
        let switched = (0..worlds.len()).map(|node| hidden.contains(&node) as u8 as f32);
        let values = worlds.iter().flat_map(|world| (body * *world).to_cols_array()).chain(mover.pose.weights.values().iter().copied()).chain(switched);
        poses.extend(values.flat_map(f32::to_le_bytes));
    }
    std::fs::write(out, poses).map_err(|error| format!("{out}: {error}"))
}
