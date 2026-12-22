// The English text is the key of its translation in i18n/zh-CN.json. Text without a translation stays
// English. scripts/test_docs_translation.py finds missing and unused keys.
const root = document.documentElement;
let messages = {};

/** Translate `text`, then replace {0}, {1}, … with `values`. */
export function t(text, ...values) {
  return (messages[text] ?? text).replace(/\{(\d+)\}/g, (_, index) => String(values[index]));
}

const oneLine = (html) => html.trim().replace(/\s+/g, " ");

function translatePage() {
  document.title = t(document.title);
  const description = document.querySelector('meta[name="description"]');
  description.content = t(description.content);
  for (const el of document.querySelectorAll("[data-i18n]")) {
    const translated = messages[oneLine(el.innerHTML)];
    if (translated !== undefined) el.innerHTML = translated;
  }
  for (const name of ["aria-label", "title", "alt"]) {
    for (const el of document.querySelectorAll(`body [${name}]`)) {
      el.setAttribute(name, t(el.getAttribute(name)));
    }
  }
}

function offerEnglish() {
  const toggle = document.getElementById("lang-toggle");
  toggle.textContent = "English";
  toggle.title = "Switch to English";
  toggle.lang = toggle.hreflang = "en";
  toggle.search = "?lang=en";
}

if (root.lang === "zh-CN") {
  // Also when the translation cannot be loaded: the reader must be able to undo the saved choice.
  offerEnglish();
  try {
    const res = await fetch("./i18n/zh-CN.json", { signal: AbortSignal.timeout(5000) });
    if (!res.ok) throw new Error(`HTTP ${res.status}`);
    messages = await res.json();
    translatePage();
  } catch (err) {
    console.error("The Chinese translation could not be loaded.", err);
    messages = {};
    root.lang = "en";
  } finally {
    root.classList.remove("i18n-pending");
  }
}
