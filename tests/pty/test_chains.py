"""The three regressions fixed on top of master:

1. a chained command failed to spawn because the process group left by the
   previous command was already gone (EPERM);
2. typing an unclosed ``$( `` panicked the highlighter;
3. a gated-off ``&&`` dropped the rest of the and-or list.
"""

import random
import string
import sys

from sek_pty import Sek, run_tests


def tok():
    return "T" + "".join(random.choices(string.ascii_uppercase + string.digits, k=6))


def test_true_and_true():
    # the literal report: the second command used to fail with EPERM
    shell = Sek()
    try:
        out = shell.run("true && true")
        assert b"spawn failed" not in out, out[-200:]
        assert shell.alive(tok()), "sek did not survive"
    finally:
        shell.close()


def test_chain_and():
    shell = Sek()
    try:
        t1, t2 = tok(), tok()
        out = shell.run(f"echo {t1} && echo {t2}", expect=t2)
        assert t1.encode() in out, "the first command did not run"
        assert t2.encode() in out, "the second command did not run"
        assert b"spawn failed" not in out
    finally:
        shell.close()


def test_chain_semi_and_or():
    shell = Sek()
    try:
        t1, t2 = tok(), tok()
        out = shell.run(f"echo {t1} ; false || echo {t2}", expect=t2)
        assert t1.encode() in out and t2.encode() in out

        t3 = tok()
        out = shell.run(f"true || echo {t3}")
        assert t3.encode() not in out, "|| did not short-circuit"
    finally:
        shell.close()


def test_long_chain():
    shell = Sek()
    try:
        t = tok()
        out = shell.run(f"true && true && true && echo {t}", expect=t)
        assert t.encode() in out
    finally:
        shell.close()


def test_and_or_continues():
    # echo A && false && echo B || echo C — the || operand used to be dropped
    shell = Sek()
    try:
        t1, t2, t3 = tok(), tok(), tok()
        out = shell.run(f"echo {t1} && false && echo {t2} || echo {t3}")
        assert t1.encode() in out, "the head did not run"
        assert t3.encode() in out, "the || operand after a gated-off && was dropped"
        assert t2.encode() not in out, "the && operand after false ran"
    finally:
        shell.close()


def test_typed_subshell_no_panic():
    # typing an unclosed ``$( `` used to panic while highlighting the buffer
    shell = Sek()
    try:
        t = tok()
        shell.type("echo $(")
        typed = shell.drain(quiet=0.4)
        assert b"panicked" not in typed, "typing an unclosed $( panicked"
        shell.type(f"echo {t})")
        out = shell.enter(expect=t)
        assert t.encode() in out, "the subshell did not run"
        assert b"panicked" not in out
    finally:
        shell.close()


def test_subshell_in_command():
    shell = Sek()
    try:
        t1, t2 = tok(), tok()
        out = shell.run(f"echo {t1} $(echo {t2})", expect=t2)
        assert t1.encode() in out, "the outer command did not run"
        assert t2.encode() in out, "the subshell did not run"
        assert b"panicked" not in out
    finally:
        shell.close()


if __name__ == "__main__":
    sys.exit(run_tests([
        test_true_and_true,
        test_chain_and,
        test_chain_semi_and_or,
        test_long_chain,
        test_and_or_continues,
        test_typed_subshell_no_panic,
        test_subshell_in_command,
    ]))
