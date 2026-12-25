// The front end over one stream, which holds the features of the instance of the core it is given: each chunk's embedding once enough was heard for one, and the window a head scores once there are enough of those.
export async function wakeStream(ort, load, core) {
  const { wake } = core.constants();
  const [mel, embedding] = await Promise.all([load('melspectrogram'), load('embedding_model')]);
  const run = async (model, dims, length) => (await model.run({ [model.inputNames[0]]: new ort.Tensor('float32', core.taken(length), dims) }))[model.outputNames[0]].data;
  core.call('wake_start');
  return async (chunk) => {
    const frames = core.give(await run(mel, wake.mel, core.give(chunk).call('wake_heard'))).call('wake_mel');
    if (!frames) return { embedding: null, window: null };
    const embedded = await run(embedding, wake.embedding, frames);
    const window = core.give(embedded).call('wake_embedded');
    return { embedding: embedded, window: window ? core.taken(window) : null };
  };
}

// Scores with and decides on `model`, which must listen for `phrase`.
export function holdHead(core, model, phrase) {
  if (core.tell([model, phrase]).call('wake_head')) throw new Error(core.text());
}
