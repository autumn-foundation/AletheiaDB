"""The README's Python blocks and the example scripts must run as written."""
import subprocess
import sys
from pathlib import Path

HARNESS = Path(__file__).resolve().parents[2] / "scripts" / "onramp" / "clean_room_python.py"


def test_readme_blocks_and_examples_run(tmp_path):
    proc = subprocess.run(
        [sys.executable, str(HARNESS), "--installed", "--work", str(tmp_path)],
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
    )
    assert proc.returncode == 0, proc.stdout
