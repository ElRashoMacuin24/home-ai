#!/usr/bin/env bash
set -euo pipefail
umask 077

usage() {
    cat <<'EOF'
Usage: bash scripts/Install-Linux.sh [options]
  --build                 Build the native release from this checkout.
  --binary-dir DIR        Use existing native release binaries (default: target/release).
  --models DIR            Link existing speech models, including the English wake bundle.
  --fetch-voice-models    Get verified stock speech, wake, and Linux Piper assets.
                          With linked models, install only the Piper runtime.
  --llama-server FILE     Local llama-server built for your CPU or GPU.
  --fast-model FILE       GGUF to start when the fast model endpoint is idle.
  --deep-model FILE       Optional GGUF for the deep model and two-tier routing.
  --prefix DIR            Install location (default: $XDG_DATA_HOME/home-ai).

Reinstalling preserves saved settings, custom configuration, and local data.
Use an existing local model server, or give both --llama-server and --fast-model.
The default language-model prompts expect Qwen-compatible GGUFs.
EOF
}

die() { printf '%s\n' "$*" >&2; exit 1; }

source_root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
data_dir=${XDG_DATA_HOME:-"$HOME/.local/share"}
prefix="$data_dir/home-ai"
binary_dir="$source_root/target/release"
prebuilt=false
models=
server=
fast_model=
deep_model=
build=false
fetch=false
while (( $# )); do
    case $1 in
        -h|--help) usage; exit 0 ;;
        --build) build=true; shift ;;
        --fetch-voice-models) fetch=true; shift ;;
        --binary-dir|--prefix|--models|--llama-server|--fast-model|--deep-model)
            (( $# > 1 )) && [[ -n $2 ]] || die "$1 needs a path."
            case $1 in
                --binary-dir) binary_dir=$2; prebuilt=true ;;
                --prefix) prefix=$2 ;;
                --models) models=$2 ;;
                --llama-server) server=$2 ;;
                --fast-model) fast_model=$2 ;;
                --deep-model) deep_model=$2 ;;
            esac
            shift 2
            ;;
        *) die "Unknown install option: $1. Run with --help." ;;
    esac
done

command -v python3 >/dev/null || die 'Install Python 3 before running the installer.'
command -v curl >/dev/null || die 'Install curl before running the installer.'
command -v flock >/dev/null || die 'Install util-linux before running the installer.'
if [[ -n $server || -n $fast_model || -n $deep_model ]]; then
    [[ -x $server && -f $fast_model ]] || die 'Provide an executable --llama-server and an existing --fast-model GGUF together.'
    server=$(realpath -- "$server")
    fast_model=$(realpath -- "$fast_model")
    if [[ -n $deep_model ]]; then
        [[ -f $deep_model ]] || die '--deep-model must point to an existing GGUF.'
        deep_model=$(realpath -- "$deep_model")
    fi
fi
if [[ -n $models ]]; then
    [[ -d $models ]] || die '--models must point to an existing directory.'
    models=$(realpath -- "$models")
fi

if $build; then
    ! $prebuilt || die 'Choose either --build or --binary-dir.'
    [[ -f "$source_root/Cargo.toml" ]] || die 'Use --build from the Home AI source checkout.'
    command -v cargo >/dev/null || die 'Install stable Rust or supply --binary-dir.'
    (
        cd -- "$source_root"
        cargo build --locked --release --target-dir "$source_root/target" \
            -p home-ai -p home-tts -p home-satellite -p home-exploration -p home-evals -p home-trainer
    )
fi

binaries=()
for name in home-ai home-tts-worker home-satellite home-security home-evals home-trainer; do
    if [[ ! -x "$binary_dir/$name" || $(head -c 4 -- "$binary_dir/$name") != $'\x7fELF' ]]; then
        die "Native Linux $name is missing from $binary_dir. Use --build or --binary-dir with binaries for this system."
    fi
    binaries+=("$binary_dir/$name")
done

prefix=$(realpath -m -- "$prefix")
launcher="$prefix/Start-Assistant.sh"
cli="$HOME/.local/bin/home-ai"
satellite="$HOME/.local/bin/home-satellite"
desktop="$data_dir/applications/io.homeai.HomeAI.desktop"
for name in "$prefix" "$server" "$fast_model" "$deep_model"; do
    [[ $name != *$'\n'* && $name != *$'\r'* ]] || die 'Install and model paths must fit on one line.'
done

for link in "$cli" "$satellite"; do
    if [[ -e $link || -L $link ]]; then
        [[ -L $link && $(readlink -- "$link") == "$launcher" ]] ||
            die "The command at $link is already in use."
    fi
done
if [[ -e $desktop || -L $desktop ]]; then
    [[ ! -L $desktop ]] && grep -Fqx -- "X-HomeAI-InstallPath=$prefix" "$desktop" ||
        die "The application entry at $desktop is already in use."
fi

if [[ -n $models && ( -e "$prefix/.local/models" || -L "$prefix/.local/models" ) ]]; then
    [[ $(realpath -- "$prefix/.local/models") == "$models" ]] ||
        die "This installation already has model storage at $prefix/.local/models."
fi
linked_models=$models
if [[ -z $linked_models && -L "$prefix/.local/models" ]]; then
    linked_models=$(realpath -- "$prefix/.local/models")
fi
if [[ -n $linked_models ]]; then
    wake_bundle="$linked_models/turn/sherpa-onnx-kws-zipformer-gigaspeech-3.3M-2024-01-01"
    for wake_asset in encoder-epoch-12-avg-2-chunk-16-left-64.int8.onnx \
        decoder-epoch-12-avg-2-chunk-16-left-64.int8.onnx \
        joiner-epoch-12-avg-2-chunk-16-left-64.int8.onnx tokens.txt bpe.model; do
        [[ -s "$wake_bundle/$wake_asset" ]] ||
            die "The shared speech models need the English wake asset $wake_bundle/$wake_asset. Provide a complete --models directory or install stock assets with --fetch-voice-models into a fresh prefix."
    done
fi
[[ -f "$source_root/config/default.json" ]] || die 'The Home AI default configuration is missing.'
"$binary_dir/home-ai" --version ||
    die 'Home AI could not start. Check that the binary matches this Linux architecture and that the ALSA runtime is installed.'
mkdir -p -- "$prefix/bin" "$prefix/config" "$prefix/.local" "$HOME/.local/bin" "$(dirname -- "$desktop")"

install -m 0755 -- "${binaries[@]}" "$prefix/bin"
install -m 0755 -- "$source_root/scripts/Start-Assistant.sh" "$launcher"
if [[ -n $models && ! -e "$prefix/.local/models" ]]; then
    ln -s -- "$models" "$prefix/.local/models"
fi
if $fetch; then
    if [[ -L "$prefix/.local/models" ]]; then
        bash "$source_root/scripts/Fetch-LinuxVoiceModels.sh" "$prefix/.local" --phonemizer-only
    else
        bash "$source_root/scripts/Fetch-LinuxVoiceModels.sh" "$prefix/.local"
    fi
fi

python3 - "$source_root/config/default.json" "$prefix" "$desktop" "$server" "$fast_model" "$deep_model" <<'PY'
import json
import re
import sys
from pathlib import Path
from tempfile import NamedTemporaryFile

source, prefix, desktop = map(Path, sys.argv[1:4])
server, fast, deep = sys.argv[4:7]
default_config = prefix / "config/default.json"


def write(path, text):
    with NamedTemporaryFile(mode="w", encoding="utf-8", dir=path.parent, delete=False) as output:
        output.write(text)
    Path(output.name).replace(path)


def write_json(path, value):
    write(path, json.dumps(value, ensure_ascii=False, indent=2) + "\n")


new_config = not default_config.exists()
if new_config:
    config = json.loads(source.read_text(encoding="utf-8"))
    for model in config.get("assistant_models", []):
        if model.get("server", "").endswith(".exe"):
            model.pop("server")
            model.pop("weights", None)
    write_json(default_config, config)
if deep:
    local_config = prefix / "config/local.json"
    config_path = local_config if local_config.exists() else default_config
    config = json.loads(config_path.read_text(encoding="utf-8"))
    config["phase2"].update(deep_server=server, deep_weights=deep)
    write_json(config_path, config)

preferences = prefix / ".local/assistant-settings.json"
if new_config and not deep and not preferences.exists():
    write_json(preferences, {"model_id": "qwen-fast"})
if server:
    write_json(prefix / ".local/launcher.json", {"server": server, "fast_model": fast})

# Desktop entry string escaping follows the desktop specification before Exec parsing.
launcher = str(prefix / "Start-Assistant.sh")
quoted = re.sub(r'(["`$\\])', r'\\\1', launcher.replace("%", "%%")).replace("\\", "\\\\")
write(
    desktop,
    "[Desktop Entry]\n"
    "Type=Application\n"
    "Name=Home AI\n"
    f'Exec=/usr/bin/env bash "{quoted}" --desktop\n'
    "Terminal=false\n"
    "Icon=multimedia-volume-control\n"
    "Categories=Utility;\n"
    f"X-HomeAI-InstallPath={prefix}\n",
)
PY

if [[ ! -L $cli ]]; then
    ln -s -- "$launcher" "$cli"
fi
if [[ ! -L $satellite ]]; then
    ln -s -- "$launcher" "$satellite"
fi

printf 'Home AI is installed at %s.\nOpen Home AI from your app menu or run %s.\n' "$prefix" "$cli"
if [[ ! -f "$prefix/.local/models/silero-vad.onnx" ]]; then
    printf '%s\n' 'Set up speech models with --models or --fetch-voice-models before starting voice.'
elif [[ ! -f "$prefix/.local/piper-phonemize/lib/libespeak-ng.so.1" ]]; then
    printf '%s\n' 'Stock Piper needs the native speech library. Use --fetch-voice-models to install it.'
fi
