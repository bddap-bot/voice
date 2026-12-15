const SILENT = 0.001;

export class PlaybackBuffer {
  // `recent`: samples within which speech that played is still being talked over, its loudest over `window` samples falling away over about as long; `pause`: samples a pause lasts; `floor`: how loud speech must be against that loudest not to be its echo.
  constructor(capacity, delay = 0, { recent = 1, window = 1, pause = 0, floor = 1 } = {}) {
    this.samples = new Float32Array(capacity);
    this.delay = delay;
    this.read = 0;
    this.size = 0;
    this.silentRun = 0;
    this.silenced = false;
    Object.assign(this, { recent, window, pauseLength: pause, floor });
    this.paused = 0;
    this.sinceSound = Infinity;
    this.energy = 0;
    this.loudest = 0;
    this.turnStarted();
  }
  clear() { this.read = 0; this.size = 0; this.paused = 0; }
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
  // True if it paused.
  pause(level) {
    if (this.paused || level < this.floor * Math.sqrt(this.loudest)) return false;
    let queued = false;
    for (let i = 0; i < this.size && !queued; i++) queued = Math.abs(this.samples[(this.read + i) % this.samples.length]) > SILENT;
    if (this.sinceSound > this.recent && !queued) return false;
    this.paused = this.pauseLength;
    return true;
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
    if (this.paused) {
      this.paused = Math.max(0, this.paused - output.length);
      return;
    }
    while (this.size > this.delay + output.length) {
      let silent = true;
      for (let i = 0; i < output.length; i++) {
        if (Math.abs(this.samples[(this.read + i) % this.samples.length]) > SILENT) { silent = false; break; }
      }
      if (!silent) break;
      this.read = (this.read + output.length) % this.samples.length;
      this.size -= output.length;
    }
    let energy = 0;
    let sounded = false;
    for (let i = 0; i < output.length && this.size > this.delay; i++) {
      output[i] = this.samples[this.read];
      energy += output[i] * output[i];
      sounded ||= Math.abs(output[i]) > SILENT;
      this.read = (this.read + 1) % this.samples.length;
      this.size--;
    }
    this.sinceSound = sounded ? 0 : this.sinceSound + output.length;
    const kept = Math.exp(-output.length / this.window);
    this.energy = kept * this.energy + (1 - kept) * energy / output.length;
    this.loudest = Math.max(this.energy, this.loudest * Math.exp(-output.length / this.recent));
  }
}
