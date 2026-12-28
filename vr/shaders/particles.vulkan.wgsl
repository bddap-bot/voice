var<push_constant> draw: Draw;
@group(0) @binding(0) var<storage, read> systems: array<System>;

fn drawn_system() -> System { return systems[draw.system]; }
