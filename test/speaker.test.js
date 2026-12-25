import assert from 'node:assert/strict';
import test from 'node:test';
import { WeSpeakerFeatureExtractor } from '@huggingface/transformers';
import { constants, core } from '../docs/own-core.js';
import { dominantVoice } from '../scripts/speaker-print.mjs';

const { rate, speaker: { bins } } = constants;

test('the features a voice is embedded from equal the WeSpeaker Kaldi-compatible extractor\'s', async () => {
  const audio = Float32Array.from({ length: 2 * rate }, (_, index) => (index < rate / 2 ? 1e-3 : 1) * 0.2 * Math.sin((2 * Math.PI * (220 + 600 * (index / rate)) * index) / rate) + 1e-4 * Math.sin(index * 12.9898) * Math.cos(index * 78.233));
  core.call('speaker_learn', 1);
  core.give(audio).call('speaker_heard');
  const frames = core.call('speaker_wanted');
  const ours = core.taken(frames * bins);
  assert.equal(frames, 150);
  const extractor = new WeSpeakerFeatureExtractor({ sampling_rate: rate, num_mel_bins: bins, min_num_frames: 9 });
  const theirs = new Float32Array((await extractor._extract_fbank_features(audio)).data).subarray(0, ours.length);
  let worst = 0;
  for (let bin = 0; bin < bins; bin++) {
    let mean = 0;
    for (let frame = 0; frame < frames; frame++) mean += theirs[frame * bins + bin] / frames;
    for (let frame = 0; frame < frames; frame++) worst = Math.max(worst, Math.abs(ours[frame * bins + bin] - (theirs[frame * bins + bin] - mean)));
  }
  assert.ok(worst < 1e-2, `largest difference ${worst}`);
});

test('a print from many recordings follows the voice most recordings share, not the longest recording', () => {
  const voice = (angle, spread) => (index) => { const turn = angle + spread * Math.sin(index * 12.9898); return Float32Array.from([Math.cos(turn), Math.sin(turn)]); };
  const user = voice(0, 0.1);
  const television = voice(2, 0.1);
  const recordings = [
    ...Array.from({ length: 4 }, (_, recording) => [...Array.from({ length: 6 }, (_, index) => user(recording * 10 + index)), television(recording)]),
    Array.from({ length: 60 }, (_, index) => television(100 + index)),
  ];
  const { print, windows, recordings: voiced } = dominantVoice(recordings);
  assert.ok(print[0] > 0.99 && print[0] * Math.cos(2) + print[1] * Math.sin(2) < 0, `print ${[...print]}`);
  assert.deepEqual([windows, voiced], [24, 4]);
});
