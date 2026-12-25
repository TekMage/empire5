#!/usr/bin/env python3
"""Bootstrap a freshly generated world: create the player nations and place
their capitals, then confirm each one can actually be logged into.

`empire-world` generates the map and writes a `newcap_script` full of deity
commands (`add <n> <n> <n> p` / `newcap <n> <x>,<y>`), but it cannot run them:
they have to be typed by a logged-in deity.  This script does it, and then
verifies the result by logging in as every nation it just created -- which is
the part that actually matters before telling people a world is ready.

The server gives each new country a random password and shows it once.  The
script saves them to a file only you can read (--passwords); hand them to the
players, then delete the file.

The deity's password comes from the environment variable
EMPIRE_DEITY_PASSWORD or from --deity-password-file (the server writes
`deity-password` to its data directory when it has to make one up).  With
neither, the script asks for it.

Stdlib only, and it speaks the raw line protocol (see
crates/empire-server/src/protocol.rs), so it needs no C client and no TTY:
every line is "<code> <message>"; code 6 is the prompt that ends a reply.
Protocol handling mirrors bots/country1_bot.py.

Usage:
    # on the host running the container, with newcap_script from the volume
    python3 scripts/bootstrap_world.py --host 127.0.0.1 \
        --script /path/to/newcap_script \
        --deity-password-file /path/to/deity-password

    # or just check a world set up earlier
    python3 scripts/bootstrap_world.py --verify-only
"""

import argparse
import getpass
import os
import socket
import sys


class ProtocolError(RuntimeError):
    pass


class Client:
    """Minimal Empire wire-protocol client (same handshake as the bot)."""

    def __init__(self, host, port, timeout=20):
        self.sock = socket.create_connection((host, port), timeout=timeout)
        self._buf = b""
        greeting = self._read_line()
        if not greeting.startswith("2 "):
            raise ProtocolError(f"unexpected greeting: {greeting!r}")

    def _read_line(self):
        # Keep leftover bytes: one recv() routinely lands several reply lines
        # at once (e.g. "2 2\n1 Last connection...\n6 0 0\n" after `play`), and
        # dropping them would hang the next read waiting for data that already
        # arrived.
        while b"\n" not in self._buf:
            chunk = self.sock.recv(4096)
            if not chunk:
                raise ProtocolError("connection closed by server")
            self._buf += chunk
        line, _, self._buf = self._buf.partition(b"\n")
        return line.decode("utf-8", errors="replace").rstrip("\r\n")

    def _send(self, line):
        self.sock.sendall((line + "\n").encode())

    def _to_prompt(self):
        """Drain reply lines up to and including the prompt ('6 ...')."""
        out = []
        while True:
            line = self._read_line()
            if line.startswith("6 "):
                return out
            out.append(line)

    def _expect_ok(self, what):
        line = self._read_line()
        if not line.startswith("0 "):
            raise ProtocolError(f"{what} failed: {line!r}")

    def login(self, user, country, password=""):
        # Stepwise rather than one-shot `play u c pw`: the server trims each
        # line, so a blank trailing password never survives as an argument.
        self._send(f"user {user}")
        self._expect_ok("user")
        self._send(f"coun {country}")
        self._expect_ok("coun")
        self._send(f"pass {password}".rstrip())
        self._expect_ok("pass")
        self._send("play")
        init = self._read_line()
        if not init.startswith("2 "):
            raise ProtocolError(f"play rejected: {init!r}")
        self._to_prompt()  # MOTD, then the first prompt

    def cmd(self, line):
        """Send one command; return its reply as (code, text) pairs.

        Codes are kept because callers need them: a/b mean the command was
        refused, and stripping them first would hide exactly that.
        """
        self._send(line)
        out = []
        for raw in self._to_prompt():
            code, _, text = raw.partition(" ")
            out.append((code, text))
        return out

    def close(self):
        try:
            self._send("quit")
        except OSError:
            pass
        finally:
            self.sock.close()

    def country_exists(self, name):
        """Pre-login probe: does this country exist?  `coun` answers without
        needing a password, so it still works once a nation has set one.
        Closes this connection -- use a throwaway Client for the probe."""
        self._send(f"coun {name}")
        line = self._read_line()
        self.close()
        return line.startswith("0 ")


# Reply codes that mean the command did not do what was asked.
ERROR_CODES = ("a", "b")  # C_CMDERR, C_BADCMD: 10 and 11 in base 36


def parse_add(line):
    """`add <cnum> <name> <rep> <status>` -> (cnum, name), else None."""
    parts = line.split()
    if len(parts) == 5 and parts[0] == "add":
        return (parts[1], parts[2])
    return None


def script_nations(script_lines):
    """The countries an `add` line in a newcap script creates."""
    return [n for n in (parse_add(raw) for raw in script_lines) if n]


def bootstrap(host, port, deity, deity_password, script_lines, passwords):
    """Run the newcap script as deity.  Returns [(cnum, name)] it created and
    adds their passwords to `passwords`, by name."""
    c = Client(host, port)
    c.login("bootstrap", deity, deity_password)
    print(f"logged in as deity {deity}")

    created = []
    for raw in script_lines:
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        reply = c.cmd(line)
        bad = [(code, text) for code, text in reply if code in ERROR_CODES]
        print(f"{line}{'  FAILED' if bad else '  ok'}")
        for _, text in bad:
            print(f"      {text}")
        added = parse_add(line)
        if added and not bad:
            created.append(added)  # only count the ones that actually worked
            for _, text in reply:
                if text.startswith("Password: "):
                    passwords[added[1]] = text.split()[1]
    c.close()
    return created


def verify(host, port, nations, passwords):
    """Log in as each nation to prove the world is actually playable."""
    ok = True
    for cnum, name in nations:
        try:
            c = Client(host, port)
            c.login(f"check-{cnum}", name, passwords.get(name, ""))
            reply = [text for code, text in c.cmd("census") if code == "1"]
            head = next((l.strip() for l in reply if l.strip()), "")
            print(f"  country {cnum} ({name}): login ok -- {head[:52]}")
            c.close()
        except (ProtocolError, OSError) as e:
            print(f"  country {cnum} ({name}): LOGIN FAILED -- {e}")
            ok = False
    return ok


def read_passwords(path):
    """`<country> <password>` lines -> dict; empty if there is no such file."""
    try:
        with open(path) as f:
            return dict(line.split() for line in f if line.strip())
    except FileNotFoundError:
        return {}


def write_passwords(path, passwords):
    """Write them for this user's eyes only."""
    if os.path.exists(path):
        os.remove(path)  # an old file would keep its permissions
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(fd, "w") as f:
        for name, password in passwords.items():
            f.write(f"{name} {password}\n")


def deity_password(path):
    if path:
        with open(path) as f:
            return f.read().strip()
    if "EMPIRE_DEITY_PASSWORD" in os.environ:
        return os.environ["EMPIRE_DEITY_PASSWORD"]
    return getpass.getpass("Deity password (empty if it has none): ")


def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--host", default="127.0.0.1")
    ap.add_argument("--port", type=int, default=6665)
    ap.add_argument("--deity", default="POGO", help="deity country name")
    ap.add_argument("--deity-password-file",
                    help="file with the deity's password (default: "
                         "$EMPIRE_DEITY_PASSWORD, or ask)")
    ap.add_argument("--passwords", default="country-passwords",
                    help="file for the countries' passwords: written when "
                         "creating them, read by --verify-only "
                         "(default: %(default)s)")
    ap.add_argument("--script", help="newcap_script produced by empire-world")
    ap.add_argument("--force", action="store_true",
                    help="run even if the first nation already exists")
    ap.add_argument("--verify-only", action="store_true",
                    help="skip the script, just log in as --nations")
    ap.add_argument("--nations", default="1,2,3,4,5,6",
                    help="comma list of country names to verify (default: 1-6)")
    args = ap.parse_args()

    wanted = [(n, n) for n in args.nations.split(",") if n.strip()]

    passwords = read_passwords(args.passwords)

    if not args.verify_only:
        if not args.script:
            ap.error("--script is required unless --verify-only")
        with open(args.script) as f:
            lines = f.readlines()

        # `add` does not merely create -- it resets: money back to start_cash,
        # tech/research/education/happiness zeroed, capital cleared and password
        # wiped.  Re-running this on a live world would therefore hurt real
        # players, so refuse unless told otherwise.
        planned = script_nations(lines)
        if planned and not args.force:
            if Client(args.host, args.port).country_exists(planned[0][1]):
                print(f"REFUSING: country {planned[0][1]} already exists, and "
                      f"`add` would reset it (capital, money, password).\n"
                      f"Use --verify-only to just check logins, or --force if "
                      f"you really mean to reset this world.")
                sys.exit(2)

        created = bootstrap(args.host, args.port, args.deity,
                            deity_password(args.deity_password_file), lines, passwords)
        if created:
            wanted = created
        if passwords:
            write_passwords(args.passwords, passwords)
            print(f"passwords saved to {args.passwords}; give each player theirs, "
                  f"then delete the file")

    print(f"verifying login for: {', '.join(n for _, n in wanted)}")
    if not verify(args.host, args.port, wanted, passwords):
        sys.exit(1)
    print("world is ready to play")


if __name__ == "__main__":
    main()
