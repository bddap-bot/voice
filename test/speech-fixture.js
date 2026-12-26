// Pages embed the source of both, so neither closes over more than the other's name.
export function wav(samples, rate) {
  const file = new Uint8Array(44 + samples.byteLength), view = new DataView(file.buffer);
  file.set(new TextEncoder().encode('RIFF....WAVEfmt ....................data'));
  for (const [at, value] of [[4, file.length - 8], [16, 16], [24, rate], [28, 2 * rate], [40, samples.byteLength]]) view.setUint32(at, value, true);
  for (const [at, value] of [[20, 1], [22, 1], [32, 2], [34, 16]]) view.setUint16(at, value, true);
  file.set(new Uint8Array(samples.buffer), 44);
  return file;
}
// A relay speech frame of a tone, one word each `step` samples.
export function speechFrame(id, stamp, text, { step = 256, level = 12000 } = {}) {
  const words = text.split(' ').map((word, i) => ({ word, at: i * step / 24000 }));
  const samples = Int16Array.from({ length: step * words.length }, (_, i) => level * Math.sin(i / 8));
  return 'speech\n' + JSON.stringify({ id, stamp, words, audio: btoa(String.fromCharCode(...wav(samples, 24000))) });
}
