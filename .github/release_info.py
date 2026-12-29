"""Validate a Smooth release tag and extract its section of the changelog."""

from pathlib import Path
import re
import sys
import tomllib


def version(tag):
    match = re.fullmatch(r"(?:fork-)?v((?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*))", tag)
    if not match:
        raise ValueError("Expected fork-vX.Y.Z or vX.Y.Z")
    return match[1]


def notes(tag, manifest, changelog):
    number = version(tag)
    if tomllib.loads(manifest)["workspace"]["package"]["version"] != number:
        raise ValueError("Tag and workspace version differ")
    parts = re.split(r"^## (.+?)\s*$", changelog, flags=re.MULTILINE)
    if len(parts) < 3 or parts[1] != number or not parts[2].strip() or parts[1::2].count(number) != 1:
        raise ValueError("The first changelog section must contain notes for this tag")
    return parts[2].strip() + "\n"


if __name__ == "__main__":
    tag = sys.argv[1]
    root = Path(__file__).resolve().parents[1]
    body = notes(tag, (root / "Cargo.toml").read_text("utf-8"), (root / "CHANGELOG.md").read_text("utf-8"))
    Path(sys.argv[2]).write_text(body, encoding="utf-8", newline="\n")
    print(version(tag))
