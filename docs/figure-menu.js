const STEP = 0.05;
// What each arrow key adds across and up.
const ARROWS = { ArrowLeft: [-STEP, 0], ArrowRight: [STEP, 0], ArrowDown: [0, -STEP], ArrowUp: [0, STEP] };
const percent = (share) => `${Math.round(share * 100)}%`;

// The worn figure's own menu in `root`, each touch handed to `act` as an act of vr/src/menu.rs, whose state `show` draws.
export class FigureMenu {
  held = null;
  constructor(root, act) {
    this.root = root;
    this.act = act;
  }
  // `menu` as `Figure.menu` gives it for `figure`, null for one without a menu.
  show(menu, figure) {
    const page = menu?.open ? menu.path.join('/') : null;
    if (page !== this.page || figure !== this.figure) {
      this.page = page;
      this.figure = figure;
      this.held = null;
      this.controls = [];
      this.root.replaceChildren(...page === null ? [] : this.build(menu.path, figure));
      this.root.querySelector('button')?.focus({ preventScroll: true });
    }
    if (page === null) return;
    this.standing = menu.standing;
    menu.standing.forEach(([on, [x, y]], index) => {
      const { element, kind } = this.controls[index];
      if (kind === 'Toggle' || kind === 'Button') element.setAttribute('aria-pressed', String(on));
      if (kind === 'Submenu' || kind === 'Toggle' || kind === 'Button') return;
      element.style.setProperty('--x', percent(x));
      element.style.setProperty('--y', percent(y));
      element.setAttribute('aria-valuenow', String(Math.round(x * 100)));
      if (kind !== 'Radial') element.setAttribute('aria-valuetext', `${percent(x)} across, ${percent(y)} up`);
    });
  }
  build(path, { controls, icons }) {
    const shown = path.reduce((page, at) => page[at].controls, controls);
    const button = (text, label, act) => {
      const made = document.createElement('button');
      made.type = 'button';
      made.textContent = text;
      if (label) made.setAttribute('aria-label', label);
      made.addEventListener('click', () => this.act(act));
      return made;
    };
    const bar = document.createElement('div');
    bar.className = 'menu-bar';
    bar.append(button('‹', path.length ? 'back' : 'close menu', { kind: path.length ? 'back' : 'close' }));
    if (!path.length) bar.append(button('Defaults', '', { kind: 'defaults' }));
    this.controls = shown.map((control, index) => ({ kind: control.kind, element: this.control(control, index, icons) }));
    return [bar, ...this.controls.map(({ element }) => element)];
  }
  control({ name, kind, icon, strip }, index, icons) {
    const slides = kind === 'Radial' || kind === 'TwoAxis' || kind === 'FourAxis';
    const element = document.createElement(slides ? 'div' : 'button');
    element.className = `menu-${kind.toLowerCase()}`;
    if (icon !== null) element.append(picture(icons[icon]));
    const label = document.createElement('span');
    label.textContent = name;
    element.append(label);
    if (slides) {
      element.tabIndex = 0;
      element.setAttribute('role', 'slider');
      element.setAttribute('aria-label', name);
    } else element.type = 'button';
    if (strip) {
      element.classList.add('strip');
      element.style.setProperty('--strip', `linear-gradient(90deg, ${strip.map(([r, g, b], at) => `rgb(${r} ${g} ${b}) ${percent(at / strip.length)} ${percent((at + 1) / strip.length)}`).join(', ')})`);
    }
    if (kind === 'Toggle' || kind === 'Submenu') element.addEventListener('click', () => this.act({ kind: 'press', index }));
    else this.hold(element, index, kind);
    return element;
  }
  // Presses control `index` for as long as a pointer or key is down on it, one at a time as a fingertip does.
  hold(element, index, kind) {
    const slides = kind !== 'Button';
    let from;
    const place = (event) => {
      const { left, bottom, width, height } = element.getBoundingClientRect();
      return [(event.clientX - left) / width, (bottom - event.clientY) / height];
    };
    const press = (by, at) => {
      const again = this.held === by;
      if (this.held !== null && !again) return;
      this.held = by;
      if (!again) from = this.standing[index][1];
      this.act(again ? { kind: 'slide', at } : { kind: 'press', index, at });
    };
    const letGo = (by) => {
      if (this.held !== by) return;
      this.held = null;
      this.act({ kind: 'let-go' });
    };
    element.addEventListener('contextmenu', (event) => event.preventDefault());
    element.addEventListener('pointerdown', (event) => {
      if (event.button || this.held !== null) return;
      element.setPointerCapture(event.pointerId);
      press(event.pointerId, place(event));
    });
    if (slides) element.addEventListener('pointermove', (event) => { if (this.held === event.pointerId) press(event.pointerId, place(event)); });
    // A browser cancels the touch it takes to scroll the card, which was then no drag.
    if (slides) element.addEventListener('pointercancel', (event) => { if (this.held === event.pointerId) press(event.pointerId, from); });
    for (const end of ['pointerup', 'pointercancel', 'lostpointercapture']) element.addEventListener(end, (event) => letGo(event.pointerId));
    element.addEventListener('keydown', (event) => {
      const [across, up] = slides ? ARROWS[event.key] ?? [] : [0, 0];
      const arrow = kind === 'Radial' ? [across + up, 0] : [across, up];
      if (across === undefined || (!slides && event.key !== 'Enter' && event.key !== ' ')) return;
      event.preventDefault();
      if (!slides && event.repeat) return;
      const [, at] = this.standing[index];
      press('key', at.map((share, axis) => Math.min(1, Math.max(0, share + arrow[axis]))));
    });
    element.addEventListener('keyup', () => letGo('key'));
    element.addEventListener('blur', () => letGo('key'));
  }
}

// An icon whose colour is premultiplied by its alpha.
function picture({ width, height, rgba }) {
  const canvas = Object.assign(document.createElement('canvas'), { width, height });
  const image = new ImageData(Uint8ClampedArray.from(rgba, (value, at) => at % 4 === 3 ? value : value * 255 / (rgba[at - at % 4 + 3] || 255)), width, height);
  canvas.getContext('2d').putImageData(image, 0, 0);
  return canvas;
}
