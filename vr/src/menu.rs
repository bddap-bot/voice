//! The worn figure's own menu as a touch works it, on the overlay's board and on the page alike.

use std::collections::HashMap;

use crate::vrm::expressions::{Control, Kind, Parameters};

/// What a touch does in a frame. A place on a control is the share across it and up it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Act {
    /// Opens the menu at its first page, or closes it.
    Open(bool),
    Back,
    /// Sets every parameter to the file's value.
    Defaults,
    /// Presses the shown page's control of this index.
    Press(usize, [f32; 2]),
    /// Drags what is held.
    Slide([f32; 2]),
    LetGo,
}

#[derive(Default)]
pub struct Menu {
    controls: Vec<Control>,
    path: Vec<usize>,
    open: bool,
    /// The button, radial or pad pressed and not let go, with its index on its page and the place last touched on it.
    held: Option<(usize, Control, [f32; 2])>,
    /// What the submenus open at the last `work` hold their parameters at.
    opened: Vec<(String, f32)>,
}

impl Menu {
    pub fn new(controls: Vec<Control>) -> Menu {
        Menu { controls, ..Menu::default() }
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    /// The submenus on the way to the page shown, each by its index on the one before.
    pub fn path(&self) -> &[usize] {
        &self.path
    }

    /// The controls of the page shown.
    pub fn page(&self) -> &[Control] {
        self.path.iter().fold(&self.controls, |controls, &at| &controls[at].controls)
    }

    pub fn held(&self) -> Option<usize> {
        self.held.as_ref().map(|&(index, _, _)| index)
    }

    pub fn turn(&mut self, open: bool) {
        self.open = open;
        self.path.clear();
    }

    /// The shown page's control of this index, whose own page it turns to where it is a submenu.
    pub fn enter(&mut self, index: usize) -> Option<Control> {
        let control = self.page().get(index)?.clone();
        if control.kind == Kind::Submenu {
            self.path.push(index);
        }
        Some(control)
    }

    /// The parameter and value of each submenu open on the way to the page shown.
    fn opened(&self) -> Vec<(String, f32)> {
        let mut controls = &self.controls;
        let mut out = Vec::new();
        for &at in &self.path {
            let control = &controls[at];
            if !control.parameter.is_empty() {
                out.push((control.parameter.clone(), control.value));
            }
            controls = &control.controls;
        }
        out
    }

    /// The parameters held only while touched or open: a held button's or puppet's own and each open submenu's.
    pub fn momentary(&self) -> Vec<String> {
        let held = self.held.iter().map(|(_, control, _)| control.parameter.clone()).filter(|parameter| !parameter.is_empty());
        held.chain(self.opened().into_iter().map(|(parameter, _)| parameter)).collect()
    }

    /// Works a frame's act, if it has one. Any but a slide lets go of what was held. A held radial or pad sets its
    /// parameters each frame, over what the animator writes them, and so does each submenu open on the way to the page
    /// shown, back to 0 once closed.
    pub fn work(&mut self, act: Option<Act>, parameters: &mut dyn Parameters) {
        if !matches!(act, None | Some(Act::Slide(_))) {
            if let Some((_, control, _)) = self.held.take() {
                release(parameters, &control);
            }
        }
        match act {
            Some(Act::Open(open)) => self.turn(open),
            Some(Act::Back) => {
                self.path.pop();
            }
            Some(Act::Defaults) => parameters.reset(),
            Some(Act::Press(index, at)) if self.open => {
                if let Some(control) = self.enter(index) {
                    tracing::info!("menu {:?} {:?} at {at:.2?}", control.kind, control.name);
                    operate(parameters, &control, at);
                    self.held = control.kind.holds().then_some((index, control, at));
                }
            }
            Some(Act::Slide(at)) => {
                if let Some((_, _, place)) = &mut self.held {
                    *place = at;
                }
            }
            Some(Act::Press(..) | Act::LetGo) | None => {}
        }
        if let Some((_, control, at)) = self.held.as_ref().filter(|(_, control, _)| control.kind != Kind::Button) {
            operate(parameters, control, *at);
        }
        let open = self.opened();
        for (parameter, _) in self.opened.iter().filter(|(parameter, _)| !open.iter().any(|(still, _)| still == parameter)) {
            parameters.set(parameter, 0.0);
        }
        for (parameter, value) in &open {
            parameters.set(parameter, *value);
        }
        self.opened = open;
    }
}

/// Sets what pressing `control` at `at` sets: a button or puppet holds its parameter until `release`.
pub fn operate(parameters: &mut dyn Parameters, control: &Control, at: [f32; 2]) {
    let [x, y] = at.map(|share| share.clamp(0.0, 1.0));
    let axis = |at: usize| control.axes.get(at).map_or("", String::as_str);
    match control.kind {
        Kind::Toggle => {
            let on = parameters.get(&control.parameter) == control.value;
            parameters.set(&control.parameter, if on { 0.0 } else { control.value });
        }
        Kind::Button => parameters.set(&control.parameter, control.value),
        Kind::Radial | Kind::TwoAxis | Kind::FourAxis if !control.parameter.is_empty() => parameters.set(&control.parameter, control.value),
        _ => {}
    }
    match control.kind {
        Kind::Radial => parameters.set(axis(0), x),
        Kind::TwoAxis => {
            parameters.set(axis(0), 2.0 * x - 1.0);
            parameters.set(axis(1), 2.0 * y - 1.0);
        }
        Kind::FourAxis => {
            for (at, value) in [2.0 * y - 1.0, 2.0 * x - 1.0, 1.0 - 2.0 * y, 1.0 - 2.0 * x].into_iter().enumerate() {
                parameters.set(axis(at), value.max(0.0));
            }
        }
        _ => {}
    }
}

/// What letting go of a held button or puppet sets: its own parameter back to 0, as VRChat does.
pub fn release(parameters: &mut dyn Parameters, control: &Control) {
    if control.kind.holds() && !control.parameter.is_empty() {
        parameters.set(&control.parameter, 0.0);
    }
}

/// How a control stands by its parameters: whether it is on, and the place on it where a press sets them so.
pub fn standing(control: &Control, value: impl Fn(&str) -> f32) -> (bool, [f32; 2]) {
    let axis = |at: usize| value(control.axes.get(at).map_or("", String::as_str));
    let on = matches!(control.kind, Kind::Toggle | Kind::Button) && !control.parameter.is_empty() && value(&control.parameter) == control.value;
    let at = match control.kind {
        Kind::Radial => [axis(0), 0.5],
        Kind::TwoAxis => [0, 1].map(|at| (axis(at) + 1.0) / 2.0),
        Kind::FourAxis => [(1.0 + axis(1) - axis(3)) / 2.0, (1.0 + axis(0) - axis(2)) / 2.0],
        Kind::Toggle | Kind::Button | Kind::Submenu => [0.5; 2],
    };
    (on, at.map(|share| share.clamp(0.0, 1.0)))
}

/// Each parameter `controls` show, as it stands.
pub fn shown(controls: &[Control], parameters: &dyn Parameters) -> HashMap<String, f32> {
    let mut out = HashMap::new();
    for control in controls {
        match control.kind {
            Kind::Submenu => out.extend(shown(&control.controls, parameters)),
            Kind::Button => {}
            _ => {
                for name in std::iter::once(&control.parameter).chain(&control.axes).filter(|name| !name.is_empty()) {
                    out.insert(name.clone(), parameters.get(name));
                }
            }
        }
    }
    out
}
