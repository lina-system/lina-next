import os
import subprocess
import sys
from pathlib import Path

import pytest

SCRIPT = Path(__file__).resolve().parents[2] / "scripts" / "ci" / "check_changelog.py"
MANIFEST = '[workspace.package]\nversion = "1.0.0"\n'


@pytest.mark.parametrize(("files", "allowed"), [
    ({"changelog.d/2.md": "### Added\n\n- New item (lina#2)\n"}, True),
    ({"CHANGELOG.md": "New entry"}, False),
    ({"CHANGELOG.md": "New entry", "Cargo.toml": MANIFEST.replace('"', "'")}, False),
    ({"CHANGELOG.md": "New entry", "Cargo.toml": MANIFEST.replace("1.0.0", "1.1.0")}, True),
])
def test_changelog_edits_require_a_release(tmp_path: Path, files: dict[str, str], allowed: bool) -> None:
    env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    env.update(GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1")

    def git(*args: str) -> None:
        subprocess.run(["git", *args], cwd=tmp_path, env=env, check=True)

    git("init", "-q", "-b", "dev")
    git("config", "user.email", "test@example.com")
    git("config", "user.name", "Test")
    (tmp_path / "Cargo.toml").write_text(MANIFEST)
    (tmp_path / "CHANGELOG.md").write_text("## [Unreleased]\n")
    git("add", ".")
    git("commit", "-qm", "Base")
    git("switch", "-qc", "pr")
    for name, text in files.items():
        path = tmp_path / name
        path.parent.mkdir(exist_ok=True)
        path.write_text(text)
    git("add", ".")
    git("commit", "-qm", "Change")
    git("switch", "-q", "dev")
    git("merge", "--no-ff", "-qm", "Merge", "pr")

    result = subprocess.run([sys.executable, SCRIPT], cwd=tmp_path, env=env, capture_output=True, text=True)
    assert result.returncode == (0 if allowed else 1), result.stderr
    if not allowed:
        assert len(result.stderr.splitlines()) == 1
        assert "changelog.d/" in result.stderr
