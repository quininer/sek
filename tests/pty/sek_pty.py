"""Drive sek inside a pty for black-box behavior tests.

The tests talk to sek the way a terminal would: keys in, ANSI stream out.
Checks look at the bytes produced *after* Enter, so the typed command line
never confuses a marker match, and markers are random per test so a stale
suggestion or history entry cannot fake one either.
"""

import fcntl
import os
import pty
import select
import signal
import struct
import termios
import time

HERE = os.path.dirname(os.path.abspath(__file__))
REPO_ROOT = os.path.dirname(os.path.dirname(HERE))

CONFIG = os.path.join(HERE, "config.json")


def default_bin():
    path = os.environ.get("SEK_BIN") or os.path.join(
        REPO_ROOT, "target", "debug", "seksh")
    if not os.path.exists(path):
        raise SystemExit(f"seksh not found at {path}; run: cargo build --bin seksh")
    return path


class Sek:
    """A sek instance running in its own pty."""

    def __init__(self, bin=None, config=CONFIG, cols=80, rows=24):
        self.bin = bin or default_bin()
        pid, fd = pty.fork()
        if pid == 0:
            os.environ["TERM"] = "xterm-256color"
            os.environ.pop("SEK_IPC_PATH", None)
            argv = [self.bin]
            if config:
                argv += ["-c", config]
            try:
                os.execvp(self.bin, argv)
            except OSError:
                os._exit(127)
        self.pid = pid
        self.fd = fd
        fcntl.ioctl(fd, termios.TIOCSWINSZ,
                    struct.pack("HHHH", rows, cols, 0, 0))
        self._wait_ready()

    # -- io -------------------------------------------------------------------

    def _poll(self, timeout):
        ready, _, _ = select.select([self.fd], [], [], timeout)
        if not ready:
            return b""
        try:
            return os.read(self.fd, 65536)
        except OSError:
            return b""

    def _write(self, data):
        if isinstance(data, str):
            data = data.encode()
        os.write(self.fd, data)

    def drain(self, quiet=0.5, max_total=30.0):
        """Read until the output has been silent for `quiet` seconds."""
        out = b""
        end = time.time() + max_total
        while time.time() < end:
            data = self._poll(max(0.05, min(quiet, end - time.time())))
            if not data:
                return out
            out += data
        return out

    def wait_for(self, pattern, timeout=15.0):
        """Read until `pattern` (str or bytes) shows up; returns what was read."""
        if isinstance(pattern, str):
            pattern = pattern.encode()
        out = b""
        end = time.time() + timeout
        while time.time() < end:
            data = self._poll(0.2)
            if data:
                out += data
                if pattern in out:
                    return out
        return out

    # -- driving ---------------------------------------------------------------

    def type(self, text):
        self._write(text)

    def enter(self, expect=None, timeout=20.0):
        self._write(b"\r")
        if expect is not None:
            return self.wait_for(expect, timeout)
        return self.drain(quiet=0.8, max_total=timeout)

    def submit(self):
        """Press Enter without waiting for the command to finish."""
        self._write(b"\r")

    def run(self, cmd, expect=None, timeout=20.0):
        """Type cmd, press Enter, return the bytes produced after Enter."""
        self.type(cmd)
        self.drain(quiet=0.4)
        return self.enter(expect, timeout)

    def ctrl_c(self):
        self._write(b"\x03")

    def ctrl_z(self):
        self._write(b"\x1a")

    def alive(self, token):
        return token.encode() in self.run(f"echo {token}", expect=token, timeout=10)

    # -- lifecycle ----------------------------------------------------------------

    def _wait_ready(self, timeout=15.0):
        end = time.time() + timeout
        acc = b""
        while time.time() < end:
            acc += self.drain(quiet=0.5, max_total=max(0.5, end - time.time()))
            if b"> " in acc:
                return
        raise RuntimeError("sek did not start; no prompt appeared")

    def close(self):
        try:
            self._write(b"\x04")
            end = time.time() + 3.0
            while time.time() < end:
                pid, _ = os.waitpid(self.pid, os.WNOHANG)
                if pid:
                    break
                self._poll(0.1)
            else:
                os.kill(self.pid, signal.SIGKILL)
                os.waitpid(self.pid, 0)
        except (ChildProcessError, ProcessLookupError, OSError):
            pass
        finally:
            try:
                os.close(self.fd)
            except OSError:
                pass


def run_tests(tests):
    """Run each test function; returns the number of failures."""
    failed = 0
    for fn in tests:
        name = fn.__name__
        try:
            fn()
        except AssertionError as err:
            failed += 1
            print(f"FAIL {name}: {err}")
            continue
        except Exception as err:
            failed += 1
            print(f"ERR  {name}: {type(err).__name__}: {err}")
            continue
        print(f"ok   {name}")
    return failed
