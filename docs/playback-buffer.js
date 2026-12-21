const SILENT = 0.001;

export class PlaybackBuffer {
  // `recent`: samples within which speech that played is still being talked over, its loudest over `window` samples falling away over about as long; `pause`: samples a pause lasts; `floor`: how loud speech must be against that loudest not to be its echo.
  constructor(capacity, { recent = 1, window = 1, pause = 0, floor = 1 } = {}) {
    this.samples = new Float32Array(capacity);
    this.read = 0;
    this.size = 0;
    this.silentRun = 0;
    Object.assign(this, { recent, window, pauseLength: pause, floor });
    this.paused = 0;
    this.sinceSound = Infinity;
    this.energy = 0;
    this.loudest = 0;
  }
  clear() { this.read = 0; this.size = 0; this.paused = 0; }
  // True if it paused.
  pause(level) {
    if (this.paused || level < this.floor * Math.sqrt(this.loudest)) return false;
    let queued = false;
    for (let i = 0; i < this.size && !queued; i++) queued = Math.abs(this.samples[(this.read + i) % this.samples.length]) > SILENT;
    if (this.sinceSound > this.recent && !queued) return false;
    this.paused = this.pauseLength;
    return true;
  }
  quiet(samples) { return !this.size && this.silentRun >= samples; }
  queue(input, scale = 1) {
    for (const sample of input) {
      if (this.size === this.samples.length) throw new Error('Live playback buffer overflow');
      this.samples[(this.read + this.size++) % this.samples.length] = sample * scale;
    }
  }
  process(input, output) {
    output.fill(0);
    this.queue(input);
    if (this.paused) {
      this.paused = Math.max(0, this.paused - output.length);
      return;
    }
    let energy = 0;
    let sounded = false;
    for (let i = 0; i < output.length && this.size; i++) {
      output[i] = this.samples[this.read];
      energy += output[i] * output[i];
      sounded ||= Math.abs(output[i]) > SILENT;
      this.read = (this.read + 1) % this.samples.length;
      this.size--;
    }
    this.sinceSound = sounded ? 0 : this.sinceSound + output.length;
    this.silentRun = sounded ? 0 : this.silentRun + output.length;
    const kept = Math.exp(-output.length / this.window);
    this.energy = kept * this.energy + (1 - kept) * energy / output.length;
    this.loudest = Math.max(this.energy, this.loudest * Math.exp(-output.length / this.recent));
  }
}
