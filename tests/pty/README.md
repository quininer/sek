# Behavior tests

Black-box tests that drive `seksh` in a pty the way a terminal would.

    python3 tests/pty/run.py          # builds seksh, runs everything
    python3 tests/pty/test_chains.py  # a single module
    cargo test                        # runs the same suite as an integration test

Requirements: unix, `target/debug/seksh` (run.py builds it); override the
binary with `SEK_BIN`.

Each test starts its own sek with `config.json` (an empty config: default
`> ` prompt, no completion engine, no ipc), so the output is deterministic.
Checks only look at the bytes produced after Enter, so the typed command
line never confuses a marker match, and markers are random per test, so a
stale suggestion or history entry cannot fake one either.

- `test_chains.py` — the three regressions fixed on top of master: chained
  commands spawning (dead process group), typing an unclosed `$(`, and the
  and-or list continuing after a gated-off command.
- `test_signals.py` — Ctrl-C kills the child but not sek; Ctrl-Z leaves the
  child working; children inside `$()`, a pipeline, or a chain can be
  Ctrl-C'ed.
