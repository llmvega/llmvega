// docs.gateway.llmvega.com: the mobile menu, and a search over every page's title and headings.
(() => {
  const root = window.SITE_ROOT || "";
  const side = document.getElementById("side");
  const menu = document.querySelector(".menu");
  menu?.addEventListener("click", () => {
    const open = side.classList.toggle("open");
    menu.setAttribute("aria-expanded", String(open));
  });

  const input = document.getElementById("search");
  const box = document.getElementById("results");
  let index = null;
  const load = async () => {
    if (!index) index = await (await fetch(root + "search.json")).json();
    return index;
  };
  const esc = (s) => s.replace(/[&<>"]/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" })[c]);

  const show = async () => {
    const q = input.value.trim().toLowerCase();
    if (!q) { box.hidden = true; return; }
    const words = q.split(/\s+/);
    const hit = (s) => words.every((w) => s.toLowerCase().includes(w));
    const found = [];
    for (const page of await load()) {
      if (hit(page.t)) found.push({ title: page.t, where: "Page", href: root + page.u });
      for (const [t, a] of page.h) if (hit(t)) found.push({ title: t, where: page.t, href: `${root}${page.u}#${a}` });
    }
    box.innerHTML = found.length
      ? found.slice(0, 30).map((r) => `<a href="${r.href}">${esc(r.title)}<small>${esc(r.where)}</small></a>`).join("")
      : "<p>Nothing found.</p>";
    box.hidden = false;
  };

  input.addEventListener("input", show);
  input.addEventListener("focus", () => { load(); if (input.value) show(); });
  input.addEventListener("keydown", (e) => {
    if (e.key === "Escape") { input.value = ""; box.hidden = true; input.blur(); }
    if (e.key === "ArrowDown") { box.querySelector("a")?.focus(); e.preventDefault(); }
    if (e.key === "Enter") { const first = box.querySelector("a"); if (first) location.href = first.href; }
  });
  box.addEventListener("keydown", (e) => {
    const links = [...box.querySelectorAll("a")];
    const i = links.indexOf(document.activeElement);
    if (e.key === "ArrowDown") { links[Math.min(i + 1, links.length - 1)]?.focus(); e.preventDefault(); }
    if (e.key === "ArrowUp") { (i <= 0 ? input : links[i - 1]).focus(); e.preventDefault(); }
    if (e.key === "Escape") { box.hidden = true; input.focus(); }
  });
  document.addEventListener("click", (e) => { if (!box.contains(e.target) && e.target !== input) box.hidden = true; });
  document.addEventListener("keydown", (e) => {
    if (e.key === "/" && document.activeElement !== input && !/INPUT|TEXTAREA/.test(document.activeElement?.tagName)) {
      e.preventDefault(); input.focus();
    }
  });
})();
