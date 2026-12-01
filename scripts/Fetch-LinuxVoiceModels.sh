#!/usr/bin/env bash
set -euo pipefail
umask 077

local_dir=${1:?Pass the installation .local directory}
download_dir="$local_dir/downloads"
model_dir="$local_dir/models"
mkdir -p -- "$download_dir"

matches_hash() {
    [[ -f $2 ]] && [[ $(sha256sum -- "$2" | cut -d ' ' -f 1) == "$1" ]]
}

fetch() {
    local sha=$1 url=$2 output=$3 part
    if matches_hash "$sha" "$output"; then
        return
    fi
    mkdir -p -- "$(dirname -- "$output")"
    part=$(mktemp "$output.part.XXXXXX")
    if curl --proto '=https' --proto-redir '=https' --fail --location --retry 2 \
        --connect-timeout 15 --show-error --progress-bar --output "$part" "$url" &&
        matches_hash "$sha" "$part"; then
        mv -f -- "$part" "$output"
    else
        rm -f -- "$part"
        printf 'Download or SHA-256 check failed for %s.\n' "$output" >&2
        return 1
    fi
}

case "$(uname -m)" in
    x86_64) piper_arch=x86_64; piper_hash=3fb3d58b4ac42bd69d38948acdbeab335eee7e599984169d28fb0082496649ad ;;
    aarch64) piper_arch=aarch64; piper_hash=f216660f6225a165155839110cd387947d69618f014f3d1c56729fdedb6557cc ;;
    *) printf '%s\n' 'The bundled Piper runtime needs x86-64 or ARM64 Linux.' >&2; exit 1 ;;
esac
archive="piper-phonemize_linux_$piper_arch.tar.gz"
runtime="$local_dir/piper-phonemize"
if [[ ! -f "$runtime/lib/libespeak-ng.so.1" || ! -d "$runtime/share/espeak-ng-data" ]]; then
    fetch "$piper_hash" \
        "https://github.com/rhasspy/piper-phonemize/releases/download/2023.11.14-4/$archive" \
        "$download_dir/$archive"
    mkdir -p -- "$runtime"
    tar --extract --gzip --file "$download_dir/$archive" --directory "$runtime" \
        --strip-components=1 --no-same-owner --skip-old-files \
        piper_phonemize/lib/libespeak-ng.so.1.52.0.1 \
        piper_phonemize/lib/libespeak-ng.so.1 piper_phonemize/share/espeak-ng-data
fi
if [[ ${2-} == --phonemizer-only ]]; then
    exit 0
fi

asr=https://huggingface.co/csukuangfj/sherpa-onnx-streaming-zipformer-en-2023-06-21/resolve/9a65b6ea94c311ca770c2bf895b30f456a22d703
asr_dir="$model_dir/stt-zipformer-en-general"
fetch 32c98281c7bd8b63e3e142d007251b37f120572e8fdea9a4f5a79ce22b10ec4f "$asr/encoder-epoch-99-avg-1.int8.onnx?download=true" "$asr_dir/encoder-epoch-99-avg-1.int8.onnx"
fetch 9da02b77cb08826756ec6a88635f35a40374e4164e7c6359121a9145958a6ceb "$asr/decoder-epoch-99-avg-1.onnx?download=true" "$asr_dir/decoder-epoch-99-avg-1.onnx"
fetch 831477d390e59a61f1b6a6f763b9903e6c6366ff6034f1ddba613be82637122f "$asr/joiner-epoch-99-avg-1.int8.onnx?download=true" "$asr_dir/joiner-epoch-99-avg-1.int8.onnx"
fetch 49e3c2646595fd907228b3c6787069658f67b17377c60aeb8619c4551b2316fb "$asr/tokens.txt?download=true" "$asr_dir/tokens.txt"

release=https://github.com/k2-fsa/sherpa-onnx/releases/download
fetch 9e2449e1087496d8d4caba907f23e0bd3f78d91fa552479bb9c23ac09cbb1fd6 \
    "$release/asr-models/silero_vad.onnx" "$model_dir/silero-vad.onnx"

wake=sherpa-onnx-kws-zipformer-gigaspeech-3.3M-2024-01-01
wake_files=(
    encoder-epoch-12-avg-2-chunk-16-left-64.int8.onnx
    decoder-epoch-12-avg-2-chunk-16-left-64.int8.onnx
    joiner-epoch-12-avg-2-chunk-16-left-64.int8.onnx
    tokens.txt bpe.model
)
wake_members=()
for file in "${wake_files[@]}"; do
    wake_members+=("$wake/$file")
done
for member in "${wake_members[@]}"; do
    if [[ ! -s "$model_dir/turn/$member" ]]; then
        archive="$wake.tar.bz2"
        fetch f170013b4716e41b62b9bfd809687c207cef798ef9bc6534d524e17af9b6561a \
            "$release/kws-models/$archive" "$download_dir/$archive"
        mkdir -p -- "$model_dir/turn"
        tar --extract --bzip2 --file "$download_dir/$archive" \
            --directory "$model_dir/turn" --no-same-owner "${wake_members[@]}"
        break
    fi
done
fetch 2bb026316b14a660486a75b1733cd3fbab8c2fd0314dc9af7be49f8cca967e4f \
    "https://huggingface.co/pipecat-ai/smart-turn-v3/resolve/f766f81d3cfdf7737ac64aad813d91bbfd56bf93/smart-turn-v3.2-cpu.onnx" \
    "$model_dir/turn/smart-turn-v3.2-cpu.onnx"

speaker=vits-piper-en_US-ryan-low
if [[ ! -f "$model_dir/$speaker/en_US-ryan-low.onnx" || ! -f "$model_dir/$speaker/tokens.txt" ]]; then
    archive="$speaker.tar.bz2"
    fetch 08d0522884652402b32d6995d9df776e85c7451a333fabe97e9e4635faf568ac "$release/tts-models/$archive" "$download_dir/$archive"
    tar --extract --bzip2 --file "$download_dir/$archive" --directory "$model_dir" --no-same-owner --skip-old-files
fi
