#!/bin/sh
set -eu

DIR="${FILMLAB_MATTING_DIR:-$HOME/Library/Application Support/Filmlab/Models/matting}"
WORK="${FILMLAB_MATTING_WORK:-$HOME/Library/Caches/Filmlab/matting-export}"
MODELS="vitmatte_s face_parsing"
CHECK_ONLY=0

while [ $# -gt 0 ]; do
    case "$1" in
        --dir) DIR="$2"; shift 2 ;;
        --work) WORK="$2"; shift 2 ;;
        --check) CHECK_ONLY=1; shift ;;
        *) echo "usage: $0 [--dir DIR] [--work DIR] [--check]" >&2; exit 2 ;;
    esac
done

schema() {
    plutil -extract "0.$2.0.$3" raw -o - "$DIR/$1.mlmodelc/metadata.json" 2>/dev/null || echo "missing"
}

expect() {
    got=$(schema "$1" "$2" "$3")
    [ "$got" = "$4" ] || { echo "$1: $2 $3 is '$got', expected '$4'" >&2; return 1; }
}

verify() {
    for m in $MODELS; do
        [ -s "$DIR/$m.mlmodelc/coremldata.bin" ] || { echo "missing: $DIR/$m.mlmodelc" >&2; return 1; }
    done
    [ -s "$DIR/face_parsing_labels.json" ] || { echo "missing: $DIR/face_parsing_labels.json" >&2; return 1; }
    expect vitmatte_s inputSchema name image_and_trimap
    expect vitmatte_s inputSchema shape "[1, 4, 512, 512]"
    expect vitmatte_s outputSchema name alpha
    expect vitmatte_s outputSchema shape "[1, 1, 512, 512]"
    expect face_parsing inputSchema name image
    expect face_parsing inputSchema shape "[1, 3, 512, 512]"
    expect face_parsing outputSchema name logits
    expect face_parsing outputSchema shape "[1, 19, 512, 512]"
    echo "Matting models installed in $DIR"
}

if [ "$CHECK_ONLY" = 1 ]; then verify; exit $?; fi

command -v uv >/dev/null || { echo "uv is required: https://docs.astral.sh/uv/" >&2; exit 1; }
xcrun --find coremlcompiler >/dev/null 2>&1 || { echo "xcrun coremlcompiler is required (install Xcode)" >&2; exit 1; }

mkdir -p "$WORK"
if [ ! -x "$WORK/.venv/bin/python" ]; then
    echo "Creating Python 3.12 environment in $WORK/.venv..."
    uv venv --quiet --python 3.12 "$WORK/.venv"
fi
echo "Installing export dependencies..."
uv pip install --quiet --python "$WORK/.venv/bin/python" \
    torch==2.7.0 coremltools==9.0 transformers==4.57.6 \
    numpy==2.5.5 pillow==13.0.0 huggingface_hub==0.36.2 safetensors==0.8.0

cat > "$WORK/export.py" <<'PY'
import argparse
import json
import pathlib

import coremltools as ct
import numpy as np
import torch
import torch.nn.functional as F
from transformers import SegformerForSemanticSegmentation, VitMatteForImageMatting
from transformers.models.vitdet import modeling_vitdet

SIZE = 512
VITMATTE_REPO = "hustvl/vitmatte-small-composition-1k"
VITMATTE_REV = "6a58ad7646403c1df626fbd746900aec7361ea1d"
FACE_REPO = "jonathandinu/face-parsing"
FACE_REV = "a99b26503a09c8cc0de4aad7057d39ac9224979e"
IMAGENET_MEAN = (0.485, 0.456, 0.406)
IMAGENET_STD = (0.229, 0.224, 0.225)


class VitMatteWrapper(torch.nn.Module):
    def __init__(self, model):
        super().__init__()
        self.model = model

    def forward(self, image_and_trimap):
        rgb = (image_and_trimap[:, :3] - 0.5) / 0.5
        trimap = image_and_trimap[:, 3:4]
        alpha = self.model(pixel_values=torch.cat([rgb, trimap], dim=1)).alphas
        return alpha.clamp(0.0, 1.0)


class FaceParsingWrapper(torch.nn.Module):
    def __init__(self, model):
        super().__init__()
        self.model = model
        self.register_buffer("mean", torch.tensor(IMAGENET_MEAN).view(1, 3, 1, 1))
        self.register_buffer("std", torch.tensor(IMAGENET_STD).view(1, 3, 1, 1))

    def forward(self, image):
        logits = self.model(pixel_values=(image - self.mean) / self.std).logits
        return F.interpolate(logits, size=(SIZE, SIZE), mode="bilinear", align_corners=False)


def static_window_partition(hidden_state, window_size):
    batch_size, height, width, channels = (int(d) for d in hidden_state.shape)
    pad_height = (window_size - height % window_size) % window_size
    pad_width = (window_size - width % window_size) % window_size
    hidden_state = F.pad(hidden_state, (0, 0, 0, pad_width, 0, pad_height))
    padded_height, padded_width = height + pad_height, width + pad_width
    hidden_state = hidden_state.reshape(
        batch_size, padded_height // window_size, window_size, padded_width // window_size, window_size, channels
    )
    windows = hidden_state.permute(0, 1, 3, 2, 4, 5).reshape(-1, window_size, window_size, channels)
    return windows, (padded_height, padded_width)


def static_window_unpartition(windows, window_size, pad_height_width, height_width):
    padded_height, padded_width = (int(d) for d in pad_height_width)
    height, width = (int(d) for d in height_width)
    rows, cols = padded_height // window_size, padded_width // window_size
    batch_size = int(windows.shape[0]) // (rows * cols)
    hidden_state = windows.reshape(batch_size, rows, cols, window_size, window_size, -1)
    hidden_state = hidden_state.permute(0, 1, 3, 2, 4, 5).reshape(batch_size, padded_height, padded_width, -1)
    return hidden_state[:, :height, :width, :]


def static_attention_forward(self, hidden_state, output_attentions=False):
    batch_size, height, width, _ = (int(d) for d in hidden_state.shape)
    tokens = height * width
    qkv = self.qkv(hidden_state).reshape(batch_size, tokens, 3, self.num_heads, -1).permute(2, 0, 3, 1, 4)
    queries, keys, values = qkv.reshape(3, batch_size * self.num_heads, tokens, -1).unbind(0)
    attention_scores = (queries * self.scale) @ keys.transpose(-2, -1)
    if self.use_relative_position_embeddings:
        attention_scores = static_relative_positions(
            attention_scores, queries, self.rel_pos_h, self.rel_pos_w, height, width
        )
    hidden_state = attention_scores.softmax(dim=-1) @ values
    hidden_state = hidden_state.reshape(batch_size, self.num_heads, height, width, -1).permute(0, 2, 3, 1, 4)
    return (self.proj(hidden_state.reshape(batch_size, height, width, -1)),)


def static_relative_positions(attention_scores, queries, rel_pos_h, rel_pos_w, height, width):
    relative_height = modeling_vitdet.get_rel_pos(height, height, rel_pos_h)
    relative_width = modeling_vitdet.get_rel_pos(width, width, rel_pos_w)
    batch_size, _, dim = (int(d) for d in queries.shape)
    r_q = queries.reshape(batch_size, height, width, dim)
    along_height = torch.einsum("bhwc,hkc->bhwk", r_q, relative_height)
    along_width = torch.einsum("bhwc,wkc->bhwk", r_q, relative_width)
    attention_scores = (
        attention_scores.reshape(batch_size, height, width, height, width)
        + along_height[:, :, :, :, None]
        + along_width[:, :, :, None, :]
    )
    return attention_scores.reshape(batch_size, height * width, height * width)


def freeze_vitdet_positions(wrapper):
    eager_rel_pos = modeling_vitdet.get_rel_pos.__wrapped__
    eager_abs_pos = modeling_vitdet.VitDetEmbeddings.get_absolute_positions
    rel_cache = {}
    abs_cache = {}

    def frozen_rel_pos(q_size, k_size, rel_pos):
        key = (int(q_size), int(k_size), rel_pos.data_ptr())
        if key not in rel_cache:
            rel_cache[key] = eager_rel_pos(q_size, k_size, rel_pos).detach().clone()
        return rel_cache[key]

    def frozen_abs_pos(self, abs_pos_embeddings, has_cls_token, height, width):
        key = (int(height), int(width), abs_pos_embeddings.data_ptr())
        if key not in abs_cache:
            abs_cache[key] = eager_abs_pos(self, abs_pos_embeddings, has_cls_token, height, width).detach().clone()
        return abs_cache[key]

    modeling_vitdet.get_rel_pos = frozen_rel_pos
    modeling_vitdet.window_partition = static_window_partition
    modeling_vitdet.VitDetAttention.forward = static_attention_forward
    modeling_vitdet.window_unpartition = static_window_unpartition
    modeling_vitdet.VitDetEmbeddings.get_absolute_positions = frozen_abs_pos
    with torch.no_grad():
        wrapper(torch.rand(1, 4, SIZE, SIZE))
    return wrapper


def vitmatte(cache):
    model = VitMatteForImageMatting.from_pretrained(VITMATTE_REPO, revision=VITMATTE_REV, cache_dir=cache)
    return freeze_vitdet_positions(VitMatteWrapper(model.eval()).eval())


def face_parsing(cache):
    model = SegformerForSemanticSegmentation.from_pretrained(FACE_REPO, revision=FACE_REV, cache_dir=cache)
    return FaceParsingWrapper(model.eval()).eval()


def face_labels(cache):
    model = SegformerForSemanticSegmentation.from_pretrained(FACE_REPO, revision=FACE_REV, cache_dir=cache)
    return {name: int(i) for i, name in sorted(model.config.id2label.items(), key=lambda kv: int(kv[0]))}


def convert(wrapper, input_name, channels, output_name):
    example = torch.rand(1, channels, SIZE, SIZE)
    with torch.no_grad():
        traced = torch.jit.trace(wrapper, example)
    return ct.convert(
        traced,
        inputs=[ct.TensorType(name=input_name, shape=(1, channels, SIZE, SIZE), dtype=np.float32)],
        outputs=[ct.TensorType(name=output_name, dtype=np.float32)],
        convert_to="mlprogram",
        minimum_deployment_target=ct.target.macOS15,
        compute_precision=ct.precision.FLOAT16,
    )


def smoke(models):
    contracts = {
        "vitmatte_s": ("image_and_trimap", (1, 4, SIZE, SIZE), "alpha", (1, 1, SIZE, SIZE)),
        "face_parsing": ("image", (1, 3, SIZE, SIZE), "logits", (1, 19, SIZE, SIZE)),
    }
    for name, (input_name, input_shape, output_name, output_shape) in contracts.items():
        model = ct.models.CompiledMLModel(str(models / f"{name}.mlmodelc"), compute_units=ct.ComputeUnit.ALL)
        output = model.predict({input_name: np.full(input_shape, 0.5, np.float32)})[output_name]
        if output.shape != output_shape or not np.isfinite(output).all():
            raise SystemExit(f"{name}: bad output {output.shape}")
        print(f"{name}: {input_name}{list(input_shape)} -> {output_name}{list(output.shape)} ok")
    labels = json.loads((models / "face_parsing_labels.json").read_text())
    if sorted(labels.values()) != list(range(19)):
        raise SystemExit("face_parsing_labels.json does not cover classes 0..18")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--out", type=pathlib.Path)
    parser.add_argument("--cache", type=pathlib.Path)
    parser.add_argument("--only", choices=["vitmatte", "face"], default=None)
    parser.add_argument("--smoke", type=pathlib.Path)
    args = parser.parse_args()
    if args.smoke:
        smoke(args.smoke)
        return
    args.out.mkdir(parents=True, exist_ok=True)

    if args.only in (None, "vitmatte"):
        mlmodel = convert(vitmatte(args.cache), "image_and_trimap", 4, "alpha")
        mlmodel.short_description = "ViTMatte-S (Composition-1k): sRGB [0,1] + trimap [0,1] -> alpha [0,1]"
        mlmodel.save(str(args.out / "vitmatte_s.mlpackage"))
        print("saved", args.out / "vitmatte_s.mlpackage")

    if args.only in (None, "face"):
        mlmodel = convert(face_parsing(args.cache), "image", 3, "logits")
        mlmodel.short_description = "SegFormer-B5 CelebAMask-HQ face parsing: sRGB [0,1] -> 19-class logits"
        mlmodel.save(str(args.out / "face_parsing.mlpackage"))
        (args.out / "face_parsing_labels.json").write_text(json.dumps(face_labels(args.cache), indent=2) + "\n")
        print("saved", args.out / "face_parsing.mlpackage")


if __name__ == "__main__":
    main()
PY

rm -rf "${WORK:?}/build" "${WORK:?}/compiled"
echo "Downloading and converting ViTMatte-S and SegFormer-B5 face parsing..."
"$WORK/.venv/bin/python" -I "$WORK/export.py" --out "$WORK/build" --cache "$WORK/hf"
mkdir -p "$WORK/compiled"
for m in $MODELS; do
    echo "Compiling $m..."
    xcrun coremlcompiler compile "$WORK/build/$m.mlpackage" "$WORK/compiled" >/dev/null
done
cp "$WORK/build/face_parsing_labels.json" "$WORK/compiled/"
"$WORK/.venv/bin/python" -I "$WORK/export.py" --smoke "$WORK/compiled"

mkdir -p "$DIR"
for m in $MODELS; do
    rm -rf "${DIR:?}/${m:?}.mlmodelc.new"
    cp -R "$WORK/compiled/$m.mlmodelc" "$DIR/$m.mlmodelc.new"
    rm -rf "${DIR:?}/${m:?}.mlmodelc"
    mv "$DIR/$m.mlmodelc.new" "$DIR/$m.mlmodelc"
done
cp "$WORK/compiled/face_parsing_labels.json" "$DIR/face_parsing_labels.json"

verify
