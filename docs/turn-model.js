// The published weights are bf16, the top half of each f32; the graph reads them widened, which costs the runtimes nothing at load.
export function widen(safetensors) {
  const bytes = safetensors instanceof Uint8Array ? safetensors : new Uint8Array(safetensors);
  const body = bytes.subarray(8 + Number(new DataView(bytes.buffer, bytes.byteOffset, 8).getBigUint64(0, true)));
  const out = new Uint8Array(body.length * 2);
  for (let at = 0; at < body.length; at += 2) {
    out[2 * at + 2] = body[at];
    out[2 * at + 3] = body[at + 1];
  }
  return out;
}

// SAVA over one stream: each frame's P(speech), of the frame three back, and P(the turn has ended).
export function turnStream(ort, session) {
  const inputs = session.inputMetadata.filter(({ name }) => name !== 'pcm');
  const zero = ({ name, type, shape }) => {
    const size = shape.reduce((product, length) => product * length, 1);
    return [name, type === 'int64' ? new ort.Tensor('int64', new BigInt64Array(size), shape) : new ort.Tensor(type, new Float32Array(size), shape)];
  };
  let state = Object.fromEntries(inputs.map(zero));
  return async (frame) => {
    const output = await session.run({ pcm: new ort.Tensor('float32', frame, [1, frame.length]), ...state });
    state = Object.fromEntries(inputs.map(({ name }) => [name, output[`${name}_next`]]));
    return [output.speech.data[0], output.turn.data[0]];
  };
}
