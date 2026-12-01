#!/bin/sh
# Guest-side fixture for Test-KaliSshInventory.ps1. Run as root in Kali WSL.
set -eu

fail() {
    printf '%s\n' "$*" >&2
    exit 1
}

usage() {
    fail 'Usage: kali-ssh-inventory-fixture.sh start TAG PORT PUBLICKEY | log TAG | cleanup TAG [PORT]'
}

[ "$#" -ge 2 ] || usage
operation=$1
tag=$2
case "$tag" in ''|*[!a-f0-9]*) usage;; esac
[ "${#tag}" -eq 10 ] || usage
[ "$(id -u)" -eq 0 ] || fail 'Run the fixture helper as root inside Kali WSL.'

account="homeaissh$tag"
marker="Home AI SSH inventory $tag"
fixture="/run/homeai-ssh-$tag"
config="$fixture/sshd_config"

validate_port() {
    case "$1" in ''|*[!0-9]*) fail 'Invalid SSH fixture port.';; esac
    [ "${#1}" -le 5 ] && [ "$1" -ge 20000 ] && [ "$1" -le 65535 ] ||
        fail 'SSH fixture port must be in 20000–65535.'
}

check_fixture() {
    [ ! -L "$fixture" ] &&
        { [ ! -e "$fixture" ] || { [ -d "$fixture" ] && [ "$(stat -c '%u:%a' -- "$fixture")" = '0:711' ]; }; } ||
        fail "Refusing to use an unexpected fixture path: $fixture"
}

listeners() {
    ss -H -ltn "sport = :$1"
}

stop_listener() {
    [ -f "$fixture/sshd.pid" ] || return 0
    pid=$(cat -- "$fixture/sshd.pid") || fail 'Could not read the SSH fixture PID.'
    case "$pid" in ''|*[!0-9]*) fail 'Invalid SSH fixture PID.';; esac
    [ "$pid" -gt 1 ] || fail 'Invalid SSH fixture PID.'
    [ -e "/proc/$pid/cmdline" ] || return 0
    # sshd may update its process title, but retains its config argument.
    command_line=$(tr '\000' ' ' < "/proc/$pid/cmdline") ||
        fail "Could not verify SSH fixture process $pid."
    executable=$(readlink "/proc/$pid/exe") ||
        fail "Could not verify SSH fixture executable for process $pid."
    case "$command_line" in
        *" -f $config "*) ;;
        *) fail "Refusing to stop an unrelated process at PID $pid.";;
    esac
    [ "$executable" = "$(readlink -f /usr/sbin/sshd)" ] ||
        fail "Refusing to stop an unrelated executable at PID $pid."
    kill -TERM "$pid" || fail "Could not stop SSH fixture process $pid."
}

remove_account() {
    entry=$(getent passwd "$account") || return 0
    IFS=: read -r name password uid gid comment home shell <<EOF
$entry
EOF
    case "$uid" in ''|*[!0-9]*) fail 'Invalid SSH fixture account UID.';; esac
    [ "$name" = "$account" ] && [ "$comment" = "$marker" ] &&
        [ "$uid" -gt 0 ] && [ "$home" = / ] && [ "$shell" = /bin/sh ] ||
        fail "Refusing to remove an unrelated account: $account"
    if [ -f "$fixture/uid" ]; then
        [ "$(cat -- "$fixture/uid")" = "$uid" ] ||
            fail "Refusing to remove an account whose UID changed: $account"
    fi

    # PAM may take a moment to release the user's last process after logout.
    attempt=0
    while :; do
        if error=$(userdel "$account" 2>&1); then return 0; else result=$?; fi
        if ! getent passwd "$account" >/dev/null; then return 0; fi
        [ "$result" -eq 8 ] && [ "$attempt" -lt 24 ] ||
            fail "Could not delete the temporary SSH account: $error"
        if [ "$attempt" -eq 2 ] && command -v loginctl >/dev/null 2>&1; then
            # The ownership marker above limits this to this test's account.
            loginctl terminate-user "$account" >/dev/null 2>&1 || :
        fi
        attempt=$((attempt + 1))
        sleep 0.5
    done
}

cleanup() {
    check_fixture
    requested_port=${1:-}
    if [ -f "$fixture/port" ]; then
        port=$(cat -- "$fixture/port") || fail 'Could not read the SSH fixture port.'
        validate_port "$port"
        [ -z "$requested_port" ] || [ "$requested_port" = "$port" ] ||
            fail 'Requested cleanup port does not match the fixture port.'
    else
        port=$requested_port
    fi
    stop_listener
    rm -f -- "$fixture/authorized_keys" || fail 'Could not remove the fixture authorized key.'
    # The account marker also covers a guest reboot that erased /run first.
    remove_account
    if [ -n "$port" ]; then
        validate_port "$port"
        attempt=0
        while :; do
            bound=$(listeners "$port") || fail 'Could not check the SSH fixture port.'
            [ -n "$bound" ] || break
            [ "$attempt" -lt 20 ] || fail "SSH fixture port $port is still listening."
            attempt=$((attempt + 1))
            sleep 0.25
        done
    fi
    if [ -d "$fixture" ]; then
        rm -f -- "$fixture/port" "$fixture/uid" "$fixture/sshd.pid" "$fixture/sshd.log" \
            "$fixture/hostkey" "$fixture/hostkey.pub" "$fixture/inventory" "$config" ||
            fail 'Could not remove the temporary SSH fixture files.'
        rmdir -- "$fixture" || fail 'Could not remove the temporary SSH fixture directory.'
    fi
    [ ! -e "$fixture" ] && ! getent passwd "$account" >/dev/null ||
        fail 'Guest SSH fixture cleanup could not be verified.'
    printf 'Removed temporary SSH listener, guest account, and fixture files.\n'
}

case "$operation" in
    start)
        [ "$#" -eq 4 ] || usage
        port=$3
        public_key=$4
        validate_port "$port"
        grep -Eq '^ID=(kali|"kali")$' /etc/os-release || fail 'The SSH fixture requires a Kali guest.'
        check_fixture
        [ ! -e "$fixture" ] || fail 'The SSH fixture already exists.'
        if getent passwd "$account" >/dev/null; then fail 'The fixture account already exists.'; fi
        [ -x /usr/sbin/sshd ] || fail 'Kali must have OpenSSH Server installed.'
        bound=$(listeners "$port")
        [ -z "$bound" ] || fail "Guest port $port is already listening."
        read -r key_type key_blob comment < "$public_key" || fail 'Could not read the public key.'
        [ "$key_type" = ssh-ed25519 ] || fail 'Expected an Ed25519 client key.'
        case "$key_blob" in ''|*[!A-Za-z0-9+/=]*) fail 'Invalid Ed25519 public key.';; esac

        umask 077
        mkdir -m 0711 -- "$fixture"
        trap 'result=$?; trap - 0; if [ "$result" -ne 0 ]; then (cleanup "$port") || printf "Guest fixture rollback failed.\n" >&2; fi; exit "$result"' 0
        trap 'exit 1' HUP INT TERM
        printf '%s\n' "$port" > "$fixture/port"
        useradd --system --gid nogroup --comment "$marker" --no-create-home \
            --home-dir / --shell /bin/sh "$account"
        id -u "$account" > "$fixture/uid"
        # OpenSSH may require its shared privilege-separation directory.
        [ -d /run/sshd ] || install -d -m 0755 /run/sshd
        ssh-keygen -q -t ed25519 -N '' -f "$fixture/hostkey"
        printf 'restrict %s %s\n' "$key_type" "$key_blob" > "$fixture/authorized_keys"
        chmod 0644 "$fixture/authorized_keys"
        cat > "$fixture/inventory" <<'EOF'
#!/bin/sh
set -eu
prefix='exec timeout --signal=TERM --kill-after=5s -- '
case "${SSH_ORIGINAL_COMMAND:-}" in
    "$prefix"*) arguments=${SSH_ORIGINAL_COMMAND#"$prefix"};;
    *) exit 126;;
esac
duration=${arguments%%s *}
case "$duration" in ''|*[!0-9]*) exit 126;; esac
[ "${#duration}" -le 4 ] && [ "$duration" -ge 1 ] && [ "$duration" -le 1800 ] || exit 126
case "${arguments#"$duration"s }" in
    "'uname' '-r'") set -- /usr/bin/uname -r;;
    "'id' '-u'") set -- /usr/bin/id -u;;
    "'cat' '/etc/os-release'") set -- /usr/bin/cat /etc/os-release;;
    *) exit 126;;
esac
exec /usr/bin/timeout --signal=TERM --kill-after=5s -- "${duration}s" "$@"
EOF
        chmod 0755 "$fixture/inventory"
        cat > "$config" <<EOF
Port $port
AddressFamily inet
ListenAddress 127.0.0.1
PidFile $fixture/sshd.pid
HostKey $fixture/hostkey
AuthorizedKeysFile $fixture/authorized_keys
AllowUsers $account
AuthenticationMethods publickey
PubkeyAuthentication yes
PasswordAuthentication no
KbdInteractiveAuthentication no
UsePAM yes
PermitRootLogin no
DisableForwarding yes
PermitTTY no
PermitUserRC no
PrintMotd no
PrintLastLog no
ForceCommand $fixture/inventory
LogLevel VERBOSE
EOF
        /usr/sbin/sshd -t -f "$config"
        /usr/sbin/sshd -f "$config" -E "$fixture/sshd.log"
        bound=$(listeners "$port")
        printf '%s\n' "$bound" | grep -Eq "[[:space:]]127\\.0\\.0\\.1:$port[[:space:]]" ||
            fail 'Kali SSH fixture is not listening on loopback.'
        printf 'uid=%s\n' "$(cat "$fixture/uid")"
        printf 'account=%s\n' "$account"
        printf 'hostkey=%s\n' "$(cut -d ' ' -f 1,2 "$fixture/hostkey.pub")"
        ssh-keygen -lf "$fixture/hostkey.pub"
        printf '%s\n' "$bound"
        ;;
    log)
        [ "$#" -eq 2 ] || usage
        check_fixture
        cat -- "$fixture/sshd.log"
        ;;
    cleanup)
        [ "$#" -le 3 ] || usage
        cleanup "${3:-}"
        ;;
    *) usage;;
esac
