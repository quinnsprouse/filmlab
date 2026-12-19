#!/bin/sh
set -eu

DIR="${FILMLAB_MODELS_DIR:-$HOME/Library/Application Support/Filmlab/Models}"
WORK="${FILMLAB_FAST_DEPTH_WORK:-$HOME/Library/Caches/Filmlab/fast-depth-export}"
MODEL="depth_anything_v2_small"
FUNCTIONS="landscape_518x392 portrait_392x518"
CHECK_ONLY=0

while [ $# -gt 0 ]; do
    case "$1" in
        --dir) DIR="$2"; shift 2 ;;
        --work) WORK="$2"; shift 2 ;;
        --check) CHECK_ONLY=1; shift ;;
        *) echo "usage: $0 [--dir DIR] [--work DIR] [--check]" >&2; exit 2 ;;
    esac
done

verify() {
    [ -s "$DIR/$MODEL.mlmodelc/coremldata.bin" ] || { echo "missing: $DIR/$MODEL.mlmodelc" >&2; return 1; }
    for f in $FUNCTIONS; do
        grep -q "$f" "$DIR/$MODEL.mlmodelc/metadata.json" || { echo "$MODEL: function $f missing" >&2; return 1; }
    done
    echo "Fast depth model installed in $DIR/$MODEL.mlmodelc"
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
import pathlib

import coremltools as ct
import numpy as np
import torch
from transformers import AutoModelForDepthEstimation
from transformers.models.depth_anything import modeling_depth_anything
from transformers.models.dinov2 import modeling_dinov2

REPO = "depth-anything/Depth-Anything-V2-Small-hf"
REV = "5426e4f0f36572d16453bbda7a8389317b1bef99"
NAME = "depth_anything_v2_small"
SHAPES = {"landscape_518x392": (392, 518), "portrait_392x518": (518, 392)}
PATCH = 14
IMAGENET_MEAN = (0.485, 0.456, 0.406)
IMAGENET_STD = (0.229, 0.224, 0.225)


class RelativeDepth(torch.nn.Module):
    def __init__(self, model):
        super().__init__()
        self.model = model
        self.register_buffer("mean", torch.tensor(IMAGENET_MEAN).view(1, 3, 1, 1))
        self.register_buffer("std", torch.tensor(IMAGENET_STD).view(1, 3, 1, 1))

    def forward(self, frame):
        return self.model(pixel_values=(frame - self.mean) / self.std).predicted_depth


def freeze_positions(wrapper):
    eager = modeling_dinov2.Dinov2Embeddings.interpolate_pos_encoding
    frozen_cache = {}

    def frozen(self, embeddings, height, width):
        key = (int(height), int(width))
        if key not in frozen_cache:
            frozen_cache[key] = eager(self, embeddings, height, width).detach().clone()
        return frozen_cache[key]

    modeling_dinov2.Dinov2Embeddings.interpolate_pos_encoding = frozen
    with torch.no_grad():
        for height, width in SHAPES.values():
            wrapper(torch.rand(1, 3, height, width))
    return wrapper


def pin_patch_grid(height, width):
    grid = (height // PATCH, width // PATCH)
    for stage in (modeling_depth_anything.DepthAnythingNeck, modeling_depth_anything.DepthAnythingDepthEstimationHead):
        eager = stage.__dict__.get("eager_forward", stage.forward)
        stage.eager_forward = eager
        stage.forward = lambda self, hidden_states, patch_height=None, patch_width=None, eager=eager: eager(self, hidden_states, *grid)


def convert(wrapper, height, width):
    pin_patch_grid(height, width)
    example = torch.rand(1, 3, height, width)
    with torch.no_grad():
        traced = torch.jit.trace(wrapper, example)
    return ct.convert(
        traced,
        inputs=[ct.TensorType(name="frame", shape=(1, 3, height, width), dtype=np.float16)],
        outputs=[ct.TensorType(name="inverse_depth", dtype=np.float16)],
        convert_to="mlprogram",
        minimum_deployment_target=ct.target.macOS15,
        compute_precision=ct.precision.FLOAT16,
        compute_units=ct.ComputeUnit.CPU_AND_NE,
    )


def export(out, cache):
    out.mkdir(parents=True, exist_ok=True)
    model = AutoModelForDepthEstimation.from_pretrained(REPO, revision=REV, cache_dir=cache).eval()
    wrapper = freeze_positions(RelativeDepth(model).eval())
    descriptor = ct.utils.MultiFunctionDescriptor()
    for function, (height, width) in SHAPES.items():
        single = out / f"{function}.mlpackage"
        convert(wrapper, height, width).save(str(single))
        descriptor.add_function(str(single), src_function_name="main", target_function_name=function)
    descriptor.default_function_name = "landscape_518x392"
    ct.utils.save_multifunction(descriptor, str(out / f"{NAME}.mlpackage"))
    print("saved", out / f"{NAME}.mlpackage")


def smoke(models):
    for function, (height, width) in SHAPES.items():
        model = ct.models.CompiledMLModel(
            str(models / f"{NAME}.mlmodelc"), compute_units=ct.ComputeUnit.CPU_AND_NE, function_name=function
        )
        frame = np.linspace(0.0, 1.0, 3 * height * width, dtype=np.float16).reshape(1, 3, height, width)
        output = model.predict({"frame": frame})["inverse_depth"]
        if output.shape != (1, height, width) or not np.isfinite(output).all():
            raise SystemExit(f"{function}: bad output {output.shape}")
        print(f"{function}: frame[1, 3, {height}, {width}] -> inverse_depth{list(output.shape)} ok")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--out", type=pathlib.Path)
    parser.add_argument("--cache", type=pathlib.Path)
    parser.add_argument("--smoke", type=pathlib.Path)
    args = parser.parse_args()
    if args.smoke:
        smoke(args.smoke)
    else:
        export(args.out, args.cache)


if __name__ == "__main__":
    main()
PY

rm -rf "${WORK:?}/build" "${WORK:?}/compiled"
echo "Downloading and converting Depth Anything V2 Small (Apache-2.0)..."
"$WORK/.venv/bin/python" -I "$WORK/export.py" --out "$WORK/build" --cache "$WORK/hf"
mkdir -p "$WORK/compiled"
echo "Compiling $MODEL..."
xcrun coremlcompiler compile "$WORK/build/$MODEL.mlpackage" "$WORK/compiled" >/dev/null
"$WORK/.venv/bin/python" -I "$WORK/export.py" --smoke "$WORK/compiled"

mkdir -p "$DIR"
rm -rf "${DIR:?}/$MODEL.mlmodelc.new"
cp -R "$WORK/compiled/$MODEL.mlmodelc" "$DIR/$MODEL.mlmodelc.new"
rm -rf "${DIR:?}/$MODEL.mlmodelc"
mv "$DIR/$MODEL.mlmodelc.new" "$DIR/$MODEL.mlmodelc"

verify
