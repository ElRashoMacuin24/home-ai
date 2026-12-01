#!/usr/bin/env bash
set -euo pipefail

usage() {
    cat <<'EOF'
Usage: sudo bash scripts/Install-PiSatelliteService.sh \
    --user USER --directory SATELLITE_INSTALL --core IP:PORT --room ROOM \
    --input-id ALSA_ID --output-id ALSA_ID \
    [--cert CORE_CERT.der --token ROOM.token] [--wake-phrase PHRASE] [--cues FILE]

Pass the core certificate and this room's token on first install or to rotate
credentials. Omit both to use the installed pair. The installation directory
must contain home-satellite, .local/models/silero-vad.onnx, and .local/models/turn.
Use brackets around an IPv6 address. Wyoming is managed independently.
EOF
}

fail() {
    printf '%s\n' "$*" >&2
    exit 1
}

user= directory= core= room= input= output= cert= token= phrase= cues=
while (($#)); do
    case $1 in
        -h|--help) usage; exit 0 ;;
        --user|--directory|--core|--room|--input-id|--output-id|--cert|--token|--wake-phrase|--cues)
            (($# >= 2)) && [[ -n $2 && $2 != --* ]] || fail "Missing value for $1."
            case $1 in
                --user) user=$2 ;;
                --directory) directory=$2 ;;
                --core) core=$2 ;;
                --room) room=$2 ;;
                --input-id) input=$2 ;;
                --output-id) output=$2 ;;
                --cert) cert=$2 ;;
                --token) token=$2 ;;
                --wake-phrase) phrase=$2 ;;
                --cues) cues=$2 ;;
            esac
            shift 2 ;;
        *) fail "Unknown option $1. Use --help for the supported options." ;;
    esac
done

[[ -n $user && -n $directory && -n $core && -n $room && -n $input && -n $output ]] ||
    fail 'Provide the service user, installation directory, core address, room, and both ALSA endpoint IDs.'
[[ $user =~ ^[a-zA-Z_][a-zA-Z0-9_-]*$ ]] || fail 'Use an existing local service account.'
[[ $room =~ ^[a-zA-Z0-9_-]{1,64}$ ]] || fail 'Use the provisioned room identifier.'
[[ $core =~ ^(([0-9]{1,3}\.){3}[0-9]{1,3}|\[[0-9a-fA-F:.]+\]):([0-9]{1,5})$ ]] &&
    ((10#${BASH_REMATCH[3]} >= 1 && 10#${BASH_REMATCH[3]} <= 65535)) ||
    fail 'Use a numerical core address and a port from 1 to 65535.'
[[ $input == alsa:?* && $output == alsa:?* ]] ||
    fail 'Copy both full ALSA IDs from home-satellite probe.'
if [[ -n $cert || -n $token ]]; then
    [[ -f $cert && -s $cert && -f $token && $(stat -c %s -- "$token") == 32 ]] ||
        fail 'Provide a DER certificate and its matching 32-byte room token together.'
fi
[[ $EUID == 0 && -d /run/systemd/system ]] || fail 'Run with sudo on a Pi with systemd.'
uid=$(id -u -- "$user") || fail 'The service user does not exist.'
((uid != 0)) || fail 'The satellite must run under a non-root account.'
getent group audio >/dev/null || fail 'The audio group is missing.'

directory=$(realpath -e -- "$directory")
binary="$directory/home-satellite"
vad="$directory/.local/models/silero-vad.onnx"
wake="$directory/.local/models/turn"
runuser -u "$user" -- test -x "$binary" &&
    runuser -u "$user" -- test -r "$vad" &&
    runuser -u "$user" -- test -d "$wake" ||
    fail 'The service user needs access to the satellite executable and local voice models.'
if [[ -n $cues ]]; then
    cues=$(realpath -e -- "$cues")
    [[ -f $cues ]] && runuser -u "$user" -- test -r "$cues" ||
        fail 'The service user cannot read the cue settings file.'
fi

unit=home-ai-satellite.service
unit_dir=/etc/systemd/system
credentials=/etc/home-ai-satellite
[[ ! -L $credentials && ! -L $unit_dir/$unit ]] ||
    fail 'The existing Home AI service uses a symbolic link. Inspect it before replacing the service.'
install -d -m 0700 -o root -g root -- "$credentials"
stage=$(mktemp -d "$credentials/.install.XXXXXXXX")
unit_stage=
cleanup() {
    rm -f -- "$stage/$unit" "$stage/server-cert.der" "$stage/room.token"
    rmdir -- "$stage"
    if [[ -n $unit_stage ]]; then
        rm -f -- "$unit_stage"
    fi
}
trap cleanup EXIT
if [[ -n $cert ]]; then
    install -m 0600 -- "$cert" "$stage/server-cert.der"
    install -m 0600 -- "$token" "$stage/room.token"
else
    [[ -f $credentials/server-cert.der && -s $credentials/server-cert.der &&
        -f $credentials/room.token && $(stat -c %s -- "$credentials/room.token") == 32 ]] ||
        fail 'First installation requires the core certificate and room token.'
fi

quote_exec_argument() {
    local value=$1
    [[ ! $value =~ [[:cntrl:]] ]] || fail 'Service arguments cannot contain control characters.'
    value=${value//\\/\\\\}
    value=${value//\"/\\\"}
    value=${value//%/%%}
    value=${value//\$/\$\$}
    printf '"%s"' "$value"
}

args=("$binary" live --headless --core "$core" --room "$room" --input-id "$input"
    --output-id "$output" --vad "$vad" --wake-dir "$wake")
if [[ -n $phrase ]]; then
    args+=(--wake-phrase "$phrase")
fi
if [[ -n $cues ]]; then
    args+=(--cues "$cues")
fi

{
    cat <<EOF
[Unit]
Description=Home AI native room satellite
Wants=network-online.target
After=network-online.target sound.target
StartLimitIntervalSec=0

[Service]
Type=exec
User=$user
SupplementaryGroups=audio
LoadCredential=server-cert.der:$credentials/server-cert.der
LoadCredential=room.token:$credentials/room.token
UMask=0077
NoNewPrivileges=yes
Restart=always
RestartSec=5s
KillSignal=SIGINT
TimeoutStopSec=10s
EOF
    printf 'ExecStart='
    for arg in "${args[@]}"; do
        quote_exec_argument "$arg"
        printf ' '
    done
    printf '%s\n' '--cert "%d/server-cert.der" --token "%d/room.token"'
    printf '\n[Install]\nWantedBy=multi-user.target\n'
} >"$stage/$unit"

systemd-analyze verify "$stage/$unit"
unit_stage=$(mktemp "$unit_dir/.home-ai-satellite.XXXXXXXX")
install -m 0644 -- "$stage/$unit" "$unit_stage"
if [[ -n $cert ]]; then
    mv -Tf -- "$stage/server-cert.der" "$credentials/server-cert.der"
    mv -Tf -- "$stage/room.token" "$credentials/room.token"
fi
mv -Tf -- "$unit_stage" "$unit_dir/$unit"
systemctl daemon-reload
systemctl enable "$unit"
systemctl restart "$unit"
printf 'Home AI satellite service enabled. View its connection log with journalctl -u %s.\n' "$unit"
