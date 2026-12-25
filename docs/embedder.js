import { constants } from './own-core.js';

let webGpuAdapterPromise;

export function webGpuAdapter() {
  webGpuAdapterPromise ??= Promise.resolve().then(() => navigator.gpu?.requestAdapter()).catch(() => null).then((adapter) => {
    if (!adapter) console.info('WebGPU adapter unavailable; action embeddings use the WebAssembly CPU fallback.');
    return adapter ?? null;
  });
  return webGpuAdapterPromise;
}

export function independentEmbedder(extractor) {
  return async (texts) => {
    const vectors = [];
    // q8 inference can depend on batch padding and quantization ranges.
    // Keep each inference independent of the other texts and label count.
    for (const text of texts) {
      const [vector] = (await extractor([text], { pooling: 'mean', normalize: true })).tolist();
      vectors.push(vector);
    }
    return vectors;
  };
}

async function browserEmbedder() {
  const { env, pipeline } = await import('./lib/transformers.js');
  env.allowLocalModels = false;
  const adapter = await webGpuAdapter();
  const extractor = await pipeline('feature-extraction', constants.action.model, { dtype: 'q8', device: adapter ? 'webgpu' : 'wasm' });
  return independentEmbedder(extractor);
}

// Teaches `core` the actions; the answer decides on a sentence it asked about.
export async function learnActions(core, loadEmbedder = globalThis.__voiceLoadEmbedder ?? browserEmbedder) {
  const embed = await loadEmbedder();
  const vectors = await embed(constants.action.examples);
  core.give(vectors.flat()).call('action_learn', vectors[0].length);
  return async (asked) => {
    const [vector] = await embed([asked.sentence]);
    core.give(vector).tell(asked).call('action_decide');
    return core.json();
  };
}
