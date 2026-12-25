#!/usr/bin/env bash
# Prove "Verify it's you" in a terminal over SSH, with the real polkit, the real
# service and the real ck.
#
# Run it as root on a DISPOSABLE Linux computer without a desktop, with systemd,
# polkit, an SSH server, sudo and python3:
#
#   linux-terminal-confirm.sh [--slow] <folder with ck and ck-subc>
#
# It creates the account "ckconfirm" with a random password, logs in as it over
# SSH to this same computer, runs the service in that account, and removes the
# account at the end. It refuses to run if the account is already there. --slow
# also waits for the two-minute time limit of a question.
#
# On Debian or Ubuntu, the packages are: openssh-server polkitd pkexec sudo
# python3 (polkitd is called policykit-1 before Ubuntu 23.04).
set -euo pipefail

SLOW=0
if [ "${1:-}" = --slow ]; then SLOW=1; shift; fi
BINARIES=${1:?usage: linux-terminal-confirm.sh [--slow] <folder with ck and ck-subc>}
ACCOUNT=ckconfirm
PLACE=/opt/ckconfirm

[ "$(uname -s)" = Linux ] || { echo "needs Linux" >&2; exit 64; }
[ "$(id -u)" = 0 ] || { echo "needs root, on a disposable computer" >&2; exit 64; }
[ -x "$BINARIES/ck" ] && [ -x "$BINARIES/ck-subc" ] || { echo "no ck and ck-subc in $BINARIES" >&2; exit 64; }
if id "$ACCOUNT" >/dev/null 2>&1 || [ -e "$PLACE" ]; then
  echo "the account $ACCOUNT or $PLACE is already there; remove it first" >&2
  exit 64
fi
for tool in ssh sshd pkttyagent sudo python3 loginctl; do
  command -v "$tool" >/dev/null || { echo "missing: $tool" >&2; exit 64; }
done

finished=
cleanup() {
  local rc=$?
  loginctl disable-linger "$ACCOUNT" 2>/dev/null || true
  loginctl terminate-user "$ACCOUNT" 2>/dev/null || true
  pkill -KILL -u "$ACCOUNT" 2>/dev/null || true
  for _ in 1 2 3 4 5 6 7 8 9 10; do
    userdel --remove "$ACCOUNT" 2>/dev/null && break
    sleep 1
  done
  rm -rf "$PLACE" /etc/sudoers.d/ckconfirm
  if [ -n "${POLICY:-}" ]; then rm -f "$POLICY"; fi
  # An unset variable ends bash with 0 inside a trap; that is no success.
  if [ "$rc" -eq 0 ] && [ "${finished:-}" != 1 ]; then rc=1; fi
  exit "$rc"
}
trap cleanup EXIT

PASSWORD="ck-$(head -c 12 /dev/urandom | od -An -tx1 | tr -d ' \n')"
useradd --create-home --shell /bin/bash "$ACCOUNT"
printf '%s:%s\n' "$ACCOUNT" "$PASSWORD" | chpasswd
POLICY=/usr/share/polkit-1/actions/io.cortexkit.subc.elevate.u$(id -u "$ACCOUNT").policy
printf '%s ALL=(ALL) ALL\n' "$ACCOUNT" >/etc/sudoers.d/ckconfirm
chmod 0440 /etc/sudoers.d/ckconfirm
install -d -m 0755 "$PLACE"
install -m 0755 "$BINARIES/ck" "$BINARIES/ck-subc" "$PLACE/"
install -d -m 0700 -o "$ACCOUNT" -g "$ACCOUNT" "/home/$ACCOUNT/.ssh"
ssh-keygen -q -t ed25519 -N '' -f "$PLACE/key"
install -m 0600 -o "$ACCOUNT" -g "$ACCOUNT" "$PLACE/key.pub" "/home/$ACCOUNT/.ssh/authorized_keys"
systemctl start ssh 2>/dev/null || systemctl start sshd
loginctl enable-linger "$ACCOUNT"

export ACCOUNT PLACE PASSWORD POLICY SLOW
python3 - <<'PYTHON'
import json, os, pathlib, pty, re, select, signal, subprocess, sys, termios, time

ACCOUNT, PLACE, PASSWORD = (os.environ[k] for k in ("ACCOUNT", "PLACE", "PASSWORD"))
POLICY = pathlib.Path(os.environ["POLICY"])
CK, SUBC = f"{PLACE}/ck", f"{PLACE}/ck-subc"
SSH = ["ssh", "-i", f"{PLACE}/key", "-o", "StrictHostKeyChecking=no", "-o", "LogLevel=ERROR",
       "-o", "UserKnownHostsFile=/dev/null", "-o", "BatchMode=yes", f"{ACCOUNT}@127.0.0.1"]
QUESTION = "Password:"
RESCAN = f"{CK} module rescan"
passed = []


def plain(command, timeout=60):
    """Without a terminal, as a program would run it."""
    done = subprocess.run(SSH + [command], stdin=subprocess.DEVNULL, capture_output=True,
                          text=True, timeout=timeout)
    return done.returncode, done.stdout + done.stderr


class Terminal:
    """A person's terminal over SSH, with a shell in it."""

    def __init__(self):
        self.pid, self.fd = pty.fork()
        if self.pid == 0:
            # Under nohup, ssh would outlive the terminal that `close` takes away.
            signal.signal(signal.SIGHUP, signal.SIG_DFL)
            os.execvp("ssh", [SSH[0], "-tt", *SSH[1:]])
        self.seen = ""
        # Split, so that the echoed command isn't taken for the prompt itself.
        self.send("PS1='READY''> '; stty echo\n")
        self.wait("READY> ", 30)

    def send(self, text):
        os.write(self.fd, text.encode())

    def read(self, limit):
        if select.select([self.fd], [], [], limit)[0]:
            try:
                self.seen += os.read(self.fd, 65536).decode(errors="replace")
            except OSError:
                return False
        return True

    def wait(self, word, timeout=40):
        """Return everything up to `word`, and go on after it."""
        end = time.monotonic() + timeout
        while word not in self.seen:
            assert time.monotonic() < end and self.read(0.2), f"no {word!r} in {self.seen!r}"
        before, self.seen = self.seen.split(word, 1)
        return before + word

    def run(self, command):
        self.send(command + "\n")
        self.wait("\n")  # the echoed command

    def ends(self, timeout=40):
        """The command's remaining output. Then the shell shows typing again."""
        rest = self.wait("READY> ", timeout)
        self.send("stty -a | grep -qw -- -echo && echo HID''DEN || echo SHO''WN\n")
        shown = self.wait("READY> ")
        assert "SHOWN" in shown, f"typing stays hidden: {shown!r}"
        return rest

    def quiet(self, seconds):
        end = time.monotonic() + seconds
        while time.monotonic() < end:
            self.read(0.1)
        return self.seen

    def close(self):
        os.close(self.fd)
        os.waitpid(self.pid, 0)


def case(name):
    def run(check):
        print(f"… {name}", flush=True)
        # Three refusals by a person keep the service from asking for ten minutes.
        # After the restart, it has counted none.
        start_service("restart ckconfirm")
        check()
        passed.append(name)
        print(f"✓ {name}", flush=True)
    return run


def start_service(action):
    code, text = plain(f"systemctl --user {action}")
    assert code == 0, text
    if action == "daemon-reload":
        return
    for _ in range(100):
        if plain(f"{CK} --json daemon")[0] == 0:
            return
        time.sleep(0.2)
    raise AssertionError("the service doesn't answer")


def prompt_state():
    code, text = plain(f"{CK} --json daemon")
    assert code == 0, text
    found = []

    def look(value):
        if isinstance(value, dict):
            if "operator_prompt" in value:
                found.append(value["operator_prompt"])
            for inner in value.values():
                look(inner)
    look(json.loads(text))
    assert len(found) == 1, text
    time.sleep(2.1)  # the service keeps an answer for two seconds
    return found[0]


def agents():
    done = subprocess.run(["pgrep", "-u", ACCOUNT, "-x", "pkttyagent"], capture_output=True, text=True)
    return done.stdout.split()


def no_agents():
    end = time.monotonic() + 10
    while agents():
        assert time.monotonic() < end, "an agent outlived its command"
        time.sleep(0.05)


def refused(text):
    return "operator_declined" in text or "operator_presence_unavailable" in text


# The service, in the account's own systemd. It asks before every `ck module rescan`.
# Its own port leaves an installed CortexKit alone.
settings = {"version": 1, "port": 28757, "privileged_operator_prompt": "enforce", "modules": {}}
code, text = plain(
    "mkdir -p ~/.config/cortexkit && cat > ~/.config/cortexkit/subc.jsonc <<'S'\n"
    + json.dumps(settings) + "\nS\n"
    + f"mkdir -p ~/.config/systemd/user && printf '[Service]\nExecStart={SUBC}\n' "
    + "> ~/.config/systemd/user/ckconfirm.service")
assert code == 0, text
start_service("daemon-reload")


@case("no rule: the state and the refusal say what to do, and nobody is asked")
def _():
    state = prompt_state()
    assert (state["state"], state["reason"]) == ("setup_required", "rule_missing"), state
    terminal = Terminal()
    terminal.run(RESCAN)
    text = terminal.ends()
    assert QUESTION not in text and "ck setup operator-prompt" in text, text
    terminal.close()


@case("an old rule is recognised, and the same command replaces it")
def _():
    # Earlier versions of the rule asked only at the computer's own screen.
    terminal = Terminal()
    terminal.run(f"{CK} setup operator-prompt")
    terminal.wait("Choose an answer")
    terminal.send("1\n")
    # The page itself speaks about the password, too.
    terminal.wait("Linux asks for your password")
    terminal.wait("assword")
    terminal.send(PASSWORD + "\n")
    assert "Verify it's you: set up" in terminal.ends()
    current = POLICY.read_text()
    POLICY.write_text(re.sub(r"(<allow_(?:any|inactive)>)auth_self<", r"\1no<", current))
    time.sleep(2)  # polkit watches the folder
    state = prompt_state()
    assert (state["state"], state["reason"]) == ("setup_required", "rule_outdated"), state
    terminal.run(RESCAN)
    text = terminal.ends()
    assert QUESTION not in text and "ck setup operator-prompt" in text, text
    terminal.run(f"sudo -k; {CK} setup operator-prompt")
    terminal.wait("Choose an answer")
    terminal.send("1\n")
    terminal.wait("Linux asks for your password")
    terminal.wait("assword")
    terminal.send(PASSWORD + "\n")
    assert "Verify it's you: set up" in terminal.ends()
    assert POLICY.read_text() == current
    time.sleep(2)
    assert prompt_state()["state"] == "ready"
    terminal.close()


@case("the right password confirms, and the next question needs it again")
def _():
    terminal = Terminal()
    for _ in range(2):
        terminal.run(RESCAN)
        text = terminal.wait(QUESTION)
        assert "Apply the service config file" in text and CK in text, text
        terminal.send(PASSWORD + "\n")
        text = terminal.ends()
        assert "AUTHENTICATION COMPLETE" in text and not refused(text), text
        assert PASSWORD not in text
    no_agents()
    terminal.close()


@case("a wrong password confirms nothing")
def _():
    terminal = Terminal()
    terminal.run(RESCAN)
    terminal.wait(QUESTION)
    terminal.send("wrong\n")
    while "READY> " not in terminal.quiet(1):
        if QUESTION in terminal.seen:
            terminal.wait(QUESTION)
            terminal.send("wrong\n")
    assert "operator_declined" in terminal.ends()
    terminal.close()


@case("another request in the same second never lands in this terminal")
def _():
    terminal = Terminal()
    terminal.run(RESCAN)
    terminal.wait(QUESTION)
    other = subprocess.Popen(SSH + [RESCAN], stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                             stderr=subprocess.STDOUT, text=True)
    assert "AUTHENTICATING" not in terminal.quiet(3)
    terminal.send(PASSWORD + "\n")
    text = terminal.ends()
    assert "AUTHENTICATING" not in text and not refused(text), text
    answer = other.communicate(timeout=60)[0]
    assert other.returncode != 0 and refused(answer), answer
    assert "AUTHENTICATING" not in terminal.quiet(1)
    terminal.close()


@case("without a terminal, the request is refused at once")
def _():
    began = time.monotonic()
    code, text = plain(RESCAN)
    assert code != 0 and "terminal" in text and refused(text), text
    assert time.monotonic() - began < 15


for name, stop in (("Ctrl-C", "\x03"), ("kill -9", None)):
    @case(f"after {name}, the question is gone and the next one works")
    def _():
        terminal = Terminal()
        terminal.run(RESCAN)
        terminal.wait(QUESTION)
        if stop:
            terminal.send(stop)
        else:
            subprocess.run(["pkill", "-KILL", "-u", ACCOUNT, "-x", "ck"], check=True)
        terminal.ends()
        no_agents()
        terminal.run(RESCAN)
        terminal.wait(QUESTION)
        terminal.send(PASSWORD + "\n")
        assert not refused(terminal.ends())
        terminal.close()


@case("a program that takes the question away can't confirm it")
def _():
    thief, terminal = Terminal(), Terminal()
    terminal.run(f"echo PID=$$; sleep 4; exec {RESCAN}")
    terminal.wait("PID=")
    pid = terminal.wait("\n").strip()
    thief.run(f"pkttyagent --process {pid}")
    text = thief.wait(QUESTION)
    assert "Apply the service config file" in text, text
    for _ in range(6):
        thief.send("I don't know it\n")
        if "AUTHENTICATION FAILED" in thief.quiet(4):
            break
    end = time.monotonic() + 30
    while "operator_declined" not in terminal.seen:
        assert time.monotonic() < end and terminal.read(0.2), terminal.seen
    assert QUESTION not in terminal.seen, terminal.seen
    thief.send("\x03")
    thief.close()
    terminal.close()


@case("ck stack asks without the service")
def _():
    terminal = Terminal()
    terminal.run(f"{CK} stack stop")
    assert "AUTHENTICATING" in terminal.wait(QUESTION)
    terminal.send("\x03")
    terminal.ends()
    no_agents()
    terminal.close()


@case("an account without a password is told so, and refused")
def _():
    subprocess.run(["passwd", "-l", ACCOUNT], check=True, capture_output=True)
    try:
        state = prompt_state()
        # Fedora doesn't let an account read its own state; then it says "ready".
        if state["state"] != "ready":
            assert state["state"] == "password_missing", state
            assert f"sudo passwd {ACCOUNT}" in state["message"], state
        terminal = Terminal()
        terminal.run(RESCAN)
        end = time.monotonic() + 30
        while not refused(terminal.seen):
            if QUESTION in terminal.seen:
                terminal.seen = terminal.seen.replace(QUESTION, "", 1)
                terminal.send(PASSWORD + "\n")
            assert time.monotonic() < end and terminal.read(0.2), terminal.seen
        terminal.ends()
        terminal.close()
    finally:
        subprocess.run(["passwd", "-u", ACCOUNT], check=True, capture_output=True)


if os.environ["SLOW"] == "1":
    @case("after the time limit, the terminal shows typing again")
    def _():
        terminal = Terminal()
        terminal.run(RESCAN)
        terminal.wait(QUESTION)
        terminal.send("half a pass")
        text = terminal.ends(timeout=180)
        assert "in time" in text and "half a pass" not in terminal.quiet(1), text
        no_agents()
        terminal.close()


@case("the service goes on after the last logout")
def _():
    time.sleep(12)  # systemd ends an account without linger after ten seconds
    assert plain(f"{CK} --json daemon")[0] == 0


print(f"\nall {len(passed)} checks passed on "
      f"{subprocess.run(['pkttyagent', '--version'], capture_output=True, text=True).stdout.strip()}")
PYTHON
finished=1
