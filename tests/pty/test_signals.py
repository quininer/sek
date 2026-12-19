"""Signal behaviour of running children:

- Ctrl-C kills the child but not sek;
- Ctrl-Z leaves the child working (the ignore is inherited);
- children inside ``$()``, a pipeline or a chain can be Ctrl-C'ed.
"""

import random
import string
import sys
import time

from sek_pty import Sek, run_tests

CANCELLED = b"cancel command by signal"


def tok():
    return "T" + "".join(random.choices(string.ascii_uppercase + string.digits, k=6))


def start(shell, cmd):
    shell.type(cmd)
    shell.drain(quiet=0.4)
    shell.submit()


def cancel(shell, timeout=8.0):
    """Ctrl-C until the running command reports cancellation, then drain."""
    end = time.time() + timeout
    while time.time() < end:
        shell.ctrl_c()
        out = shell.wait_for(CANCELLED, timeout=1.5)
        if CANCELLED in out:
            return out + shell.drain(quiet=0.5)
        shell.drain(quiet=0.3)
    raise AssertionError("the command was not cancelled by Ctrl-C")


def test_ctrl_c_child_only():
    shell = Sek()
    try:
        # a plain command has no chain to abort through, so cancellation is
        # only visible as the prompt coming back: a child still alive would
        # keep the shell busy for seconds longer
        start(shell, "sleep 8")
        time.sleep(0.6)                 # the child runs and owns the tty
        end = time.time() + 8
        while time.time() < end:
            shell.ctrl_c()
            out = shell.wait_for("> ", timeout=1.5)
            if b"> " in out:
                break
            shell.drain(quiet=0.3)
        else:
            raise AssertionError("the child did not die from Ctrl-C")
        assert shell.alive(tok()), "sek did not survive Ctrl-C"
    finally:
        shell.close()


def test_ctrl_z_child_keeps_working():
    shell = Sek()
    try:
        t = tok()
        start(shell, f"sleep 2 && echo {t}")
        time.sleep(0.5)
        shell.ctrl_z()                  # SIGTSTP; the child inherits SIG_IGN
        time.sleep(0.5)
        shell.ctrl_z()
        out = shell.wait_for(t, timeout=8)
        assert t.encode() in out, "the child did not continue after Ctrl-Z"
        assert b"panicked" not in out
        assert shell.alive(tok()), "sek did not survive"
    finally:
        shell.close()


def test_ctrl_c_subshell():
    shell = Sek()
    try:
        start(shell, "echo $(sleep 5)")
        time.sleep(0.6)
        cancel(shell)
        assert shell.alive(tok()), "sek did not survive Ctrl-C inside $()"
    finally:
        shell.close()


def test_ctrl_c_pipeline():
    shell = Sek()
    try:
        start(shell, "sleep 5 | cat")
        time.sleep(0.6)
        cancel(shell)
        assert shell.alive(tok()), "sek did not survive Ctrl-C inside a pipeline"
    finally:
        shell.close()


def test_ctrl_c_chain():
    shell = Sek()
    try:
        t = tok()
        start(shell, f"true && sleep 5 && echo {t}")
        time.sleep(0.6)
        out = cancel(shell)
        assert t.encode() not in out, "the command after cancel still ran"
        assert shell.alive(t), "sek did not survive Ctrl-C inside a chain"
    finally:
        shell.close()


def test_ctrl_c_first_of_chain():
    shell = Sek()
    try:
        t = tok()
        start(shell, f"sleep 5 && echo {t}")
        time.sleep(0.6)
        out = cancel(shell)
        assert t.encode() not in out, "the command after cancel still ran"
        assert shell.alive(t), "sek did not survive Ctrl-C on a chain head"
    finally:
        shell.close()


if __name__ == "__main__":
    sys.exit(run_tests([
        test_ctrl_c_child_only,
        test_ctrl_z_child_keeps_working,
        test_ctrl_c_subshell,
        test_ctrl_c_pipeline,
        test_ctrl_c_chain,
        test_ctrl_c_first_of_chain,
    ]))
