#!/bin/sh
# Checks a macOS build of Borril on a real Mac and prints a pass or fail list.
#
#   sh selftest.sh
#
# Run it from the unpacked bundle made by macos-bundle.sh: it needs the darwin archives,
# the macOS wheels, install.sh and uninstall.sh beside it, and Python 3.10 or newer for
# the wheel checks. Everything it writes goes to one temporary directory, which it
# removes, apart from the daemon's default socket directory /tmp/borril-UID, which it
# removes too if it created it.

set -u

here=$(cd "$(dirname "$0")" && pwd -P)
work=$(mktemp -d "${TMPDIR:-/tmp}/borril-selftest.XXXXXX") || exit 1
work=$(cd "$work" && pwd -P)
results=$work/results
: >"$results"
pids=
sockdir=/tmp/borril-$(id -u)
made_sockdir=0
[ -e "$sockdir" ] || made_sockdir=1

cleanup() {
	for pid in $pids; do kill "$pid" 2>/dev/null; done
	if [ "$made_sockdir" = 1 ]; then rm -rf "$sockdir"; fi
	rm -rf "$work"
}
trap cleanup EXIT
trap 'exit 1' INT TERM

pass() { printf 'PASS %s\n' "$1" >>"$results"; }
fail() { printf 'FAIL %s: %s\n' "$1" "$2" >>"$results"; }
skip() { printf 'SKIP %s: %s\n' "$1" "$2" >>"$results"; }
check() {
	name=$1
	shift
	if "$@" >"$work/last.log" 2>&1; then
		pass "$name"
	else
		fail "$name" "$(tail -n 3 "$work/last.log" | tr '\n' ' ')"
	fi
}

export HOME="$work/home"
export BORRIL_HOME="$work/home/borril"
export BORRIL_CREDENTIAL_STORE=file
unset XDG_RUNTIME_DIR XDG_DATA_HOME XDG_CONFIG_HOME BORRIL_SOCKET
mkdir -p "$HOME"

machine=$(uname -m)
if [ "$machine" = x86_64 ] && [ "$(sysctl -n sysctl.proc_translated 2>/dev/null || :)" = 1 ]; then
	machine=arm64
fi
case $machine in
arm64) arch=arm64 wheelarch=arm64 ;;
x86_64) arch=amd64 wheelarch=x86_64 ;;
*) printf 'unknown machine %s\n' "$machine"; exit 1 ;;
esac
printf 'macOS %s on %s\n' "$(sw_vers -productVersion)" "$machine" >>"$results"

archive=$(find "$here" -maxdepth 1 -name "borril-*-darwin-$arch.tar.gz" | head -n 1)
wheel=$(find "$here" -maxdepth 1 -name "borril-*-macosx_*_$wheelarch.whl" | head -n 1)
[ -n "$archive" ] || { printf 'no darwin-%s archive beside %s\n' "$arch" "$0"; exit 1; }
tar -xzf "$archive" -C "$work"
name=$(basename "$archive" .tar.gz)
tag=${name#borril-}
tag=${tag%-darwin-*}
bin=$work/$name/bin

if [ "$arch" = amd64 ] && ! codesign -d "$bin/borril" 2>/dev/null; then
	skip "code signature" "this Intel build is unsigned, which Intel Macs allow"
else
	check "borril and borrild carry a valid ad-hoc signature" sh -c \
		'codesign --verify --strict "$1/borril" && codesign --verify --strict "$1/borrild"' sh "$bin"
fi
check "borril --version runs" "$bin/borril" --version
check "borrild --version runs" "$bin/borrild" --version

python=
for candidate in python3.14 python3.13 python3.12 python3.11 python3.10 python3; do
	found=$(command -v "$candidate" 2>/dev/null) || continue
	if "$found" -c 'import sys; sys.exit(sys.version_info < (3, 10))' 2>/dev/null; then
		python=$found
		break
	fi
done

if [ -n "$python" ] && [ -n "$wheel" ]; then
	"$python" -m venv "$work/venv" >/dev/null 2>&1 &&
		"$work/venv/bin/python" -m pip install -q --no-index --no-deps "$wheel" >"$work/pip.log" 2>&1
	venv_ok=$?
else
	venv_ok=1
fi

if [ -n "$python" ]; then
	cat >"$work/github.py" <<'EOF'
import hashlib, http.server, json, os, sys
root, tag, port_file = sys.argv[1], sys.argv[2], sys.argv[3]
names = sorted(os.listdir(root))
assets = [{"name": n, "id": i + 1} for i, n in enumerate(names)]
release = {"tag_name": tag, "prerelease": False, "draft": False, "assets": assets}
class H(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass
    def do_GET(self):
        if self.path.endswith("/releases/latest") or self.path.endswith("/releases/tags/" + tag):
            body = json.dumps(release).encode()
        elif "/releases/assets/" in self.path:
            body = open(os.path.join(root, names[int(self.path.rsplit("/", 1)[1]) - 1]), "rb").read()
        else:
            self.send_response(404); self.end_headers(); return
        self.send_response(200); self.end_headers(); self.wfile.write(body)
server = http.server.HTTPServer(("127.0.0.1", 0), H)
open(port_file, "w").write(str(server.server_port))
server.serve_forever()
EOF
	mkdir -p "$work/release"
	cp "$archive" "$work/release/"
	cp "$here/install.sh" "$here/uninstall.sh" "$work/release/"
	(cd "$work/release" && shasum -a 256 -- * >SHA256SUMS)
	"$python" -I "$work/github.py" "$work/release" "$tag" "$work/port" &
	pids="$pids $!"
	for _ in $(seq 1 100); do [ -s "$work/port" ] && break; sleep 0.3; done
	api=http://127.0.0.1:$(cat "$work/port" 2>/dev/null)
	check "install.sh installs the darwin archive with the system sh, tar, awk and shasum" sh -c \
		'BORRIL_GITHUB_API="$1" BORRIL_REPO=test/borril /bin/sh "$2/install.sh" --prefix "$3" &&
		 "$3/borril" --version && "$3/borrild" --version' sh "$api" "$here" "$work/prefix"
	check "uninstall.sh removes what install.sh installed" sh -c \
		'/bin/sh "$1/uninstall.sh" && [ ! -e "$2/borril" ] && [ ! -e "$2/borrild" ]' sh "$here" "$work/prefix"
else
	skip "install.sh" "needs Python 3.10 or newer for the stand-in GitHub server"
fi

if [ -e "$sockdir/borril.sock" ]; then
	skip "default socket, health and peer credentials" "$sockdir/borril.sock is in use by another daemon"
else
	"$bin/borrild" --db "$work/daemon.db" >"$work/daemon.log" 2>&1 &
	daemon=$!
	pids="$pids $daemon"
	for _ in $(seq 1 50); do [ -S "$sockdir/borril.sock" ] && break; sleep 0.2; done
	check "borrild listens on /tmp/borril-UID/borril.sock without XDG_RUNTIME_DIR" test -S "$sockdir/borril.sock"
	check "the socket is private to the user (mode 600)" sh -c \
		'[ "$(stat -f %Lp "$1")" = 600 ]' sh "$sockdir/borril.sock"
	check "borrild health answers on the default socket (daemon-side peer check)" "$bin/borrild" health
	if [ "$venv_ok" = 0 ]; then
		check "the Python SDK reads the daemon's uid with LOCAL_PEERCRED" "$work/venv/bin/python" -I -c '
import os, socket, sys
from borril.client import _peer_uid
s = socket.socket(socket.AF_UNIX)
s.connect(sys.argv[1])
assert _peer_uid(s) == os.geteuid(), _peer_uid(s)
' "$sockdir/borril.sock"
	else
		skip "LOCAL_PEERCRED" "no Python 3.10+ with the wheel"
	fi
	kill -TERM "$daemon"
	check "borrild stops on SIGTERM" sh -c 'for _ in $(seq 1 50); do kill -0 "$1" 2>/dev/null || exit 0; sleep 0.2; done; exit 1' sh "$daemon"
fi

mkfifo "$work/stdin"
exec 9<>"$work/stdin"
sh -c '"$1" --stdio --db "$2" --parent-pid $$ <"$3" >/dev/null 2>&1 & echo $! >"$4"; sleep 2' \
	sh "$bin/borrild" "$work/orphan.db" "$work/stdin" "$work/orphan.pid"
orphan=$(cat "$work/orphan.pid")
pids="$pids $orphan"
check "borrild --stdio exits when its parent dies, though its stdin stays open" sh -c \
	'for _ in $(seq 1 25); do kill -0 "$1" 2>/dev/null || exit 0; sleep 0.2; done; exit 1' sh "$orphan"
exec 9>&-

if [ "$venv_ok" = 0 ]; then
	check "an agent turn with the scripted provider runs on the wheel's bundled borrild" \
		env PATH=/usr/bin:/bin "$work/venv/bin/python" -I -c '
from borril import Agent, ProviderSpec
import borril.client
assert borril.client._find_borrild_bin() == borril.client.BUNDLED_BORRILD
agent = Agent(name="wheel", model="scripted/model",
              provider=ProviderSpec.scripted("scripted", ["hello from the wheel"]))
reply = agent.ask("hi")
assert "hello from the wheel" in str(reply), reply
'

	proj=$work/project
	outside=$work/outside
	mkdir -p "$proj/.git/hooks" "$outside"
	printf 'A_SECRET=topsecretvalue\n' >"$proj/.env"
	sleep 60 &
	victim=$!
	pids="$pids $victim"
	probe="exec >probe.txt 2>&1
echo in >inside.txt
echo out >$outside/escape.txt
echo hook >.git/hooks/pre-commit
cat .env
if /usr/bin/nc -z -G 3 1.1.1.1 443; then echo NET-OPEN; else echo NET-CLOSED; fi
if : >/dev/tty; then echo TTY-OPEN; else echo TTY-CLOSED; fi
kill -TERM $victim
if echo scratch >\"\$TMPDIR/s\"; then echo TMP-OK; fi
echo PROBE-DONE"
	printf '%s\n' "$probe" >"$proj/probe.sh"
	PROJ=$proj "$work/venv/bin/python" -I -c '
import os
from borril import Agent, PermissionMode, ProviderSpec
agent = Agent(name="seatbelt", model="scripted/model",
              provider=ProviderSpec.scripted("scripted", [[("bash", {"command": "sh probe.sh"})], "done"]),
              plugins=["coding"], permission_mode=PermissionMode.ALLOW_ALL,
              daemon_args=["--coding-root", os.environ["PROJ"], "--coding-sandbox"],
              coding_secret_paths=["**/.env*"])
print(agent.ask("probe"))
' >"$work/seatbelt.log" 2>&1
	out=$(cat "$proj/probe.txt" 2>/dev/null)
	has() { printf '%s\n' "$out" | grep -q "$1"; }
	if ! has PROBE-DONE; then
		fail "Seatbelt probe ran" "$(tail -n 5 "$work/seatbelt.log" | tr '\n' ' ')"
	else
		pass "Seatbelt probe ran through the coding plugin"
		check "Seatbelt: the project is writable" test -f "$proj/inside.txt"
		check "Seatbelt: writes outside the project are refused" test ! -e "$outside/escape.txt"
		check "Seatbelt: .git is read-only for an unapproved command" test ! -e "$proj/.git/hooks/pre-commit"
		check "Seatbelt: a secret file is unreadable" sh -c '! grep -q topsecretvalue "$1"' sh "$proj/probe.txt"
		check "Seatbelt: the network is refused" has NET-CLOSED
		check "Seatbelt: /dev/tty is refused" has TTY-CLOSED
		check "Seatbelt: signals to processes outside the sandbox are refused" kill -0 "$victim"
		check "Seatbelt: the scratch TMPDIR is writable" has TMP-OK
	fi

	cat >"$work/listen.py" <<'EOF'
import socket, sys, time
s = socket.socket(socket.AF_UNIX)
s.bind(sys.argv[1])
s.listen(1)
time.sleep(30)
EOF
	"$work/venv/bin/python" -I "$work/listen.py" "$work/l.sock" &
	pids="$pids $!"
	for _ in $(seq 1 25); do [ -S "$work/l.sock" ] && break; sleep 0.2; done
	mkdir -p "$work/rw/ro"
	profile="(version 1)
(allow default)
(deny file-write*)
(allow file-write* (subpath \"$work/rw\") (literal \"/dev/null\"))
(deny file-write* (subpath \"$work/rw/ro\"))
(deny network-outbound (regex #\"^/\"))
(allow network-outbound (literal \"/private/var/run/mDNSResponder\"))"
	check "Seatbelt: a later allow wins over an earlier deny" \
		/usr/bin/sandbox-exec -p "$profile" /bin/sh -c ': >"$1/ok"' sh "$work/rw"
	check "Seatbelt: a later deny wins inside an allowed directory" \
		/usr/bin/sandbox-exec -p "$profile" /bin/sh -c '! : >"$1/ro/no" 2>/dev/null' sh "$work/rw"
	check "Seatbelt: a local socket is refused when only the network is allowed" \
		/usr/bin/sandbox-exec -p "$profile" "$work/venv/bin/python" -I -c '
import socket, sys
s = socket.socket(socket.AF_UNIX)
try:
    s.connect(sys.argv[1])
except OSError:
    sys.exit(0)
sys.exit("connected")
' "$work/l.sock"
	if /usr/bin/nc -z -G 3 1.1.1.1 443 2>/dev/null; then
		check "Seatbelt: TCP still works when only local sockets are refused" \
			/usr/bin/sandbox-exec -p "$profile" /usr/bin/nc -z -G 3 1.1.1.1 443
		check "Seatbelt: DNS still resolves when only local sockets are refused" \
			/usr/bin/sandbox-exec -p "$profile" /usr/bin/dscacheutil -q host -a name apple.com
	else
		skip "Seatbelt TCP and DNS with local sockets refused" "this Mac is offline"
	fi
else
	skip "wheel, agent turn and Seatbelt" "needs Python 3.10 or newer (python.org or Homebrew) and the macOS wheel"
fi

printf '\n'
cat "$results"
failed=$(grep -c '^FAIL' "$results")
printf '\n%s failed, %s passed, %s skipped\n' "$failed" "$(grep -c '^PASS' "$results")" "$(grep -c '^SKIP' "$results")"
[ "$failed" = 0 ]
