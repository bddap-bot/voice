"""Install a converted puppet, or a VRChat avatar's exporter file, over the catalog file it replaces, refusing one that carries less.

usage: publish-avatar.py NEW.vrm CATALOG.vrm [--converter DIR] [--drop PREFIX ...] [--unlanded] [--rollback] [--clips DIR] [--out PATH]
       publish-avatar.py NEW.glb CATALOG.glb [--core DIR] [--drop PREFIX ...] [--clips DIR] [--out PATH]

Every node, image, morph target, material, spring joint, collider a spring collides with, clip and avatar expression
part (parameter, layer, menu control, material target, curve, shown node, switched spring or collider, mask) the catalog
file carries, as `voice-vr model` reads both, must survive into the new one, or match a --drop prefix naming it as an
intended removal. The installed file carries VOICE_arms, the arm spread `voice-vr arms` (the binary $VOICE_VR names,
else voice-vr on PATH) measures on the body it installs against the clips the server plays; the overlay refuses a figure
without it.
The replaced file stays beside the catalog in .previous/, unless NEW is CATALOG: republishing a file in place re-measures it.
Otherwise NEW must name in its asset extras the clean converter commit that wrote it, one origin/main of DIR, the
converter's repository, contains once fetched, unless --unlanded names it an intended exception; and that commit may
not be a strict ancestor of the one the catalog file names, or one DIR cannot compare with it, unless --rollback names
it an intended rollback.
--clips measures the spread against the clips the server would serve from that clip directory instead, and --out writes
the result there instead of over CATALOG, so a clip write can re-measure the catalog before it installs its clips.
A .glb is an avatar's exporter file, installed beside the catalog .vrm of the same name and carrying its arm spread as
a .vrm does: the avatar-core of DIR, an Avatar Workshop checkout whose HEAD its origin/main contains once fetched, must
read it, unless it is republished in place without --core, and every node, renderer, PhysBone, parameter and menu
control the replaced exporter file carries must survive into it or match a --drop prefix."""
import argparse
from collections import Counter
import hashlib
import json
import os
import re
from pathlib import Path
import shutil
import struct
import subprocess
import tempfile


def document(data):
    size = struct.unpack_from('<I', data, 12)[0]
    return json.loads(data[20:20 + size])


def namer(doc):
    nodes = doc.get('nodes', [])
    return lambda index: nodes[index].get('name', str(index)) if isinstance(index, int) and 0 <= index < len(nodes) else str(index)


def chain(nodes, bone):
    reached = [bone['root']]
    for joint in reached:
        reached += [c for c in nodes[joint].get('children', []) if c not in bone['ignoreTransforms']]
    return reached


def inventory(doc):
    nodes = doc.get('nodes', [])
    name = namer(doc)
    out = Counter()
    out.update('extension:' + e for e in doc.get('extensionsUsed', []))
    out.update('node:' + n.get('name', '') for n in nodes)
    out.update('material:' + m.get('name', '') for m in doc.get('materials', []))
    out['image'] += len(doc.get('images', []))
    for n in nodes:
        if 'mesh' not in n:
            continue
        mesh = doc['meshes'][n['mesh']]
        names = mesh.get('extras', {}).get('targetNames') or [str(i) for i in range(max((len(p.get('targets', [])) for p in mesh['primitives']), default=0))]
        out.update(f"morph:{n.get('name', '')}:{t}" for t in names)
    extensions = doc.get('extensions', {})
    model = extensions.get('AW_avatar', {})
    colliders = model.get('colliders', [])
    out.update('collider:' + name(c['node']) for c in colliders)
    for bone in model.get('physbones', []):
        out.update('spring-joint:' + name(j) for j in chain(nodes, bone))
        out.update(f"spring-collider:{name(bone['root'])}:{name(colliders[c]['node'])}" for c in bone.get('colliders', []))
    out.update('clip:' + c['name'] for c in model.get('clips', []))
    worn = model.get('descriptor', {})
    out['blink'] += worn.get('eyes', {}).get('eyelids', {}).get('blink') is not None
    out.update(f'viseme:{i}' for i, clip in enumerate(worn.get('lipSync', {}).get('visemes', [])) if clip is not None)
    x = extensions.get('VRCHAT_expressions')
    if not x:
        return out
    out.update(f"parameter:{p['name']}:{p['type']}" for p in x.get('parameters', []))
    out.update('layer:' + '|'.join(s.get('name', '') for s in layer.get('states', [])) for layer in x.get('layers', []))

    def menu(controls, path):
        for c in controls:
            here = f"{path}/{c.get('name', '')}"
            out[f"menu:{here}:{c.get('type')}:{c.get('parameter', '')}"] += 1
            menu(c.get('controls', []), here)
    menu(x.get('menu', []), '')

    def target(t):
        effect = t['effect']
        if isinstance(effect, str):
            return effect
        kind, value = next(iter(effect.items()))
        # The format carries a decal as a look of field "decal", which earlier files called a decal effect.
        kind = 'look' if kind == 'decal' else kind
        parts = value if isinstance(value, list) else [value]
        return kind + ':' + ','.join(sorted({name(p['node']) for p in parts if isinstance(p, dict) and 'node' in p}))
    targets = [target(t) for t in x.get('targets', [])]
    out.update('target:' + t for t in targets)
    # An animated target counts once however many curves move it: the runtimes hold a blend child's unanimated targets
    # at rest, so a converter may stop writing those copies.
    animated = {c['target'] for clip in x.get('clips', []) for c in clip.get('curves', [])}
    out.update('curve:' + (targets[t] if t < len(targets) else str(t)) for t in animated)
    out.update('shown:' + name(s['node']) for s in x.get('shown', []))
    out.update('switched-spring:' + ','.join(name(j) for j in s['joints']) for s in x.get('springs', []))
    out.update('switched-collider:' + (name(colliders[s['collider']]['node']) if s['collider'] < len(colliders) else str(s['collider'])) for s in x.get('colliders', []))
    out.update(f'icon:{i}' for i, _ in enumerate(x.get('icons', [])))
    out.update('expressions:' + LAYERS[k] for k, v in x.items() if k in LAYERS and v not in (None, '', {}))
    return out


# Each single expression layer by the name the inventory counts it under: the untinted colours were a whole atlas once.
LAYERS = {'hueMask': 'hueMask', 'colorAtlas': 'untinted', 'untinted': 'untinted'}


ARMS = 'VOICE_arms'


def voice_vr(mode, name, data, *flags):
    with tempfile.TemporaryDirectory() as scratch:
        path = Path(scratch) / name
        path.write_bytes(data)
        run = subprocess.run([os.environ.get('VOICE_VR', 'voice-vr'), mode, *flags, str(path)], check=True, stdout=subprocess.PIPE, text=True)
    return json.loads(run.stdout)


def measure(name, data, clips=None):
    return voice_vr('arms', name, data, *(['--clips', str(clips)] if clips else []))


def imported(name, data):
    return voice_vr('model', name, data)


def with_json(data, doc):
    size = struct.unpack_from('<I', data, 12)[0]
    text = json.dumps(doc, separators=(',', ':')).encode()
    text += b' ' * (-len(text) % 4)
    rest = data[20 + size:]
    return struct.pack('<4sII', b'glTF', 2, 20 + len(text) + len(rest)) + struct.pack('<I4s', len(text), b'JSON') + text + rest


def with_arms(data, spread):
    doc = document(data)
    doc.setdefault('extensions', {})[ARMS] = spread
    doc['extensionsUsed'] = sorted(set(doc.get('extensionsUsed', [])) | {ARMS})
    return with_json(data, doc)


def stamp_of(doc):
    extras = doc.get('asset', {}).get('extras')
    stamp = extras.get('converter') if isinstance(extras, dict) else None
    return stamp if isinstance(stamp, dict) else {}


def git(repo, *args):
    return subprocess.run(['git', '-C', str(repo), *args], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL).returncode


def unlanded(stamp, repo):
    commit = stamp.get('commit')
    if not isinstance(commit, str) or not re.fullmatch('[0-9a-f]{40}|[0-9a-f]{64}', commit):
        return 'names no converter commit'
    if stamp.get('dirty') is not False:
        return f'was converted from a tree that differs from {commit}'
    if git(repo, 'merge-base', '--is-ancestor', commit, 'origin/main'):
        return f"names converter commit {commit}, which {repo}'s origin/main does not contain"


def lost(old, new, drops):
    missing = old - new
    return sorted(k for k in missing.elements() if not any(k.startswith(d) for d in drops))


def provenance(new_path, catalog, repo, unlanded_ok, rollback_ok):
    if repo is None:
        raise SystemExit(f'name the repository of the converter that wrote {new_path} with --converter')
    if git(repo, 'fetch', '--quiet', 'origin'):
        raise SystemExit(f'cannot fetch origin in {repo}')
    stamp = stamp_of(document(Path(new_path).read_bytes()))
    commit = stamp.get('commit')
    why = unlanded(stamp, repo)
    if why and not unlanded_ok:
        raise SystemExit(f'{new_path} {why}; convert it from the converter\'s main, or name the exception with --unlanded')
    replaced = stamp_of(document(catalog.read_bytes())).get('commit') if catalog.exists() else None
    if rollback_ok or not replaced or commit == replaced:
        return
    older = git(repo, 'merge-base', '--is-ancestor', str(commit), str(replaced))
    if older == 0:
        raise SystemExit(f"{new_path}'s converter commit {commit} is older than {replaced}, which wrote {catalog}; convert it from the converter's main, or name the rollback with --rollback")
    if older != 1:
        raise SystemExit(f"{repo} cannot tell whether {new_path}'s converter commit {commit} is older than {replaced}, which wrote {catalog}; name an intended rollback with --rollback")


# VRCFury's armature link prefixes each bone it links with a number drawn afresh on every build.
LINKED = re.compile(r'^\[VF\d+\] ')


def identity(name: str) -> str:
    return LINKED.sub('', name, count=1)


def exported(doc):
    named = namer(doc)
    name = lambda index: identity(named(index))
    model = doc.get('extensions', {}).get('AW_avatar', {})
    out = Counter('node:' + identity(n.get('name', '')) for n in doc.get('nodes', []))
    out.update('renderer:' + name(r['node']) for r in model.get('renderers', []))
    out.update(f"physbone:{name(b['node'])}:{name(b['root'])}" for b in model.get('physbones', []))
    out.update(f"parameter:{p['name']}:{next(iter(p['default']))}" for p in model.get('parameters', []))

    def menu(controls, path):
        for c in controls:
            here, kind = f"{path}/{c['name']}", c['kind']
            driven = [kind.get('parameter'), kind.get('subParameter'), *kind.get('subParameters', [])]
            out[f"menu:{here}:{kind['type']}:{','.join(p or '' for p in driven)}"] += 1
            menu((kind.get('subMenu') or {}).get('controls', []), here)
    menu(model.get('menu', {}).get('controls', []), '')
    return out


def core_read(path, core):
    run = subprocess.run(['cargo', 'run', '-q', '--locked', '--release', '--manifest-path', str(Path(core) / 'avatar-core/Cargo.toml'), '--example', 'read', '--', '--names', str(path)], stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    return None if run.returncode == 0 else run.stdout.strip() or f'exit {run.returncode}'


def publish_export(new_path, catalog_path, core=None, drops=(), clips=None, out_path=None):
    catalog = Path(catalog_path)
    if not catalog.with_suffix('.vrm').exists():
        raise SystemExit(f'{catalog} has no {catalog.with_suffix(".vrm").name} beside it; an exporter file is served only with its catalog figure')
    in_place = catalog.exists() and catalog.samefile(new_path)
    if core is None and not (in_place and ARMS in document(catalog.read_bytes()).get('extensions', {})):
        raise SystemExit(f'name the Avatar Workshop checkout whose avatar-core must read {new_path} with --core; only a catalog file the guard installed republishes in place without it')
    if core is not None:
        changed = subprocess.run(['git', '-C', str(core), 'status', '--porcelain', '--untracked-files=all'], stdout=subprocess.PIPE, text=True)
        if git(core, 'fetch', '--quiet', 'origin') or git(core, 'merge-base', '--is-ancestor', 'HEAD', 'origin/main') or changed.returncode or changed.stdout:
            raise SystemExit(f"{core} is not a clean checkout of a commit its origin/main contains; read with landed avatar-core")
    new = Path(new_path).read_bytes()
    data = with_spread(Path(new_path).name, new, clips)
    if core is not None:
        with tempfile.TemporaryDirectory() as scratch:
            read = Path(scratch) / 'avatar.glb'
            read.write_bytes(data)
            why = core_read(read, core)
        if why:
            raise SystemExit(f"{core}'s avatar-core cannot read {new_path}:\n{why}")
    install(data, catalog, lambda old: lost(exported(document(old)), exported(document(data)), drops), new if in_place else None, out_path)
    return hashlib.sha256(data).hexdigest()


def with_spread(name, data, clips):
    # The overlay's JSON parser can read two spellings of one number as different doubles; measure the spelling installed.
    data = with_json(data, document(data))
    return with_arms(data, measure(name, data, clips))


def install(data, catalog, gone, republished=None, out_path=None):
    # `republished` is the catalog file's own bytes where the new file is that one, measured again.
    if republished is not None:
        if out_path is None and catalog.read_bytes() != republished:
            raise SystemExit(f'{catalog} changed while it was measured; run it again')
    elif catalog.exists():
        missing = gone(catalog.read_bytes())
        if missing:
            raise SystemExit(f'the new file would lose {len(missing)} part(s) {catalog} carries; name intended ones with --drop:\n' + '\n'.join('  ' + k for k in missing))
        previous = catalog.parent / '.previous'
        previous.mkdir(exist_ok=True)
        shutil.copy2(catalog, previous / catalog.name)
    target = Path(out_path) if out_path else catalog
    with tempfile.NamedTemporaryFile(dir=target.parent, prefix='.' + target.name, delete=False) as out:
        out.write(data)
    os.chmod(out.name, 0o644)
    os.replace(out.name, target)


def publish(new_path, catalog_path, repo=None, drops=(), unlanded_ok=False, rollback_ok=False, clips=None, out_path=None):
    new = Path(new_path).read_bytes()
    catalog = Path(catalog_path)
    in_place = catalog.exists() and catalog.samefile(new_path)
    if not in_place:
        provenance(new_path, catalog, repo, unlanded_ok, rollback_ok)
    data = with_spread(Path(new_path).name, new, clips)
    install(data, catalog, lambda old: lost(inventory(imported(catalog.name, old)), inventory(imported(catalog.name, data)), drops), new if in_place else None, out_path)
    return hashlib.sha256(data).hexdigest()


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('new')
    parser.add_argument('catalog')
    parser.add_argument('--converter')
    parser.add_argument('--drop', action='append', default=[])
    parser.add_argument('--unlanded', action='store_true')
    parser.add_argument('--rollback', action='store_true')
    parser.add_argument('--clips')
    parser.add_argument('--out')
    parser.add_argument('--core')
    args = parser.parse_args()
    if args.catalog.endswith('.glb'):
        if args.converter or args.unlanded or args.rollback:
            parser.error('an exporter file takes only --core, --drop, --clips and --out')
        print(publish_export(args.new, args.catalog, args.core, args.drop, args.clips, args.out), args.out or args.catalog)
    elif args.core:
        parser.error('--core reads an exporter file, a .glb')
    else:
        print(publish(args.new, args.catalog, args.converter, args.drop, args.unlanded, args.rollback, args.clips, args.out), args.out or args.catalog)
