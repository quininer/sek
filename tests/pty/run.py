"""Build seksh, then run every test module under tests/."""

import glob
import os
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
REPO_ROOT = os.path.dirname(os.path.dirname(HERE))


def main():
    if "--no-build" not in sys.argv:
        build = subprocess.run(
            ["cargo", "build", "--bin", "seksh", "--quiet"],
            cwd=REPO_ROOT)
        if build.returncode != 0:
            return build.returncode

    failed = 0
    for module in sorted(glob.glob(os.path.join(HERE, "test_*.py"))):
        print(f"== {os.path.basename(module)}", flush=True)
        result = subprocess.run([sys.executable, module], cwd=HERE)
        if result.returncode != 0:
            failed += 1
    print("FAILED" if failed else "ALL PASSED")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
