"""Writes docs/turn/sava.onnx: SAVA's 40 ms streaming step, its weights read from the widened published file (`widen` in docs/turn-model.js).

Run with the vendor's package importable (github.com/inworld-ai/sava): python3 scripts/turn-graph.py <sava.safetensors> docs/turn/sava.onnx
"""
import json
import struct
import sys

import onnx
import torch
from onnx import TensorProto
from inworld.sava import checkpoint, modules, model as M, mel, config

weights, out = sys.argv[1], sys.argv[2]


# The vendor's front end frames audio with `unfold`, which the ONNX exporter writes with its frames and samples swapped.
def features(self, pcm):
    dft, bank = self._bases_on(pcm.device)
    n = (pcm.shape[1] - config.MEL_FFT) // config.MEL_HOP + 1
    windows = torch.stack([pcm[:, k * config.MEL_HOP:k * config.MEL_HOP + config.MEL_FFT] for k in range(n)], dim=1)
    real, imag = torch.matmul(windows, dft).chunk(2, dim=-1)
    log_mel = mel.log_compress(torch.matmul(real * real + imag * imag, bank))
    return log_mel.reshape(pcm.shape[0], n // config.MEL_HOPS_PER_FRAME, -1)
mel.MelFrontend.features = features

cfg, state = checkpoint.read(weights)
net = checkpoint.build(cfg, state, "cpu", torch.float32).eval()

def flat(st):
    out = [st.frontend, st.mixer.tail]
    for s in st.trunk:
        out += [s.conv_tail, s.ssm] if isinstance(s, modules.MambaState) else [s.keys, s.values]
    return out + [st.vad.keys, st.vad.values, st.turn.keys, st.turn.values, st.prev_speech]

def unflat(xs, frames):
    it = iter(xs)
    fe, mt = next(it), next(it)
    trunk = []
    for kind in cfg.layers:
        a, b = next(it), next(it)
        trunk.append(modules.MambaState(a, b) if kind == "mamba" else modules.AttentionState(a, b, frames))
    vk, vv, tk, tv, prev = (next(it) for _ in range(5))
    return M.StreamState(frontend=fe, mixer=modules.MixerState(mt), trunk=trunk, vad=modules.AttentionState(vk, vv, frames),
                         turn=modules.AttentionState(tk, tv, frames), prev_speech=prev, frames=frames)

class Step(torch.nn.Module):
    def __init__(s):
        super().__init__()
        s.net = net
    def forward(s, pcm, frames, *xs):
        o, st = s.net.step(pcm, unflat(xs, frames))
        return (torch.sigmoid(o.lookahead[0]), torch.sigmoid(o.turn[0, 0]), st.frames, *flat(st))

init = net.init_state(1, "cpu", torch.float32)
names = ["frontend", "mixer"] + [f"{k}{i}_{j}" for i, k in enumerate(cfg.layers) for j in "ab"] + ["vad_k", "vad_v", "turn_k", "turn_v", "prev"]
with torch.no_grad():
    torch.onnx.export(Step(), (torch.zeros(1, 640), init.frames, *flat(init)), out, dynamo=False, opset_version=17, do_constant_folding=False,
                      input_names=["pcm", "frames"] + names, output_names=["speech", "turn", "frames_next"] + [n + "_next" for n in names])

with open(weights, "rb") as f:
    size = struct.unpack("<Q", f.read(8))[0]
    header = json.loads(f.read(size))
base = 8 + size
m = onnx.load(out)
g = m.graph
kept, linked = [], 0
for t in g.initializer:
    key = t.name.removeprefix("net.")
    entry = header.get(key)
    if key == "__metadata__" or entry is None or list(entry["shape"]) != list(t.dims):
        kept.append(t)
        continue
    assert entry["dtype"] == "BF16"
    start, end = entry["data_offsets"]
    raw = TensorProto(name=t.name, data_type=TensorProto.FLOAT, dims=list(t.dims), data_location=TensorProto.EXTERNAL)
    for k, v in (("location", "sava.f32"), ("offset", str(2 * start)), ("length", str(2 * (end - start)))):
        raw.external_data.add(key=k, value=v)
    kept.append(raw)
    linked += 1
del g.initializer[:]
g.initializer.extend(kept)
onnx.save(m, out)
print(json.dumps(dict(linked=linked, of=len(header) - 1)))
