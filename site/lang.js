// Runs before the first paint, so that a reader of the Chinese page does not see English text first.
(() => {
  "use strict";

  const STORAGE_KEY = "agy-fast-docs-lang";
  const LANGUAGES = ["en", "zh-CN"];

  const asked = new URLSearchParams(window.location.search).get("lang");
  let lang = LANGUAGES.includes(asked) ? asked : null;
  try {
    if (lang) window.localStorage.setItem(STORAGE_KEY, lang);
    else lang = window.localStorage.getItem(STORAGE_KEY);
  } catch {
    // Without storage, the address alone selects the language.
  }
  if (lang === "zh-CN") {
    document.documentElement.lang = lang;
    document.documentElement.classList.add("i18n-pending");
  }
})();
