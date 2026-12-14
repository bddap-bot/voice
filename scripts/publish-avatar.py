"""Install a converted puppet, or a VRChat avatar's exporter file, over the catalog file it replaces, refusing one that carries less.

usage: publish-avatar.py NEW.vrm CATALOG.vrm [--converter DIR] [--drop PREFIX ...] [--unlanded] [--rollback] [--clips DIR] [--out PATH]
       publish-avatar.py NEW.glb CATALOG.glb [--core DIR] [--drop PREFIX ...] [--clips DIR] [--out PATH]

Every node, image, morph target, material, spring joint, collider a spring collides with, VRM expression and avatar
expression part (parameter, layer, menu control, material target, curve, shown node, switched spring or collider,
mask) the catalog file carries must survive into the new one, or match a --drop prefix naming it as an intended
removal. A target effect or look field the overlay's vr/src/vrm/effects.json does not list is refused: the overlay
would leave it still. So is a look without its material's lighting, which the overlay refuses to load. The installed
file carries VOICE_arms, the arm spread `voice-vr arms` (the binary $VOICE_VR names, else voice-vr on PATH) measures on
the body it installs against the clips the server plays; the overlay refuses a figure without it.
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
    springs = extensions.get('VRMC_springBone', {})
    out.update('spring-joint:' + name(j['node']) for s in springs.get('springs', []) for j in s['joints'])
    colliders = springs.get('colliders', [])
    groups = springs.get('colliderGroups', [])
    out.update('collider:' + name(c['node']) for c in colliders)
    out.update(f"spring-collider:{name(s['joints'][0]['node'])}:{name(colliders[c]['node'])}"
               for s in springs.get('springs', []) if s.get('joints')
               for g in s.get('colliderGroups', []) for c in groups[g].get('colliders', []))
    for group, entries in extensions.get('VRMC_vrm', {}).get('expressions', {}).items():
        out.update(f'vrm-expression:{group}:{e}' for e in entries)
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
READ = json.loads((Path(__file__).resolve().parents[1] / 'vr/src/vrm/effects.json').read_text())


ARMS = 'VOICE_arms'


def measure(name, data, clips=None):
    with tempfile.TemporaryDirectory() as scratch:
        path = Path(scratch) / name
        path.write_bytes(data)
        run = subprocess.run([os.environ.get('VOICE_VR', 'voice-vr'), 'arms', *(['--clips', str(clips)] if clips else []), str(path)], check=True, stdout=subprocess.PIPE, text=True)
    return json.loads(run.stdout)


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


def unread(doc):
    out = set()
    for t in doc.get('extensions', {}).get('VRCHAT_expressions', {}).get('targets', []):
        effect = t['effect']
        kind = effect if isinstance(effect, str) else next(iter(effect))
        if kind not in READ['effects']:
            out.add('effect:' + kind)
        elif kind == 'look':
            out.update('look:' + r.get('field', '') for r in effect[kind] if r.get('field') not in READ['looks'])
    return sorted(out)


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
    data = with_spread(Path(new_path).name, Path(new_path).read_bytes(), clips)
    if core is not None:
        with tempfile.TemporaryDirectory() as scratch:
            read = Path(scratch) / 'avatar.glb'
            read.write_bytes(data)
            why = core_read(read, core)
        if why:
            raise SystemExit(f"{core}'s avatar-core cannot read {new_path}:\n{why}")
    install(data, catalog, lambda old: lost(exported(document(old)), exported(document(data)), drops), not in_place, out_path)
    return hashlib.sha256(data).hexdigest()


def with_spread(name, data, clips):
    # The overlay's JSON parser can read two spellings of one number as different doubles; measure the spelling installed.
    data = with_json(data, document(data))
    return with_arms(data, measure(name, data, clips))


def install(data, catalog, gone=lambda old: [], keep=True, out_path=None):
    if catalog.exists():
        missing = gone(catalog.read_bytes())
        if missing:
            raise SystemExit(f'the new file would lose {len(missing)} part(s) {catalog} carries; name intended ones with --drop:\n' + '\n'.join('  ' + k for k in missing))
        if keep:
            previous = catalog.parent / '.previous'
            previous.mkdir(exist_ok=True)
            shutil.copy2(catalog, previous / catalog.name)
    target = Path(out_path) if out_path else catalog
    with tempfile.NamedTemporaryFile(dir=target.parent, prefix='.' + target.name, delete=False) as out:
        out.write(data)
    os.chmod(out.name, 0o644)
    os.replace(out.name, target)


def publish(new_path, catalog_path, repo=None, drops=(), unlanded_ok=False, rollback_ok=False, clips=None, out_path=None):
    data = Path(new_path).read_bytes()
    catalog = Path(catalog_path)
    in_place = catalog.exists() and catalog.samefile(new_path)
    if not in_place:
        provenance(new_path, catalog, repo, unlanded_ok, rollback_ok)
    unknown = unread(document(data))
    if unknown:
        raise SystemExit(f'{new_path} carries expression parts the overlay does not read; teach voice-vr them and list them in vr/src/vrm/effects.json:\n' + '\n'.join('  ' + k for k in unknown))
    looks = document(data).get('extensions', {}).get('VRCHAT_expressions', {}).get('looks', {}).get('materials', [])
    unlit = [i for i, look in enumerate(looks) if 'lighting' not in look]
    if unlit:
        raise SystemExit(f'{new_path} has looks without the lighting the overlay reads (materials {unlit}); reconvert it with the current converter')
    data = with_spread(Path(new_path).name, data, clips)
    install(data, catalog, lambda old: lost(inventory(document(old)), inventory(document(data)), drops), not in_place, out_path)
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
