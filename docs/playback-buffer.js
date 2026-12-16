const SILENT = 0.001;

export class PlaybackBuffer {
  constructor(capacity, delay = 0) {
    this.samples = new Float32Array(capacity);
    this.delay = delay;
    this.read = 0;
    this.size = 0;
    this.silentRun = 0;
    this.silenced = false;
    this.turnStarted();
  }
  clear() { this.read = 0; this.size = 0; }
  silence(on) {
    if (on && !this.silenced) this.clear();
    if (on !== this.silenced) this.turnStarted();
    this.silenced = on;
  }
  // Silenced audio of the model's current turn is held, so a sign-off heard while silenced plays from its first word.
  replay() {
    if (!this.silenced) return;
    const held = this.held;
    this.silence(false);
    for (const chunk of held) this.queue(chunk);
  }
  turnStarted() {
    this.held = [];
    this.heldSize = 0;
  }
  quiet(samples) { return this.silentRun >= Math.max(samples, this.size); }
  queue(input) {
    for (const sample of input) {
      if (this.size === this.samples.length) throw new Error('Live playback buffer overflow');
      this.samples[(this.read + this.size++) % this.samples.length] = sample;
      this.silentRun = Math.abs(sample) > SILENT ? 0 : this.silentRun + 1;
    }
  }
  process(input, output) {
    output.fill(0);
    if (this.silenced) {
      this.silentRun += input.length;
      this.held.push(Float32Array.from(input));
      this.heldSize += input.length;
      while (this.heldSize > this.samples.length / 2) this.heldSize -= this.held.shift().length;
    }
    else this.queue(input);
    while (this.size > this.delay + output.length) {
      let silent = true;
      for (let i = 0; i < output.length; i++) {
        if (Math.abs(this.samples[(this.read + i) % this.samples.length]) > SILENT) { silent = false; break; }
      }
      if (!silent) break;
      this.read = (this.read + output.length) % this.samples.length;
      this.size -= output.length;
    }
    for (let i = 0; i < output.length && this.size > this.delay; i++) {
      output[i] = this.samples[this.read];
      this.read = (this.read + 1) % this.samples.length;
      this.size--;
    }
  }
}
