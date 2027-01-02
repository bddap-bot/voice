// Draws the page's figure in WebGL 2 as the overlay draws it: vr/src/webgl.rs says with what.

// The uniform blocks and the textures the shaders declare at these bindings, whatever the material.
const FRAME = 100;
const DRAW = 101;
const MATERIAL = 5;
const LOOK = 6;
const PALETTE = 4;
const SYSTEM = 0;
// Where each block is bound.
const SLOTS = { [FRAME]: 0, [DRAW]: 1, [MATERIAL]: 2, [LOOK]: 3, [SYSTEM]: 2 };
const ALIGNED = 256;
// The figure is blended and resolved in linear light in an image of its own, as the overlay's is, since a canvas blends the
// sRGB it holds and clamps light above 1 at each blend.
const SHOW = [`#version 300 es
void main() { gl_Position = vec4(vec2(gl_VertexID & 1, gl_VertexID >> 1) * 4.0 - 1.0, 0.0, 1.0); }`, `#version 300 es
precision highp float;
uniform highp sampler2D image;
out vec4 shown;
void main() {
  vec4 light = texelFetch(image, ivec2(gl_FragCoord.xy), 0);
  shown = vec4(mix(1.055 * pow(light.rgb, vec3(1.0 / 2.4)) - 0.055, light.rgb * 12.92, lessThanEqual(light.rgb, vec3(0.0031308))), light.a);
}`];

export class Picture {
  held = [];
  constructor(canvas) {
    const gl = canvas.getContext('webgl2', { alpha: true, antialias: false, depth: false, stencil: false });
    if (!gl) throw new Error('WebGL 2 is unavailable');
    this.gl = gl;
    canvas.addEventListener('webglcontextlost', (event) => {
      event.preventDefault();
      this.dressed = null;
      this.held = [];
    });
    canvas.addEventListener('webglcontextrestored', () => this.begin());
    this.begin();
  }
  get lost() {
    return this.gl.isContextLost();
  }
  begin() {
    const { gl } = this;
    this.showing = this.program(...SHOW);
    this.images = null;
    this.held = [];
  }
  // What the figure is drawn in, as large as the canvas: `drawn` with `samples` a pixel, and `resolved` of one.
  targets(samples) {
    const { gl } = this;
    const [width, height] = [gl.drawingBufferWidth, gl.drawingBufferHeight];
    if (this.images?.width === width && this.images.height === height) return this.images;
    this.freeTargets();
    const held = [];
    this.images = { width, height, held };
    const half = gl.getExtension('EXT_color_buffer_float') || gl.getExtension('EXT_color_buffer_half_float');
    // A browser may draw half floats and still not multisample them.
    const light = half && gl.getInternalformatParameter(gl.RENDERBUFFER, gl.RGBA16F, gl.SAMPLES)?.[0] >= samples ? gl.RGBA16F : gl.SRGB8_ALPHA8;
    const drawn = this.hold('Framebuffer', held);
    gl.bindFramebuffer(gl.FRAMEBUFFER, drawn);
    for (const [attachment, format] of [[gl.COLOR_ATTACHMENT0, light], [gl.DEPTH_STENCIL_ATTACHMENT, gl.DEPTH32F_STENCIL8]]) {
      const buffer = this.hold('Renderbuffer', held);
      gl.bindRenderbuffer(gl.RENDERBUFFER, buffer);
      gl.renderbufferStorageMultisample(gl.RENDERBUFFER, samples, format, width, height);
      gl.framebufferRenderbuffer(gl.FRAMEBUFFER, attachment, gl.RENDERBUFFER, buffer);
    }
    const image = this.hold('Texture', held);
    gl.activeTexture(gl.TEXTURE0);
    gl.bindTexture(gl.TEXTURE_2D, image);
    gl.texStorage2D(gl.TEXTURE_2D, 1, light, width, height);
    const resolved = this.hold('Framebuffer', held);
    gl.bindFramebuffer(gl.FRAMEBUFFER, resolved);
    gl.framebufferTexture2D(gl.FRAMEBUFFER, gl.COLOR_ATTACHMENT0, gl.TEXTURE_2D, image, 0);
    return Object.assign(this.images, { drawn, resolved, image });
  }
  freeTargets() {
    this.free(this.images?.held ?? []);
    this.images = null;
  }
  present({ width, height, drawn, resolved, image }) {
    const { gl } = this;
    gl.bindFramebuffer(gl.READ_FRAMEBUFFER, drawn);
    gl.bindFramebuffer(gl.DRAW_FRAMEBUFFER, resolved);
    gl.colorMask(true, true, true, true);
    gl.blitFramebuffer(0, 0, width, height, 0, 0, width, height, gl.COLOR_BUFFER_BIT, gl.NEAREST);
    gl.bindFramebuffer(gl.FRAMEBUFFER, null);
    for (const each of [gl.DEPTH_TEST, gl.STENCIL_TEST, gl.CULL_FACE, gl.BLEND]) gl.disable(each);
    gl.useProgram(this.showing);
    gl.activeTexture(gl.TEXTURE0);
    gl.bindTexture(gl.TEXTURE_2D, image);
    gl.bindSampler(0, null);
    gl.bindVertexArray(null);
    gl.drawArrays(gl.TRIANGLES, 0, 3);
  }
  buffer(target, data, usage) {
    const { gl } = this;
    const made = this.hold('Buffer');
    gl.bindBuffer(target, made);
    gl.bufferData(target, data, usage);
    return made;
  }
  uniforms(data) {
    return this.buffer(this.gl.UNIFORM_BUFFER, data, this.gl.DYNAMIC_DRAW);
  }
  program(vertex, fragment) {
    const { gl } = this;
    const made = this.hold('Program');
    for (const [stage, text] of [[gl.VERTEX_SHADER, vertex], [gl.FRAGMENT_SHADER, fragment]]) {
      const shader = gl.createShader(stage);
      gl.shaderSource(shader, text);
      gl.compileShader(shader);
      gl.attachShader(made, shader);
      gl.deleteShader(shader);
    }
    gl.linkProgram(made);
    return made;
  }
  // A program's blocks at their slots and its textures at units of their own, once it is linked. Only the textures its
  // material reads are left in it, which is what keeps it inside the units a browser gives a shader.
  bind(program, shaders) {
    const { gl } = this;
    if (!gl.getProgramParameter(program, gl.LINK_STATUS)) {
      const logs = [gl.getProgramInfoLog(program), ...(gl.getAttachedShaders(program) ?? []).map((shader) => gl.getShaderInfoLog(shader))];
      throw new Error(`a figure's shader: ${logs.filter(Boolean).join('; ').slice(0, 500)}`);
    }
    for (const [name, binding] of shaders.flatMap(({ blocks }) => blocks)) {
      const at = gl.getUniformBlockIndex(program, name);
      if (at !== gl.INVALID_INDEX) gl.uniformBlockBinding(program, at, SLOTS[binding]);
    }
    gl.useProgram(program);
    const units = [];
    for (const [name, binding, edge] of shaders.flatMap(({ textures }) => textures)) {
      const at = gl.getUniformLocation(program, name);
      if (!at) continue;
      gl.uniform1i(at, units.length);
      units.push({ binding, edge });
    }
    return units;
  }
  texture({ width, height, layers, array, srgb, half }, texels) {
    const { gl } = this;
    const target = array ? gl.TEXTURE_2D_ARRAY : gl.TEXTURE_2D;
    const made = this.hold('Texture');
    gl.activeTexture(gl.TEXTURE0);
    gl.bindTexture(target, made);
    const format = half ? gl.RGBA16F : srgb ? gl.SRGB8_ALPHA8 : gl.RGBA8;
    const type = half ? gl.HALF_FLOAT : gl.UNSIGNED_BYTE;
    const data = half ? new Uint16Array(texels.buffer, texels.byteOffset, texels.byteLength / 2) : texels;
    if (array) gl.texImage3D(target, 0, format, width, height, layers, 0, gl.RGBA, type, data);
    else gl.texImage2D(target, 0, format, width, height, 0, gl.RGBA, type, data);
    if (half) gl.texParameteri(target, gl.TEXTURE_MAX_LEVEL, 0);
    else gl.generateMipmap(target);
    return { target, made };
  }
  sampler(wrap, anisotropy) {
    const { gl } = this;
    const made = this.hold('Sampler');
    for (const [name, value] of [[gl.TEXTURE_MIN_FILTER, gl.LINEAR_MIPMAP_LINEAR], [gl.TEXTURE_MAG_FILTER, gl.LINEAR], [gl.TEXTURE_WRAP_S, wrap], [gl.TEXTURE_WRAP_T, wrap]]) gl.samplerParameteri(made, name, value);
    const filter = gl.getExtension('EXT_texture_filter_anisotropic');
    if (filter) gl.samplerParameterf(made, filter.TEXTURE_MAX_ANISOTROPY_EXT, Math.min(anisotropy, gl.getParameter(filter.MAX_TEXTURE_MAX_ANISOTROPY_EXT)));
    return made;
  }
  // A texture of whole floats read texel by texel.
  floats(width) {
    const { gl } = this;
    const made = this.hold('Texture');
    gl.bindTexture(gl.TEXTURE_2D, made);
    for (const name of [gl.TEXTURE_MIN_FILTER, gl.TEXTURE_MAG_FILTER]) gl.texParameteri(gl.TEXTURE_2D, name, gl.NEAREST);
    return { target: gl.TEXTURE_2D, made, width, height: 0 };
  }
  fill(texture, texels) {
    const { gl } = this;
    const height = texels.length / 4 / texture.width;
    gl.activeTexture(gl.TEXTURE0);
    gl.bindTexture(gl.TEXTURE_2D, texture.made);
    if (height === texture.height) gl.texSubImage2D(gl.TEXTURE_2D, 0, 0, 0, texture.width, height, gl.RGBA, gl.FLOAT, texels);
    else gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA32F, texture.width, height, 0, gl.RGBA, gl.FLOAT, texels);
    texture.height = height;
  }
  // Draws `figure`, a Figure, in place of the one before.
  dress(figure) {
    const before = this.held;
    this.held = [];
    try { this.dressed = { figure, ...this.make(figure.look) }; }
    catch (error) {
      this.free(this.held);
      this.held = before;
      throw error;
    }
    // The GPU has it all now.
    figure.look = null;
    this.free(before);
  }
  make(made) {
    const { gl } = this;
    const programs = new Map();
    for (const { vertex, fragment } of made.pipelines) {
      const key = `${vertex} ${fragment}`;
      if (!programs.has(key)) programs.set(key, { program: this.program(made.shaders[vertex].text, made.shaders[fragment].text), shaders: [made.shaders[vertex], made.shaders[fragment]] });
    }
    const pictures = made.pictures.map((picture) => this.texture(picture, picture.texels));
    const dressed = {
      pictures,
      materials: made.textures.map((textures) => new Map(textures.map(([binding, picture]) => [binding, pictures[picture]]))),
      layout: { stride: made.stride, look: made.look, sizes: made.sizes },
      uniforms: this.uniforms(made.materials),
      draws: this.uniforms(made.draws),
      frame: this.uniforms(ALIGNED),
      palette: this.floats(made.palette_width),
      samples: made.samples,
      repeat: this.sampler(gl.REPEAT, made.anisotropy),
      edge: this.sampler(gl.CLAMP_TO_EDGE, made.anisotropy),
    };
    dressed.shape = this.hold('VertexArray');
    gl.bindVertexArray(dressed.shape);
    dressed.vertices = this.buffer(gl.ARRAY_BUFFER, made.vertices, gl.DYNAMIC_DRAW);
    dressed.indices = this.buffer(gl.ELEMENT_ARRAY_BUFFER, made.indices, gl.STATIC_DRAW);
    for (const [location, size, type, offset] of [[0, 3, gl.FLOAT, 0], [1, 3, gl.FLOAT, 12], [2, 2, gl.FLOAT, 24], [3, 4, gl.UNSIGNED_SHORT, 32], [4, 4, gl.FLOAT, 40], [5, 1, gl.UNSIGNED_INT, 56]]) {
      gl.enableVertexAttribArray(location);
      if (type === gl.FLOAT) gl.vertexAttribPointer(location, size, type, false, made.vertex_stride, offset);
      else gl.vertexAttribIPointer(location, size, type, made.vertex_stride, offset);
    }
    if (made.particles) dressed.particles = this.particles(made.particles);
    gl.bindVertexArray(null);
    for (const each of programs.values()) each.units = this.bind(each.program, each.shaders);
    dressed.pipelines = made.pipelines.map((pipeline) => ({ ...pipeline, ...programs.get(`${pipeline.vertex} ${pipeline.fragment}`) }));
    return dressed;
  }
  particles(made) {
    const { gl } = this;
    const shape = this.hold('VertexArray');
    gl.bindVertexArray(shape);
    const vertices = this.buffer(gl.ARRAY_BUFFER, made.vertices, gl.STATIC_DRAW);
    for (const [location, size, offset] of [[0, 3, 0], [1, 2, 12]]) {
      gl.enableVertexAttribArray(location);
      gl.vertexAttribPointer(location, size, gl.FLOAT, false, 20, offset);
    }
    const instances = this.buffer(gl.ARRAY_BUFFER, made.instances, gl.DYNAMIC_DRAW);
    for (let location = 2; location < 7; location++) {
      gl.enableVertexAttribArray(location);
      gl.vertexAttribDivisor(location, 1);
    }
    const indices = this.buffer(gl.ELEMENT_ARRAY_BUFFER, made.indices, gl.STATIC_DRAW);
    return { shape, vertices, instances, indices, uniforms: this.uniforms(ALIGNED), system: made.system, push: made.push };
  }
  undress() {
    const { gl } = this;
    this.dressed = null;
    this.free(this.held.splice(0));
    this.freeTargets();
    gl.colorMask(true, true, true, true);
    gl.clear(gl.COLOR_BUFFER_BIT);
  }
  // What the figure drawn holds on the GPU, so that it can all be let go.
  hold(kind, held = this.held) {
    const made = this.gl[`create${kind}`]();
    held.push([kind, made]);
    return made;
  }
  free(held) {
    for (const [kind, made] of held) this.gl[`delete${kind}`](made);
  }
  set(pipeline, before) {
    const { gl } = this;
    if (pipeline.program !== before?.program) gl.useProgram(pipeline.program);
    if (pipeline.cull !== before?.cull) {
      gl[pipeline.cull ? 'enable' : 'disable'](gl.CULL_FACE);
      if (pipeline.cull) gl.cullFace(pipeline.cull);
    }
    if (pipeline.equal !== before?.equal) gl.depthFunc(pipeline.equal ? gl.EQUAL : gl.LEQUAL);
    if (pipeline.depth !== before?.depth) gl.depthMask(pipeline.depth);
    if (pipeline.color !== before?.color) gl.colorMask(pipeline.color, pipeline.color, pipeline.color, pipeline.color);
    gl[pipeline.blend ? 'enable' : 'disable'](gl.BLEND);
    if (pipeline.blend) gl.blendFuncSeparate(...pipeline.blend);
    gl[pipeline.stencil ? 'enable' : 'disable'](gl.STENCIL_TEST);
    if (pipeline.stencil) {
      const { compare, reference, on_hidden, on_drawn } = pipeline.stencil;
      gl.stencilFunc(compare, reference, 255);
      gl.stencilOp(gl.KEEP, on_hidden, on_drawn);
    }
  }
  read(units, textures) {
    const { gl, dressed } = this;
    units.forEach(({ binding, edge }, unit) => {
      const { target, made, width } = textures(binding);
      gl.activeTexture(gl.TEXTURE0 + unit);
      gl.bindTexture(target, made);
      gl.bindSampler(unit, width ? null : edge ? dressed.edge : dressed.repeat);
    });
  }
  // Draws the figure as its last step left it, seen by `view` as `Figure.shown` takes it.
  draw(view) {
    const { gl, dressed } = this;
    if (!dressed) return;
    const { figure, layout } = dressed;
    const shown = figure.shown(view);
    gl.bindBuffer(gl.UNIFORM_BUFFER, dressed.frame);
    gl.bufferSubData(gl.UNIFORM_BUFFER, 0, shown.frame);
    gl.bindBuffer(gl.UNIFORM_BUFFER, dressed.uniforms);
    for (const material of shown.moved) gl.bufferSubData(gl.UNIFORM_BUFFER, material * layout.stride, shown.materials, material * layout.stride, layout.stride);
    this.fill(dressed.palette, shown.palette);
    if (shown.vertices.length) {
      gl.bindBuffer(gl.ARRAY_BUFFER, dressed.vertices);
      gl.bufferSubData(gl.ARRAY_BUFFER, shown.verticesFrom, shown.vertices);
    }

    const images = this.targets(dressed.samples);
    gl.bindFramebuffer(gl.FRAMEBUFFER, images.drawn);
    gl.viewport(0, 0, images.width, images.height);
    gl.enable(gl.DEPTH_TEST);
    gl.depthMask(true);
    gl.colorMask(true, true, true, true);
    gl.clear(gl.COLOR_BUFFER_BIT | gl.DEPTH_BUFFER_BIT | gl.STENCIL_BUFFER_BIT);
    gl.bindBufferBase(gl.UNIFORM_BUFFER, SLOTS[FRAME], dressed.frame);
    gl.bindVertexArray(dressed.shape);
    let before = null;
    let worn = -1;
    for (let at = 0; at < shown.draws.length; at += 5) {
      const [place, material, first, count, own] = shown.draws.subarray(at, at + 5);
      const pipeline = dressed.pipelines[place];
      this.set(pipeline, before);
      if (material !== worn) {
        gl.bindBufferRange(gl.UNIFORM_BUFFER, SLOTS[MATERIAL], dressed.uniforms, material * layout.stride, layout.sizes[0]);
        gl.bindBufferRange(gl.UNIFORM_BUFFER, SLOTS[LOOK], dressed.uniforms, material * layout.stride + layout.look, layout.sizes[1]);
      }
      if (material !== worn || pipeline.program !== before.program) this.read(pipeline.units, (binding) => binding === PALETTE ? dressed.palette : dressed.materials[material].get(binding));
      gl.bindBufferRange(gl.UNIFORM_BUFFER, SLOTS[DRAW], dressed.draws, own * ALIGNED, 16);
      gl.drawElements(gl.TRIANGLES, count, gl.UNSIGNED_INT, first * 4);
      before = pipeline;
      worn = material;
    }
    if (dressed.particles) this.drawParticles(dressed, shown, before);
    this.present(images);
  }
  drawParticles({ particles, pipelines, pictures }, shown, before) {
    const { gl } = this;
    if (shown.instances.length) {
      gl.bindBuffer(gl.ARRAY_BUFFER, particles.instances);
      gl.bufferSubData(gl.ARRAY_BUFFER, 0, shown.instances);
    }
    if (!shown.particleDraws.length) return;
    gl.bindBuffer(gl.UNIFORM_BUFFER, particles.uniforms);
    gl.bufferData(gl.UNIFORM_BUFFER, shown.particleUniforms, gl.DYNAMIC_DRAW);
    gl.bindVertexArray(particles.shape);
    gl.bindBuffer(gl.ARRAY_BUFFER, particles.instances);
    const systems = shown.particleDraws.length / 6;
    const stride = shown.particleUniforms.length / systems;
    for (let at = 0; at < systems; at++) {
      const [place, picture, first, count, from, instances] = shown.particleDraws.subarray(at * 6, at * 6 + 6);
      const pipeline = pipelines[place];
      this.set(pipeline, before);
      before = pipeline;
      gl.bindBufferRange(gl.UNIFORM_BUFFER, SLOTS[SYSTEM], particles.uniforms, at * stride, particles.system);
      gl.bindBufferRange(gl.UNIFORM_BUFFER, SLOTS[DRAW], particles.uniforms, at * stride + particles.push, stride - particles.push);
      this.read(pipeline.units, () => pictures[picture]);
      for (let location = 2; location < 7; location++) gl.vertexAttribPointer(location, 4, gl.FLOAT, false, 80, from + 16 * (location - 2));
      gl.drawElementsInstanced(gl.TRIANGLES, count, gl.UNSIGNED_INT, first * 4, instances);
    }
  }
  finish() {
    this.gl.finish();
  }
  dispose() {
    this.undress();
    this.gl.getExtension('WEBGL_lose_context')?.loseContext();
  }
}
