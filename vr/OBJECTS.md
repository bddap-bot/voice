# Objects

An object is a binary glTF 2 file (`.glb`, `model/gltf-binary`) that a VR host draws in 3D, optionally with a program that moves its parts. Any VR host that implements this format can run the same file; a viewer that ignores the program shows the static scene.

## Scene

- The host draws every node's triangle meshes with their base colour factor and optional PNG, JPEG or WebP base colour texture, honouring `alphaMode` and `doubleSided`. It ignores skins, morph targets, glTF animations, cameras and lights.
- Units are metres. The object's size is the box around its vertices under the nodes' own transforms, before any program runs. An object whose box is larger than 25 cm on its longest side is shrunk to that; a smaller one keeps its size.
- A primitive without normals gets smooth normals from its faces.
- A file whose parts are meant to pull apart for a closer look says so with a top-level `"extensions": { "VOICE_spread": {} }`, listed in `extensionsUsed`; how a host spreads them is its own.
- The host refuses a file with more than 4096 nodes, a node more than 64 levels deep, more than 600,000 vertices or 200,000 triangles drawn (a mesh is counted once for every node that draws it), more than 8 textures, or a texture over 2048 texels on its longer side.

## Program

The program is a WebAssembly core module stored in one of the file's buffer views and named by a top-level extension. List it in `extensionsUsed`, never `extensionsRequired`, so a viewer without programs still shows the scene:

```json
"extensionsUsed": ["VOICE_program"],
"extensions": { "VOICE_program": { "bufferView": 7, "duration": 4.0 } }
```

`duration` is optional and defaults to 0. The module imports nothing and exports `memory` and

```
tick(time: f32, x: f32, y: f32, z: f32, touching: i32) -> i32
```

- The host calls `tick` about 90 times a second on a thread of its own, never on the thread that draws. The drawing thread uses whatever `tick` last returned, so a slow program makes its object move less smoothly, never the rest of the scene. Until `tick` first returns records, the nodes keep their own transforms.
- `time` is in seconds and never wraps, so it can grow past `duration` or, scrubbed back, go below zero. A program whose motion repeats repeats it itself.
- `touching` is 1 while the user's pointer is inside the object's bounding sphere, the sphere around the box above (this overlay enlarges a sphere smaller than 6 cm in radius to 6 cm). `x`, `y`, `z` are then the pointer in the object's own coordinates, the space its nodes are defined in, before any shrinking; they are 0 when `touching` is 0.
- Returning 0 keeps the previous transforms. Any other value is the address in `memory` of one record per glTF node, in node order, each ten little-endian `f32`: translation x, y, z; rotation quaternion x, y, z, w; scale x, y, z. Each record replaces that node's whole local transform.
- Live data: a module may also export `data(length: i32) -> i32`. When the host receives new data for the object, from a source it defines, it calls `data` with the length in bytes and writes the bytes at the returned address, or drops them if it returns 0. The next `tick` sees them. Only the newest waiting update is delivered.
- Device feed: `"feed": "device"` in the extension asks for the readings of the device the host runs on, delivered through `data` once a second, the first a second after the program starts. A host without them delivers nothing.
- This host lets each `tick` and `data` call, and the module's start function, run 2,000,000 instructions as its interpreter counts them, and lets memory grow to 16 MiB. A program that runs past either, traps, returns an address whose records or data do not fit in its memory, or returns a record holding a value that is not finite is stopped, and its object is removed from view.

A program for a file of four nodes that circles nodes 1, 2 and 3 around the object's origin, 3, 2 and 1 times every four seconds. Build it with `rustc --edition 2021 --target wasm32-unknown-unknown --crate-type cdylib -O -C panic=abort orbit.rs`:

```rust
#![no_std]
#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    loop {}
}

static mut NODES: [[f32; 10]; 4] = [[0.0; 10]; 4];

fn sin(x: f32) -> f32 {
    let wrapped = (x + core::f32::consts::PI) % core::f32::consts::TAU;
    let x = wrapped + if wrapped < 0.0 { core::f32::consts::TAU } else { 0.0 } - core::f32::consts::PI;
    let x2 = x * x;
    x * (1.0 - x2 / 6.0 * (1.0 - x2 / 20.0 * (1.0 - x2 / 42.0 * (1.0 - x2 / 72.0))))
}

#[no_mangle]
pub extern "C" fn tick(time: f32, _x: f32, _y: f32, _z: f32, _touching: i32) -> i32 {
    let orbits = [(0.0, 0.0), (0.05, 3.0), (0.08, 2.0), (0.11, 1.0)];
    unsafe {
        for (node, (radius, turns)) in orbits.into_iter().enumerate() {
            let angle = time / 4.0 * turns * core::f32::consts::TAU;
            NODES[node] = [radius * sin(angle + core::f32::consts::FRAC_PI_2), 0.0, radius * sin(angle), 0.0, 0.0, 0.0, 1.0, 1.0, 1.0, 1.0];
        }
        core::ptr::addr_of!(NODES) as i32
    }
}
```

### Device feed

Little-endian, each reading over the second since the last; a reading the device does not offer is 0.

| bytes | what |
|---|---|
| `u32` C, `u32` P | cores, processes listed |
| 8 × `f32` | memory total and available in bytes; GPU busy 0 to 1, summed over its engines; GPU memory allocated in bytes; GPU clock and its maximum in Hz; the hottest CPU and GPU temperatures in °C |
| C × 3 `f32` | per core: busy 0 to 1, clock and its maximum in Hz |
| P × (3 `f32`, 16 bytes) | the busiest processes, busiest first: cores busy (1.5 is one and a half cores), resident bytes, GPU busy 0 to 1, and the name, NUL-padded UTF-8 |

This overlay reads Linux's `/proc` and `/sys`: GPU time and memory come from the DRM clients' fdinfo of processes it may read (its own user's), found again every ten seconds; it lists the eight busiest processes.

## In this overlay

A hub reply's display item may carry an object. The overlay speaks follow-ups in order, and each reply's display item (object, card, image, pointing, data) takes the screen when it starts speaking that reply, like the next slide; a follow-up dropped because the user spoke never shows its item, and a reply it never speaks shows its item when its turn times out. The overlay shows up to three objects at once, in a row of places right of the puppet in the puppet's own frame, each 30 cm from the next and place 1 nearest; a new object takes the nearest free place and, with all three taken, replaces the oldest. An object keeps its place until it leaves, so once the puppet is set down its objects stay put in the room and walking around them shows their other sides. Three is what the headset's frame holds: each object's rendering waits on its GPU work in the drawing thread, measured there at 2.85 ms a frame beside the puppet's 3.5 ms, so three keep the overlay updating at no less than half the display's 144 Hz. Their pointer is the right controller's tip, by position alone; its radius below is the bounding sphere's, at least 6 cm.

- Moving the tip around the object's vertical axis while inside turns it. A flick of the tip faster than 1.8 m/s throws it away.
- In a file that carries `VOICE_spread`, with the tip closer to the centre than half the radius, the object's parts (its top-level nodes, or a lone root's children) spread away from its centre to twice their resting distance, fully apart at a fifth of the radius, and close again as the tip withdraws. Other files never spread.
- While the tip is inside, `time` stands still, and sliding the tip up or down by the sphere's diameter moves it through one whole `duration`.
- A reply may name a node of a shown object: while the puppet speaks that reply, it points its right arm at the centre of that node and its descendants, wherever the program, the spread and the turn have put it. A bare name means the newest object that has a node of that name; `<place>:<name>` means the object at that place. A reply may also carry live data, which the overlay delivers to the `data` of the object the reply names a node of, or else the newest object; neither adds an object.
- A reply may clear every shown object; one that also carries an object shows it alone.
- A reply may hold the timeline of the object it names a node of, or else the newest object: `time` stands at the seconds it names until a reply lets it run on from there or the object leaves; the tip still scrubs it. A hold and live data in one reply reach the program on the same `tick`, so a program that reads its data against `time` pauses where the data puts it.
- An object is removed when neither touched nor fed live data for three minutes, replaced, cleared, when the puppet is summoned, when the session ends, or when, past its first 45 frames, its own rendering takes over 40 ms in one or averages over 4 ms a frame across 45; removing it closes its overlay, frees its GPU memory and stops its thread, which ends without the drawing thread waiting on it, even mid-load.

## Measuring an object

`voice-vr-host object [--pictures <out-dir> <puppet.vrm>] [--data <text>] [--at <seconds>] [--unbudgeted] <file.glb>` (`voice-vr-host` in the headset bundle) runs one object through this overlay's own object path on the device's GPU, offscreen and without SteamVR: untouched for at least two seconds, then with the tip deep inside it, then with the tip sliding up through it, about 90 frames a second. It prints the scene's size, the instructions its program's start, `data` and `tick` calls ran and its memory, and the render thread's time per frame on the object past the first 45; it logs `object gone: measured; running mean <ms> a frame, worst <ms> …` and exits non-zero where the overlay would refuse or remove the object. With `--pictures` it writes `beside.png` and `spread.png` to the directory, the object beside that puppet as the wearer's eye sees them, untouched at `--at` seconds and fully spread. `--unbudgeted` lifts the frame budget, for pictures from a slower device than the headset.

Sample objects, with their generators, live in [wunderkammer-objects](https://github.com/bddap-bot/wunderkammer-objects); `vr/objects.nix` pins the rev this overlay is checked against, and `vr/check-objects.sh` builds that rev and measures each object.

Objects that show model architectures are generated from descriptions: [ARCHITECTURE.md](ARCHITECTURE.md). `vr/check-objects.sh` measures the ready ones too.
