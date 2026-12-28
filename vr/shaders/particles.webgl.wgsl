// The system drawn is bound alone.
@group(0) @binding(0) var<uniform> system_data: System;
@group(0) @binding(101) var<uniform> draw: Draw;

fn drawn_system() -> System { return system_data; }
