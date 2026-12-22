import { t } from "./i18n.js";

// Changelog. docs.yml puts CHANGELOG.md next to this page for each deployment.
export const REPO_URL = "https://github.com/PyModel/agy-fast-rs";
const MAINTAINER_CREDIT = / by @elkaix$/;

export function appendInlineMarkdown(host, text) {
  const token = /\*\*(.+?)\*\*|`([^`]+)`|\[([^\]]+)\]\((https:\/\/[^)\s]+)\)/g;
  let end = 0;
  for (const m of text.matchAll(token)) {
    host.append(text.slice(end, m.index));
    end = m.index + m[0].length;
    const el = document.createElement(m[1] !== undefined ? "strong" : m[2] !== undefined ? "code" : "a");
    el.textContent = m[1] ?? m[2] ?? m[3];
    if (m[4]) el.href = m[4];
    host.append(el);
  }
  host.append(text.slice(end));
}

export function parseChangelog(markdown) {
  const releases = [];
  let group = null;
  for (const line of markdown.split(/\r?\n/)) {
    const release = line.match(/^## \[?(\d[^\]\s]*)\]?(?:\((https:\/\/[^)]+)\))? (?:- |\()(\d{4}-\d{2}-\d{2})\)?$/);
    if (release) {
      releases.push({ version: release[1], compareUrl: release[2], date: release[3], groups: [] });
      group = null;
      continue;
    }
    const heading = line.match(/^### (.+)$/);
    if (heading && releases.length > 0) {
      group = { title: heading[1], items: new Map() };
      releases.at(-1).groups.push(group);
      continue;
    }
    const item = line.match(/^[*-] (.+)$/);
    if (!item || !group) continue;
    // A pull request and its commit often have the same text. Show it once.
    const text = item[1].replace(MAINTAINER_CREDIT, "");
    const key = text.replace(/ \(\[[0-9a-f]{7,}\]\(.*$/, "").replace(/^\*\*[^*]+\*\* /, "");
    if (!group.items.has(key)) group.items.set(key, text);
  }
  return releases;
}

export function renderChangelog(host, releases) {
  host.replaceChildren(
    ...releases.map((release, index) => {
      const box = document.createElement("details");
      box.className = "release";
      box.open = index === 0;
      const summary = document.createElement("summary");
      const version = document.createElement("strong");
      version.textContent = `v${release.version}`;
      const date = document.createElement("time");
      date.dateTime = release.date;
      date.textContent = release.date;
      summary.append(version, date);
      box.append(summary);
      for (const group of release.groups) {
        const title = document.createElement("h3");
        title.textContent = t(group.title);
        const list = document.createElement("ul");
        list.lang = "en";
        for (const text of group.items.values()) {
          const li = document.createElement("li");
          appendInlineMarkdown(li, text);
          list.append(li);
        }
        box.append(title, list);
      }
      // v0.1.0 has no tag, so it has no files and the next release has no comparison.
      if (release.compareUrl) {
        const links = document.createElement("p");
        const commits = releases[index + 1]?.compareUrl ? ` · [${t("All commits")}](${release.compareUrl})` : "";
        appendInlineMarkdown(links, `[${t("Files of v{0}", release.version)}](${REPO_URL}/releases/tag/v${release.version})${commits}`);
        box.append(links);
      }
      return box;
    })
  );
}
