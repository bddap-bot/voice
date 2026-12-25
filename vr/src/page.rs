//! The page's figure: the modules that move the overlay's, built for WebAssembly. JavaScript calls the functions below,
//! which hold the one figure the page shows and hand back places in their memory.
#![cfg(target_arch = "wasm32")]
// Its modules hold what only the overlay calls.
#![allow(dead_code)]

mod builtins;
mod drawing;
mod evaluated;
mod gaze;
mod menu;
mod motion;
mod mover;
mod vrm;
mod webgl;

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::Ordering;

use glam::Mat4;
use drawing::PAGE_HEIGHT;
use menu::Menu;
use mover::{Mover, Row};
use vrm::expressions::{Control, Kind, Parameters};
use vrm::{Bone, Model};
use webgl::{Screen, Shown};

struct Page {
    mover: Mover,
    menu: Menu,
    /// How each control of the page its open menu shows stood once the last step had worked it, before the animator ran.
    standing: Vec<(bool, [f32; 2])>,
    parameters: Vec<f32>,
    faces: Vec<String>,
    /// What JavaScript writes before a step, as a `Row`.
    input: Vec<f32>,
    /// Its nodes' transforms in its own space, where its body stands, and the two as one.
    worlds: Vec<Mat4>,
    body: Mat4,
    placed: Vec<Mat4>,
    screen: Screen,
    view: Mat4,
}

#[link(wasm_import_module = "page")]
extern "C" {
    /// Takes the words of what a figure's picture is made from, while the memory they name lasts.
    fn made(at: *const u8, length: usize);
}

/// Leaves nothing in what is freed while a figure is read, so that a copy of its memory can leave out the pages only its
/// reading used.
mod clearing {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::sync::atomic::{AtomicBool, Ordering};

    pub static READING: AtomicBool = AtomicBool::new(false);

    struct Clearing;

    #[global_allocator]
    static ALLOCATOR: Clearing = Clearing;

    unsafe impl GlobalAlloc for Clearing {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            System.alloc(layout)
        }

        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            System.alloc_zeroed(layout)
        }

        unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
            if READING.load(Ordering::Relaxed) {
                at.write_bytes(0, layout.size());
            }
            System.dealloc(at, layout);
        }
    }
}

thread_local! {
    static PAGE: RefCell<Option<Page>> = const { RefCell::new(None) };
    /// The last words handed back, apart from the figure so that a panic can leave its own while the figure is borrowed.
    static TEXT: RefCell<String> = const { RefCell::new(String::new()) };
}

fn with<T>(run: impl FnOnce(&mut Page) -> T) -> T {
    PAGE.with_borrow_mut(|page| run(page.as_mut().expect("a figure is loaded")))
}

fn say(words: String) -> usize {
    TEXT.set(words);
    text()
}

/// Where the last words are: a fault's, or a panic's after WebAssembly has trapped.
#[no_mangle]
pub extern "C" fn text() -> usize {
    TEXT.with_borrow(|text| text.as_ptr() as usize)
}

#[no_mangle]
pub extern "C" fn text_length() -> usize {
    TEXT.with_borrow(String::len)
}

/// `length` bytes for JavaScript to write a file into, which `load` or `restore` takes.
#[no_mangle]
pub extern "C" fn reserve(length: usize) -> *mut u8 {
    Box::into_raw(vec![0u8; length].into_boxed_slice()) as *mut u8
}

fn loaded(bytes: Box<[u8]>) -> Result<Page, String> {
    let (model, core) = Model::worn(&bytes)?;
    drop(bytes);
    let core = core.ok_or("no figure the core's evaluator moves")?;
    let mut mover = Mover::new(model, core, PAGE_HEIGHT)?;
    let screen = Screen::new(&mover, |words| unsafe { made(words.as_ptr(), words.len()) })?;
    mover.let_images_go();
    let menu = Menu::new(mover.model.controls.as_ref().map_or_else(Vec::new, |controls| controls.menu.clone()));
    let faces = mover.model.faces();
    let input = vec![0.0; Row::width(faces.len())];
    Ok(Page { mover, menu, standing: Vec::new(), parameters: Vec::new(), faces, input, worlds: Vec::new(), body: Mat4::IDENTITY, placed: Vec::new(), screen, view: Mat4::IDENTITY })
}

/// Reads the file `reserve` made room for as the figure shown, handing the page what its picture is made from. Zero, or
/// where a fault's words are.
///
/// # Safety
/// `bytes` and `length` are one `reserve`'s, not loaded before.
#[no_mangle]
pub unsafe extern "C" fn load(bytes: *mut u8, length: usize) -> usize {
    std::panic::set_hook(Box::new(|panic| {
        say(panic.to_string());
    }));
    PAGE.set(None);
    clearing::READING.store(true, Ordering::Relaxed);
    let page = loaded(Box::from_raw(std::ptr::slice_from_raw_parts_mut(bytes, length)));
    clearing::READING.store(false, Ordering::Relaxed);
    match page {
        Ok(page) => {
            PAGE.set(Some(page));
            0
        }
        Err(fault) => say(fault),
    }
}

/// Where JavaScript writes the view and projection `frame` draws by, four columns of four.
#[no_mangle]
pub extern "C" fn view() -> *mut Mat4 {
    with(|page| &mut page.view as *mut Mat4)
}

/// Where what draws the figure as the last step left it is.
#[no_mangle]
pub extern "C" fn frame() -> *const Shown {
    with(|page| page.screen.frame(&mut page.mover, &page.worlds, page.body, page.view))
}

/// Each of `controls`: its name, kind and icon, what each value of a radial's parameter shows, and a submenu's own.
fn described(controls: &[Control], strips: &HashMap<String, Vec<[u8; 4]>>) -> Vec<serde_json::Value> {
    controls.iter().map(|control| {
        let strip = control.axes.first().filter(|_| control.kind == Kind::Radial).and_then(|parameter| strips.get(parameter));
        serde_json::json!({ "name": control.name, "kind": format!("{:?}", control.kind), "icon": control.icon, "strip": strip, "controls": described(&control.controls, strips) })
    }).collect()
}

/// What the page asks of the figure once: its humanoid bones in input order, the standing pose, its hips' rest and the
/// faces it draws, the acts a row names, its menu's controls, and their icons, their colour premultiplied by their alpha.
#[no_mangle]
pub extern "C" fn describe() -> usize {
    say(with(|page| {
        let model = &page.mover.model;
        let bones: Vec<&str> = Bone::all().map(Bone::name).collect();
        let standing: Vec<Option<[f32; 4]>> = Bone::all().map(|bone| page.mover.standing.rotations.at(bone).map(|turn| turn.to_array())).collect();
        let icons: Vec<_> = model.controls.iter().flat_map(|controls| &controls.icons).map(|icon| serde_json::json!({ "width": icon.width, "height": icon.height, "rgba": { "at": icon.rgba.as_ptr() as usize, "length": icon.rgba.len() } })).collect();
        let controls = model.controls.as_ref().map_or_else(Vec::new, |controls| described(&controls.menu, &page.mover.core.strips));
        serde_json::json!({ "acts": Row::ACTS, "controls": controls, "icons": icons, "bones": bones, "standing": standing, "hips": model.rest_hips().map(|hips| hips.to_array()), "faces": page.faces, "own": model.own_expressions(), "nodes": model.nodes(), "hipsNode": model.humanoid.at(Bone::HIPS) }).to_string()
    }))
}

#[no_mangle]
pub extern "C" fn input() -> *mut f32 {
    with(|page| page.input.as_mut_ptr())
}

/// Steps the figure by what `input` holds, standing at the origin.
#[no_mangle]
pub extern "C" fn step() {
    with(|page| {
        let scene = &mut page.screen.scene;
        let row = Row(&page.input);
        page.menu.work(row.act(), &mut page.mover.core);
        let shown = if page.menu.is_open() { page.menu.page() } else { &[] };
        page.standing = shown.iter().map(|control| menu::standing(control, |name| page.mover.core.get(name))).collect();
        (page.worlds, page.body) = row.step(&mut page.mover, &page.faces, &mut scene.hidden);
        scene.seconds += page.input[0] as f64;
    })
}

/// Where the last step left each node, four columns of four.
#[no_mangle]
pub extern "C" fn worlds() -> *const f32 {
    with(|page| {
        page.placed = page.worlds.iter().map(|world| page.body * *world).collect();
        page.placed.as_ptr() as *const f32
    })
}

/// How the figure's menu stands, null for a figure without one: whether it is open, the submenus on the way to the page
/// shown, and while open, for each control there, whether it is on, and how far across and up it.
#[no_mangle]
pub extern "C" fn menu() -> usize {
    say(with(|page| {
        if page.mover.model.controls.is_none() {
            return "null".to_owned();
        }
        serde_json::json!({ "open": page.menu.is_open(), "path": page.menu.path(), "standing": page.standing }).to_string()
    }))
}

/// The figure's saved parameters, as `restore` takes them back and in one order while they stand, null for one without a menu.
#[no_mangle]
pub extern "C" fn kept() -> usize {
    say(with(|page| {
        let kept = page.mover.model.controls.as_ref().map(|_| page.mover.core.kept(&page.menu.momentary()));
        serde_json::to_string(&kept).expect("names and numbers")
    }))
}

/// Sets each saved parameter as the words `kept` once handed back hold it, the rest at the file's values.
///
/// # Safety
/// `bytes` and `length` are one `reserve`'s, not taken before.
#[no_mangle]
pub unsafe extern "C" fn restore(bytes: *mut u8, length: usize) {
    let bytes = Box::from_raw(std::ptr::slice_from_raw_parts_mut(bytes, length));
    with(|page| page.mover.core.restore(&serde_json::from_slice(&bytes).unwrap_or_default()));
}

/// Every parameter of the figure's animator.
#[no_mangle]
pub extern "C" fn parameters() -> *const f32 {
    with(|page| {
        page.parameters = page.mover.core.parameters().collect();
        page.parameters.as_ptr()
    })
}

#[no_mangle]
pub extern "C" fn parameters_length() -> usize {
    with(|page| page.mover.core.parameters().count())
}

/// Every blendshape's weight as the last step left it, mesh by mesh.
#[no_mangle]
pub extern "C" fn weights() -> *const f32 {
    with(|page| page.mover.pose.weights.values().as_ptr())
}

#[no_mangle]
pub extern "C" fn weights_length() -> usize {
    with(|page| page.mover.pose.weights.values().len())
}

#[no_mangle]
pub extern "C" fn hidden(node: usize) -> bool {
    with(|page| page.screen.scene.hidden.contains(&node))
}
