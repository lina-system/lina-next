"""scripts/release/fold_changelog.py: fragments land in their block of the release's section, in issue order."""

from __future__ import annotations

import subprocess
import sys
from pathlib import Path

SCRIPT = Path(__file__).resolve().parents[2] / "scripts" / "release" / "fold_changelog.py"
sys.path.insert(0, str(SCRIPT.parent))

from fold_changelog import fold

CHANGELOG = """# Changelog

## [Unreleased]

## [0.0.1-alpha.1]

### Fixed

- Old fix (#1).

### Known issues

- A bug (#9).

## Before 0.0.1

Earlier.
"""


def test_fragments_join_their_block_and_a_missing_block_takes_its_place_in_order() -> None:
    out = fold(CHANGELOG, "0.0.1-alpha.1", ["### Fixed\n\n- New fix\n  that wraps (#2).\n", "### Changed\n\n- A change (#3).\n"])
    section = out[out.index("## [0.0.1-alpha.1]") : out.index("## Before")]
    assert section.index("### Changed") < section.index("- A change (#3).") < section.index("### Fixed")
    assert section.index("- Old fix (#1).") < section.index("- New fix\n  that wraps (#2).") < section.index("### Known issues")
    assert out.startswith("# Changelog\n\n## [Unreleased]\n") and out.endswith("## Before 0.0.1\n\nEarlier.\n")


def test_command_folds_by_issue_into_unreleased_once(tmp_path: Path) -> None:
    path = tmp_path / "CHANGELOG.md"
    path.write_text(CHANGELOG)
    directory = tmp_path / "changelog.d"
    directory.mkdir()
    (directory / "README.md").write_text("Instructions\n")
    (directory / "10.md").write_text("### Fixed\n\n- Later fix (lina#10)\n")
    (directory / "2.md").write_text("### Fixed\n\n- First fix (lina#2)\n")
    (directory / "3.md").write_text("### Added\n\n- New item (lina#3)\n")

    expected = CHANGELOG.replace("## [Unreleased]\n\n", """## [Unreleased]

### Added

- New item (lina#3)

### Fixed

- First fix (lina#2)
- Later fix (lina#10)

""")
    for _ in range(2):
        subprocess.run([sys.executable, SCRIPT], cwd=tmp_path, check=True)
        assert path.read_text() == expected
        assert list(directory.iterdir()) == [directory / "README.md"]
        assert (directory / "README.md").read_text() == "Instructions\n"
