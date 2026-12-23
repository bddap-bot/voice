// A relay speech frame of a tone, one word each `step` samples. Pages embed its source, so it closes over nothing.
export function speechFrame(id, stamp, text, { step = 256, level = 12000 } = {}) {
  const words = text.split(' ').map((word, i) => ({ word, at: i * step / 24000 }));
  const samples = Int16Array.from({ length: step * words.length }, (_, i) => level * Math.sin(i / 8));
  const wav = new Uint8Array(44 + samples.byteLength), view = new DataView(wav.buffer);
  wav.set(new TextEncoder().encode('RIFF....WAVEfmt ....................data'));
  for (const [at, value] of [[4, wav.length - 8], [16, 16], [24, 24000], [28, 48000], [40, samples.byteLength]]) view.setUint32(at, value, true);
  for (const [at, value] of [[20, 1], [22, 1], [32, 2], [34, 16]]) view.setUint16(at, value, true);
  wav.set(new Uint8Array(samples.buffer), 44);
  return 'speech\n' + JSON.stringify({ id, stamp, words, audio: btoa(String.fromCharCode(...wav)) });
}
