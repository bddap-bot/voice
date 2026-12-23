const SILENT = 0.001;

export class PlaybackBuffer {
  // `recent`: samples within which speech that played is still being talked over, its loudest over `window` samples falling away over about as long; `pause`: samples a pause lasts; `floor`: how loud speech must be against that loudest not to be its echo.
  constructor({ recent = 1, window = 1, pause = 0, floor = 1 } = {}) {
    Object.assign(this, { recent, window, pauseLength: pause, floor });
    this.silentRun = 0;
    this.sinceSound = Infinity;
    this.energy = 0;
    this.loudest = 0;
    this.clear();
  }
  clear() { this.queued = []; this.read = 0; this.size = 0; this.paused = 0; }
  // True if it paused.
  pause(level) {
    if (this.paused || level < this.floor * Math.sqrt(this.loudest) || (this.sinceSound > this.recent && !this.size)) return false;
    this.paused = this.pauseLength;
    return true;
  }
  quiet(samples) { return !this.size && this.silentRun >= samples; }
  queue(samples) {
    this.queued.push(samples);
    this.size += samples.length;
  }
  process(output) {
    output.fill(0);
    if (this.paused) {
      this.paused = Math.max(0, this.paused - output.length);
      return;
    }
    let energy = 0;
    let sounded = false;
    for (let i = 0; i < output.length && this.size; i++) {
      output[i] = this.queued[0][this.read++];
      energy += output[i] * output[i];
      sounded ||= Math.abs(output[i]) > SILENT;
      this.size--;
      if (this.read === this.queued[0].length) {
        this.queued.shift();
        this.read = 0;
      }
    }
    this.sinceSound = sounded ? 0 : this.sinceSound + output.length;
    this.silentRun = sounded ? 0 : this.silentRun + output.length;
    const kept = Math.exp(-output.length / this.window);
    this.energy = kept * this.energy + (1 - kept) * energy / output.length;
    this.loudest = Math.max(this.energy, this.loudest * Math.exp(-output.length / this.recent));
  }
}
