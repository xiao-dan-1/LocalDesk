"""Check inline Markdown links against the files available in a clean checkout."""

import html
import os
from pathlib import Path
import re
import subprocess
import sys
import unicodedata
from urllib.parse import unquote


FENCE = re.compile(r"^ {0,3}(`{3,}|~{3,})(.*)$")
CODE = re.compile(r"(?<![`\\])(`+)(?!`)(.*?)(?<!`)\1(?!`)")
LINK = re.compile(
    r"(?<!\\)\[([^\]\n]*)\]\(\s*"
    r"(<[^>\n]+>|(?:[^\s()]|\([^()\n]*\))+)"
    r"""(?:\s+(?:"[^"]*"|'[^']*'))?\s*\)"""
)
UNDERLINE = re.compile(r"^ {0,3}(?:=+|-+)[ \t]*$")
HEADING = re.compile(r"^ {0,3}#{1,6}[ \t]+(.+)$")
LINE_NUMBER = re.compile(r"L\d+(?:-L?\d+)?")


def prose(path):
    fence = None
    for number, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
        marker = FENCE.match(line)
        if fence:
            if marker and marker[1].startswith(fence) and not marker[2].strip():
                fence = None
        elif marker:
            fence = marker[1]
        else:
            yield number, line
    if fence is not None:
        raise ValueError("unclosed Markdown fence")


def heading_slug(title):
    # Keep the visible text of links and code. GitHub retains consecutive spaces
    # as separate hyphens, e.g. "[1.10.1] - 2026-12-19" -> "1101---2026-12-19".
    title = re.sub(r"\s+#+\s*$", "", title.strip())
    title = LINK.sub(r"\1", title)
    title = CODE.sub(r"\2", title)
    title = html.unescape(re.sub(r"<[^>]+>", "", title)).lower()
    return "".join(
        "-" if c == " " else c
        for c in title
        if c in " -_" or unicodedata.category(c)[0] in "LMN"
    )


def scan(path):
    anchors = set()
    links = []
    previous_line = 0
    previous_text = ""
    for number, line in prose(path):
        heading = HEADING.match(line)
        underline = UNDERLINE.match(line)
        title = heading[1] if heading else ""
        if underline and number == previous_line + 1:
            title = previous_text
        previous_line = number
        previous_text = "" if heading or underline else line.strip()
        if title:
            base = slug = heading_slug(title)
            suffix = 0
            while slug in anchors:
                suffix += 1
                slug = f"{base}-{suffix}"
            anchors.add(slug)

        # Mask code spans, including examples, without dropping real links
        # that have code in their label or appear later on the same line.
        for link in LINK.finditer(CODE.sub(" ", line)):
            dest = link[2].strip("<>")
            if not dest.lower().startswith(("http://", "https://", "mailto:")):
                links.append((number, dest))
    return anchors, links


def main():
    top = subprocess.check_output(["git", "rev-parse", "--show-toplevel"], text=True)
    root = Path(top.rstrip("\n"))
    names = subprocess.check_output(["git", "ls-files", "-z"], cwd=root)
    tracked = {Path(os.fsdecode(name)) for name in names.split(b"\0") if name}
    # A local build, untracked file or ignored report must never satisfy a link.
    targets = tracked | {parent for path in tracked for parent in path.parents}
    docs = {}
    for path in sorted(tracked):
        if path.suffix == ".md":
            try:
                docs[path] = scan(root / path)
            except (OSError, ValueError) as error:
                print(f"ERROR: cannot read {path}: {error}", file=sys.stderr)
                return 1

    checked = anchors = errors = 0
    for source, (_, links) in docs.items():
        for line, dest in links:
            checked += 1
            path, _, fragment = dest.partition("#")
            path = unquote(path.partition("?")[0])
            fragment = unquote(fragment)
            target = Path(os.path.normpath(source.parent / path)) if path else source
            location = f"{source}:{line}: {dest}"
            if target not in targets or not (root / target).exists():
                print(f"ERROR: {location}: missing or untracked target", file=sys.stderr)
                errors += 1
            elif target in docs and fragment and not LINE_NUMBER.fullmatch(fragment):
                anchors += 1
                if fragment not in docs[target][0]:
                    print(f"ERROR: {location}: missing heading anchor", file=sys.stderr)
                    errors += 1

    if not checked:
        print("ERROR: no local Markdown links checked", file=sys.stderr)
        return 1
    status = "FAIL" if errors else "PASS"
    print(f"{status}: Markdown files={len(docs)} local_links={checked} anchors={anchors} errors={errors}")
    return int(errors != 0)


if __name__ == "__main__":
    sys.exit(main())
