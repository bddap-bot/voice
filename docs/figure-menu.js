const STEP = 0.05;
const ARROWS = { ArrowLeft: [-STEP, 0], ArrowRight: [STEP, 0], ArrowDown: [0, -STEP], ArrowUp: [0, STEP] };
const percent = (share) => `${Math.round(share * 100)}%`;

// The worn figure's own menu in `root`, each touch handed to `act` as an act of vr/src/menu.rs, whose state `show` draws.
export class FigureMenu {
  held = null;
  constructor(root, act) {
    this.root = root;
    this.act = act;
  }
  // `menu` as vr/src/page.rs describes it, or null for a figure without one.
  show(menu, icons) {
    const page = menu?.open ? JSON.stringify([menu.path, menu.controls]) : '';
    if (page !== this.page) {
      this.page = page;
      this.held = null;
      this.controls = [];
      this.root.replaceChildren(...page ? this.build(menu, icons) : []);
      this.root.querySelector('button')?.focus({ preventScroll: true });
    }
    if (!page) return;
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
  build({ path, controls }, icons) {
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
    this.controls = controls.map((control, index) => ({ kind: control.kind, element: this.control(control, index, icons) }));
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
    else this.hold(element, index, slides);
    return element;
  }
  // Presses control `index` for as long as a pointer or key is down on it, one at a time as a fingertip does.
  hold(element, index, slides) {
    const place = (event) => {
      const { left, bottom, width, height } = element.getBoundingClientRect();
      return [(event.clientX - left) / width, (bottom - event.clientY) / height];
    };
    const press = (by, at) => {
      const again = this.held === by;
      if (this.held !== null && !again) return;
      this.held = by;
      this.act({ kind: again ? 'slide' : 'press', index, at });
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
    for (const end of ['pointerup', 'pointercancel', 'lostpointercapture']) element.addEventListener(end, (event) => letGo(event.pointerId));
    element.addEventListener('keydown', (event) => {
      const arrow = slides ? ARROWS[event.key] : [0, 0];
      if (!arrow || (!slides && event.key !== 'Enter' && event.key !== ' ')) return;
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
