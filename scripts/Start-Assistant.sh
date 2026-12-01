#!/usr/bin/env bash
set -euo pipefail
umask 077

root=$(dirname -- "$(readlink -f -- "$0")")
app="$root/bin/home-ai"
if [[ ${0##*/} == home-satellite ]]; then
    cd -- "$root"
    exec "$root/bin/home-satellite" "$@"
fi

config="$root/config/default.json"
if [[ -f "$root/config/local.json" ]]; then
    config="$root/config/local.json"
fi

desktop=false
if [[ ${1-} == --desktop ]]; then
    desktop=true
    shift
fi
arguments=()
voice_index=-1
command_seen=false
help=false
while (( $# )); do
    case $1 in
        --config)
            (( $# > 1 )) || { printf '%s\n' '--config needs a path.' >&2; exit 2; }
            config=$2
            shift 2
            ;;
        --config=*)
            config=${1#*=}
            shift
            ;;
        --profile|--model|--voice-reference)
            if ! $command_seen; then
                (( $# > 1 )) || { printf '%s needs a value.\n' "$1" >&2; exit 2; }
                arguments+=("$1" "$2")
                shift 2
                continue
            fi
            arguments+=("$1")
            shift
            ;;
        --)
            arguments+=("$@")
            break
            ;;
        --help|-h)
            help=true
            arguments+=("$1")
            shift
            ;;
        *)
            if ! $command_seen && [[ $1 != -* ]]; then
                command_seen=true
                if [[ $1 == voice ]]; then
                    voice_index=${#arguments[@]}
                fi
            fi
            arguments+=("$1")
            shift
            ;;
    esac
done
if [[ $config != /* ]]; then
    config="$PWD/$config"
fi
if (( ${#arguments[@]} == 0 )); then
    arguments=(voice)
    voice_index=0
fi
cd -- "$root"
if (( voice_index < 0 )) || $help; then
    exec "$app" --config "$config" "${arguments[@]}"
fi

mkdir -p -- .local/assistant-launch
logs=$(mktemp -d .local/assistant-launch/voice.XXXXXX)
if $desktop; then
    exec >"$logs/assistant.log" 2>&1
fi

app_pid=
model_pid=
cleanup() {
    local status=$?
    if [[ -n $app_pid ]]; then
        kill "$app_pid" 2>/dev/null || true
        wait "$app_pid" 2>/dev/null || true
    fi
    if [[ -n $model_pid ]]; then
        kill "$model_pid" 2>/dev/null || true
        wait "$model_pid" 2>/dev/null || true
    fi
    if (( status != 0 )) && $desktop && command -v notify-send >/dev/null; then
        notify-send 'Home AI could not start or continue' "See $root/$logs/assistant.log" || true
    fi
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

exec 9>.local/assistant-launch/voice.lock
flock -n 9 || { printf '%s\n' 'Home AI is already running from this installation.' >&2; exit 1; }

launch_values=$(python3 - "$config" <<'PY'
import ipaddress
import json
import sys
from pathlib import Path
from urllib.parse import urlsplit

config = json.loads(Path(sys.argv[1]).read_text(encoding="utf-8"))
try:
    endpoint = urlsplit(config["llm"]["endpoint"])
    valid = (
        endpoint.scheme == "http"
        and endpoint.hostname
        and ipaddress.ip_address(endpoint.hostname).is_loopback
        and endpoint.port != 0
        and endpoint.username is None
        and endpoint.password is None
        and endpoint.path in ("", "/")
        and not endpoint.query
        and not endpoint.fragment
    )
except ValueError:
    valid = False
if not valid:
    sys.exit("The fast model needs a local HTTP endpoint such as http://127.0.0.1:8080.")

launch_file = Path(".local/launcher.json")
launch = json.loads(launch_file.read_text(encoding="utf-8")) if launch_file.exists() else {}
print(endpoint.hostname)
print(endpoint.port or 80)
print("registered" if config["llm"].get("deployment_registry") else "unregistered")
print(launch.get("server", ""))
print(launch.get("fast_model", ""))
PY
)
mapfile -t launch <<< "$launch_values"
host=${launch[0]}
port=${launch[1]}
registered=${launch[2]}
server=${launch[3]-}
fast_model=${launch[4]-}
authority=$host
if [[ $host == *:* ]]; then
    authority="[$host]"
fi
endpoint="http://$authority:$port"

model_ready() {
    local health
    health=$(curl --noproxy '*' --silent --fail --max-time 1 "$endpoint/health") &&
        [[ $health =~ \"status\"[[:space:]]*:[[:space:]]*\"ok\" ]]
}

if ! model_ready; then
    if python3 - "$host" "$port" <<'PY'
import socket
import sys

try:
    with socket.create_connection((sys.argv[1], int(sys.argv[2])), timeout=0.4):
        pass
except OSError:
    sys.exit(1)
PY
    then
        printf 'Waiting for the local model already listening at %s.\n' "$endpoint"
    elif [[ -z $server || -z $fast_model || $registered == registered ]]; then
        printf 'Start the configured local model at %s before opening Home AI.\n' "$endpoint" >&2
        exit 1
    else
        [[ -x $server && -f $fast_model ]] || {
            printf '%s\n' 'The configured llama-server executable or fast model is missing. Rerun the installer with the correct paths.' >&2
            exit 1
        }
        "$server" --offline --host "$host" --port "$port" --no-ui --model "$fast_model" \
            --cors-origins "$endpoint" --no-cors-credentials --gpu-layers all --parallel 4 \
            --ctx-size 16384 --flash-attn auto --temp 0 --cache-ram 0 --no-cache-idle-slots \
            --log-verbosity 4 >"$logs/fast-model.log" 2>&1 9>&- &
        model_pid=$!
    fi
    deadline=$(( SECONDS + 120 ))
    while ! model_ready; do
        if { [[ -n $model_pid ]] && ! kill -0 "$model_pid" 2>/dev/null; } || (( SECONDS >= deadline )); then
            printf 'The fast model did not become ready at %s. Launch logs are under %s/%s.\n' "$endpoint" "$root" "$logs" >&2
            exit 1
        fi
        sleep 0.25
    done
fi

"$app" --config "$config" "${arguments[@]:0:voice_index+1}" \
    --manage-deep-model 120 "${arguments[@]:voice_index+1}" 9>&- &
app_pid=$!
status=0
wait "$app_pid" || status=$?
app_pid=
exit "$status"
