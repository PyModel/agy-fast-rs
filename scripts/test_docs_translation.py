#!/usr/bin/env python3
"""Offline checks that the Chinese site and documents follow the English ones."""

from __future__ import annotations

import json
import re
import unittest
from html import unescape
from html.parser import HTMLParser
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SITE = ROOT / "site"
ZH_DOCS = ROOT / "docs/zh-CN"

# Names that are the same in both languages.
SAME_IN_BOTH = {
    "AGY", "FAST", "AGY FAST", "GitHub", "Homebrew", "Windows PowerShell", "agy plugin install", "T3 Code / ACP",
    "batch_search", "apply_edits", "quick_outline", "read_slices", "run_checks", "中文", "切换到简体中文",
}
# app.js replaces the text of this element when it starts.
SET_BY_SCRIPT = {"install-note"}
VOID = {"meta", "link", "img", "input", "br"}

PAIRS = {
    "README.md": "README.zh-CN.md",
    "CONTRIBUTING.md": "docs/zh-CN/CONTRIBUTING.md",
    "SECURITY.md": "docs/zh-CN/SECURITY.md",
    **{
        path.relative_to(ROOT).as_posix(): f"docs/zh-CN/{path.relative_to(ROOT / 'docs').as_posix()}"
        for path in sorted((ROOT / "docs").rglob("*.md"))
        if ZH_DOCS not in path.parents
    },
}


def read(name: str) -> str:
    return (ROOT / name).read_text(encoding="utf-8")


def one_line(text: str) -> str:
    return " ".join(text.split())


class PageText(HTMLParser):
    """Collect the translation keys of the page, and the visible text that has none."""

    def __init__(self) -> None:
        super().__init__(convert_charrefs=False)
        self.keys: set[str] = set()
        self.unmarked: list[str] = []
        self.stack: list[tuple[str, bool]] = []
        self.inner: list[str] | None = None
        self.inner_depth = 0

    def handle_starttag(self, tag: str, attrs: list[tuple[str, str | None]]) -> None:
        values = dict(attrs)
        if tag == "meta" and values.get("name") == "description":
            self.keys.add(values["content"] or "")
        for name in ("aria-label", "title", "alt"):
            if (value := values.get(name)) and value not in SAME_IN_BOTH:
                self.keys.add(value)
        if self.inner is not None:
            self.inner.append(self.get_starttag_text() or "")
        if tag in VOID:
            return
        skip = tag in {"script", "code", "title"} or values.get("id") in SET_BY_SCRIPT
        self.stack.append((tag, skip))
        if "data-i18n" in values:
            assert self.inner is None, f"data-i18n inside data-i18n: {self.get_starttag_text()}"
            self.inner, self.inner_depth = [], len(self.stack)

    def handle_startendtag(self, tag: str, attrs: list[tuple[str, str | None]]) -> None:
        self.handle_starttag(tag, attrs)
        if tag not in VOID:
            self.stack.pop()

    def handle_endtag(self, tag: str) -> None:
        if self.inner is not None and len(self.stack) == self.inner_depth:
            self.keys.add(one_line("".join(self.inner)))
            self.inner = None
        opened, _ = self.stack.pop()
        assert opened == tag, f"<{opened}> closed by </{tag}>"
        if self.inner is not None:
            self.inner.append(f"</{tag}>")

    def handle_data(self, data: str) -> None:
        if self.inner is not None:
            self.inner.append(data)
        elif re.search(r"[A-Za-z]{2}", data) and not any(skip for _, skip in self.stack):
            is_version = re.fullmatch(r"v\d+\.\d+\.\d+\S*", data.strip())
            if one_line(data) not in SAME_IN_BOTH and not is_version:
                self.unmarked.append(one_line(data))

    def handle_entityref(self, name: str) -> None:
        if self.inner is not None:
            self.inner.append(f"&{name};")


def script_keys() -> set[str]:
    keys: set[str] = set()
    for path in SITE.glob("*.js"):
        source = path.read_text(encoding="utf-8")
        for literal in re.findall(r'(?:\bt\(\s*|\bnote: )("(?:[^"\\]|\\.)*")', source):
            keys.add(json.loads(literal))
    model = json.loads(read("site/data/benchmarks.json"))["antigravityRoundTripModel"]
    keys.add(model["methodology"])
    keys.update(workflow["label"] for workflow in model["workflows"])
    keys.update(re.findall(r"^### (.+)$", read("CHANGELOG.md"), re.MULTILINE))
    return keys


class SiteTranslationTests(unittest.TestCase):
    def setUp(self) -> None:
        self.page = PageText()
        html = read("site/index.html")
        self.page.feed(html)
        self.page.keys.add(unescape(re.search(r"<title>(.+?)</title>", html)[1]))
        self.messages: dict[str, str] = json.loads(read("site/i18n/zh-CN.json"))

    def test_visible_text_is_marked_for_translation(self) -> None:
        self.assertEqual(self.page.unmarked, [], "add data-i18n to the element, or the name to SAME_IN_BOTH")

    def test_every_text_has_a_translation_and_no_translation_is_unused(self) -> None:
        # Headings of the release notes come from release-please, which can use more of them than today.
        sections = {s["section"] for s in json.loads(read("release-please-config.json"))["changelog-sections"]}
        sections.add("⚠ BREAKING CHANGES")
        keys = self.page.keys | script_keys()
        self.assertEqual(sorted((keys | sections) - set(self.messages)), [], "translate these in site/i18n/zh-CN.json")
        self.assertEqual(sorted(set(self.messages) - keys - sections), [], "remove these from site/i18n/zh-CN.json")

    def test_translations_keep_placeholders_code_and_tags(self) -> None:
        for source, translated in self.messages.items():
            for what, pattern in {
                "placeholder": r"\{\d+\}",
                "code": r"<code>.*?</code>",
                "tag": r"<(?!a |/a)[^>]+>",
            }.items():
                with self.subTest(source=source, what=what):
                    self.assertCountEqual(re.findall(pattern, source), re.findall(pattern, translated))


def without_fences(text: str) -> str:
    return re.sub(r"^( *)```.*?^\1```$", "", text, flags=re.MULTILINE | re.DOTALL)


def commands(text: str) -> list[str]:
    """Code blocks without comments. A diagram holds text, so only its kind counts."""
    blocks = []
    for _, kind, body in re.findall(r"^( *)```(\w*)\n(.*?)^\1```$", text, re.MULTILINE | re.DOTALL):
        lines = [line for line in body.splitlines() if not line.lstrip().startswith("#")]
        blocks.append(kind if kind == "mermaid" else kind + "\n" + "\n".join(lines))
    return blocks


def with_local_links(text: str) -> str:
    """README.md is also in the installed plugin, so it links some files by their address on GitHub."""
    return text.replace("https://github.com/PyModel/agy-fast-rs/blob/main/", "/")


def rows_and_items(text: str) -> list[str]:
    """The number of cells of each table row, and the marker of each list item."""
    marks = []
    for line in without_fences(text).splitlines():
        if line.lstrip().startswith("|"):
            cells = len(re.findall(r"(?<!\\)\|", line)) - 1
            marks.append(f"{cells} cells")
        elif item := re.match(r" *([-*]|\d+\.) ", line):
            marks.append(item[0])
    return marks


def external_links(text: str) -> list[str]:
    """Links to other sites. A link to a Chinese page counts as the link to its English page."""
    urls = re.findall(r'(?:\]\(|(?:href|src|srcset)=")(https?://[^)"\s]+)', with_local_links(without_fences(text)))
    return sorted(url.replace("?lang=zh-CN", "") for url in urls)


def local_link_count(text: str) -> int:
    return len(re.findall(r"\]\((?!https?:)[^)\s]+\)", with_local_links(without_fences(text))))


def anchor(heading: str) -> str:
    return re.sub(r"[^\w\- ]", "", heading.strip().lower()).replace(" ", "-")


class DocumentTranslationTests(unittest.TestCase):
    def test_every_document_has_a_translation(self) -> None:
        translated = {path.relative_to(ROOT).as_posix() for path in ZH_DOCS.rglob("*.md")}
        self.assertEqual(translated | {"README.zh-CN.md"}, set(PAIRS.values()))

    def test_translations_have_the_same_structure_and_commands(self) -> None:
        for source, translated in PAIRS.items():
            english, chinese = read(source), read(translated)
            shape = {
                "headings": lambda text: [len(level) for level in re.findall(r"^(#+) ", without_fences(text), re.MULTILINE)],
                "tables and lists": rows_and_items,
                "code blocks": commands,
                "external links": external_links,
                "number of local links": local_link_count,
                "inline code": lambda text: sorted(set(re.findall(r"`([^`\n]+)`", without_fences(text)))),
            }
            for what, of in shape.items():
                with self.subTest(document=translated, what=what):
                    self.assertEqual(of(english), of(chinese), f"{translated} does not follow {source}")

    def test_documents_link_to_each_other_and_to_existing_targets(self) -> None:
        for source, translated in PAIRS.items():
            for name, other in ((source, translated), (translated, source)):
                here = (ROOT / name).parent
                targets = re.findall(r'\]\(([^)\s]+)\)|(?:href|src|srcset)="([^"]+)"', with_local_links(without_fences(read(name))))
                paths = set()
                for target in (a or b for a, b in targets):
                    if re.match(r"[a-z]+:", target):
                        continue
                    path, _, fragment = target.partition("#")
                    file = (ROOT / path[1:] if path.startswith("/") else here / path).resolve() if path else ROOT / name
                    with self.subTest(document=name, target=target):
                        self.assertTrue(file.exists())
                        if fragment:
                            headings = re.findall(r"^#+ (.+)$", without_fences(file.read_text(encoding="utf-8")), re.MULTILINE)
                            self.assertIn(fragment, [anchor(heading) for heading in headings])
                    paths.add(file)
                with self.subTest(document=name):
                    self.assertIn((ROOT / other).resolve(), paths, "link the other language at the top")


if __name__ == "__main__":
    unittest.main()
