#!/bin/sh
set -eu

REPO="facebook/sam3"
SHA256="6d06f0a5f84e435071fe6603e61d0b4cc7b40e0d39d487cfd4d67d8cc11cc14a"
SIZE=3439938512
FILES="config.json vocab.json merges.txt tokenizer.json tokenizer_config.json special_tokens_map.json processor_config.json"
DIR="${FILMLAB_SAM3_DIR:-$HOME/Library/Application Support/Filmlab/Models/sam3}"
CHECK_ONLY=0

while [ $# -gt 0 ]; do
    case "$1" in
        --dir) DIR="$2"; shift 2 ;;
        --check) CHECK_ONLY=1; shift ;;
        *) echo "usage: HF_TOKEN=hf_... $0 [--dir DIR] [--check]" >&2; exit 2 ;;
    esac
done

verify() {
    for f in model.safetensors vocab.json merges.txt; do
        [ -s "$DIR/$f" ] || { echo "missing: $DIR/$f" >&2; return 1; }
    done
    echo "Verifying SHA-256 of model.safetensors (3.44 GB)..."
    got=$(shasum -a 256 "$DIR/model.safetensors" | cut -d' ' -f1)
    if [ "$got" != "$SHA256" ]; then
        echo "SHA-256 mismatch (got $got)" >&2
        return 1
    fi
    echo "SAM 3 installed and verified in $DIR"
}

if [ "$CHECK_ONLY" = 1 ]; then verify; exit $?; fi

TOKEN="${HF_TOKEN:-${HUGGING_FACE_HUB_TOKEN:-}}"
if [ -z "$TOKEN" ]; then
    for t in "${HF_HOME:-$HOME/.cache/huggingface}/token" "$HOME/.huggingface/token"; do
        [ -s "$t" ] && TOKEN=$(cat "$t") && break
    done
fi
if [ -z "$TOKEN" ]; then
    echo "No Hugging Face token found." >&2
    echo "1. Accept the license at https://huggingface.co/facebook/sam3" >&2
    echo "2. Run: HF_TOKEN=hf_... $0" >&2
    exit 1
fi

mkdir -p "$DIR"
BASE="https://huggingface.co/$REPO/resolve/main"

fetch() {
    file="$1"
    dest="$2"
    resume="${3:-}"
    code=$(curl -fL --progress-bar ${resume:+-C -} -H "Authorization: Bearer $TOKEN" -w '%{http_code}' -o "$dest" "$BASE/$file") || true
    case "$code" in
        200|206) return 0 ;;
        416)
            rm -f "$dest"
            code=$(curl -fL --progress-bar -H "Authorization: Bearer $TOKEN" -w '%{http_code}' -o "$dest" "$BASE/$file") || true
            [ "$code" = 200 ] && return 0
            echo "download of $file failed ($code)" >&2; return 1 ;;
        401|403)
            echo "Access denied to $REPO/$file ($code). Ensure you accepted the license at https://huggingface.co/facebook/sam3." >&2
            return 1 ;;
        *)
            echo "download of $file failed (${code:-no response})" >&2; return 1 ;;
    esac
}

for f in $FILES; do
    echo "Fetching $f..."
    fetch "$f" "$DIR/$f.part" && mv -f "$DIR/$f.part" "$DIR/$f" || { rm -f "$DIR/$f.part"; exit 1; }
done

if [ -s "$DIR/model.safetensors" ] && [ "$(shasum -a 256 "$DIR/model.safetensors" | cut -d' ' -f1)" = "$SHA256" ]; then
    echo "model.safetensors already verified."
else
    echo "Fetching model.safetensors (3.44 GB, resumable)..."
    part="$DIR/model.safetensors.part"
    rm -f "$DIR/model.safetensors"
    if [ -f "$part" ] && [ "$(wc -c < "$part" | tr -d ' ')" -ge "$SIZE" ]; then rm -f "$part"; fi
    fetch model.safetensors "$part" resume || exit 1
    got=$(shasum -a 256 "$part" | cut -d' ' -f1)
    if [ "$got" != "$SHA256" ]; then
        echo "SHA-256 mismatch (got $got); removing corrupt partial file" >&2
        rm -f "$part"
        exit 1
    fi
    mv -f "$part" "$DIR/model.safetensors"
fi

echo "SAM 3 installed and verified in $DIR"
